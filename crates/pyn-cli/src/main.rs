use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{generate, Shell};
use colored::Colorize;
use serde_json::json;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

use pyn_core::{
    derive_name_from_image, find_free_public_port, get_default_config_path, get_default_log_dir,
    get_or_create_auth_token, get_pyn_projects_dir, load_single_project_file, ProjectConfig,
    PynConfig, RegistryManager,
};
use pyn_ipc::ipc_call;
use pyn_process::ProjectInfoDto;

mod static_server;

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

    /// Add a project from path (e.g. 'pyn add .'), flags, or Docker image ('pyn add nginx:alpine --docker')
    Add {
        /// Path to directory/YAML file (e.g. '.'), or Docker image name when used with --docker
        target: Option<String>,

        /// Register a Docker container image instead of a bare-metal process
        #[arg(long)]
        docker: bool,

        /// Project name (defaults to folder name, or image name for --docker)
        #[arg(long)]
        name: Option<String>,

        /// Public port to expose (auto-assigned if omitted)
        #[arg(long)]
        port: Option<u16>,

        /// Internal container port (only for --docker; auto-inspected or defaults to --port)
        #[arg(long)]
        container_port: Option<u16>,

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

        /// Docker container image (alternative to positional target with --docker)
        #[arg(long)]
        image: Option<String>,
    },

    /// Unregister a project from the daemon
    #[command(alias = "rm")]
    Remove {
        /// Project name (leave blank to detect current folder)
        project: Option<String>,
    },

    /// Start one registered project or all projects (--all)
    Start {
        /// Project name (leave blank to detect current folder)
        project: Option<String>,

        /// Start all registered projects
        #[arg(long)]
        all: bool,
    },

    /// Gracefully stop one running project or all projects (--all)
    Stop {
        /// Project name (leave blank to detect current folder)
        project: Option<String>,

        /// Stop all running projects
        #[arg(long)]
        all: bool,
    },

    /// Zero-downtime hot-swap restart with health-check failure rollback
    Restart {
        /// Project name (leave blank to detect current folder)
        project: Option<String>,

        /// Restart all registered projects
        #[arg(long)]
        all: bool,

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

    /// Initialize a starter pyn.yaml configuration for the current project
    Init {
        /// Force overwrite if pyn.yaml already exists
        #[arg(short, long)]
        force: bool,
    },

    /// Show complete configuration and live runtime details for a project
    Info {
        /// Project name (leave blank to detect current folder)
        project: Option<String>,
    },

    /// View or edit global project configuration
    Config {
        /// Project name (leave blank to list/open global config directory)
        project: Option<String>,

        /// Open configuration file or directory in default editor
        #[arg(short, long)]
        edit: bool,
    },

    /// Generate or install shell autocomplete script
    Completion {
        /// Shell type (defaults to powershell on Windows)
        #[arg(value_enum)]
        shell: Option<ShellType>,

        /// Automatically install completion hook into your user shell profile
        #[arg(short, long)]
        install: bool,
    },

    /// Serve a directory over HTTP (the command PYN uses for auto-detected static sites)
    #[command(hide = true)]
    ServeStatic {
        /// Port to listen on (PYN passes the internal port)
        #[arg(long)]
        port: u16,

        /// Directory to serve
        #[arg(long, default_value = ".")]
        dir: PathBuf,

        /// Address to listen on; the PYN proxy reaches apps on the loopback interface
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ShellType {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    // The daemon logs to stdout and a rotated file; CLI commands log to the console only.
    let _log_guard = match cli.command {
        Commands::Daemon => pyn_daemon::init_daemon_logging(),
        // The service entry point sets up the daemon logging itself.
        #[cfg(windows)]
        Commands::Service => None,
        _ => {
            tracing_subscriber::fmt()
                .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
                .init();
            None
        }
    };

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

            let log_file = resolve_log_file(&target_name);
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
                format!("{} Logs for '{}' ({:?}) ──────────────────────────", "●".red().bold(), target_name, log_file).bold()
            );

            // Only the end of the file is read, however large it is.
            match pyn_core::tail_lines(&log_file, lines, 16 * 1024 * 1024) {
                Ok(text) if !text.is_empty() => println!("{}", text),
                Ok(_) => {}
                Err(e) => eprintln!("Error reading log: {}", e),
            }

            if follow {
                follow_log(&log_file).await;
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
                            "{:<18} {:<8} {:<9} {:<9} {:<9} {:<10} {:<10} {}",
                            "PROJECT".bold(),
                            "TYPE".bold(),
                            "PUBLIC".bold(),
                            "INTERNAL".bold(),
                            "PID/CID".bold(),
                            "MEM".bold(),
                            "STATUS".bold(),
                            "HEALTH".bold()
                        );
                        println!("{}", "─".repeat(86).dimmed());

                        let mut memory_alerts = Vec::new();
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
                            let mem = p["memory_mb"]
                                .as_f64()
                                .map(|m| format!("{:.1} MB", m))
                                .unwrap_or_else(|| "—".to_string());
                            let memory_alert = p["memory_alert"].as_str();
                            let mem_colored = match memory_alert {
                                Some(alert) => {
                                    memory_alerts.push((name.to_string(), alert.to_string()));
                                    format!("{} ⚠", mem).yellow().bold()
                                }
                                None => mem.dimmed(),
                            };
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
                                "{:<18} {:<8} {:<9} {:<9} {:<9} {:<10} {:<10} {}",
                                name.bold(),
                                runtime,
                                port.cyan(),
                                int_port.blue(),
                                pid,
                                mem_colored,
                                status_colored,
                                health_colored
                            );
                        }
                        if !memory_alerts.is_empty() {
                            println!();
                            for (name, alert) in &memory_alerts {
                                println!("{} {}: {}", "⚠".yellow().bold(), name.bold(), alert.yellow());
                            }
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
            target,
            docker,
            name,
            port,
            container_port,
            cmd,
            cwd,
            health_check,
            runtime,
            image,
        } => {
            let (host, ipc_port, token) = ensure_daemon_running().await?;

            // 1. Explicit Docker image mode (--docker or --image)
            if docker || image.is_some() {
                let docker_image = image.or(target).unwrap_or_else(|| {
                    eprintln!(
                        "{} Please specify a Docker image, e.g. {}",
                        "[pyn] ERROR:".red().bold(),
                        "pyn add myuser/api:latest --docker --port 8080".cyan()
                    );
                    std::process::exit(1);
                });

                println!(
                    "{} Verifying Docker Engine and image '{}'...",
                    "●".cyan().bold(),
                    docker_image.cyan()
                );

                let inspected_port = match pyn_process::verify_docker_and_image(&docker_image).await {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("{} {}", "[pyn] ERROR:".red().bold(), e);
                        std::process::exit(1);
                    }
                };

                let proj_name = name.unwrap_or_else(|| derive_name_from_image(&docker_image));
                let pub_port = port.unwrap_or_else(|| find_free_public_port(3000));
                let c_port = container_port.or(inspected_port).unwrap_or(pub_port);
                let working_dir = cwd.unwrap_or_else(|| ".".to_string());
                let abs_cwd = fs::canonicalize(&working_dir)
                    .unwrap_or_else(|_| PathBuf::from(&working_dir))
                    .to_string_lossy()
                    .to_string();

                let mut proj_cfg = ProjectConfig::for_runtime(
                    proj_name.clone(),
                    abs_cwd,
                    pub_port,
                    runtime.as_deref().unwrap_or("docker"),
                    None,
                );
                proj_cfg.image = Some(docker_image.clone());
                proj_cfg.container_port = Some(c_port);
                if let Some(h) = health_check {
                    proj_cfg.health_check = h;
                }
                proj_cfg.log_file = Some(get_default_log_dir().join(format!("{}.log", proj_name)));

                let save_path = save_and_register_project(&proj_cfg, &host, ipc_port, token.as_deref())?;
                println!(
                    "{} Added Docker project '{}' ({} → internal :{}, public :{})\n  Saved to: {:?}\n  Status: {}  (run {} to go live)",
                    "✓".green().bold(),
                    proj_name.bold(),
                    docker_image.cyan(),
                    c_port,
                    pub_port,
                    save_path,
                    "STOPPED".dimmed(),
                    format!("pyn start {}", proj_name).cyan()
                );
                return Ok(());
            }

            // 2. Bare-metal or explicit YAML path mode (never auto-scans Dockerfile / compose dirs)
            let target_str = target.as_deref().unwrap_or(".");
            let target_path = PathBuf::from(target_str);

            if target_path.is_file() {
                let fname = target_path.file_name().and_then(|f| f.to_str()).unwrap_or("");
                if fname == "docker-compose.yml" || fname == "docker.yaml" || fname == "docker-compose.yaml" {
                    let log_dir = get_default_log_dir();
                    match pyn_core::parse_docker_compose(&target_path, &log_dir) {
                        Ok(services) => {
                            if services.is_empty() {
                                eprintln!("{} No services found in {:?}", "[pyn] ERROR:".red().bold(), target_path);
                                std::process::exit(1);
                            }
                            for (s_name, s_cfg) in services {
                                let save_path = save_and_register_project(&s_cfg, &host, ipc_port, token.as_deref())?;
                                println!(
                                    "{} Added Docker service '{}' on public port :{} (saved to {:?})\n  To start it: {}",
                                    "✓".green().bold(),
                                    s_name.bold(),
                                    s_cfg.port.unwrap_or(3000),
                                    save_path,
                                    format!("pyn start {}", s_name).cyan()
                                );
                            }
                            return Ok(());
                        }
                        Err(e) => {
                            eprintln!("{} Failed to parse compose file {:?}: {}", "[pyn] ERROR:".red().bold(), target_path, e);
                            std::process::exit(1);
                        }
                    }
                }

                let mut proj_cfg = match load_single_project_file(&target_path) {
                    Ok(c) => c,
                    Err(e) => {
                        eprintln!("{} Failed to parse config from {:?}: {}", "[pyn] ERROR:".red().bold(), target_path, e);
                        std::process::exit(1);
                    }
                };
                if let Some(n) = name {
                    proj_cfg.name = n;
                }
                if let Some(p) = port {
                    proj_cfg.port = Some(p);
                }
                if let Some(c) = cmd {
                    proj_cfg.cmd = Some(c);
                }
                if let Some(h) = health_check {
                    proj_cfg.health_check = h;
                }
                if let Some(r) = runtime {
                    proj_cfg.runtime = Some(r);
                }
                if proj_cfg.log_file.is_none() {
                    proj_cfg.log_file = Some(get_default_log_dir().join(format!("{}.log", proj_cfg.name)));
                }

                let save_path = save_and_register_project(&proj_cfg, &host, ipc_port, token.as_deref())?;
                println!(
                    "{} Added project '{}' on public port :{} (saved to {:?})\n  To start it: {}",
                    "✓".green().bold(),
                    proj_cfg.name.bold(),
                    proj_cfg.port.unwrap_or(3000),
                    save_path,
                    format!("pyn start {}", proj_cfg.name).cyan()
                );
                return Ok(());
            }

            if target.is_some() && !target_path.exists() && cmd.is_none() {
                eprintln!(
                    "{} Path '{}' does not exist.\n  If you meant a Docker image, run: {}",
                    "[pyn] ERROR:".red().bold(),
                    target_str,
                    format!("pyn add {} --docker", target_str).cyan()
                );
                std::process::exit(1);
            }

            let working_dir = cwd.unwrap_or_else(|| target_str.to_string());
            let dir_path = PathBuf::from(&working_dir);
            let abs_cwd = fs::canonicalize(&dir_path)
                .unwrap_or_else(|_| dir_path.clone())
                .to_string_lossy()
                .to_string();

            let mut proj_cfg = if cmd.is_some() {
                let default_name = PathBuf::from(&abs_cwd)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("app")
                    .to_string();
                let proj_name = name.unwrap_or(default_name);
                let pub_port = port.unwrap_or_else(|| find_free_public_port(3000));
                ProjectConfig::for_runtime(
                    proj_name,
                    abs_cwd.clone(),
                    pub_port,
                    runtime.as_deref().unwrap_or("app"),
                    cmd,
                )
            } else {
                let legacy_yaml = if dir_path.join("pyn.yaml").exists() {
                    Some(dir_path.join("pyn.yaml"))
                } else if dir_path.join("pyn.yml").exists() {
                    Some(dir_path.join("pyn.yml"))
                } else {
                    None
                };

                let mut detected = if let Some(tf) = legacy_yaml {
                    load_single_project_file(&tf)?
                } else {
                    match pyn_core::auto_detect_project_in_dir(&dir_path) {
                        Ok(cfg) => cfg,
                        Err(e) => {
                            eprintln!(
                                "{} Could not auto-detect project in {:?}: {}\n  Try passing explicit command: {}",
                                "[pyn] ERROR:".red().bold(),
                                dir_path,
                                e,
                                "pyn add --port 8000 --cmd \"<your command>\"".cyan()
                            );
                            std::process::exit(1);
                        }
                    }
                };

                if let Some(n) = name {
                    detected.name = n;
                }
                if let Some(p) = port {
                    detected.port = Some(p);
                }
                if let Some(r) = runtime {
                    detected.runtime = Some(r);
                }
                detected
            };

            if let Some(h) = health_check {
                proj_cfg.health_check = h;
            }
            if proj_cfg.log_file.is_none() {
                proj_cfg.log_file = Some(get_default_log_dir().join(format!("{}.log", proj_cfg.name)));
            }

            let pub_port = proj_cfg.port.map(|p| p.to_string()).unwrap_or_else(|| "none (worker)".to_string());
            let save_path = save_and_register_project(&proj_cfg, &host, ipc_port, token.as_deref())?;
            println!(
                "{} Added {} project '{}' on public port :{}\n  Saved to: {:?}\n  Status: {}  (run {} to go live)",
                "✓".green().bold(),
                proj_cfg.runtime.as_deref().unwrap_or("app").cyan(),
                proj_cfg.name.bold(),
                pub_port,
                save_path,
                "STOPPED".dimmed(),
                format!("pyn start {}", proj_cfg.name).cyan()
            );
        }
        Commands::Remove { project } => {
            let (host, port, token) = ensure_daemon_running().await?;

            let target_name = match project {
                Some(p) if p == "." || Path::new(&p).exists() => {
                    let path = Path::new(&p);
                    let yaml_candidate = if path.is_file() {
                        Some(path.to_path_buf())
                    } else if path.join("pyn.yaml").exists() {
                        Some(path.join("pyn.yaml"))
                    } else if path.join("pyn.yml").exists() {
                        Some(path.join("pyn.yml"))
                    } else {
                        None
                    };
                    if let Some(y) = yaml_candidate {
                        load_single_project_file(&y)
                            .map(|c| c.name)
                            .unwrap_or_else(|_| resolve_project_name(None, "remove"))
                    } else {
                        resolve_project_name(None, "remove")
                    }
                }
                other => resolve_project_name(other, "remove"),
            };

            let body = json!({ "project": target_name });
            match ipc_call(&host, port, "POST", "/unlink", token.as_deref(), Some(&body), 15) {
                Ok(_) => {
                    let reg = RegistryManager::new(None);
                    let _ = reg.unregister(&target_name);

                    let standalone_yaml = get_pyn_projects_dir().join(format!("{}.yaml", target_name));
                    let _ = fs::remove_file(standalone_yaml);

                    println!("{} Removed project '{}'", "✓".green().bold(), target_name.bold());
                }
                Err(e) => {
                    eprintln!("{} Failed to remove project '{}': {}", "[pyn] ERROR:".red().bold(), target_name, e);
                    std::process::exit(1);
                }
            }
        }
        Commands::Start { project, all } => {
            let (host, port, token) = ensure_daemon_running().await?;
            if all {
                let names = fetch_all_project_names(&host, port, token.as_deref());
                if names.is_empty() {
                    println!("No registered projects to start.");
                    return Ok(());
                }
                for name in names {
                    start_by_name(&name, &host, port, token.as_deref()).await?;
                }
            } else {
                let target = resolve_project_name(project, "start");
                start_by_name(&target, &host, port, token.as_deref()).await?;
            }
        }
        Commands::Stop { project, all } => {
            let (host, port, token) = ensure_daemon_running().await?;
            if all {
                let names = fetch_all_project_names(&host, port, token.as_deref());
                if names.is_empty() {
                    println!("No registered projects to stop.");
                    return Ok(());
                }
                for name in names {
                    stop_by_name(&name, &host, port, token.as_deref());
                }
            } else {
                let target = resolve_project_name(project, "stop");
                stop_by_name(&target, &host, port, token.as_deref());
            }
        }
        Commands::Restart { project, all, force, image } => {
            let (host, port, token) = ensure_daemon_running().await?;
            if all {
                let names = fetch_all_project_names(&host, port, token.as_deref());
                if names.is_empty() {
                    println!("No registered projects to restart.");
                    return Ok(());
                }
                for name in names {
                    restart_by_name(&name, force, image.as_deref(), &host, port, token.as_deref());
                }
            } else {
                let target = resolve_project_name(project, "restart");
                restart_by_name(&target, force, image.as_deref(), &host, port, token.as_deref());
            }
        }
        Commands::ServeStatic { port, dir, host } => {
            static_server::serve(&host, port, &dir).await?;
        }
        Commands::Completion { shell, install } => {
            let default_shell = if cfg!(windows) {
                ShellType::Powershell
            } else {
                ShellType::Bash
            };
            let target_shell = shell.unwrap_or(default_shell);

            if install {
                install_completion(target_shell)?;
            } else {
                print_completion(target_shell);
            }
        }
        Commands::Init { force } => {
            let cwd = env::current_dir()?;
            let target_file = cwd.join("pyn.yaml");
            if target_file.exists() && !force {
                eprintln!("{} pyn.yaml already exists in {:?}. Use '--force' to overwrite.", "[pyn] WARNING:".yellow().bold(), cwd);
                return Ok(());
            }

            match pyn_core::auto_detect_project_in_dir(&cwd) {
                Ok(cfg) => {
                    let content = serde_yaml::to_string(&cfg)?;
                    fs::write(&target_file, content)?;
                    println!(
                        "{} Generated pyn.yaml for {} project '{}' at {:?}",
                        "✓".green().bold(),
                        cfg.runtime.as_deref().unwrap_or("app").cyan(),
                        cfg.name.bold(),
                        target_file
                    );
                }
                Err(_) => {
                    let folder_name = cwd.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| "app".to_string());
                    let default_cfg = pyn_core::ProjectConfig::for_runtime(
                        folder_name,
                        ".".to_string(),
                        pyn_core::find_free_public_port(3000),
                        "node",
                        Some("node server.js".to_string()),
                    );
                    let content = serde_yaml::to_string(&default_cfg)?;
                    fs::write(&target_file, content)?;
                    println!("{} Generated starter pyn.yaml template at {:?}", "✓".green().bold(), target_file);
                }
            }
        }
        Commands::Info { project } => {
            let (host, port, token) = ensure_daemon_running().await?;
            let target = resolve_project_name(project, "info");
            match ipc_call(&host, port, "POST", "/info", token.as_deref(), Some(&json!({"project": target})), 10) {
                Ok(val) => {
                    match serde_json::from_value::<ProjectInfoDto>(val) {
                        Ok(info) => print_project_info(&info),
                        Err(e) => {
                            eprintln!("{} Failed to parse project info: {}", "[pyn] ERROR:".red().bold(), e);
                            std::process::exit(1);
                        }
                    }
                }
                Err(e) => {
                    eprintln!("{} {}", "[pyn] ERROR:".red().bold(), e);
                    std::process::exit(1);
                }
            }
        }
        Commands::Config { project, edit } => {
            let projects_dir = get_pyn_projects_dir();
            let reg = RegistryManager::new(None);
            let list = reg.list();

            if let Some(proj_name) = project {
                let target_file = list
                    .get(&proj_name)
                    .cloned()
                    .unwrap_or_else(|| projects_dir.join(format!("{}.yaml", proj_name)));

                if !target_file.exists() {
                    eprintln!(
                        "{} Configuration file for '{}' not found at {:?}",
                        "[pyn] ERROR:".red().bold(),
                        proj_name,
                        target_file
                    );
                    std::process::exit(1);
                }

                if edit {
                    open_path_in_editor(&target_file)?;
                    println!(
                        "{} Opened {:?}\n  Note: run {} after editing to apply changes.",
                        "✓".green().bold(),
                        target_file,
                        format!("pyn restart {}", proj_name).cyan()
                    );
                } else {
                    println!(
                        "{} Config path: {}\n",
                        "●".cyan().bold(),
                        target_file.display().to_string().cyan()
                    );
                    let content = fs::read_to_string(&target_file)?;
                    println!("{}", content);
                }
            } else if edit {
                fs::create_dir_all(&projects_dir)?;
                open_path_in_editor(&projects_dir)?;
                println!("{} Opened global config folder {:?}", "✓".green().bold(), projects_dir);
            } else {
                println!(
                    "\n{} Global config folder: {}\n",
                    "●".cyan().bold(),
                    projects_dir.display().to_string().cyan()
                );
                if list.is_empty() {
                    println!("  No registered projects yet. Run '{}' to add one.\n", "pyn add .".cyan());
                } else {
                    let mut names: Vec<_> = list.keys().collect();
                    names.sort();
                    for name in names {
                        if let Some(p) = list.get(name) {
                            println!("  {:<20} {}", name.bold(), p.display().to_string().dimmed());
                        }
                    }
                    println!("\n  Inspect a config: {}", "pyn config <name>".cyan());
                    println!("  Edit a config:    {}\n", "pyn config <name> --edit".cyan());
                }
            }
        }
    }

    Ok(())
}

/// Profile line that loads PYN's completion: from `pyn` on PATH, else from the installed binary.
#[cfg_attr(not(windows), allow(dead_code))]
fn powershell_completion_hook(pyn_exe: &str) -> String {
    let quoted = pyn_exe.replace('\'', "''");
    format!(
        "\nif (Get-Command pyn -ErrorAction SilentlyContinue) {{ pyn completion powershell | Out-String | Invoke-Expression }} elseif (Test-Path '{0}') {{ & '{0}' completion powershell | Out-String | Invoke-Expression }}\n",
        quoted
    )
}

#[cfg_attr(not(windows), allow(dead_code))]
fn profile_has_completion_hook(profile: &str) -> bool {
    profile.contains("pyn completion")
}

/// The current user's profile file of each installed PowerShell, as the shell itself reports it
/// (`$PROFILE`): this follows a Documents folder moved by OneDrive, which `%USERPROFILE%\Documents` does not.
#[cfg(windows)]
fn powershell_profile_paths() -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for shell in ["powershell.exe", "pwsh.exe"] {
        let output = StdCommand::new(shell)
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "$PROFILE.CurrentUserCurrentHost"])
            .output();
        // A shell that isn't installed (pwsh is optional) simply contributes no path.
        let Ok(output) = output else { continue };
        let reported = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if output.status.success() && !reported.is_empty() {
            let path = PathBuf::from(reported);
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    if paths.is_empty() {
        let docs = PathBuf::from(env::var("USERPROFILE").unwrap_or_else(|_| "C:\\Users\\Default".to_string())).join("Documents");
        paths.push(docs.join("WindowsPowerShell").join("Microsoft.PowerShell_profile.ps1"));
        paths.push(docs.join("PowerShell").join("Microsoft.PowerShell_profile.ps1"));
    }
    paths
}

/// The effective Windows PowerShell 5.1 execution policy when it stops profile scripts from loading.
#[cfg(windows)]
fn windows_powershell_blocking_policy() -> Option<String> {
    let output = StdCommand::new("powershell.exe")
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "Get-ExecutionPolicy"])
        .output()
        .ok()?;
    let policy = String::from_utf8_lossy(&output.stdout).trim().to_string();
    // AllSigned also blocks: the profile and the generated completion script are unsigned.
    matches!(policy.as_str(), "Restricted" | "AllSigned").then_some(policy)
}

fn install_completion(shell: ShellType) -> Result<(), Box<dyn std::error::Error>> {
    match shell {
        ShellType::Powershell => {
            #[cfg(windows)]
            {
                let pyn_exe = pyn_core::get_pyn_root().join("pyn.exe");
                let hook = powershell_completion_hook(&pyn_exe.to_string_lossy());
                let mut installed_any = false;

                for path in powershell_profile_paths() {
                    let existing = std::fs::read_to_string(&path).unwrap_or_default();
                    if profile_has_completion_hook(&existing) {
                        println!("{} Completion hook already present in {:?}", "●".green().bold(), path);
                        installed_any = true;
                        continue;
                    }
                    if let Some(parent) = path.parent() {
                        if let Err(e) = std::fs::create_dir_all(parent) {
                            eprintln!("{} Could not create {:?}: {}", "[pyn] WARNING:".yellow().bold(), parent, e);
                            continue;
                        }
                    }
                    let mut new_content = existing;
                    new_content.push_str(&hook);
                    match std::fs::write(&path, new_content) {
                        Ok(()) => {
                            println!("{} Installed completion hook in {:?}", "✓".green().bold(), path);
                            installed_any = true;
                        }
                        Err(e) => eprintln!("{} Could not write {:?}: {}", "[pyn] WARNING:".yellow().bold(), path, e),
                    }
                }

                if installed_any {
                    println!("\n{}", "To activate autocomplete in your current terminal session, run:".bold());
                    println!("  {}", "pyn completion powershell | Out-String | Invoke-Expression".cyan().bold());
                    println!("\n{}", "Any new PowerShell terminal you open will now load autocomplete automatically.".dimmed());
                    // The execution policy is the user's (or their IT's) security setting: report, never change it.
                    if let Some(policy) = windows_powershell_blocking_policy() {
                        println!(
                            "\n{} Windows PowerShell 5.1 does not load profile scripts under its current execution policy ({}).",
                            "●".yellow().bold(),
                            policy
                        );
                        println!(
                            "  PowerShell 7 is not affected. To enable completion in 5.1 too, run: {}",
                            "Set-ExecutionPolicy -Scope CurrentUser RemoteSigned".cyan().bold()
                        );
                    }
                }
            }
            #[cfg(not(windows))]
            {
                println!("PowerShell completion install is primarily for Windows systems.");
            }
        }
        ShellType::Bash => {
            let home = std::env::var("HOME").unwrap_or_else(|_| "~".to_string());
            let bashrc = PathBuf::from(home).join(".bashrc");
            let hook = "\neval \"$(pyn completion bash)\"\n";
            let existing = std::fs::read_to_string(&bashrc).unwrap_or_default();
            if !existing.contains("pyn completion") {
                let mut new_content = existing;
                new_content.push_str(hook);
                std::fs::write(&bashrc, new_content)?;
                println!("{} Installed completion in {:?}", "✓".green().bold(), bashrc);
            } else {
                println!("{} Completion already installed in {:?}", "●".green().bold(), bashrc);
            }
        }
        ShellType::Zsh => {
            let home = std::env::var("HOME").unwrap_or_else(|_| "~".to_string());
            let zshrc = PathBuf::from(home).join(".zshrc");
            let hook = "\neval \"$(pyn completion zsh)\"\n";
            let existing = std::fs::read_to_string(&zshrc).unwrap_or_default();
            if !existing.contains("pyn completion") {
                let mut new_content = existing;
                new_content.push_str(hook);
                std::fs::write(&zshrc, new_content)?;
                println!("{} Installed completion in {:?}", "✓".green().bold(), zshrc);
            } else {
                println!("{} Completion already installed in {:?}", "●".green().bold(), zshrc);
            }
        }
        ShellType::Fish => {
            let home = std::env::var("HOME").unwrap_or_else(|_| "~".to_string());
            let completions_dir = PathBuf::from(home).join(".config").join("fish").join("completions");
            let _ = std::fs::create_dir_all(&completions_dir);
            let target = completions_dir.join("pyn.fish");
            println!("{} Configured fish completions at {:?}", "✓".green().bold(), target);
        }
    }
    Ok(())
}

fn print_completion(shell: ShellType) {
    let cmd = Cli::command();
    let name = cmd.get_name().to_string();

    let subcommands: Vec<String> = cmd
        .get_subcommands()
        .filter(|s| !s.is_hide_set())
        .map(|s| s.get_name().to_string())
        .collect();

    let reg_path = pyn_core::get_pyn_data_dir().join("registered.json");
    let reg_path_display = reg_path.to_string_lossy();
    let reg_path_forward = reg_path_display.replace('\\', "/");

    match shell {
        ShellType::Powershell => {
            let sc_array = subcommands
                .iter()
                .map(|s| format!("'{}'", s))
                .collect::<Vec<_>>()
                .join(", ");

            println!(
r#"Register-ArgumentCompleter -Native -CommandName pyn -ScriptBlock {{
    param($wordToComplete, $commandAst, $cursorPosition)

    $subcommands = @({subcommands})
    $commandElements = $commandAst.CommandElements

    # 1. First argument: Subcommands only (strict, never fall back to filesystem files)
    if (-not $commandElements -or $commandElements.Count -le 1) {{
        $subcommands | Where-Object {{ $_ -like "$wordToComplete*" }} | ForEach-Object {{
            [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', "Command: $_")
        }}
        return
    }}

    if ($commandElements.Count -eq 2 -and $wordToComplete -ne '') {{
        $subcommands | Where-Object {{ $_ -like "$wordToComplete*" }} | ForEach-Object {{
            [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', "Command: $_")
        }}
        return
    }}

    $subcommand = $commandElements[1].Extent.Text

    # 2. Dynamic Project name completion for project commands
    if ($subcommand -in @('start', 'stop', 'restart', 'logs', 'log', 'remove', 'rm', 'list', 'info', 'config')) {{
        $regPath = "{reg_path}"
        if (-not (Test-Path $regPath)) {{
            $regPath = "$env:LOCALAPPDATA\pyn\data\registered.json"
        }}
        if (Test-Path $regPath) {{
            try {{
                $content = Get-Content -Raw -Path $regPath -ErrorAction Stop
                $json = ConvertFrom-Json -InputObject $content -ErrorAction Stop
                if ($json) {{
                    $json.PSObject.Properties.Name | Where-Object {{ $_ -like "$wordToComplete*" }} | ForEach-Object {{
                        [System.Management.Automation.CompletionResult]::new($_, $_, 'ParameterValue', "Project: $_")
                    }}
                }}
            }} catch {{
                # Silent failure to guarantee zero errors during tab completion
            }}
        }}
        return
    }}

    # 3. Path completion for 'add' command
    if ($subcommand -eq 'add') {{
        Get-ChildItem -Path "$wordToComplete*" -ErrorAction SilentlyContinue | ForEach-Object {{
            [System.Management.Automation.CompletionResult]::new($_.Name, $_.Name, 'ProviderItem', $_.FullName)
        }}
        return
    }}
}}"#,
                subcommands = sc_array,
                reg_path = reg_path_display
            );
        }
        ShellType::Fish => {
            let sc_str = subcommands.join(" ");
            println!(
r#"function __pyn_projects
    set -l reg_files "{reg_path_forward}" "$HOME/.local/share/pyn/data/registered.json" "/var/lib/pyn/registered.json" "$LOCALAPPDATA/pyn/data/registered.json"
    for f in $reg_files
        if test -f "$f"
            cat "$f" 2>/dev/null | grep -o '"[^"]*":' | tr -d '":'
            return
        end
    end
end

complete -c pyn -e
complete -c pyn -f
complete -c pyn -n "__fish_use_subcommand" -a "{subcommands}" -d "PYN Command"
complete -c pyn -n "__fish_seen_subcommand_from start stop restart logs log remove rm list info config" -a "(__pyn_projects)" -d "Project"
complete -c pyn -n "__fish_seen_subcommand_from restart" -s f -l force -d "Force restart without connection draining"
complete -c pyn -n "__fish_seen_subcommand_from logs log" -s n -l lines -d "Number of lines"
complete -c pyn -n "__fish_seen_subcommand_from logs log" -s f -l follow -d "Follow live log stream"
"#,
                subcommands = sc_str,
                reg_path_forward = reg_path_forward
            );
        }
        ShellType::Bash => {
            let sc_str = subcommands.join(" ");
            println!(
r#"_pyn_completions() {{
    local cur prev subcmd
    cur="${{COMP_WORDS[COMP_CWORD]}}"
    prev="${{COMP_WORDS[COMP_CWORD-1]}}"
    subcmd="${{COMP_WORDS[1]}}"

    if [ "$COMP_CWORD" -eq 1 ]; then
        COMPREPLY=( $(compgen -W "{subcommands}" -- "$cur") )
        return 0
    fi

    case "$subcmd" in
        start|stop|restart|logs|log|remove|rm|list|info|config)
            local reg_files=("{reg_path_forward}" "$HOME/.local/share/pyn/data/registered.json" "/var/lib/pyn/registered.json" "$LOCALAPPDATA/pyn/data/registered.json")
            local projects=""
            for f in "${{reg_files[@]}}"; do
                if [ -f "$f" ]; then
                    projects=$(grep -o '"[^"]*":' "$f" 2>/dev/null | tr -d '":')
                    break
                fi
            done
            COMPREPLY=( $(compgen -W "$projects" -- "$cur") )
            return 0
            ;;
    esac
}}
complete -F _pyn_completions pyn
"#,
                subcommands = sc_str,
                reg_path_forward = reg_path_forward
            );
        }
        ShellType::Zsh => {
            let mut cmd_clone = Cli::command();
            generate(Shell::Zsh, &mut cmd_clone, name, &mut io::stdout());
        }
    }
}

fn save_and_register_project(
    proj_cfg: &ProjectConfig,
    host: &str,
    ipc_port: u16,
    token: Option<&str>,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    if !pyn_core::is_valid_project_name(&proj_cfg.name) {
        return Err(format!(
            "Invalid project name '{}': must be alphanumeric, underscores, or hyphens (1-100 chars, no path characters)",
            proj_cfg.name
        ).into());
    }
    let projects_dir = get_pyn_projects_dir();
    fs::create_dir_all(&projects_dir)?;
    let save_path = projects_dir.join(format!("{}.yaml", proj_cfg.name));
    let yaml_content = serde_yaml::to_string(proj_cfg)?;
    let reg = RegistryManager::new(None);
    // Remembered so a project the daemon rejects leaves no trace (it would come back at the next daemon start).
    let previous = PreviousRegistration {
        yaml: fs::read_to_string(&save_path).ok(),
        registered_path: reg.list().get(&proj_cfg.name).cloned(),
    };
    fs::write(&save_path, yaml_content)?;
    reg.register(&proj_cfg.name, &save_path)?;

    let body = serde_json::to_value(proj_cfg)?;
    if let Err(e) = ipc_call(host, ipc_port, "POST", "/add_project", token, Some(&body), 10) {
        eprintln!("{} Failed to add project '{}': {}", "[pyn] ERROR:".red().bold(), proj_cfg.name, e);
        if pyn_ipc::is_daemon_rejection(&e) {
            previous.restore(&reg, &proj_cfg.name, &save_path);
        } else {
            // Daemon unreachable: keep the saved project, the daemon loads it when it starts.
            eprintln!("{} The project was saved and will be loaded when the daemon starts.", "[pyn]".cyan().bold());
        }
        std::process::exit(1);
    }
    Ok(save_path)
}

/// A project's stored config and registry entry before `pyn add` changed them.
struct PreviousRegistration {
    yaml: Option<String>,
    registered_path: Option<PathBuf>,
}

impl PreviousRegistration {
    /// Puts the project file and registry entry back as they were. Failures are reported, not fatal:
    /// the daemon already rejected the project, and the caller exits with an error anyway.
    fn restore(&self, reg: &RegistryManager, name: &str, save_path: &Path) {
        let file_result = match &self.yaml {
            Some(yaml) => fs::write(save_path, yaml),
            None => fs::remove_file(save_path),
        };
        if let Err(e) = file_result {
            eprintln!("{} Could not roll back {:?}: {}", "[pyn] WARNING:".yellow().bold(), save_path, e);
        }
        let registry_result = match &self.registered_path {
            Some(path) => reg.register(name, path),
            None => reg.unregister(name).map(|_| ()),
        };
        if let Err(e) = registry_result {
            eprintln!("{} Could not roll back the registration of '{}': {}", "[pyn] WARNING:".yellow().bold(), name, e);
        }
    }
}

fn resolve_project_name(project: Option<String>, cmd_hint: &str) -> String {
    project.or_else(detect_current_project_name).unwrap_or_else(|| {
        eprintln!(
            "{} Please specify a project name, e.g. 'pyn {} my-app'",
            "[pyn] ERROR:".red().bold(),
            cmd_hint
        );
        std::process::exit(1);
    })
}

fn fetch_all_project_names(host: &str, port: u16, token: Option<&str>) -> Vec<String> {
    match ipc_call(host, port, "GET", "/status", token, None, 5) {
        Ok(res) => {
            let mut names: Vec<String> = res
                .get("projects")
                .and_then(|p| p.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|p| p["name"].as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names
        }
        Err(e) => {
            eprintln!("{} {}", "[pyn] ERROR:".red().bold(), e);
            std::process::exit(1);
        }
    }
}

async fn start_by_name(name: &str, host: &str, port: u16, token: Option<&str>) -> Result<(), Box<dyn std::error::Error>> {
    println!("{}", format!("{} Starting project '{}'...", "●".red().bold(), name).cyan());
    let timeout = lifecycle_timeout(name, host, port, token);
    match ipc_call(host, port, "POST", "/start", token, Some(&json!({"project": name})), timeout) {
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

fn stop_by_name(name: &str, host: &str, port: u16, token: Option<&str>) {
    println!("{}", format!("{} Stopping project '{}'...", "●".red().bold(), name).yellow());
    let timeout = lifecycle_timeout(name, host, port, token);
    match ipc_call(host, port, "POST", "/stop", token, Some(&json!({"project": name})), timeout) {
        Ok(_) => println!("{} Stopped project '{}'", "✓".green().bold(), name),
        Err(e) => {
            eprintln!("{} {}", "[pyn] ERROR:".red().bold(), e);
            std::process::exit(1);
        }
    }
}

fn restart_by_name(
    name: &str,
    force: bool,
    image: Option<&str>,
    host: &str,
    port: u16,
    token: Option<&str>,
) {
    let msg = if force {
        format!("{} Force restarting project '{}'...", "●".red().bold(), name)
    } else {
        format!("{} Hot-swapping project '{}' (zero-downtime)...", "●".red().bold(), name)
    };
    println!("{}", msg.cyan().bold());

    let mut body_map = serde_json::Map::new();
    body_map.insert("project".to_string(), json!(name));
    body_map.insert("force".to_string(), json!(force));
    if let Some(img) = image {
        body_map.insert("image".to_string(), json!(img));
    }
    let body = serde_json::Value::Object(body_map);

    let timeout = lifecycle_timeout(name, host, port, token);
    match ipc_call(host, port, "POST", "/restart", token, Some(&body), timeout) {
        Ok(_) => println!("{} Project '{}' restarted successfully", "✓".green().bold(), name.bold()),
        Err(e) => {
            eprintln!("{} {}", "[pyn] DEPLOYMENT FAILED:".red().bold(), e);
            std::process::exit(1);
        }
    }
}

fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.contains("SECRET")
        || upper.contains("TOKEN")
        || upper.contains("PASSWORD")
        || upper.contains("PASS")
        || upper.contains("KEY")
        || upper.contains("AUTH")
}

fn mask_env_value(key: &str, val: &str) -> String {
    if is_sensitive_env_key(key) {
        "********".to_string()
    } else {
        val.to_string()
    }
}

fn print_project_info(info: &ProjectInfoDto) {
    let status_colored = if info.status == "RUNNING" {
        info.status.green().bold()
    } else {
        info.status.dimmed()
    };

    println!(
        "\n{} Project Info: {}  [{}]",
        "●".red().bold(),
        info.name.bold(),
        status_colored
    );
    println!("{}", "─".repeat(72).dimmed());

    println!("  {:<22} {}", "Runtime:", info.runtime.cyan());
    println!(
        "  {:<22} {}",
        "Config File:",
        info.config_path.as_deref().unwrap_or("—").dimmed()
    );
    println!("  {:<22} {}", "Working Directory:", info.config.cwd);
    println!(
        "  {:<22} {}",
        "Command:",
        info.config.cmd.as_deref().unwrap_or("—")
    );
    if let Some(ref img) = info.config.image {
        println!("  {:<22} {}", "Docker Image:", img.cyan());
    }
    println!(
        "  {:<22} {}",
        "Public Port:",
        info.config.port.map(|p| format!(":{}", p)).unwrap_or_else(|| "—".to_string()).cyan()
    );
    println!(
        "  {:<22} {}",
        "Internal Port:",
        info.internal_port.map(|p| format!(":{}", p)).unwrap_or_else(|| "—".to_string()).blue()
    );
    if let Some(cp) = info.config.container_port {
        println!("  {:<22} :{}", "Container Port:", cp);
    }
    if let Some(pid) = info.pid {
        println!("  {:<22} {}", "PID:", pid);
    }
    if let Some(ref cid) = info.container_id {
        println!("  {:<22} {}", "Container ID:", cid);
    }
    println!(
        "  {:<22} {}",
        "Uptime:",
        info.uptime_secs.map(|s| format!("{}s", s)).unwrap_or_else(|| "—".to_string())
    );
    println!(
        "  {:<22} {}",
        "Memory Usage:",
        info.memory_mb.map(|m| format!("{:.1} MB", m)).unwrap_or_else(|| "—".to_string())
    );
    if let Some(ref alert) = info.memory_alert {
        println!("  {:<22} {}", "Memory Alert:", alert.yellow().bold());
    }
    println!("  {:<22} {}", "Restart Count:", info.restart_count);
    println!(
        "  {:<22} {:?} {} ({}, latency: {})",
        "Health Check:",
        info.config.health_check_type,
        info.config.health_check,
        info.health_status,
        info.health_latency_ms.map(|l| format!("{:.1}ms", l)).unwrap_or_else(|| "—".to_string())
    );
    println!(
        "  {:<22} graceful={}, crash_restart={}, max_restarts={:?}, startup={}s, drain={}s",
        "Lifecycle:",
        info.config.graceful_restart,
        info.config.restart_on_crash,
        info.config.max_restarts,
        info.config.startup_timeout,
        info.config.drain_timeout
    );
    match info.config.max_memory_mb {
        Some(max) => println!(
            "  {:<22} max={:.0} MB (warn={:.0}%, restart={:.0}%, kill={:.0}%)",
            "Memory Limits:",
            max,
            info.config.warning_threshold * 100.0,
            info.config.restart_threshold * 100.0,
            info.config.kill_threshold * 100.0
        ),
        None => println!(
            "  {:<22} not set (warn-only: high share of RAM, steady growth; set max_memory_mb to restart/kill)",
            "Memory Limits:"
        ),
    }
    if let Some(ref pre) = info.config.pre_start {
        println!("  {:<22} {}", "Pre-Start Hook:", pre);
    }
    if let Some(ref post) = info.config.post_start {
        println!("  {:<22} {}", "Post-Start Hook:", post);
    }
    println!(
        "  {:<22} {} (max={}MB, backups={})",
        "Log File:",
        info.config.log_file.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "—".to_string()),
        info.config.max_log_mb,
        info.config.log_backups
    );
    if let Some(ref ef) = info.config.env_file {
        println!("  {:<22} {}", "Env File:", ef.display());
    }
    if info.config.env.is_empty() {
        println!("  {:<22} (none)", "Environment:");
    } else {
        println!("  Environment:");
        let mut keys: Vec<_> = info.config.env.keys().collect();
        keys.sort();
        for k in keys {
            let masked = mask_env_value(k, &info.config.env[k]);
            println!("    {} = {}", k.cyan(), masked);
        }
    }
    println!();
}

fn open_path_in_editor(path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if let Ok(editor) = env::var("VISUAL").or_else(|_| env::var("EDITOR")) {
        if !editor.trim().is_empty() {
            let mut parts = editor.split_whitespace();
            if let Some(bin) = parts.next() {
                let mut cmd = StdCommand::new(bin);
                for arg in parts {
                    cmd.arg(arg);
                }
                cmd.arg(path);
                cmd.status()?;
                return Ok(());
            }
        }
    }

    #[cfg(windows)]
    {
        if path.is_dir() {
            StdCommand::new("explorer").arg(path).spawn()?;
        } else {
            StdCommand::new("notepad").arg(path).spawn()?;
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let fallback = if path.is_dir() {
            #[cfg(target_os = "macos")]
            { "open" }
            #[cfg(not(target_os = "macos"))]
            { "xdg-open" }
        } else {
            "vi"
        };
        StdCommand::new(fallback).arg(path).status()?;
        Ok(())
    }
}

fn detect_current_project_name() -> Option<String> {
    if let Ok(cwd) = env::current_dir() {
        let canon_cwd = fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
        let reg = RegistryManager::new(None);
        for (name, path) in reg.list() {
            if let Ok(cfg) = load_single_project_file(&path) {
                let cfg_cwd = fs::canonicalize(&cfg.cwd).unwrap_or_else(|_| PathBuf::from(&cfg.cwd));
                if cfg_cwd == canon_cwd {
                    return Some(name);
                }
            }
        }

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

/// Log file of a project: its configured `log_file` (asked from the daemon if it is running),
/// otherwise the default location.
fn resolve_log_file(project: &str) -> PathBuf {
    let cfg = PynConfig::load_from_file(get_default_config_path()).unwrap_or_default();
    let token = get_or_create_auth_token().ok();
    if let Ok(info) = ipc_call(&cfg.ipc_host, cfg.ipc_port, "POST", "/info", token.as_deref(), Some(&json!({"project": project})), 2) {
        if let Some(path) = info["config"]["log_file"].as_str() {
            return PathBuf::from(path);
        }
    }
    pyn_core::get_project_log_path(project)
}

/// Prints new lines as they are written; follows the file across rotation and truncation.
async fn follow_log(path: &Path) {
    use tokio::io::{AsyncBufReadExt, AsyncSeekExt, BufReader, SeekFrom};

    let open_at_end = |path: PathBuf| async move {
        let mut file = tokio::fs::File::open(&path).await.ok()?;
        let pos = file.seek(SeekFrom::End(0)).await.ok()?;
        Some((BufReader::new(file), pos))
    };
    let Some((mut reader, mut pos)) = open_at_end(path.to_path_buf()).await else {
        eprintln!("Error opening log file {:?}", path);
        return;
    };

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line).await {
            Ok(0) => {
                tokio::time::sleep(Duration::from_millis(300)).await;
                // Rotated (new, smaller file) or truncated: start reading the new file from the top.
                let current_len = tokio::fs::metadata(path).await.map(|m| m.len()).unwrap_or(0);
                if current_len < pos {
                    match tokio::fs::File::open(path).await {
                        Ok(file) => {
                            reader = BufReader::new(file);
                            pos = 0;
                        }
                        Err(_) => continue,
                    }
                }
            }
            Ok(n) => {
                pos += n as u64;
                print!("{}", line);
            }
            Err(e) => {
                eprintln!("Error reading log: {}", e);
                break;
            }
        }
    }
}

/// Seconds a start/restart/stop may take on the daemon side, from the project's own settings
/// (hooks + startup + drain + stop), so the CLI never reports a failure while the daemon is still working.
fn lifecycle_timeout(name: &str, host: &str, port: u16, token: Option<&str>) -> u64 {
    match ipc_call(host, port, "POST", "/info", token, Some(&json!({"project": name})), 5) {
        Ok(info) => {
            let cfg = &info["config"];
            let secs = |key: &str, default: u64| cfg[key].as_u64().unwrap_or(default);
            let hooks = if cfg["pre_start"].is_string() { secs("hook_timeout", 600) } else { 0 };
            hooks + secs("startup_timeout", 120) + secs("drain_timeout", 30) + secs("stop_timeout", 10) + 30
        }
        Err(_) => 900,
    }
}

/// Daemon on demand: if nothing listens on the IPC port, start `pyn daemon` fully detached.
/// A daemon that is busy (but listening) is never duplicated.
async fn ensure_daemon_running() -> Result<(String, u16, Option<String>), Box<dyn std::error::Error>> {
    let cfg = PynConfig::load_from_file(get_default_config_path()).unwrap_or_default();
    let token = match get_or_create_auth_token() {
        Ok(token) => Some(token),
        Err(e) => {
            eprintln!("{} {}", "[pyn] ERROR:".red().bold(), e);
            std::process::exit(1);
        }
    };

    let addr = format!("{}:{}", cfg.ipc_host, cfg.ipc_port);
    let listening = || {
        addr.parse()
            .ok()
            .is_some_and(|a| std::net::TcpStream::connect_timeout(&a, Duration::from_millis(500)).is_ok())
    };
    if listening() {
        return Ok((cfg.ipc_host, cfg.ipc_port, token));
    }

    let mut cmd = StdCommand::new(env::current_exe()?);
    cmd.arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group: Ctrl-C or closing this terminal does not reach the daemon.
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    if let Err(e) = cmd.spawn() {
        eprintln!("{} Could not start the PYN daemon: {}", "[pyn] ERROR:".red().bold(), e);
        std::process::exit(1);
    }

    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if listening() {
            return Ok((cfg.ipc_host, cfg.ipc_port, token));
        }
    }
    eprintln!(
        "{} The PYN daemon did not start. See {:?}",
        "[pyn] WARNING:".yellow().bold(),
        pyn_core::get_default_log_dir()
    );
    Ok((cfg.ipc_host, cfg.ipc_port, token))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_hook_is_detected_and_quotes_the_path() {
        let hook = powershell_completion_hook(r"C:\pyn's tools\pyn.exe");
        assert!(hook.contains(r"Test-Path 'C:\pyn''s tools\pyn.exe'"), "single quotes doubled for PowerShell: {}", hook);
        assert!(profile_has_completion_hook(&hook), "a profile with the hook is not changed again");
        assert!(!profile_has_completion_hook("Set-Alias ll Get-ChildItem\n"));
    }

    #[cfg(windows)]
    #[test]
    fn powershell_reports_a_profile_path() {
        let paths = powershell_profile_paths();
        assert!(!paths.is_empty());
        assert!(paths.iter().all(|p| p.extension().is_some_and(|e| e == "ps1")), "{:?}", paths);
    }

    #[test]
    fn test_mask_env_value_masks_sensitive_keys() {
        assert_eq!(mask_env_value("JWT_SECRET", "mysecret"), "********");
        assert_eq!(mask_env_value("API_TOKEN", "tok123"), "********");
        assert_eq!(mask_env_value("DB_PASSWORD", "pw"), "********");
        assert_eq!(mask_env_value("SMTP_PASS", "pw"), "********");
        assert_eq!(mask_env_value("AWS_ACCESS_KEY", "ak"), "********");
        assert_eq!(mask_env_value("OAUTH_HEADER", "hdr"), "********");
        assert_eq!(mask_env_value("PORT", "8000"), "8000");
        assert_eq!(mask_env_value("NODE_ENV", "production"), "production");
    }

    #[test]
    fn test_cli_parses_unified_commands() {
        assert!(Cli::try_parse_from(["pyn", "add", "--port", "8000"]).is_ok());
        assert!(Cli::try_parse_from(["pyn", "add", "nginx:alpine", "--docker", "--port", "8080"]).is_ok());
        assert!(Cli::try_parse_from(["pyn", "start", "--all"]).is_ok());
        assert!(Cli::try_parse_from(["pyn", "stop", "--all"]).is_ok());
        assert!(Cli::try_parse_from(["pyn", "restart", "--all"]).is_ok());
        assert!(Cli::try_parse_from(["pyn", "info"]).is_ok());
        assert!(Cli::try_parse_from(["pyn", "info", "my-api"]).is_ok());
        assert!(Cli::try_parse_from(["pyn", "config", "--edit"]).is_ok());
        assert!(Cli::try_parse_from(["pyn", "deploy", "nginx"]).is_err());
    }
}
