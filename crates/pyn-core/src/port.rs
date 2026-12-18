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
    /// Round-robin cursor: allocation resumes after the last port handed out, so a released port is
    /// reused only after the rest of the range, not the moment its cooldown ends.
    next: u16,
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
                next: start_port,
            })),
        }
    }

    pub fn is_port_free(port: u16) -> bool {
        // Probe 0.0.0.0 as well: on Windows a 127.0.0.1 bind succeeds even when another process
        // listens on 0.0.0.0 with the same port.
        let ipv4_free = ["127.0.0.1", "0.0.0.0"]
            .iter()
            .all(|host| TcpListener::bind((*host, port)).is_ok());
        // An app bound only to [::1] (e.g. Node listening on "localhost") also owns the port. Hosts
        // without IPv6 fail this bind with another error, which must not mark every port as taken; "access
        // denied" is a listener holding the port exclusively (Windows SO_EXCLUSIVEADDRUSE), so it is taken.
        let ipv6_free = match TcpListener::bind(("::1", port)) {
            Ok(_) => true,
            Err(e) => !matches!(e.kind(), std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied),
        };
        ipv4_free && ipv6_free && !listed_as_listening(port)
    }


    /// Never use this port (e.g. a project's public port added after startup).
    pub fn exclude(&self, port: u16) {
        self.lock().exclude.insert(port);
    }

    pub fn allocate(&self) -> Option<PortLease> {
        let mut inner = self.lock();
        let now = Instant::now();
        inner.cooling.retain(|_, until| *until > now);
        let (start, end) = (inner.start_port, inner.end_port);
        if start > end {
            return None;
        }
        let span = u32::from(end - start) + 1;
        let first = if (start..=end).contains(&inner.next) { inner.next } else { start };
        for offset in 0..span {
            let port = (u32::from(start) + (u32::from(first - start) + offset) % span) as u16;
            if inner.exclude.contains(&port) || inner.in_use.contains(&port) || inner.cooling.contains_key(&port) {
                continue;
            }
            if Self::is_port_free(port) {
                inner.in_use.insert(port);
                inner.next = if port == end { start } else { port + 1 };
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

    #[cfg(test)]
    fn skip_cooldowns(&self) {
        self.lock().cooling.clear();
    }
}

/// Windows: a listener on any address (including `[::]` only) makes the port unusable, whatever socket options
/// it was opened with; bind probes can miss it (see `crate::listeners`). Other platforms: the bind probes are
/// authoritative.
#[cfg(windows)]
fn listed_as_listening(port: u16) -> bool {
    crate::listeners::listening_ports().is_some_and(|ports| ports.contains(&port))
}

#[cfg(not(windows))]
fn listed_as_listening(_port: u16) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What made the GitHub Windows runner hand out a port a system service listened on: a listener on the
    /// IPv6 wildcard only. A health probe to [::1] would reach it, so the port must count as taken.
    #[test]
    fn a_port_held_only_by_an_ipv6_wildcard_listener_is_taken() {
        let Ok(listener) = TcpListener::bind("[::]:0") else {
            return; // no IPv6 on this host
        };
        let port = listener.local_addr().unwrap().port();
        assert!(!PortAllocator::is_port_free(port), "port {} is held by [::]", port);
    }

    /// A free block of 3 ports. Each test passes its own `base`, so tests running in parallel never
    /// probe the same ports.
    fn free_range_from(base: u16) -> (u16, u16) {
        for start in (base..base + 1000).step_by(10) {
            if (start..start + 3).all(PortAllocator::is_port_free) {
                return (start, start + 2);
            }
        }
        panic!("no free test ports");
    }

    fn free_range() -> (u16, u16) {
        free_range_from(42000)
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
    fn allocation_rotates_through_the_range() {
        let (start, end) = free_range_from(44000);
        let allocator = PortAllocator::new(start, end, HashSet::new());
        let mut seen = Vec::new();
        for _ in 0..4 {
            let lease = allocator.allocate().unwrap();
            seen.push(lease.port());
            drop(lease);
            // Even with the cooldown over, the just-released port must not come straight back.
            allocator.skip_cooldowns();
        }
        assert_eq!(seen, vec![start, start + 1, end, start], "round-robin, wrapping at the end");
    }

    #[test]
    fn excluded_and_exhausted_ranges_return_none() {
        let (start, _) = free_range_from(46000);
        let allocator = PortAllocator::new(start, start, HashSet::from([start]));
        assert!(allocator.allocate().is_none());
    }
}
