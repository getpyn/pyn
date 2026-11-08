<div align="center">

<img src="logo.png" alt="PYN Logo" width="180" height="180" />

# PYN — Process You Need

**High-performance, cross-platform process manager, system daemon, and zero-downtime reverse proxy built in Rust.**

Supervise, monitor, and zero-downtime hot-swap any application — Node.js, Python, Go, Java, .NET, Rust, static sites, and Docker containers — with a single configuration file.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20Linux%20%7C%20Docker-green.svg)](#installation)
[![Architecture](https://img.shields.io/badge/Architecture-Rust%20Single%20Binary-orange.svg)](#core-architecture)

</div>

---

## Highlights

- **Single Static Binary**: Built 100% in Rust. Zero runtime dependencies, no Python or Node.js required, sub-10ms CLI invocation, and sub-5 MB idle RAM footprint.
- **Native System Daemon**: Runs as an authentic Windows Service (SCM) on Windows and a `systemd` daemon on Linux. Starts on boot with zero logged-in user required.
- **Zero-Downtime Restarts**: Built-in Tokio TCP reverse proxy performs atomic hot-swaps (`pyn restart <name>`), keeping active traffic running until candidate instances pass health checks.
- **Automated Failure Rollback**: If a new release crashes or fails its health check, PYN destroys the broken candidate and keeps the active version running with 0ms downtime.
- **Anti-Zombie & OS Containment**: Windows **Job Objects** (`KILL_ON_JOB_CLOSE`) and Linux **child subreaper** (`PR_SET_CHILD_SUBREAPER`) guarantee zero orphan process leaks even on unexpected termination.
- **Unified Docker Support**: Parse existing `docker.yaml` / `docker-compose.yml` directly using `x-pyn` extension blocks or Docker `labels`. Zero-downtime blue-green container deploys without Kubernetes complexity.
- **Universal Runtime**: Language-agnostic. Supports Python (Gunicorn/Uvicorn), Node.js, Go, Java, .NET, PHP, and zero-config static site serving.
- **Lifecycle Hooks**: `pre_start` runs builds/migrations before launch (aborts safely on failure); `post_start` executes warmup tasks once healthy.
- **Turnkey Setup**: `pyn service install` registers the service, auto-starts the daemon, and configures native shell completions in one command.

---

## Quickstart

### 1. Installation

#### Windows
Download `pyn-setup.exe` or compile from source.

Open **PowerShell as Administrator** and run:
```powershell
pyn service install
```
*`install` registers the Windows Service, enables auto-start on boot, and configures native tab completion.*

#### Linux (Ubuntu / Debian / RHEL)
```bash
# Copy binary to system path
sudo cp pyn /usr/local/bin/

# Register systemd service and enable completions
sudo pyn service install
```

---

### 2. Configure a Project

PYN supports two configuration formats:

#### Option A: Bare-Metal Setup (`config.yaml` or `pyn.yaml`)
- **Windows**: `C:\pyn\config.yaml`
- **Linux**: `/etc/pyn/config.yaml`

```yaml
projects:
  api:
    cwd: C:\apps\my_api
    port: 3000                     # Public port exposed to users / Nginx
    cmd: node dist/index.js
    graceful_restart: true         # Zero-downtime hot-swaps
    health_check: /healthz
    startup_timeout: 30
    drain_timeout: 10
```

#### Option B: Docker Compose Setup (`docker.yaml` or `docker-compose.yml`)
Attach a lightweight `x-pyn` block inside your existing Compose file:

```yaml
version: "3.8"
services:
  db:
    image: postgres:16-alpine

  api:
    image: myuser/api:latest
    depends_on: [db]
    x-pyn:
      port: 3000                   # Public port PYN proxies
      container_port: 8000         # Port app listens on inside container
      health_check: /healthz
      startup_timeout: 45
      drain_timeout: 15
```

---

### 3. Manage & Monitor

```bash
# List all registered projects (both running and stopped)
pyn list

# Add project from current folder (looks for pyn.yaml)
pyn add .

# Add project directly with inline flags (no YAML needed)
pyn add --name my-api --port 3000 --cmd "node app.js"

# Start or stop a specific project
pyn start my-api
pyn stop my-api

# Hot-swap code with zero downtime (automatically rolls back if health checks fail)
pyn restart my-api

# Force immediate restart (bypassing connection drain)
pyn restart my-api -f

# View or stream live logs
pyn logs my-api -f

# Remove project from daemon
pyn remove my-api
```

---

## CLI Reference

All CLI commands interact with the background daemon over an HMAC-authenticated local IPC channel (`127.0.0.1:46800`).

### Project Lifecycle & Management

| Command | Action |
|---|---|
| `pyn list [project]` | Display live table of all registered projects (Runtime, Public/Internal Ports, PID/CID, Status, Health). Filters to one project if specified. |
| `pyn add <path>` | Register a project from a directory or YAML file (e.g. `pyn add .` or `pyn add D:\apps\api`). Requires `pyn.yaml` at that path. |
| `pyn add --name --port` | Register a project directly via flags (`--cmd`, `--cwd`, `--health-check`) without needing a `pyn.yaml`. |
| `pyn remove <project>` | Unregister a project from the daemon (alias `pyn rm`). |
| `pyn start <project>` | Start a specific registered project and verify health. |
| `pyn stop <project>` | Gracefully stop a running project with connection draining. |
| `pyn restart <project>` | Zero-downtime hot-swap with automatic failure rollback. |
| `pyn restart <project> -f` | Force immediate hard kill and restart (bypassing drain). |
| `pyn restart <project> --image <tag>` | Blue-green hot-swap to a new Docker container image. |
| `pyn logs <project>` | View stdout and stderr logs for a project (alias `pyn log`, options: `-n <lines>`, `-f` to stream). |
| `pyn daemon` | Run the PYN daemon in foreground (useful for Docker container PID 1 or debugging). |

### Shell Autocompletion

Tab completion is configured automatically on `pyn service install`. For manual generation:

```powershell
# PowerShell
pyn completion powershell

# Bash / Zsh / Fish
pyn completion bash
pyn completion zsh
pyn completion fish
```

---

## Core Architecture

### Zero-Downtime Hot-Swap Proxy

When `graceful_restart: true` is enabled, the public port is bound exclusively by PYN's Tokio async reverse proxy:

```
Clients ──► [Public Port 3000 (Proxy)]
                     │
         ┌───────────┴───────────┐
         ▼                       ▼
   [Instance A (Port 19001)]   [Instance B (Port 19002)]
        (Draining requests)         (New: Healthy & Active)
```

1. PYN allocates a dynamic loopback port (`19000-19999`).
2. Candidate instance spawns and executes `pre_start` hook (if present).
3. PYN polls the health check endpoint until `200 OK` is returned.
4. If healthy: PYN atomically updates its Tokio watch channel, routing all new TCP connections to the new instance.
5. In-flight connections on the old instance continue processing for `drain_timeout` seconds before the old instance is terminated.
6. **Automatic Rollback**: If the candidate crashes or fails health checks within `startup_timeout`, PYN terminates the candidate, releases the port, and keeps the active version running uninterrupted.

---

## Building from Source

### Prerequisites
* Rust 1.75+ (`rustc` and `cargo`)
* Windows: Visual Studio C++ Build Tools (MSVC)

### Build Executable
```powershell
cargo build --release
# Generates: target/release/pyn.exe
```

### Build Windows Installer (Inno Setup)
```powershell
ISCC.exe setup.iss
# Generates: Output/pyn-setup.exe
```

---

## License

Distributed under the [MIT License](LICENSE).
