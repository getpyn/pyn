use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{generate, Shell};
use colored::Colorize;
use serde_json::json;
use std::env;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

use pyn_core::{
    auto_detect_project_in_dir, get_default_config_path, get_or_create_auth_token,
    load_single_project_file, PynConfig,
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
    /// Show live status, ports, PID/container, and health of all projects
    Status,

    /// Start a project, or auto-detect and start the current directory
    Start {
        /// Project name or folder path (leave blank to auto-detect current folder)
        target: Option<String>,
    },

    /// Gracefully stop a project or all projects
    Stop {
        /// Project name (leave blank for all)
        project: Option<String>,
    },

    /// Zero-downtime hot-swap restart with health-check failure rollback
    Restart {
        /// Project name
        project: Option<String>,

        /// Force hard restart without connection draining
        #[arg(short, long)]
        force: bool,

        /// Override Docker container image
        #[arg(long)]
        image: Option<String>,
    },

    /// Register a project-local pyn.yaml with the background daemon
    Link {
        /// Path to project directory or pyn.yaml (defaults to current folder)
        path: Option<PathBuf>,
    },

    /// Unregister a project from the background daemon
    Unlink {
        /// Project name
        project: String,
    },

    /// Open the PYN Desktop Graphical Interface (GUI)
    Ui,

    /// Run the PYN daemon in foreground
    Daemon,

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
        Commands::Ui => {
            let exe_dir = env::current_exe()?
                .parent()
                .unwrap_or(Path::new("."))
                .to_path_buf();
            let gui_exe = if cfg!(windows) {
                exe_dir.join("pyn-gui.exe")
            } else {
                exe_dir.join("pyn-gui")
            };

            if gui_exe.exists() {
                StdCommand::new(gui_exe).spawn()?;
            } else {
                eprintln!(
                    "{} {}",
                    "[pyn] ERROR:".red().bold(),
                    "pyn-gui executable not found in installation directory."
                );
            }
        }
        Commands::Status => {
            let (host, port, token) = ensure_daemon_running().await?;
            match ipc_call(&host, port, "GET", "/status", token.as_deref(), None, 5) {
                Ok(res) => {
                    println!(
                        "\n{}",
                        format!(
                            "{} PYN Process Status ──────────────────────────────────────────",
                            "●".red().bold()
                        )
                        .bold()
                    );

                    if let Some(projects) = res.get("projects").and_then(|p| p.as_array()) {
                        if projects.is_empty() {
                            println!("  No projects registered. Run {} to start an app.\n", "pyn start".cyan());
                            return Ok(());
                        }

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

                        for p in projects {
                            let name = p["name"].as_str().unwrap_or("—");
                            let runtime = p["runtime"].as_str().unwrap_or("—");
                            let port = p["port"].as_u64().map(|v| format!(":{}", v)).unwrap_or_else(|| "—".to_string());
                            let int_port = p["internal_port"].as_u64().map(|v| format!(":{}", v)).unwrap_or_else(|| "—".to_string());
                            let pid = p["pid"].as_u64().map(|v| v.to_string()).or_else(|| p["container_id"].as_str().map(|s| s.to_string())).unwrap_or_else(|| "—".to_string());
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
        Commands::Start { target } => {
            let (host, port, token) = ensure_daemon_running().await?;

            if let Some(name_or_path) = target {
                let path = Path::new(&name_or_path);
                if path.exists() {
                    // Path passed: register and start
                    start_path_or_dir(path, &host, port, token.as_deref()).await?;
                } else {
                    // Project name passed: start by name
                    start_by_name(&name_or_path, &host, port, token.as_deref()).await?;
                }
            } else {
                // No target: auto-detect current directory
                let cwd = env::current_dir()?;
                start_path_or_dir(&cwd, &host, port, token.as_deref()).await?;
            }
        }
        Commands::Stop { project } => {
            let (host, port, token) = ensure_daemon_running().await?;
            let proj = project.or_else(detect_current_project_name).unwrap_or_default();
            println!("{}", format!("{} Stopping '{}'...", "●".red().bold(), proj).yellow());

            match ipc_call(&host, port, "POST", "/stop", token.as_deref(), Some(&json!({"project": proj})), 30) {
                Ok(_) => println!("{} Stopped project '{}'", "✓".green().bold(), proj),
                Err(e) => {
                    eprintln!("{} {}", "[pyn] ERROR:".red().bold(), e);
                    std::process::exit(1);
                }
            }
        }
        Commands::Restart { project, force, image } => {
            let (host, port, token) = ensure_daemon_running().await?;
            let proj = project.or_else(detect_current_project_name).unwrap_or_default();
            println!(
                "{}",
                format!("{} Hot-swapping '{}' (zero-downtime)...", "●".red().bold(), proj).cyan().bold()
            );

            match ipc_call(
                &host,
                port,
                "POST",
                "/restart",
                token.as_deref(),
                Some(&json!({"project": proj, "force": force, "image": image})),
                120,
            ) {
                Ok(_) => println!("{} Hot-swap successful (0ms downtime)", "✓".green().bold()),
                Err(e) => {
                    eprintln!("{} {}", "[pyn] DEPLOYMENT FAILED:".red().bold(), e);
                    std::process::exit(1);
                }
            }
        }
        Commands::Link { path } => {
            let (host, port, token) = ensure_daemon_running().await?;
            let target_path = path.unwrap_or_else(|| env::current_dir().unwrap_or(PathBuf::from(".")));
            let pyn_file = if target_path.is_dir() {
                target_path.join("pyn.yaml")
            } else {
                target_path
            };

            let res = ipc_call(
                &host,
                port,
                "POST",
                "/link",
                token.as_deref(),
                Some(&json!({"path": pyn_file.to_string_lossy()})),
                10,
            );

            match res {
                Ok(v) => println!("{} Linked project '{}'", "✓".green().bold(), v["project"].as_str().unwrap_or("")),
                Err(e) => eprintln!("{} {}", "[pyn] ERROR:".red().bold(), e),
            }
        }
        Commands::Unlink { project } => {
            let (host, port, token) = ensure_daemon_running().await?;
            let res = ipc_call(
                &host,
                port,
                "POST",
                "/unlink",
                token.as_deref(),
                Some(&json!({"project": project})),
                10,
            );

            match res {
                Ok(_) => println!("{} Unlinked project '{}'", "✓".green().bold(), project),
                Err(e) => eprintln!("{} {}", "[pyn] ERROR:".red().bold(), e),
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

async fn start_path_or_dir(path: &Path, host: &str, port: u16, token: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    let pyn_file = if path.is_dir() { path.join("pyn.yaml") } else { path.to_path_buf() };

    let proj_cfg = if pyn_file.exists() {
        load_single_project_file(&pyn_file)?
    } else if path.is_dir() {
        auto_detect_project_in_dir(path)?
    } else {
        return Err(format!("No project or pyn.yaml found at {:?}", path).into());
    };

    println!(
        "{} Detected {} application '{}'",
        "●".red().bold(),
        proj_cfg.runtime.as_deref().unwrap_or("native").yellow().bold(),
        proj_cfg.name.bold()
    );

    // Register with daemon
    let body = serde_json::to_value(&proj_cfg)?;
    let _ = ipc_call(host, port, "POST", "/add_project", token, Some(&body), 10);

    // Start project
    start_by_name(&proj_cfg.name, host, port, token).await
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
