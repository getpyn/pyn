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
- **Process Isolation & Anti-Zombie Protection**: Windows **Job Objects** (`KILL_ON_JOB_CLOSE`) and Linux **child subreaper** (`PR_SET_CHILD_SUBREAPER`) guarantee zero orphan process leaks even on abrupt termination.
- **Automated Memory Guardian**: Enforces OS-level memory caps (`JOB_OBJECT_LIMIT_JOB_MEMORY`) with a default 512 MB ceiling per service. Background guardian monitors active RSS every 5 seconds and auto-triggers a zero-downtime hot-swap at 90% usage, allowing the OS kernel to recycle RAM with zero dropped packets.
- **Lifecycle Hooks**:
  - `pre_start`: Run database migrations, asset builds, or environment checks before starting (aborts safely if it fails).
  - `post_start`: Trigger cache warmups or deployment webhooks once the application is verified healthy (`200 OK`).
- **Native Desktop GUI**: Real-time management dashboard (`pyn-gui.exe`) featuring a compact 840x500 footprint, live latency probes, memory meters, and modal inspector cards.
- **Automated Log Rotation**: Built-in size-based rotation (`max_log_mb`) and backup retention (`log_backups`) for stdout and stderr streams.
- **Docker & Compose Integration**: Native support for Docker container stacks, blue-green container replacements, and `x-pyn` extensions inside `docker-compose.yml`.

---

## Raw Configuration Reference

Every project can be configured via a local `pyn.yaml` in its repository or globally via `config.yaml`.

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
max_memory_mb: 512.0                 # Memory limit in MB (defaults to 512.0 MB). Set null to disable.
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
- **Linux**: `/etc/pyn/config.yaml`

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
    restart_on_crash: true
    max_memory_mb: 256.0
```

---

## Installation & Setup

### Windows
1. Download and run `pyn-setup.exe` (select **Full**, **GUI only**, or **CLI only**).
2. The installer automatically registers PYN as a native background Windows Service (`pyn.exe service`).

To manage the service manually from an elevated terminal:
```powershell
sc.exe start pyn     # Start daemon service
sc.exe stop pyn      # Stop daemon service
```

### Linux (Ubuntu / Debian / RHEL)
```bash
# Copy binary to system path
sudo cp pyn /usr/local/bin/

# Register and start systemd service
sudo pyn service install
```

---

## CLI Reference

All CLI commands communicate with the local background daemon over an HMAC-authenticated IPC channel (`127.0.0.1:46800`).

| Command | Action |
|---|---|
| `pyn list [project]` | Display table of all registered projects (Runtime, Public/Internal Ports, PID/CID, Memory, Status, Health). |
| `pyn add <path>` | Register a project from a repository containing `pyn.yaml` (e.g. `pyn add .` or `pyn add C:\apps\api`). |
| `pyn add [path] --name --port` | Register a project on-the-fly via flags (`--cmd`, `--cwd`, `--health-check`) without needing a YAML file. |
| `pyn remove <project>` | Unregister a project from the daemon, close proxy listeners, and purge state (alias `pyn rm`). |
| `pyn start <project>` | Start a specific registered project. |
| `pyn stop <project>` | Gracefully stop a running project with connection draining. |
| `pyn restart <project>` | Zero-downtime hot-swap with automatic failure rollback. |
| `pyn restart <project> -f` | Force immediate hard restart (bypassing connection drain). |
| `pyn restart <project> --image <tag>` | Blue-green hot-swap to a new Docker container image. |
| `pyn logs <project>` | View or stream stdout and stderr logs (`-n <lines>`, `-f` to follow). |
| `pyn daemon` | Run the PYN daemon in foreground (for container PID 1 or debugging). |

### Understanding `pyn add` & Working Directories

1. **Repository Mode (`pyn.yaml`)**:
   ```bash
   pyn add .                  # Registers current directory
   pyn add C:\projects\api    # Registers specific directory
   ```

2. **Flag Mode (Zero Configuration File)**:
   - **Inside your project folder**: PYN automatically saves your current directory as the working directory (`cwd`):
     ```bash
     cd C:\projects\my-api
     pyn add --name my-api --port 3000 --cmd "node app.js"
     ```
   - **From outside the project folder**: Pass the path directly or use `--cwd`:
     ```bash
     pyn add C:\projects\my-api --name my-api --port 3000 --cmd "node app.js"
     pyn add --name my-api --port 3000 --cmd "node app.js" --cwd C:\projects\my-api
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
