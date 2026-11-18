//! Process table snapshot: whole-tree memory for the Memory Guardian, and a start marker that
//! identifies one exact process (a PID alone may be recycled after a daemon restart).
//!
//! Linux reads /proc directly (top-level /proc lists processes only, never threads, so memory is not
//! counted once per thread); other platforms use `sysinfo`.

use std::collections::HashMap;

pub struct ProcTable {
    /// pid → (parent pid, resident memory in bytes)
    entries: HashMap<u32, (u32, u64)>,
}

impl ProcTable {
    pub fn snapshot() -> Self {
        Self { entries: read_entries() }
    }

    pub fn contains(&self, pid: u32) -> bool {
        self.entries.contains_key(&pid)
    }

    /// `root` and every descendant (parent links), root first.
    pub fn tree(&self, root: u32) -> Vec<u32> {
        if !self.entries.contains_key(&root) {
            return Vec::new();
        }
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for (&pid, &(ppid, _)) in &self.entries {
            if pid != ppid {
                children.entry(ppid).or_default().push(pid);
            }
        }
        let mut out = vec![root];
        let mut i = 0;
        while i < out.len() {
            if let Some(kids) = children.get(&out[i]) {
                for &kid in kids {
                    if !out.contains(&kid) {
                        out.push(kid);
                    }
                }
            }
            i += 1;
        }
        out
    }

    /// Resident memory of `root` and all its descendants (e.g. gunicorn master + workers, cmd.exe + node.exe).
    pub fn tree_rss_bytes(&self, root: u32) -> Option<u64> {
        let tree = self.tree(root);
        if tree.is_empty() {
            return None;
        }
        Some(tree.iter().filter_map(|pid| self.entries.get(pid)).map(|&(_, rss)| rss).sum())
    }
}

/// Start time of `pid` in a platform-specific unit (Linux: clock ticks since boot; elsewhere: seconds
/// since the epoch). Equal markers mean "the same process", not just "the same PID".
pub fn start_marker(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", pid)).ok()?;
        // Field 22 (starttime); fields after the ')' start at field 3 (state), so it is index 19.
        stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        use sysinfo::{Pid, System};
        let mut sys = System::new();
        let pid = Pid::from(pid as usize);
        sys.refresh_process(pid);
        sys.process(pid).map(|p| p.start_time())
    }
}

#[cfg(target_os = "linux")]
fn read_entries() -> HashMap<u32, (u32, u64)> {
    let page_size = nix::unistd::sysconf(nix::unistd::SysconfVar::PAGE_SIZE)
        .ok()
        .flatten()
        .map(|v| v as u64)
        .unwrap_or(4096);
    let mut entries = HashMap::new();
    let Ok(dir) = std::fs::read_dir("/proc") else { return entries };
    for entry in dir.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid)) else { continue };
        let Some((_, rest)) = stat.rsplit_once(')') else { continue };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // After ')': state(0) ppid(1) ... rss(21, in pages)
        let ppid = fields.get(1).and_then(|v| v.parse().ok()).unwrap_or(0);
        let rss_pages: u64 = fields.get(21).and_then(|v| v.parse().ok()).unwrap_or(0);
        entries.insert(pid, (ppid, rss_pages * page_size));
    }
    entries
}

#[cfg(not(target_os = "linux"))]
fn read_entries() -> HashMap<u32, (u32, u64)> {
    use sysinfo::System;
    let mut sys = System::new();
    sys.refresh_processes();
    sys.processes()
        .iter()
        .map(|(pid, p)| {
            let ppid = p.parent().map(|pp| pp.as_u32()).unwrap_or(0);
            (pid.as_u32(), (ppid, p.memory()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_sums_descendants_and_ignores_others() {
        let table = ProcTable {
            entries: HashMap::from([
                (1, (0, 100)),
                (10, (1, 1_000)),   // root of the app
                (11, (10, 2_000)),  // worker
                (12, (11, 3_000)),  // worker's child
                (20, (1, 50_000)),  // unrelated
            ]),
        };
        assert_eq!(table.tree_rss_bytes(10), Some(6_000));
        assert_eq!(table.tree_rss_bytes(99), None);
        assert_eq!(table.tree(10).len(), 3);
    }

    #[test]
    fn own_process_has_a_stable_start_marker() {
        let me = std::process::id();
        let first = start_marker(me);
        assert!(first.is_some());
        assert_eq!(first, start_marker(me));
        assert!(ProcTable::snapshot().contains(me));
    }
}
