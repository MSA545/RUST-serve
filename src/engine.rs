use crate::config::EngineCfg;
use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use sysinfo::{Pid, ProcessRefreshKind, RefreshKind, System};
use tokio::sync::Mutex;

pub const CREATE_NO_WINDOW: u32 = 0x08000000;

type ProcEntry = (Child, EngineCfg, Option<std::process::ChildStdin>);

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
    // llama.exe serve (build 13689+) is a loader that hands the model to the
    // background service and exits on stdin EOF; Stdio::null() would make it
    // drop the model immediately. Piped stdin keeps it alive until kill().
    c.stdin(Stdio::piped());
    c.creation_flags(CREATE_NO_WINDOW); // CREATE_NO_WINDOW
    if let Some(cwd) = &cfg.cwd {
        c.current_dir(cwd);
    }
    for (k, v) in &cfg.env {
        c.env(k, v);
    }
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
    // Keep stdin handle open for the child's lifetime: the loader exits
    // (and drops its model) on stdin EOF, so dropping it here would
    // immediately unload the model it just loaded.
    let stdin = child.stdin.take();
    Ok((child, cfg.clone(), stdin))
}

/// Kill managed `llama*` descendants of `root` (e.g. `serve-child` spawned by
/// the `llama.exe serve` loader), deepest first. The caller snapshots before
/// killing the root, so reparenting after root death cannot lose the chain.
fn kill_descendants(root: u32) {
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
                    if child != root && crate::memcap::is_llama_proc(proc_.name()) {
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
        if let Some((mut c, cfg, _stdin)) = self.procs.lock().await.remove(name) {
            kill_descendants(c.id());
            let _ = c.kill();
            let _ = c.wait(); // reap: pastiin proses exit (VRAM bebas) sebelum engine baru start
            Some(cfg)
        } else {
            None
        }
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

    /// true kalau child masih hidup; child yang udah exit dibuang dari map.
    pub async fn is_running(&self, name: &str) -> bool {
        let mut procs = self.procs.lock().await;
        let running = match procs.get_mut(name) {
            None => false,
            Some((child, _, _)) => child.try_wait().map(|t| t.is_none()).unwrap_or(true),
        };
        if !running {
            procs.remove(name);
        }
        running
    }

    /// PIDs of currently running managed engines (dead entries are pruned).
    pub async fn active_pids(&self) -> Vec<u32> {
        let mut procs = self.procs.lock().await;
        procs.retain(|_, (child, _, _)| {
            child.try_wait().map(|t| t.is_none()).unwrap_or(true)
        });
        procs.values().map(|(child, _, _)| child.id()).collect()
    }

    /// Stored `spawn_cfg.args` for a running engine, if any.
    pub async fn stored_args(&self, name: &str) -> Option<Vec<String>> {
        let mut procs = self.procs.lock().await;
        let entry = procs.get_mut(name)?;
        if entry.0.try_wait().map(|t| t.is_none()).unwrap_or(true) {
            Some(entry.1.args.clone())
        } else {
            procs.remove(name);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[tokio::test]
    async fn stdin_kept_open_keeps_child_running() {
        let mgr = Manager::default();
        let cfg = EngineCfg {
            name: "stdin-test".to_string(),
            cmd: std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into()),
            args: vec!["/C".to_string(), "set".to_string(), "/p".to_string(), "x=".to_string()],
            port: 0,
            enabled: true,
            models: Vec::new(),
            hardware_gate: None,
            env: HashMap::new(),
            log: None,
            cwd: None,
            repo: None,
            version: None,
            update_cmd: None,
            cudart_root: None,
        };
        mgr.start(&cfg).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        assert!(mgr.is_running("stdin-test").await);
        mgr.stop("stdin-test").await;
        assert!(!mgr.is_running("stdin-test").await);
    }
}

