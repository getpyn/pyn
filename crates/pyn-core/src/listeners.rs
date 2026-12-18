//! Windows: which TCP ports have a listener, on any address, according to the OS table.
//!
//! A bind probe alone is not reliable there: binding a more specific address beside another process's
//! listener can succeed (e.g. `[::1]:p` beside `[::]:p`), and a listener that uses SO_EXCLUSIVEADDRUSE makes
//! every probe fail with "access denied" instead of "in use". A health probe or proxy connecting to
//! `[::1]:p` would then reach the other program.
//!
//! The IPC peer check (`pyn_ipc::peer`) reads the same table with owners; this module only needs ports.

use std::collections::HashSet;

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};

/// Ports with a TCP listener on any IPv4 or IPv6 address. `None` when the table could not be read.
pub fn listening_ports() -> Option<HashSet<u16>> {
    let mut ports = HashSet::new();
    ports.extend(read_table(u32::from(AF_INET)).map(|b| local_ports::<MIB_TCPROW_OWNER_PID>(&b, |r| r.dwLocalPort))?);
    ports.extend(read_table(u32::from(AF_INET6)).map(|b| local_ports::<MIB_TCP6ROW_OWNER_PID>(&b, |r| r.dwLocalPort))?);
    Some(ports)
}

/// The listener table of one address family. Retried because the table can grow between the size query
/// and the read.
fn read_table(family: u32) -> Option<Vec<u8>> {
    let mut size = 0u32;
    let mut buffer: Vec<u8> = Vec::new();
    for _ in 0..4 {
        // SAFETY: the pointer is valid for `size` bytes (or null with size 0 for the size query).
        let rc = unsafe {
            GetExtendedTcpTable(
                if buffer.is_empty() { std::ptr::null_mut() } else { buffer.as_mut_ptr().cast() },
                &mut size,
                0,
                family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if rc == NO_ERROR {
            return Some(buffer);
        }
        if rc != ERROR_INSUFFICIENT_BUFFER {
            tracing::debug!("GetExtendedTcpTable failed for family {}: error {}", family, rc);
            return None;
        }
        buffer = vec![0u8; size as usize + 4096];
        size = buffer.len() as u32;
    }
    None
}

/// Layout: a u32 row count, then the rows (4-byte aligned, starting right after the count). The port is in
/// network byte order in the low 16 bits.
fn local_ports<T: Copy>(buffer: &[u8], port_of: impl Fn(&T) -> u32) -> Vec<u16> {
    let count = buffer.get(..4).map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as usize).unwrap_or(0);
    let row_size = std::mem::size_of::<T>();
    let available = buffer.len().saturating_sub(4) / row_size;
    (0..count.min(available))
        .map(|i| {
            // SAFETY: the row lies within the buffer (bounded by `available`); read_unaligned copes with the
            // Vec<u8> alignment.
            let row = unsafe { std::ptr::read_unaligned(buffer.as_ptr().add(4 + i * row_size).cast::<T>()) };
            u16::from_be(port_of(&row) as u16)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_our_own_listeners_on_every_family() {
        let v4 = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let v6_any = std::net::TcpListener::bind("[::]:0").ok();
        let ports = listening_ports().expect("the TCP table is readable");
        assert!(ports.contains(&v4.local_addr().unwrap().port()));
        if let Some(v6) = v6_any {
            assert!(ports.contains(&v6.local_addr().unwrap().port()), "an IPv6-only wildcard listener is listed");
        }
    }
}
