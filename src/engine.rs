use crate::config::{EngineCfg, EngineKind};
use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessRefreshKind, RefreshKind, System};
use tokio::sync::Mutex;

pub const CREATE_NO_WINDOW: u32 = 0x08000000;
pub const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

struct ProcEntry {
    child: Child,
    cfg: EngineCfg,
    stdin: Option<std::process::ChildStdin>,
    job: Option<crate::job::JobHandle>,
}

/// Proses manager: spawn/stop engine per nama, dengan env + log capture.
/// std::process::Command (bukan tokio) biar bisa CREATE_NO_WINDOW: parent GUI
/// gak punya console, jadi child console-app gak boleh pop window sendiri.
#[derive(Default)]
pub struct Manager {
    procs: Mutex<HashMap<String, ProcEntry>>,
}

fn preflight_cmd(cfg: &EngineCfg) -> Result<()> {
    if cfg.cmd.contains("CHANGE-ME") {
        bail!("engine '{}' cmd contains placeholder CHANGE-ME: {}", cfg.name, cfg.cmd);
    }
    let looks_like_path = cfg.cmd.contains('\\')
        || cfg.cmd.contains('/')
        || cfg.cmd.to_ascii_lowercase().ends_with(".exe");
    if looks_like_path && !Path::new(&cfg.cmd).exists() {
        bail!("engine '{}' executable not found: {}", cfg.name, cfg.cmd);
    }
    Ok(())
}

fn build_command(cfg: &EngineCfg) -> Result<Command> {
    let mut c = Command::new(&cfg.cmd);
    c.args(&cfg.args);
    if let Some(cwd) = &cfg.cwd {
        c.current_dir(cwd);
    }
    for (k, v) in &cfg.env {
        c.env(k, v);
    }
    if cfg.kind == EngineKind::External && cfg.console {
        // External visible console: NEVER combine CREATE_NEW_CONSOLE with CREATE_NO_WINDOW,
        // and leave all three stdio handles unredirected so Rust does not set STARTF_USESTDHANDLES
        // under `#![windows_subsystem = "windows"]`.
        c.creation_flags(CREATE_NEW_CONSOLE);
    } else {
        // llama.exe serve (build 13689+) is a loader that hands the model to the
        // background service and exits on stdin EOF; Stdio::null() would make it
        // drop the model immediately. Piped stdin keeps it alive until kill().
        c.stdin(Stdio::piped());
        c.creation_flags(CREATE_NO_WINDOW);
        match &cfg.log {
            Some(p) => {
                let path = Path::new(p);
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let out = std::fs::OpenOptions::new().create(true).append(true).open(p)?;
                let err = out.try_clone()?;
                c.stdout(Stdio::from(out)).stderr(Stdio::from(err));
            }
            None => {
                c.stdout(Stdio::null()).stderr(Stdio::null());
            }
        }
    }
    Ok(c)
}

impl Manager {
    pub async fn start(&self, cfg: &EngineCfg) -> Result<()> {
        preflight_cmd(cfg)?;
        let old_cfg = self.stop_returning_cfg(&cfg.name).await;
        match spawn_entry(cfg) {
            Ok(entry) => {
                self.procs.lock().await.insert(cfg.name.clone(), entry);
                Ok(())
            }
            Err(e) => self.rollback_error(&cfg.name, old_cfg, e).await,
        }
    }
}

/// Build, spawn, and retain stdin for `cfg` as a `ProcEntry`.
fn spawn_entry(cfg: &EngineCfg) -> Result<ProcEntry> {
    let mut c = build_command(cfg)?;
    let mut child = c.spawn()?;
    // Keep stdin handle open for the child's lifetime when piped.
    let stdin = child.stdin.take();
    let job = if cfg.kind == EngineKind::External {
        match crate::job::JobHandle::assign_pid(child.id()) {
            Ok(j) => Some(j),
            Err(e) => {
                eprintln!(
                    "warn: job object assign failed for '{}' (pid {}): {}",
                    cfg.name,
                    child.id(),
                    e
                );
                None
            }
        }
    } else {
        None
    };
    Ok(ProcEntry {
        child,
        cfg: cfg.clone(),
        stdin,
        job,
    })
}

/// Kill descendants of `root`, deepest first. When `llama_only` is true, only
/// kills `llama*` descendants (e.g. `serve-child` spawned by `llama.exe serve`).
/// The caller snapshots before killing the root, so reparenting after root death
/// cannot lose the chain.
fn kill_descendants(root: u32, llama_only: bool) {
    let sys = System::new_with_specifics(
        RefreshKind::new().with_processes(ProcessRefreshKind::new()),
    );
    let mut visited: HashSet<u32> = HashSet::new();
    let mut frontier = vec![root];
    let mut kill: Vec<u32> = Vec::new();
    while !frontier.is_empty() {
        let mut next = Vec::new();
        for pid in frontier.drain(..) {
            if !visited.insert(pid) {
                continue;
            }
            for proc_ in sys.processes().values() {
                if proc_.parent().is_some_and(|p| p.as_u32() == pid) {
                    let child = proc_.pid().as_u32();
                    if child != root
                        && (!llama_only || crate::memcap::is_llama_proc(proc_.name()))
                    {
                        kill.push(child);
                    }
                    next.push(child);
                }
            }
        }
        frontier = next;
    }
    for pid in kill.into_iter().rev() {
        if let Some(proc_) = sys.process(Pid::from(pid as usize)) {
            let _ = proc_.kill();
        }
    }
}

impl Manager {
    async fn rollback_error(
        &self,
        name: &str,
        old_cfg: Option<EngineCfg>,
        start_err: anyhow::Error,
    ) -> Result<()> {
        let Some(prev) = old_cfg else {
            return Err(start_err);
        };
        match spawn_entry(&prev) {
            Ok(entry) => {
                self.procs.lock().await.insert(name.to_string(), entry);
                Err(start_err.context(format!("rolled back engine '{}' to previous config", name)))
            }
            Err(rb_err) => Err(anyhow::anyhow!(
                "engine '{}' failed to start ({}); rollback also failed ({})",
                name,
                start_err,
                rb_err
            )),
        }
    }

    pub async fn stop_returning_cfg(&self, name: &str) -> Option<EngineCfg> {
        let entry = {
            let mut procs = self.procs.lock().await;
            procs.remove(name)
        }?;
        let ProcEntry {
            mut child,
            cfg,
            stdin,
            job,
        } = entry;
        match cfg.kind {
            EngineKind::External => {
                if !cfg.console {
                    drop(stdin);
                    let deadline = Instant::now() + Duration::from_secs(cfg.effective_stop_timeout_s());
                    loop {
                        if child.try_wait().map(|s| s.is_some()).unwrap_or(true) {
                            break;
                        }
                        if Instant::now() >= deadline {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
                if child.try_wait().map(|s| s.is_none()).unwrap_or(true) {
                    if let Some(ref j) = job {
                        j.terminate();
                    } else {
                        kill_descendants(child.id(), false);
                    }
                    let _ = child.kill();
                }
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = child.wait();
                })
                .await;
                drop(job);
            }
            EngineKind::Llama => {
                drop(stdin);
                kill_descendants(child.id(), true);
                let _ = child.kill();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = child.wait();
                })
                .await;
            }
        }
        Some(cfg)
    }

    pub async fn stop(&self, name: &str) {
        let _ = self.stop_returning_cfg(name).await;
    }

    pub async fn stop_all(&self) {
        let names: Vec<String> = self.procs.lock().await.keys().cloned().collect();
        for n in names {
            self.stop(&n).await;
        }
    }

    /// Return names of currently running managed engines (pruning exited entries).
    pub async fn running_names(&self) -> Vec<String> {
        let mut procs = self.procs.lock().await;
        procs.retain(|_, entry| entry.child.try_wait().map(|t| t.is_none()).unwrap_or(true));
        procs.keys().cloned().collect()
    }

    /// Stop every running engine except `keep` (if any).
    pub async fn stop_all_except(&self, keep: Option<&str>) {
        for name in self.running_names().await {
            if keep != Some(name.as_str()) {
                self.stop(&name).await;
            }
        }
    }

    /// true kalau child masih hidup; child yang udah exit dibuang dari map.
    pub async fn is_running(&self, name: &str) -> bool {
        let mut procs = self.procs.lock().await;
        let running = match procs.get_mut(name) {
            None => false,
            Some(entry) => entry.child.try_wait().map(|t| t.is_none()).unwrap_or(true),
        };
        if !running {
            procs.remove(name);
        }
        running
    }

    /// PIDs of currently running managed engines (dead entries are pruned).
    pub async fn active_pids(&self) -> Vec<u32> {
        let mut procs = self.procs.lock().await;
        procs.retain(|_, entry| entry.child.try_wait().map(|t| t.is_none()).unwrap_or(true));
        procs.values().map(|entry| entry.child.id()).collect()
    }

    /// Stored `spawn_cfg.args` for a running engine, if any.
    pub async fn stored_args(&self, name: &str) -> Option<Vec<String>> {
        let mut procs = self.procs.lock().await;
        let entry = procs.get_mut(name)?;
        if entry.child.try_wait().map(|t| t.is_none()).unwrap_or(true) {
            Some(entry.cfg.args.clone())
        } else {
            procs.remove(name);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stdin_kept_open_keeps_child_running() {
        let mgr = Manager::default();
        let cfg = EngineCfg {
            name: "stdin-test".to_string(),
            cmd: std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into()),
            args: vec!["/C".to_string(), "set".to_string(), "/p".to_string(), "x=".to_string()],
            enabled: true,
            ..Default::default()
        };
        mgr.start(&cfg).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(mgr.is_running("stdin-test").await);
        mgr.stop("stdin-test").await;
        assert!(!mgr.is_running("stdin-test").await);
    }
}

