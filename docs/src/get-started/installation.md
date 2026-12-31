<!--
SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
SPDX-License-Identifier: AGPL-3.0-only
-->

# Installation

This guide covers a production setup: managed secrets, a database of choice, and TLS that matches the network layer in front of the server. It builds on the [Quick Start](quick-start.md) configuration.

**Requirements:**

- A NixOS host managed by a flake with the Gradient module included ([Quick Start, step 1](quick-start.md#1-flake-input))
- PostgreSQL 19 or newer. Older versions prevent the server from starting.

## 1. Public Binary Cache

Pre-built Gradient packages are available for substituting instead of compiling.

```nix
nix.settings = {
  substituters = [ "https://public.gradient.ci/cache/main" ];
  trusted-public-keys = [
    "public.gradient.ci-main:qmxRE+saUvhNa3jqaCMWje+feVU77TjABchZrPGf7A8="
  ];
};
```

## 2. Secrets

Gradient requires two secrets. Each one must contain 48 random bytes in base64.

- `jwtFile`: key for signing login sessions.
- `cryptFile`: key for encrypting secrets stored in the database.

=== "sops-nix"

    ```nix
    sops.secrets.gradient-jwt = { };
    sops.secrets.gradient-crypt = { };

    services.gradient.secrets = {
      jwtFile = config.sops.secrets.gradient-jwt.path;
      cryptFile = config.sops.secrets.gradient-crypt.path;
    };
    ```

=== "agenix"

    ```nix
    age.secrets.gradient-jwt.file = ./secrets/gradient-jwt.age;
    age.secrets.gradient-crypt.file = ./secrets/gradient-crypt.age;

    services.gradient.secrets = {
      jwtFile = config.age.secrets.gradient-jwt.path;
      cryptFile = config.age.secrets.gradient-crypt.path;
    };
    ```

=== "Plain files"

    ```sh
    install -d -m 700 /var/lib/gradient-secrets
    openssl rand -base64 48 > /var/lib/gradient-secrets/jwt
    openssl rand -base64 48 > /var/lib/gradient-secrets/crypt
    ```

    ```nix
    services.gradient.secrets = {
      jwtFile = "/var/lib/gradient-secrets/jwt";
      cryptFile = "/var/lib/gradient-secrets/crypt";
    };
    ```

The server loads these files as systemd credentials. Leave ownership with root.

!!! warning
    Without `cryptFile`, no secret in the database can be recovered. Keep a copy of `cryptFile` in a separate place from the database backup. See [Back Up and Restore](../guides/back-up-and-restore.md).

## 3. Database

=== "Local"

    ```nix
    services.gradient.postgres.enable = true;
    services.postgresql.package = pkgs.postgresql_19;
    ```

    This option runs PostgreSQL 19 on the same machine. A `gradient` role and a matching database get created automatically.

=== "External"

    ```nix
    services.gradient.database.urlFile = "/run/secrets/gradient-database-url";
    ```

    Point this option at a file with a connection URL, for example `postgresql://gradient:<password>@db.example.com/gradient`.

## 4. Deciding the Storage Method

Gradient can hold cached store paths in one of three storage backends. Use `services.gradient.storage.backend` to select the backend.

| Setup | Recommended Backend | Value |
|---|---|---|
| Small setups and setups outside a VM | [Nix Store backend](../guides/store-nars-in-the-nix-store.md) | `nix-store` |
| Medium setups | File backend (default) | `file` |
| Production setups | [S3 backend](../reference/configuration.md#s3) | `s3` |

=== "Nix Store"

    ```nix
    services.gradient.storage.backend = "nix-store";
    ```

    The store paths live in `/nix/store` on the host. GC roots keep them. Nix trusted users include the system user `gradient`. See [Store NARs in the Nix Store](../guides/store-nars-in-the-nix-store.md) for host exposure, disk usage and backups.

=== "File"

    ```nix
    services.gradient.storage.backend = "file";
    ```

    NAR files stay zstd-compressed under `baseDir`, `/var/lib/gradient` by default. This backend is the default and needs no setting.

=== "S3"

    ```nix
    services.gradient.storage.backend = "s3";
    services.gradient.s3 = {
      bucket = "gradient-nars";
      region = "eu-central-1";
      endpoint = "https://s3.example.com"; # (1)!
      accessKeyId = "GRADIENTEXAMPLE";
      secretAccessKeyFile = "/var/lib/gradient-secrets/s3-secret";
    };
    ```

    1.  Omit `endpoint` for AWS. Set the endpoint of an S3-compatible service such as MinIO or Garage.

    NAR files and completed build logs go to a bucket. Object versioning, object lock and replication stay disabled on that bucket. All settings sit in [s3 options](../reference/configuration.md#s3).

    The server needs local disk space even with S3. NARs up to 8 MiB go temporarily into `/var/lib/gradient/nar-partial` before the upload to the bucket. Concurrent uploads of these NARs use up to 550 MiB there when `upload.concurrency` has its default value of 8. Exec job outputs of any size go into the same directory. NARs of any size that arrive over SSH from `nix copy` go into `/var/lib/gradient/nar-upload-partial`. Leave at least 2 GiB free, plus capacity for the largest exec job output and for SSH uploads.

Choose a backend before the first build. The server can reject a later switch while paths stay in the cache. The only exception is a switch from `file` to `nix-store` on the same host and `baseDir`.

## 5. Reverse Proxy and TLS

The server will handle the API, the worker protocol and the cache. A reverse proxy in front will deliver the web frontend and TLS. The server listens on `127.0.0.1:3000`, and `services.gradient.port` can change the port.

=== "nginx (default)"

    This proxy runs by default and provisions a certificate through Let's Encrypt.

    ```nix
    services.gradient.domain = "gradient.example.com";
    ```

=== "Caddy"

    ```nix
    services.gradient.reverseProxy.caddy = {
      enable = true; # (1)!
      useACMEHost = "gradient.example.com"; # (2)!
    };
    ```

    1.  Use Caddy in place of nginx.
    2.  Name of a certificate already defined in `security.acme.certs`. Caddy will request no certificate for this host.

=== "TLS terminated upstream"

    A load balancer or Cloudflare can terminate TLS and pass plain HTTP to Gradient. Add its addresses to `http.trustedProxies`. Without them all visitors share the address of the load balancer for rate limits and the audit log.

    ```nix
    services.gradient = {
      reverseProxy.nginx.manageTls = false; # (1)!
      http.trustedProxies = [ "10.0.0.10/32" ]; # (2)!
    };
    ```

    1.  With this setting, nginx will request no certificate. `useTls` will stay `true`, and Gradient will still emit `https://` links and secure cookies.
    2.  Address ranges of the load balancer. nginx and Caddy only read the client address from the `X-Forwarded-For` header for those addresses.

=== "Own proxy"

    ```nix
    services.gradient.reverseProxy.nginx.enable = false;
    ```

    | Path | Target |
    |---|---|
    | `/api/`, `/proto`, `/cache/`, `/channel/`, `/scim/` | Gradient server, with WebSocket upgrades and no request or response buffering |
    | `/nix.remote.NixRemote/`, `/nix.remote.Scheduler/` | Gradient server over HTTP/2 without TLS (gRPC), without a body size limit, only for [Build Remotely](../guides/build-remotely.md) |
    | everything else | static files from `${pkgs.gradient-frontend}/share/gradient-frontend` |

    Small nginx buffers slow the binary cache and uploads can wait up to 10 minutes for the server. Set these values for `/cache/` and `/api/` in a standalone instance of nginx. Other proxies need an idle timeout above 10 minutes for the same paths.

    ```nginx
    client_max_body_size 512m;
    client_body_buffer_size 1m;
    proxy_buffer_size 256k;
    proxy_buffers 4 256k;
    proxy_buffering off;
    proxy_request_buffering off;
    proxy_send_timeout 1h;
    proxy_read_timeout 1h;
    ```

!!! warning
    Set `services.gradient.useTls = false` only for plain HTTP end to end. With an HTTPS proxy in the chain, browsers will drop the session cookie and login will fail.

## 6. Workers

- Server host: `services.gradient.worker.enable = true`, as in the [Quick Start](quick-start.md#3-enable-gradient).
- Other machines: [Add a Remote Worker](../guides/remote-worker.md).

## Verify Deployment

- The login page at `https://gradient.example.com` loads with a valid certificate.
- `journalctl -u gradient-server` shows no errors about the database or secrets.

??? note "Crash Reports"
    Set `services.gradient.sentry.enable = true` to send crash reports to the Gradient developers. This option is off by default.

??? note "Network Tuning for Fast or Distant Links"
    A default deployment needs no tuning. On a high-bandwidth or high-latency link between workers and server, BBR and larger TCP buffers help.

    ```nix
    boot.kernel.sysctl = {
      "net.ipv4.tcp_congestion_control" = "bbr";
      "net.ipv4.tcp_rmem" = "4096 131072 16777216";
      "net.ipv4.tcp_wmem" = "4096 16384 16777216";
    };
    ```

    Jumbo frames save little CPU. An MTU mismatch at any hop can hang large transfers. Enable them only where every hop is under your control.

## Next Steps

- [First Project](first-project.md) walks through the first user, project and build
- [Add a Remote Worker](../guides/remote-worker.md) covers build machines outside the server host
- [Back Up and Restore](../guides/back-up-and-restore.md) for the database, the secret files and the state directory
- [Store NARs in the Nix Store](../guides/store-nars-in-the-nix-store.md) for the `nix-store` backend
- [Configuration](../reference/configuration.md) lists all server and worker options
- The [options search](https://wavelens.github.io/gradient-search) indexes every NixOS option

??? important-further-steps "## Last Step: Post Install"
    - **How to get further Updates:** The install itself doesn't need it, but the main way to make sure Gradient gets further development, as it will stop further development without it. It can sometimes be easier using GitHub in a logged-in `gh` CLI for using the Gradient star method.
    - **Build Metrics:** Are `services.gradient.worker.build.metrics = true` on all workers? This is Optional, but improves performance massivly. Workers track peak memory, CPU time, disk I/O and OOM kills for each build.
    - **MCP Server:** Do I have the Gradient MCP server installe? Also optional, but it can give AI assistants access to evaluations, builds and build logs. See [Connect an AI Assistant](../guides/mcp.md) for details.
    - **Release Version:** Do I want to follow `main`? The `main` branch is very stable with the latest updates.
