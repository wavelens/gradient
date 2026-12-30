/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ flake, attributePaths, packages }:
let
  try = e: let r = builtins.tryEval e; in if r.success then r.value else null;
  isDrv = v: builtins.isAttrs v && (v.type or null) == "derivation" && v ? drvPath;
  nested = v:
    let v' = try v; in
    if isDrv v' then [ v' ]
    else if builtins.isList v' then builtins.concatMap nested v'
    else [ ];
  node = d: { key = try (builtins.unsafeDiscardStringContext d.drvPath); inherit d; };
  nodes = ds: builtins.filter (n: n.key != null) (map node ds);
  next = n: nodes (builtins.concatMap nested (builtins.attrValues (n.d.drvAttrs or { })));
  at = path: builtins.foldl' (v: k: if v == null then null else try (v.${k} or null)) flake path;
  packageSets = system: map (i: i.legacyPackages.${system} or { }) (builtins.attrValues (flake.inputs or { }));
  json = v:
    let s = try (builtins.toJSON v); in
    if s == null then null else builtins.unsafeDiscardStringContext s;
  startsWith = prefix: text: builtins.substring 0 (builtins.stringLength prefix) text == prefix;
  storePrefix = "${builtins.storeDir}/";
  nixpkgsPathFromMkDerivationFile = file:
    let
      pathInStore = builtins.substring (builtins.stringLength storePrefix) (-1) file;
      source = builtins.match "([^/]+)/pkgs/stdenv/generic/default\\.nix" pathInStore;
    in
    if startsWith storePrefix file && source != null then "${storePrefix}${builtins.head source}" else null;
  mirrorsFile = root: "${root}/pkgs/build-support/fetchurl/mirrors.nix";
  mirrorsOf = root: if root != null && builtins.pathExists (mirrorsFile root) then import (mirrorsFile root) else { };
  isMirrorAddress = address: builtins.isString address && startsWith "mirror://" address;
  resolveMirrorAddress = root: address:
    let
      parts = builtins.match "mirror://([^/]+)/(.*)" address;
      hosts = try ((mirrorsOf root).${builtins.head parts} or null);
      isSecure = host: builtins.isString host && startsWith "https://" host;
      secureHosts = if builtins.isList hosts then builtins.filter isSecure hosts else [ ];
      host = builtins.head secureHosts;
      separator = if builtins.match ".*/" host == null then "/" else "";
    in
    if !isMirrorAddress address then [ address ]
    else if parts == null || secureHosts == [ ] then [ ]
    else [ "${host}${separator}${builtins.elemAt parts 1}" ];

  row = n:
    let
      m = n.d.meta or { };
      src = n.d.src or null;
      stdenv = try (n.d.stdenv or null);
      builderFile = if builtins.isAttrs stdenv then (builtins.unsafeGetAttrPos "mkDerivation" stdenv).file or "" else "";
      nixpkgsRoot = nixpkgsPathFromMkDerivationFile builderFile;
      sourceUrls = src.urls or (if src ? url then [ src.url ] else [ ]);
    in
    {
      drv_path = n.key;
      license_json = json (m.license or null);
      homepage = json (m.homepage or null);
      source_urls = json (builtins.concatMap (resolveMirrorAddress nixpkgsRoot) sourceUrls);
      source_urls_without_mirrors = json (builtins.filter (url: !isMirrorAddress url) sourceUrls);
      cpe = json (m.identifiers.cpe or null);
      purls = json (m.identifiers.purls or [ ]);
      pname = json (n.d.pname or null);
      src_path = json (src.outPath or null);
      nixpkgs_source_store_path = json nixpkgsRoot;
    };
in
{
  derivations_by_request = map (path: nested (at path)) attributePaths
    ++ builtins.concatMap
    (q: builtins.concatMap
      (set: map (name: nested (set.${name} or null)) q.names)
      (packageSets q.system))
    packages;
  describe_with_dependencies = derivations:
    map row (builtins.genericClosure { startSet = nodes derivations; operator = next; });
}
