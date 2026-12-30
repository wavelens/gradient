<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Publish SBOMs for the Cyber Resilience Act

Releases of a product get their own software bill of materials (SBOM). Customers can download signed SBOM files from a public page.

The Cyber Resilience Act (CRA) is a law of the European Union for products with digital elements. Manufacturers must keep an SBOM of each product. These duties apply from 11 December 2027. The obligation to report actively exploited vulnerabilities already applies since 11 September 2026. The German guideline BSI TR-03183-2 is a list of the fields for such a file. SBOM files of releases use version 2.1.0 of this guideline.

!!! note "No Legal Advice"
    This page describes functions of Gradient and is no legal advice.

**Requirements:**

- A [task](../concepts/projects-and-tasks.md) with the packages of the product
- A [cache](../concepts/caches.md) with the build outputs and write access for the project
- The permission `editProducts`, part of the role [Write](../ui/members-and-roles.md#project-roles)
- A [connection to the Git host](gitea.md#git-host-connections) for releases from Git tags

| Person | Work | Access |
|---|---|---|
| Maintainer | Create products and releases, answer questions, publish | `editProducts` |
| Member | Read releases and questions, download files | `viewProject` |
| Administrator | Declare the manufacturer, products and API keys in the [state file](../concepts/declarative-state.md) | Server configuration |
| CI job | Create, check and publish a release | API key with `editProducts` |
| Customer | Download files and check signatures | Customer link, no account |

## 1. Set the Manufacturer

Published files need a manufacturer. The key of a signing cache can add a [signature](#signature-check). The project needs a subscription with write access to this cache.

=== "UI"

    1. Open **Settings -> SBOM** of the project.
    2. Fill in **Company** and **Email or website**. The customer page can show the **Security contact**.
    3. Paste a **PGP public key** to receive encrypted vulnerability reports. The customer page can show the key next to the security contact. SBOM files never contain the key.
    4. Choose a **Signing cache**. This field needs the permission `manageProjectSettings`.
    5. Click **Save Changes**.

=== "Declarative"

    ```nix
    services.gradient.state.projects.acme.sbom.manufacturer = {
      name = "ACME GmbH";
      contact = "https://acme.example.com";
      security_contact = "security@acme.example.com";
      report_encryption_key = builtins.readFile ./security.asc; # (1)!
      signing_cache = "main";
    };
    ```

    1.  `gpg --armor --export security@acme.example.com > security.asc` can write this file.

## 2. Create a Product

A product is a group of packages that customers receive together.

=== "UI"

    1. Click **Releases** on the task page, then **New release**.
    2. Enter the **Product** name and select its packages.
    3. Fill in **Create a release for every tag that matches**, for example `v*`.
    4. Fill in **Check the next release on branch**, for example `main`. Questions can then appear days before the release.
    5. Enter a **Version** and click **Create release**.
    6. Open the **Settings** of the product, turn on **Public customer page** and click **Save Changes**.

=== "Declarative"

    ```nix
    services.gradient.state.tasks.gateway = {
      # ...
      products = [
        {
          name = "gateway";
          packages = [ "packages.x86_64-linux.gateway" ];
          tag_patterns = [ "v*" ];
          next_release_branch = "main";
          public_page = true;
        }
      ];
      triggers = [
        {
          type = "reporter_push"; # (1)!
          config = {
            branches = [ "main" ];
            tags = [ "v*" ];
          };
        }
      ];
    };
    ```

    1.  Tags need a [push trigger](../concepts/triggers.md) with a matching filter. Polling can't build tags.

## 3. Create a Release

| Way | Use for |
|---|---|
| Git tag | All releases with a matching tag. Tag `v2.5.0` can create release `2.5.0`. |
| **New release** | Finished builds without a tag. Choose the build in **Built from**. |
| [CI job](#6-publish-from-ci) | Release pipelines outside Gradient |

Gradient can read licenses, creators, checksums and lock files from the build. The release then has the status **Complete** or a number of open questions. The status **Incomplete** means that no question is open, but at least one store path of the release has no known package.

Every product of every task appears on the **Releases** page, with the latest release, the next release and the number of questions to fix. Products that need fixes appear first. Use the **Releases** button on the project page to reach the **Releases** page after products exist.

## 4. Answer the Questions

Open questions are in the tab **To fix**, in groups. Questions of one kind can share one answer.

| Group | Answer |
|---|---|
| **Manufacturer** | Company name with an email address or a website |
| **Missing license**, **Product license** | A license from the SPDX list, or an own license with its text |
| **Missing creator** | Name with an email address or a website |
| **Missing version** | The version, or **It has no version** |
| **Unknown contents** | The packages inside a file or program, see [Unknown Lock Files](#unknown-lock-files) |
| **Checksum missing** | No answer possible. Store the output in a cache of the project and click **Read again**. |
| **Software not delivered** | Programs that customers install on their own, such as a database. Required programs also need a license and a creator, like every other package. |
| **Source not available** | **Upload an SBOM**, **Type the packages** or **No other packages** |
| **Added packages to check** | **Still the same** or **Change the list** |
| **Corrected values to check** | The earlier answer or **Another value** |
| **Libraries inside programs** | The libraries in the program, from a list, or **None of these** |

- **Accept**: The Accept button can save the suggestions for a group. Questions with different suggestions stay in the list. One example is a license from the license text and another license from nixpkgs.
- **Same Answer**: The button **Answer selected** can save one answer for all selected questions of a group.
- **Range Selection**: Hold Shift while clicking a checkbox, or press Shift+Space, to select all rows from the last clicked one.
- **Suggested Answers**: Every suggestion shows its source. Programs in documentation or test folders of the source get the suggestion **No other packages**. Windows programs in the source can get the same suggestion when a package doesn't provide a Windows program.
- **Unused Lock Files**: Lock files in the source get the suggestion **Ignore the lock file** when the build could not fetch any of those packages. The build cannot access the network. Packages need to come from dependencies or package sources. Unread sources and packages from the project's own repository get no suggestion.
- **Shared Questions**: Packages from the same source share one question for the license, the creator and the static libraries. Gradient can store the answer for each of these packages.
- **Libraries inside Programs**: The static libraries that were available in the build appear in the list. The program doesn't need to include all of them. Only libraries from the suggestion or a previous answer get a checkmark in an open form. Choose **None of these** for a program without any of them. Unread libraries carry a **could not be read** note.
- **Date as Version**: Packages without a version show the date when Gradient first stored them. The guideline wants the file date, but all files in a Nix store have the date 1970.
- **Scope of an Answer**: The text beside **Save and next** names the releases that get the answer. Most answers apply to **All products of this project**. The product license and changes to the package list apply to one release and to later releases below the next existing version. One example is **This release and later versions below 3.0.0**.
- **Order of Versions**: Pre-releases are lower than the final version. Known names are `alpha`, `beta`, `canary`, `dev`, `milestone`, `next`, `nightly`, `pre`, `preview`, `rc` and `snapshot` and the short forms `3.0.0a1`, `3.0.0b1`, `3.0.0c1` and `3.0.0-M1`.
- **Later Releases**: New releases reuse the answers for the same package. Questions appear again after changes, for example a new license text.
- **Public Package Look-up**: Use the button **Look up public packages** to query deps.dev for missing licenses and creators of npm and Cargo packages. The creator is the owner of the source repository. The suggestion names this repository. Requests for npm packages carry only the SHA-512 checksum from the lock file. Requests for crates from crates.io carry the name and version. Requests for npm packages from the public registry without a checksum also carry the name and version. Requests never carry the name of an npm package with a scope such as `@acme/tool`, because the package can be private. Server admins can configure another server with the same API via `GRADIENT_SBOM_LICENSE_API_ADDRESS`. Set an empty value to disable lookup.
- **Wrong Values**: The tab **All packages** has every value and a button for changes. Use **Not part of the product** to remove a package from the SBOM.
- **Vulnerability Scanners**: Scanners detect packages by CPE or package registry address. Use the filter **Without CPE or registry** in the **All packages** tab to list packages that have neither. Incomplete CPEs such as `cpe:hello` count as missing. The exported files do not include them. Enter a CPE on the package page.

### Unknown Dependencies

Exported files mark the dependencies of a package as unknown if no dependency list is present. These packages have unknown dependencies.

- Packages found inside a program file without the names of their dependencies
- Packages from a lock file that doesn't list dependencies
- Packages that a person added by hand
- Programs that are not delivered with the product
- Packages that need store paths missing from every project cache, or store paths that belong to no package
- Packages from an uploaded SBOM that doesn't list all their dependencies

The release page can show their count next to the status. Click the number to list these packages. Each package page can show the reason. The status can still be **Complete** because no question is open. The German BSI guideline TR-03183-2 can permit this information in an SBOM.

### Unknown Lock Files

Gradient can't read every format of lock files. Unknown files appear as questions in **Unknown contents**.

| Answer | Use for |
|---|---|
| **Use the lock file next to it** | Programs with a lock file for their contents |
| **Choose the columns** | Text files with one package per line |
| **Upload a reader** | Every other format, with a WebAssembly program |
| **Upload an SBOM** | CycloneDX or SPDX files from a supplier. The form can show the product and the number of packages before saving. |
| **Type the packages** | Short lists |
| **No other packages** | One piece of software without other packages |

A lock file reader can answer such questions for the whole project. Programs can start from the template in [Export a Software Bill of Materials](sbom.md#3-add-a-lock-file-reader).

=== "UI"

    1. Open **Settings -> SBOM** of the project and click **Add reader** under **Lock file readers**.
    2. Fill in **For files named**.
    3. Choose the columns of a sample file, or upload a program with **Choose program**.
    4. Test the program with **Choose sample file** before saving. The dialog can show the packages, the unread lines or the error of the program.

=== "Declarative"

    ```nix
    services.gradient.state.projects.acme.sbom.lock_file_parsers = [
      {
        name = "Firmware list";
        file_pattern = "firmware.lock";
        settings = { # (1)!
          separator = "whitespace";
          columns = [ "name" "version" "license" ];
          comment_prefixes = [ "#" ];
        };
      }
    ];
    ```

    1.  Set `wasm_path = ./lock_file_reader.wasm;` instead of `settings` for a WebAssembly program.

## 5. Publish the SBOM

Click **Publish** on the release page.

- **Missing Data**: A publication with open questions needs a reason. A release also needs a reason if one of its store paths has no known package. Customers see the reason in the file and on the customer page. The product setting **Only publish when nothing is missing** can forbid such files.
- **Changes**: The dialog can list every package that was added, removed, or changed since the last published SBOM. A release's first SBOM can include a comparison with the previous release. The same list is also available in the **Published versions** tab. Select another published version of the product under **Compare with** to compare with that version.
- **Updates**: Click **Publish update** after changed answers. New files get the next number and old files stay available. **Publish updates** on the releases page can publish all changed releases together.
- **New Questions**: An update of Gradient, a new lock file reader or another build can add questions to a published release. The release page can show the number of new questions since the last SBOM.
- **Fixed Version**: A version can't change after the first publication. Published SBOMs can't be deleted.
- **Git Host**: Published files can also appear in the [GitHub release](github.md#release-files).

### Customer Page

Copy the address of the public page from **Customer link** in the product settings. Visitors need no account, even for a private project. They see all published releases with CycloneDX files, SPDX files, signatures and the security contact.

Incomplete releases show the reason and the number of open questions from the time of publishing.

Use **Hide from customer page** in the menu of a release to remove the release from the page. Members can still download the files.

## 6. Publish from CI

CI jobs log in with an API key of the project. The key needs the permission `editProducts`.

=== "CLI"

    ```sh
    gradient --project acme project api-keys create release-ci --permission editProducts
    ```

=== "Declarative"

    ```nix
    services.gradient.state.api_keys.release-ci = {
      owned_by = "project:acme";
      projects.acme = [ "editProducts" ];
      key_file = "/var/lib/gradient-secrets/release-ci-key"; # (1)!
    };
    ```

    1.  [`gradient generate apikey`](../concepts/declarative-state.md#api-key-files) can create the token and the content of this file.

The job needs a Git checkout of the release and the [CLI](../reference/cli.md#install).

```sh
export GRADIENT_SERVER=https://gradient.example.com
export GRADIENT_TOKEN="$RELEASE_CI_TOKEN" # (1)!

gradient --task acme/gateway sbom create gateway 2.5.0 --wait # (2)!
gradient --task acme/gateway sbom publish gateway 2.5.0 --wait
gradient --task acme/gateway sbom download gateway 2.5.0 --format cyclonedx
gradient --task acme/gateway sbom download gateway 2.5.0 --format spdx
```

1.  Store the token from the step above as a secret of the CI system.
2.  Products with a tag pattern can omit this line.

| Exit code | Meaning |
|---|---|
| `0` | Success |
| `1` | Failure, such as an unknown product or a release from another commit |
| `2` | Wrong arguments, or no Git checkout and no `--commit` |
| `3` | Not logged in, or the server rejected the API key |
| `6` | Open questions. `--allow-missing "<reason>"` can publish the file with a reason. Products with **Only publish when nothing is missing** still end with this code. |
| `7` | The build or the reading of the packages is not finished |

All commands and options are in the [CLI reference](../reference/cli.md).

## 7. Monitor Published Releases

The CRA requires manufacturers to address vulnerabilities in released products during the support period. SBOM files list packages, not vulnerabilities. [Dependency-Track](https://dependencytrack.org) can compare the packages in every uploaded SBOM against vulnerability databases on a schedule. CycloneDX 1.6 files need Dependency-Track 4.11.4 or later.

Create an API key in Dependency-Track under **Administration** > **Access Management** > **Teams**. Assign the `BOM_UPLOAD` and `PROJECT_CREATION_UPLOAD` permissions to the team. Add the upload to the CI job after `sbom publish`.

```sh
RESULT="$(gradient --json --task acme/gateway sbom download gateway 2.5.0 \
  --format cyclonedx --replace-existing)" || { printf '%s\n' "$RESULT"; exit 1; }
SBOM_FILE="$(printf '%s\n' "$RESULT" | jq -r .message.path)" # (1)!
curl -sS --fail-with-body -X POST "https://dependency-track.example.com/api/v1/bom" \
  -H "X-Api-Key: $DEPENDENCY_TRACK_API_KEY" \
  -F "autoCreate=true" -F "projectName=gateway" -F "projectVersion=2.5.0" \
  -F "bom=@$SBOM_FILE" # (2)!
```

1.  File names include the SBOM number. `jq` can read the name from the command output. Failed downloads produce an error message and stop the job.
2.  Store the API key of Dependency-Track as a secret of the CI system.

- **Releases**: Releases get their own project version in Dependency-Track. New SBOM uploads for the same release replace the package list of that release.
- **Upload Status**: CI jobs can end before Dependency-Track can process the file. The upload output is a JSON object containing `token`. The address `/api/v1/event/token/<token>` can show the progress. Version 5 returns `status` with `COMPLETED` or `FAILED`. Version 4 returns only `processing`. The value `false` means the end of processing, not its success. The project page in Dependency-Track must then show the packages.
- **Affected Releases**: Open **Component Search** in Dependency-Track and enter a package. The results list all releases that contain the package.
- **Undetected Packages**: Dependency-Track can't match packages without CPE or a registry address. The filter **Without CPE or registry** from [Answer the Questions](#4-answer-the-questions) can list these packages.

## Verify Deployment

The release page now shows the status **Published** instead of the button **Publish**. The customer link must open without a login. The CycloneDX CLI can check the file against the schema.

```sh
nix shell nixpkgs#cyclonedx-cli -c cyclonedx validate --input-file gateway-2.5.0-sbom-1.cdx.json
```

Downloaded file names include the version and the SBOM number. The name for SBOM 2 looks like `gateway-2.5.0-sbom-2.cdx.json`. Files on the release page of the Git host carry no number, because the latest SBOM replaces them there.

### Signature Check

Signed files have a second file with the ending `.sig`. The customer page shows the **Public key** of the newest release. For each release under **Other releases**, click **Signature** to see its key. Compare the key with the key on the website of the manufacturer.

=== "Gradient CLI"

    [Install the CLI](../reference/cli.md#install) first. The check needs no account and no server.

    ```sh
    gradient sbom verify gateway-2.5.0-sbom-1.cdx.json gateway-2.5.0-sbom-1.cdx.json.sig --key "gradient.example.com-main:<base64>"
    ```

=== "OpenSSL"

    This way needs OpenSSL 3. LibreSSL, the `openssl` command of macOS, can't check these signatures.

    ```sh
    KEY="gradient.example.com-main:<base64>"
    printf 'MCowBQYDK2VwAyEA%s' "${KEY#*:}" | base64 -d > key.der # (1)!
    cut -d: -f2 gateway-2.5.0-sbom-1.cdx.json.sig | base64 -d > signature.bin
    openssl pkeyutl -verify -pubin -inkey key.der -keyform DER -rawin \
      -in gateway-2.5.0-sbom-1.cdx.json -sigfile signature.bin
    ```

    1.  OpenSSL needs this prefix for an Ed25519 public key.

Signatures are valid only for the exact bytes of the file. Edited or reformatted files fail the check.

## Retention

- **Published Files**: Gradient doesn't delete published files on its own. They stay in the database and are part of its [backup](back-up-and-restore.md).
- **Ten Years**: Manufacturers keep technical documentation for at least ten years after the product was placed on the market, or for the support period if that is longer. Keep the project and backups of the database for that time.
- **Deletion**: Releases and products with a published SBOM can't be deleted. Deletions of tasks or projects need a confirmation with the number of published SBOMs.
- **Builds**: Evaluations of releases survive garbage collection. Other evaluations follow the task option `keep_evaluations`.

## SBOM Fields

The CRA wants a common, machine-readable format with at least the direct dependencies of the product. The guideline wants more fields and all dependencies.

| Field | CycloneDX 1.6 | SPDX 3.0.1 |
|---|---|---|
| Creator of the SBOM | `metadata.manufacturer` | `createdBy` |
| Date | `metadata.timestamp` | `created` |
| Address of the SBOM | `serialNumber`, `version` | `spdxId` of the `software_Sbom` |
| Creator of a package | `manufacturer` | `originatedBy` |
| Name and version | `name`, `version` | `name`, `software_packageVersion` |
| File name | `bsi:component:filename` | `name` of the `software_File` |
| Dependencies | `dependencies`, `compositions` | `dependsOn`, `contains`, `completeness` |
| License | `licenses` | `hasConcludedLicense` |
| License from the creator | `gradient:declaredLicense` | `hasDeclaredLicense` |
| SHA-512 of delivered files | `externalReferences` of type `distribution` | `verifiedUsing` |
| Executable, archive, structured | `bsi:component:executable`, `bsi:component:archive`, `bsi:component:structured` | `software_additionalPurpose` |
| Source code address | `externalReferences` of type `source-distribution` | `sourceArtifact` |
| Package URL and CPE | `purl`, `cpe` | `packageUrl`, `cpe23` |

Known vulnerabilities are not part of the files. The guideline doesn't allow them in an SBOM.

## Next steps

- [Export a Software Bill of Materials](sbom.md): files of single builds and lock file readers
- [Members and Roles](../ui/members-and-roles.md): permissions of a project
- [Declarative State](../reference/state.md): every option for products and SBOM settings
- [Connect GitHub](github.md): releases and files on GitHub
