/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Result, anyhow};
use nix_bindings::EvalState;
use nix_bindings::eval_cache::AttrCursor;
use serde::Deserialize;

use crate::flake_walk::FlakeWalker;
use crate::ipc::{ExecApp, ExecAppFile};
use crate::strip_nix_store_prefix;

pub const EXEC_APP_EXPR: &str = r#"app: let
  g = app.meta.gradient or app.passthru.gradient;
  ctx = builtins.getContext app.program;
  block = removeAttrs g [ "image" "sops" ];
  withStorePath = builtins.filter (name: builtins.hasContext (builtins.toJSON block.${name})) (builtins.attrNames block);
  problem =
    if !builtins.isAttrs g then "must be an attribute set, not a ${builtins.typeOf g}"
    else if g ? image && !(builtins.isAttrs g.image && g.image ? config.system.build.gradientGuest)
    then "image has no config.system.build.gradientGuest, import the gradient.guest module"
    else if withStorePath != [ ]
    then "setting \"${builtins.head withStorePath}\" references a store path that the job does not get. Use that path inside the program instead."
    else null;
in builtins.unsafeDiscardStringContext (builtins.toJSON (if problem != null then { inherit problem; } else {
  inherit block;
  program = app.program;
  programDrvs = builtins.filter (k: ctx.${k} ? outputs) (builtins.attrNames ctx);
  sops = map (p: {
    path = if builtins.isPath p then toString p else null;
    content = if builtins.isPath p then builtins.readFile p else "";
  }) (g.sops or [ ]);
}))"#;

pub const MAX_SOPS_FILE_BYTES: usize = 1 << 20;

const IMAGE_GUEST: [&str; 4] = ["config", "system", "build", "gradientGuest"];

#[derive(Deserialize)]
#[serde(untagged)]
enum AppJson {
    Refused { problem: String },
    Read(ReadApp),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReadApp {
    block: serde_json::Value,
    program: String,
    program_drvs: Vec<String>,
    #[serde(default)]
    sops: Vec<ReadSopsFile>,
}

#[derive(Deserialize)]
struct ReadSopsFile {
    path: Option<String>,
    content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppKind {
    Plain,
    Exec,
}

pub fn app_kind(cursor: &AttrCursor) -> Result<Option<AppKind>> {
    let Some(kind) = cursor.maybe_get_attr("type")? else {
        return Ok(None);
    };
    if kind.string()? != "app" {
        return Ok(None);
    }

    let has_gradient_block = gradient_settings(cursor)?.is_some();
    Ok(Some(match has_gradient_block {
        true => AppKind::Exec,
        false => AppKind::Plain,
    }))
}

pub fn read_exec_app(walker: &FlakeWalker<'_>, cursor: &AttrCursor) -> Result<ExecApp> {
    let state = walker.state;
    let json = app_json(cursor, state).map_err(|e| anyhow!("meta.gradient: {e}"))?;
    let app = parse_app(&json).map_err(|e| anyhow!(e))?;
    let image = image_drv(cursor, state).map_err(|e| anyhow!("meta.gradient: image: {e}"))?;
    let repository = match app.sops.is_empty() {
        true => None,
        false => Some(walker.source_store_path()?),
    };
    exec_app(app, image.as_deref(), repository.as_deref()).map_err(|e| anyhow!(e))
}

fn gradient_settings(cursor: &AttrCursor) -> Result<Option<AttrCursor>> {
    for parent in ["meta", "passthru"] {
        if let Some(settings) = cursor
            .maybe_get_attr(parent)?
            .map(|parent| parent.maybe_get_attr("gradient"))
            .transpose()?
            .flatten()
        {
            return Ok(Some(settings));
        }
    }
    Ok(None)
}

fn app_json(cursor: &AttrCursor, state: &EvalState) -> Result<String> {
    let read = state.eval_from_string(EXEC_APP_EXPR, "/")?;
    Ok(read.call(&cursor.value(state)?)?.as_string()?)
}

fn image_drv(cursor: &AttrCursor, state: &EvalState) -> Result<Option<String>> {
    let Some(mut at) = gradient_settings(cursor)?
        .map(|gradient| gradient.maybe_get_attr("image"))
        .transpose()?
        .flatten()
    else {
        return Ok(None);
    };
    for name in IMAGE_GUEST {
        at = at
            .maybe_get_attr(name)?
            .ok_or_else(|| anyhow!("has no {}", IMAGE_GUEST.join(".")))?;
    }

    Ok(Some(at.drv_path(state)?))
}

pub(crate) fn parse_app(json: &str) -> Result<ReadApp, String> {
    match serde_json::from_str(json) {
        Ok(AppJson::Read(app)) => Ok(app),
        Ok(AppJson::Refused { problem }) => Err(format!("meta.gradient: {problem}")),
        Err(e) => Err(format!("meta.gradient: unreadable app: {e}")),
    }
}

pub(crate) fn exec_app(
    app: ReadApp,
    image_drv: Option<&str>,
    repository: Option<&str>,
) -> Result<ExecApp, String> {
    let Some(program) = app.program.strip_prefix("/nix/store/") else {
        return Err(format!(
            "meta.gradient: program {:?} is not a store path",
            app.program
        ));
    };
    if program
        .split('/')
        .any(|segment| matches!(segment, "" | "." | ".."))
    {
        return Err(format!(
            "meta.gradient: program {:?} has an empty, \".\" or \"..\" path segment",
            app.program
        ));
    }

    let [program_drv] = app.program_drvs.as_slice() else {
        return Err(format!(
            "meta.gradient: program {:?} must come from exactly one derivation, found {}",
            app.program,
            app.program_drvs.len()
        ));
    };

    let sops = app
        .sops
        .into_iter()
        .map(|file| sops_file(file, repository))
        .collect::<Result<_, _>>()?;

    Ok(ExecApp {
        block: app.block.to_string(),
        program_drv: strip_nix_store_prefix(program_drv),
        image_drv: image_drv.map(strip_nix_store_prefix),
        program: app.program,
        sops,
    })
}

fn sops_file(file: ReadSopsFile, repository: Option<&str>) -> Result<ExecAppFile, String> {
    let stored = file.path.ok_or("meta.gradient: sops entry is not a path")?;
    let path = repository
        .and_then(|repository| stored.strip_prefix(repository)?.strip_prefix('/'))
        .map(str::to_owned)
        .ok_or_else(|| format!("meta.gradient: sops file {stored} is not in the repository"))?;
    if file.content.len() > MAX_SOPS_FILE_BYTES {
        return Err(format!(
            "meta.gradient: sops file {path} is larger than 1 MiB"
        ));
    }

    Ok(ExecAppFile {
        path,
        content: file.content,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exec_app_from_json(json: &str, image_drv: Option<&str>) -> Result<ExecApp, String> {
        exec_app(parse_app(json)?, image_drv, Some("/nix/store/bbbb-source"))
    }

    #[test]
    fn a_problem_found_by_the_expression_is_a_field_error() {
        let json = r#"{"problem":"must be an attribute set, not a string"}"#;
        assert_eq!(
            exec_app_from_json(json, None).unwrap_err(),
            "meta.gradient: must be an attribute set, not a string"
        );
    }

    #[test]
    fn a_program_outside_the_store_is_a_field_error() {
        let json = r#"{"block":{},"program":"/bin/sh","programDrvs":[]}"#;
        assert_eq!(
            exec_app_from_json(json, None).unwrap_err(),
            "meta.gradient: program \"/bin/sh\" is not a store path"
        );
    }

    #[test]
    fn a_program_with_an_empty_or_dot_segment_is_a_field_error() {
        for program in [
            "/nix/store/aaaa-x//bin/x",
            "/nix/store/aaaa-x/./bin/x",
            "/nix/store/aaaa-x/bin/../bin/x",
        ] {
            let json = format!(
                r#"{{"block":{{}},"program":"{program}","programDrvs":["/nix/store/aaaa-x.drv"]}}"#
            );
            assert!(
                exec_app_from_json(&json, None)
                    .unwrap_err()
                    .contains("path segment"),
                "{program}"
            );
        }
    }

    #[test]
    fn a_program_must_come_from_exactly_one_derivation() {
        let two = r#"{"block":{},"program":"/nix/store/aaaa-x/bin/x","programDrvs":["/nix/store/a.drv","/nix/store/b.drv"]}"#;
        assert!(
            exec_app_from_json(two, None)
                .unwrap_err()
                .contains("exactly one derivation")
        );
        let one = r#"{"block":{"network":true},"program":"/nix/store/aaaa-x/bin/x","programDrvs":["/nix/store/aaaa-x.drv"]}"#;
        let app = exec_app_from_json(one, Some("/nix/store/bbbb-nixos-system.drv")).unwrap();
        assert_eq!(
            (app.program_drv.as_str(), app.image_drv.as_deref()),
            ("aaaa-x.drv", Some("bbbb-nixos-system.drv"))
        );
        assert_eq!(app.block, r#"{"network":true}"#);
    }

    #[test]
    fn a_sops_file_is_named_relative_to_the_repository() {
        let json = r#"{"block":{},"program":"/nix/store/aaaa-x/bin/x","programDrvs":["/nix/store/aaaa-x.drv"],"image":null,
            "sops":[{"path":"/nix/store/bbbb-source/secrets/train.yaml","content":"wandb-token: ENC[x]"}]}"#;
        let app = exec_app_from_json(json, None).unwrap();
        assert_eq!(
            app.sops,
            vec![ExecAppFile {
                path: "secrets/train.yaml".into(),
                content: "wandb-token: ENC[x]".into()
            }]
        );
    }

    #[test]
    fn a_sops_file_of_another_source_is_a_field_error() {
        for path in [
            "/nix/store/cccc-source/secrets/train.yaml",
            "/nix/store/bbbb-source-of-another/train.yaml",
        ] {
            let json = format!(
                r#"{{"block":{{}},"program":"/nix/store/aaaa-x/bin/x","programDrvs":["/nix/store/aaaa-x.drv"],"sops":[{{"path":"{path}","content":""}}]}}"#
            );
            assert_eq!(
                exec_app_from_json(&json, None).unwrap_err(),
                format!("meta.gradient: sops file {path} is not in the repository")
            );
        }
    }

    #[test]
    fn a_sops_entry_that_is_not_a_path_is_a_field_error() {
        let json = r#"{"block":{},"program":"/nix/store/aaaa-x/bin/x","programDrvs":["/nix/store/aaaa-x.drv"],"image":null,"sops":[{"path":null,"content":""}]}"#;
        assert_eq!(
            exec_app_from_json(json, None).unwrap_err(),
            "meta.gradient: sops entry is not a path"
        );
    }
}
