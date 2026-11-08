use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{generate, Shell};
use colored::Colorize;
use serde_json::json;
use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

use pyn_core::{
    get_default_config_path, get_default_log_dir, get_or_create_auth_token, get_pyn_projects_dir,
    load_single_project_file, HealthCheckType, ProjectConfig, PynConfig, RegistryManager,
};
use pyn_ipc::ipc_call;

#[derive(Parser)]
#[command(
    name = "pyn",
    author,
    version,
    about = "Process You Need — Zero-overhead, cross-platform process manager, system daemon, and zero-downtime reverse proxy",
    long_about = None
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// List all registered projects (both running and stopped)
    List {
        /// Optional project name to filter
        project: Option<String>,
    },

    /// Add a project from path (e.g. 'pyn add .') or directly via flags
    Add {
        /// Path to directory containing pyn.yaml (e.g. '.' or 'D:\apps\api')
        path: Option<PathBuf>,

        /// Project name (for flag-based registration without pyn.yaml)
        #[arg(long)]
        name: Option<String>,

        /// Public port to expose
        #[arg(long)]
        port: Option<u16>,

        /// Execution command (e.g. "node app.js" or "python -m http.server {port}")
        #[arg(long)]
        cmd: Option<String>,

        /// Working directory (defaults to current directory)
        #[arg(long)]
        cwd: Option<String>,

        /// Health check endpoint path (defaults to "/")
        #[arg(long)]
        health_check: Option<String>,

        /// Runtime type (e.g. "node", "python", "rust", "go", "static")
        #[arg(long)]
        runtime: Option<String>,

        /// Docker container image (for Docker-based stacks)
        #[arg(long)]
        image: Option<String>,
    },

    /// Unregister a project from the daemon
    #[command(alias = "rm")]
    Remove {
        /// Project name
        project: String,
    },

    /// Start a registered project
    Start {
        /// Project name
        project: String,
    },

    /// Gracefully stop a running project
    Stop {
        /// Project name
        project: String,
    },

    /// Zero-downtime hot-swap restart with health-check failure rollback
    Restart {
        /// Project name
        project: String,

        /// Force hard restart without connection draining
        #[arg(short, long)]
        force: bool,

        /// Override Docker container image
        #[arg(long)]
        image: Option<String>,
    },

    /// View stdout and stderr logs for a project
    #[command(alias = "log")]
    Logs {
        /// Project name (leave blank to detect current folder)
        project: Option<String>,

        /// Number of lines to display
        #[arg(short = 'n', long, default_value = "50")]
        lines: usize,

        /// Continuously stream new log output
        #[arg(short = 'f', long)]
        follow: bool,
    },

    /// Run the PYN daemon in foreground
    Daemon,

    #[cfg(windows)]
    /// Run as Windows Service (invoked by Service Control Manager)
    Service,

    /// Generate shell autocomplete script
    Completion {
        /// Shell type
        #[arg(value_enum)]
        shell: ShellType,
    },
}

#[derive(Clone, ValueEnum)]
enum ShellType {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse().unwrap()))
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Daemon => {
            pyn_daemon::run_daemon().await?;
        }
        #[cfg(windows)]
        Commands::Service => {
            pyn_daemon::windows_service::service::start_dispatcher()?;
        }
        Commands::Logs { project, lines, follow } => {
            let target_name = project.or_else(detect_current_project_name).unwrap_or_else(|| {
                eprintln!("{} Please specify a project name, e.g. 'pyn logs my-app'", "[pyn] ERROR:".red().bold());
                std::process::exit(1);
            });

            let log_file = get_default_log_dir().join(format!("{}.log", target_name));
            if !log_file.exists() {
                eprintln!(
                    "{} No log file found for project '{}' at {:?}",
                    "[pyn] WARNING:".yellow().bold(),
                    target_name,
                    log_file
                );
                return Ok(());
            }

            println!(
                "{}",
                format!("{} Logs for '{}' ──────────────────────────────────────────", "●".red().bold(), target_name).bold()
            );

            let content = std::fs::read_to_string(&log_file).unwrap_or_default();
            let all_lines: Vec<&str> = content.lines().collect();
            let start_idx = if all_lines.len() > lines {
                all_lines.len() - lines
            } else {
                0
            };

            for line in &all_lines[start_idx..] {
                println!("{}", line);
            }

            if follow {
                use std::io::{BufRead, BufReader, Seek, SeekFrom};
                let mut file = std::fs::File::open(&log_file)?;
                file.seek(SeekFrom::End(0))?;
                let mut reader = BufReader::new(file);

                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => {
                            tokio::time::sleep(Duration::from_millis(300)).await;
                        }
                        Ok(_) => {
                            print!("{}", line);
                        }
                        Err(e) => {
                            eprintln!("Error reading log: {}", e);
                            break;
                        }
                    }
                }
            }
        }
        Commands::List { project } => {
            let (host, port, token) = ensure_daemon_running().await?;
            match ipc_call(&host, port, "GET", "/status", token.as_deref(), None, 5) {
                Ok(res) => {
                    if let Some(projects) = res.get("projects").and_then(|p| p.as_array()) {
                        let filtered: Vec<&serde_json::Value> = if let Some(ref filter_name) = project {
                            projects
                                .iter()
                                .filter(|p| p["name"].as_str() == Some(filter_name.as_str()))
                                .collect()
                        } else {
                            projects.iter().collect()
                        };

                        if filtered.is_empty() {
                            if let Some(ref filter_name) = project {
                                println!(
                                    "\n  No project found named '{}'. Run '{}' to view all projects.\n",
                                    filter_name.yellow(),
                                    "pyn list".cyan()
                                );
                            } else {
                                println!(
                                    "\n  No projects registered. Run '{}' inside a project repository to add it.\n",
                                    "pyn add .".cyan()
                                );
                            }
                            return Ok(());
                        }

                        println!(
                            "\n{}",
                            format!(
                                "{} PYN Process List ───────────────────────────────────────────",
                                "●".red().bold()
                            )
                            .bold()
                        );

                        println!(
                            "{:<20} {:<10} {:<10} {:<10} {:<10} {:<12} {}",
                            "PROJECT".bold(),
                            "TYPE".bold(),
                            "PUBLIC".bold(),
                            "INTERNAL".bold(),
                            "PID/CID".bold(),
                            "STATUS".bold(),
                            "HEALTH".bold()
                        );
                        println!("{}", "─".repeat(80).dimmed());

                        for p in filtered {
                            let name = p["name"].as_str().unwrap_or("—");
                            let runtime = p["runtime"].as_str().unwrap_or("—");
                            let port = p["port"]
                                .as_u64()
                                .map(|v| format!(":{}", v))
                                .unwrap_or_else(|| "—".to_string());
                            let int_port = p["internal_port"]
                                .as_u64()
                                .map(|v| format!(":{}", v))
                                .unwrap_or_else(|| "—".to_string());
                            let pid = p["pid"]
                                .as_u64()
                                .map(|v| v.to_string())
                                .or_else(|| p["container_id"].as_str().map(|s| s.to_string()))
                                .unwrap_or_else(|| "—".to_string());
                            let status = p["status"].as_str().unwrap_or("STOPPED");
                            let health = p["health_status"].as_str().unwrap_or("Offline");

                            let status_colored = if status == "RUNNING" {
                                status.green().bold()
                            } else {
                                status.dimmed()
                            };

                            let health_colored = if health.contains("200") || health.contains("OK") {
                                health.green()
                            } else {
                                health.dimmed()
                            };

                            println!(
                                "{:<20} {:<10} {:<10} {:<10} {:<10} {:<12} {}",
                                name.bold(),
                                runtime,
                                port.cyan(),
                                int_port.blue(),
                                pid,
                                status_colored,
                                health_colored
                            );
                        }
                        println!();
                    }
                }
                Err(e) => {
                    eprintln!("{} {}", "[pyn] ERROR:".red().bold(), e);
                    std::process::exit(1);
                }
            }
        }
        Commands::Add {
            path,
            name,
            port,
            cmd,
            cwd,
            health_check,
            runtime,
            image,
        } => {
            let (host, ipc_port, token) = ensure_daemon_running().await?;

            // Flag mode: register directly via flags without requiring pyn.yaml
            if let (Some(proj_name), Some(pub_port)) = (name, port) {
                let working_dir = cwd.unwrap_or_else(|| ".".to_string());
                let abs_cwd = fs::canonicalize(&working_dir)
                    .unwrap_or_else(|_| PathBuf::from(&working_dir))
                    .to_string_lossy()
                    .to_string();

                let proj_cfg = ProjectConfig {
                    name: proj_name.clone(),
                    cwd: abs_cwd,
                    cmd,
                    port: Some(pub_port),
                    runtime,
                    graceful_restart: true,
                    restart_on_crash: true,
                    restart_backoff_seconds: 5,
                    restart_backoff_factor: 2.0,
                    max_restarts: 3,
                    health_check: health_check.unwrap_or_else(|| "/".to_string()),
                    health_check_type: HealthCheckType::Http,
                    startup_timeout: 45,
                    drain_timeout: 10,
                    log_file: Some(get_default_log_dir().join(format!("{}.log", proj_name))),
                    env: std::collections::HashMap::new(),
                    env_file: None,
                    pre_start: None,
                    post_start: None,
                    max_log_mb: 20,
                    log_backups: 5,
                    kill_orphans_on_start: true,
                    max_memory_mb: None,
                    warning_threshold: 0.8,
                    restart_threshold: 0.9,
                    kill_threshold: 1.0,
                    image,
                    container_port: None,
                };

                // Persist to standalone projects storage
                let yaml_content = serde_yaml::to_string(&proj_cfg)?;
                let save_path = get_pyn_projects_dir().join(format!("{}.yaml", proj_name));
                fs::write(&save_path, yaml_content)?;

                // Register with RegistryManager and live daemon
                let reg = RegistryManager::new(None);
                reg.register(&proj_name, &save_path)?;

                let body = serde_json::to_value(&proj_cfg)?;
                match ipc_call(&host, ipc_port, "POST", "/add_project", token.as_deref(), Some(&body), 10) {
                    Ok(_) => {
                        println!(
                            "{} Added project '{}' on public port :{}\n  To start it: {}",
                            "✓".green().bold(),
                            proj_name.bold(),
                            pub_port,
                            format!("pyn start {}", proj_name).cyan()
                        );
                    }
                    Err(e) => {
                        eprintln!("{} Failed to add project: {}", "[pyn] ERROR:".red().bold(), e);
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }

            // Path mode: register from a directory or specific YAML file path
            if let Some(p) = path {
                let target_file = if p.is_file() {
                    p.clone()
                } else if p.join("pyn.yaml").exists() {
                    p.join("pyn.yaml")
                } else if p.join("pyn.yml").exists() {
                    p.join("pyn.yml")
                } else {
                    eprintln!(
                        "{} No pyn.yaml found at {:?}\n\nEither create a pyn.yaml at that path or register with flags:\n  {}",
                        "[pyn] ERROR:".red().bold(),
                        p,
                        "pyn add --name <name> --port <port> --cmd \"<cmd>\"".cyan()
                    );
                    std::process::exit(1);
                };

                match load_single_project_file(&target_file) {
                    Ok(proj_cfg) => {
                        let name = proj_cfg.name.clone();
                        let pub_port = proj_cfg.port.unwrap_or(3000);

                        let reg = RegistryManager::new(None);
                        reg.register(&name, &target_file)?;

                        let body = serde_json::to_value(&proj_cfg)?;
                        match ipc_call(&host, ipc_port, "POST", "/add_project", token.as_deref(), Some(&body), 10) {
                            Ok(_) => {
                                println!(
                                    "{} Added project '{}' from {:?} on public port :{}\n  To start it: {}",
                                    "✓".green().bold(),
                                    name.bold(),
                                    target_file,
                                    pub_port,
                                    format!("pyn start {}", name).cyan()
                                );
                            }
                            Err(e) => {
                                eprintln!("{} Failed to add project: {}", "[pyn] ERROR:".red().bold(), e);
                                std::process::exit(1);
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("{} Failed to parse config from {:?}: {}", "[pyn] ERROR:".red().bold(), target_file, e);
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }

            // Bare 'pyn add' without arguments
            eprintln!(
                "{} Please specify a path (e.g. '{}') or provide --name and --port flags:\n  {}",
                "[pyn] ERROR:".red().bold(),
                "pyn add .".cyan(),
                "pyn add --name <name> --port <port> --cmd \"<cmd>\"".cyan()
            );
            std::process::exit(1);
        }
        Commands::Remove { project } => {
            let (host, port, token) = ensure_daemon_running().await?;

            // Unregister from registry
            let reg = RegistryManager::new(None);
            let _ = reg.unregister(&project);

            // Clean up standalone saved yaml if any
            let standalone_yaml = pyn_core::get_pyn_projects_dir().join(format!("{}.yaml", project));
            let _ = fs::remove_file(standalone_yaml);

            // Notify daemon to stop and remove
            let body = json!({ "project": project });
            match ipc_call(&host, port, "POST", "/unlink", token.as_deref(), Some(&body), 15) {
                Ok(_) => {
                    println!("{} Removed project '{}'", "✓".green().bold(), project.bold());
                }
                Err(e) => {
                    eprintln!("{} Failed to remove project: {}", "[pyn] ERROR:".red().bold(), e);
                    std::process::exit(1);
                }
            }
        }
        Commands::Start { project } => {
            let (host, port, token) = ensure_daemon_running().await?;
            start_by_name(&project, &host, port, token.as_deref()).await?;
        }
        Commands::Stop { project } => {
            let (host, port, token) = ensure_daemon_running().await?;
            println!("{}", format!("{} Stopping project '{}'...", "●".red().bold(), project).yellow());

            match ipc_call(&host, port, "POST", "/stop", token.as_deref(), Some(&json!({"project": project})), 30) {
                Ok(_) => println!("{} Stopped project '{}'", "✓".green().bold(), project),
                Err(e) => {
                    eprintln!("{} {}", "[pyn] ERROR:".red().bold(), e);
                    std::process::exit(1);
                }
            }
        }
        Commands::Restart { project, force, image } => {
            let (host, port, token) = ensure_daemon_running().await?;
            let msg = if force {
                format!("{} Force restarting project '{}'...", "●".red().bold(), project)
            } else {
                format!("{} Hot-swapping project '{}' (zero-downtime)...", "●".red().bold(), project)
            };
            println!("{}", msg.cyan().bold());

            let mut body_map = serde_json::Map::new();
            body_map.insert("project".to_string(), json!(project));
            body_map.insert("force".to_string(), json!(force));
            if let Some(img) = image {
                body_map.insert("image".to_string(), json!(img));
            }
            let body = serde_json::Value::Object(body_map);

            match ipc_call(
                &host,
                port,
                "POST",
                "/restart",
                token.as_deref(),
                Some(&body),
                60,
            ) {
                Ok(_) => println!("{} Project '{}' restarted successfully", "✓".green().bold(), project.bold()),
                Err(e) => {
                    eprintln!("{} {}", "[pyn] DEPLOYMENT FAILED:".red().bold(), e);
                    std::process::exit(1);
                }
            }
        }
        Commands::Completion { shell } => {
            let mut cmd = Cli::command();
            let name = cmd.get_name().to_string();
            match shell {
                ShellType::Bash => generate(Shell::Bash, &mut cmd, name, &mut io::stdout()),
                ShellType::Zsh => generate(Shell::Zsh, &mut cmd, name, &mut io::stdout()),
                ShellType::Fish => generate(Shell::Fish, &mut cmd, name, &mut io::stdout()),
                ShellType::Powershell => generate(Shell::PowerShell, &mut cmd, name, &mut io::stdout()),
            }
        }
    }

    Ok(())
}

async fn start_by_name(name: &str, host: &str, port: u16, token: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", format!("{} Starting project '{}'...", "●".red().bold(), name).cyan());
    match ipc_call(host, port, "POST", "/start", token, Some(&json!({"project": name})), 45) {
        Ok(_) => {
            println!("{} Project '{}' started and healthy", "✓".green().bold(), name);
            Ok(())
        }
        Err(e) => {
            eprintln!("{} {}", "[pyn] ERROR:".red().bold(), e);
            std::process::exit(1);
        }
    }
}

fn detect_current_project_name() -> Option<String> {
    if let Ok(cwd) = env::current_dir() {
        let pyn_yaml = cwd.join("pyn.yaml");
        if pyn_yaml.exists() {
            if let Ok(cfg) = load_single_project_file(&pyn_yaml) {
                return Some(cfg.name);
            }
        }
        return cwd.file_name().map(|f| f.to_string_lossy().to_string());
    }
    None
}

/// Daemon on Demand: probes IPC. If daemon is offline, automatically spawns it in the background.
async fn ensure_daemon_running() -> Result<(String, u16, Option<String>), Box<dyn std::error::Error>> {
    let cfg_path = get_default_config_path();
    let cfg = PynConfig::load_from_file(cfg_path).unwrap_or_default();
    let token = get_or_create_auth_token().ok();

    // Check if daemon is already responding
    if ipc_call(&cfg.ipc_host, cfg.ipc_port, "GET", "/status", token.as_deref(), None, 1).is_ok() {
        return Ok((cfg.ipc_host, cfg.ipc_port, token));
    }

    // Otherwise, silently wake daemon on demand
    let current_exe = env::current_exe()?;
    let mut cmd = StdCommand::new(current_exe);
    cmd.arg("daemon");

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW = 0x08000000
        cmd.creation_flags(0x08000000);
    }

    let _ = cmd.spawn();

    // Wait up to 2.5s for daemon to be ready
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_millis(2500) {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if ipc_call(&cfg.ipc_host, cfg.ipc_port, "GET", "/status", token.as_deref(), None, 1).is_ok() {
            return Ok((cfg.ipc_host, cfg.ipc_port, token));
        }
    }

    Ok((cfg.ipc_host, cfg.ipc_port, token))
}
