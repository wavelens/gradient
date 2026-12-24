<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Report Phases and Upload Outputs

Restart points and result files from within an exec job.

**Requirements:**

- An exec app, see [Declare an Exec App](apps.md)

## 1. Report Phases

Phases show progress in the job log. A resumed attempt can start at the last phase.

```nix
# flake.nix
apps.x86_64-linux.train = {
  type = "app";
  program = "${pkgs.writeShellScript "train" ''
    start=1
    [ -n "$GRADIENT_PHASE" ] && start=$(${pkgs.jq}/bin/jq .next_epoch "$GRADIENT_PHASE_PAYLOAD_FILE") # (1)!
    for epoch in $(seq "$start" 10); do
      checkpoint="s3://models/train/epoch-$epoch.pt"
      python train.py --epoch "$epoch" --save "$checkpoint"
      printf '{"next_epoch": %d, "checkpoint": "%s"}' $((epoch + 1)) "$checkpoint" > state.json
      gradient-phase "epoch-$epoch" state.json # (2)!
    done
  ''}";
  meta.gradient = { devices = [ "gpu:h100" ]; retries = 2; };
};
```

1. Restarted attempts read the last phase name from `GRADIENT_PHASE` and its state file from `GRADIENT_PHASE_PAYLOAD_FILE`.
2. The command form is `gradient-phase <name> [state-file] [--abort stop|finish]`. The state file is optional.

- State files hold a small JSON state, such as the next step and the location of a checkpoint in fast file storage like S3. Large files belong in that storage or in the job outputs, never in a phase.
- Job logs include a boundary for each phase. Raw logs contain line `::gradient-phase:: <name>`.
- Phases trigger event `exec_job.phase`. Details appear in [Events and Webhooks](../reference/events.md).
- Names contain 1 to 128 printable characters. State files contain up to 64 KiB.
- Larger state files fail with `phase payload is <n> bytes, the limit is 65536` and exit with code 1.

### Finish a Phase on Abort { #finish-on-abort }

Phases that start with `--abort finish` run to completion after **Abort**. One example is a database migration that can't stop halfway.

```sh
gradient-phase migrate --abort finish
psql -f migrate.sql
gradient-phase deploy
```

- The program can stop at the next `gradient-phase` call, or exit on its own. The job can then finish as `aborted` and get no automatic retry.
- Phases with `--abort stop`, the default, stop at once on an **Abort**.
- The **Abort** button can change to **Force Abort** on the job page and the evaluation page. The change can happen during the wait for the phase to end. **Force Abort** can stop the job immediately. The CLI flag `--force` can do the same.
- Multi-node jobs ignore the flag and always stop at once.
- Retry attempts start without the flag. Programs that resume a phase midway must call `gradient-phase <name> --abort finish` again.

## 2. Upload Outputs

```sh
gradient-upload model.bin model/weights.bin
```

- Files from `gradient-upload <file> [path]` land under the job. Calls without a path use the file name.
- Paths are relative and `/`-separated, with at most 1024 bytes and no `.` or `..` segment.
- Job pages show every output and its size, live during the upload. Each path links to the download.
- Downloads accept range requests. `curl -C -` can resume a large download, see [API](../reference/api.md).
- Outputs go away with the evaluation of the job.
- The outputs of one job have a total size limit from server option `exec.maxOutputBytesPerJob`, 50 GiB by default. The server can reject an upload over that limit. The value `0` is for no limit.
- Binary outputs stay as uploaded. Secret masks apply to `gradient/continue.json` and `gradient/tree.patch` only.

| Reserved path | Content |
|---|---|
| `gradient/tree.patch` | Diff of `/work` against the commit in `GRADIENT_COMMIT` after the program, new untracked files included. The limit for the diff is 64 MiB. The job log can name files that do not fit. Only Gradient can write the file, see [Open Pull Requests](pull-requests.md) |
| `gradient/continue.json` | Entry points for the running evaluation, see [Chain Evaluations](chain-evaluations.md) |

## 3. Metrics { #metrics }

The job page has a **Metrics** view with CPU, RAM and disk use of the guest over the time since the program started. The view follows the attempt and node picked in the sidebar. Use the peaks to size the guest.

- Tiles show the peak against the usable size and against the requested size. The charts show the average and the peak per time step.
- CPU is the number of CPUs in use, for example 1.7 of 2 and not a percentage.
- RAM is the memory the guest uses without the page cache, because the kernel can free the cache at any time.
- Disk is the use of `/work`.
- The guest samples every second and sends a window every 10 seconds and a last partial window when the program ends. Charts hold at most 300 points.
- Usable size is the memory and disk the guest reports and requested size is the guest size of the job.
- Workers and guest agents too old to send usage windows produce no metrics and the view stays empty.
- Metrics never fail a job.
- The same data is available through `GET /api/v1/exec/{job}/metrics`. The `attempt` and `node` query parameters pick the attempt and the node, see [API](../reference/api.md).

## Verify Deployment

- Job logs show the phase boundaries.
- Phases appear in the **Timeline** of the job page, each one lasting until the next.
- After **Abort**, jobs in a phase with `--abort finish` display **Force Abort** and a notification until the end of the phase.
- Outputs appear on the job page with their size.

## Next Steps

- [Open Pull Requests](pull-requests.md): changes in `/work` as a pull request
- [Chain Evaluations](chain-evaluations.md): `gradient/continue.json`
- [Events and Webhooks](../reference/events.md): `exec_job.phase`
