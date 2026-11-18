<div align="center">

<img src="logo.png" alt="PYN Logo" width="180" height="180" />

# PYN — Process You Need

**High-performance, cross-platform process manager, system daemon, native GUI, and zero-downtime reverse proxy built in Rust.**

Supervise, monitor, and zero-downtime hot-swap any application — Node.js, Python, Go, Java, .NET, Rust, static sites, and Docker containers — with a single configuration file.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20Linux%20%7C%20Docker-green.svg)](#installation)
[![Architecture](https://img.shields.io/badge/Architecture-Rust%20Single%20Binary-orange.svg)](#core-architecture)

</div>

---

## Features & Highlights

- **Single Static Binary**: Built 100% in Rust. Zero runtime dependencies, no Python or Node.js runtime required, sub-10ms CLI invocation, and sub-5 MB idle memory footprint.
- **True Background System Daemon**: Runs as an authentic Windows Service (Service Control Manager) on Windows and a `systemd` daemon on Linux. Boots automatically with zero black command prompt windows or logged-in user session required.
- **Zero-Downtime Hot-Swaps**: Built-in Tokio TCP reverse proxy dynamically performs atomic traffic cutovers (`pyn restart <name>`), keeping old instances serving in-flight requests until new instances verify healthy.
- **Automatic Failure Rollback**: If a candidate build fails its health check or crashes on startup, PYN immediately destroys the broken instance, frees internal ports, and keeps the active version running with 0ms downtime.
- **Process Isolation & Anti-Zombie Protection**: every instance runs in its own Windows **Job Object** (assigned before it can start children) or Unix **process group**. Stopping, crashing or dropping an instance always ends its whole tree; leftovers from a crashed daemon are cleaned up on the next start (verified by PID *and* start time).
- **Memory Guardian** (opt-in per project with `max_memory_mb`): measures the whole process tree (or container) every 5 seconds, warns, hot-swaps with zero downtime at 90% (only when free RAM can hold a second copy, with a cooldown), and kills at 100% so crash recovery restarts it. `hard_memory_limit: true` additionally enforces the limit in the OS.
- **Self-healing**: crash recovery with capped exponential backoff, and hung instances (failed health checks) are replaced automatically.
- **Lifecycle Hooks**:
  - `pre_start`: Run database migrations, asset builds, or environment checks before starting (aborts safely if it fails).
  - `post_start`: Trigger cache warmups or deployment webhooks once the application is verified healthy (`200 OK`).
- **Native Desktop GUI**: Real-time management dashboard (`pyn-gui.exe`) featuring a compact 840x500 footprint, live latency probes, memory meters, and modal inspector cards.
- **Automated Log Rotation**: app output is piped through the daemon and rotated by size (`max_log_mb`, `log_backups`); `pyn logs` and the GUI only read the end of the file.
- **Explicit Docker & Compose Integration**: Native `bollard` Docker Engine integration (`pyn add <image> --docker`) verifies the Docker daemon, inspects/pulls images, auto-detects `ExposedPorts`, and performs zero-downtime blue-green image swaps without touching your `Dockerfile` or CI/CD pipeline.
- **Zero-Clutter Global Config Storage**: `pyn add` saves project definitions globally (`C:\pyn\data\projects\` on Windows / `/var/lib/pyn/projects/` on Linux) without polluting your repositories. Inspect live details anytime with `pyn info` or edit configs with `pyn config --edit`.

---

## Raw Configuration Reference

Every project registered with `pyn add` is stored globally in `<root>\data\projects\<name>.yaml` (`C:\pyn\data\projects\` on Windows, `/var/lib/pyn/projects/` on Linux) so your source repositories stay completely clean. Optional local `pyn.yaml` files and `config.yaml` overrides are also supported.

### Complete `pyn.yaml` Specification

```yaml
name: my-app                         # Unique project identifier
port: 8000                           # Public port exposed to clients / reverse proxy
cwd: .                               # Working directory (defaults to directory containing pyn.yaml)

# 1. Execution & Dynamic Port Placeholder
# {port} is replaced dynamically by PYN with an isolated internal loopback port (e.g. 19001, 19002)
cmd: node dist/server.js --port {port}

# 2. Lifecycle Hooks
# pre_start: Command executed before process launch. If this fails (non-zero exit), startup is aborted safely.
pre_start: npm run build

# post_start: Command executed asynchronously after candidate passes health check (200 OK). Ideal for cache warming.
post_start: curl -s http://127.0.0.1:8000/api/warmup

# 3. Health Checks & Zero-Downtime Hot-Swaps
graceful_restart: true               # Enable atomic zero-downtime hot-swap proxy routing
health_check: /healthz               # Health probe endpoint path
health_check_type: http              # Protocol: http, https, or tcp
startup_timeout: 45                  # Maximum seconds to wait for application to return 200 OK
drain_timeout: 10                    # Seconds to allow in-flight connections on old instance to finish

# 4. Crash Recovery & Supervision
restart_on_crash: true               # Automatically reboot process if it exits unexpectedly
restart_backoff_seconds: 5           # Initial backoff delay before restarting (seconds)
restart_backoff_factor: 2.0          # Exponential backoff multiplier
max_restarts: 5                      # Max sequential crash restarts before marking offline

# 5. Memory Management & Guardian Watchdog
max_memory_mb: 512.0                 # Budget for the whole process tree in MB. Omit (default) to disable the guardian.
hard_memory_limit: false             # Also enforce it in the OS (Windows Job Object / Docker memory limit)
warning_threshold: 0.80              # 80% memory warning in daemon logs
restart_threshold: 0.90              # 90% memory: auto-triggers zero-downtime hot-swap to reclaim RAM
kill_threshold: 1.00                 # 100% memory: hard stop to protect OS kernel stability

# 6. Logging & Log Rotation
log_file: logs/app.log               # Custom log path (defaults to C:\pyn\logs\<name>.log)
max_log_mb: 20                       # Maximum log file size in MB before rotating
log_backups: 5                       # Number of rotated backup files to retain (e.g. app.log.1, app.log.2)

# 7. Environment Variables
env_file: .env                       # Path to .env file to parse key-value pairs from
env:
  NODE_ENV: production
  DEBUG: "false"

# 8. Docker Settings (Optional)
runtime: native                      # Runtime engine: 'native' or 'docker'
image: myuser/app:latest             # Docker image tag (when runtime is docker)
container_port: 8080                 # Internal port app listens on inside the container
```

### Global Daemon Registry (`config.yaml`)

- **Windows**: `C:\pyn\config.yaml`
- **Linux**: `/etc/pyn/config.yaml` (or `$PYN_ROOT/config.yaml`)

```yaml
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

---

## Installation & Setup

### Windows
1. Download and run `pyn-setup.exe` (select **Full**, **GUI only**, or **CLI only**).
2. The installer automatically registers PYN as a native background Windows Service (`pyn.exe service`).

To manage the service manually from an elevated terminal (`sc.exe stop pyn` drains all active processes cleanly and preserves their running state for the next start):
To manage the service manually from an elevated terminal (`sc.exe stop pyn` drains all active processes cleanly and preserves their running state for the next start):
```powershell
sc.exe start pyn     # Start daemon service
sc.exe stop pyn      # Gracefully stop daemon service
sc.exe stop pyn      # Gracefully stop daemon service
```

The data folder (`C:\pyn\data`) is readable by SYSTEM and Administrators only, because its token gives full
control of the daemon: run `pyn` / `pyn-gui` from an elevated terminal.

### Linux (Ubuntu / Debian / RHEL)
```bash
sudo cp pyn /usr/local/bin/
sudo cp packaging/linux/pyn.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now pyn     # config /etc/pyn, data /var/lib/pyn, logs /var/log/pyn
sudo systemctl stop pyn             # drains and stops every app, then exits
```
Run CLI commands with `sudo` (the token in `/var/lib/pyn` is owner-only).

### Docker
`packaging/docker/Dockerfile` runs PYN as the supervisor inside a container (tini as PID 1, non-root user,
`PYN_ROOT=/var/lib/pyn` volume). Set `stop_grace_period` to at least `shutdown_timeout` + 10s (default 100s).
To run *containers* with zero downtime, prefer Docker Compose / Kubernetes plus a reverse proxy; PYN's Docker
runtime needs the Docker socket, which is root-equivalent.

---

## CLI Reference

All CLI commands communicate with the local background daemon over an HMAC-authenticated IPC channel (`127.0.0.1:46800`).

| Command | Action |
|---|---|
| `pyn list [project]` | Display table of all registered projects (Runtime, Public/Internal Ports, PID/CID, Memory, Status, Health). |
| `pyn add [target]` | Auto-detect bare-metal app in directory (ignores `Dockerfile`), load explicit YAML/Compose file, or pass `--port` / `--cmd`. Saves globally as `STOPPED`. |
| `pyn add <image> --docker` | Verify Docker Engine & image (inspect/pull), auto-detect `ExposedPorts`, and register container (`--port`, `--container-port`, `--name`). |
| `pyn remove [project]` | Unregister a project (or current folder), close proxy listeners, purge global YAML & state (alias `pyn rm`). |
| `pyn start [project] [--all]` | Start one registered project (or current folder) or all registered projects (`--all`). |
| `pyn stop [project] [--all]` | Gracefully stop one running project (or current folder) or all projects (`--all`) with connection draining. |
| `pyn restart [project] [--all]` | Zero-downtime hot-swap with automatic failure rollback (`-f` force, `--image <tag>` container swap). |
| `pyn info [project]` | Show complete configuration and live runtime details (automatically masks `SECRET`, `TOKEN`, `PASSWORD`, `PASS`, `KEY`, `AUTH` env vars). |
| `pyn config [project] [-e]` | View global project configs or open them directly in your editor/folder browser (`--edit`). |
| `pyn logs [project]` | View or stream stdout and stderr logs (`-n <lines>`, `-f` to follow). |
| `pyn init [-f]` | Optional: generate a starter `pyn.yaml` template in the current directory. |
| `pyn add [target]` | Auto-detect bare-metal app in directory (ignores `Dockerfile`), load explicit YAML/Compose file, or pass `--port` / `--cmd`. Saves globally as `STOPPED`. |
| `pyn add <image> --docker` | Verify Docker Engine & image (inspect/pull), auto-detect `ExposedPorts`, and register container (`--port`, `--container-port`, `--name`). |
| `pyn remove [project]` | Unregister a project (or current folder), close proxy listeners, purge global YAML & state (alias `pyn rm`). |
| `pyn start [project] [--all]` | Start one registered project (or current folder) or all registered projects (`--all`). |
| `pyn stop [project] [--all]` | Gracefully stop one running project (or current folder) or all projects (`--all`) with connection draining. |
| `pyn restart [project] [--all]` | Zero-downtime hot-swap with automatic failure rollback (`-f` force, `--image <tag>` container swap). |
| `pyn info [project]` | Show complete configuration and live runtime details (automatically masks `SECRET`, `TOKEN`, `PASSWORD`, `PASS`, `KEY`, `AUTH` env vars). |
| `pyn config [project] [-e]` | View global project configs or open them directly in your editor/folder browser (`--edit`). |
| `pyn logs [project]` | View or stream stdout and stderr logs (`-n <lines>`, `-f` to follow). |
| `pyn init [-f]` | Optional: generate a starter `pyn.yaml` template in the current directory. |
| `pyn daemon` | Run the PYN daemon in foreground (for container PID 1 or debugging). |
| `pyn service` | Windows Service entry point invoked by the Service Control Manager. |
| `pyn completion [shell] [--install]` | Generate or install shell tab completion (`powershell`, `bash`, `zsh`, `fish`). |
| `pyn service` | Windows Service entry point invoked by the Service Control Manager. |
| `pyn completion [shell] [--install]` | Generate or install shell tab completion (`powershell`, `bash`, `zsh`, `fish`). |

### Understanding `pyn add` Workflows
### Understanding `pyn add` Workflows

1. **Bare-Metal (Zero Config Files in Repo)**:
1. **Bare-Metal (Zero Config Files in Repo)**:
   ```bash
   cd C:\projects\my-api
   pyn add --port 8000                              # Auto-detects Node/Python/Go/Rust/Static (ignores Dockerfile)
   pyn add --name api --port 8000 --cmd "node server.js"
   pyn start api                                    # Makes it live
   cd C:\projects\my-api
   pyn add --port 8000                              # Auto-detects Node/Python/Go/Rust/Static (ignores Dockerfile)
   pyn add --name api --port 8000 --cmd "node server.js"
   pyn start api                                    # Makes it live
   ```

2. **Docker Containers (Explicit `--docker`, Untouched Dockerfile)**:
   ```bash
   pyn add myuser/frontend:latest --docker --port 3000
   pyn add myuser/backend:latest --docker --port 8000 --container-port 8080 --name backend
   pyn start --all
   ```
   To deploy a new image tag with zero downtime:
   ```bash
   pyn restart backend --image myuser/backend:v2
   ```

3. **Explicit Directory / Compose File**:
   ```bash
   pyn add .                                        # Auto-detects current folder and saves globally
   pyn add docker-compose.yml                       # Registers compose services explicitly
   ```
2. **Docker Containers (Explicit `--docker`, Untouched Dockerfile)**:
   ```bash
   pyn add myuser/frontend:latest --docker --port 3000
   pyn add myuser/backend:latest --docker --port 8000 --container-port 8080 --name backend
   pyn start --all
   ```
   To deploy a new image tag with zero downtime:
   ```bash
   pyn restart backend --image myuser/backend:v2
   ```

3. **Explicit Directory / Compose File**:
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

# Cache Warmup Hook (runs once 200 OK is verified)
post_start: curl -s http://127.0.0.1:8000/api/healthz

# Zero-Downtime Hot-Swaps
graceful_restart: true
health_check: /healthz
health_check_type: http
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

---

## 2. Java / Spring Boot Application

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
max_memory_mb: 1024.0                # Kernel cap matching JVM container limit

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

When `graceful_restart: true` is enabled, the public port is bound exclusively by PYN's Tokio async reverse proxy:

```
Clients ──► [Public Port (Reverse Proxy)]
                     │
         ┌───────────┴───────────┐
         ▼                       ▼
   [Instance A (Port 19001)]   [Instance B (Port 19002)]
       (Draining requests)         (New: Healthy & Active)
```

1. PYN allocates an isolated loopback port (`19000-19999`).
2. Candidate instance spawns and executes `pre_start` hook (if present).
3. PYN polls the health check endpoint until `200 OK` is returned.
4. Once healthy, PYN atomically updates its Tokio watch channel, routing all incoming TCP connections to the candidate.
5. In-flight connections on the previous instance continue processing for `drain_timeout` seconds before the old instance is terminated.
6. **Automatic Rollback**: If the candidate crashes or fails health checks within `startup_timeout`, PYN terminates the candidate, releases the port, and keeps the active version running uninterrupted.

---

## License

Distributed under the [MIT License](LICENSE).
