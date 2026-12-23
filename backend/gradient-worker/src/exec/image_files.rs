/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use gradient_vm::ImageFilePaths;
use gradient_worker_client::nar::PathMetaSource;

use super::job::STORE_DIR;
use crate::executor::failure::BuildError;

pub(super) async fn resolve_image_files(image: &Path) -> Result<ImageFilePaths, BuildError> {
    let image = image.to_owned();
    tokio::task::spawn_blocking(move || ImageFilePaths::resolve(&image))
        .await
        .map_err(BuildError::transient)?
        .map_err(BuildError::guest_boot)
}

pub(super) async fn ensure_image_files_in_closure(
    store: &dyn PathMetaSource,
    image: &Path,
    files: &ImageFilePaths,
) -> Result<(), BuildError> {
    let mut unseen: HashMap<String, (&str, &PathBuf)> = HashMap::new();
    for (name, target) in [
        ("kernel", &files.kernel),
        ("initrd", &files.initrd),
        ("store.img", &files.store),
        ("guest.json", &files.guest_json),
    ] {
        let store_path = store_path_name(target).ok_or_else(|| outside_image(name, target))?;
        unseen.insert(store_path, (name, target));
    }

    let first = store_path_name(image)
        .ok_or_else(|| BuildError::permanent(anyhow!("{} is no store path", image.display())))?;
    let mut queued = HashSet::from([first.clone()]);
    let mut pending = vec![first];
    while let Some(path) = pending.pop() {
        unseen.remove(&path);
        if unseen.is_empty() {
            return Ok(());
        }
        let meta = store
            .path_meta(&format!("{STORE_DIR}{path}"))
            .await
            .ok_or_else(|| BuildError::transient(anyhow!("no store entry for {path}")))?;
        for reference in meta.references {
            if queued.insert(reference.clone()) {
                pending.push(reference);
            }
        }
    }
    match unseen.into_values().next() {
        None => Ok(()),
        Some((name, target)) => Err(outside_image(name, target)),
    }
}

fn store_path_name(path: &Path) -> Option<String> {
    let inside = path.strip_prefix(STORE_DIR).ok()?;
    let name = inside.components().next()?.as_os_str().to_str()?;
    Some(name.to_owned())
}

fn outside_image(file: &str, target: &Path) -> BuildError {
    BuildError::permanent(anyhow!(
        "The file {file} in the guest image points to {target}, which isn't part of the image. Include the file in the image or reference it in the image build.",
        target = target.display()
    ))
}

#[cfg(test)]
mod tests {
    use gradient_wire::messages::BuildFailureKind;
    use gradient_worker_client::nar::PathMeta;

    use super::*;

    struct Store(HashMap<&'static str, Vec<&'static str>>);

    #[async_trait::async_trait]
    impl PathMetaSource for Store {
        async fn path_meta(&self, store_path: &str) -> Option<PathMeta> {
            let references = self.0.get(store_path.strip_prefix(STORE_DIR)?)?;
            Some(PathMeta {
                nar_size: None,
                references: references.iter().map(|&path| path.to_owned()).collect(),
                deriver: None,
                ca: None,
            })
        }
    }

    fn store() -> Store {
        Store(HashMap::from([
            ("a-image", vec!["a-image", "b-kernel", "c-toplevel"]),
            ("b-kernel", vec![]),
            ("c-toplevel", vec!["d-initrd", "b-kernel"]),
            ("d-initrd", vec![]),
            ("e-private", vec![]),
        ]))
    }

    fn files(initrd: &str) -> ImageFilePaths {
        ImageFilePaths {
            image: "/nix/store/a-image".into(),
            kernel: "/nix/store/b-kernel/bzImage".into(),
            initrd: initrd.into(),
            store: "/nix/store/a-image/store.img".into(),
            guest_json: "/nix/store/a-image/guest.json".into(),
        }
    }

    async fn check(initrd: &str) -> Result<(), BuildError> {
        let image = Path::new("/nix/store/a-image");
        ensure_image_files_in_closure(&store(), image, &files(initrd)).await
    }

    #[tokio::test]
    async fn image_files_from_its_references_are_accepted() {
        check("/nix/store/d-initrd/initrd").await.unwrap();
    }

    #[tokio::test]
    async fn image_file_from_the_host_or_another_store_path_is_refused() {
        for target in ["/var/lib/gradient-worker/x", "/nix/store/e-private/secret"] {
            let error = check(target).await.unwrap_err();
            assert_eq!(error.kind, BuildFailureKind::Permanent);
            assert!(error.to_string().contains(target), "{error}");
        }
    }
}
