<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Export a Software Bill of Materials

An SBOM is a list of the packages that build outputs need at runtime. That list can also include language packages compiled into the program, such as Rust crates and Go modules. Gradient can export the SBOM as a CycloneDX 1.6 JSON file for scanners and license audits.

**Requirements:**

- A build with the status `Completed` or `Substituted`
- A [cache](../concepts/caches.md) with the build outputs

## 1. Download the SBOM

=== "Task Page"

    Go to the task page. Find a package. Open its three-dot menu. Pick **SBOM**.

=== "Log Page"

    Builds on the log page have three-dot menus. Open one. Select **SBOM**.

=== "API"

    ```sh
    curl -sOJ -H "Authorization: Bearer $TOKEN" \
      "https://gradient.example.com/api/v1/builds/$BUILD_ID/sbom"
    ```

- The menu entry stays grey until the build has outputs.
- Public projects need no token.
- The file has no build tools such as compilers. List them with `?build_dependencies=true` in the URL or with `gradient builds sbom <ID> --build-dependencies` in the CLI. They have the scope `excluded`.
- Packages without a version show the date when Gradient first stored them.
- Releases of a product get their own SBOM with a signature and a page for customers. See [Publish SBOMs for the Cyber Resilience Act](cyber-resilience-act.md).

## 2. Read the Contents

| Field | Content |
|---|---|
| `metadata.component` | The packages of the build (including version and license). Builds that provide multiple packages include all of them in the name. |
| `components` | One entry for each package that the build outputs require at runtime. This entry contains the package's programs and archives as components of type `file`. |
| `licenses` | The license of the package as one SPDX expression with `acknowledgement: concluded`. Licenses that only the package itself states have `declared`. |
| `manufacturer` | The creator of the package with an email address or a website |
| `externalReferences` | The SHA-512 checksum of each program and the address of the package source code |
| `properties` | `nix:store_path` of the package and `gradient:complete` for the whole document |
| `dependencies` | The packages that each package needs at runtime |

Gradient reads licenses, authors and language packages from build outputs and package sources. Lock files such as `Cargo.lock` list the language packages of programs that don't carry their own package list.

!!! note "Incomplete SBOM"
    The property `gradient:complete` is `false` in these cases.

    - The store path of the runtime closure doesn't exist in the cache, or Gradient hasn't loaded that file yet.
    - A package has no known license or creator.
    - The program includes packages of a compiled language, but no package list and no lock file turned up.
    - A build had static libraries available and nobody selected the ones inside the program yet.

    Entries in `compositions` list packages that have incomplete or unknown dependencies.

!!! note "Python Inside a Program"
    Gradient can recognize programs packed with PyInstaller, PyOxidizer, zipapp, pex, shiv, or compressed Nuitka files from before version 4.4. The release page can show open questions about programs that lack a lock file for Python. Answers with an uploaded SBOM can fill this gap.

    Other packers, other forms of Nuitka and programs compressed with gzip stay undetected. The SBOM has no packages for these programs. Questions about them appear only for packages with Python as a direct build input.

## 3. Add a Lock File Reader

Built-in readers cover these lock files.

| Language | Lock files |
|---|---|
| Rust | `Cargo.lock` |
| Go | `modules.txt`, `go.sum` |
| JavaScript | `package-lock.json`, `npm-shrinkwrap.json`, `yarn.lock`, `pnpm-lock.yaml` |
| Python | `poetry.lock`, `uv.lock`, `requirements*.txt` |
| PHP | `composer.lock` |
| Ruby | `Gemfile.lock` |
| .NET | `packages.lock.json` |

Gradient can read only `requirements.txt` when the folder also has other `requirements*.txt` files, such as `requirements-dev.txt`. Questions about the other files then appear on the release page.

A project can add more lock file readers. A project reader replaces the built-in reader for the same file name.

| Reader | Use for |
|---|---|
| Columns | Text files with one package per line, with the name and version in fixed columns |
| WebAssembly program | Every other format |

The Gradient repository has a [template project](https://github.com/wavelens/gradient/tree/main/docs/examples/lock-file-reader) in Rust for a WebAssembly program.

```sh
git clone --depth 1 https://github.com/wavelens/gradient
cp -r gradient/docs/examples/lock-file-reader .
cd lock-file-reader
```

The template and the Rust crate `gradient-lockfile-reader` carry the AGPL-3.0-only license. Programs built with them fall under the same license. A program that doesn't use the crate can carry any license.

The template can load the file `custom.lock`, with one package per line. Change the function `read_packages` and the file name in `src/lib.rs` for another format.

Build the program and upload it to the project.

```sh
rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown
base64 -w0 target/wasm32-unknown-unknown/release/lock_file_reader.wasm \
  | jq -R '{name: "custom.lock", file_pattern: "custom.lock", wasm: .}' \
  | curl -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" --data @- \
      "https://gradient.example.com/api/v1/projects/$PROJECT/lock-file-parsers"
```

The dialog **Add reader** under **Settings -> SBOM** of the project can test a program before saving. Choose the program and then a sample file. The dialog can show the number of packages, the first 50 packages, the unread lines or the error of the program. A test has the same [limits](#limits) as a release. The server doesn't store the sample file.

Uploaded programs compile in a separate process with a time limit and a memory limit. Uploads that contain an import or exceed the limits get an HTTP 400 response. Responses name the import or the limit. The project can check one upload at a time. A second upload gets an HTTP 503 response with the `Retry-After` header during the first check. Programs have no access to files, network, or clock.

### Program Functions

Any language that can compile to WebAssembly works. Export `memory` and the functions below from the program.

| Function | Result |
|---|---|
| `alloc(length: i32) -> i32` | The address of a free memory region of this length. The server can write the file name and the file content there. |
| `parse(name: i32, name_length: i32, file: i32, file_length: i32) -> i64` | The address of the JSON output in the high 32 bits and its length in the low 32 bits. The arguments are the address and length of the file name and of the file content. |
| `file_names() -> i64` | Optional. A JSON list of file names that the program can read, in the same format as `parse`. The names are file pattern suggestions for the reader. |

### Program Output

```json
{
  "packages": [
    {
      "name": "ring",
      "version": "0.17.8",
      "license": "ISC",
      "author": "Brian Smith <brian@example.org>",
      "source": "https://github.com/briansmith/ring",
      "checksum": "sha256:c17fa4cb658e3583423e915b9f3acc01cceaee1860e33d59ebae66adc3a2dc0d",
      "dependencies": ["cc"]
    },
    { "name": "cc", "version": "1.2.0" }
  ],
  "records_dependencies": true,
  "unread_lines": [12]
}
```

| Output field | Value |
|---|---|
| `packages` | The packages in the file. |
| `records_dependencies` | Whether `dependencies` is complete for all packages. The default is `false`, and `false` means incomplete dependencies for every package in the file. |
| `has_no_versions` | Whether a version is absent from the file format. The default is `false`. All packages without a version appear as questions on the release page under that default. |
| `unread_lines` | Line numbers of lines the program couldn't read. Those become questions on the release page. |
| `error` | Text for the question on the release page after a failed read. Used in place of `packages`. |

`name` is the only required field of a package. Every other field is optional.

| Package field | Value |
|---|---|
| `name`, `version` | Name and version. |
| `ecosystem` | The package type from the package URL (such as `cargo`, `npm`, `pypi`). Without this field the type is `generic`. |
| `license`, `author` | License and creator. |
| `source` | The address of the source code of the package, or a local folder. Go modules without this field take the address from the module path. |
| `repository` | The web address of the source repository. This value can supply the author and source address if `author` and `source` are missing. |
| `checksum` | Checksum of the package file, with the algorithm in front. |
| `dependencies` | Names of the packages that this package needs, in the form `name` or `name@version`. |
| `optional_dependencies` | Names in the same form. A name without a package in the list has no effect. |

### Limits

These limits apply to built-in programs and uploaded programs. Files can become questions on the release page if they crash a program or exceed limits other than time. Files beyond the limits of the release share one question with a list of them. An answer or an uploaded SBOM can cover these files. The rest of the SBOM is still available.

| Limit | Value |
|---|---|
| Program size | 10 MiB |
| Compile time | 20 seconds of processor time |
| Memory for the compile | 1 GiB |
| Size of the compiled program | 64 MiB |
| Lock file size | 7 MiB |
| Time per file | 10 seconds |
| Memory | 256 MiB |
| Output size | 64 MiB |
| Packages per file | 250,000 |
| Time per reader and release | 60 seconds from the start of its first program. The wait for programs of other projects does not count. |
| Packages per release | 500,000, or 256 MiB in memory |

Results of completed files stay in a cache. The next visit to the release page can continue with the remaining files.

Release pages show a question for each file that programs spend more than 10 seconds on. Questions show this reason. Change the reader, enter packages manually, or upload an SBOM. The server can read the file again after 5 minutes, or right after a change to the program. Questions disappear after a successful read. Answers remain valid while the program is still too slow.

Uploaded programs run one at a time for each project on the server. The files stay unread while other programs keep the server busy, or after readers spend their 60 seconds on a release. The release page can list these files and mark the SBOM as incomplete. No questions about them appear. The next visit can read the remaining files.

## Verify Deployment

Browsers save `<derivation name>-sbom.cdx.json`. The CycloneDX CLI can validate that file against the schema.

```sh
nix shell nixpkgs#cyclonedx-cli -c cyclonedx validate --input-file hello-2.12.3-sbom.cdx.json
```

## Next steps

- [Publish SBOMs for the Cyber Resilience Act](cyber-resilience-act.md)
- [Caches](../concepts/caches.md)
- [API reference](../reference/api.md)
- [Projects and Tasks](../concepts/projects-and-tasks.md)
