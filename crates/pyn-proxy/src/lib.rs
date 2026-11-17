use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Mutex, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

pub struct ProjectProxy {
    public_port: u16,
    port_tx: watch::Sender<Option<u16>>,
    cancel_token: CancellationToken,
}

impl ProjectProxy {
    pub async fn start(public_port: u16, initial_internal_port: Option<u16>) -> Result<Self, std::io::Error> {
        let addr: SocketAddr = format!("0.0.0.0:{}", public_port)
            .parse()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let listener = TcpListener::bind(addr).await?;
        info!("Proxy listening on public port {}", public_port);

        let (port_tx, port_rx) = watch::channel(initial_internal_port);
        let cancel_token = CancellationToken::new();
        let loop_cancel = cancel_token.clone();
        let connection_limit = Arc::new(Semaphore::new(8192));

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = loop_cancel.cancelled() => {
                        debug!("Proxy loop cancelled on public port {}", public_port);
                        break;
                    }
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((client_stream, client_addr)) => {
                                let current_target = *port_rx.borrow();
                                if let Some(target_port) = current_target {
                                    let permit = match connection_limit.clone().try_acquire_owned() {
                                        Ok(p) => p,
                                        Err(_) => {
                                            warn!("Proxy on port {} reached concurrency limit (8192), dropping incoming connection", public_port);
                                            drop(client_stream);
                                            continue;
                                        }
                                    };
                                    tokio::spawn(async move {
                                        let _permit = permit;
                                        if let Err(e) = handle_connection(client_stream, target_port).await {
                                            debug!("Proxy connection error (client {} -> :{}): {}", client_addr, target_port, e);
                                        }
                                    });
                                } else {
                                    debug!("Incoming connection on port {} rejected: no active target backend", public_port);
                                    drop(client_stream);
                                }
                            }
                            Err(e) => {
                                error!("Accept error on proxy public port {}: {}", public_port, e);
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            public_port,
            port_tx,
            cancel_token,
        })
    }

    /// Atomically swaps the active internal backend port.
    /// All new incoming connections will route to `new_target_port`.
    /// Existing connections continue uninterrupted.
    pub fn swap_target(&self, new_target_port: Option<u16>) {
        info!(
            "Atomic proxy swap on public port {}: target is now {:?}",
            self.public_port, new_target_port
        );
        let _ = self.port_tx.send(new_target_port);
    }

    pub fn stop(&self) {
        self.cancel_token.cancel();
    }
}

async fn handle_connection(mut client_stream: TcpStream, target_port: u16) -> std::io::Result<()> {
    let target_addr: SocketAddr = format!("127.0.0.1:{}", target_port)
        .parse()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let mut server_stream = TcpStream::connect(target_addr).await?;

    // Bidirectional copy with correct TCP half-close propagation
    let _ = tokio::io::copy_bidirectional(&mut client_stream, &mut server_stream).await;
    Ok(())
}

#[derive(Default)]
pub struct ProxyManager {
    proxies: Arc<Mutex<HashMap<String, ProjectProxy>>>,
}

impl ProxyManager {
    pub fn new() -> Self {
        Self {
            proxies: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn ensure_proxy(&self, project_name: &str, public_port: u16, internal_port: Option<u16>) -> Result<(), std::io::Error> {
        let mut map = self.proxies.lock().await;
        if let Some(proxy) = map.get(project_name) {
            proxy.swap_target(internal_port);
        } else {
            let proxy = ProjectProxy::start(public_port, internal_port).await?;
            map.insert(project_name.to_string(), proxy);
        }
        Ok(())
    }

    pub async fn swap_target(&self, project_name: &str, new_internal_port: Option<u16>) {
        let map = self.proxies.lock().await;
        if let Some(proxy) = map.get(project_name) {
            proxy.swap_target(new_internal_port);
        }
    }

    pub async fn remove_proxy(&self, project_name: &str) {
        let mut map = self.proxies.lock().await;
        if let Some(proxy) = map.remove(project_name) {
            proxy.stop();
        }
    }
}
