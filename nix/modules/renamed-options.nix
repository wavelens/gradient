/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, options, ... }: let
  option = path: [ "services" "gradient" ] ++ path;
  removed = path: lib.mkRemovedOptionModule (option path);

  removedStateOptions = [
    { path = [ "tasks" "*" "wildcard" ]; isRemoved = lib.isString; reason = "the comma-separated string became a list of patterns, such as [ \"packages.x86_64-linux.*\" ]"; }
  ];

  findDefinitionPathsMatchingPattern = isRemoved: value: pattern:
    let
      key = lib.head pattern;
      rest = lib.tail pattern;
      prefixed = name: child: map (path: [ name ] ++ path) (findDefinitionPathsMatchingPattern isRemoved child rest);
    in
    if pattern == [ ] then lib.optional (isRemoved value) [ ]
    else if key == "*" && lib.isAttrs value then lib.concatLists (lib.mapAttrsToList prefixed value)
    else if key == "*" && lib.isList value then lib.concatLists (lib.imap0 (index: prefixed (toString index)) value)
    else if lib.isAttrs value && value ? ${key} then prefixed key value.${key}
    else [ ];
in {
  imports = [
    (removed [ "s3" "enable" ] "Set services.gradient.storage.backend = \"s3\" to store NAR files in S3.")
    (removed [ "proto" "federate" ] "Set can_manage_workers = true on the worker registration of the proxy.")
    (removed [ "scheduler" "storageBacklogSecs" ] "Gradient's transfer limits don't depend on this option anymore. Builds with large uploads or downloads wait while too many other large transfers run. See the 2.2 upgrade notes.")
  ];

  config.assertions = lib.concatMap (def:
    lib.concatMap (r:
      map (path: let option = lib.concatStringsSep "." path; in {
        assertion = false;
        message = "Gradient removed the option `services.gradient.state.${option}' that was defined in ${def.file}: ${r.reason}.";
      }) (findDefinitionPathsMatchingPattern (r.isRemoved or (_: true)) def.value r.path)
    ) removedStateOptions
  ) options.services.gradient.state.definitionsWithLocations;
}
