# Dail
Daily jail management for FreeBSD

## Features

- **Familiar workflow:** `create`, `start`, `stop`, `rm`, `run`, `exec`, `build`
- **`.dail` files:** declarative jail builds
- **Presets:** one flag to configure common workloads (`--preset postgres`)
- **Thick & thin jails:** full copy or shared base with per-jail overlay
- **Networking:** inherit, IP alias, or VNET with bridge
- **Port forwarding:** `-p host_port:jail_port` via PF rdr anchors
- **ZFS support:** snapshots, clones, ZFS-backed storage
- **Resource limits:** rctl-based CPU/memory/process limits

## Getting Started

```bash
# 1. Install dail
cargo build --release
doas install -m 755 target/release/dail /usr/local/bin/dail

# 2. Initialize (creates /var/db/dail/, writes default config)
doas dail config init

# 3. Download FreeBSD base
doas dail bootstrap

# 4. Run your first jail
doas dail run myjail

# 5. Open a shell inside
doas dail shell myjail

# 6. Stop and remove
doas dail stop myjail
doas dail rm myjail
```

## Examples

### PostgreSQL

```dockerfile
# postgres.dail
FROM 15.0-RELEASE

PARAM allow.sysvipc=true

RUN pkg install -y postgresql18-server

SERVICE postgresql --no-user

RUN service postgresql oneinitdb

COPY postgresql.conf /var/db/postgres/data18/postgresql.conf
COPY pg_hba.conf /var/db/postgres/data18/pg_hba.conf

EXPOSE 5432
```

```bash
# Build and run
doas dail run postgres.dail --preset postgres

# Check status
doas dail ls

# View logs
doas dail logs postgresql

# Create a user and database for your app (e.g. "zid")
doas -u postgres createuser --pwprompt zid -h 10.100.0.2
doas -u postgres createdb -O zid zid -h 10.100.0.2

# Connect from host
psql -h 10.100.0.2 -U zid -d zid

# Open shell inside jail
doas dail shell postgresql

# Stop and remove
doas dail stop postgresql
doas dail rm postgresql
```

### Custom Rust service (filest)

```dockerfile
# filest.dail
FROM 15.0-RELEASE

SERVICE filest

COPY target/release/filest /usr/local/bin/filest

EXPOSE 8090
```

When the service binary accepts its own flags, separate SERVICE flags from command arguments using `--` or `:`:

```dockerfile
# pass --port to the binary, not to SERVICE
SERVICE filest --run-user=www -- /usr/local/bin/filest --port 8090 --debug

# colon works the same way
SERVICE filest --run-user=www : /usr/local/bin/filest --port 8090 --debug
```

Without a separator, tokens after the name are treated as SERVICE flags — passing `--port` directly would cause a parse error. If no command is specified, `SERVICE` defaults to `/usr/local/bin/<name>`.

```bash
# Build the binary on host first
cargo build --release

# Build jail and run
# --uid makes mount ownership match host user
# -e passes namespace config to the service
doas dail run filest.dail --uid 1001 \
  --mount /home/user/photos:/data/photos \
  -e NS_photos=/data/photos

# Check it's running
doas dail ls
curl http://10.100.0.2:8090/

# View logs
doas dail logs filest

# Replace the binary after code changes. Repeat runtime flags on replacement.
cargo build --release
doas dail run filest.dail --rebuild --uid 1001 \
  --mount /home/user/photos:/data/photos -e NS_photos=/data/photos

# Stop
doas dail stop filest
```

## `.dail` File Reference

A `.dail` file describes how to build and run a jail — similar to a Dockerfile.

```dockerfile
# Base FreeBSD release
FROM 15.0-RELEASE

# Install packages
RUN pkg install -y nginx

# Set working directory for subsequent RUN/CMD
WORKDIR /usr/local/www

# Copy config files from build context into the jail
COPY nginx.conf /usr/local/etc/nginx/nginx.conf

# Set environment variables (appended to /etc/profile)
ENV APP_ENV=production

# Jail parameters (FreeBSD jail.conf options)
PARAM allow.raw_sockets=true

# Mount host directories into the jail
MOUNT /home/user/site:/usr/local/www
MOUNT /data:/mnt/data:ro

# Enable a service (creates user/group/dirs, adds to rc.conf)
SERVICE nginx --no-user

# Log file path (used by `dail logs`)
LOG /var/log/nginx/access.log

# Port forwarding (host_port:jail_port)
EXPOSE 8080:80
EXPOSE 443

# Override default startup command
CMD /usr/local/sbin/nginx -g "daemon off;"
```

| Directive | Syntax | Description |
|-----------|--------|-------------|
| `FROM` | `FROM <release>` | FreeBSD base release |
| `RUN` | `RUN <command>` | Execute command during build |
| `WORKDIR` | `WORKDIR <path>` | Working directory for subsequent `RUN` and `CMD` |
| `COPY` | `COPY [--chown=u:g] <src> <dst>` | Copy files into jail (supports globs). Auto-chown to SERVICE user if present |
| `ENV` | `ENV <KEY>=<VALUE>` | Set environment variable |
| `PARAM` | `PARAM <key>=<value>` | Set jail parameter (see [jail(8)](https://man.freebsd.org/cgi/man.cgi?jail(8))) |
| `MOUNT` | `MOUNT <src>:<dst>[:ro]` | Mount host directory (optional `:ro` suffix) |
| `SERVICE` | `SERVICE <name> [--no-user] [--run-user=<user>] [-- \| :] [<cmd> [args…]]` | Enable service, create user/group/dirs, set persist. Use `--` or `:` to separate SERVICE flags from the command and its own arguments |
| `LOG` | `LOG <path>` | Log file for `dail logs` |
| `EXPOSE` | `EXPOSE [host:]<port>[/proto]` | Port forwarding (default tcp, overridden by `-p`) |
| `CMD` | `CMD <command>` | Startup command (overrides SERVICE default) |

### Common PARAM values

| Parameter | Description |
|-----------|-------------|
| `allow.raw_sockets=true` | Allow ping and raw socket access |
| `allow.sysvipc=true` | Allow SysV IPC (required by PostgreSQL) |
| `allow.mlock=true` | Allow memory locking |
| `allow.chflags=true` | Allow changing file flags |
| `ip4=inherit` | Share host IPv4 stack |
| `ip6=inherit` | Share host IPv6 stack |
| `children.max=5` | Allow nested jails (up to N) |
| `securelevel=0` | Set jail securelevel |

Full list: [jail(8)](https://man.freebsd.org/cgi/man.cgi?jail(8))

## Commands

### Setup

**`dail config init`** — Initialize dail: create directory structure (`/var/db/dail/`), write default config.

```bash
dail config init                    # directory backend
dail config init --zfs-pool zroot   # ZFS backend
```

**`dail bootstrap`** — Download and extract a FreeBSD base system.

```bash
dail bootstrap                      # download default (15.0-RELEASE)
dail bootstrap 14.2-RELEASE         # specific release
dail bootstrap --list               # show bootstrapped bases
```

### Jail Lifecycle

**`dail create`** — Create a jail without starting it.

```bash
dail create myjail                                          # thick jail, default base
dail create myjail --type thin --base 14.2-RELEASE
dail create myjail --preset postgres                        # apply preset
dail create web --vnet --vnet-ip 10.0.0.5/24 --vnet-gateway 10.0.0.1
dail create app --mount /data/app:/app --allow raw_sockets --limit maxproc=256
dail create web -p 8080:80                                  # port forwarding via PF
dail create app --uid 1001                                   # service user with specific UID/GID
```

**`dail run`** — Create and start a jail in one step. Same options as `create`, plus `--rm`, `--build`, `--rebuild`, `--recreate`.

```bash
dail run myjail                                             # create + start
dail run postgres-jail --preset postgres                    # with preset
dail run temp --rm                                          # auto-remove on stop
dail run web --vnet --vnet-ip 10.0.0.5/24 --vnet-gateway 10.0.0.1
dail run app --mount /data:/app --preset dev --limit maxproc=512
dail run postgres.dail                                      # build + start, name from filename
dail run postgres.dail --name pg                            # build with explicit name
dail run postgres.dail --rebuild                            # replace from build cache; skip RUN
dail run postgres.dail --recreate                           # replace with a full build
dail run https://github.com/user/repo.git --name app        # build from git repo
dail run https://github.com/user/repo//jails/web --name web # build from subdirectory
dail run web -p 8080:80                                     # port forwarding
dail run web -p 8080:80/tcp -p 5432:5432                    # multiple ports
dail run app.dail --uid 1001                                 # service user with specific UID/GID
dail run app.dail -w /app                                    # working dir for RUN/CMD (overrides WORKDIR)
```

Without replacement flags, `dail run app.dail` builds only when the jail is absent. It starts an existing stopped jail and reports an already running jail without changing it. Recipe edits take effect on replacement.

Both `--rebuild` and `--recreate` **stop and delete the working jail**, including data stored only in its root filesystem. Mounted host data is preserved. Repeat the required network, mount, environment, port, UID, and limit flags when replacing a jail. The two flags are mutually exclusive and require a `.dail` file, git URL, or `--build` source.

`--rebuild` clones the last successful full build for this jail name, skips every `RUN`, replays `COPY` in recipe order, and reapplies current service and runtime configuration. It does not update the cache. Changes to `RUN`, removing previously copied files, and dependency updates require `--recreate`. Changes to a cached service account's name or UID/GID also require `--recreate`; this is checked before deleting the jail. Recipe contents, source files, and remote repositories are not hashed or automatically tracked.

If the cache is missing or incompatible, `--rebuild` explains why and performs a full build. Compatibility requires the same FreeBSD base snapshot and GUID, architecture, jail type, and metadata format. Directory storage always performs a full build and has no ZFS acceleration.

**`dail start`** / **`stop`** / **`restart`** — Manage jail state.

```bash
dail start myjail
dail stop myjail                    # if --rm was set, jail is auto-removed
dail stop --all                     # stop all running jails
dail restart myjail
dail restart --all                  # restart all running jails
```

**`dail rm`** — Remove a jail and its filesystem.

```bash
dail rm myjail                      # must be stopped
dail rm myjail --force              # stop + remove
dail rm --all --force               # remove all jails
```

### Inspection

**`dail ls`** — List jails.

```bash
dail ls                             # all jails (colored status)
dail ls --running                   # only running
dail ls --format json               # JSON output
dail ls -q                          # names only (for scripting)
```

**`dail inspect`** — Show jail details.

```bash
dail inspect myjail                 # human-readable
dail inspect myjail --json          # raw JSON
```

**`dail config show`** — Display current configuration.

```bash
dail config show
```

### Execution

**`dail exec`** — Run a command inside a jail.

```bash
dail exec myjail ls /etc
dail exec myjail pkg install -y nginx
```

**`dail shell`** — Open an interactive shell.

```bash
dail shell myjail                 # default /bin/sh
dail shell myjail --shell /bin/csh
```

### Logs

**`dail logs`** — View jail logs. By default reads CMD stdout/stderr (`cmd.log`). If `LOG` is set in the `.dail` file, reads that file from the jail rootfs instead. The log file is auto-created with write permissions at jail start.

```bash
dail logs myjail                        # CMD output (or LOG file if set in .dail)
dail logs myjail --tail 20              # last 20 lines
dail logs myjail -f                     # follow (like tail -f)
dail logs myjail --file /var/log/messages  # read arbitrary file from jail rootfs
```

### Monitoring

**`dail top`** — Show running processes inside a jail.

```bash
dail top myjail                     # watch mode (refreshes every 2s)
dail top myjail --once              # single snapshot
```

### Build

**`dail build`** — Always run a full build from a `.dail` file or git URL and publish its ZFS build cache after success. The target jail must be absent. Full builds continue using the bootstrapped FreeBSD base and shared pkg downloads.

```bash
dail build pg.dail --name myapp
dail build ./jails/web.dail --name web
dail build https://github.com/user/repo.git --name app                  # build from git repo
dail build https://github.com/user/repo//jails/web --name web           # build from subdirectory
```

### Cache

**`dail cache clean`** — Remove cached pkg packages and repository metadata.

```bash
dail cache clean                 # pkg downloads and repository metadata only
dail cache list --build          # generations, current status, clone/hold reasons
dail cache prune --build         # unused old generations
dail cache clean --build         # all unused generations, including current
```

The ZFS build snapshot is taken after the full recipe finishes, the build jail stops, and temporary mounts are removed, before application startup. Application startup failure does not invalidate this cache. `dail rm` preserves it. Service readiness is not checked.

On ZFS, stop and removal wait up to 120 seconds for matching live jails and their processes to disappear. A dying jail visible only in `jls -d` can linger through TIME_WAIT. Dail checks the host process list for every matching JID before proceeding while such entries remain. Directory storage still waits for the entries to disappear.

Cache publication explicitly unmounts the root before moving it with `zfs rename -u`. Dail retries a busy unmount for about 120 seconds without forcing it. A persistently busy root fails before the move and remains at the working dataset; inspect `jls -d` and `fstat -f <root-path>` to find outstanding references. Successful publication logs `Build cache saved: <dataset>@ready`.

Generations live at `<pool>/dail/build-cache/<jail-name>/<uuid>@ready`; metadata and the atomic current pointer live at `<root_dir>/build-cache/<jail-name>/`, outside the pkg cache. Both thin and thick ZFS jails use a child `root` dataset with an explicit mountpoint. The cache keeps the last successful full build plus older generations with dependent clones, ZFS holds, or user snapshots. Retention never destroys dependent clones, bases, or user-created snapshots; cleanup failure produces a warning without invalidating a successful build. Interrupted unused generations are removed on the next cache operation. Cache mutation and lifecycle operations share a process lock; writers across names are serialized to protect the shared state index.

FreeBSD/ZFS integration checks are available as ignored tests; see [tests/README.md](tests/README.md).

### Shell Completions

Dail supports dynamic completions — jail names and other values are completed at runtime.

```bash
# Dynamic completions (recommended — live jail name and image completion)
echo 'source <(COMPLETE=zsh dail)' >> ~/.zshrc
echo 'source <(COMPLETE=bash dail)' >> ~/.bashrc
COMPLETE=fish dail > ~/.config/fish/completions/dail.fish

# Static completions (subcommands and flags only, no live names)
dail completions zsh | doas tee /usr/local/share/zsh/site-functions/_dail > /dev/null
dail completions bash | doas tee /usr/local/etc/bash_completion.d/dail > /dev/null
dail completions fish > ~/.config/fish/completions/dail.fish
```

### Snapshots

**`dail snapshot`** — Create a ZFS snapshot (requires ZFS backend).

```bash
dail snapshot myjail                # tag: latest
dail snapshot myjail --tag v1.0
```

**`dail clone`** — Clone a jail from a snapshot.

```bash
dail clone myjail myjail-copy              # from latest
dail clone myjail:v1.0 myjail-copy         # from tagged snapshot
```

### Presets

**`dail preset`** — List available presets.

```bash
dail preset
```

## Presets

Presets apply common jail parameters in one flag:

| Preset | What it does |
|--------|-------------|
| `postgres` | `allow.sysvipc=true` |
| `dev` | `allow.raw_sockets=true`, `allow.sysvipc=true` |

Custom presets: create YAML (or TOML) files in `/var/db/dail/presets/`:

```yaml
# /var/db/dail/presets/myapp.yaml
description: "My custom app"
params:
  allow.raw_sockets: "true"
limits:
  maxproc: "256"
```

## Network Modes

Dail supports multiple networking configurations:

### Auto IP Allocation (default)

When no network flags are specified, dail automatically allocates an IP from the configured pool:

```bash
dail run myjail                      # Auto-allocates 10.100.0.X
# Output: IP allocated: 10.100.0.2 on lo0
```

Pool configured in `/usr/local/etc/dail/config.yaml`:

```yaml
ip_pool: 10.100.0.0/24
alias_interface: lo0
```

### Explicit IP Alias

Assign a specific IP address:

```bash
dail create web --ip 10.100.0.50/24
```

**Note:** Dail validates that the IP is not already in use by another jail.

### VNET (Virtual Network)

Full network stack isolation with bridged networking:

```bash
dail create app --vnet --vnet-ip 10.0.0.5/24 --vnet-gateway 10.0.0.1 --vnet-bridge bridge0
```

### Port Forwarding

Forward host ports to jail ports using PF rdr anchors:

```bash
dail run web -p 8080:80                    # forward host:8080 → jail:80
dail run web -p 8080:80/tcp -p 5432:5432   # multiple ports, optional proto
```

Requires PF enabled with the dail anchor in `/etc/pf.conf`:

```
rdr-anchor "dail/*"
```

In `.dail` files, use `EXPOSE` to declare default port mappings:

```dockerfile
EXPOSE 5432
EXPOSE 8080:80
```

If `-p` is passed on the CLI, all `EXPOSE` directives are ignored.

PF port forwarding is only configured for **IP alias** networking. The `PORTS`
column in `dail ls` lists configured mappings for that mode (it does not verify PF
rules). For **inherit**, it shows visible TCP/UDP listening ports from
[`sockstat -46ln -j <jid>`](https://man.freebsd.org/cgi/man.cgi?query=sockstat&sektion=1),
for example `4001/tcp`, with duplicate IPv4/IPv6 and worker sockets combined.
These are local listeners, not a guarantee of external reachability; visibility
depends on process permissions. An empty successful inspection shows `-`.

When socket inspection fails or the jail is stopped, a valid `PORT` environment
variable is shown as `4001 (env)`. Otherwise, declared jail ports from `EXPOSE` or
`-p` are shown as `4000/tcp (config)`. Both labels mark unverified hints, with no
port remapping implied. VNET and disabled networking currently show `-`.

### Host Network (inherit)

Share the host's network stack:

```bash
dail create legacy --network inherit
```

`EXPOSE` and `-p` do not remap ports in this mode. Configure the application's
listening port directly, for example `-e PORT=4001` for an application that reads
`PORT`. A Dailfile containing `EXPOSE 4000` does not force it to listen on 4000.
To inspect actual listeners, use `dail exec legacy sockstat -4 -6 -l`.

### No Network (isolated)

Completely isolated jail with no network access:

```bash
dail create isolated --network none
```

## Configuration

Global config at `/usr/local/etc/dail/config.yaml` (TOML fallback supported):

```yaml
root_dir: /var/db/dail
storage_backend: directory  # or "zfs"
default_base: "15.0-RELEASE"
alias_interface: lo0
ip_pool: 10.100.0.0/24
mirror: https://download.freebsd.org/releases

# Optional: for ZFS backend
# zfs_pool: zroot
```

### State file permissions

`state.json` includes jail environment variables. A newly created index is private
(`0600`); atomic updates preserve the existing file permissions, including group
read access, regardless of the caller's `umask`.

To allow users in FreeBSD's `wheel` group to run read-only commands such as
`dail ls` without `doas`, grant group read access to the index:

```bash
doas chgrp wheel /var/db/dail/state.json
doas chmod 0640 /var/db/dail/state.json
```

The containing directories must also be traversable by those users.

## Requirements

- FreeBSD 13+
- Rust (for building from source)
- ZFS (optional, for snapshot/clone features)

## Building

```bash
cargo build --release
```

## License

BSD-3-Clause
