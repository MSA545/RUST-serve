//! Native Rust port of `llama-cap.cmd` (`SetProcessWorkingSetSizeEx` hard max 4 GiB).
//! Targets running `llama.exe` and `llama-server.exe` processes without spawning PowerShell.

use sysinfo::{ProcessRefreshKind, RefreshKind, System};

pub const MIN_WS_BYTES: usize = 512 * 1024 * 1024; // 512 MiB
pub const MAX_WS_BYTES: usize = 4096 * 1024 * 1024; // 4 GiB
const PROCESS_SET_QUOTA: u32 = 0x0100;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
const QUOTA_LIMITS_HARDWS_MAX_ENABLE: u32 = 0x0000_0008;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct CapReport {
    pub capped: Vec<u32>,
    pub denied: Vec<u32>,
    pub failed: Vec<(u32, u32)>,
}

impl CapReport {
    pub fn summary(&self) -> String {
        if self.capped.is_empty() && self.denied.is_empty() && self.failed.is_empty() {
            return "No llama process running".into();
        }
        let mut parts = Vec::new();
        if !self.capped.is_empty() {
            parts.push(format!("Capped {} proc -> 4 GiB", self.capped.len()));
        }
        if !self.denied.is_empty() {
            parts.push(format!("{} need Admin", self.denied.len()));
        }
        if !self.failed.is_empty() {
            parts.push(format!("{} failed", self.failed.len()));
        }
        parts.join(" · ")
    }
}

/// Cocokkan nama proses llama.cpp (official `llama.exe` & prismml `llama-server.exe`).
pub fn is_llama_proc(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    stem == "llama" || stem == "llama-server"
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
    fn SetProcessWorkingSetSizeEx(
        h: *mut std::ffi::c_void,
        min: usize,
        max: usize,
        flags: u32,
    ) -> i32;
    fn CloseHandle(h: *mut std::ffi::c_void) -> i32;
    fn GetLastError() -> u32;
}

/// `root_pids` plus every descendant (any process name), via `parent()` BFS.
fn descendant_pids(sys: &System, roots: &[u32]) -> std::collections::HashSet<u32> {
    let mut seen: std::collections::HashSet<u32> = roots.iter().copied().collect();
    let mut frontier: Vec<u32> = roots.to_vec();
    while !frontier.is_empty() {
        let mut next = Vec::new();
        for pid in frontier.drain(..) {
            for proc_ in sys.processes().values() {
                if proc_.parent().is_some_and(|p| p.as_u32() == pid) {
                    let child = proc_.pid().as_u32();
                    if seen.insert(child) {
                        next.push(child);
                    }
                }
            }
        }
        frontier = next;
    }
    seen
}

/// Terapkan hard working-set cap (min 512 MiB, max 4 GiB, flag 0x8) ke semua proses llama aktif.
pub fn cap_llama_processes(root_pids: &[u32]) -> CapReport {
    let mut report = CapReport::default();
    if root_pids.is_empty() {
        return report;
    }
    let sys = System::new_with_specifics(
        RefreshKind::new().with_processes(ProcessRefreshKind::new()),
    );
    let allowed = descendant_pids(&sys, root_pids);
    for (pid, proc_) in sys.processes() {
        if !allowed.contains(&pid.as_u32()) || !is_llama_proc(proc_.name()) {
            continue;
        }
        let pid_u32 = pid.as_u32();
        match apply_ws_cap(pid_u32) {
            Ok(()) => report.capped.push(pid_u32),
            Err(code) if code == ERROR_ACCESS_DENIED || code == ERROR_PRIVILEGE_NOT_HELD => {
                report.denied.push(pid_u32);
            }
            Err(code) => report.failed.push((pid_u32, code)),
        }
    }
    report
}

#[cfg(windows)]
fn apply_ws_cap(pid: u32) -> Result<(), u32> {
    unsafe {
        let h = OpenProcess(PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return Err(GetLastError());
        }
        let ok = SetProcessWorkingSetSizeEx(
            h,
            MIN_WS_BYTES,
            MAX_WS_BYTES,
            QUOTA_LIMITS_HARDWS_MAX_ENABLE,
        );
        let err = if ok == 0 { GetLastError() } else { 0 };
        CloseHandle(h);
        if ok != 0 { Ok(()) } else { Err(err) }
    }
}

#[cfg(not(windows))]
fn apply_ws_cap(_pid: u32) -> Result<(), u32> {
    Err(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_official_and_fork_llama_names() {
        assert!(is_llama_proc("llama.exe"));
        assert!(is_llama_proc("LLAMA.EXE"));
        assert!(is_llama_proc("llama-server.exe"));
        assert!(is_llama_proc("llama"));
        assert!(!is_llama_proc("llama-cap.cmd"));
        assert!(!is_llama_proc("exllamav3.exe"));
    }

    #[test]
    fn summary_formats_states() {
        assert_eq!(CapReport::default().summary(), "No llama process running");
        let r = CapReport {
            capped: vec![1234],
            denied: vec![5678],
            failed: vec![],
        };
        assert_eq!(r.summary(), "Capped 1 proc -> 4 GiB · 1 need Admin");
    }

    #[test]
    fn empty_roots_caps_nothing() {
        let r = cap_llama_processes(&[]);
        assert!(r.capped.is_empty() && r.denied.is_empty() && r.failed.is_empty());
        assert_eq!(r.summary(), "No llama process running");
    }
}
