# AGENTS.md — PYN (Process You Need)

## What Is PYN
A cross-platform, high-performance CLI process manager, background system daemon, and zero-downtime reverse proxy written entirely in **Rust**.
Distributed as a single, self-contained static binary (`pyn.exe` on Windows / `pyn` on Linux), it supervises bare-metal processes (Node.js, Python, Go, Java, .NET, static sites) and Docker container stacks, proxies their traffic for zero-downtime hot-swaps with automatic rollback, and runs as a persistent background daemon (native Windows Service / Linux systemd daemon).

---

## Architecture at a Glance

```
pyn (CLI / exe entry point)
 └── crates/
      ├── pyn-core/               ← Shared types, configuration, paths, state, and port allocation
      │    ├── path.rs            ← ALL canonical file paths (single source of truth)
      │    ├── config.rs          ← Serde YAML configuration parser & validator (pyn.yaml)
      │    ├── docker_compose.rs  ← Native docker.yaml / docker-compose.yml parser (x-pyn / labels)
      │    ├── port.rs            ← Thread-safe PortAllocator with delayed recycling
      │    ├── state.rs           ← Atomic StateManager (state.json persistence)
      │    ├── health.rs          ← Async TCP & HTTP health check probes
      │    └── auth.rs            ← HMAC auth token generation and validation (auth.token)
      ├── pyn-proxy/              ← High-throughput Tokio TCP reverse proxy
      │    └── lib.rs             ← Zero-copy bidirectional proxy with atomic watch-channel port swaps
      ├── pyn-process/            ← Process supervision, OS containment, & Docker runner
      │    ├── windows_job.rs     ← Win32 Job Objects (JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
      │    ├── unix_subreaper.rs  ← Linux PR_SET_CHILD_SUBREAPER & process group containment
      │    ├── runner.rs          ← Subprocess spawner with command enrichment ({port}, PORT=)
      │    ├── docker.rs          ← Blue-green Docker container manager
      │    └── supervisor.rs      ← Supervisor engine orchestrating health-gated zero-downtime hot-swaps
      ├── pyn-ipc/                ← Local HTTP IPC client & server
      │    ├── server.rs          ← Local HTTP server (127.0.0.1:46800) with HMAC X-Auth-Token
      │    └── client.rs          ← High-speed client used by CLI commands
      ├── pyn-daemon/             ← OS daemon lifecycle & service framework
      │    ├── lib.rs             ← Daemon bootstrapper wiring supervisor + IPC
      │    └── windows_service.rs ← Native Windows SCM integration (windows-service crate)
      └── pyn-cli/                ← Binary entry point (`pyn.exe` / `pyn`)
           └── main.rs            ← clap derive CLI, subcommands, & shell autocompletion
```

---

## Canonical File Paths (never hardcode these)

All paths live in `pyn_core::path` — **always call these helpers**:

| Helper | Windows | Linux |
|---|---|---|
| `get_pyn_root()` | `C:\pyn` | `/etc/pyn` |
| `get_pyn_data_dir()` | `C:\pyn\data` | `/var/lib/pyn` |
| `get_default_log_dir()` | `C:\pyn\logs` | `/var/log/pyn` |
| `get_default_config_path()` | `C:\pyn\config.yaml` | `/etc/pyn/config.yaml` |
| `get_default_auth_token_path()` | `C:\pyn\data\auth.token` | `/var/lib/pyn/auth.token` |
| `get_default_state_path()` | `C:\pyn\data\state.json` | `/var/lib/pyn/state.json` |
| `get_service_error_log_path()` | `C:\pyn\data\service_error.log` | `/var/lib/pyn/service_error.log` |

> **Rule**: Never write `C:\pyn\anything` or `/etc/pyn/anything` literally in code.
> Always call the appropriate helper in `pyn_core::path`.

---

## Configuration Specifications

### 1. Bare-Metal Specification (`pyn.yaml` / `config.yaml`)
```yaml
projects:
  my_app:
    cwd: /path/to/project       # required for bare metal
    port: 3000                  # required — public port exposed by the proxy
    cmd: npm run start          # optional — omit for static HTML serving
    runtime: node               # optional — auto-detected from cmd if omitted
    graceful_restart: true      # zero-downtime proxy swap on restart
    restart_on_crash: true
    restart_backoff_seconds: 5
    restart_backoff_factor: 2.0
    max_restarts: 3
    health_check: /             # path for HTTP health check
    health_check_type: tcp      # tcp | http | https | none
    startup_timeout: 120        # seconds to wait for health OK
    drain_timeout: 30           # seconds to drain before proxy cut-over
    max_memory_mb: null         # MB limit — null disables memory watchdog
    warning_threshold: 0.80
    restart_threshold: 0.90
    kill_threshold: 1.00
    env: {}                     # extra environment variables
    env_file: null              # path to .env file to load
    pre_start: null             # shell command to run before starting/restarting (aborts on failure)
    post_start: null            # shell command to run after process becomes healthy
```

### 2. Docker Compose Specification (`docker.yaml` / `docker-compose.yml`)
```yaml
services:
  web_api:
    image: myuser/api:latest
    environment:
      - NODE_ENV=production
    x-pyn:
      port: 3000                  # Public port PYN exposes to Nginx
      container_port: 8000        # Internal port your app listens on
      health_check: /healthz
      startup_timeout: 45
      drain_timeout: 15
```

---

## Anti-Zombie & OS Containment

1. **Windows**: Every spawned child process is assigned to a Win32 **Job Object** with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`. Even on hard crashes or forceful kills, the Windows kernel guarantees all descendant processes are terminated without orphaned zombie leaks.
2. **Linux**: PYN calls `prctl(PR_SET_CHILD_SUBREAPER, 1)` on startup to adopt orphaned grandchildren, spawns processes in dedicated process groups (`setpgid`), and continuously reaps zombie exit statuses via non-blocking `waitpid(-1, WNOHANG)`.

---

## Zero-Downtime Hot-Swap & Auto-Rollback Lifecycle
```
pyn restart <name>
  └── Allocate dynamic internal port (e.g. 19002)
  └── Spawn candidate instance (process or Docker container)
  └── Probe health check endpoint (/healthz or TCP)
       ├── PASSED:
       │    ├── Proxy watch-channel atomically routes new traffic to 19002
       │    └── Old instance drains in-flight requests for drain_timeout, then terminates cleanly
       └── FAILED / CRASH:
            ├── Candidate instance is terminated immediately
            ├── Dynamic port 19002 is released
            └── Active instance remains 100% untouched (0ms downtime, 0 dropped packets)
```

---

## Standing Rules

1. **Path rule**: All file paths go through `pyn_core::path`. No hardcoded string paths anywhere.
2. **IPC rule**: CLI→daemon communication only via `pyn_ipc::ipc_call()`.
3. **No blocking in async runtime**: Never perform synchronous blocking file I/O or `std::thread::sleep` inside Tokio async tasks. Use `tokio::fs` or `tokio::time::sleep`.
4. **Port rule**: Dynamic internal ports must only be acquired from `PortAllocator` and released with delayed recycling.
5. **State ownership**: `state.json` is owned by `StateManager`. Never write to it directly.
6. **Cross-platform**: All OS-specific code must be gated via `#[cfg(windows)]` and `#[cfg(unix)]`.
7. **Logging**: Use the `tracing` crate (`info!`, `warn!`, `error!`, `debug!`) throughout crates. Never use `println!` in daemon or supervisor code.

---

## Build & Distribution

### Build Standalone Release Executable
```powershell
cargo build --release
# Produces: target/release/pyn.exe (~5 MB static binary)
```

### Build Windows Installer (Inno Setup)
```powershell
ISCC.exe setup.iss
# Produces: Output/pyn-setup.exe
```
