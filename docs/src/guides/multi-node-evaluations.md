<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Run Multi-Node Evaluations

Up to four workers share one evaluation of a large flake. New commits wait less.

**Requirements:**

- At least two workers that carry the `eval` capability. Setup steps live in [Add a Remote Worker](remote-worker.md). [Workers of a proxy](../concepts/workers.md#workers-of-a-proxy) never take part
- Enough free RAM on every worker to hold the largest attribute set of the task
- A completed evaluation of the task. Cost estimates come from it

## 1. Enable the Task

=== "UI"

    Open the task settings and check **Enable MultiNode Evaluations (beta)**.

=== "Declarative"

    ```nix
    services.gradient.state.tasks.nixpkgs-fork.multi_node_evaluation = true;
    ```

## 2. Check the Split Rules

Server-side decisions happen once per evaluation, before routing. Splits require every condition below.

| Condition | Rule |
|---|---|
| History | The task has a successful evaluation on one worker. The first evaluation stays on one worker |
| Idle workers | At least 2 eval workers without a running evaluation. At most 4 workers share one evaluation |
| Gain | Split times remain at or below 90 % of the time on one worker. The server can predict the first split from previous costs. Later decisions use the last five measured times of each kind |
| Repeated work | Packages share almost no common work. Workers recompute the common Nix values. Tasks with no measured gain stay on one worker. New measurements happen every 5 to 40 evaluations for the slower method |
| Free RAM | Every worker needs free RAM for the largest set peak of the task |
| Placement | Too few free workers shrink a split. Evaluations with fewer than 2 free workers stay on one worker. The same rule covers a wait of 5 to 30 s without placement. The limit depends on the predicted gain |

## 3. Shape the Split Points

A [wildcard](../reference/wildcards.md) in the task can mark where evaluation splits. Children of the first `*` form candidate units of work.

```
legacyPackages.x86_64-linux.**
```

- `*` can split one level, for example `packages.x86_64-linux.*`.
- `**` can also turn nested sets discovered during listing into units of their own. Large sets like `python3Packages` then split further.

## Verify Deployment

- **Job Board -> Live Jobs** can show one eval row per worker for the evaluation. One of those workers, the primary, fetched the flake. The others are companions.
- The thunk counter of the evaluation shows the sum across all workers.
- Lost workers give back only the running unit of work. The other workers continue.
- The server log line `split cluster dissolved; its evaluation runs on one worker` means no free seats within the wait limit of 5 to 30 s.

## Beta Caveats

- Split decisions happen once per evaluation and server start. A restart can split an evaluation again.
- Busy workers can delay the split by 5 to 30 seconds. The evaluation can then continue on one worker.
- Nested sets found during listing carry no cost estimate.
- Splits with worker loss, a timeout, or out-of-memory retry up to 2 times. After the last retry, the evaluation can restart on one worker once. Errors in Nix code fail the evaluation immediately.

## Next Steps

- [Set Up Clusters](clusters.md)
- [Tune Evaluation Speed](tune-evaluations.md)
- [Evaluation Wildcards](../reference/wildcards.md)
- [Cluster Jobs: Split Evaluations](../contributors/scheduler/clusters.md#split-evaluations)
