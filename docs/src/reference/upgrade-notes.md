<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Upgrade Notes

The sections for each release deal only with admin work before, during and after an upgrade and with the changes users see. Release notes list new features.

## 2.2

### Upgrade Order

1. Stop all 2.1 servers.
2. Back up the database, secret files and state directory (see [Back Up and Restore](../guides/back-up-and-restore.md)). PostgreSQL needs to stay up for this. This backup is the only way back to 2.1. A backup taken before the stop lacks the work done in between.
3. Upgrade servers and workers at the same time. Workers need OpenSSH 10.0 or later.
4. Upgrade proxies last. New proxies reject servers and workers from the old release.

Many database migrations of this release stop the server start with an error after 5 seconds without a table lock. Another database connection can hold that lock, for example a backup in progress. End that connection and restart the server. The next start can continue with the failed migration.

### Minimum Polling Interval

- Polling triggers for repositories and Nix channels run at most once every 60 seconds by default. Saved triggers, state files and `gradient.toml` files with shorter intervals continue to work and poll every 60 seconds.
- Set `services.gradient.scheduler.minPollIntervalSecs` to poll more often (minimum 1 second).

### API Key Permissions per Project and Cache

- Database migrations move the project or cache that an API key was restricted to into new lists for each key. The scope of each existing key does not change.
- Use `projects.<name> = [ <permissions> ];` in place of `project = "<name>";` in `services.gradient.state.api_keys`. Add `caches.<name> = [ <cache permissions> ];` for caches. Option `project` is absent.
- CLI flags `--api-key-project` and `--cache` for `gradient logged-in-user api-keys create` and `gradient logged-in-user api-keys edit` no longer exist. Use `--project-permission <NAME:PERMISSIONS>` and `--named-cache-permission <NAME:PERMISSIONS>` instead.
- The REST API replaced the fields `project` and `cache` of an API key with the lists `projects` and `caches`. Each entry can hold a name and its own permissions. Requests that still send `project` or `cache` fail with status 400.
- API keys can belong to a project or a cache. These keys have no user.
- Database migrations give every role with `manageSshKey` the new project permission `manageProjectApiAndLoginKeys`. Project SSH login keys need `manageProjectApiAndLoginKeys`. Only SSH keys for repository clones by Gradient are in scope for `manageSshKey`.
- `owned_by` can accept `project:<name>` and `cache:<name>` in `services.gradient.state.api_keys`. Gradient can export keys without a user in that format.

### Derivation Column Renames

- The database migration renamed column `derivation.walked` to `derivation.inputs_recorded` and column `derivation.unwalked_inputs` to `derivation.unrecorded_input_closure_count`.
- Hand-written SQL queries and dashboards that read the old column names need the new names.
- The new report inspector can't open diagnostic reports from older releases.

### Derivation Files in the Database

- New `.drv` files now keep their text in a new database table, `derivation_text`. They no longer exist as NAR files in the NAR store.
- The database is the only place with these texts. Include the database in every backup, see [Back Up and Restore](../guides/back-up-and-restore.md). A new evaluation can create lost texts again.
- `.drv` files from older releases stay readable in the NAR store.
- A withdrawal of a `.drv` file from a cache can also end access to its text through that cache.
- Evaluations on a worker write `.drv` files to a RAM folder under `/dev/shm` instead of `/nix/store`. 10,000 files need about 60 MiB. When `/dev/shm` is full, new files go to the Nix store. The `eval.maxMemory` option doesn't count these files.
- Do not start an older release on the migrated database. The backup from before the upgrade is the only way back.
- Nix clients can send a `.drv` file over SSH again after an evaluation recorded the same file.
- Evaluations fail when their worker is not active in the project or in the team at the time of the report. Evaluations also fail when a team worker has a registration in the project, even an inactive one. Correct the registration or start the evaluation again on a different worker.

### Runtime Dependencies per Store Path

- The database migration moved runtime dependencies into the new table `store_path_reference`, with one row per reference between two store paths.
- Rows of the new table `path_closure_completeness` keep the count of missing references per store path.
- The migration dropped column `derivation_dependency.kind`. The rows left in `derivation_dependency` are build dependencies only.
- Hand-written SQL queries and dashboards that read `kind` fail and need a rewrite against the new tables.
- The whole migration is one transaction. A failed migration can leave the database unchanged.

### Exec Mount Owner

- The job can write to the mount as the `path` owner of the mount. It can't write as the `gradient-worker` user. virtiofsd on the host can show that owner to the guest as the `gradient` user and show other owners as `nobody`.
- Workers reject mounts without `readOnly` when root is the owner of `path` or in its group. Give the directory to another user and group, or set `readOnly`.

### Multiple Server Instances

- Multiple server instances can share one database. Refer to [Run Multiple Server Instances](../guides/multiple-server-instances.md).
- Stop all servers from the previous release before the first start of 2.2. Then start 2.2 on all hosts.
- New servers wait at startup as long as workers of the previous release still send metric samples. The wait can last up to 4 times `metrics.workerSampleIntervalSecs`, 60 seconds by default. New samples during that time can cause startup to fail with an error.
- All server instances need the same `services.gradient.state`. Server instances don't delete entries while other running server instances use different state files. Refer to [Same State File](../guides/multiple-server-instances.md#4-same-state-file).
- The entry for the local worker in the state file moved from `state.workers.local` to `state.local_worker`. Set overrides such as `services.gradient.state.local_worker.enable_exec = true` there.
- Exec jobs and imports count workers from all server instances. These jobs used to count only workers of the instance that ran the check.
- Draining can affect every server instance on the database. The database can keep the flag across restarts. Draining can remain on until superusers choose **Disable Draining**.

### Transfer Costs in the Build Score

- This release removed option `scheduler.storageBacklogSecs`. Hosts on NixOS that still set this option fail at evaluation time. Servers that start with the removed flag `--scheduler-storage-backlog-secs` stop immediately with an error about an unknown argument. Servers ignore `GRADIENT_SCHEDULER_STORAGE_BACKLOG_SECS` in the environment. Remove all three from the configuration.
- Builds with a large transfer now wait while too many other large transfers are due. Each second of storage time for those transfers also costs 1 point. The builds on the critical path never wait for transfers. Prioritized builds wait only for transfers of other prioritized builds. Uploads still in the queue of the storage also count. See [Transfer Limits](scheduler-policies.md#transfer-limits).
- Full transfer slots no longer lower the score of a build. The server can still limit the uploads at the same time with `upload.concurrency` and `upload.bytesBudget`.
- Two metrics changed meaning. Adjust any alerts that use them. The window for `gradient_storage_backlog_seconds{direction="upload"}` changed from 120 seconds to 20 seconds. The meaning of `gradient_builds_held_by_transfer_limit` changed to cover builds that `TransferLimitRule` can reject or lower below a score of 0.

### Worker Settings Check

- NixOS and nix-darwin builds now check worker settings with `gradient-worker --validate`. Invalid settings fail the system build. Use the `services.gradient.worker.validate` option to turn off this check.
- `exec.subnet.v4` and `exec.subnet.v6` need zero in every host bit. The worker can no longer accept `10.233.0.7/16`. Write `10.233.0.0/16` instead.
- End `exec.subnet.v6` with `0` or `::`. An example is `fd00:ec2:6::/64`.
- This release replaced `exec.noSwap` with `exec.useSwap`, off by default. Guests and the worker service no longer use swap. The kernel can kill guests and evaluations under memory pressure instead. Remove `exec.noSwap` from the configuration. Set `exec.useSwap = true` for the old behaviour. Workers without exec jobs keep swap available.
- Guest network filters now also drop the reserved ranges `192.0.0.0/24`, `192.0.2.0/24`, `198.18.0.0/15`, `198.51.100.0/24`, `203.0.113.0/24` and the Azure platform address `168.63.129.16`. Use `exec.allow.blockedGlobalIPv4Networks` to block more public networks.

### Simultaneous Evaluations

- The default of `services.gradient.worker.eval.maxConcurrent` changed from `1` to `null`. A worker can accept more evaluations as long as enough RAM and CPU cores are free and the subprocess pool is large enough. Refer to [Guard the Host](../guides/tune-evaluations.md#4-guard-the-host).
- Set `1` to keep one evaluation at a time. A numeric value can set a fixed limit and disable the checks of RAM and CPU cores.
- Workers with a running evaluation no longer take on a share of another evaluation. Workers with a value above `1` fall under this rule too. Split evaluations need at least 2 evaluation workers with no running evaluation.
- Memory limits of the worker's own service or container (cgroup v2 `memory.max`) apply to the memory guard. Automatic values for `system.minFreeRamMb` use this limit as total RAM with this limit below host RAM.

### Git Hashes

- Gradient can now evaluate, build and cache derivations with `outputHashMode = "git"`. The modules for workers on NixOS and nix-darwin enable the experimental Nix feature `git-hashing` for this. Enable the feature by hand on workers without the module.

### Content Addresses on Uploads

- Uploads from `gradient cache upload` now include the content address of store paths. Upgrade the server before the CLI. Old servers reject uploads of store paths with a content address, such as source files or `.drv` files.

### Worker Failures

- **Full disks:** Workers with less than 2 GiB of free disk space don't accept new jobs. The board worker page can display "disk full". Older workers continue to run and report no free disk space.
- **Failed attempts:** Builds that fail because of a worker go to a different worker on the next attempt. The first worker can take them again after 30 minutes, or when no other worker can run them.
- **Limits for messages and build products:** Evaluations record at most 10000 warnings and errors, each at most 64 KiB. Builds store at most 1000 build products. Evaluation warnings report the number of missing files for build products once.
- **Image of exec jobs:** Exec jobs that use a container image fail if evaluation doesn't report this image. Earlier versions started those jobs with the default image for the guest.
- **Eval cache size:** Workers keep at most 10 GiB of eval cache on disk. Change that limit in `services.gradient.worker.eval.maxEvalCacheMb`.
- **Guest disk space:** The default of `exec.guestDiskMb` can now follow the free disk space. Workers measure free space before the start of each guest, not only at worker startup.
- **Nix build logs:** Worker hosts use this module to delete files in `/nix/var/log/nix/drvs` after 30 days. Separate copies of each log remain on the server.
- **Retried evaluations:** Evaluations can start again after an outage of a Git host, the network or a worker. Earlier versions marked those evaluations as failed. `build.maxAttempts` can limit the attempts.
- **Interrupted evaluations:** Evaluations with a fetched source now continue after a server restart. Earlier versions left them in the status Fetching.
- **Attributes from `continue.json`:** Evaluations of attributes from `gradient/continue.json` now fail when `build.maxAttempts` attempts fail or 10 workers get lost. Earlier versions retried without limit.
- **Missing workers:** The server can abort an evaluation after a 300-second wait with no matching worker. These waits begin when no matching worker is present, not from the last status change of the evaluation. Evaluations that wait for an import build follow the same rule.
- **Early builds:** The server can now take back a build from a worker that waits for an input upload. This happens within one minute after that input failed or after an abort of the evaluation.
- **Chains of dependent builds:** The next build in a chain can now start on the same worker as soon as the input build is complete. Earlier versions waited for the upload and storage of that input. Both the server and the worker need this release. Queued builds with a higher score still take priority. The outputs of such builds exist in the worker's Nix store before the server can store the inputs. Other Nix users on the worker host can read them there.
- **Removed project access:** Workers that lose access to a project immediately return pending and running jobs of that project. A cluster with such a worker can restart on other workers.
- **Targets without a match:** Evaluations can show a warning for a named target the flake no longer has. An evaluation without any match can only fail.
- **Excluded attributes:** Evaluations now skip attributes that a wildcard excludes with `!path`. An error in an excluded attribute can no longer fail the evaluation. The exclusion of an attribute set now also covers the derivations inside that set.
- **Evaluation time limit:** An evaluation request can take up to one hour. Attributes that exceed the limit fail. Set the limit with `services.gradient.worker.eval.requestTimeout`. The value `0` disables the limit.
- **Large results of an evaluation:** Attributes with names over 1024 bytes, or settings over 4 MiB, fail on their own. The task page can show up to 200 warnings of 8 KiB per evaluation. Evaluations with results lost on the connection start again.
- **Build requests of exec jobs:** Exec jobs can have up to 10 unfinished build requests at a time and 3 levels of nested build requests. Jobs of an unapproved fork pull request can start one level. The options `build.maxUnfinishedBuildRequestsPerExecJob` and `build.maxBuildRequestDepth` set the limits.
- **Timeouts of exec jobs:** Programs that stop with `timeout` or `maxSilent` get up to 15 minutes to finish open uploads and the post-script. The attempt is over after that. Jobs that do not start within one hour move to another attempt.
- **Phase limits:** The log can hold up to 10000 phases and 64 MiB of phase data per exec job attempt. A line in the job log can name the limit once.
- **Console after a worker restart:** The console of a running job stays closed after a worker restart until the guest has sent the job secrets again. The worker needs them to mask the console output.
- **Load errors of a flake:** The task page can show one error for a flake that cannot load. Earlier versions repeated the error for each attribute.
- **Store paths in app settings:** Store paths in settings of an exec app, such as `env` or `args`, now fail the evaluation of the app. Jobs never had these paths before. Use the path inside the program instead.
- **Sops files of exec apps:** Exec apps of a task accept `sops` files of the evaluated repository only. Files from flake inputs or build outputs fail the attribute.
- **Retry after evaluation errors:** Retries of an evaluation with an error message evaluate the flake again. Previous versions showed such retries as completed even though attribute evaluation failed. Retries keep the input overrides of the original evaluation, not the current ones of the task.
- **Local evaluations:** Invocations of `gradient eval` no longer write `flake.lock`. Run `nix flake lock` first for inputs without a pinned revision.
- **Worker startup errors:** Workers fail to start when the token files are unreadable or the listener address is already in use. Earlier versions logged a warning and continued.
- **Peak RAM of builds:** Stored metrics for a build keep the peak RAM that the worker measured. This can happen even when the peak is higher than the total RAM in the worker's report.
- **Worker logs in again:** New logins with valid tokens now end old sessions that use the same worker ID. Previous versions rejected the login with `496` until the old connection timed out. Two machines with the same ID now disconnect each other. Assign a unique worker ID to each machine.
- **Logs of multi-node jobs after a server restart:** Logs over 8 MiB no longer abort multi-node jobs while jobs wait for other nodes. The server can discard them and log the discarded byte count.
- **Limits per evaluation:** One evaluation can create at most 500 exec jobs. Exec apps take at most 50 `dependsOn` patterns and 256 KiB of configuration. Apps that exceed a limit fail with the limit name in the message. Options `exec.maxJobs`, `exec.maxDependsOnPatterns`, `exec.maxSpecBytes` set the limits.
- **Secrets during a database outage:** Jobs go back to the queue when the server cannot read their secrets from the database. Earlier versions marked these jobs as failed.
- **Run again after lost workers:** Only the current run can now count toward the limit of 10 consecutive worker losses. Attempts before **Run again** don't count.
- **Continue file after Run again:** The continue file of a new run can now replace the file of an earlier run. Earlier versions ignored the new file.
- **Memory for a waiting build:** Workers now keep memory free for a waiting build in more cases. Large builds can start sooner on busy workers. Small builds can use that memory when they look likely to finish before a large build starts.
- **Memory of tiny builds:** Workers record peak memory below 1 MB as 1 MB. Previous versions discarded this value. The scheduler sometimes did not assign such builds to workers with little memory. Update workers to record the new value.
- **Retry after an out-of-memory kill:** Builds now wait for a larger worker after an out-of-memory kill and get all cores there. In 2.1 they only got fewer cores. Fewer cores are now for builds without a larger worker. These builds also get up to twice the memory. The message `ran out of memory with 1 core` changed to `out of memory at 1936 MB on 1 core, no available worker can give the build more memory`.

### Virtual Machines of Exec Jobs

- **User per guest:** cloud-hypervisor processes now each get their own user `gradient-guest-<id>`. That user can't access the Nix daemon or other guests. Earlier versions used the worker user.
- **NixOS switch with running guests:** The switch does not stop running guests anymore when `exec.stopGuestsWithWorker` is `false`. New guests use the new configuration.
- **Devices of guests:** Workers refuse to start when two device entries point to the same host device. A guest can import only the USB devices for its own job. Only jobs with the `kvm` device can start virtual machines inside the guest.
- **Patch of `/work`:** The file `gradient/tree.patch` can hold up to 64 MiB. The job log can name files that do not fit.
- **Worker restarts during a job:** Phases and output uploads wait up to 2 minutes for a restarted worker. Earlier versions failed immediately.

### PostgreSQL 19

- PostgreSQL 19 or later is the minimum for Gradient. The server cannot start on PostgreSQL 18.
- NixOS hosts that use `postgres.enable` fail to evaluate until `services.postgresql.package` is `pkgs.postgresql_19`.
- NixOS installations keep one data directory per major version. The result of a package switch alone is an empty database. Stop `gradient-server.service` first. Convert the old data directory with `pg_upgrade`. See [Upgrading PostgreSQL](https://nixos.org/manual/nixos/stable/#module-services-postgres-upgrading) in the NixOS manual.
- The lock capacity per `max_locks_per_transaction` unit is half in PostgreSQL 19. The module default is `2048`, up from `1024`. Use at least `512` for an external database, twice the previous `256`.
- The module default for `autovacuum_max_parallel_workers` is `2`. See [Postgres Sizing](configuration.md#postgres-sizing).
- The module sets `synchronous_commit = off` only for the role `gradient`. Other databases on the same PostgreSQL server use the PostgreSQL default again. An own value in `services.postgresql.settings.synchronous_commit` applies to all databases, `gradient` included.
- Standalone containers and VMs convert PostgreSQL 18 data at first start. The old data is in `/var/lib/postgresql/18`. Delete that directory once the instance is up.

### Fork Pull Requests Without Approval

- Fork pull requests without approval no longer get any project resources. Only Pull Request triggers with `require_approval` off are affected.
- Exec jobs with mounts, devices or custom images fail in these evaluations. Task actions such as mails and chat messages don't start.
- These evaluations write nothing to the evaluation cache.
- These evaluations can no longer read private store paths of the project or paths of other evaluations in the store of a worker. Only workers of this release can take them. They wait without an updated worker. Update all workers together with the server.
- Build requests from their jobs need a full commit hash and can't replace a flake input with a `path:` URL.

### Pull Request Branch Filters

- Pull Request triggers now apply the `branches` option to the target branch of a pull request, not the source branch.
- Triggers with a pattern for a source branch such as `dependabot/*` stop firing. Replace each pattern with a pattern for a target branch such as `main`, or empty the list to match every pull request.

### Exec App Start

- The exec app option `autostart` is gone. Apps that still set `autostart` fail at evaluation.
- Apps with `autostart = false` need `dependsOn = null` instead. Apps without `autostart` need no change, see [Choose the Start](../exec/apps.md#start).
- The API field `autostart` of exec jobs gave way to `depends_on`. Jobs with a manual start have `null` in `depends_on`.

### Exec Jobs Without a VM

- Exec jobs of a pull request from a fork go to a worker with `exec.runWithoutVm` only after approval of the pull request. Before approval they wait for a worker with VMs.
- Exec jobs on such a worker can use at most 80% of the host memory. A drop-in with `MemoryMax` can set another limit, see [Limit the Jobs](../exec/without-vm.md#2-limit-the-jobs).

### Git Repository for Uploads

- Jobs from `gradient build` and `gradient run` find a git repository in `/work`, see [Read the Job Context](../exec/apps.md#4-read-the-job-context).
- `/work` can hold jobs without `.git` until workers and servers run 2.2. CLIs before 2.2 don't send a remote commit and `/work` can keep the uploaded files as a single commit.

### Task Wildcard

- Task wildcards in `services.gradient.state.tasks.<name>.wildcard` are lists of patterns now.
- A comma-separated string from 2.1 fails the evaluation with a message that names the task.

### Upstream Caches

- Upstream caches have a new API field `never_copy_to_cache`. API clients read this field on each listed upstream cache.
- Gradient can keep each upstream narinfo response for 1 hour. New paths in an upstream cache can stay undetected for up to 1 hour.
- Upstream caches with credentials cannot use `never_copy_to_cache`.
- Cache queries from workers now fail when Gradient cannot record that outputs remain on a never-copy upstream cache. Workers uploaded outputs before this change.
- A Gradient Proto upstream cache now needs the public key of the cache on the other server. Gradient skips existing Gradient Proto upstream caches until an admin adds the key in the edit form. Copy the key from the Settings page of the other cache.
- The cache can return `503` with the `Retry-After` header when the path does not exist and an upstream cache sent no response. The earlier reply was `404`. Nix clients keep that reply as missing.
- Missing paths receive `404` again after an outage of about 5 minutes. The first answer of the upstream cache ends this state.
- Evaluations of unapproved fork pull requests use the channel pins of the project's newest trusted evaluation. They fail until the project has such a pin.
- Requests that two Gradient caches already forwarded are no longer forwarded to further upstream caches. Chains of more than three Gradient caches need a direct upstream entry for the last cache.
- Lookups of missing paths in upstream caches have limits now. One client network can cause 200 lookups per second and 20,000 at once. Extra lookups get a `429` response.
- At most 256 of these lookups can run in parallel. Further lookups wait up to 5 seconds and then get a `503` response.
- Files from upstream caches now count in the traffic statistics of the cache. The server refuses files above 16 GiB from upstream caches.
- API clients see a new `kind` field in the `POST /caches/{cache}/upstream-caches/{id}/test` response. The `http1` and `http2` fields live in `http`. Clients find `websocket_handshake` in `gradient_proto`. API clients use `kind` to select fields.

### Pull Request Actions

- `open_pr` actions use the task's connection to the Git host. Action configs no longer include a connection.
- Move the name from `services.gradient.state.tasks.<name>.actions.*.config.git_host_connection` to `services.gradient.state.tasks.<name>.git_host_connection`. State files that contain the old field fail validation.
- Use `reports_status = true` on the task connection for `open_pr` actions.
- Database upgrades add a connection for `open_pr` actions to every task without a connection. Active actions take precedence over inactive ones, then the oldest action. Tasks with a connection keep it and their `open_pr` actions use it from then on.
- The pull request API and `gradient pr open` still need an active `open_pr` action on the task.
- Repository pages reject deletion of the task connection and selection of a connection without Reports status, for a task with an active `open_pr` action.

### Setup URL for the GitHub App

GitHub can send the browser to `/admin/git-host-connections` after installation of an App that was registered before this release. Only instance admins can open that page. Open the settings for the GitHub App. Change **Setup URL** in **General** to `https://gradient.example.com/github-app/installed`. All users then return to **Connect repository** after installation.

### Server Settings

- **Encryption key check:** The server stores the fingerprint of the encryption key on first start of 2.2. Later starts fail when `secrets.cryptFile` contains a different key. Restore the original key file in that case. Check that this file contains the correct key before the upgrade. Delete the row in table `first_key_hash` only if the original key is lost. Nobody can decrypt old secrets after that.
- **Duration of the first start:** The 2.2 database migrations rewrite the largest tables and build new indexes. Instances with millions of builds need a long time and extra free disk space. Interrupted migrations restart from the beginning. The NixOS module sets no time limit for the start. Other setups, such as containers with health checks, need a longer startup timeout.
- **Mail over TLS:** `email.smtp.useTls` now switches to TLS with `STARTTLS` on every port except 465. Mail on the default port 587 failed before. Attempts to send mail fail after 60 seconds without an answer from the mail server.
- **Missing settings:** The server refuses to start with OIDC, SCIM or email enabled and a required setting without a value. Earlier versions started without that feature.
- **Passwords in repository URLs:** The server rejects new repository URLs and new flake input URLs with a password. The API and webhooks no longer show passwords of existing repository URLs. Move the login to the HTTPS logins of the project.
- **Input overrides with a store path:** Overrides of flake inputs can't use `path:/nix/store/...` any more. No worker fetched such a path. Push the source to a Git host and use a remote reference instead.

### Workers of a Proxy

- The upgrade removed option `services.gradient.proto.federate`. NixOS hosts that still set this option fail at evaluation time. Set `can_manage_workers = true` in the worker registration for the proxy instead.
- The default of `can_manage_workers` is `false`, also for existing registrations. Only registrations and team workers with `gradient_ci = true` differ. They receive `true` during the upgrade. New Gradient.CI connections also receive `true`. The limit is 50 workers for them too. Admins can turn the permission off.
- The new field `max_added_workers` can limit the worker count of a proxy. The default is 50.
- Update all server instances before the first proxy connection. 2.1 servers don't recognize workers that a proxy added.

### Session Lifetime

- Sessions from OIDC or a login provider end one day after sign-in on instances without SCIM. Use of the session does not extend that time.
- Instances with SCIM treat these sign-ins as **Remember me** sign-ins. Their sessions end after 30 days without use and at the latest 90 days after sign-in.
- Before, these sessions ended after 24 hours without use or when the browser closed.
- CLI sessions no longer have superuser rights by default. To gain them, sign in again with `gradient login` and select **Allow superuser actions** in the browser. This also applies to sessions from before the upgrade. Logins with `--username` and `--password` keep the rights of the account.

### Open Connections and Events

- Binary cache and channel requests use their own database connections. The new options `database.visitor.maxConnections` (default 8) and `database.visitor.minConnections` set that count. PostgreSQL needs to allow 8 more connections per server instance. Queries on such requests can take up to 10 seconds.
- Database statements of web requests end after 60 seconds. The deletion of a project, cache, task or user has no time limit.
- Signed-in users and API keys can hold up to 1024 live connections per account. The new option is `http.maxOpenConnectionsPerAccount`. All visitors without an account can hold up to 4096 together (`http.anonymousTotalConnectionLimit`).
- All API keys of one user share the request limit of that user.
- The NixOS module lets nginx hold 16384 connections per worker process instead of 512. A single client address can open 2048 requests and live connections at once (`reverseProxy.nginx.maxConnectionsPerAddress`). Requests over the limit receive a `429`. Raise the limit if another proxy forwards requests to nginx or many users share one address.
- The NixOS module can set `worker_rlimit_nofile 32768;` to `services.nginx.appendConfig`. A higher `LimitNOFILE` for the nginx service cannot override this line. Custom `appendConfig` entries replace this line and must include their own `worker_rlimit_nofile`. New nixpkgs Gixy checks reject nginx configuration without that setting.
- Live streams, terminals, gRPC store calls and SSH sessions stay open during short database outages. Access checks repeat for two minutes. After that, connections close. WebSocket clients receive close code `1013` instead of `1008`.
- Streams of build logs end when callers lose access to the project. Clients then get an aborted response.
- Events `cache.nar.fetched` and `cache.narinfo.served` no longer appear in the event stream. Download counts remain in the cache statistics.

### Storage Backend

- Use `storage.backend` to select NAR storage. The values are `file` (default), `s3`, or `nix-store`.
- The upgrade removed option `s3.enable`. S3 users need to set `storage.backend = "s3"`. Hosts that still set `s3.enable` fail at evaluation time.
- NixOS hosts fail the system evaluation when `s3.bucket` has a value and `storage.backend` is `file` or `nix-store`. Other hosts refuse to start the server.
- The server does not start after a change to `storage.backend` while cached paths stay in the database. Only a switch from `file` to `nix-store` on the same host and `baseDir` can preserve those paths.
- NixOS hosts fail the system evaluation when `storage.backend` is `nix-store` and `trust.isolateProjects` is `true`. Use the `file` or `s3` backend for isolated projects.

### Stored Paths Between Projects

- Projects now use .drv files and content-addressed paths that another project stored and copies signed into a public cache.
- A project can also record a stored path as its own when workers for that project report the path as already stored. A signature for the path can then go into that project's cache.
- Instances whose users don't trust each other set `trust.isolateProjects = true`.
- Paths that a project recorded before remain after a later switch of `trust.isolateProjects` from off to on. Set this option before the upgrade on instances with no trust between users.
- Projects in `trust.isolateProjects = true` use only paths that their own workers, members, or jobs saved and paths in caches that the projects can read. These restrictions also cover build inputs, `.drv` files, content-addressed paths and evaluation reports that name another project's `.drv` files as inputs.
- Uploads to caches and copies over SSH need to send referenced paths first with `trust.isolateProjects = true`. The server refuses a path with a reference to an unknown path. Old versions of the `gradient` CLI upload in alphabetical order. Upgrade the CLI on such instances.
- Build requests over SSH can only name `.drv` files and input sources that the project stored or can read from a cache with `trust.isolateProjects = true`.
- Members of other projects can no longer read a shared build in `trust.isolateProjects = true`. Diagnostic reports leave out jobs, failure messages and stored paths of other projects.
- Shared builds stay shared with `trust.isolateProjects = true` for status and logs. A public cache can distribute only build logs from public projects. Build measurements and worker names in the statistics come only from projects that users can view.
- Every worker works for only one project under `trust.isolateProjects = true`. The project of the first connection is stored for each worker ID. New worker IDs with access to more than one project are rejected. Team workers need a grant from exactly one project and `grantLocalWorkerToNewProjects` must stay off.
- The Nix store of a worker keeps paths from earlier projects. Clear the Nix store of every worker that built for multiple projects before enabling `trust.isolateProjects`, or replace that worker. Workers that move to another project need a new worker ID and an empty Nix store.
- Two projects that build the same derivation still share one build in `trust.isolateProjects = true`. The second project can't download the output of the first. A build in the second project with that output as input can fail with `InputsUnavailable`. For these dependencies, provide a cache shared by both projects or an upstream cache with that output.

### Cache Contents and Download Links

- The path list and the statistics of a cache contain only signed paths. Users with `writeStore` also see unsigned paths.
- The name of the user who pinned a path is only visible with `viewCache`.
- Download links with a 1-hour token fail after the creator of the link loses access to the build. Links from before the upgrade are invalid.
- Files of a task with signing off are only available to users with a role in the project, even in public projects.
- Cache admins cannot delete a cache while projects without a role for them are subscribed. An admin of each project needs to unsubscribe first. Superusers can still delete the cache.
- API keys of a superuser with `readSuperuser` list all caches of the instance.
- Cache admins get at most one mail per day about subscription requests of the same user. A user can have 20 open requests.
- Servers handle up to 64 concurrent file downloads and file listings from stored paths. The limit is 16 per client network. A client network is one IPv4 address or one IPv6 /64 network. Additional requests wait 30 seconds, then receive `503` with `Retry-After`. All clients behind an untrusted reverse proxy count as one.
- Stored paths with a file path longer than 4096 bytes have no file listing and no single file downloads.
- The server can read up to 64 uploads at a time over HTTP and SSH. The limit is 32 for each user, each API key or SSH key of a project or cache and each job. Additional uploads wait in the queue. HTTP uploads wait 20 seconds before they receive `503` with `Retry-After`. Clients can use the `Prefer: wait=600` header to wait up to 10 minutes. Uploads with no data for 60 seconds fail with an error. Uploads that average less than 16 KiB/s after the first minute can end while uploads from others wait.
- Uploads can wait up to 10 minutes on the server side. Set the idle timeout of a custom reverse proxy longer than that. See [Reverse Proxy and TLS](../get-started/installation.md#5-reverse-proxy-and-tls).
- NARs uploaded over HTTP can have an unpacked size of at most 128 times `services.gradient.nar.maxUploadSize`, 64 GiB by default.
- Each server can compute up to 8 closure pages, SBOM pages and pages for task metrics at the same time. Further requests wait 10 seconds and can then get `503` with `Retry-After`.

### SBOM Contents

- SBOMs of builds now show only the packages that the build outputs need at runtime, plus the language packages compiled into them. Earlier releases also showed all build tools. To get those, add `?build_dependencies=true` to the URL.
- The document now has one component per package instead of one per store path. Licenses are SPDX expressions. The document no longer includes properties `nix:nar_size` and `nix:attribute`, or the SHA-256 NAR hash.
- The document no longer has `pkg:nix/...` purls. Nix packages now have a `pkg:github/...` or `pkg:generic/...` purl, or the purl from nixpkgs.
- `metadata.component.version` is now the version of the built package. Earlier releases put the commit of the repository there.

### Task Transfer Response

- `POST /tasks/{project}/{task}/transfer` now returns an object that lists the settings and answers left out of the transfer. Earlier releases returned the text `Ownership transferred`.
- Update the CLI with the server. Old versions of `gradient task transfer` still transfer the task, then print an error and exit with code 1.

### Signed Paths

- Stop all old servers before the database upgrade. Old servers can't write signatures into the upgraded database.
- Signatures now cover only build outputs, their references and direct uploads. Derivation files, sources and other build inputs get no signature. Public caches no longer serve them to new clients.
- Outputs built only by aborted or unapproved evaluations get no signature.
- Tasks with signing turned off can't stop signatures for direct uploads. Uploads to the cache by a user or an API key always count as allowed.
- Removed paths stay removed until a new upload to that cache. The next build used to sign that path again.
- The responses to NAR uploads carry a new field `signed`. Caches that already hold a signed copy of that path with different content return `409` for the upload.
- Existing signatures stay. The query below lists signed paths that are neither build outputs nor uploads. Some of them are output references. Clients need them.
- Delete unwanted paths on the **Packages** page of the cache, before the next key rotation. A rotation gives all signed paths a new signature.

```sql
SELECT cache.name, stored.hash, stored.package
FROM cached_path_signature signed
JOIN cached_path stored ON stored.id = signed.cached_path
JOIN cache ON cache.id = signed.cache
WHERE signed.signature IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM derivation_output output WHERE output.hash = stored.hash)
  AND NOT EXISTS (SELECT 1 FROM store_path_content_producer upload
                  WHERE upload.cached_path = stored.id AND upload.cache = signed.cache AND upload.kind = 1)
ORDER BY cache.name, stored.package;
```

### Storage Cleanup

- The server now writes an id into the NAR storage (file `nars/storage-id`) and into the database. Cleanup deletes nothing when the ids differ or the file is missing. An unmounted volume or wrong storage settings can't empty the database.
- The first cleanup after the upgrade needs at least one of the 100 newest stored files. The error in the server log names the file to write after a permanent loss of the stored files.
- Copy `nars/storage-id` together with the other files to a new NAR storage.
- `services.gradient.cache.maxUserStorageGb` can limit the storage that the uploads of one user take up. The default `0` sets no limit. Uploads with the key of a cache or project count for its creator. Build outputs of workers do not count. Another cache can still hold a file after its removal from the uploader's cache. The storage can then count for the oldest uploader among the remaining caches.
- Uploads that no cache holds any more are removable after the upload grace time. A storage clean-up can start early below 10 % free storage under `cache.maxStorageGb`.
- The server unit now needs the mount of `baseDir`. The server can't start before that mount.
- The server won't start if both `storage.backend = "nix-store"` and `trust.isolateProjects = true` are active at the same time. All projects share the host's Nix store. Use the `"file"` or `"s3"` backend together with `trust.isolateProjects` instead.
- Garbage collection now leaves every path in a cache that a pinned or recently read path of that cache can reach through references. The cache can need more storage than before.
- Reads over SSH and gRPC, reads by workers and direct download links from S3 now also renew the time in `gc.narTtlHours`. Earlier, only HTTP downloads did.
- The deletion of all evaluations before a date now leaves the latest successful evaluation of a task in place, even after newer failed evaluations.

### Cache Transfers

- Uploads through the `gradient` CLI are much faster now. Update the CLI and the server together. An old CLI can still upload to the new server at the previous speed.
- Large NARs upload in parallel in 8 MiB chunks. Chunked REST uploads that started before the upgrade don't resume. The CLI can resend them.
- NAR downloads accept `Range: bytes=<offset>-` requests. Nix can continue an interrupted download.
- The option `services.gradient.s3.redirectToSignedUrl` can redirect NAR downloads to S3. The default state is off. All binary cache clients need access to the S3 endpoint once the option is on.
- The Nginx settings in the module now reuse connections to the server and use larger buffers. Copy the new buffer settings into a custom reverse proxy. See [Reverse Proxy and TLS](../get-started/installation.md#5-reverse-proxy-and-tls).

### Cache Client Connections

- Sessions from cache clients on `/cache/{cache}/proto` can use at most half of `proto.maxConnections` and `nar.maxConcurrentDownloads`. Workers always keep the other half. All IPv6 addresses in one /64 network share the `proto.anonymousCache.maxConnectionsPerIp` limit. Sessions end after one hour.

### SSH Connection Limits

- Connections that haven't logged in close after 60 seconds on the SSH server. Pre-login connections have a limit of 1024 on the SSH server. One client network (one IPv4 address or one IPv6 /64) can open at most 64 of them.
- One SSH connection can have at most 256 open channels.
- SSH uploads share the 64 uploads of a server with HTTP uploads. An upload can wait up to 10 minutes for the transfer and up to 10 minutes for checks on the received NAR. The server can terminate an upload after 60 seconds without data. The server can also terminate an upload with an average speed below 16 KiB/s while uploads from others wait.
- One user or one project key can have up to 256 unfinished build requests over SSH per server.
- The server can refuse new build requests over SSH if all writable caches of the project or the instance storage are full.
- A second build request can restart only the failed builds that it needs. Failed builds from other requests in the same evaluation stay failed.

### Declared Users, Members and Workers

- Users now lose all direct project memberships under `services.gradient.state.projects.<name>.members = [ ];`. Earlier versions kept those memberships. Delete that line to keep memberships.
- Empty `services.gradient.state.caches.<name>.members = [ ];` and empty `services.gradient.state.projects.<name>.nix_channels = { };` still delete all entries. Existing cache membership and Nix channels now stay in place if these lines are absent. Earlier versions deleted both.
- Changes to `username` in `services.gradient.state.users` with `email` unchanged rename the account. The server used to delete the account.
- Users that only became disabled because the option was off at the previous startup lose their accounts when `services.gradient.state.delete` is on.
- In `services.gradient.state.delete = false`, workers that are no longer declared stay in the database as inactive workers. Earlier versions deleted them.
- State files with unknown fields fail validation and all unknown fields appear in the output. The server ignored most of them before.
- Two entries with the same name fail validation. References such as `tasks.<name>.project` use the declared name, not the attribute name.
- Duplicate project entries in one cache fail validation too.
- The `GET /admin/state` export has `REPLACE_WITH_CREDENTIAL_FILE` in each `*_file` field with a stored secret. All `*_file` fields were `null` before. Comments at the top list the members, API keys and worker settings that the export left out.
- Errors in the `config` of a task action now fail the build. Unknown fields such as `token` in place of `token_file` are errors too.
- Tasks with a `send_mail` action need `services.gradient.email.enable = true`.
- The server does not start when a user created a team named `server` and the local worker needs that name. Rename the team, or declare `teams.server` in the state file to manage the existing team there.
- Connections with `oauth2_sign_in = true` need `services.gradient.giteaApp.enable = true`.

### Paths of Secret Files

- Options for secret files such as `secrets.cryptFile` refuse Nix path literals (`./crypt.key`) and store paths. Both leave the secret readable for every local user.
- Write the path as a string outside the Nix store, for example `"/run/secrets/gradient-crypt"`.
- Replace every secret that was in the Nix store before the upgrade.
- The same rules apply to every secret file in `services.gradient.state` and to `apiKeyFile` of `gradient-deploy`.
- They also apply to `peersFile`, `acceptedServerTokensFile` and `exec.sops.keyFile` of the worker.

### Response Headers

- nginx and Caddy from the NixOS module now send a `Content-Security-Policy` header with the web interface. Browsers block scripts, images and connections from other hosts. Browsers allow images from the host in `frontend.logoUrl`.
- nginx and Caddy also send `X-Content-Type-Options` and `Referrer-Policy` and with `useTls` also `Strict-Transport-Security`. Remove own copies of these headers from the nginx configuration.

### Browser Requests

- Requests that change data with session cookies work only from pages on the `services.gradient.serveUrl` address. Pages on other hosts get `403`. That includes hosts under the same parent domain. API keys and session tokens in the `Authorization` header still work.
- Configure reverse proxies to forward the `Origin` and `Sec-Fetch-Site` headers from the browser unchanged.
- Only API keys and job tokens work with `?token=`. Session tokens get `400`.
- Status badges now send the `Content-Security-Policy` and `X-Content-Type-Options` headers.

### Web Interface

- Private projects show a warning when they write signed packages to a public cache.
- Private caches show a warning when a public cache of the same server downloads from them with a stored login.
- Links in confirmation emails open a page in the web interface. Users with an unconfirmed address can request a new email on the sign-in page.
- Confirmation prompts appear at sign-out when unsaved changes exist in the settings form.
- Entries in the dashboard sidebar show the latest commit status for each task. Later re-runs of old commits no longer change that status.
- Dependency trees of completed evaluations preserve the build status at the time each evaluation ended.
- Forms for connections to Git hosts keep a path in **Host URL** (for example, `https://example.com/forgejo`).
- GitHub forms no longer include a field for the GitHub Enterprise address.

### Stored Statistics

- The server re-aggregates stored statistics for the past 400 days in the background after the upgrade. Previous releases skipped builds and evaluations that finished more than 2 minutes after creation. Chart numbers can increase.
- Statistics per minute expire after 30 days. Set `metrics.retention.minuteDays` to keep them longer, or to `0` to keep them forever. Statistics per hour still expire after `metrics.retention.rollupDays`.
- Daily and weekly statistics for deleted projects, caches, workers, and upstream caches expire after `metrics.retention.rollupDays`. Previously they stayed around forever.
- Gradient recalculates the existing annual summary (Gradient Wrapped) after the statistics repair if that summary comes from an old calculation version.
- The `/metrics` totals, the metrics push and the board's cache and health pages share one result that Gradient can compute at most every 30 seconds.

### REST API

- The old paths hid caches, projects, teams and tasks with names like `public`, so 7 endpoints moved. `GET /caches/public` is now `GET /public-caches`. `GET /projects/public` is now `GET /public-projects`. `GET /teams/all` is now `GET /all-teams`. `GET /caches/available` is now `GET /cache-name-available`. `GET /projects/available` is now `GET /project-name-available`. `GET /teams/available` is now `GET /team-name-available`. `GET /tasks/{project}/available` is now `GET /projects/{project}/task-name-available`.
- The four endpoints for name availability now reject requests with status 400 when `name` is absent or longer than 64 characters. Earlier, those endpoints returned `false`.
- The exec log endpoint has a new `limit` parameter and a new `next_offset` field. Clients can load long logs in parts with both.
- Log searches stop after 10000 hits. `total_matches` can still count all hits.
- The evaluation list of a task has a new `evaluation_ids` filter.
- `GET /teams/{team}/workers/demand` can answer `404` for an unknown project name in `projects`. Earlier versions ignored the name.
- The same answer has a new `exec` field. The field can count queued exec jobs that no connected worker can take.
- `GET /board/jobs/counts` is new. The detail of a pending job has a new `pending_job` field.
- `local_priority: null` can clear the local priority of a cache.
- Worker lists have a new `via` field with the worker ID and display name of the proxy that added the worker. Added workers accept only changes of `draining` and answer `409` for all other changes.
- The admin API no longer accepts a GitHub Enterprise `host` for new GitHub Apps. Apps can only be created on github.com.
- Cache subscriptions have a new `public` field. Caches have a new `public_caches_using_login` field.
- Sign-ins with an unconfirmed email address now get the code `email_not_verified`.
- Requests for a new verification email get the same response for every account.
- `GET /metrics/query` can return at most 2000 buckets per request. A longer range or an unreadable `from` or `to` now leads to a 400. Requests without `from` cover the 2000 buckets before `to`.
- Requests for `nar/upstream/...` accept only the query `hash=<store hash>`. Other queries lead to a 400.
- WebSocket messages from clients have a 64 KiB limit. Messages in the job terminal have a 1 MiB limit.
- JSON bodies that contain unknown fields now return `400`. Error messages can name these fields. Earlier versions ignored them. Check scripts for fields that earlier releases removed.
- Calls to abort an evaluation that already finished now return `409`. `force_abort` still works for aborted evaluations.
- The `GET /builds/{build}/log/lines` endpoint can return up to 10000 lines. Request the next range to get more lines.
- Links to `entry-point-downloads` with an API key in `?token=` now download HTML files. Browsers no longer display them. Links with a download token of a build still open in the browser.
- Build requests return `400` for uploaded sources that have a top-level `.git` entry. Incomplete Nix archives get the same response.
- Clients can resend the finalize request for a chunked upload after a server error. Uploaded chunks stay on the server.
- Times in the API description now use the `date-time-local` format, because responses contain UTC times without an offset. Request bodies declare `additionalProperties: false`. Regenerate clients from the new description.

### Sign-In Cookies and Links in Mails

- A request with two different session cookies counts as signed out. Delete the cookies of the site and sign in again.
- Requests with the session of a deactivated account now get `403` instead of `401`.
- Links in invitation mails and the address in `gradient login` now use `services.gradient.frontend.url`.

### Deleted Accounts

- SCIM can now delete an account that created a project, cache, task, action, webhook, or connection to a Git host. These entries remain and `created_by` can be `null` in API responses.
- CLIs before 2.2 cannot read lists of projects, caches and tasks with a `null` in `created_by`. Update them before the first deletion of such an account.

### External Sign-In

- The first external sign-in no longer links superusers or users of the state file by email address. Add the issuer and subject to `sign_in_identities` for each of these users. Existing links stay valid.
- Accounts with an unverified email address lose that address when their verified owners sign in through a provider. Gradient deletes such an account if nobody ever signed in to it.
- New registrations have an unverified email address on instances without required email verification. A change of the address also makes it unverified.
- Claims of accounts with an unverified email address remove the memberships and pending invitations. Accounts with verified addresses keep both.
- Takeovers through `existing_account_id` also remove all memberships and pending invitations.

### Passwords and Email Addresses

- Users with a password can change that password in the profile settings, or with `PUT /user/password` and the current password. All other sessions of the user end.
- The sign-in page has a link for a forgotten password on servers with a configured mail server. The mailed link works once and for one hour. All sessions of the user end after the change. API keys and SSH keys stay valid.
- Password changes and password resets cancel any unconfirmed change of the email address.
- A new email address of an account with a password needs `current_password` in `PATCH /user/settings`. Older clients receive status 403 without that field.
- Servers with `email.requireVerification` keep the old address in use until the user opens the link in the email to the new address. The old address receives a notice about the change.
- Five wrong password attempts from one network against one account begin a wait. A network is an IPv4 address or an IPv6 /64. Wrong attempts from other networks no longer delay the account owner.
- 200 wrong attempts on one account from all networks together start the same wait for every network.
- Password sign-in can set a signed cookie `password_sign_in_browser` for one year. Browsers with this cookie skip both waits for the account. Wrong attempts from the browser itself still count and 5 trigger a wait.
- An open browser session on the same network no longer removes the wait.
- Returns from an external sign-in provider have their own rate limit of 30 requests per network and one more per second.

### Takeover of Entities Created by Users

- State entries can have the name of a project, cache, team or role that a user created. The server log now warns about such a takeover and lists the access that remains.
- Set `id` on these entries before the next release. That release refuses a takeover without an `id`. Teams and roles have the new option `id`.

### Identity Provider Groups and SCIM

- SCIM can now list, modify and deactivate accounts that sign in through the built-in OIDC provider. Accounts in the state file stay inaccessible to SCIM. `scim.hardDelete` can delete only accounts that SCIM created. Gradient deactivates the others.
- Sign-ins without a `groups` claim no longer delete team memberships. Only an empty claim can remove them.
- Members from a group now also leave the team as Admins. Earlier versions kept them after a change to the Admin role. The last Admin of a team stays.
- Members from a group leave after a removal of that `oidc_group` or `scim_group` from the team. Removal of such a member by hand fails with status 409 while the group is set.
- Usernames from an identity provider or the state file can contain `.` and `@`. New registrations can use `.` too.

### Roles, Invitations and Keys

- Direct roles and team roles now add up. Members with both have the permissions of both roles.
- Invitations stay valid only while the sender can still invite with that role. Gradient checks the sender again on acceptance.
- Approval of a cache subscription request can fail with `403`. The requester must be active and must still have the `manageSubscriptions` permission. Any other member with that permission can cancel the request and send a new one.
- Only a team Admin can enable access for team members or team workers inside an existing grant.
- Deactivation of an account deletes its sessions, API keys and SSH keys. A changed password in the state file deletes them too. A later activation can't restore them.
- Project keys, cache keys and project SSH keys now store the user who created them. `GET /projects/{project}/access/keys-and-workers` and `GET /caches/{cache}/access/keys` can list them after a person leaves. Older keys have no creator.
- Members can leave projects with `DELETE /projects/{project}/users/me`, caches with `DELETE /caches/{cache}/members/me` and teams with `DELETE /teams/{team}/members/me`. The last Admin can't leave.
- Actions that start an evaluation need the `triggerEvaluation` permission for every change and test. Tests of such an action fail while the action is inactive.
- A copy of a task with triggers or actions also needs `manageTriggers` or `manageActions`.
- A change to the allowed IP addresses of a project key or cache key needs every permission of that key.
- **Revoke All Access** also ends the sessions, deletes the keys and removes the superuser flag. Superusers can't use the button on their own account.
- A changed signing key of a cache in the state file replaces the signatures of stored paths.

### Use Secrets

Changes that give code or people access to project secrets need the new project permission `useSecrets` ("Use secrets").

- Only the Admin role has `useSecrets`. Custom roles and API keys with every earlier project permission get `useSecrets` on upgrade.
- Members with the Write role can no longer register workers with secrets, allow team workers or open terminals of jobs with secrets.
- Members with the Write role can no longer change the repository of an exec task in a project with secrets. They also can't turn on exec jobs for a task there or copy an exec task.
- Members also need `manageWorkers` and `useSecrets` to make a team the owner of a project if that team gives its workers to every new project.
- Existing workers, team grants and tasks stay as they are.
- Admins add `useSecrets` to declared roles, API keys and custom roles that still need this access.
- Existing project SSH keys can't log in to jobs with secrets. Admins delete the key and add the key again.

### Job Tokens and Project Keys

- Job tokens act as the project. A job can continue after the person who started the evaluation left the project. That person's rights outside the project no longer apply. Deactivation of an account revokes the tokens of running jobs that the person started.
- Job tokens can only write to branches that start with `gradient/`. Programs that call `gradient pr open --branch` with another branch name must change that name.
- Pull requests can't write to their base branch or the default branch of the repository. The same rule applies to `branch_pattern` of `open_pr` actions.
- Job tokens can only read from the gRPC store. Uploads and builds over `grpc://` with a job token fail. `gradient build` in a job still works.
- An API key of a project can read the private caches that the project can read. Downloads need no separate cache permission on the key.
- An API key of a project can read the channels, status badges and entry point downloads of that project. These routes rejected such keys before.

### Public Projects and Caches

- Public projects and caches hide person names, worker names, addresses, secret names and SSH commands from visitors. Only project members and superusers can see them. Affected API fields become empty or `null`.
- The member list of a public project needs membership in the project. Other callers get `404` or `401`.
- Signed-out visitors don't see instance totals on the job board.
- The job board and its statistics leave out public projects after a change of `publicListing` to `false`.
- Superusers can read every project and cache in the web interface and through the API, also without a role. The project and cache pages show a banner in that case. Changes and downloads from private caches still need a role.
- Projects with a write-only subscription to a cache give members no read access to that cache in lists, search, or totals. Inactive caches follow the same rule.
- Old names of renamed or deleted projects and caches stay reserved for 90 days. During that time, only former members and superusers can use the name. A new project or cache with that name, also one from the state file, ends the reservation.

### Names of People and Teams

- The new option [`trust.restrictListings`](configuration.md) can hide the names of users, teams and private projects from people who don't have a shared team or project. The option is off by default. Enable the option when strangers can sign up.
- The new option [`trust.requireActiveEvaluator`](configuration.md) can stop projects of deactivated users. Such a project starts no new evaluation while every person with the `triggerEvaluation` permission has a deactivated account. The option is off by default.
- The user search and the access lists leave out deactivated accounts. Superusers still find them in the user search.
- The connection test of a worker answers `404` for workers that the project cannot use.
- Private projects and caches now answer `404` to callers without access, the same answer as for a missing name. The badge and entry point download routes answered `401` before for requests without credentials.
- The Nix cache routes answered `401` before for valid credentials without the `readStore` permission. Requests without valid credentials still get `401`.
- The route for a new verification email now gives the same answer for every username.
- The server no longer names the registered projects to a connecting worker before the worker proves a token. Workers from before this release still receive the project IDs. Update all workers to stop this.

### Stored Secrets and Logs

- Keep `cryptFile` out of the database backup. Older backups with both files can reveal every stored secret. Remove the key files from the backup paths and store them [in a separate place](../guides/back-up-and-restore.md#3-secrets).
- The new option `secrets.oldCryptFile` can [change the encryption key](../guides/back-up-and-restore.md#encryption-key-change). The server can encrypt all stored secrets again at start.
- A `cryptFile` that can't decrypt the stored secrets now causes an error in the server log at start.
- The server options on the Administration page hide the values of all URLs that can contain a login.
- Members without `manageActions` see only the host of the URL of a web request action.
- The state export has a placeholder in place of the path of these URLs. Logins in URLs of workers, Git host connections and Nix channels are absent from the export. Comments in the file list each place.
- Crash reports contain no host name and no logins from URLs.
- The audit log no longer stores the typed name of a failed sign-in without an account.
- The audit log now records SCIM changes to accounts and groups. Repeated SCIM requests without a change leave no entry.
- The audit log now records manual cleanup, draining, aborted jobs on the job board and a new GitHub App of the server.
- The audit log now records changes to upstream caches and to signing for a cache subscription. New entries also exist for webhooks and deploy keys that Gradient installs on a Git host.

### Flake Inputs on Workers

- Flake inputs no longer use logins of the worker host. Workers ignore `access-tokens` in `nix.conf`, netrc files, SSH keys, SSH agents, `ssh_config`, Git config and `.hgrc` of the host for flake inputs.
- Private inputs need the SSH key or the HTTPS credentials of the project and a worker with the `secrets` capability. Add them to the project before the upgrade.
- Private inputs need the type `git+https://` or `git+ssh://`. Types such as `github:` and `gitlab:` have no login on a worker and only reach public repositories.
- A certificate authority from `http.sslCAInfo` in the Git config of the host no longer applies. Set the environment variable `GIT_SSL_CAINFO` for the worker instead.
- Evaluations fail for `path:` inputs that point outside the Nix store and for local submodules of a remote repository.
- **Private addresses:** Workers reject flake inputs and `builtin:fetchurl` downloads whose hosts resolve to private addresses. Projects that include inputs from internal Git servers or internal web servers must add those hosts to `outbound.allowedNonPublicNetworkTargets` before the upgrade. Pull requests from forks that await approval get no exception. Checks only cover the first address. Redirects and submodules inside Nix can reach a private address without the filter `services.gradient.worker.allowedPrivateNetworks`. Loopback addresses of the worker host stay reachable even with the filter.
- **Download limits:** Workers stop downloading flake inputs after one hour or 64 GiB. Workers stop build jobs one hour after the build timeout and that hour includes downloads and uploads. Builds that hit the time limit stay failed until a user retry.
- **Kept repositories:** Workers now keep up to 2 GiB of data from Git repositories in `<baseDir>/repositories`. Workers delete this directory each time they start. Don't store other files there.
- **SSH limit:** Workers now provide the project SSH key only to project-approved hosts and repositories. Flake inputs and submodules follow the same restriction.
- **OpenSSH version:** Workers require OpenSSH 10.0 or newer. NixOS 25.05 and newer include this version. Older OpenSSH versions cause input fetching to fail with an error about the required OpenSSH version.
- **Older workers:** Upgrade workers together with the server. Workers from earlier releases present the project SSH key to every SSH host that a submodule names. New workers with an older server can fetch private submodules over SSH only from the repository of the input itself. Other private submodules over SSH fail until the server upgrade.
- **SSH submodules:** Submodules with SSH addresses on hosts outside the project list now fail. Public repositories also fall under this rule. Add hosts to **Hosts for Git Credentials** in project settings, or use `https://` addresses in submodules.
- **Optional filter:** `services.gradient.worker.allowedPrivateNetworks` can block connections from the worker, the Nix daemon and exec jobs without a VM to private addresses not in the list. The default `null` blocks nothing.

### Limits for ssh-ng and gRPC

- Gradient rejects builds over `ssh-ng://` and `grpc://` that include `--check`, `--rebuild` or `--repair`. Earlier versions ran them as normal builds and did no comparison or repair.
- **Storage limits:** The **Max Storage** limits apply to all parallel uploads of a project together. The instance-wide limit also applies to projects without a writable cache.
- **Silent uploads:** The server ends an upload over ssh-ng or gRPC after 5 minutes without data.
- **Builds and requests over gRPC:** API keys can have up to 24 concurrent builds over gRPC. Further builds wait for a free slot. A request can specify up to 50000 store paths.
- **Downloads over ssh-ng and gRPC:** Downloads now count as a fetch of the path. Caches keep such paths longer. The user's traffic also includes these downloads.

### Limits for Git Repositories

- **Repository limits:** A checkout can hold at most 2,000,000 files, 16 GiB in total, 2 GiB per file and 1,000 submodules. Larger repositories fail with an error naming the limit.
- **Git connections:** The server can terminate Git operations at 120 seconds or 2 GiB. Each project can use at most 8 of the 64 parallel operations.
- **Input updates:** A single update can target at most 500 flake inputs. Wildcards skip inputs that the updater can't support. Evaluation lists those inputs as warnings. The updater does not accept Git options `lfs`, `exportIgnore` and `verifyCommit`.

### Command Line Client

- Upgrade the server before the CLI. `gradient cache upload` of CLI 2.2 needs a 2.2 server.
- Scripts require `--yes` for commands that delete members, team grants, connections, triggers, actions, SSH keys, secrets and cache roles. Commands that revoke or delete API keys need the same flag. So do `gradient cache rotate-key`, `gradient cache publish`, `gradient project make-public` and `gradient pr open` outside exec jobs. `gradient download` with `--products` or attributes needs `--yes` or `--out`.
- `gradient run` can exit with 0 only for completed jobs. Failed or aborted jobs exit with 1, even if the program itself exited with 0. Ctrl-C can abort the evaluation or unfinished jobs.
- Log and event commands reconnect after a lost connection. Log lines can appear twice after a reconnect if two builds of the evaluation share a name. Clients that read the log API get an interrupted response instead of a clean exit when the server can't read the log.
- The JSON output changed for three commands. `gradient cache upload --json` prints one object with the lists `uploaded` and `already_in_cache`. `gradient project cache add --json` and `gradient task trigger test --json` print the answer of the server.
- Changes to a task start a new evaluation only for evaluation settings such as the repository or the wildcard. Changes to the display name or the description start no evaluation.
- The static CLI can upload the whole source on each `gradient build`. Failed result downloads make the command exit with 1.
- `gradient project create` and `gradient task create` print only the ID on standard output. Hints go to standard error.
- Accounts without a stored server address fail in `gradient config authtoken`. Servers with a plain-text `http://` address trigger a CLI warning.
- `--output-file` and `--output-file-path` replace existing files only after the download is complete. `gradient evaluation report` can create files readable only by the owner.

### Pull Deployment

- Machines with `system.gradient-deploy` install builds from one branch only. The default for the new option `branch` is `main`. Machines that track another branch need this option before the upgrade.
- Set `deployFor` to a system name inside `nixosConfigurations`. Machines no longer look up store paths by host name. Tasks need to build `nixosConfigurations.<name>.config.system.build.toplevel`.
- The option `websockets` is gone. Remove it from the configuration. The service now asks the server every `pollIntervalSec` seconds.
- Endless restarts of the service no longer happen. The service has a limited number of retries, reports each target that failed and stays failed until the next timer run.
- Upgrade the server before the machines. The new service needs an endpoint of this release.

### Built-in Reverse Proxies

- The nginx and Caddy setups of the NixOS module now forward `/scim/` with `scim.enable = true`. Own proxies need this path too.
- Both now read the client address from the `X-Forwarded-For` header of load balancers in `http.trustedProxies`.
- The body size limit of Caddy no longer applies to builds over SSH.

### Webhooks and Task Actions

- Calls to webhooks, task actions, commit statuses and comments on pull requests now have their own 16 workers. At most four calls at the same time are possible for each project. The health list of the board has a new entry `external-delivery`.

### Diagnostic Reports

- Diagnostic reports now export only data of the evaluation, its project and the caches readable by the member. Only superusers get data of the whole instance.
- Names of projects, tasks, workers, users and packages are now also replaced in build logs, commit messages and error texts. Names shorter than three characters stay unchanged.
- Exec jobs in a report now contain only a fixed list of fields.
- A log keeps its last 2 MiB. All logs of one report share a limit of 32 MiB.
- One user can generate one report at a time. One server can generate two. Further requests get status `429`.
- API keys need the `viewProject` permission for the project, even for a public project.

### Logins in Repository URLs

- Repository URLs in the API can no longer contain a username with a password or a token. Save such logins as HTTPS credentials of the project.
- A database migration moves login details out of the repository URLs of tasks and into the HTTPS credentials of the project. Pages, exports, logs and webhooks show URLs without login details.
- Fetches that use HTTPS credentials need a worker with the `secrets` capability. Evaluations of such tasks wait for such a worker.
- Repository URLs in the state file still accept logins and trigger a warning. Move the logins to `git_https_credentials` before the next release.
- Checks of the state file now cover the full repository URL. URLs with a wrong port or an unknown scheme stop the server at startup. `ssh://` URLs are valid.
- Tasks fail evaluation if their repository URL has two host candidates (for example, a second `@`). Fix the task URL. See [Unclear Hosts](../concepts/projects-and-tasks.md#repository-url).

### Hosts for Git Credentials

- Gradient can only send project SSH keys and HTTPS credentials to the repositories of the project's tasks and to hosts in the new `git_credential_hosts` setting. This setting is **Hosts for Git Credentials** in the project settings. A repository in a task's flake input override is a repository of that task.
- Database migrations populate the lists of existing projects with the hosts in use. Check each project's list after the upgrade and remove unknown hosts. Clear the list of a project to switch to the automatic hosts. New tasks on other SSH hosts then need no entry.
- Projects without a list use automatic hosts. Automatic hosts are hosts with stored HTTPS credentials and the SSH hosts of the project's task repositories. Private submodules and flake inputs on other SSH hosts need an entry in `git_credential_hosts`. Lists replace automatic hosts.
- Workers from earlier releases don't enforce the list for submodules. Upgrade all workers.

### GitHub App Installations

- New installations of the GitHub App can wait for approval by a project admin. Existing installations stay active. See [Approval of an Installation](../guides/github.md#approval-of-an-installation).
- New Apps created through UI setup request permission `contents: write`. The `open_pr` actions need this permission. Existing Apps need a manual change in **Permissions & events** of the GitHub App settings. Each installation owner must then accept the new permission.
- Repository grants through GitHub push access now end when creators lose push access, disconnect their GitHub account, or no longer have a Gradient account. Another user with push access can select the connection on the task's **Repository** page to restore the grant.
- Tasks in projects without a repository grant no longer prevent automatic tasks for new repositories. A repository can get a second task in the project of the installation.

### Evaluations of Pull Requests

- Fork pull requests only start without approval if the author and the user who pushed the commits both have push access to the repository.
- Pull request events no longer start tasks whose repository is the fork. Only tasks of the target repository start.
- Closed pull requests cancel unfinished evaluations and lose pending approvals. Dismissed reviews and removal from the merge queue each cancel their evaluations.
- Pull request triggers with an empty `actions` list no longer start evaluations for closed or merged pull requests.
- Comment commands such as `/gradient run` and approvals no longer need **Reports status** on the connection. An access token on the connection is enough.
- Exec jobs of a fork pull request without approval can't start evaluations and can't open pull requests with their job token.

### Pull Requests From Gradient

- Changes now merge into the newest commit of the base branch. Gradient opens no pull request on a conflict.
- Pull requests for `flake.lock` now target the branch that the task follows.
- The API can return status 409 for a second active `open_pr` action for `flake.lock` on a task. Tasks that already have more than one active action use only the oldest active action.
- `gradient pr open` can mask secret values in the title, text, branch and patch within a job. The server doesn't accept masked branch names.

### Triggers and Evaluations

- Tasks with a trigger that updates flake inputs now also start normal evaluation for each new commit. Changes to a task's settings for evaluation start an evaluation immediately, even with only push triggers.
- Triggers with `releases_only` fire only on a published release and always evaluate the commit of its tag.
- Cron triggers fire at most every 10 seconds. The API can accept at most 50 triggers per task, at most 100 Nix channels per project and at most 50 unfinished evaluations of chosen commits per task.
- Cron and post request triggers can retry a failed repository check up to five times. A failed check used to drop the evaluation.
- `start_evaluation` actions stop after 10 consecutive evaluations. These actions skip paused tasks and use the branch of the default trigger for the target task. The API rejects cycles between tasks and `build.*` events for these actions.
- Pushes to a flake input count only when the host of the repository matches too.
- Full paths with no match produce a warning when other paths match. Evaluations fail if full paths match nothing and no other path matched. Wildcards with no match produce a warning and evaluation can finish without a build.
- Repositories whose HEAD points to no branch fail the check for new commits. Set a branch in the trigger.
- Badges, task status and links to the latest download now follow only full evaluations of a branch. Pull requests, selected commits and selected attributes no longer change them.
- Deletion of a task or project now cancels its unfinished evaluations first.
- Failed evaluations post at most 50 separate commit statuses for failed attributes. The status of the evaluation names the total.

### Webhooks and Mail Actions

- Webhook secrets need at least 16 characters. Shorter values fail validation in the API. An empty secret file stops the server from starting.
- Gradient can answer webhooks with status 500 when the server can't process the event. Admins can then resend the delivery on the Git host.
- The webhook log of a shared connection shows only deliveries for repositories of projects that the user can view. Superusers and admins of the owning team see all deliveries.
- Gradient retries failed deliveries of outgoing webhooks and notifications for 24 hours. The delivery history has a **Send again** button.
- Mail actions send only to verified addresses of active accounts, including through a team and to domains in `email.unregisteredRecipientDomains`. Other addresses get no mail after the upgrade. Instances without `email.requireVerification` behave the same way. New password accounts on those instances have unverified addresses. Add the domain to `email.unregisteredRecipientDomains` and list the address as a recipient. Existing accounts keep their verified status. Set the option together with the upgrade. One action can have at most 50 recipients.

### Split Evaluations

- Database migrations add the table `eval_task_cost` for the measured evaluation time of each task.
- First evaluations after the upgrade go to one worker as measurements for later splits. Splits start with the next evaluation.
- The decision to split can use the last 5 evaluation times on one worker and the last 5 evaluation times with a split. New measurements for the slower method arrive every 5 to 40 evaluations.
- Tasks without a successful evaluation on one worker never split.

## 2.1

### Storage Backlog Limit

- The new option `scheduler.storageBacklogSecs` can hold large builds while the server storage has more due transfer seconds than the limit. The default is `120` seconds and `0` switches the hold off. See [Storage Backlog](scheduler-policies.md#storage-backlog).
- A build's own transfer no longer counts after a wait of 10 times the limit, 20 minutes at the default. The build can then start as soon as the transfers due fit the limit. Prioritized builds get no exception.
- New Prometheus metrics: `gradient_storage_backlog_seconds` and `gradient_builds_held_by_transfer_limit`.

### Fork Pull Requests

- Gradient CI can evaluate fork PRs without maintainer approval. Those evaluations skip project secrets, SSH keys, and HTTPS login for Git and `OpenPr`/`StartEvaluation` actions.
- Approvals cover exactly one head commit. New pushes require a new approval.
- Upgrades stop evaluations that waited for approval before the upgrade. Upgrades create one approval request for each task, pull request, and head commit. A new evaluation can start once maintainers approve that request.
- Gradient does not run evaluations before approval. Newer pushes replace pending approval requests for older commits.
- Gradient can start a fork pull request without approval only when the author is the fork owner and can push to the repository. Maintainer actions on fork pull requests no longer start code from the fork. Those actions include **Update branch** and Reopen.
- GitLab merge requests from forks always wait for approval when opened or updated, even with `require_approval: false`. With `require_approval: false`, a `/gradient run` comment from a member with write permission starts the head commit without project secrets.

### Pull Request Comment Commands

- `/gradient approve <commit>` and `/gradient run <commit>` accept only full 40-character commit hashes.
- Short hashes get a reply with the command that maintainers use for the current head commit.
- Maintainers with a short hash copy the full hash from that reply.
- A `/gradient approve` comment with no commit approves the head commit only when Gradient recorded that head commit at least 60 seconds before the comment.
- All other `/gradient approve` comments without a commit give no approval. Gradient either recorded the head commit later or never recorded the head commit.
- Reply comments from Gradient contain `/gradient approve <commit>` with the full hash of the head commit in that case.
- Behavior of the **Approve and run** button in GitHub checks did not change.
- An approval review on Gitea and Forgejo cleared pending evaluations for the pull request in 2.0.1. The commit in the review did not matter. Now an approval review from a user with write permission approves only the commit of that review in the review API. That commit needs pending approval. A newer change request from the same user, a dismissed review, and a server without a review API give no approval. Comment commands with the full commit hash still approve the commit.

### Trigger Path Filters

- Path filters in `include_paths` and `exclude_paths` accept a total of at most 64 patterns. Each pattern can contain up to 512 characters.
- API requests and state files that exceed those limits fail. Existing triggers with more patterns keep working.
- Fork pull requests that need maintainer approval get an approval check even if path filters skip the commit. Path filters decide which tasks start after approval.
- All Git fetches now fail after 30 minutes or at 16 GiB of received data. Version 2.0.1 didn't have such limits. Fetches by commit hash and the fallback fetch of all branches share those limits. The values stay fixed. Configuration can't change them. First clones of a nixpkgs-sized repository (about 5 GiB) need a connection of about 3 MB/s to finish within the time limit.

### Job Tokens

Job tokens for evaluations without project credentials have limited permissions. These evaluations come from unapproved fork pull requests.

- The gRPC store does not accept these tokens.
- The binary cache does not accept these tokens as passwords.
- These tokens reach only the listed routes. Those routes cover only evaluations that a build request from the same job started.

| Method | Route |
|---|---|
| `POST` | `/evals/{id}/builds` |
| `GET` | `/evals/{id}` |
| `GET` | `/evals/{id}/artefacts` |

All other requests receive `403` with the text below. Normal `gradient build` commands in those jobs continue to work.

```text
job tokens without project credentials for evaluations reach only build requests and the evaluations that those build requests started
```

### Account Handover

A handover is a takeover through `existing_account_id` in the state file, or a claim by the first external sign-in with the same verified email.

- Previous holders lose the password, sessions, SSH keys and the API keys not declared in the state file.
- Previous holders also lose the team memberships from their sign-in group sync.
- Takeovers through the state file also remove the memberships from SCIM, the SCIM external ID and the external sign-in links.
- Memberships from team admins or from the state file stay.
- The first external sign-in of every password account on instances with single sign-on only removes its API keys, sessions and SSH keys.
- Scripts with those API keys stop working.
- Sign-ins in progress during a handover fail as wrong credentials. Users need to sign in again.

### External Sign-In

- The first external sign-in can link an unlinked account only through a verified email equal to the account email.
- Sign-ins that match an account only by username receive the reply below. Users sign in with the password and connect the provider in the user settings.
- Sign-ins fail after a change of the account email or a removal of the link during the sign-in.

```text
The username is taken. Sign in and connect the account from user settings instead.
```

### Team Membership Origins

- Team memberships from the sign-in group sync carry the new origin `sign_in_group` in the member list.
- The origin `group` is now for SCIM memberships only. API clients with a filter on `group` no longer see memberships from sign-in.
- Existing `group` memberships become `sign_in_group` unless SCIM provisioned the user and the team has a SCIM group.

Admins need to review two cases after the upgrade.

- SCIM users in teams with both a SCIM group and a sign-in group keep their `group` memberships. Only SCIM can end these memberships.
- Old SCIM memberships of accounts outside SCIM provisioning appear as `sign_in_group`. Teams without a sign-in group keep these memberships until removal by a team admin.

### State File

- Declared users with the username or email of an account from registration, SCIM or external sign-in are skipped with a logged error.
- `existing_account_id` on the declared user can take over that account.
- Older state users without `password_file` that took over a SCIM account by username count as SCIM accounts after the upgrade.
- These users are skipped. Their accounts keep the superuser flag and the SCIM token can change or delete them. Set `existing_account_id` for these users.
- State export (`GET /admin/state`, `gradient admin state`) changed to include only users declared in the state file. The export is no longer a copy of all accounts.
- Existing projects, tasks, caches and Git host connections with an empty `created_by` keep the stored creator.
- Empty `created_by` values grant no new role to the stored creator.
- New entities with an empty `created_by` fail the apply with `created_by is empty`.
- The REST API and CLI reject creating, modifying, or deleting actions of a task from the state file with `403`. Change the actions in the state file instead. Testing actions and creating new tokens still work.

### SCIM

- The SCIM token can reach only accounts from SCIM. Other accounts answer `404`.
- Group `PATCH` requests apply all operations or none.
- `add` and `replace` operations with ids of accounts outside SCIM answer `400` and change nothing.
- `remove` operations skip unknown ids and ids of other accounts.
- User `PUT` requests with the email of another account answer `409`.
- The `userName eq` filter is case-insensitive.

### gRPC Store Limits

- Calls to the gRPC store count toward the rate limit for the caller's network address. Anonymous REST calls use the same limit.
- The code fixes the burst at 150 calls and the refill at 5 calls per second.
- Calls beyond the rate limit fail with gRPC `RESOURCE_EXHAUSTED`.
- Workers and Nix clients behind the same address share one limit.
- Reverse proxies outside `http.trustedProxies` make all callers share the proxy address. Add the proxy ranges to `http.trustedProxies` to enforce limits per client address.
- One API key can have at most 32 calls to the gRPC store open at a time. Calls beyond that limit fail with `RESOURCE_EXHAUSTED`.
- Messages larger than 16 MiB fail with `OUT_OF_RANGE`.
- Calls in progress to the gRPC store end with `PERMISSION_DENIED` after a change to the caller's access rights. Calls can also end when callers gain access rights, for example new cache access. Start a new call. That call can use the new access rights. Calls stop right after the related audit event on the same Gradient server. Calls stop within about 60 seconds at the latest after other changes. Examples include API key revocation, account deactivation, and removal of project access or cache access. Access checks that fail, such as database errors, also end calls.

### Server URL and WebSocket

- `serve_url` needs a full URL with scheme and host, for example `https://ci.example.com`.
- Values without a scheme and host stop the server at startup with `invalid serve_url`.
- WebSocket requests from browsers that carry the session cookie and an `Origin` outside the `serve_url` origin receive `403`.
- Keep the `Origin` header on reverse proxies and development proxies, or rewrite it to the `serve_url` origin.
- Non-browser clients authenticate WebSocket connections with `Authorization: Bearer`.
- Requests to a WebSocket route without a WebSocket upgrade get an access denial (`403` or `404`) before the upgrade error (`400` or `426`).

- Visitors without an account or API key can keep up to 256 WebSocket connections open per client address. IPv6 visitors share one limit per /64 network. Version 2.0.1 had no limit. Use the `http.anonymousWebsocketMaxConnectionsPerIp` setting (`GRADIENT_HTTP_ANONYMOUS_WEBSOCKET_MAX_CONNECTIONS_PER_IP`) to change the limit. WebSocket requests over the limit receive `429`. Reverse proxies that `GRADIENT_HTTP_TRUSTED_PROXIES` does not list treat all visitors as one client address. This limit does not affect signed-in users or API keys.
- The live streams of tasks, evaluations, builds, boards and metrics events each carry a WebSocket Ping every 30 seconds. Streams that receive no data from the client for 60 seconds end. Their slots in the limit above become free. Browsers, the CLI and `websocat` respond to pings without any change.
- Live streams and job terminals close when clients need more than 30 seconds to accept one message.
- Sessions of the cache protocol (`/cache/proto`) close after 120 seconds without data from the client. The 120 seconds begin at the end of the last NAR download.

Open WebSockets close with code `1008` and the reason below after any of these changes.

- Session or API key revocation.
- Disabling a user.
- Removal of access to streams.

Streams close immediately on the related audit event. They close no later than about 60 seconds after the change. Changes by an admin, SCIM, or the state file for another user close that user's streams within about 60 seconds. Reconnect clients after a close.

```text
Access to this stream ended.
```

### Tokens and API Keys

- Tokens in the query string (`?token=`) work only on the routes below.
- Requests return `400` with the token in both the `Authorization` header and query string.

| Method | Route |
|---|---|
| `GET` | `/tasks/{project}/{task}/badge` |
| `GET` | `/tasks/{project}/{task}/entry-point-downloads` |

- Job tokens reach only the task of their own job. Other tasks in the same project return `404`, even for public projects.
- Job tokens can't list tasks in a project.
- API keys that are pinned to a project or a cache enforce that pin on all routes, including the badge and entry point download.
- API keys that are limited to source addresses apply that limit on the same routes.

### Project and Cache Permissions

- Superusers need a project role for Terminals, Run and Retry. Superusers can abort without a project role.
- Legacy API keys and custom project roles that have action permissions but no `ViewProject` receive `404` on actions and job terminals of private projects.
- Downloads from the cache over the proto socket need the `ReadStore` permission.
- Requests to a missing cache name now need credentials, same as requests to a private cache. Requests without valid credentials return `401`. Signed-in users get `404`.
- Cache creators who have no cache role no longer see that cache in listings, the dashboard sidebar, or the tile that shows the cache size.
- Creators still see the cache through a project subscribed to the cache.
- Caches from direct cache roles now count in the tile that shows cache size.

### Member and Role Changes

Callers need every permission of the related roles to change members, invitations, roles and team grants on projects and caches.

- Callers that add or invite a member need every permission of the new role.
- Role changes for a member need every permission of the old role and of the new role.
- To remove a member, callers need every permission of that member's role.
- Create, edit and delete operations on a role require all permissions of the role before and after the change.
- Team grants on projects and caches follow the same rule.
- Superusers get no exception on these routes.
- Refused requests receive `403` with the missing permissions in one of the texts below.
- Existing invitations, roles and grants stay in place even if the items exceed the permissions of their creator. Admins need to review them manually.

```text
Users can grant or remove only project permissions that they have. Missing - "<permission>".
A caller can grant or revoke only cache permissions that belong to that caller. Missing - "<permission>".
```

### API Key Restrictions

- Requests with an API key use only the permissions of that key. The full permissions of the owner don't apply.
- An admin with a key restricted to `manageMembers` cannot add or invite a member with roles that go beyond that key's scope.
- A key without `viewProject` can't grant even `View`.

### Job Terminal

The shell, console, and port forwarding of running jobs require the new project permission `openJobTerminal` ("Job terminal").

- Logins through the SSH gateway need the same permission.
- Roles and keys with `triggerEvaluation` can't open a terminal without `openJobTerminal`.
- The built-in Admin and Write roles get the new permission.
- Custom roles with `triggerEvaluation` get the new permission from the upgrade migration. Members of those roles keep terminal access.
- API keys that hold all project permissions also get the new `openJobTerminal` permission from the migration.
- API keys with a shorter permission list lose terminal access. Key owners add `openJobTerminal` to any key that needs terminal access.
- Roles and API keys from the state file or `services.gradient.state` get their declared `permissions` list back at every start.
- Admins add `openJobTerminal` to each declared role and key that still need terminal access. Do this before the upgrade or right after it.
- Logins to the SSH gateway use the member's SSH keys and project roles. API keys don't grant access to that gateway.
- Admins remove `openJobTerminal` from custom roles for a project so that those roles can start evaluations without terminal access.
- One schema migration. No configuration change.

### Run Exec Jobs

The manual start of an exec job, **Run again** and **Keep VM running** need the new project permission `runExecJob` ("run exec job").

- The built-in Admin and Write roles get the new permission.
- Custom roles and API keys with `triggerEvaluation` get `runExecJob` from the upgrade migration.
- Roles and API keys from `services.gradient.state` get their declared `permissions` list back at every start. Admins add `runExecJob` to the declared roles and keys that need to start exec jobs.
- Aborts of exec jobs still need only `triggerEvaluation`. Exec jobs that start on their own after a build need no permission.
- One schema migration. No configuration change.

### SSH Keys for Projects

- Permission pickers no longer appear in the dialog for adding a project SSH key. New keys receive `viewProject`, `triggerEvaluation` and `openJobTerminal`. The permissions of new keys stay within the permissions of the member who created the key.
- REST API calls to `POST /projects/{project}/ssh-keys` ignore the `permissions` field. Existing keys keep their permissions.

### Owner Team

- Only Team Admins and superusers can set a team as owner of a project or cache. The same group can do this at creation and at owner change.
- Other team members receive `403` with the text below.
- Callers that move a project to an owner team that has a default role for members need every permission of that role.
- Callers can delete the grants of the old team when they unset or replace the owner team of a project.
- These callers need the Admin role of the old team, superuser permission, or all permissions of the role in that grant.
- Team Admins and superusers receive the exception only for requests without an API key.
- Other callers receive `403`. These calls leave the project unchanged.
- API keys can no longer set `owner_team` of a project or cache, even when the user of the key is a Team Admin or superuser. These requests receive `403`. Use a signed-in session.
- A grant of the owner team that somebody edited by hand counts as a manual grant. It stays on the project when the owner team changes.

```text
Only team managers and instance administrators can set the team as the owner of a project or cache.
```

### Moving a Task

- Callers that move a task require `editTask` in the current project and `createTask` in the target project.
- Task creators without these permissions can no longer move their own tasks.
- A task with a running evaluation or an unfinished exec job can't move. These requests receive `409` with the following text.
- The denial code `TransferNotPermitted` no longer exists. API clients that check this code need an update.
- Both projects receive the `task.move` audit event. Webhooks on both projects receive that event too.

```text
The task has a running evaluation or exec job. Wait for the evaluation or exec job to finish, or cancel it. Then move the task.
```

### Trusted Build Outputs

The rules in this section apply with `trust.isolateProjects = false`, the default. See [Stored Paths Between Projects](#stored-paths-between-projects) for isolated projects.

Trust rules affect only what a cache can sign and serve to outside readers. A build can use any stored copy as input. Trusted outputs come from a worker of the project, or carry a signature from a cache that the project can read.

- Builds of every project use any stored copy of a path in the input closure of the build as a build input. Copies stored only in a cache that the project doesn't read count too.
- A signature in a project cache has no effect on when a dependent build can start.
- Builds don't wait for read access to the cache. The API `WaitingReason` doesn't define a kind for that case.
- Projects and users in one Gradient install trust each other. A flake with a store path can make the build read any stored copy of that path. Copies that exist only in caches that the project doesn't read also count. Caches only limit what outside readers can fetch.
- Three parts make up a signing subscription. These are an active read/write subscription to an active cache, signing enabled on that subscription and a secret signing key in the cache.
- Projects with such a subscription have the server sign their trusted stored inputs into that cache, along with the references of those inputs. Build commits include a signature for the project's own outputs. Dependency outputs of other projects receive signatures from a signature sweep. A stored output, an upstream substitution and a finished evaluation start the signature sweep. Sweeps also start at least every 5 minutes.
- Signature sweeps write a signature for a dependency output into the project's cache. Two cases lead to that write. Either a worker built that copy, or that copy is in a cache that the project can read. That copy can be unsigned in another cache that the project can read. Only signed copies count in the cache for the signature.
- The server never signs a copy into that cache when the project can use the copy only as a build input. Outside readers of that cache get no narinfo for such a dependency output. The cache answers not found.
- The cache can still serve the project's own output. The narinfo for that output can still list dependency outputs in its references.
- Outside readers of the cache get `404` for a dependency output until the sweep signed it. The signature typically follows within seconds of the commit. A full page of 500 waiting builds took about 14 seconds on a large instance.
- A lost wake-up delays the signature until the 5-minute timer of the sweep. A failed sweep page with a single waiting build sets that build aside for 10 minutes. Both causes together give an upper bound of about 19 minutes.
- Set-aside builds exist only in memory on the server. All set-aside periods end on server restart.
- The periodic signing pass does not sign dependency outputs for builds with an evaluation that completed more than 24 hours ago. The server can sign them when later evaluations need them. Admins can start such an evaluation so the server can sign these outputs.
- Subscriptions with signing off write outputs without a signature. A background job adds the signatures after signing is enabled later.
- Members of a project see nothing of a cache that the project doesn't read.
- Stored outputs of fixed-output builds from other projects (downloads with a declared hash) follow the same rule as all other stored inputs. They have no special rule.
- Build workers receive unsigned stored inputs only for paths in the input closure of their build. The job's first read request is the start of the server's computation of that closure. These computations use about 100 KB of memory per job. Requests for paths outside the closure trigger a closure recomputation when no usable copy is available. That recomputation can happen at most once per 5 seconds for each job. Paths that remain outside the closure get a "not available" response.
- Periodic consistency checks rebuild completed builds that have no stored copy of a needed output. Passes handle at most 64 outputs, oldest first. A build with two successful attempts can rebuild again only 24 hours after its last success. The server writes a warning to the log on a rebuild of such a build. That warning names the build and the worker of its last successful attempt.
- Periodic checks rebuild a completed build when needed stored outputs point to an unstored path with no pending build. Such an output can point to that path directly or through other stored paths.
- Consistency reports include every needed output of a completed build with no stored copy. They also include outputs that upstream caches hold.
- Builds no longer show as completed after a completion report from the worker if there's no stored copy of a required output on the server. The server does retry each build (three attempts by default). Those builds then fail with the output paths in the failure reason. Evaluation and commit status show failed instead of completed. There's nothing to fetch. Admins can check worker upload errors.

### Build Logs Through a Cache

- Build logs through a cache (`nix log`, `/cache/{cache}/log/{drv}` or SSH) come from the build attempt that produced the cached output. They don't come from the latest attempt of that derivation.
- Only trusted builds get logs.
- A cache can provide build logs in one case only. Projects that can read the cache need a build job for that derivation. The evaluation of the project was still running when the build attempt that produced the cached output started, or that evaluation started later.
- Projects can read a cache through a read-only or read-write subscription to an active cache.
- That build job doesn't count when build attempts for the derivation start after the last evaluation of that derivation in a project that can read the cache.
- Caches whose subscriptions are all write-only now return no build logs at all, because no project can read from them.
- Outputs built only for projects that don't read the cache have no log through that cache.
- Subscribe the project to the cache in read-only mode to restore these logs, or read the logs in the project.
- Outputs without a build job (user uploads, outputs stored before the upgrade) have no log through a cache.
- Such requests fall through to an upstream cache. With no hit upstream, the cache returns `404`.
- These logs still show on the build log page in the web UI.
- No schema or config changes.

### Cache Contents

- Caches no longer serve responses for NAR, file listing, single file, build log and debug info for paths without a cache signature. These requests return `404` like the narinfo response.
- Caches return every path with a signature from that cache. These paths stay available after worker deletion, after a subscription with `sign_outputs` off, and after the end of a project subscription. Signature records without a signature and inactive caches return nothing. Only new signatures depend on worker trust. The server can write new signatures only for trusted workers. Admins can delete one of these paths by deleting its NAR.
- Upgrades delete stored path records that lack a file hash, NAR hash or NAR size. They also delete their signature records and producer records. Only older releases wrote such records. Those records had no content. Columns `file_hash`, `nar_hash`, `nar_size` in `cached_path` still allow NULL. Rows without these values violate the validated CHECK constraint. These columns become NOT NULL in the next release. The upgrade needs no action.
- Upgrades delete stored path records that the server didn't confirm. They also delete the signature, producer and debug info records for those paths. Only instances that ran release v1.4.0 with S3 storage have such records. These records are worker uploads that were still staged when the instance upgraded to a version after v1.4.0.
- Count these records with `SELECT count(*) FROM cached_path WHERE NOT confirmed;` before the upgrade.
- Requests for these paths get `404` from the cache until a rebuild or another upload of that path.
- The upgrade set `walked` to false for every derivation whose `.drv` file or input source was one of these deleted records. Later evaluations traverse these derivations again and upload the missing paths.
- Periodic consistency checks include the demotion pass. The stored output of a completed build can be missing. The demotion pass can set that build back to queued within about 5 minutes. A running evaluation or a required parent build can request the change. One pass can process at most 64 builds. The same build can go back to the build queue at most once per 24 hours. Other builds wait until later evaluations request them.
- `GET /api/v1/board/health` removed the `unconfirmed_nars` field. No field can replace the removed one. Upgrades delete unconfirmed uploads, so the count can only be 0.
- All NARs on S3 storage larger than `nar.smallBytes` use presigned URLs for delivery.
- Stored narinfo fields with control characters or whitespace inside one reference produce a server error in place of rendered narinfo.

### Cache Subscriptions

- Read-only subscriptions can't sign outputs. The REST API (`400`) and state file reject `sign_outputs = true` for those subscriptions with this text. Those requests stored `false` before the upgrade.
- `sign_outputs` is optional. Read-write and write-only subscriptions sign by default. Read-only subscriptions don't sign.
- The type for NixOS option `services.gradient.state.caches.<cache>.projects.*.sign_outputs` is `null or bool` with default `null` (previously `bool` with default `true`).
- Read-only subscriptions with `sign_outputs = true` in the NixOS module fail an assertion at evaluation time.
- Existing read-only subscriptions stop signing outputs during the upgrade.
- Requests that enable signing return immediately. A background job can fill in signatures for earlier outputs. Time can vary with the number of outputs in the project.
- Servers backfill missing signed entries once per signing subscription in the background after upgrade. The job can cost ~1.3s per 100k output hashes of a project. The sign sweep can then sign these entries the same way as for a new subscription.
- Approved subscription requests and subscriptions from the state file now get signatures for earlier outputs. Only subscribe requests and change requests through the REST API added signatures before the upgrade.
- Stored signatures remain with ``sign_outputs`` off. New outputs stay unsigned.
- Project members lose the ability to view and download from a private cache when the project subscription to that cache is write-only. Project subscriptions to inactive private caches follow the same rule. Members with their own role in the cache keep that role's permissions.
- New worker outputs stay unsigned in the cache with signing off for that subscription. New uploads over SSH and build requests over REST also create no signature or upload record in that cache. Signatures from before the upgrade remain.
- Projects with signing off for a cache subscription store paths uploaded over SSH (`nix copy --to ssh-ng://...`), but the cache can't read them back. The project's SSH store and readers outside those caches can't fetch them again.

```text
A ReadOnly subscription can't sign outputs. Change the mode to ReadWrite first.
```

### Download Links

- Download links point only to build jobs of the evaluation that created those links.
- Shared links to a build job of another evaluation respond with `404`. Users need a new link.

### Signatures on Pull

- Pulls by workers and pulls from a cache include only signatures from a cache that the reader can read.
- Clients that trust only the keys of another cache get no signature that they can verify for that path. Add the keys of a cache that the client can read.

### Uploads

- Workers can upload a path that the server already stores again. The projects of these workers get their own record of that content.
- Missing uploaded objects cause the commit to fail with the text below. Expect the worker to upload the content again automatically.
- REST uploads need free storage for one extra copy of the NAR at the end of the upload.
- Presigned and multipart uploads to S3 create one extra copy in S3. Uploads over 5 GiB pass through the server one more time.
- The server rejects REST uploads, worker uploads, and uploads by `nix copy` over SSH in these cases.
- A store path that isn't a valid Nix store path name. A valid name has a hash of 32 nix32 characters and a name of up to 211 bytes from `A-Za-z0-9+._?=-`. The name is not `.` or `..`. Stored rows with other names still load.
- A full store path field that names a subpath such as `/nix/store/<name>/bin`.
- A specified reference that isn't a store path or doesn't exist in the NAR. Empty references in worker metadata now count as rejected.
- A deriver that isn't a `.drv` store path. An empty deriver or `unknown-deriver` still means no deriver. An empty `ca` still means no content address.
- A content address that's malformed, doesn't match the content, or doesn't produce a store path.
- A `.drv` upload where the store path doesn't follow from its text and references. Old clients that upload fabricated `.drv` content fail.
- A NAR file from a REST upload without zstd compression, or a NAR file whose decoded bytes differ from `NarHash` or `NarSize`.
- Rejected REST uploads get `400` with code `input_validation`. Rejected worker uploads fail the job with no retry. Uploads by `nix copy` over SSH fail and show the cause.
- Chunked REST uploads that started before the upgrade don't resume. Clients redo them from offset 0. The `gradient` CLI remains unaffected.

```text
The commit failed. The uploaded object didn't exist in storage when the commit started. A deletion after the upload can explain the missing object. Upload the content again. (`<path>`)
```

### Worker Access

- Connected workers lose revoked projects or capabilities without a restart.
- API changes take effect immediately. Direct changes to the state file, SCIM, or database take effect within 60 seconds.
- Running jobs of a worker that lost a project or required capability stop and return to the queue for other workers. A reconnect without that access can end the same way.
- Planned cluster seats for that worker become free and never start.
- Team workers that go inactive or lose their last project grant disconnect.
- Worker token rotations remove that project from open sessions. Sessions close when no projects stay.
- Team workers without a project grant fetch no jobs for any project. Before, they fetched jobs for all projects.
- Re-enabled capabilities come back without a reconnect, but only if the worker reported them at connect time.
- Worker sessions close after three database read failures in a row within about 3 minutes.
- SSH keys, SSH host keys and logins for HTTPS Git of a project travel inside `AssignJob`. No separate credential messages remain.
- Workers and the server communicate over wire protocol 67. The server cannot accept workers at version 2.0.1 or earlier. The server cannot accept workers built from main before this change. Upgrade the server and workers together.
- Jobs and input fetches of a fork pull request without approval never receive the logins for HTTPS Git of the project, also with `require_approval: false`. Such fetches run without credentials.
- Fetches of this kind that fail produce a message that the server withheld credentials. These messages carry the comment `/gradient run <full 40-character commit hash>`.
- SSH inputs on such a pull request fail immediately with the same message.
- No schema or configuration changes.

### Worker Imports

- Workers reject a store path from the server cache or an upstream cache when the response has no NAR hash.
- Workers report one of the errors below for that path.
- An upstream cache that serves narinfo files without `NarHash` can no longer act as a substitute source. Normal Nix binary caches always set `NarHash`.

```text
cache response for <path> has no NAR hash, so there's no way to check the NAR before import
The upstream response for <path> contained no NAR hash. The worker can't check the NAR before it imports that archive as a build output.
```

### Remote Builds over SSH

- Build requests over SSH (`nix build --store ssh-ng://...` or `--builders`) fail when derivations in them state output paths that don't match inputs. Checks apply to the requested derivation and every derivation in its closure.
- Derivations from Nix itself are not affected.
- Floating content-addressed derivations remain refused as before.
- Refused requests fail with one of the messages below.

```text
<drv> shows output <output> at <stated path>, but its inputs give <computed path>.
Can't check the output path of <drv>. The input has no known output path.
```

- Open connections to the SSH store kept their access until closed in earlier releases. Rechecks now happen every 60 seconds and right after related audit events. Rechecks determine whether the SSH key can still log in and which caches a client with that key can read. Gradient must close the connection after a changed result or a failed recheck, such as a database error. Clients can reconnect.

### Two Server Instances

- A server instance takes a lock in the database for schema preparation. Only one instance can run a migration at a time.
- Second server instances wait on that lock. The waiting second instance starts on its own without a restart after the first instance has finished the migration.

### Refresh of Waiting Evaluations

- Two dedicated database connections handle the refresh of waiting evaluations. Statements on these connections stop after 5 seconds and lock waits stop after 2 seconds.
- Refresh failures for one evaluation remove that evaluation from the rest of the current pass. Log entries contain one warning for each streak of failures. Warnings include the error kind and SQLSTATE. Set the log level to debug to get the complete error text.
- Refresh passes stop after 30 seconds. Dispatch is next. Skipped evaluations come first on the next pass. Log lines report the spent time budget at info level.

### Database Migration

- Release 2.1 doesn't support server instances from the previous release that run alongside 2.1 instances.
- Stop all server instances of the previous release before the first 2.1 instance can start.
- Instances of release 2.0.1 fail nearly all requests against a database that release 2.1 migrated. Queries for users, tasks, teams and integrations fail.
- Servers on release 2.0.1 can delete the migration records for release 2.1 at startup on a database that release 2.1 migrated. Later starts of release 2.1 fail at the first migration.
- Never start an older server against a migrated database.
- Back up the database before the upgrade, see [Back Up and Restore](../guides/back-up-and-restore.md).
- Restore that backup, the only rollback.
- NAR files that release 2.1 uploaded have no database rows after the restore. Storage sweep jobs in release 2.0.1 delete those files after the upload grace period.
- The steps in migration `m20261221_000001` take an ACCESS EXCLUSIVE lock on `cached_path` inside one transaction. Multiple full scans of the table occur in that transaction. The lock is in place until the end of the migration on the first server start after the upgrade. Large instances see a delayed server start. Requests get no response from the cache during that time.
- Migration `m20261221_000001` must rewrite the stored path table (`cached_path`) and its signatures once. The server can start only after that rewrite. A test machine with 128 cores and the database in RAM took about 2.3 minutes per million stored paths. Expect a longer time with a disk-based database. Plan for free disk space about the size of the stored path table. Table size can double until the next vacuum. Measurements show 782 MB to 1563 MB per million stored paths.
- Several migrations read or rewrite all rows of a table. Migrations `m20261221_000001`, `m20261222_000000`, `m20261223_000000`, `m20261226_000000`, `m20261227_000000`, `m20261230_000001`, `m20261231_000000`, `m20270101_000000` run in one transaction each. Migrations `m20261221_000002`, `m20261230_000003`, `m20270102_000000` run each statement separately, outside a transaction. The statements follow.
    - `m20261221_000001`: UPDATE of `cached_path.nar_object_storage_key`, INSERT of one legacy row per `cached_path` row into `store_path_content_producer`, UPDATE of `cached_path_signature.store_path_hash`.
    - `m20261221_000002`: DELETE of duplicate `cached_path_signature` rows.
    - `m20261222_000000`: UPDATE of `user`.
    - `m20261223_000000`: UPDATE of `team_user`.
    - `m20261226_000000` and `m20261227_000000`: UPDATE of `derivation_output`.
    - `m20261230_000001`: UPDATE of `derivation` with the build limits of all `derivation_build` rows.
    - `m20261230_000003`: DELETE of `eval_cache_store` rows without a project and of duplicate `eval_cache_store` rows.
    - `m20261231_000000`: UPDATE of `role` and `api`.
    - `m20270101_000000`: DELETE of all `cli_device_authorization` rows.
    - `m20270102_000000`: run the DELETE of `cached_path` rows with no file hash, NAR hash or NAR size, and the UPDATE of `derivation` rows whose `.drv` file or input source was removed, in one transaction. Run a VALIDATE scan on `cached_path` after the transaction.
    - `m20270103_000000`: run DELETE of `cached_path` rows with unconfirmed upload and UPDATE of `derivation` rows whose `.drv` file or input source was removed, in one transaction.
- Plan the upgrade as a maintenance window if any of `cached_path`, `cached_path_signature`, `derivation`, `derivation_build` or `derivation_output` contain more than 20 million rows.
- Migration `m20270105_000000` used `CREATE INDEX CONCURRENTLY` to create index `idx-store_path_content_producer-cached_path-kind` on `store_path_content_producer` (columns `cached_path` and `kind`). The index build doesn't block writes. More rows in that table make the index build take longer.
- The 2.1 database migrations wait up to 5 seconds for a table lock. A migration that can't acquire the lock within 5 seconds causes the server startup to fail and the server to stop. Restart the server.
- Release 2.1 does not write to column `cli_device_authorization.token`. Expired sign-ins clear it. The next release does not keep that column.
- Build limits come from `derivation` in release 2.1. Columns `derivation_build.timeout_secs` and `derivation_build.max_silent_secs` fall out of use in that release. Both columns leave the schema in the next release.
- Column `cached_path.confirmed` and index `idx-cached_path-unconfirmed` have no use in release 2.1. Both disappear in the next release.
- Column `eval_cache_store.project` is NOT NULL in the next release.

### Repository URLs

Tasks and build requests accept only these formats as the repository URL. All formats except scp work with the `git+` prefix.

- URLs for `https://`, `http://`, `ssh://`, and `git://`.
- scp format with a user, such as `git@host:path`.

API requests with other URLs receive a refusal response with the text below.

- Local paths, `file` URLs, and flake references such as `path:` and `github:`.
- The `host:path` form with no user. Use `git@host:path` or `ssh://host/path` instead.
- URLs with `#` or a backslash.
- URLs that have ``-`` as the first character of the host or user.
- `git://` URLs with something other than a port number after `host:`. Port 9418 was the fallback before.

```text
Invalid repository URL; use ssh://git@host/path, git@host:path, https://host/path or git://host/path
```

- Saved tasks that contain a refused repository URL fail with an invalid URL error on every poll. The only way to resume polling is an edit of the repository URL by an admin.
- Workers permanently fail jobs that have a refused repository URL.
- Admins check the repository URL for each task in the task settings or in `tasks.<name>.repository` in the state file. Rewrite rejected URLs to an allowed format. Rewrite `github:owner/repo` to `https://github.com/owner/repo`, for example.
- Build requests that contain `rev` follow the same rules.
- Build requests that use a `git://` URL save the repository as `git+git://...`. Tasks work the same way.
- Input updates fail for inputs of type `git` in `flake.lock` with a local path.

### Code Source for Fork Pull Requests

- Gradient can reject a clone URL of a fork. Evaluations of fork pull requests fetch from the task repository in that case.
- Clone URLs of a fork also give the same result when the host or the explicit port differ from the task repository. A URL with a port and a URL without a port count as different.
- These evaluations still build the head commit of the pull request.

### Base URL for a Connection to a Git Host

- Gitea and Forgejo connections require `base_url` in both the API and the state file. Requests without that field return `422` together with the text below. GitLab connections without `base_url` use `https://gitlab.com`.
- Base URLs with a user, password, query, or fragment fail validation.
- GitLab connections without a base URL receive `https://gitlab.com` during the upgrade.
- Gitea and Forgejo connections that were saved without a base URL remain. These connections stop working. Changes to these connections need a new base URL.
- Admins set `base_url` for these connections after the upgrade. State files with a Gitea or Forgejo connection without `base_url` or a task whose repository host and connection host differ fail the NixOS system build. NixOS system builds include a state check with `--state-validate`.

```text
Connections to Gitea or Forgejo need `base_url`, the http or https address of the Git host.
```

### Git Host Connections

A task can use an instance connection or a team connection only with a grant for an exact repository match in the project. A project connection can operate without a grant.

- Tasks that already use a connection receive repository access from the upgrade. Upgrades grant this access to each instance connection or team connection. These grants also cover an active action to open pull requests through such a connection. Their source is "upgrade".
- Tasks from the state file receive a grant with source "state file" on their first start after the upgrade. The "upgrade" grant for the same repository does change its source to "state file".
- A task with a repository URL without an owner and name can lose the connection and status reports.
- No grants go to tasks in a project outside the team of the connection. The connection is still configured, but Gradient does reject the connection. There are no status reports, pull requests or webhook triggers.
- Gitea and Forgejo connections don't work for tasks without a base URL (instance, team, project) anymore. Set the base URL first. Webhooks don't start those tasks. Gradient can't send the connection token to the host in the task URL.
- After the upgrade, a task must have a grant in that project to use an instance connection or team connection. A grant is necessary for connection attach. A grant is also necessary for a new action to open pull requests through the connection. A grant is also necessary for a task move to another project.

**Grant Management**

- Superuser can manage grants for instance connections in `/api/v1/admin/git-host-connections/{id}/repository-grants`.
- Team Admin can manage grants for team connections in `/api/v1/teams/{team}/git-host-connections/{id}/repository-grants`. These grants apply to projects in that team only.
- Use `GET` to list grants, `PUT` to create grants and `DELETE .../repository-grants/{grant}` to delete grants.

**State File**

State file tasks in any of these cases halt server start, with the task name in the error.

| Case | Fix |
|---|---|
| Team connection for a project outside that team | Move the project into the team, or use an instance or project connection |
| Gitea or Forgejo connection without `base_url` | Set `base_url` on the connection |
| Repository URL on another host than the connection | Correct the repository URL |
| Repository URL without owner and name | Correct the repository URL |

- Grants that use `state file` as source follow the state file. They disappear after removal of the task from the state file.
- Admin-created grants remain.
- `upgrade` grants without a task in the state file remain until deletion by an admin.

**API Clients**

- Requests with a connection that the task can't use receive `403` with the text below, instead of the former `400` texts.
- New audit events: `git_host_connection.repository_grant.create` and `git_host_connection.repository_grant.delete`.
- Repository names with GitLab subgroups, such as `sub/app`, work in grants. Names with the `.git` suffix and owners or names above 255 characters receive `400`.
- A `PUT` for a repository with an "upgrade" or "state file" grant creates an admin grant with `200`, not a `409`.
- Entries of a team grant list can have a null `project_name` for a project outside the team.

```text
This task can't use Git host connection {id}: This connection has no grant for this repository in the task's project.
```

**Connect Flow**

- Users now complete the Gitea and Forgejo connection flow for a project on the project page of the signed-in user.
- Connection flows in progress during an upgrade fail once with a message. Retry the connection.
- The redirect URI registered at the Git host is still `{serve_url}/api/v1/git-host-connections/oauth/callback`. Gitea and Forgejo need no change.

### Editing a Connection to a Git Host

- Edits that change `git_host_type` delete the stored access token, its refresh token and expiry time, and the webhook secret of the connection. Edits that change the scheme, host, or port of `base_url` delete the same values.
- Project, team, and instance connections follow the same rule.
- A trailing slash, an explicit default port, and a change to the path alone do not count as changes. A switch from https to http on the same host is a change.
- The `access_token` or `secret` values from the same request go to storage in Gradient.
- Connections without them get no access token afterwards. The connection looks the same as a connection that never had an access token in that case.
- Paste the token again, or sign in again for a Gitea or Forgejo connection created through sign-in. Install the webhook again, or set a new secret.
- Connections that receive events get a new webhook secret with that edit if the request doesn't send `secret`. Responses show the new secret once in `generated_secret`, same as on creation. Webhooks on the Git host need the new secret.
- Connections that report commit statuses reject such an edit with `400` and the error text below for requests with no new access token. Such requests save nothing. The fields of the connection keep their current values.
- Tokens from sign-in via the administrator's OAuth2 application work only on connections whose base URL has the same scheme, host and port as the application. Gradient rejects all other uses of these tokens.

```text
The Git host URL and access token are required to report commit status.
```

### Token for the Matrix Action

- Matrix action edits fail with `400` and text below on homeserver URL scheme/host/port change without new `access_token`. Tokens remain. Path-only changes preserve them.

```text
Send the access_token again if the homeserver URL moves to another scheme, host, or port.
```

### Credentials for an Upstream Cache

- Upstream caches that use HTTP accept `credential` in the API, either `basic` with `user` and `password`, or `bearer` with `token`.
- The state file can take `basic_auth_user` with `basic_auth_password_file`, or only `bearer_token_file`.
- Credentials need a `https://` URL. Credentials for a `http://` URL fail validation.
- Usernames that contain `:` don't pass validation. Empty or whitespace values for `basic_auth_user` make state file validation fail.
- Upstream URLs with a user, password, or query get `400`. Clients of the API put the user and password in `credential`.
- The API response includes only `credential_scheme`, not the credentials themselves.
- `PATCH` requests that move the URL to another scheme, host or port must send `credential` again, or `{"scheme":"none"}`.
- Workers never fetch from an upstream cache with a stored credential. Only the server can fetch from such caches, for pull-through, build logs and the Test route.
- The column `cache_upstream.api_key` now has the name `encrypted_credential`. Hand-written SQL needs the new name.

### Existing Upstream Caches

The server checks every saved upstream URL on the first start after an upgrade.

- User and password in the URL of an HTTP upstream cache move into a stored `basic` credential.
- The moved credentials still work on `http://` URLs. There is a warning in the log. Change these URLs to `https://`.
- Upstream caches with a query in the URL become inactive.
- HTTP upstream caches that hold a stored credential and a user or password in the URL become inactive.
- Upstream caches for Gradient Proto go inactive when their URLs contain a username and password.
- Inactive HTTP upstream caches need a fixed URL through `PATCH`. `active=true` is necessary after that. Upstream caches for Gradient Proto need a new entry.
- `PATCH` requests that carry `active=true` recheck the stored URL.

```text
Upstream cache is now inactive. The stored URL has a query, or the user and password can't move to credentials. Fix the URL, then set the upstream active again.
```

- Stored NAR URLs that contain a user, password, or query receive a one-time clear. Pre-signed links with a query receive the same one-time clear. Later lookups store these URLs again.
- Deleted upstream caches lose their stored NAR URLs.
- Upstream metrics use the old URL as key. Charts show two entries for each upstream cache until the end of the retention period.

### Upstream Cache Limit

- A cache can have up to 32 upstream caches.
- Caches above the limit keep working. New upstream caches receive `403` until fewer than 32 remain.
- State files with more than 32 upstream caches for one cache fail validation. The server can't start until the list is shorter.

### Hidden URL Parts

- The upstream list is one of five outputs that omit the user, password and query parts of stored upstream URLs. The other four are state export, evaluation waiting reason, report export and cache board.
- Upstream lists now have a new field `stored_url_has_user_password_or_query`. The value is `true` for a stored URL with a user, password or query part.

### Upstream Narinfos

Upstream cache narinfos now go through a single strict parser on the server. Narinfos that Nix, cache.nixos.org and common cache servers write remain unaffected.

- Rejected forms include a key repeated twice (except `Sig`), a `Key:value` with no space, CRLF line endings, whitespace around a value and empty lines (including the second trailing newline).
- Rejected forms also include keys with characters outside ASCII letters and digits, plus a `References` entry or `Deriver` that's not a store path name.
- `FileHash`, `FileSize` and `Compression` stay optional.
- The server treats a rejected narinfo as missing from that upstream cache. The server does try the next upstream cache. The request receives `404` when no cache is left. Server logs contain the reason.
- The server renders the narinfo of an upstream path from checked values in a fixed key order. Unknown keys (such as `System`) no longer pass through.
- The JSON format does not include `FileHash` and `FileSize` when both fields are absent from the upstream cache.
- No schema or configuration changes.

### Destinations in Private Networks

The server connects only to public IP addresses for upstream cache URLs, Git host API URLs, action URLs, outbound webhook URLs, Git repository URLs of tasks (git, http, https, ssh) and the SSH host key scan by default.

- Gradient does not accept hosts with loopback, private or link-local addresses. Gradient also does not accept hosts with an address of one of the server's own network interfaces.
- Admins list the allowed targets with the NixOS option `outbound.allowedNonPublicNetworkTargets` (`GRADIENT_OUTBOUND_ALLOWED_NON_PUBLIC_NETWORK_TARGETS`). Private targets have no entry in the default value (`[ ]`).
- Entries accept a CIDR range, an IP address, or an exact-match hostname. Add the API address and the repository address of self-hosted Git hosts and internal caches here.
- Existing upstream caches and webhooks with a private address or the server's own address stop working after the upgrade until they appear in this option.
- Tasks that have repositories on private addresses fail to fetch after the upgrade. Fetch can resume only after that host is in this option. The standalone image can read this option from the `GRADIENT_OUTBOUND_ALLOWED_NON_PUBLIC_NETWORK_TARGETS=<targets>` line in `/var/lib/gradient-standalone/server-environment`. HTTPS Git connections share certificate sources with other Gradient connections (system store, `SSL_CERT_FILE`, `SSL_CERT_DIR`) and ignore `NIX_SSL_CERT_FILE`, while server certificates need a subjectAltName host name.
- Workers apply the allowlist of the Gradient server that they connect to when their jobs open Git connections. Workers receive the allowlist at session start and have no configuration of their own. Git connections from the Gradient server and workers fall under the allowlist, not downloads Nix makes itself, such as flake inputs and fixed-output builds.
- Refused upstream caches produce one warning each in the log. Changes in the refusal reason produce the warning again. The log fields are `upstream`, `host` and `reason`. The warning prefix is `The server refused to fetch from this upstream cache.`.
- Rejected webhook deliveries show the text below in `error_message` of `GET .../webhooks/{id}/deliveries`.
- Rejected repository checks and host key scans display the same text as rejected Webhook deliveries. That text is below.
- Hosts in `giteaApp.instanceBaseUrl` stay reachable without an entry.
- The upstream host must resolve at creation time. An HTTP upstream host must also resolve at `PATCH` time for the URL.
- Hostnames without an address, or with only refused addresses, receive the text below.
- A failed read of the addresses of the network interfaces can block every destination. Manual server units and worker units need `AF_NETLINK` in `RestrictAddressFamilies`.

```text
The server can't connect to <host>. The name doesn't resolve, or the address is private and not allowed. An admin can allow the host in setting `outbound.allowedNonPublicNetworkTargets` (`GRADIENT_OUTBOUND_ALLOWED_NON_PUBLIC_NETWORK_TARGETS`).
```

### CLI Downloads

- `download`, `builds sbom`, `evaluation report` and `exec-job artifact download` leave existing files in place. These commands fail with the text below.
- Pass `--replace-existing` to these commands to replace files.
- Files from `gradient build` always overwrite existing files in the result directory.
- The CLI does still write directly to paths that `--output-file` or `--output-file-path` name. `/dev/stdout`, FIFOs and symbolic links work as before.

```text
<path> already exists. Pass `--replace-existing` to replace it.
```

The `gradient build` and `gradient download` commands do not write to a `result` directory or a subdirectory of it. These restrictions take effect when that path is a symbolic link or a regular file. Links from `nix build` to `result` also count. Remove the link or choose another directory name.

```text
Refused to write into <path>: it is a symlink or not a directory. Remove it and run the command again.
```

File names from the server need to be plain file names. The names below stop the download.

- A name with a directory part, a leading dot, or `:`.
- Names that contain control characters or characters that change text direction.
- Names that end with a dot or a space.
- Reserved device names for Windows (such as `CON` and `aux.txt`).

`builds sbom` and `evaluation report` fall back to a fixed file name instead.

### Terminal Output of the CLI

- Logs, names and error texts from the server reach the terminal with colours only. Other escape sequences, control characters and text direction characters do not reach the terminal.
- Progress lines that a carriage return overwrote show only the final state. The output from `10%\r20%` is `20%`.
- Log lines display at their newline. Final lines without a newline display at the end of the stream.
- Literal escape sequences in logs, such as `\u001b`, `\n`, `\t`, stay as plain text.

### MCP Server

- `run_gradient_command` can run only the commands that appear on its list. Commands that have no entry on the list can't run.
- Newly refused commands are commands that set secrets or write local files, `git-host-connection create` and `edit`, `cache upstream add` and `exec-job console`.
- The server rejects `project select` and `task select`. MCP clients pass `--project` and `--task` instead.
- Users who relied on a command that MCP refused run it in a terminal themselves.
- Refusals answer with the text below.

```text
`gradient <command>` can't run here. <reason>
```

### Input Fetching and Build Reports

- Evaluations of different projects no longer share an input fetch. Instances with many projects that use the same inputs see more fetches.
- The new option `scheduler.inputFetchTimeoutSecs` can set the time that workers get to respond to input fetches. The default is `3600` seconds.
- A different worker that can fetch that input takes over a fetch with no response in time. Waiting evaluations fail with the first text below if no such worker can take over.
- Input fetches that no worker can take fail their waiting evaluations with the second text below. Count the same time from the first request.
- The server stopped asking the same worker for the pinned fetch after that worker returned a different store path. The fetch can go to another worker. Otherwise the evaluations fail with the third text below, where both store paths appear.
- The server accepts only one report of the outputs of a build per dispatch. The only source of that report is the worker that the dispatch assigned.
- Build output reports that arrive after a closed dispatch get no processing at the server. Closed dispatch states include requeue, build end, and abandonment.
- Workers on the same release need no changes. Discarded reports show up in the server log as warnings that contain the final text below.
- The server filter can exclude build artifacts from a build report for empty path segments, `.`/`..` segments, backslashes, and control characters. The server can write a warning to the log. The build can stay unchanged.

```text
No worker responded to the input fetch within <seconds> seconds
No worker accepted the fetch of input <input> within <seconds> seconds
The worker answered the input fetch with store path <answered>, not with the store path <pin> that the content hash of the request names.
Ignoring a second report for a dispatch, or build output when this worker has no active dispatch.
```

### Evaluation Cache

- Segments of the evaluation cache now belong to one project, even when several projects use one shared cache. Projects no longer reuse segments from each other.
- The upgrade deleted all existing segments once. The database migration removed the rows. A one-time cleanup during storage maintenance removed the stored objects.
- The first evaluation of each flake and project starts cold after an upgrade. It can take longer.
- All evaluation cache fetches get a miss until the clean-up finishes. Compaction can't run before then. The server logs contain the text below.
- Admins can see clean-up completion from row `m20261230_000000_delete_eval_cache_segments_modified_before_project_column` in table `storage_migration` with `applied_at` set. Log lines stop after that.
- Cleanup operations also remove segments uploaded within 15 minutes after the database migration. Affected projects run one more cold evaluation.
- Only evaluation jobs can pull and upload segments. The server does not accept uploads from build jobs or exec jobs. Custom worker builds must not upload segments from those jobs.
- The upgrade discarded compactions that were queued before it. A warning appeared in the log.
- Project deletions remove the segment rows of those projects. Sweep runs remove stored segments without a row once those segments are older than `gc.narUploadGraceHours`.

```text
All evaluation cache pulls get a miss until the storage migration has run.
The code doesn't compact the eval cache until the one-time deletion can apply to segments written before the upgrade.
```

### Password Sign-In

- Five attempts with a wrong password on one account start a wait. Sign-in with a password and the password check for account deletion then return HTTP status `429`, error code `rate_limit_exceeded`, and a `Retry-After` header in seconds. Wait periods start at 1 second, double after each further wrong attempt, and reach a maximum of 15 minutes.
- Attempts that fail with an error or that the client cancels count as wrong password attempts.
- Requests skip the wait if the account has a usable browser session on the network. Sessions from `gradient login` don't count. A network is an IPv4 address or an IPv6 /64.
- Other networks receive `429` even with the correct password while the wait is active. A third party who knows the account email address can keep sign-in with that account password in a wait state. The user can still sign in from a network that has a valid session for that account. The user can also sign in through an external identity provider, an existing session, or an API key.
- Wrong-password counters live in process memory. A server restart clears them. Multiple server instances don't share them.
- Parallel slots serve password hashing. Their number is at most half of the CPU cores on the server. Sign-in, registration, account deletion and creation of worker tokens and connection tokens return `503` with `Retry-After: 5` when no slot is free within 5 seconds. These `503` answers don't count as wrong password attempts.
- API clients wait for the time in `Retry-After` before a retry.

### IPv6 Rate Limits

- Rate limits group IPv6 clients by /64 network, not by individual address. Store routes over gRPC follow the same rule. Clients in one /64, such as an office or a pool of CI runners, share a single limit.
- Reverse proxies outside `http.trustedProxies` put all clients into one network. These clients share one limit. A usable browser session can exempt all clients from the wait after wrong password entries. Add the proxy range to `http.trustedProxies`.

### Session Lifetime

- Sessions from `gradient login` end at the latest 30 days after sign-in. All other sessions end at the latest 90 days after sign-in.
- Renewals no longer extend a session past that end.
- Sessions older than that end at the upgrade. Their users sign in again.
- The session list shows only sessions that are still usable.

### CLI Sign-In

- Sign-ins that started before the upgrade and did not complete with `gradient login` no longer survive the upgrade. Run `gradient login` again.
- The approval page stopped reading the code from the link. Users type the code shown in the CLI.
- Server links no longer contain a code. `verification_uri_complete` and `verification_uri` now have the same value. Scripts against the API see `verification_uri` and `user_code` instead.
- CLI sessions start at approval collection, not at approval in the browser.
- CLI calls receive `cli_auth_expired` after approved browser sessions end or users become deactivated in the meantime.

### CLI Session Limits

A session from `gradient login` can't perform the actions below. These requests receive a `403` with the code `cli_auth_needs_browser_session` and the text below.

- Create, change, revoke, or delete API keys.
- Add or remove SSH keys on the account.
- Change the username, name, or email address.
- Delete the account.
- Link or unlink sign-in providers.
- Approve or deny a sign-in from the CLI.
- End other sessions.

```text
A sign-in from the CLI can't do this. Sign in through the browser.
```

Users sign in through a browser for these actions. Scripts and CLIs can use API keys created in the browser. API keys receive `403` on these routes as before.

### Derivation Files

The server records each derivation only from a validated `.drv` file. Evaluation workers upload each `.drv` file before reporting a derivation.

- Upgrade the evaluation workers together with the server. Workers in this release report a derivation after its input derivations.
- Old evaluation workers fail evaluations where new derivations span multiple report batches. These evaluations display the first text below.
- Older evaluation workers sometimes report a derivation before the `.drv` upload is complete. These evaluations fail with the second text below.
- The first evaluation of each project is slower after the upgrade. That slowdown is one-time. Workers report all derivations again and upload the `.drv` files to verify them again. Later evaluations report only new derivations.
- Evaluations fail with the second text below if the reported `.drv` file is absent or untrusted, or its store path doesn't match. Trusted files come from workers of the project. Trusted files also have, as in [Trusted Build Outputs](#trusted-build-outputs), the signature of a cache that the project can read.
- Evaluation also fails for `.drv` files when the output paths don't follow from their content.
- Worker reports of system, outputs, inputs, and build limits have no effect on the server. Those facts come from the `.drv` file.
- The build limits `timeout_secs` and `max_silent_secs` come only from the `.drv` file. Later evaluations of another project no longer change the limits of a shared build. The API fields and the report table `derivation_build` keep both names.
- Build requests over the `ssh-ng://` store require the `.drv` files of the request in the project caches. The project must trust those files. Refusal messages show the file to copy, as in the third text block below.
- Evaluations fail with the fourth text below when the server cannot save a batch of reported derivations. Such evaluations completed without those derivations before. The cause is only in the server log. Re-run the evaluation.
- Nix clients receive the same text for build requests over SSH when the server can't save the derivations.

```text
The server rejected the derivation file that was reported: <input> is an input derivation of <dependent>. The evaluation worker has not reported the `.drv` file for <input>. The database does not hold a verified hash modulo for <input>. Two causes are possible.

Evaluation workers older than the server report dependent derivations first. Upgrade the evaluation worker together with the server.

The cleanup of old unreferenced derivation rows deleted the row for <input> during this evaluation. Run the evaluation again.
```

```text
derivation file <path> was not uploaded or does not match its path
```

```text
<path> is not in the project caches, copy it first
```

```text
The server failed to save the batch of derivations. Evaluation can't continue: <cause>. Run the evaluation again. The server log records the details.
```

### Cache Uploads

The checks in [Uploads](#uploads) apply to uploads from all workers.

- The server records the derivation of a build job as the deriver of the build output. A worker declaration of a deriver can't change this.
- A build job can upload paths that are not enumerated outputs of the derivation. Those uploads have no deriver. Closure paths and floating content-addressed outputs are examples.
- All readers of a cache several projects write to get a path's first signed content from any project's worker. They trust all these workers.

### Build Time Limits

- Builds now stop within 7 days, even without `timeout` or when the derivation has `timeout = 0`. Builds without build output stop after 7 days too. The `build.maxTimeoutSecs` and `build.maxSilentSecs` options set both limits. To disable a limit, set the option to `0`.
- The server records at most 2000 phases per attempt of an exec job. Later phases of the attempt are ignored.
- The log for one attempt of a build or exec job can hold up to 128 MiB. Later output is left out and the log ends with a note.
- The outputs of one exec job have a total size limit of 50 GiB by default. Set `services.gradient.exec.maxOutputBytesPerJob` to another number of bytes, or to `0` for no limit. The value `null` is no longer valid.

### Build Estimates and Memory

- Estimates of peak RAM for a build now leave out page cache. Workers that use `worker.build.cgroup` sample RAM the kernel cannot reclaim every 2 seconds. Builds that handle many files, such as the kernel, get lower estimates and more cores. Old, too-high samples drop out of the estimate as new builds arrive. The newest 20 samples per package remain. No action needed.
- Builds with predicted RAM above the RAM of all workers the project can use no longer fail with reason `not enough resources`.
- Builds that fit no worker even at 1 core with RAM proportional to cores wait for the largest connected worker that the project can use. They run there. Smaller workers reject them.
- These builds no longer fail before an out-of-memory kill. Kills at 1 core end the build with the text below.
- Attempt records from before the upgrade keep reason `not enough resources`.
- Projects collect their own samples only from trusted workers. All samples from all projects still feed the shared estimate. Their own samples cover predicted RAM, build time and the lower bound for RAM. Kills on trusted workers count toward core limiting after an out-of-memory kill. The project's own kills on any worker also count. Register project workers or grant Workers [grant](../concepts/teams.md#grants) to a team on the project to get own estimates.
- Samples from before the upgrade have no worker information. They count only toward the shared estimate across all projects. Builds after the upgrade use that shared estimate. Only builds on workers trusted by the project end the use of the shared estimate once metrics arrive.
- The stored metrics keep the declared values when reported peak RAM or core count is higher than the worker declaration. The stored metrics keep the sent numbers when the reported core count is higher than the number sent with the job. Reports of 0 keep no value.
- Retries after an out-of-memory kill always finish. Kills qualify for a free retry on fewer cores when three conditions hold. Attempts require a known project. Builds use more than 1 core. Builds use fewer cores than every earlier kill of that derivation in the same project. All three conditions trigger the free retry. Other kills consume a build attempt.
- Kills recorded for another project on a worker that this project does not trust do not lower the core count for this project. Kills of other projects never block the free retry.
- The new nullable columns `worker_registration`, `team_worker`, `project` in table `derivation_metric` come from a migration. No action needed.
- A migration copies the derivation traits, output hashes, output NAR size, dispatched job and upload time into each `derivation_metric` row. The table loses its foreign key to `derivation`.
- The migration adds the columns `upload_ms` and `completed_at` and an index on `coalesce(completed_at, created_at)`. The index build can't block writes.
- Builds completed by a server of the previous version during a rolling upgrade get no output size or upload time.
- Build history now outlives garbage collection of the derivation. Garbage collection can no longer limit the size of table `derivation_metric`. Rows stay until the `retentionDays` pass can delete them.
- Instances with `retentionDays = 0` keep every row and the table can grow without limit.
- The scheduler can load the build history of the last `retentionDays` into memory. Instances with `retentionDays = 0` load the last 90 days.
- The migration fills existing rows in one pass. Expect seconds to minutes for millions of rows (estimate). No action needed.
- The dashboard CPU time of superusers can include builds of deleted derivations. The CPU time of other users still can't include them. Both values can differ even on an instance with a single project.

```text
ran out of memory with 1 core
```

### Exec Guest Directories

- Guest supervisors reject guest directories owned by root. Set directory ownership to the worker user, as in the NixOS module.
- Guest supervisors keep ``control.sock``, ``console.sock``, and ``console.log`` in ``/run/gradient-guests/<guest id>``. Create that directory, give root ownership, and clear write bits for group and others.
- The NixOS module creates that directory through ``RuntimeDirectory`` in ``gradient-guest@``. Custom units create it as root, with group ``gradient-worker``, mode ``0750``.
- The virtiofsd socket moved from ``<guest directory>/mounts/<tag>.sock`` to ``/run/gradient-guests/<guest id>/<tag>.sock``.
- Supervisors reject ``serial.sock`` and ``vsock.sock`` if the paths are symlinks or belong to another user.
- Supervisors open guest directories with ``openat2``. Worker hosts need Linux 5.6 or later.
- Stop running guests before the upgrade. New workers don't find the control sockets of old guests. Old supervisors misread the changed ``PrepareMount`` requests.

### Exec Mounts

- No `exec.mounts.*.path` can contain a symlink. All ancestor directories belong to root. They have no group or other write bits.
- Jobs that request a mount with a path outside these rules fail permanently without retry. Failure messages list the directory and the reason.
- Move such a path outside a directory such as `worker.baseDir` and set the resolved path.
- The rules reject a mount `path` that is exactly `/`.
- Supervisors create the per-job directory `<mount path>/<guest id>`. Only the worker user can own an existing directory at that path. Other owners, root included, cause permanent job failure.
- Supervisors reject a read-only mount that jobs request as writable.
- Mount names can contain 1 to 64 ASCII letters, digits, `-` or `_`. The names `work`, `control`, `console` belong to the worker.
- Mount names are unique per worker. Use different names to assign different paths to different projects.
- The worker and supervisor do not start with an incorrect mount name. NixOS evaluations fail with the text in the block below.

```text
duplicate mount name "<name>". Each mount must have a unique name on the worker.
services.gradient.worker.exec.mounts: invalid mount name for <names>. Mount names can contain 1 to 64 ASCII letters, digits, -, and _. The names work, control, and console belong to the worker.
services.gradient.worker.exec.mounts: the mount names <names> appear on more than one entry. Each mount needs its own name.
```

### Worker Resources per Project

- `services.gradient.worker.exec.sops.files`, `exec.mounts` and `exec.devices` entries need `projects`. The value is `"all"` or a list of project UUIDs. NixOS evaluations fail without it.
- Entries in `exec.sops.files` change from a path to `{ path = ...; projects = ...; }`.
- `GRADIENT_WORKER_EXEC_SOPS_FILES` is a JSON list of `{ "path": ..., "projects": ... }` entries. Workers reject the old comma-separated list at startup.
- Jobs for other projects fail permanently with the same error as a missing secret, mount or device class.
- Jobs that request a device class the worker doesn't offer to that project fail permanently. Before, a job waited for a free device.
- Exec jobs go only on workers that offer the secrets, mounts and device classes for the project of the job. The scheduler is responsible for that placement.
- Server secrets with the same name as a worker secret for another project no longer fail with "found in two sources".
- Secret names must be unique across all sops files for one worker and across files for different projects. Duplicates stop worker startup with the text below.

```text
secret "<name>" found in two sources: <first>, <second>
```

### Exec Work Disk

- Exec jobs without ``diskMb`` receive a work disk of 2048 MB by default, not a shared host directory.
- The checkout must fit. Larger checkouts fail the job permanently with the text below.
- Such jobs reserve 2048 MB in the worker's disk budget. Smaller disks run fewer jobs at a time.
- Guest images with an agent below guest protocol 5 fail with a permanent error. Rebuild custom guest images.

```text
the checkout does not fit in diskMb = <n>
```

### Local Worker on the Server Host

- The local worker on the server host (`services.gradient.localWorker`) can no longer join new projects.
- Admins grant the worker for each project. They add team `server` in the project, under **Settings -> Workers -> Grant Team**, then **Grant**.
- The API accepts `POST /projects/{project}/teams` together with `{"team": "server", "workers": true, "users": false}`.
- The state can take `services.gradient.state.projects.<name>.teams = [ { team = "server"; users = false; workers = true; } ]`.
- Set `services.gradient.grantLocalWorkerToNewProjects = true` to restore the previous behavior. Projects that had grants before the upgrade keep them.
- Only superusers create projects by default in installs that enable the local worker. Set `services.gradient.permissions.createProject = "everyone"` to restore the previous behavior.

### Registration

- Sign-up without an admin is off by default on every install. Set `services.gradient.registration.enable = true` (`GRADIENT_REGISTRATION_ENABLE`) to keep registration open.
- On an instance with no sign-up, declare the first superuser with `services.gradient.state.users.<name>.superuser = true` in the state.

### Guest Network

- Networked guests on one exec worker can no longer reach each other.
- Guests also lose private network (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10`), link-local addresses including `169.254.169.254`, loopback, and all host ports. Guests can still use DNS on the bridge address while `exec.nameservers` is empty.
- Guests can still respond to connections from outside. This includes other nodes of a multi-node job on another worker.
- Guests can still reach the internet through NAT as before. IPv6 traffic from guests cannot pass without `exec.subnet.v6`, see [Guest IPv6](#guest-ipv6).
- Guests can't use another guest's address. The supervisor does reject a tap for addresses outside the range of `exec.subnet.v4` or for the network, broadcast and bridge addresses.
- Invalid `exec.subnet.v4` values stop the supervisor at startup.
- `exec.allow.allowedPrivateNetworks` and `exec.allow.guestConnectableHostTcpPorts` open a single target again. See [Limit the Guest Network](../exec/worker.md#guest-network). Multi-node jobs across workers need the allowlist on every worker.
- The module does load tables `bridge gradient-guests` and `inet gradient-guests` through unit `gradient-guest-nftables`. Both `nft` and `ip` are necessary for the supervisor. Both go on the supervisor's path through the module.
- Run `systemctl reload gradient-guest-nftables` after the manual `nft flush ruleset`. Running guests with a network connection have no filter until that point. New jobs that use a network connection fail.
- Guest tables remain after stopping `gradient-guest-nftables`. Both tables need manual deletion once exec is off.
- Reload, restart, stop, and start of `nftables.service` delete the guest tables when `networking.nftables.flushRuleset = true` is set. The worker module can add steps to `nftables.service` that restore the guest filter after a stop and after a start. systemd can reload or restart `gradient-guest-nftables` through reload or restart of `nftables.service`. Running guests lose the filter for a few milliseconds each time. Two such gaps occur during a restart.
- Root can remove the guest filter on the worker host with `nft flush ruleset`, manual deletion of guest tables, or a flush at `gradient-guest-nftables` shutdown. Guests keep unfiltered network access until the tables return. See [Filter Tables](../exec/worker.md#filter-tables).
- Guest supervisors keep one record per networked guest in `/run/gradient-guest-tap-addresses` (owner root, mode 0700). Don't edit these files.

### Worker and Guest Supervisor Order

- The worker and the guest supervisor use guest protocol 10 for the guest address in `PrepareTap`. Both come from the `gradient-worker` binary on one host.
- Guest images need no rebuild for protocol 10. Images only need the line in [Exec Work Disk](#exec-work-disk) about guest protocol 5.
- A protocol 9 or older worker can't send a guest address. New supervisor units reject the tap with the text below. Networked guests don't start.
- Restart `gradient-worker` during the upgrade. Workers start a new supervisor unit for each new guest.
- Networked guests from before the upgrade have no entry in `guest-tap-addresses`. The filter rules in `gradient-guest-nftables` drop traffic from those guests after the load. Stop running guests before the upgrade.

```text
tap "<name>" with no guest IPv4 address
```

### Guest IPv6

- `exec.subnet` is now an attribute set with `v4` and optional `v6` keys.

- The variable `GRADIENT_WORKER_EXEC_SUBNET` is now `GRADIENT_WORKER_EXEC_SUBNET_V4`. The new `GRADIENT_WORKER_EXEC_SUBNET_V6` is optional.
- The old `GRADIENT_WORKER_EXEC_SUBNET` variable can remain in the worker environment, for example through `environmentVariables`. Workers with that variable stop at startup with the error below.

```text
The worker won't start when the removed `GRADIENT_WORKER_EXEC_SUBNET` environment variable is set. Rename it to `GRADIENT_WORKER_EXEC_SUBNET_V4`.
```

- Two error texts change. The old texts `no free guest address in exec.subnet` and `two nodes have the guest address` no longer appear. Update alerts and log searches for them. The new texts are below.

```text
No free guest addresses in `exec.subnet.v4`
Two nodes have guest address <address>. Assign a unique exec.subnet.v4 to each exec worker.
```

- Workers do not start for v6 subnets without v4 subnet, with prefix length outside 64 to 96 plus v4's prefix length, or nonzero host bits.
- Guest images need a rebuild to get IPv6 from `exec.subnet.v6`. Old images keep working with IPv4 only. They have no IPv6 at all. Rules in the bridge filter drop those IPv6 frames. Workers write the line below to the job log once per job.

```text
The guest image is too old for IPv6. The protocol of the guest agent in this image is <version>. The first protocol with IPv6 support is 11. IPv4 is the only option for this job. Rebuild the guest image to provide IPv6 for the job.
```

- Set `exec.allow.blockedGlobalIPv6Networks` for `exec.subnet.v6`. Add the host's own LAN prefix to this list.

- `exec.subnet.v6` and `exec.allow.network` together enable IPv6 forwarding and masquerade host-wide via `networking.nat.enableIPv6`. All interfaces also get `accept_ra = 2` from the same option. Hosts with static IPv6 addressing now accept router advertisements that they ignored before. Hosts that get addresses via kernel SLAAC keep the default route only because of value 2.
- Hosts that obtain their own IPv6 address through kernel SLAAC need to check the default route after the switch.
- The `exec.allow.allowedPrivateNetworks` setting can also accept IPv6 networks. Those IPv6 entries only take effect on workers with the `exec.subnet.v6` option set.
- Guests with IPv6 can't reach IPv6 destinations outside `2000::/3` unless `allowedPrivateNetworks` entries include those destinations. Guests also can't reach `2001::/23`, `2001:db8::/32`, `2002::/16` and `3fff::/20`. Guests can't ping the IPv6 gateway. DNS queries use IPv4.
- Records in `/run/gradient-guest-tap-addresses` use a three-line format. The three lines are an IPv4 entry, an IPv6 entry or an empty line and a guest ID. Stop running guests with network connectivity before a worker upgrade, or reboot those guests with the upgrade. Guests that stay up across an upgrade keep an old-format record. The new release can't parse that record. Stops of other guests invoke cleanup. That cleanup can treat the record as residue and delete the tap and set entries of the running guest. Host reboots remove old records. Those records exist under `/run`. Scripts that load guest rules skip records that don't have three lines and write the line below to stderr.

```text
Skipped record <record>: it doesn't contain 3 lines
```
