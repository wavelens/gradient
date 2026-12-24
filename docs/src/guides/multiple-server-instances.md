<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Run Multiple Server Instances

Multiple Gradient servers can run behind a load balancer. They share one PostgreSQL database and one S3 bucket. One server instance can fail. Builds continue.

**Requirements:**

- PostgreSQL 19 on the network, reachable from all server hosts
- S3 bucket for NARs, see [`s3.*`](../reference/configuration.md)
- Load balancer with WebSocket support in front of all server instances. This page doesn't cover setup of the load balancer itself.

## 1. Shared Database

All server instances connect to the same database. Set `postgres.enable` only on the host with the database, not on the server instances.

```nix
# configuration.nix of every server instance
services.gradient = {
  postgres.enable = false;
  database.urlFile = "/var/lib/gradient-secrets/database_url"; # (1)!
};
```

1.  One line such as `postgresql://gradient:<password>@db.example.com/gradient`. Generate the password with `openssl rand -base64 32`.

- Connect directly or through PgBouncer in session mode. Avoid PgBouncer in transaction mode. Session locks don't survive transaction mode.
- Every server instance can open up to 73 database connections with the default settings.

| Purpose | Connections |
|---|---|
| The four pools of [`database.*`](../reference/configuration.md#postgres-sizing) | 64 |
| Refresh of waiting evaluations | 2 |
| Transaction for the graph writer | 4 |
| Liveness lock, lock on shared maintenance passes and the listener for `NOTIFY` messages | 3 |
| Total per server instance | 73 |

- Set `max_connections` to at least the number of server instances × 73, plus headroom for autovacuum and `psql`.

## 2. Same Storage and Secrets

All server instances need the same S3 bucket, the same secret files and the same host keys for SSH.

```nix
# configuration.nix of every server instance
services.gradient = {
  storage.backend = "s3";
  s3 = {
    bucket = "gradient";
    endpoint = "https://s3.example.com";
    accessKeyId = "GK...";
    secretAccessKeyFile = "/var/lib/gradient-secrets/s3_secret";
  };
  secrets = {
    jwtFile = "/var/lib/gradient-secrets/jwt"; # (1)!
    cryptFile = "/var/lib/gradient-secrets/crypt"; # (2)!
  };
  ssh.hostKeyFile = "/var/lib/gradient-secrets/ssh_host_ed25519_key"; # (3)!
};
```

1.  Copy the file from the first server to every other server. Different keys on one server instance sign users out on every request to that instance.
2.  Copy the file from the first server. Only this key can read secrets in the database.
3.  Generate the key once with `ssh-keygen -t ed25519 -N "" -f ssh_host_ed25519_key`, then copy the file to all servers. SSH clients behind the load balancer see one host key.

Server instances don't start next to a running instance with a different bucket or other secrets. The log can contain `is up with a different NAR storage or a different secret`. Local NAR storage under `baseDir` can hold the NARs of a single server instance only.

## 3. Load Balancer

```nix
# configuration.nix of every server instance
services.gradient = {
  listenAddr = "0.0.0.0";
  reverseProxy.nginx.enable = false;
  http.trustedProxies = [ "10.0.0.10/32" ]; # (1)!
};
```

1.  Address of the load balancer. Without this entry all clients share the address of the load balancer for rate limits.

The load balancer must meet these requirements.

- Let requests for a WebSocket upgrade pass through. Workers connect through `/proto`. UI connections use WebSocket.
- Keep idle connections open for a long time (for example, one day). Worker connections stay open between jobs.
- Send the request to another server instance after a failed connection attempt.
- Forward TCP port `2222` to all server instances for [Build over SSH](build-over-ssh.md).

## 4. Same State File

Every server instance needs the same `services.gradient.state`. A shared NixOS module for all hosts is the simplest way.

- Server instances apply their own state file at startup and remove entries not declared in that file.
- Deletions wait while other running server instances use a different state file. Log entries record the other hostnames in that case.
- The host that was updated last can remove the deleted entries during a rollout.
- Even an old state file can remove entries if no other server instances run.
- Hosts can have their own local worker. That worker isn't part of shared state. Hosts with local workers need a different value for `networking.hostName`.
- The local worker of a removed host stays in team `server`. An admin of that team can delete it with `DELETE /teams/server/workers/{worker_id}`.

### Same Settings

- Settings that act on the shared database need the same value on every host: `eval.maxKeep`, `trust.*`, `gc.*`, `metrics.retention*`, `cache.maxStorageGb` and `cache.maxUserStorageGb`.
- The server can compare these settings to other running server instances at startup. Log warnings list the settings that have different values on other hosts.
- The server can lower the number of evaluations kept in a task to `eval.maxKeep` at startup. The server can skip this step with a different `eval.maxKeep` in another running server instance.

## 5. First Start

- Stop every server instance of the previous release first. Then start the new release on all hosts.
- The start order of the new release is free. Only one server instance can migrate the schema at a time. The others wait and start after the migration.
- A new server instance can check the workers that remain on the server from the previous release. The instance can wait up to 4 times `metrics.workerSampleIntervalSecs` (60 seconds at the default) for recent metric samples of those workers. A newer sample within that time can stop startup with an error.

## Failure of a Server Instance

Server instances hold a liveness lock in the database for their entire lifetime. Other server instances monitor these locks.

| Failure | Detection |
|---|---|
| Process crash or `SIGKILL` | Within seconds. PostgreSQL can release locks for closed connections. |
| Host crash or network outage | After about 30 seconds of TCP keepalive with no response. |
| Loss of database connection at the server instance itself | The instance can shut down within 6 seconds. systemd can relaunch it as a new instance. |

The remaining server instances take over afterwards.

- Failed server instances receive an end time. Worker connections of those instances close.
- Workers reconnect to another server instance through the load balancer. Running builds continue there and complete on the first attempt.
- A multi-node exec job can continue if all node workers reconnect to the same server instance within the grace period. Node workers on different server instances restart the job. This restart won't use up retries.
- Jobs of workers that stay disconnected longer than [`proto.assignmentReclaimGraceSecs`](../reference/configuration.md) go back to the queue.
- Remaining server instances send the pending deliveries of the failed instance (commit status, for example).

## Per-Instance Limits

- [Draining](../ui/administration.md) applies to all server instances. Restarts don't reset it.
- Rate limits and per-IP connection limits have separate counts for each server instance. Two server instances allow twice as many requests as one.
- Build logs and logs of [exec jobs](../exec/index.md) reach the database every 10 to 30 seconds. Live logs on other server instances can appear with a delay of up to 30 seconds. A killed server instance can lose the last 30 seconds of logs for builds and exec jobs in progress.
- Open the terminals, SSH sessions and port forwards of an exec job on the server instance with the worker connection for that job. Other server instances reject these. Find the host name of the correct server instance in the error message.
- A multi-node exec job must have all workers on the same server instance. Jobs wait when matching workers connect to different server instances. The wait reason can show this cause. Jobs without the **Wait for workers** option fail after 5 minutes.
- Each server instance can reserve cache storage only for its own uploads. Parallel uploads through different server instances can exceed the storage limit by the size of those uploads.

## Verify Deployment

```sh
psql -d gradient -c "SELECT host_name, started_at FROM server_instance WHERE ended_at IS NULL;"
```

The query can show one row for each running server instance. Stopped server instances leave the list within about 30 seconds.

## Next steps

- [Configuration](../reference/configuration.md) for every option of `database.*`, `s3.*` and `http.*`
- [Back Up and Restore](back-up-and-restore.md) for the shared database and secrets
- [Monitor Gradient](monitoring.md) for metrics of each server instance
- [Upgrade Notes](../reference/upgrade-notes.md) before each upgrade
