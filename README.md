<div align="center">

<img src="assets/logo.png" alt="PYN Logo" width="180" height="180" />

# PYN — Process You Need

**High-performance, cross-platform process manager, system daemon, native GUI, and zero-downtime reverse proxy built in Rust.**

Supervise, monitor, and zero-downtime hot-swap any application — Node.js, Python, Go, Java, .NET, Rust, static sites, and Docker containers — with a single configuration file.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20Linux%20%7C%20Docker-green.svg)](#installation--setup)
[![Architecture](https://img.shields.io/badge/Architecture-Rust%20Single%20Binary-orange.svg)](#core-architecture)

</div>

---

## Features & Highlights

- **Single Static Binary**: Built 100% in Rust. Zero runtime dependencies, no Python or Node.js runtime required, sub-10ms CLI invocation, and sub-5 MB idle memory footprint.
- **True Background System Daemon**: Runs as an authentic Windows Service (Service Control Manager) on Windows and a `systemd` daemon on Linux. Boots automatically with zero black command prompt windows or logged-in user session required.
- **Zero-Downtime Hot-Swaps**: Built-in Tokio TCP reverse proxy performs atomic traffic cutovers (`pyn restart <name>`), keeping old instances serving in-flight requests until new instances verify healthy.
- **Automatic Failure Rollback**: If a candidate build fails its health check or crashes on startup, PYN immediately destroys the broken instance, frees its internal port, and keeps the active version running with 0ms downtime.
- **Process Isolation & Anti-Zombie Protection**: every instance runs in its own Windows **Job Object** (assigned before it can start children) or Unix **process group**. Stopping, crashing or dropping an instance always ends its whole tree; leftovers from a crashed daemon are cleaned up on the next start (verified by PID *and* start time, so a recycled PID is never touched).
- **Memory Protection in two layers**:
  - **Memory Guardian** (opt-in per project with `max_memory_mb`): measures the whole process tree (or container) every 5 seconds, warns at 80%, hot-swaps with zero downtime at 90% (only when free RAM can hold a second copy), and kills at 100% so crash recovery restarts it. `hard_memory_limit: true` additionally enforces the limit in the OS.
  - **Warn-only alerts** (on by default, never restart or kill): a project *without* a limit is flagged when it uses more than 25% of the machine's RAM, and *any* project is flagged when its memory keeps growing for an hour (a likely leak). See [Memory Protection](#memory-protection).
- **Self-healing**: crash recovery with capped exponential backoff; hung instances (failed health checks) are replaced automatically; a project that fails to start at boot (e.g. its database is not up yet) is retried with backoff instead of staying down.
- **Port Safety**: public ports are checked against each other, the daemon's IPC port and the internal port range; a stopped project releases its public port (clients get *connection refused*, the port is free for other use); internal ports are handed out round-robin.
- **IPv6-aware**: health checks and the proxy fall back from `127.0.0.1` to `[::1]`, so apps that listen only on the IPv6 loopback (e.g. Node 17+ bound to `localhost`) work out of the box.
- **Built-in Static Site Server**: `pyn add .` in a folder with only `index.html` serves it with PYN's own file server — no Python or Node needed, GET/HEAD only, never serves anything outside the folder.
- **Lifecycle Hooks**:
  - `pre_start`: Run database migrations, asset builds, or environment checks before starting (aborts safely if it fails).
  - `post_start`: Trigger cache warmups or deployment webhooks once the application is verified healthy.
- **Native Desktop GUI ("PYN Manager")**: project list with live status, a detail view per project (public address with one-click open, memory graph, health and latency, uptime, live output), start/stop/restart/remove with clear success or error messages, and a guided **Add project** wizard (project folder with auto-detection, any command, or a Docker image) that checks names and ports as you type. The sidebar footer shows the daemon (pulsing green dot while it runs) with restart, stop/start and settings buttons. **Settings** covers the daemon (start/stop, start with Windows), global defaults (memory warnings, proxy address, timeouts, internal ports), folders and the daemon log, and shell completion; each project has its own settings under **More → Settings…**. It opens without an administrator prompt for members of the **PYN Operators** group (see Installation).
- **Automated Log Rotation**: app output is piped through the daemon and rotated by size (`max_log_mb`, `log_backups`); `pyn logs` and the GUI only read the end of the file. Stopped projects hold no open log file.
- **Explicit Docker & Compose Integration**: Native `bollard` Docker Engine integration (`pyn add <image> --docker`) verifies the Docker daemon, inspects/pulls images, auto-detects `ExposedPorts`, and performs zero-downtime blue-green image swaps without touching your `Dockerfile` or CI/CD pipeline. Crashed or killed containers are removed, never left behind.
- **Zero-Clutter Global Config Storage**: `pyn add` saves project definitions globally (`C:\pyn\data\projects\` on Windows / `/var/lib/pyn/projects/` on Linux) without polluting your repositories. If the daemon rejects a project (e.g. a port clash), nothing is saved. Inspect live details anytime with `pyn info` or edit configs with `pyn config --edit`.

---

## Raw Configuration Reference

Every project registered with `pyn add` is stored globally in `<data>/projects/<name>.yaml` (`C:\pyn\data\projects\` on Windows, `/var/lib/pyn/projects/` on Linux) so your source repositories stay completely clean. Optional local `pyn.yaml` files and `config.yaml` overrides are also supported.

### Complete `pyn.yaml` Specification

```yaml
name: my-app                         # Unique project identifier (letters, digits, '_' or '-')
port: 8000                           # Public port exposed to clients / reverse proxy
cwd: .                               # Working directory (defaults to directory containing pyn.yaml)
proxy: true                          # false for workers (Celery, queues): no port, no proxy, no health port

# 1. Execution & Dynamic Port Placeholder
# {port} (and the PORT env var) is the isolated internal loopback port PYN assigns (e.g. 19001, 19002)
cmd: node dist/server.js --port {port}

# 2. Lifecycle Hooks
pre_start: npm run build             # Runs before launch; a non-zero exit aborts the start safely
post_start: curl -s http://127.0.0.1:8000/api/warmup   # Runs in the background once the app is healthy
hook_timeout: 600                    # Hooks (and everything they started) are killed after this many seconds

# 3. Health Checks & Zero-Downtime Hot-Swaps
graceful_restart: true               # Atomic zero-downtime hot-swap through the proxy
health_check: /healthz               # Health probe path (2xx/3xx = healthy)
health_check_type: http              # http | tcp | https (TCP connect only) | none
health_check_host: null              # Host header for HTTP probes (e.g. a name in Django ALLOWED_HOSTS)
unhealthy_restart_after: 4           # Failed 15s liveness probes before a hung instance is replaced (0 = never)
startup_timeout: 45                  # Maximum seconds for a new instance to become healthy
drain_timeout: 10                    # Seconds in-flight connections on the old instance may finish
stop_timeout: 10                     # SIGTERM / docker stop grace before the tree is killed

# 4. Crash Recovery & Supervision
restart_on_crash: true               # Restart the process if it exits unexpectedly
restart_backoff_seconds: 5           # Initial delay before restarting (seconds)
restart_backoff_factor: 2.0          # Exponential backoff multiplier
max_backoff_seconds: 300             # Cap for the restart delay
max_restarts: 5                      # Consecutive failed restarts before giving up
min_uptime: 60                       # An instance up this long resets the restart counter (minimum 5)
kill_orphans_on_start: true          # Kill leftovers of this project from a previous daemon run

# 5. Memory Management & Guardian Watchdog
max_memory_mb: 512.0                 # Budget for the whole process tree in MB. Omit (default) to disable the guardian.
hard_memory_limit: false             # Also enforce it in the OS (Windows Job Object / Docker memory limit)
warning_threshold: 0.80              # 80%: warning in logs, pyn list and the GUI
restart_threshold: 0.90              # 90%: zero-downtime hot-swap to reclaim RAM
kill_threshold: 1.00                 # 100%: kill the tree; crash recovery restarts it

# 6. Logging & Log Rotation
log_file: logs/app.log               # Custom log path (defaults to <logs>/<name>.log)
max_log_mb: 20                       # Maximum log file size in MB before rotating
log_backups: 5                       # Number of rotated backup files to retain (app.log.1, app.log.2, ...)

# 7. Environment Variables
env_file: .env                       # .env file, relative to cwd
user: www-data                       # Linux: run the app and its hooks as this account (default: root)
env:
  NODE_ENV: production
  DEBUG: "false"

# 8. Docker Settings (Optional)
runtime: native                      # Runtime label; 'docker' (or setting image) runs a container
image: myuser/app:latest             # Docker image tag
container_port: 8080                 # Port the app listens on inside the container
pull_policy: missing                 # missing | always | never
proxy_protocol: false                # Send a PROXY v1 header so the app sees real client IPs
```

### Global Daemon Settings (`config.yaml`)

- **Windows**: `C:\pyn\config.yaml`
- **Linux**: `/etc/pyn/config.yaml` (as root) or `~/.pyn/config.yaml` (as a user)
- **Any platform**: `$PYN_ROOT/config.yaml` when `PYN_ROOT` is set

Every key is optional; the values below are the defaults.

```yaml
ipc_host: 127.0.0.1                  # Address the CLI/GUI use to reach the daemon
ipc_port: 46800                      # Daemon IPC port
proxy_bind_host: 0.0.0.0             # Where public ports listen (127.0.0.1 when nginx sits in front)
proxy_idle_timeout: 300              # Close proxied connections idle in both directions for this long (s)
shutdown_timeout: 90                 # Upper bound for a full daemon shutdown; leftovers are force-killed
internal_port_range_start: 19000     # Internal loopback ports for app instances
internal_port_range_end: 19999
default_memory_warn_percent: 25      # Warn when a project without max_memory_mb uses this % of RAM (0 = off)
memory_leak_window_minutes: 60       # Warn when memory keeps growing this long (0 = off)

projects:
  api:
    cwd: C:\apps\api
    port: 3000
    cmd: node dist/index.js
    graceful_restart: true
    health_check: /healthz
    max_memory_mb: 512.0
    log_file: C:\apps\api\logs\api.log

  worker:
    cwd: C:\apps\worker
    cmd: python worker.py
    proxy: false                     # worker: no public port, no proxy, no health port
    restart_on_crash: true
    max_memory_mb: 256.0
```

An invalid project is skipped with an error and never stops the others from loading. A public port may not be
used by two projects, be the IPC port, or lie inside the internal port range.

---

## Memory Protection

| | Project **with** `max_memory_mb` | Project **without** `max_memory_mb` |
|---|---|---|
| Warning | At `warning_threshold` (80%) | At `default_memory_warn_percent` (25%) of total RAM |
| Zero-downtime swap | At `restart_threshold` (90%), if free RAM can hold a second copy; 5-minute cooldown | Never |
| Kill + restart | At `kill_threshold` (100%) | Never |
| Leak warning | Memory rises steadily over `memory_leak_window_minutes` | Same |

- Memory is the **whole process tree** (e.g. gunicorn master + workers, `cmd.exe` + `node.exe`) or the container.
  On Windows it is read from the instance's Job Object; on Linux from `/proc`.
- **Leak detection** samples every 5 minutes and splits the window into four quarters. It only warns when every
  quarter's average is higher than the previous one *and* the total growth is at least 10% and 50 MB, so the
  normal saw-tooth of garbage-collected runtimes (Node, Java, Python) is not reported as a leak.
- Alerts appear in `pyn list` (MEM shown as `⚠`, with the message under the table), in `pyn info`
  ("Memory Alert") and in the GUI (amber MEM cell with the message on hover). The daemon log repeats an alert at
  most every 30 minutes.
- Warn-only alerts never touch the app. Set `max_memory_mb` to let PYN act on high memory.

---

## Installation & Setup

### Windows
1. Download and run `pyn-setup.exe` (select **Full**, **GUI only**, or **CLI only**).
2. The installer automatically registers PYN as a native background Windows Service (`pyn.exe service`).
3. **Full** and **CLI** installs enable PowerShell tab completion for the installing account (`pyn completion --install`).
   The execution policy is never changed: PowerShell 7 loads it out of the box; Windows PowerShell 5.1 needs
   `Set-ExecutionPolicy -Scope CurrentUser RemoteSigned` once if scripts are blocked. Other accounts run
   `pyn completion --install` themselves.

To manage the service manually from an elevated terminal (`sc.exe stop pyn` drains all active processes cleanly and preserves their running state for the next start):
```powershell
sc.exe start pyn     # Start daemon service
sc.exe stop pyn      # Gracefully stop daemon service
```

The installer restricts `C:\pyn` to SYSTEM and Administrators (other users can only read and run it), because
`pyn.exe` and `config.yaml` decide what the SYSTEM service runs. Upgrading is just running a newer
`pyn-setup.exe`: it stops the service, replaces the files, and starts it again (your apps come back automatically).

#### Access without an administrator prompt: the "PYN Operators" group
The installer creates the local group **PYN Operators** and adds your account. Members use PYN Manager and the
`pyn` command from a normal terminal without a UAC prompt: the daemon lets the group read its access token
(`C:\pyn\data`) and start, stop and query the `pyn` service. **Sign out and back in once** after installing;
Windows applies group membership at sign-in. Everyone else gets "no access" and can open PYN Manager as
administrator.

> **Security:** the daemon runs as SYSTEM and can be told to run any program, so every member of PYN Operators
> can effectively run programs as SYSTEM on this machine. Add only accounts you would also make administrators.

**CI/CD** (unattended, so it can't answer a UAC prompt): add the account your CI runner uses, then restart the
runner service so the new membership applies:
```powershell
net localgroup "PYN Operators" <ci-account> /add    # elevated, once
# in the pipeline:
pyn restart api --image myuser/api:v42             # zero-downtime deploy
pyn list
```
Changing whether PYN starts with Windows stays with administrators.

### Linux (Ubuntu / Debian)
Download `pyn_<version>_amd64.deb` from GitHub Releases. The binary is statically linked, so it does not
depend on the server's glibc version.
```bash
sudo apt install ./pyn_<version>_amd64.deb   # installs /usr/bin/pyn, enables and starts pyn.service
sudo systemctl status pyn                    # config /etc/pyn, data /var/lib/pyn, logs /var/log/pyn
sudo systemctl stop pyn                      # drains and stops every app, then exits
sudo apt remove pyn                          # keeps config, projects and logs (apt purge deletes them)
```
Upgrading with a newer `.deb` restarts the daemon once; apps marked running come back on their own.

The daemon runs as root, and so do apps unless they set `user`. Give every app its own account on a
server (`pyn add . --user www-data`, or `user:` in its config): anyone who can change a root app's files,
virtualenv or `.env` can otherwise run code as root.

Other distributions (RHEL, Alpine…): take `pyn-<version>-linux-x86_64.tar.gz` and `pyn.service` from the release:
```bash
sudo install -m 0755 pyn /usr/bin/pyn
sudo cp pyn.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now pyn
```
Run CLI commands with `sudo`, or use the `pyn` group to use PYN without it (same model and the same
security note as PYN Operators on Windows). The `.deb` creates the group; otherwise create it yourself:
```bash
sudo groupadd pyn                 # not needed with the .deb
sudo usermod -aG pyn $USER        # and the CI user
sudo systemctl restart pyn        # gives the group the data dir (root:pyn, 2770) and the token (0640)
# sign out and back in, then: pyn list
```

### Docker
`packaging/docker/Dockerfile` runs PYN as the supervisor inside a container (tini as PID 1, non-root user,
`PYN_ROOT=/var/lib/pyn` volume). Set `stop_grace_period` to at least `shutdown_timeout` + 10s (default 100s).
To run *containers* with zero downtime, prefer Docker Compose / Kubernetes plus a reverse proxy; PYN's Docker
runtime needs the Docker socket, which is root-equivalent.

---

## CLI Reference

All CLI commands talk to the local background daemon over a token-authenticated IPC channel (`127.0.0.1:46800` by default; the token lives in the private data folder).

| Command | Action |
|---|---|
| `pyn list [project]` | Table of all registered projects (Runtime, Public/Internal Ports, PID/CID, Memory, Status, Health), followed by any memory alerts. |
| `pyn add [target]` | Auto-detect a bare-metal app in a directory (ignores `Dockerfile`), load an explicit YAML/Compose file, or pass `--port` / `--cmd`. Saves globally as `STOPPED`; nothing is saved if the daemon rejects it. |
| `pyn add <image> --docker` | Verify Docker Engine & image (inspect/pull), auto-detect `ExposedPorts`, and register a container (`--port`, `--container-port`, `--name`). |
| `pyn remove [project]` | Unregister a project (or current folder), close its proxy listener, purge global YAML & state (alias `pyn rm`). |
| `pyn start [project] [--all]` | Start one registered project (or current folder) or all registered projects (`--all`). |
| `pyn stop [project] [--all]` | Gracefully stop one running project (or current folder) or all projects (`--all`) with connection draining; releases the public port. |
| `pyn restart [project] [--all]` | Zero-downtime hot-swap with automatic failure rollback (`-f` force, `--image <tag>` container swap). |
| `pyn info [project]` | Complete configuration and live runtime details, including memory alerts (masks `SECRET`, `TOKEN`, `PASSWORD`, `PASS`, `KEY`, `AUTH` env vars). |
| `pyn config [project] [-e]` | View global project configs or open them in your editor/folder browser (`--edit`). |
| `pyn logs [project]` | View or stream stdout and stderr logs (`-n <lines>`, `-f` to follow). |
| `pyn init [-f]` | Optional: generate a starter `pyn.yaml` template in the current directory. |
| `pyn daemon` | Run the PYN daemon in the foreground (for container PID 1 or debugging). |
| `pyn service` | Windows Service entry point invoked by the Service Control Manager. |
| `pyn completion [shell] [--install]` | Generate or install shell tab completion (`powershell`, `bash`, `zsh`, `fish`). |

`pyn serve-static` is the hidden command PYN itself uses to serve auto-detected static sites.

### Understanding `pyn add` Workflows

1. **Bare-Metal (Zero Config Files in Repo)**:
   ```bash
   cd C:\projects\my-api
   pyn add --port 8000                              # Auto-detects Node/Python/Go/Rust/Static (ignores Dockerfile)
   pyn add --name api --port 8000 --cmd "node server.js"
   pyn start api                                    # Makes it live
   ```

2. **Static Site (no Python/Node needed)**:
   ```bash
   cd C:\sites\landing                              # contains index.html
   pyn add . --name landing --port 8080             # served by PYN's built-in file server
   pyn start landing
   ```

3. **Docker Containers (Explicit `--docker`, Untouched Dockerfile)**:
   ```bash
   pyn add myuser/frontend:latest --docker --port 3000
   pyn add myuser/backend:latest --docker --port 8000 --container-port 8080 --name backend
   pyn start --all
   ```
   To deploy a new image tag with zero downtime:
   ```bash
   pyn restart backend --image myuser/backend:v2
   ```

4. **Explicit Directory / Compose File**:
   ```bash
   pyn add .                                        # Auto-detects current folder and saves globally
   pyn add docker-compose.yml                       # Registers compose services explicitly
   ```

---

## Real-World Production Examples

### 1. Python / Django Application

Django applications with virtual environments require isolated dependency execution, database migrations, and memory constraints prior to serving traffic:

```yaml
# pyn.yaml (placed in Django repository root)
name: django-api
port: 8000                           # Public port exposed by reverse proxy
cwd: .

# Virtual Environment & Execution
# Windows uses .venv\Scripts\uvicorn.exe; Linux uses .venv/bin/uvicorn
cmd: .venv\Scripts\uvicorn.exe myproject.asgi:application --port {port}

# Database Migrations (aborts launch safely if migrations fail)
pre_start: .venv\Scripts\python.exe manage.py migrate

# Cache Warmup Hook (runs once the app is healthy)
post_start: curl -s http://127.0.0.1:8000/api/healthz

# Zero-Downtime Hot-Swaps
graceful_restart: true
health_check: /healthz
health_check_type: http
health_check_host: api.example.com   # must be in ALLOWED_HOSTS
startup_timeout: 60
drain_timeout: 10

# Memory Guardian
max_memory_mb: 512.0                 # Auto hot-swap at 90% (460 MB) to eliminate memory leaks

# Dedicated Log Output
log_file: logs/django.log
max_log_mb: 25
log_backups: 5

env_file: .env
```

### 2. Java / Spring Boot Application

Spring Boot applications running packaged executable JARs with Maven build verification, JVM memory caps, and Actuator health endpoints:

```yaml
# pyn.yaml (placed in Java repository root)
name: spring-service
port: 8080                           # Public port exposed by reverse proxy
cwd: .

# Spring Boot execution with dynamic internal port injection
cmd: java -Xms256m -Xmx512m -jar target/service-1.0.0.jar --server.port={port}

# Build Verification (aborts launch if package build fails)
pre_start: ./mvnw package -DskipTests

# Post-Deployment Hook (runs once Spring Boot reports UP)
post_start: curl -s http://127.0.0.1:8080/actuator/info

# Spring Boot Actuator Health Probe
graceful_restart: true
health_check: /actuator/health
health_check_type: http
startup_timeout: 90                  # Allows JVM startup & classloading time
drain_timeout: 15

# Memory Guardian
max_memory_mb: 1024.0                # Whole JVM process tree budget

# Logs & Retention
log_file: logs/spring.log
max_log_mb: 50
log_backups: 10

env:
  SPRING_PROFILES_ACTIVE: production
```

---

## Core Architecture

### Zero-Downtime Hot-Swap Proxy

When `graceful_restart: true` is enabled, the public port is bound by PYN's Tokio async reverse proxy:

```
Clients ──► [Public Port (Reverse Proxy)]
                     │
         ┌───────────┴───────────┐
         ▼                       ▼
   [Instance A (Port 19001)]   [Instance B (Port 19002)]
       (Draining requests)         (New: Healthy & Active)
```

1. The `pre_start` hook runs (if present); a failure aborts the restart and the active instance keeps serving.
2. PYN leases an isolated loopback port from `19000-19999` (round-robin, so a just-released port is not reused at once).
3. The candidate instance spawns.
4. PYN polls the health check endpoint (on `127.0.0.1`, falling back to `[::1]`) until it is healthy, while watching for the candidate exiting.
5. Once healthy, PYN atomically switches its routing so all new TCP connections go to the candidate.
6. In-flight connections on the previous instance continue until they finish (at most `drain_timeout` seconds), then the old instance is stopped and its port released.
7. **Automatic Rollback**: If the candidate crashes or fails health checks within `startup_timeout`, PYN terminates the candidate, releases its port, and keeps the active version running uninterrupted.

Changing a project's public port or `proxy_protocol` moves its listener without dropping traffic: the new listener
keeps routing to the running instance until the new one is healthy.

---

## Development

### Checks (run before calling work done)
```bash
cargo clippy --workspace --all-targets                  # lint (also run on the other OS)
cargo test --workspace --exclude pyn-gui                # includes real process-tree tests on Linux and a Job Object test on Windows
```

### Trying a build next to an installed PYN
Point a shell at a throw-away root with its own ports, so the installed service and its apps are never touched
(Windows: use an elevated terminal):
```powershell
$env:PYN_ROOT = "$env:TEMP\pyn-test"
New-Item -ItemType Directory -Force $env:PYN_ROOT | Out-Null
Set-Content "$env:PYN_ROOT\config.yaml" "ipc_port: 46900`ninternal_port_range_start: 29000`ninternal_port_range_end: 29999"
cargo build -p pyn
.\target\debug\pyn.exe daemon        # in a second terminal with the same PYN_ROOT: pyn add / start / list ...
```
On Linux: `export PYN_ROOT=$HOME/pyn-test` and the same `config.yaml` contents.

### Build Standalone Release Executables
```powershell
cargo build --release
# Produces:
#   target/release/pyn.exe      (CLI static binary)
#   target/release/pyn-gui.exe  (Native desktop GUI)
```

### Build Windows Installer (Inno Setup)
```powershell
ISCC.exe setup.iss
# Produces: Output/pyn-setup.exe
```

---

### CI and releases (GitHub Actions)
- **Pull requests and pushes to other branches** run `.github/workflows/ci.yml`: clippy and the tests on
  Linux and Windows. Nothing is versioned or published.
- **Every push to `main` is released automatically** by `.github/workflows/release.yml`. The version comes
  from the commit messages since the last tag ([Conventional Commits](https://www.conventionalcommits.org)):

  | Commits since the last release contain | Example | Next version |
  |---|---|---|
  | only `fix:`, `docs:`, `chore:`, `refactor:`… | `fix(proxy): close idle sockets` | 1.4.2 → 1.4.3 |
  | at least one `feat:` | `feat(cli): add --user` | 1.4.2 → 1.5.0 |
  | `type!:` or a `BREAKING CHANGE:` footer | `feat(config)!: rename log_dir` | 1.4.2 → 2.0.0 |

  Tests and both builds run first. Only if all pass does the workflow tag the pushed commit `vX.Y.Z` and
  publish the GitHub Release with generated notes and these files: `pyn_<v>_amd64.deb`,
  `pyn-<v>-linux-x86_64.tar.gz`, `pyn.service`, `pyn-setup-<v>.exe`, `pyn-<v>-windows-x86_64.zip`,
  `SHA256SUMS`. Nothing is committed back to `main`: the version is written into Cargo.toml only inside the
  build, so `Cargo.toml` on `main` may lag behind the tags (the tags are the truth).
  Pushes that only change Markdown are not released; `[skip ci]` in a commit message skips one by hand.
- Actions → **Release** → Run workflow forces a `patch`, `minor` or `major` bump, or with `dry_run` builds
  the files as workflow artifacts and changes nothing.
- The first release (no tag yet) publishes the version already in `Cargo.toml`. To jump to a specific
  version, raise `[workspace.package] version` by hand: a version above the last tag is released as is.
  Pushing a tag `vX.Y.Z` that matches Cargo.toml also publishes it.

Preview the next version locally: `bash scripts/release/next-version.sh` (prints the version and why).

## License

Distributed under the [MIT License](LICENSE).
