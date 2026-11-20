//! Process table snapshot: whole-tree memory for the Memory Guardian, and a start marker that
//! identifies one exact process (a PID alone may be recycled after a daemon restart).
//!
//! Linux reads /proc directly (top-level /proc lists processes only, never threads, so memory is not
//! counted once per thread); other platforms use `sysinfo`.

use std::collections::HashMap;

#[derive(Debug, Clone, Copy)]
struct Entry {
    ppid: u32,
    rss_bytes: u64,
    /// Same unit as `start_marker`; 0 when unknown.
    start: u64,
}

pub struct ProcTable {
    entries: HashMap<u32, Entry>,
}

impl ProcTable {
    pub fn snapshot() -> Self {
        Self { entries: read_entries() }
    }

    pub fn contains(&self, pid: u32) -> bool {
        self.entries.contains_key(&pid)
    }

    /// `root` and every descendant (parent links), root first.
    ///
    /// A process only counts as a child if it started no earlier than its parent: Windows keeps the
    /// parent PID of a process after the parent exits, and PIDs are reused, so an unrelated older
    /// process can carry a stale parent PID that now belongs to one of ours.
    pub fn tree(&self, root: u32) -> Vec<u32> {
        if !self.entries.contains_key(&root) {
            return Vec::new();
        }
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for (&pid, entry) in &self.entries {
            if pid != entry.ppid {
                children.entry(entry.ppid).or_default().push(pid);
            }
        }
        let mut out = vec![root];
        let mut i = 0;
        while i < out.len() {
            let parent = out[i];
            let parent_start = self.entries.get(&parent).map(|e| e.start).unwrap_or(0);
            if let Some(kids) = children.get(&parent) {
                for &kid in kids {
                    let kid_start = self.entries.get(&kid).map(|e| e.start).unwrap_or(0);
                    let plausible = parent_start == 0 || kid_start == 0 || kid_start >= parent_start;
                    if plausible && !out.contains(&kid) {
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
        Some(tree.iter().filter_map(|pid| self.entries.get(pid)).map(|e| e.rss_bytes).sum())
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
        use sysinfo::{Pid, ProcessRefreshKind, System};
        let mut sys = System::new();
        let pid = Pid::from(pid as usize);
        sys.refresh_process_specifics(pid, ProcessRefreshKind::new());
        sys.process(pid).map(|p| p.start_time())
    }
}

#[cfg(target_os = "linux")]
fn read_entries() -> HashMap<u32, Entry> {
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
        // After ')': state(0) ppid(1) ... starttime(19) vsize(20) rss(21, in pages)
        let field = |i: usize| fields.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        entries.insert(pid, Entry { ppid: field(1) as u32, rss_bytes: field(21) * page_size, start: field(19) });
    }
    entries
}

#[cfg(not(target_os = "linux"))]
fn read_entries() -> HashMap<u32, Entry> {
    use sysinfo::{ProcessRefreshKind, System};
    let mut sys = System::new();
    // Memory only: the default refresh also gathers CPU, disk I/O and the exe path of every process
    // on the machine, none of which the guardian uses.
    sys.refresh_processes_specifics(ProcessRefreshKind::new().with_memory());
    sys.processes()
        .iter()
        .map(|(pid, p)| {
            let ppid = p.parent().map(|pp| pp.as_u32()).unwrap_or(0);
            (pid.as_u32(), Entry { ppid, rss_bytes: p.memory(), start: p.start_time() })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(ppid: u32, rss_bytes: u64, start: u64) -> Entry {
        Entry { ppid, rss_bytes, start }
    }

    #[test]
    fn tree_sums_descendants_and_ignores_others() {
        let table = ProcTable {
            entries: HashMap::from([
                (1, entry(0, 100, 1)),
                (10, entry(1, 1_000, 50)),  // root of the app
                (11, entry(10, 2_000, 51)), // worker
                (12, entry(11, 3_000, 52)), // worker's child
                (20, entry(1, 50_000, 10)), // unrelated
            ]),
        };
        assert_eq!(table.tree_rss_bytes(10), Some(6_000));
        assert_eq!(table.tree_rss_bytes(99), None);
        assert_eq!(table.tree(10).len(), 3);
    }

    #[test]
    fn stale_parent_pid_from_a_recycled_pid_is_not_a_child() {
        let table = ProcTable {
            entries: HashMap::from([
                (10, entry(1, 1_000, 500)),  // our instance, started at 500
                (11, entry(10, 2_000, 501)), // real child
                (30, entry(10, 9_000, 100)), // older process whose dead parent also had PID 10
            ]),
        };
        assert_eq!(table.tree(10), vec![10, 11]);
        assert_eq!(table.tree_rss_bytes(10), Some(3_000));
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
