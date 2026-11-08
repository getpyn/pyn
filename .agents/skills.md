# PYN Skills Index

This file lists agent skills and repeatable engineering workflows for the PYN Rust codebase.

---

## Available Skills

### 1. Add a New CLI Command
**When to use**: Exposing a new user-facing `pyn <command>` verb.

**Steps**:
1. Open `crates/pyn-cli/src/main.rs`.
2. Add the new variant to the `Commands` enum with doc comments (`/// Description`) and `clap` attributes.
3. If the command communicates with the background daemon:
   - Call `ipc_call(&host, port, method, path, token, body, timeout)` from `pyn_ipc`.
   - If a new IPC endpoint is required, follow Skill #2.
4. Handle the CLI output using `colored` (`println!("{}", "...".green().bold())`).
5. Run `cargo check --workspace` to verify argument parsing and types.

---

### 2. Add a New IPC Endpoint
**When to use**: Adding a new command or API capability to the background daemon.

**Steps**:
1. Open `crates/pyn-ipc/src/server.rs`.
2. Add the route pattern to `handle_ipc_client` in the `match (method, path)` block.
3. Call the corresponding method on `supervisor`.
4. Return responses using `send_response(&mut stream, status_code, status_text, json_payload)`.
5. Add a matching client helper in `crates/pyn-ipc/src/client.rs` if needed.
6. Verify with `cargo check --workspace`.

---

### 3. Add a New Configuration Field
**When to use**: Exposing a new project-level setting in `pyn.yaml` or `docker.yaml`.

**Steps**:
1. Open `crates/pyn-core/src/config.rs`.
2. Add the field to `ProjectConfig` with appropriate `#[serde(default = "...")]` attributes.
3. If applicable to Docker stacks, update `PynExtensionConfig` in `crates/pyn-core/src/docker_compose.rs` and parse it in `parse_labels_extension()`.
4. Consume the field in `crates/pyn-process/src/runner.rs` or `crates/pyn-process/src/supervisor.rs`.
5. Update `config.example.yaml` and `README.md` to document the new setting.
6. Run `cargo test --workspace` to verify deserialization.

---

### 4. Build and Package for Distribution
**When to use**: Compiling binaries and creating the Windows installer.

**Steps**:
1. Build optimized release binary:
   ```powershell
   cargo build --release
   ```
2. Verify output executable: `target\release\pyn.exe`.
3. Build Windows installer using Inno Setup:
   ```powershell
   ISCC.exe setup.iss
   ```
4. Verify installer output: `Output\pyn-setup.exe`.

---

### 5. Extend OS Containment or Process Lifecycle
**When to use**: Modifying process spawning, signal handling, or anti-zombie containment.

**Steps**:
1. **Windows**: Edit `crates/pyn-process/src/windows_job.rs`. Keep all `windows-sys` Win32 Job Object logic safely encapsulated.
2. **Linux**: Edit `crates/pyn-process/src/unix_subreaper.rs`. Gated with `#[cfg(unix)]`.
3. Process spawner and hook logic lives in `crates/pyn-process/src/runner.rs`.
4. Ensure all child process handles are tracked and assigned to Job Objects / process groups immediately after spawn.

---

### 6. Extend Docker Blue-Green Container Deployment
**When to use**: Adding volume mount support, custom network attachments, or container inspection to PYN's Docker supervisor.

**Steps**:
1. Edit `crates/pyn-process/src/docker.rs`.
2. In `RunningContainer::spawn`, add parameters to the `docker run` command invocation.
3. Update `RunningContainer::terminate` if custom stop signals or timeouts are required.
4. Verify graceful hot-swap and failure rollback flows in `crates/pyn-process/src/supervisor.rs`.

---

## Notes for All Skills
* **Path Integrity**: Always call `pyn_core::path` functions for directories and config paths. Never hardcode `C:\pyn` or `/etc/pyn`.
* **Async Safety**: Never use blocking thread calls (`std::thread::sleep`, synchronous file I/O) inside async Tokio tasks.
* **Logging**: Use `tracing` macros (`info!`, `warn!`, `error!`, `debug!`) exclusively in daemon, proxy, and supervisor crates.
