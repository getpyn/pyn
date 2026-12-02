//! Checks that the program on the other end of an IPC connection is the PYN daemon before the auth token is
//! sent. The IPC port is an ordinary unprivileged TCP port: while the daemon is down (upgrade, restart, boot)
//! any local user could listen on it and collect the token from the next CLI/GUI call.
//!
//! Windows: the server socket must belong to the `pyn` service's process, or to a process of the same user
//! (a daemon started from the same account, e.g. a `PYN_ROOT` test daemon).
//! Linux: the server socket must belong to root or to the same user.
//! Other platforms are not checked.

use std::net::{IpAddr, SocketAddr, TcpStream};

/// One TCP socket from the OS socket table, with its owner (a PID on Windows, a UID on Linux).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TcpRow<O> {
    pub local: SocketAddr,
    pub remote: SocketAddr,
    pub listening: bool,
    pub owner: O,
}

/// Owner of the server end of a connection from `client` to `server`: the accepted socket itself when the
/// table lists it, else the listener (an exact address first, then the wildcard address of the same family).
pub(crate) fn find_server_owner<O: Copy>(rows: &[TcpRow<O>], client: SocketAddr, server: SocketAddr) -> Option<O> {
    if let Some(row) = rows.iter().find(|r| !r.listening && r.local == server && r.remote == client) {
        return Some(row.owner);
    }
    let listening_on = |ip_matches: &dyn Fn(IpAddr) -> bool| {
        rows.iter()
            .find(|r| r.listening && r.local.port() == server.port() && ip_matches(r.local.ip()))
            .map(|r| r.owner)
    };
    listening_on(&|ip| ip == server.ip())
        .or_else(|| listening_on(&|ip| ip.is_unspecified() && ip.is_ipv4() == server.ip().is_ipv4()))
}

/// Returns Ok when the server end of `stream` belongs to the PYN daemon; the error explains why not.
pub fn verify_daemon_peer(stream: &TcpStream) -> Result<(), String> {
    let client = stream.local_addr().map_err(|e| format!("could not read the local address: {}", e))?;
    let server = stream.peer_addr().map_err(|e| format!("could not read the daemon address: {}", e))?;
    platform::verify(client, server)
}

fn held_by_other(server: SocketAddr, owner: &str) -> String {
    format!(
        "{} is held by another program ({}), not the PYN daemon; the auth token was not sent. \
         Stop that program, then start the PYN service.",
        server, owner
    )
}

#[cfg(windows)]
mod platform {
    use super::{find_server_owner, held_by_other, TcpRow};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, NO_ERROR, PSID};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, MIB_TCP_STATE_LISTEN, TCP_TABLE_OWNER_PID_ALL,
    };
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    use windows_sys::Win32::Security::{EqualSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO,
        SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};

    const SERVICE_NAME: &str = "pyn";

    pub fn verify(client: SocketAddr, server: SocketAddr) -> Result<(), String> {
        let rows = tcp_rows(server.is_ipv4())?;
        let pid = find_server_owner(&rows, client, server)
            .ok_or_else(|| format!("could not find the owner of {} in the TCP table; the auth token was not sent", server))?;
        if pid != 0 && service_pid() == Some(pid) {
            return Ok(());
        }
        if pid != 0 && same_user_as_us(pid) {
            return Ok(());
        }
        Err(held_by_other(server, &format!("pid {}", pid)))
    }

    /// The table is read twice at most: once for its size, once for the data (it may grow in between).
    fn tcp_rows(ipv4: bool) -> Result<Vec<TcpRow<u32>>, String> {
        let family = u32::from(if ipv4 { AF_INET } else { AF_INET6 });
        let mut size = 0u32;
        let mut buffer: Vec<u8> = Vec::new();
        for _ in 0..4 {
            // SAFETY: the buffer pointer is valid for `size` bytes (or null with size 0 for the size query).
            let rc = unsafe {
                GetExtendedTcpTable(
                    if buffer.is_empty() { std::ptr::null_mut() } else { buffer.as_mut_ptr().cast() },
                    &mut size,
                    0,
                    family,
                    TCP_TABLE_OWNER_PID_ALL,
                    0,
                )
            };
            if rc == NO_ERROR {
                return Ok(if ipv4 { parse_v4(&buffer) } else { parse_v6(&buffer) });
            }
            if rc != ERROR_INSUFFICIENT_BUFFER {
                return Err(format!("could not read the TCP table (error {}); the auth token was not sent", rc));
            }
            buffer = vec![0u8; size as usize + 4096];
            size = buffer.len() as u32;
        }
        Err("could not read the TCP table (it kept growing); the auth token was not sent".to_string())
    }

    fn port(raw: u32) -> u16 {
        u16::from_be(raw as u16)
    }

    fn rows_in<T: Copy>(buffer: &[u8]) -> impl Iterator<Item = T> + '_ {
        // Layout: a u32 entry count, then the rows (4-byte aligned, so they start right after the count).
        let count = buffer.get(..4).map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as usize).unwrap_or(0);
        let row_size = std::mem::size_of::<T>();
        let available = buffer.len().saturating_sub(4) / row_size;
        (0..count.min(available)).map(move |i| {
            // SAFETY: the offset plus one row lies within the buffer (checked by `available`), and
            // read_unaligned copes with the Vec<u8> alignment.
            unsafe { std::ptr::read_unaligned(buffer.as_ptr().add(4 + i * row_size).cast::<T>()) }
        })
    }

    fn parse_v4(buffer: &[u8]) -> Vec<TcpRow<u32>> {
        rows_in::<MIB_TCPROW_OWNER_PID>(buffer)
            .map(|r| TcpRow {
                local: SocketAddr::new(IpAddr::V4(Ipv4Addr::from(r.dwLocalAddr.to_ne_bytes())), port(r.dwLocalPort)),
                remote: SocketAddr::new(IpAddr::V4(Ipv4Addr::from(r.dwRemoteAddr.to_ne_bytes())), port(r.dwRemotePort)),
                listening: r.dwState == MIB_TCP_STATE_LISTEN as u32,
                owner: r.dwOwningPid,
            })
            .collect()
    }

    fn parse_v6(buffer: &[u8]) -> Vec<TcpRow<u32>> {
        rows_in::<MIB_TCP6ROW_OWNER_PID>(buffer)
            .map(|r| TcpRow {
                local: SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(r.ucLocalAddr), port(r.dwLocalPort), 0, 0)),
                remote: SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::from(r.ucRemoteAddr), port(r.dwRemotePort), 0, 0)),
                listening: r.dwState == MIB_TCP_STATE_LISTEN as u32,
                owner: r.dwOwningPid,
            })
            .collect()
    }

    /// PID of the running `pyn` service, if installed and running. Query access is granted to interactive
    /// users, Administrators and PYN Operators.
    fn service_pid() -> Option<u32> {
        let name: Vec<u16> = SERVICE_NAME.encode_utf16().chain(Some(0)).collect();
        // SAFETY: plain SCM calls with valid null-terminated strings; every handle opened here is closed.
        unsafe {
            let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
            if scm == 0 {
                return None;
            }
            let service = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
            let mut pid = None;
            if service != 0 {
                let mut status: SERVICE_STATUS_PROCESS = std::mem::zeroed();
                let mut needed = 0u32;
                let ok = QueryServiceStatusEx(
                    service,
                    SC_STATUS_PROCESS_INFO,
                    (&mut status as *mut SERVICE_STATUS_PROCESS).cast(),
                    std::mem::size_of::<SERVICE_STATUS_PROCESS>() as u32,
                    &mut needed,
                );
                if ok != 0 && status.dwProcessId != 0 {
                    pid = Some(status.dwProcessId);
                }
                CloseServiceHandle(service);
            }
            CloseServiceHandle(scm);
            pid
        }
    }

    /// The token user of a process, as raw TOKEN_USER bytes (the SID points into the buffer).
    fn token_user(process: HANDLE) -> Option<Vec<u64>> {
        // SAFETY: the token handle is closed before returning; the buffer is u64-aligned and large enough.
        unsafe {
            let mut token: HANDLE = 0;
            if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            let mut needed = 0u32;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
            let ok = GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), (buffer.len() * 8) as u32, &mut needed);
            CloseHandle(token);
            (ok != 0).then_some(buffer)
        }
    }

    fn sid_of(buffer: &[u64]) -> PSID {
        // SAFETY: `buffer` was filled by GetTokenInformation(TokenUser), so it starts with a TOKEN_USER.
        unsafe { (*(buffer.as_ptr().cast::<TOKEN_USER>())).User.Sid }
    }

    fn same_user_as_us(pid: u32) -> bool {
        // SAFETY: the process handle is closed before returning.
        let theirs = unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if process == 0 {
                return false;
            }
            let user = token_user(process);
            CloseHandle(process);
            user
        };
        // SAFETY: GetCurrentProcess returns a pseudo handle that needs no closing.
        let ours = token_user(unsafe { GetCurrentProcess() });
        match (theirs, ours) {
            // SAFETY: both SIDs point into live buffers returned by GetTokenInformation.
            (Some(theirs), Some(ours)) => unsafe { EqualSid(sid_of(&theirs), sid_of(&ours)) != 0 },
            _ => false,
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use super::{find_server_owner, held_by_other, parse_proc_net_tcp, owner_uid_trusted};
    use std::net::SocketAddr;

    pub fn verify(client: SocketAddr, server: SocketAddr) -> Result<(), String> {
        let file = if server.is_ipv4() { "/proc/net/tcp" } else { "/proc/net/tcp6" };
        let text = std::fs::read_to_string(file)
            .map_err(|e| format!("could not read {} ({}); the auth token was not sent", file, e))?;
        let rows = parse_proc_net_tcp(&text);
        let uid = find_server_owner(&rows, client, server)
            .ok_or_else(|| format!("could not find the owner of {} in {}; the auth token was not sent", server, file))?;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let ours = unsafe { libc::geteuid() };
        if owner_uid_trusted(uid, ours) {
            Ok(())
        } else {
            Err(held_by_other(server, &format!("uid {}", uid)))
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod platform {
    use std::net::SocketAddr;

    pub fn verify(_client: SocketAddr, _server: SocketAddr) -> Result<(), String> {
        Ok(())
    }
}

/// Root runs the system daemon; the same user runs a user-mode daemon (`~/.pyn`, `PYN_ROOT`).
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn owner_uid_trusted(owner: u32, ours: u32) -> bool {
    owner == 0 || owner == ours
}

/// Parses `/proc/net/tcp` or `/proc/net/tcp6`. Addresses are hex words in host byte order.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn parse_proc_net_tcp(text: &str) -> Vec<TcpRow<u32>> {
    text.lines().skip(1).filter_map(parse_proc_net_tcp_line).collect()
}

fn parse_proc_net_tcp_line(line: &str) -> Option<TcpRow<u32>> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let local = parse_proc_addr(fields.get(1)?)?;
    let remote = parse_proc_addr(fields.get(2)?)?;
    let state = u8::from_str_radix(fields.get(3)?, 16).ok()?;
    let owner = fields.get(7)?.parse().ok()?;
    // 0x0A is TCP_LISTEN in the kernel's state numbering.
    Some(TcpRow { local, remote, listening: state == 0x0A, owner })
}

fn parse_proc_addr(field: &str) -> Option<SocketAddr> {
    let (addr, port) = field.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let word = |hex: &str| u32::from_str_radix(hex, 16).ok().map(u32::to_ne_bytes);
    let ip = match addr.len() {
        8 => IpAddr::from(word(addr)?),
        32 => {
            let mut bytes = [0u8; 16];
            for (i, chunk) in bytes.chunks_mut(4).enumerate() {
                chunk.copy_from_slice(&word(addr.get(i * 8..i * 8 + 8)?)?);
            }
            IpAddr::from(bytes)
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn v4(a: [u8; 4], port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::from(a)), port)
    }

    fn proc_v4(a: [u8; 4], port: u16) -> String {
        format!("{:08X}:{:04X}", u32::from_ne_bytes(a), port)
    }

    fn proc_v6(ip: Ipv6Addr, port: u16) -> String {
        let words: String = ip.octets().chunks(4).map(|c| format!("{:08X}", u32::from_ne_bytes([c[0], c[1], c[2], c[3]]))).collect();
        format!("{}:{:04X}", words, port)
    }

    #[test]
    fn proc_net_tcp_lines_are_parsed() {
        let text = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             \x20  0: {} {} 0A 00000000:00000000 00:00000000 00000000     0        0 1234 1 0 100 0 0 10 0\n\
             \x20  1: {} {} 01 00000000:00000000 00:00000000 00000000  1000        0 5678 1 0 20 4 30 10 -1\n\
             garbage line\n",
            proc_v4([127, 0, 0, 1], 46800),
            proc_v4([0, 0, 0, 0], 0),
            proc_v4([127, 0, 0, 1], 51000),
            proc_v4([127, 0, 0, 1], 46800),
        );
        let rows = parse_proc_net_tcp(&text);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0], TcpRow { local: v4([127, 0, 0, 1], 46800), remote: v4([0, 0, 0, 0], 0), listening: true, owner: 0 });
        assert_eq!(rows[1].local, v4([127, 0, 0, 1], 51000));
        assert_eq!(rows[1].remote, v4([127, 0, 0, 1], 46800));
        assert!(!rows[1].listening);
        assert_eq!(rows[1].owner, 1000);
    }

    #[test]
    fn proc_net_tcp6_addresses_are_parsed() {
        let line = format!("   0: {} {} 0A 0:0 0:0 0 1001 0 9", proc_v6(Ipv6Addr::LOCALHOST, 46800), proc_v6(Ipv6Addr::UNSPECIFIED, 0));
        let row = parse_proc_net_tcp_line(&line).unwrap();
        assert_eq!(row.local, SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 46800));
        assert_eq!(row.owner, 1001);
    }

    #[test]
    fn the_accepted_socket_wins_over_the_listener() {
        let client = v4([127, 0, 0, 1], 51000);
        let server = v4([127, 0, 0, 1], 46800);
        let rows = [
            TcpRow { local: v4([0, 0, 0, 0], 46800), remote: v4([0, 0, 0, 0], 0), listening: true, owner: 7 },
            TcpRow { local: server, remote: client, listening: false, owner: 9 },
            TcpRow { local: client, remote: server, listening: false, owner: 1 },
        ];
        assert_eq!(find_server_owner(&rows, client, server), Some(9));
    }

    #[test]
    fn an_exact_listener_wins_over_the_wildcard() {
        let client = v4([127, 0, 0, 1], 51000);
        let server = v4([127, 0, 0, 1], 46800);
        let rows = [
            TcpRow { local: v4([0, 0, 0, 0], 46800), remote: v4([0, 0, 0, 0], 0), listening: true, owner: 666 },
            TcpRow { local: server, remote: v4([0, 0, 0, 0], 0), listening: true, owner: 4 },
        ];
        assert_eq!(find_server_owner(&rows, client, server), Some(4));
        assert_eq!(find_server_owner(&rows[..1], client, server), Some(666));
        assert_eq!(find_server_owner::<u32>(&[], client, server), None);
    }

    #[test]
    fn only_root_or_the_same_user_is_trusted() {
        assert!(owner_uid_trusted(0, 1000));
        assert!(owner_uid_trusted(1000, 1000));
        assert!(!owner_uid_trusted(1001, 1000));
    }
}
