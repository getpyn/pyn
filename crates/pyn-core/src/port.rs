use std::collections::{HashMap, HashSet};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::debug;

/// A released port is not handed out again for this long (old sockets may still be in TIME_WAIT).
const RELEASE_COOLDOWN: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct Inner {
    start_port: u16,
    end_port: u16,
    exclude: HashSet<u16>,
    in_use: HashSet<u16>,
    cooling: HashMap<u16, Instant>,
}

/// Hands out internal loopback ports. A port is owned by its `PortLease` and returns to the pool
/// when the lease is dropped, so no code path can leak a port.
#[derive(Debug, Clone)]
pub struct PortAllocator {
    inner: Arc<Mutex<Inner>>,
}

/// Exclusive use of one internal port. Keep it alive for as long as a process may listen on the port
/// (i.e. until that process has exited), then drop it.
#[derive(Debug)]
pub struct PortLease {
    port: u16,
    allocator: PortAllocator,
}

impl PortLease {
    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for PortLease {
    fn drop(&mut self) {
        self.allocator.release(self.port);
    }
}

impl PortAllocator {
    pub fn new(start_port: u16, end_port: u16, exclude_ports: HashSet<u16>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                start_port,
                end_port,
                exclude: exclude_ports,
                in_use: HashSet::new(),
                cooling: HashMap::new(),
            })),
        }
    }

    pub fn is_port_free(port: u16) -> bool {
        // Probe 0.0.0.0 as well: on Windows a 127.0.0.1 bind succeeds even when another process
        // listens on 0.0.0.0 with the same port.
        ["127.0.0.1", "0.0.0.0"]
            .iter()
            .all(|host| TcpListener::bind((*host, port)).is_ok())
    }

    /// Never use this port (e.g. a project's public port added after startup).
    pub fn exclude(&self, port: u16) {
        self.lock().exclude.insert(port);
    }

    pub fn allocate(&self) -> Option<PortLease> {
        let mut inner = self.lock();
        let now = Instant::now();
        inner.cooling.retain(|_, until| *until > now);
        for port in inner.start_port..=inner.end_port {
            if inner.exclude.contains(&port) || inner.in_use.contains(&port) || inner.cooling.contains_key(&port) {
                continue;
            }
            if Self::is_port_free(port) {
                inner.in_use.insert(port);
                debug!("Allocated internal port: {}", port);
                return Some(PortLease { port, allocator: self.clone() });
            }
        }
        None
    }

    fn release(&self, port: u16) {
        let mut inner = self.lock();
        if inner.in_use.remove(&port) {
            inner.cooling.insert(port, Instant::now() + RELEASE_COOLDOWN);
            debug!("Released internal port: {}", port);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while holding this lock cannot leave the sets half-updated, so recovering is safe.
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[cfg(test)]
    fn in_use_count(&self) -> usize {
        self.lock().in_use.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn free_range() -> (u16, u16) {
        // Find a free block of 3 ports so the test doesn't depend on the machine.
        for start in (42000..43000).step_by(10) {
            if (start..start + 3).all(PortAllocator::is_port_free) {
                return (start, start + 2);
            }
        }
        panic!("no free test ports");
    }

    #[test]
    fn lease_is_returned_on_drop_and_cools_down() {
        let (start, end) = free_range();
        let allocator = PortAllocator::new(start, end, HashSet::new());
        let first = allocator.allocate().unwrap();
        let first_port = first.port();
        assert_eq!(allocator.in_use_count(), 1);
        drop(first);
        assert_eq!(allocator.in_use_count(), 0);
        // Cooling: the next lease must not reuse the port that was just released.
        let second = allocator.allocate().unwrap();
        assert_ne!(second.port(), first_port);
    }

    #[test]
    fn excluded_and_exhausted_ranges_return_none() {
        let (start, _) = free_range();
        let allocator = PortAllocator::new(start, start, HashSet::from([start]));
        assert!(allocator.allocate().is_none());
    }
}
