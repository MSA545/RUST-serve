use crate::config::{EngineCfg, EngineKind};
use anyhow::{bail, Result};
use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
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
    let lower = cfg.cmd.to_ascii_lowercase();
    let looks_like_path = cfg.cmd.contains('\\')
        || cfg.cmd.contains('/')
        || lower.ends_with(".exe")
        || lower.ends_with(".bat")
        || lower.ends_with(".cmd")
        || lower.ends_with(".py");
    let exists = Path::new(&cfg.cmd).exists()
        || (Path::new(&cfg.cmd).is_relative()
            && cfg.cwd.as_deref().is_some_and(|cwd| Path::new(cwd).join(&cfg.cmd).exists()));
    if looks_like_path && !exists {
        bail!("engine '{}' executable not found: {}", cfg.name, cfg.cmd);
    }
    Ok(())
}

/// Resolve `cfg.cmd` into a directly spawnable `(program, args, default_cwd)`.
/// `.bat`/`.cmd` starters go through `cmd.exe /c`; `.py` starters prefer a
/// `venv`/`.venv` `python.exe` beside the script (or under `cfg.cwd`).
/// `default_cwd` is only used by `build_command` when `cfg.cwd` is `None`.
fn resolve_program_and_args(cfg: &EngineCfg) -> (String, Vec<String>, Option<PathBuf>) {
    let lower = cfg.cmd.to_ascii_lowercase();
    let abs_parent = |p: &Path| {
        if p.is_absolute() {
            p.parent().filter(|d| !d.as_os_str().is_empty()).map(Path::to_path_buf)
        } else {
            None
        }
    };
    if lower.ends_with(".bat") || lower.ends_with(".cmd") {
        let mut args = vec!["/c".to_string(), cfg.cmd.clone()];
        args.extend(cfg.args.iter().cloned());
        return ("cmd.exe".to_string(), args, abs_parent(Path::new(&cfg.cmd)));
    }
    if lower.ends_with(".py") {
        let script_parent = Path::new(&cfg.cmd)
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .map(Path::to_path_buf);
        let mut bases: Vec<PathBuf> = Vec::new();
        if let Some(d) = script_parent {
            if Path::new(&cfg.cmd).is_relative() {
                if let Some(cwd) = cfg.cwd.as_deref() {
                    bases.push(Path::new(cwd).join(&d));
                }
            }
            bases.push(d);
        }
        if let Some(cwd) = cfg.cwd.as_deref() {
            bases.push(PathBuf::from(cwd));
        }
        let program = bases
            .iter()
            .find_map(|b| {
                ["venv", ".venv"]
                    .into_iter()
                    .map(|v| b.join(v).join("Scripts").join("python.exe"))
                    .find(|p| p.is_file())
            })
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "python".to_string());
        let mut args = vec![cfg.cmd.clone()];
        args.extend(cfg.args.iter().cloned());
        return (program, args, abs_parent(Path::new(&cfg.cmd)));
    }
    (cfg.cmd.clone(), cfg.args.clone(), None)
}

fn quote_cmd_arg(s: &str) -> String {
    if !s.is_empty() && !s.bytes().any(|b| matches!(b, b' ' | b'\t' | b'"' | b'&' | b'<' | b'>' | b'(' | b')' | b'@' | b'^' | b'|')) {
        return s.to_string();
    }
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn build_command(cfg: &EngineCfg) -> Result<Command> {
    let (program, args, default_cwd) = resolve_program_and_args(cfg);
    let mut c = Command::new(&program);
    if program.eq_ignore_ascii_case("cmd.exe") && args.first().map(String::as_str) == Some("/c") {
        let inner = args[1..]
            .iter()
            .map(|a| quote_cmd_arg(a))
            .collect::<Vec<_>>()
            .join(" ");
        c.args(["/d", "/s", "/c"]);
        c.raw_arg(format!("\"{inner}\""));
    } else {
        c.args(&args);
    }
    if let Some(cwd) = &cfg.cwd {
        c.current_dir(cwd);
    } else if let Some(d) = default_cwd {
        c.current_dir(d);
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
        // Headless external scripts (e.g. .bat with `pause`) use Stdio::null() so
        // they fail fast instead of hanging until ready_timeout_s.
        if cfg.kind == EngineKind::Llama {
            c.stdin(Stdio::piped());
        } else {
            c.stdin(Stdio::null());
        }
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
                if let Some(mut displaced) = self.procs.lock().await.insert(cfg.name.clone(), entry) {
                    if let Some(ref j) = displaced.job {
                        j.terminate();
                    }
                    let _ = displaced.child.kill();
                }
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

    fn test_cfg(cmd: String, args: Vec<String>) -> EngineCfg {
        EngineCfg {
            name: "resolve-test".to_string(),
            cmd,
            args,
            ..Default::default()
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rust-serve-engine-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn touch_venv(base: &Path, venv: &str) -> PathBuf {
        let py = base.join(venv).join("Scripts").join("python.exe");
        std::fs::create_dir_all(py.parent().unwrap()).unwrap();
        std::fs::write(&py, b"").unwrap();
        py
    }

    #[test]
    fn resolve_bat_uses_cmd_c_and_script_dir() {
        let dir = temp_dir("bat");
        let cmd = dir.join("start.bat");
        let (program, args, cwd) =
            resolve_program_and_args(&test_cfg(cmd.to_string_lossy().into_owned(), vec!["--port".into(), "5000".into()]));
        assert_eq!(program, "cmd.exe");
        assert_eq!(args, vec!["/c", cmd.to_string_lossy().as_ref(), "--port", "5000"]);
        assert_eq!(cwd, Some(dir.clone()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolve_cmd_uppercase_uses_cmd_c() {
        let (program, args, cwd) = resolve_program_and_args(&test_cfg(
            r"C:\engines\maya\START.CMD".into(),
            vec!["--port".into(), "8080".into()],
        ));
        assert_eq!(program, "cmd.exe");
        assert_eq!(args, vec!["/c", r"C:\engines\maya\START.CMD", "--port", "8080"]);
        assert_eq!(cwd, Some(PathBuf::from(r"C:\engines\maya")));
    }

    #[test]
    fn resolve_py_prefers_local_venv() {
        let dir = temp_dir("py-venv");
        let py = touch_venv(&dir, "venv");
        let script = dir.join("main.py");
        let (program, args, cwd) =
            resolve_program_and_args(&test_cfg(script.to_string_lossy().into_owned(), vec!["--port".into(), "5000".into()]));
        assert_eq!(program, py.to_string_lossy());
        assert_eq!(args, vec![script.to_string_lossy().as_ref(), "--port", "5000"]);
        assert_eq!(cwd, Some(dir.clone()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolve_py_prefers_local_dot_venv() {
        let dir = temp_dir("py-dotvenv");
        let py = touch_venv(&dir, ".venv");
        let script = dir.join("maya.py");
        let (program, args, cwd) =
            resolve_program_and_args(&test_cfg(script.to_string_lossy().into_owned(), vec!["--port".into(), "8080".into()]));
        assert_eq!(program, py.to_string_lossy());
        assert_eq!(args, vec![script.to_string_lossy().as_ref(), "--port", "8080"]);
        assert_eq!(cwd, Some(dir.clone()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolve_py_without_venv_falls_back_to_python() {
        let dir = temp_dir("py-novenv");
        let script = dir.join("main.py");
        let (program, args, cwd) =
            resolve_program_and_args(&test_cfg(script.to_string_lossy().into_owned(), vec![]));
        assert_eq!(program, "python");
        assert_eq!(args, vec![script.to_string_lossy().as_ref()]);
        assert_eq!(cwd, Some(dir.clone()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resolve_exe_is_passthrough() {
        let (program, args, cwd) = resolve_program_and_args(&test_cfg(
            r"C:\llama\llama.exe".into(),
            vec!["serve".into(), "--port".into(), "9931".into()],
        ));
        assert_eq!(program, r"C:\llama\llama.exe");
        assert_eq!(args, vec!["serve", "--port", "9931"]);
        assert_eq!(cwd, None);
    }
}

