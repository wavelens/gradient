/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ lib, options, ... }: let
  option = path: [ "services" "gradient" ] ++ path;
  removed = path: lib.mkRemovedOptionModule (option path);

  removedStateOptions = [ ];

  findDefinitionPathsMatchingPattern = value: pattern:
    let
      key = lib.head pattern;
      rest = lib.tail pattern;
      prefixed = name: child: map (path: [ name ] ++ path) (findDefinitionPathsMatchingPattern child rest);
    in
    if pattern == [ ] then [ [ ] ]
    else if key == "*" && lib.isAttrs value then lib.concatLists (lib.mapAttrsToList prefixed value)
    else if key == "*" && lib.isList value then lib.concatLists (lib.imap0 (index: prefixed (toString index)) value)
    else if lib.isAttrs value && value ? ${key} then prefixed key value.${key}
    else [ ];
in {
  imports = [ ];

  config.assertions = lib.concatMap (def:
    lib.concatMap (r:
      map (path: let option = lib.concatStringsSep "." path; in {
        assertion = false;
        message = "Gradient removed the option `services.gradient.state.${option}' that was defined in ${def.file}: ${r.reason}.";
      }) (findDefinitionPathsMatchingPattern def.value r.path)
    ) removedStateOptions
  ) options.services.gradient.state.definitionsWithLocations;
}
