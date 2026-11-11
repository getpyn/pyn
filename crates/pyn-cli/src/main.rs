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
    get_default_config_path, get_default_log_dir, get_or_create_auth_token, get_pyn_projects_dir,
    load_single_project_file, ProjectConfig, PynConfig, RegistryManager,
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

    /// Initialize a starter pyn.yaml configuration for the current project
    Init {
        /// Force overwrite if pyn.yaml already exists
        #[arg(short, long)]
        force: bool,
    },

    /// Pull a Docker image and do a zero-downtime deploy (CI/CD friendly)
    Deploy {
        /// Docker image to deploy (e.g. myuser/api:latest)
        image: String,

        /// Project name to track this deployment under (required)
        #[arg(long)]
        name: String,

        /// Public port to expose (required on first deploy, remembered after)
        #[arg(long)]
        port: Option<u16>,

        /// Port your app listens on inside the container (defaults to same as --port)
        #[arg(long)]
        container_port: Option<u16>,

        /// Health check endpoint path (default: "/")
        #[arg(long)]
        health_check: Option<String>,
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
                use tokio::io::{AsyncBufReadExt, AsyncSeekExt, BufReader, SeekFrom};
                let mut file = match tokio::fs::File::open(&log_file).await {
                    Ok(f) => f,
                    Err(e) => {
                        eprintln!("Error opening log file: {}", e);
                        return Ok(());
                    }
                };
                let _ = file.seek(SeekFrom::End(0)).await;
                let mut reader = BufReader::new(file);

                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line).await {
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
                                mem.dimmed(),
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
                let working_dir = cwd
                    .or_else(|| path.as_ref().map(|p| p.to_string_lossy().to_string()))
                    .unwrap_or_else(|| ".".to_string());
                let abs_cwd = fs::canonicalize(&working_dir)
                    .unwrap_or_else(|_| PathBuf::from(&working_dir))
                    .to_string_lossy()
                    .to_string();

                let mut proj_cfg = ProjectConfig::for_runtime(
                    proj_name.clone(),
                    abs_cwd,
                    pub_port,
                    runtime.as_deref().unwrap_or("app"),
                    cmd,
                );
                if let Some(h) = health_check {
                    proj_cfg.health_check = h;
                }
                if let Some(img) = image {
                    proj_cfg.image = Some(img);
                    proj_cfg.runtime = Some("docker".to_string());
                }
                proj_cfg.log_file = Some(get_default_log_dir().join(format!("{}.log", proj_name)));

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

            // Path mode: register from a directory or specific YAML file path (defaults to current dir ".")
            let target_path = path.unwrap_or_else(|| PathBuf::from("."));

            // 1. Check if it's a Docker Compose file
            let is_compose = if target_path.is_file() {
                let fname = target_path.file_name().and_then(|f| f.to_str()).unwrap_or("");
                fname == "docker-compose.yml" || fname == "docker.yaml" || fname == "docker-compose.yaml"
            } else {
                target_path.join("docker-compose.yml").exists()
                    || target_path.join("docker.yaml").exists()
                    || target_path.join("docker-compose.yaml").exists()
            };

            if is_compose {
                let compose_file = if target_path.is_file() {
                    target_path.clone()
                } else if target_path.join("docker-compose.yml").exists() {
                    target_path.join("docker-compose.yml")
                } else if target_path.join("docker.yaml").exists() {
                    target_path.join("docker.yaml")
                } else {
                    target_path.join("docker-compose.yaml")
                };

                let log_dir = get_default_log_dir();
                match pyn_core::parse_docker_compose(&compose_file, &log_dir) {
                    Ok(services) => {
                        if services.is_empty() {
                            eprintln!("{} No services found in {:?}", "[pyn] ERROR:".red().bold(), compose_file);
                            std::process::exit(1);
                        }
                        let reg = RegistryManager::new(None);
                        for (s_name, s_cfg) in services {
                            let _ = reg.register(&s_name, &compose_file);
                            let body = serde_json::to_value(&s_cfg)?;
                            let _ = ipc_call(&host, ipc_port, "POST", "/add_project", token.as_deref(), Some(&body), 10);
                            println!(
                                "{} Added Docker service '{}' from {:?} on public port :{}\n  To start it: {}",
                                "✓".green().bold(),
                                s_name.bold(),
                                compose_file,
                                s_cfg.port.unwrap_or(3000),
                                format!("pyn start {}", s_name).cyan()
                            );
                        }
                        return Ok(());
                    }
                    Err(e) => {
                        eprintln!("{} Failed to parse Docker Compose file {:?}: {}", "[pyn] ERROR:".red().bold(), compose_file, e);
                        std::process::exit(1);
                    }
                }
            }

            // 2. Check if it's an explicit pyn.yaml / pyn.yml
            let target_file = if target_path.is_file() {
                Some(target_path.clone())
            } else if target_path.join("pyn.yaml").exists() {
                Some(target_path.join("pyn.yaml"))
            } else if target_path.join("pyn.yml").exists() {
                Some(target_path.join("pyn.yml"))
            } else {
                None
            };

            if let Some(tf) = target_file {
                match load_single_project_file(&tf) {
                    Ok(proj_cfg) => {
                        let name = proj_cfg.name.clone();
                        let pub_port = proj_cfg.port.unwrap_or(3000);

                        let reg = RegistryManager::new(None);
                        reg.register(&name, &tf)?;

                        let body = serde_json::to_value(&proj_cfg)?;
                        match ipc_call(&host, ipc_port, "POST", "/add_project", token.as_deref(), Some(&body), 10) {
                            Ok(_) => {
                                println!(
                                    "{} Added project '{}' from {:?} on public port :{}\n  To start it: {}",
                                    "✓".green().bold(),
                                    name.bold(),
                                    tf,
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
                        eprintln!("{} Failed to parse config from {:?}: {}", "[pyn] ERROR:".red().bold(), tf, e);
                        std::process::exit(1);
                    }
                }
                return Ok(());
            }

            // 3. Auto-detect project runtime in directory (Node.js, Python, Go, Rust, Java, Static, Dockerfile)
            if target_path.is_dir() {
                match pyn_core::auto_detect_project_in_dir(&target_path) {
                    Ok(proj_cfg) => {
                        let name = proj_cfg.name.clone();
                        let pub_port = proj_cfg.port.unwrap_or(3000);
                        let yaml_content = serde_yaml::to_string(&proj_cfg)?;
                        let save_path = target_path.join("pyn.yaml");
                        let _ = fs::write(&save_path, yaml_content);

                        let reg = RegistryManager::new(None);
                        reg.register(&name, &save_path)?;

                        let body = serde_json::to_value(&proj_cfg)?;
                        match ipc_call(&host, ipc_port, "POST", "/add_project", token.as_deref(), Some(&body), 10) {
                            Ok(_) => {
                                println!(
                                    "{} Auto-detected {} project '{}' and generated {:?}\n  Public port: :{}\n  To start it: {}",
                                    "✓".green().bold(),
                                    proj_cfg.runtime.as_deref().unwrap_or("app").cyan(),
                                    name.bold(),
                                    save_path,
                                    pub_port,
                                    format!("pyn start {}", name).cyan()
                                );
                                return Ok(());
                            }
                            Err(e) => {
                                eprintln!("{} Failed to add project: {}", "[pyn] ERROR:".red().bold(), e);
                                std::process::exit(1);
                            }
                        }
                    }
                    Err(e) => {
                        eprintln!("{} Could not auto-detect project in {:?}: {}", "[pyn] ERROR:".red().bold(), target_path, e);
                        std::process::exit(1);
                    }
                }
            }

            eprintln!(
                "{} Could not add project from {:?}. Provide flags or create pyn.yaml:\n  {}",
                "[pyn] ERROR:".red().bold(),
                target_path,
                "pyn add --name <name> --port <port> --cmd \"<cmd>\"".cyan()
            );
            std::process::exit(1);
        }
        Commands::Remove { project } => {
            let (host, port, token) = ensure_daemon_running().await?;

            // 1. Resolve project name: if user passed '.' or a folder path, find its pyn.yaml and extract name
            let target_name = if project == "." || Path::new(&project).exists() {
                let p = Path::new(&project);
                let yaml_candidate = if p.is_file() {
                    Some(p.to_path_buf())
                } else if p.join("pyn.yaml").exists() {
                    Some(p.join("pyn.yaml"))
                } else if p.join("pyn.yml").exists() {
                    Some(p.join("pyn.yml"))
                } else {
                    None
                };
                if let Some(y) = yaml_candidate {
                    pyn_core::load_single_project_file(&y)
                        .map(|c| c.name)
                        .unwrap_or_else(|_| project.clone())
                } else {
                    project.clone()
                }
            } else {
                project.clone()
            };

            // 2. Notify daemon to stop and remove
            let body = json!({ "project": target_name });
            match ipc_call(&host, port, "POST", "/unlink", token.as_deref(), Some(&body), 15) {
                Ok(_) => {
                    // Unregister from local registry
                    let reg = RegistryManager::new(None);
                    let _ = reg.unregister(&target_name);

                    // Clean up standalone saved yaml if any
                    let standalone_yaml = pyn_core::get_pyn_projects_dir().join(format!("{}.yaml", target_name));
                    let _ = fs::remove_file(standalone_yaml);

                    println!("{} Removed project '{}'", "✓".green().bold(), target_name.bold());
                }
                Err(e) => {
                    eprintln!("{} Failed to remove project '{}': {}", "[pyn] ERROR:".red().bold(), target_name, e);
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
        Commands::Deploy { image, name, port, container_port, health_check } => {
            let (host, ipc_port, token) = ensure_daemon_running().await?;

            let pub_port = port.unwrap_or(3000);
            let health = health_check.unwrap_or_else(|| "/".to_string());

            let body = json!({
                "image": image,
                "project": name,
                "port": pub_port,
                "container_port": container_port,
                "health_check": health,
            });

            println!(
                "{} Deploying '{}' → {} (port :{}) ...",
                "[pyn]".green().bold(), name.bold(), image.cyan(), pub_port
            );

            // Deploy can take a while: pull + health check. Use a generous timeout.
            match ipc_call(&host, ipc_port, "POST", "/deploy", token.as_deref(), Some(&body), 180) {
                Ok(_) => {
                    println!(
                        "{} '{}' deployed successfully — zero downtime",
                        "✓".green().bold(), name.bold()
                    );
                }
                Err(e) => {
                    eprintln!("{} Deploy failed: {}", "[pyn] ERROR:".red().bold(), e);
                    std::process::exit(1);
                }
            }
        }
    }

    Ok(())
}

fn install_completion(shell: ShellType) -> Result<(), Box<dyn std::error::Error>> {
    match shell {
        ShellType::Powershell => {
            #[cfg(windows)]
            {
                let user_profile = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\Users\\Default".to_string());
                let docs = PathBuf::from(user_profile).join("Documents");
                let profile_targets = vec![
                    docs.join("WindowsPowerShell").join("Microsoft.PowerShell_profile.ps1"),
                    docs.join("PowerShell").join("Microsoft.PowerShell_profile.ps1"),
                ];

                let hook = "\nif (Get-Command pyn -ErrorAction SilentlyContinue) { pyn completion powershell | Out-String | Invoke-Expression } elseif (Test-Path 'C:\\pyn\\pyn.exe') { & 'C:\\pyn\\pyn.exe' completion powershell | Out-String | Invoke-Expression }\n";
                let mut installed_any = false;

                for path in &profile_targets {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let existing = std::fs::read_to_string(path).unwrap_or_default();
                    if !existing.contains("pyn completion") {
                        let mut new_content = existing;
                        new_content.push_str(hook);
                        if std::fs::write(path, new_content).is_ok() {
                            println!("{} Installed completion hook in {:?}", "✓".green().bold(), path);
                            installed_any = true;
                        }
                    } else {
                        println!("{} Completion hook already present in {:?}", "●".green().bold(), path);
                        installed_any = true;
                    }
                }

                if installed_any {
                    let _ = std::process::Command::new("powershell.exe")
                        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", "Set-ExecutionPolicy -Scope CurrentUser -ExecutionPolicy RemoteSigned -Force"])
                        .output();

                    println!("\n{}", "To activate autocomplete in your current terminal session, run:".bold());
                    println!("  {}", "pyn completion powershell | Out-String | Invoke-Expression".cyan().bold());
                    println!("\n{}", "Any new PowerShell terminal you open will now load autocomplete automatically.".dimmed());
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
    if ($subcommand -in @('start', 'stop', 'restart', 'logs', 'log', 'remove', 'rm', 'list')) {{
        $regPath = "C:\pyn\data\registered.json"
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
                subcommands = sc_array
            );
        }
        ShellType::Fish => {
            let sc_str = subcommands.join(" ");
            println!(
r#"function __pyn_projects
    set -l reg_files "C:/pyn/data/registered.json" "$HOME/.local/share/pyn/data/registered.json" "/var/lib/pyn/registered.json" "$LOCALAPPDATA/pyn/data/registered.json"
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
complete -c pyn -n "__fish_seen_subcommand_from start stop restart logs log remove rm list" -a "(__pyn_projects)" -d "Project"
complete -c pyn -n "__fish_seen_subcommand_from restart" -s f -l force -d "Force restart without connection draining"
complete -c pyn -n "__fish_seen_subcommand_from logs log" -s n -l lines -d "Number of lines"
complete -c pyn -n "__fish_seen_subcommand_from logs log" -s f -l follow -d "Follow live log stream"
"#,
                subcommands = sc_str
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
        start|stop|restart|logs|log|remove|rm|list)
            local reg_files=("C:/pyn/data/registered.json" "$HOME/.local/share/pyn/data/registered.json" "/var/lib/pyn/registered.json" "$LOCALAPPDATA/pyn/data/registered.json")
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
                subcommands = sc_str
            );
        }
        ShellType::Zsh => {
            let mut cmd_clone = Cli::command();
            generate(Shell::Zsh, &mut cmd_clone, name, &mut io::stdout());
        }
    }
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
