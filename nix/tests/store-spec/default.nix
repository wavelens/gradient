/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

{ pkgs, lib, daemon }:
let
  inherit (lib) mapAttrs foldl' concatMap attrNames attrValues elem all recursiveUpdate splitString;

  defaultTiming = {
    seed = 1;
    scale = 1.0;
    buildMs = { dist = "lognormal"; median = 40; p99 = 800; };
    chunkMs = { dist = "uniform"; min = 0; max = 3; };
    chunkBytes = 65536;
  };

  defaultNode = id: {
    name = id;
    deps = [ ];
    requiredSystemFeatures = [ ];
    preferLocalBuild = false;
    allowSubstitutes = true;
    fixedOutput = false;
    download = false;
    sameAs = null;
    outputs.out = { };
    build = {
      durationMs = null;
      outcome = "success";
      failStatus = "PermanentFailure";
      log = [ "building ${id}" ];
    };
    present = { workers = [ ]; cache = false; };
  };

  defaultOutput = { size = 4096; references = [ ]; products = [ ]; exportToCache = true; };

  fail = msg: throw "store-spec: ${msg}";

  refNode = r: builtins.head (splitString "." r);

  closure = spec: id:
    let go = seen: i: if elem i seen then seen else foldl' go (seen ++ [ i ]) spec.derivations.${i}.deps;
    in go [ ] id;

  isNodeCached = spec: id:
    let node = spec.derivations.${id};
    in node.present.cache || (node.sameAs != null && spec.derivations.${node.sameAs}.present.cache);

  references = node: concatMap (o: o.references) (attrValues node.outputs);

  inputClosure = spec: node:
    let
      inherit (import ./derivations.nix spec) requestedOutputs;
      refsOf = r: let parts = splitString "." r; in spec.derivations.${builtins.elemAt parts 0}.outputs.${builtins.elemAt parts 1}.references;
    in
    map (e: e.key) (builtins.genericClosure {
      startSet = map (key: { inherit key; }) (concatMap (d: map (o: "${d}.${o}") (requestedOutputs node d)) node.deps);
      operator = e: map (key: { inherit key; }) (refsOf e.key);
    });

  checkNode = spec: id: node:
    let
      ids = attrNames spec.derivations;
      inputs = inputClosure spec node;
      depsKnown = all (d: elem d ids || fail "${id}: unknown dep ${d}") node.deps;
      refsInClosure = all (r: refNode r == id || elem r inputs || fail "${id}: reference ${r} is outside the closure of its inputs") (references node);
      fodShape = !node.fixedOutput
        || (attrNames node.outputs == [ "out" ] && node.outputs.out.references == [ ] && node.outputs.out.products == [ ])
        || fail "${id}: a FOD has one output `out` without references or products";
      workersClosed = all (r: all (w: elem w spec.derivations.${refNode r}.present.workers) node.present.workers
        || fail "${id}: present.workers not closed under ${r}") (references node);
      cacheClosed = all (r: !node.present.cache || isNodeCached spec (refNode r)
        || fail "${id}: present.cache not closed under ${r}") (references node);
      twin = spec.derivations.${node.sameAs} or (fail "${id}: sameAs names unknown node ${node.sameAs}");
      twinShape = node.sameAs == null
        || (twin.sameAs == null && twin.fixedOutput == node.fixedOutput && attrNames twin.outputs == attrNames node.outputs)
        || fail "${id}: a twin matches a node that is no twin itself, in kind and output names";
    in
    depsKnown && refsInClosure && fodShape && workersClosed && cacheClosed && twinShape;

  validate = spec:
    let
      ids = attrNames spec.derivations;
      nodesValid = all (id: checkNode spec id spec.derivations.${id}) ids;
      acyclic = all (id: !(elem id (concatMap (closure spec) spec.derivations.${id}.deps)) || fail "cycle through ${id}") ids;
      entriesKnown = all (e: elem e ids || fail "unknown entry point ${e}") spec.entryPoints;
    in
    assert nodesValid && acyclic && entriesKnown; spec;

  withDefaults = raw: raw // {
    system = raw.system or "x86_64-linux";
    timing = recursiveUpdate defaultTiming (raw.timing or { });
    entryPoints = raw.entryPoints or (attrNames raw.derivations);
    loopCount = raw.loopCount or 0;
    commonLoopCount = raw.commonLoopCount or 0;
    derivations = mapAttrs
      (id: node:
        let merged = recursiveUpdate (defaultNode id) node;
        in merged // {
          fixedOutput = merged.fixedOutput || merged.download;
          outputs = mapAttrs (_: o: defaultOutput // o) merged.outputs;
        })
      raw.derivations;
  };

  normalize = raw: if raw ? name then validate (withDefaults raw) else fail "every spec needs a name";

  resolve = raw:
    let
      spec = normalize raw;
      built = import ./derivations.nix spec;
      outPath = id: o: builtins.unsafeDiscardStringContext built.drvs.${id}.${o}.outPath;
      refPath = r: let parts = splitString "." r; in outPath (builtins.elemAt parts 0) (builtins.elemAt parts 1);
      resolveNode = id: node: node // {
        drvPath = builtins.unsafeDiscardStringContext built.drvs.${id}.drvPath;
        fodContent = if node.fixedOutput then built.fodContent id else null;
        inherit (spec) timing;
        outputs = mapAttrs (o: out: out // { path = outPath id o; references = map refPath out.references; }) node.outputs;
      };
    in
    spec // { derivations = mapAttrs resolveNode spec.derivations; };

  toFlake = raw:
    let spec = normalize raw;
    in pkgs.runCommand "store-spec-flake-${spec.name}" { __structuredAttrs = true; } ''
      mkdir -p $out
      cp ${./derivations.nix} $out/derivations.nix
      echo '{"nodes":{"root":{}},"root":"root","version":7}' > $out/flake.lock
      cat > $out/store-spec.nix <<'EOF'
      ${lib.generators.toPretty { } spec}
      EOF
      cat > $out/flake.nix <<'EOF'
      {
        outputs = _:
          let
            spec = import ./store-spec.nix;
            built = import ./derivations.nix spec;
            inherit (builtins) add foldl' genList seq;
            loop = count: foldl' (total: _: foldl' add total (genList (i: i) 10000)) 0 (genList (i: i) (count / 10000));
            commonLoop = loop spec.commonLoopCount;
            entryPoint = id:
              let drv = built.drvs.''${id};
              in if spec.loopCount + spec.commonLoopCount == 0 then drv else drv // { drvPath = seq commonLoop (seq (loop (spec.loopCount + builtins.stringLength id)) drv.drvPath); };
          in
          {
            packages.''${spec.system} = builtins.listToAttrs (map (e: { name = e; value = entryPoint e; }) spec.entryPoints);
          };
      }
      EOF
    '';

  daemonNode = spec: id: node: lib.nameValuePair "${spec.name}/${id}"
    (removeAttrs node [ "deps" "requiredSystemFeatures" "preferLocalBuild" "allowSubstitutes" "sameAs" "download" ]);

  toDaemonConfig = raws: worker: pkgs.writeText "gradient-daemon-${worker}.json" (builtins.toJSON {
    inherit worker;
    timing = defaultTiming;
    derivations = foldl' (acc: spec: acc // lib.mapAttrs' (daemonNode spec) spec.derivations) { } (map resolve raws);
  });

  toUpstreamCache = raws: pkgs.runCommand "store-spec-upstream" { __structuredAttrs = true; } ''
    ${daemon}/bin/gradient-daemon mock cache-export \
      --spec ${toDaemonConfig raws "upstream"} \
      --secret-key-file ${./keys/upstream.sec} \
      --out $out
  '';

  toDownloads = raws: pkgs.linkFarm "store-spec-downloads" (concatMap
    (raw:
      let spec = resolve raw;
      in lib.mapAttrsToList (id: node: { name = "${spec.name}/${id}"; path = pkgs.writeText "${spec.name}-${id}" node.fodContent; })
        (lib.filterAttrs (_: node: node.download) spec.derivations))
    raws);
in
{
  inherit normalize resolve toFlake toDaemonConfig toUpstreamCache toDownloads;
  upstreamPublicKey = lib.fileContents ./keys/upstream.pub;
  presets = import ./presets.nix;
}
