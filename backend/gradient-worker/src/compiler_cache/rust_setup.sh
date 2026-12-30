# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

useSavedCompilerFiles() {
  if ! command -v cargo >/dev/null || [ -n "${CRANE_BUILD_DEPS_ONLY:-}" ]; then
    return 0
  fi
  local target="${CARGO_TARGET_DIR:-target}"
  if [ ! -d "$compilerCacheFolder/target" ]; then
    mkdir -p "$target"
    mv "$target" "$compilerCacheFolder/target"
  fi
  rm -rf "$target"
  mkdir -p "$(dirname "$target")"
  ln -s "$compilerCacheFolder/target" "$target"
  # The linker wrapper in nixpkgs rejects files outside the store and outside the build folder.
  export NIX_ENFORCE_PURITY=0
  setSourceFileTimes
  if [ -n "$compilerCacheIncremental" ]; then
    export CARGO_INCREMENTAL=1
  fi
}

setSourceFileTimes() {
  local top="$PWD" list="$compilerCacheFolder/source-files" lists firstBuild="" file
  case "${sourceRoot:-}" in
    "" | . | ./* | /*) ;;
    *) top="$NIX_BUILD_TOP/${sourceRoot%%/*}" ;;
  esac
  lists="$(mktemp -d)"
  mkdir "$lists/times"
  if [ ! -e "$list" ]; then
    firstBuild=1
    : >"$list"
  fi
  (
    cd "$top" || exit
    find . -name .git -prune -o -type f -printf '%Ts %p\0' >"$lists/current"
    find . -name .git -prune -o -type f -print0 | xargs -0 -r sha256sum -z >"$lists/hashes"
    awk -v RS='\0' -v ORS='\0' -v now="$(date +%s)" -v firstBuild="$firstBuild" \
      -v saved="$list" -v current="$lists/current" -v folder="$lists/times" '
      function touchPackage(path) {
        while (sub(/\/[^\/]*$/, "", path))
          if ((path "/Cargo.toml") in hash) { time[path "/Cargo.toml"] = now; return }
      }
      { separator = index($0, " "); first = substr($0, 1, separator - 1); rest = substr($0, separator + 1) }
      FILENAME == saved { path = substr(rest, 67); savedHash[path] = substr(rest, 1, 64); savedTime[path] = first; next }
      FILENAME == current { time[rest] = first; next }
      { hash[substr($0, 67)] = first }
      END {
        for (path in hash) {
          if (firstBuild) { if (path ~ /\/Cargo\.toml$/ && time[path] < 2) time[path] = 2 }
          else if (savedHash[path] == hash[path]) time[path] = savedTime[path]
          else { time[path] = now - 1; changed[path] }
        }
        for (path in savedHash) if (!(path in hash)) changed[path]
        for (path in changed) touchPackage(path)
        for (path in hash) {
          print path > (folder "/" time[path])
          print time[path] " " hash[path] "  " path > (saved ".new")
        }
      }' "$list" "$lists/current" "$lists/hashes"
    for file in "$lists"/times/*; do
      xargs -0 -r touch -d "@${file##*/}" -- <"$file"
    done
  )
  mv "$list.new" "$list"
  rm -rf "$lists"
}

openCompilerFilePermissions() {
  find "$compilerCacheFolder" -user "$(id -u)" ! -type l -exec chmod a+rwX {} + || true
}

if [ -d "$compilerCacheFolder" ]; then
  if [ -d "$compilerCacheFolder/target" ]; then
    inheritCargoArtifacts() { echo "using the saved compiler files"; }
  fi
  preBuildHooks+=(useSavedCompilerFiles)
  exitHooks+=(openCompilerFilePermissions)
  failureHooks+=(openCompilerFilePermissions)
fi
