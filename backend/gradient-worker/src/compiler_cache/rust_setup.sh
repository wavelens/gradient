# SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
#
# SPDX-License-Identifier: AGPL-3.0-only

useSavedCompilerFiles() {
  if ! command -v cargo >/dev/null || [ -n "${CRANE_BUILD_DEPS_ONLY:-}" ] ||
    [ "${installCargoArtifactsMode:-}" = use-symlink ]; then
    return 0
  fi
  rm -f "$compilerCacheFolder/compile-cache-untouched"
  local target="${CARGO_TARGET_DIR:-target}"
  if [ ! -d "$compilerCacheFolder/target" ]; then
    mkdir -p "$target"
    mv "$target" "$compilerCacheFolder/target"
  fi
  rm -rf "$target"
  mkdir -p "$(dirname "$target")"
  ln -s "$compilerCacheFolder/target" "$target"
  export NIX_ENFORCE_PURITY=0
  remove_saved_release_outputs
  remove_workspace_build_script_outputs
  replace_saved_executables_with_owned_copies
  setSourceFileTimes
  if [ -n "$compilerCacheIncremental" ]; then
    export CARGO_INCREMENTAL=1
  fi
}

remove_saved_release_outputs() {
  local profile
  while IFS= read -r -d '' profile; do
    find "$profile" -maxdepth 1 ! -type d -delete
    rm -rf "$profile-tmp"
  done < <(find "$compilerCacheFolder/target" -maxdepth 3 -name .fingerprint -printf '%h\0')
}

remove_workspace_build_script_outputs() {
  local -A isWorkspacePackage=()
  local name folder
  while IFS= read -r name; do
    isWorkspacePackage[$name]=1
  done < <(find "$NIX_BUILD_TOP" -name Cargo.lock ! -type d \
    ! -exec sh -c 'test -e "${1%/*}/.cargo-checksum.json"' _ {} \; -exec awk -F '"' '
      function printWorkspacePackage() {
        if (name != "" && !downloaded) print name
        name = ""
        downloaded = 0
      }
      /^\[/ { printWorkspacePackage() }
      /^name = / { name = $2 }
      /^source = / { downloaded = 1 }
      END { printWorkspacePackage() }' {} +)
  while IFS= read -r -d '' folder; do
    name="${folder##*/}"
    if [ -n "${isWorkspacePackage[${name%-*}]:-}" ]; then
      rm -rf "$folder/output" "$folder/out"
    fi
  done < <(find "$compilerCacheFolder/target" -path "*/build/*/output" -printf '%h\0')
}

# The linker mold changes the mode of an existing program and only the owner of a file can do that.
replace_saved_executables_with_owned_copies() {
  find "$compilerCacheFolder/target" -type f -perm /111 ! -user "$(id -u)" -print0 |
    xargs -0 -r -n 8 -P "${NIX_BUILD_CORES:-1}" bash -euc 'for file; do
      cp --preserve=mode,timestamps --reflink=auto -- "$file" "$file.copy"
      mv -f -- "$file.copy" "$file"
    done' _
}

setSourceFileTimes() {
  local list="$compilerCacheFolder/source-files" end="$compilerCacheFolder/build-end"
  local lists now earliest file firstBuild=""
  lists="$(mktemp -d -p "$compilerCacheFolder")"
  now="$(date +%s)"
  if [ -e "$end" ]; then
    earliest="$(($(stat -c %Y "$end") + 2))"
    now="$((now > earliest ? now : earliest))"
  fi
  mkdir "$lists/times"
  : >"$lists/links"
  if [ ! -e "$list" ]; then
    firstBuild=1
    : >"$list"
  fi
  (
    cd "$NIX_BUILD_TOP" || exit
    find . -lname "$compilerCacheFolder/target" -o -printf '%Ts\0%y\0%l\0%p\0' >"$lists/current"
    find . -type f -print0 | xargs -0 -r sha256sum -z >"$lists/hashes"
    awk -v RS='\0' -v ORS='\0' -v now="$now" -v firstBuild="$firstBuild" \
      -v saved="$list" -v current="$lists/current" -v links="$lists/links" -v folder="$lists/times" '
      function markChanged(path) {
        time[path] = now - 1
        changed[path]
      }
      function markFolderOf(path) {
        sub(/\/[^\/]*$/, "", path)
        if (path in time) markChanged(path)
      }
      function touchPackage(path) {
        do if ((path "/Cargo.toml") in time) { time[path "/Cargo.toml"] = now; return }
        while (sub(/\/[^\/]*$/, "", path))
      }
      FILENAME == saved {
        if (FNR % 3 == 1) seconds = $0
        else if (FNR % 3 == 2) known = $0
        else { savedTime[$0] = seconds; savedContent[$0] = known }
        next
      }
      FILENAME == current {
        if (FNR % 4 == 1) seconds = $0
        else if (FNR % 4 == 2) type = $0
        else if (FNR % 4 == 3) target = $0
        else { time[$0] = seconds; content[$0] = type target }
        next
      }
      { content[substr($0, 67)] = "f" substr($0, 1, 64) }
      END {
        if (firstBuild) {
          for (path in time) if (content[path] !~ /^d/) {
            package = path
            while (sub(/\/[^\/]*$/, "", package)) if ((package "/Cargo.toml") in time) {
              if (time[path] + 0 > newest[package] + 0) newest[package] = time[path] + 0
              break
            }
          }
          for (package in newest) time[package "/Cargo.toml"] = newest[package] + 1
        } else {
          for (path in time) {
            if (!(path in savedTime)) { markChanged(path); added[path] }
            else if (savedContent[path] != content[path] || content[path] == "f") markChanged(path)
            else time[path] = savedTime[path]
          }
          for (path in added) markFolderOf(path)
          for (path in savedTime) if (!(path in time)) markFolderOf(path)
          for (path in changed) touchPackage(path)
          for (path in savedContent)
            if (savedContent[path] ~ /^l/ && savedContent[path] != content[path]) print path > links
        }
        for (path in time) {
          print path > (folder "/" time[path])
          printf "%s%c%s%c%s%c", time[path], 0, content[path], 0, path, 0 > (saved ".new")
        }
      }' "$list" "$lists/current" "$lists/hashes"
    for file in "$lists"/times/*; do
      xargs -0 -r touch -h -d "@${file##*/}" -- <"$file"
    done
  )
  # Cargo's records contain the target of a symbolic link. A changed symbolic link can go unnoticed.
  if [ -s "$lists/links" ]; then
    find "$compilerCacheFolder/target" -mindepth 1 -delete
  fi
  mv "$list.new" "$list"
  rm -rf "$lists"
}

openCompilerFilePermissions() {
  touch "$compilerCacheFolder/build-end"
  find "$compilerCacheFolder" -user "$(id -u)" ! -type l -exec chmod a+rwX {} + || true
}

if [ -d "$compilerCacheFolder" ]; then
  touch "$compilerCacheFolder/compile-cache-untouched"
  if [ -d "$compilerCacheFolder/target" ]; then
    inheritCargoArtifacts() {
      rm -f "$compilerCacheFolder/compile-cache-untouched"
      echo "using the saved compiler files"
    }
  fi
  preBuildHooks+=(useSavedCompilerFiles)
  exitHooks+=(openCompilerFilePermissions)
  failureHooks+=(openCompilerFilePermissions)
fi
