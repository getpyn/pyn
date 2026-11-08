use std::collections::HashSet;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::debug;

#[derive(Debug, Clone)]
pub struct PortAllocator {
    start_port: u16,
    end_port: u16,
    exclude_ports: Arc<Mutex<HashSet<u16>>>,
    allocated_ports: Arc<Mutex<HashSet<u16>>>,
}

impl PortAllocator {
    pub fn new(start_port: u16, end_port: u16, exclude_ports: HashSet<u16>) -> Self {
        Self {
            start_port,
            end_port,
            exclude_ports: Arc::new(Mutex::new(exclude_ports)),
            allocated_ports: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn is_port_free(port: u16) -> bool {
        // Test IPv4
        let addr_v4 = format!("127.0.0.1:{}", port);
        if let Ok(listener) = TcpListener::bind(&addr_v4) {
            drop(listener);
        } else {
            return false;
        }

        // Test IPv6 if available
        let addr_v6 = format!("[::1]:{}", port);
        if let Ok(listener) = TcpListener::bind(&addr_v6) {
            drop(listener);
            true
        } else {
            // Some systems don't have IPv6 loopback; if IPv4 bound successfully, treat as free
            true
        }
    }

    pub fn allocate(&self) -> Option<u16> {
        let exclude = self.exclude_ports.lock().unwrap();
        let mut allocated = self.allocated_ports.lock().unwrap();

        for port in self.start_port..=self.end_port {
            if !exclude.contains(&port) && !allocated.contains(&port) {
                if Self::is_port_free(port) {
                    allocated.insert(port);
                    debug!("Allocated internal port: {}", port);
                    return Some(port);
                }
            }
        }
        None
    }

    pub fn release(&self, port: u16) {
        let allocated = Arc::clone(&self.allocated_ports);
        // Delay release by 3 seconds to avoid TIME_WAIT socket binding clashes
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let mut set = allocated.lock().unwrap();
            set.remove(&port);
            debug!("Released internal port: {}", port);
        });
    }
}
