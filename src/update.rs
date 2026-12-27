//! Update engine: cek release GitHub, update llama.cpp (zip + cudart),
//! dan update_cmd generik. Dipisah dari router.rs (HTTP).

use crate::router::AppState;
use crate::toml_edit::set_toml_fields;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Cek release terbaru tiap engine (yang punya repo) via GitHub API.
/// Update available klo version absen ATAU beda dgn latest tag.
/// Returns per-engine check failure messages instead of silently ignoring errors.
/// Tentukan apakah release `tag` perlu ditawarkan sebagai update.
/// Probe build biner lokal adalah source of truth; fallback ke `persisted_version` hanya jika probe gagal.
pub fn should_offer_update(tag: &str, probed_build: Option<u32>, persisted_version: Option<&str>) -> bool {
    let tag_build = crate::probe::parse_build_from_tag(tag);
    if let Some(cur) = probed_build {
        tag_build.is_some_and(|tb| tb > cur)
    } else if let (Some(tb), Some(pv)) = (
        tag_build,
        persisted_version.and_then(crate::probe::parse_build_from_tag),
    ) {
        tb > pv
    } else {
        persisted_version.is_some_and(|pv| pv != tag)
    }
}

pub async fn check_updates(state: Arc<AppState>) -> Vec<String> {
    let client = &state.http;
    let mut versions = state.versions.lock().await.clone();
    let cudart_roots = state.cudart_roots.lock().await.clone();
    let mut out = HashMap::new();
    let mut errs = Vec::new();
    for e in &state.cfg.engines {
        if e.kind != crate::config::EngineKind::Llama { continue; }
        if !crate::router::effective_enabled(&state, e) { continue; }
        let Some(repo) = &e.repo else { continue };
        let eff_cmd = crate::router::effective_cmd(&state, e);
        if eff_cmd.contains("CHANGE-ME") { continue; } // skip placeholder/uninstalled: jangan tawarin update
        let st_probe = Arc::clone(&state);
        let cmd_probe = eff_cmd.clone();
        let probed = tokio::task::spawn_blocking(move || {
            st_probe.probe_engine_cmd(std::path::Path::new(&cmd_probe))
        })
        .await
        .ok()
        .flatten();
        if let Some(b) = probed {
            let norm = crate::probe::normalize_build(b);
            state.versions.lock().await.insert(e.name.clone(), norm.clone());
            versions.insert(e.name.clone(), norm);
        }
        let tag = if is_llama_repo(Some(repo.as_str())) {
            let url = format!("https://api.github.com/repos/{}/releases?per_page=10", repo);
            let resp = match client.get(&url).send().await.and_then(|r| r.error_for_status()) {
                Ok(r) => r,
                Err(err) => {
                    errs.push(format!("{}: update check failed: {}", e.name, err));
                    continue;
                }
            };
            let json = match resp.json::<Value>().await {
                Ok(v) => v,
                Err(err) => {
                    errs.push(format!("{}: invalid release JSON: {}", e.name, err));
                    continue;
                }
            };
            let Some(releases) = json.as_array() else {
                errs.push(format!("{}: unexpected GitHub releases payload", e.name));
                continue;
            };
            let pref = preferred_cuda_for_engine(&state, e, cudart_roots.get(&e.name).map(String::as_str));
            match select_llama_release(releases, pref) {
                Ok((tag, _, _, _)) => tag,
                Err(err) => {
                    errs.push(format!("{}: {}", e.name, err));
                    continue;
                }
            }
        } else {
            let url = format!("https://api.github.com/repos/{}/releases/latest", repo);
            let resp = match client.get(&url).send().await.and_then(|r| r.error_for_status()) {
                Ok(r) => r,
                Err(err) => {
                    errs.push(format!("{}: update check failed: {}", e.name, err));
                    continue;
                }
            };
            let json = match resp.json::<Value>().await {
                Ok(v) => v,
                Err(err) => {
                    errs.push(format!("{}: invalid release JSON: {}", e.name, err));
                    continue;
                }
            };
            let Some(tag) = json["tag_name"].as_str() else { continue };
            tag.to_string()
        };
        let cur = versions.get(&e.name).cloned().or_else(|| e.version.clone());
        if should_offer_update(&tag, probed, cur.as_deref()) {
            out.insert(e.name.clone(), tag);
        }
    }
    *state.updates.lock().await = out;
    errs
}

fn prepare_restart_cfg(state: &Arc<AppState>, template: &crate::config::EngineCfg, prev_cfg: Option<crate::config::EngineCfg>) -> Option<crate::config::EngineCfg> {
    let mut cfg = prev_cfg?;
    crate::custom_args::extract_model_value(&cfg.args)?;
    let fresh = crate::router::effective_engine_cfg(state, template);
    cfg.cmd = fresh.cmd;
    cfg.cwd = fresh.cwd;
    Some(cfg)
}

/// Jalanin update_cmd engine di background; output ke logs/<engine>-update.log; status via `updating`.
pub async fn run_update(state: Arc<AppState>, name: String) {
    let Some(e) = state.cfg.engines.iter().find(|e| e.name == name) else { return };
    if e.kind != crate::config::EngineKind::Llama { return; }
    let Some(cmd) = e.update_cmd.clone() else { return };
    let cfg_path = state.cfg_path.clone();
    // stop engine dulu: release lock .exe/.dll (Windows) biar update gak kena locked file
    let prev_cfg = state.mgr.stop_returning_cfg(&name).await;
    state.updating.lock().await.insert(name.clone());
    let logpath = update_log_path(&cfg_path, &name);
    let status = {
        let f = std::fs::File::create(&logpath).ok();
        let mut c = tokio::process::Command::new("cmd");
        c.args(["/C", &cmd]).creation_flags(crate::engine::CREATE_NO_WINDOW);
        if let Some(cwd) = &e.cwd { c.current_dir(cwd); }
        if let Some(f) = f {
            if let Ok(e2) = f.try_clone() { c.stderr(std::process::Stdio::from(e2)); }
            c.stdout(std::process::Stdio::from(f));
        }
        match c.spawn() {
            Ok(mut child) => {
                match tokio::time::timeout(Duration::from_secs(600), child.wait()).await {
                    Ok(Ok(status)) => status.to_string(),
                    Ok(Err(err)) => format!("wait failed: {err}"),
                    Err(_) => {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        "timeout (600s)".to_string()
                    }
                }
            }
            Err(err) => format!("spawn failed: {err}"),
        }
    };
    {
        use std::io::Write;
        let _ = std::fs::OpenOptions::new().append(true).open(&logpath)
            .and_then(|mut f| writeln!(f, "[serve-win] update exit: {status}"));
    }
    state.updating.lock().await.remove(&name);
    if !state.mgr.is_running(&name).await {
        if let Some(restart_cfg) = prepare_restart_cfg(&state, e, prev_cfg) {
            let _ = state.mgr.start(&restart_cfg).await;
        }
    }
    // refresh检测结果: tombol update ilang/keluar klo udah terbaru
    check_updates(Arc::clone(&state)).await;
}

/// Repo llama.cpp (official/fork): update lewat jalur khusus zip + cudart_root.
pub fn is_llama_repo(repo: Option<&str>) -> bool {
    repo.map(|r| r.to_lowercase().contains("llama.cpp")).unwrap_or(false)
}

pub fn parse_cuda_version(text: &str) -> Option<(u32, u32)> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("cuda") {
        let mut idx = pos + rel + 4;
        pos = idx;
        if let Some(&b) = bytes.get(idx) {
            if !matches!(b, b'-' | b'_' | b' ' | b'\\' | b'/' | b'v' | b'0'..=b'9') {
                continue;
            }
        }
        while idx < bytes.len() && matches!(bytes[idx], b'-' | b'_' | b' ' | b'\\' | b'/' | b'v') {
            idx += 1;
        }
        let maj_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == maj_start {
            continue;
        }
        let Ok(major) = lower[maj_start..idx].parse::<u32>() else {
            continue;
        };
        let minor = if idx < bytes.len() && matches!(bytes[idx], b'.' | b'_') {
            let min_start = idx + 1;
            let mut min_end = min_start;
            while min_end < bytes.len() && bytes[min_end].is_ascii_digit() {
                min_end += 1;
            }
            if min_end > min_start {
                lower[min_start..min_end].parse::<u32>().unwrap_or(0)
            } else {
                0
            }
        } else {
            0
        };
        return Some((major, minor));
    }
    None
}

pub fn preferred_cuda_for_engine(
    state: &AppState,
    engine: &crate::config::EngineCfg,
    runtime_cudart_root: Option<&str>,
) -> Option<(u32, u32)> {
    runtime_cudart_root
        .and_then(parse_cuda_version)
        .or_else(|| engine.cudart_root.as_deref().and_then(parse_cuda_version))
        .or_else(|| parse_cuda_version(&crate::router::effective_cmd(state, engine)))
        .or_else(|| {
            std::env::var("CUDA_PATH")
                .ok()
                .as_deref()
                .and_then(parse_cuda_version)
        })
}

/// Select the best Windows CUDA x64 binary `.zip` from a GitHub release's assets.
/// Never picks `cudart-*`, `arm64`, `cpu`, or non-CUDA zips; prefers `preferred_cuda`
/// (or highest CUDA version, e.g. 13.5 > 13.1 > 12.4) and falls back to CUDA 12.x if 13.x is absent.
pub fn select_llama_asset(
    assets: &[Value],
    preferred_cuda: Option<(u32, u32)>,
) -> anyhow::Result<(String, String, u64)> {
    let mut best: Option<((u8, u32, u32), String, String, u64)> = None;
    for a in assets {
        let name = a["name"].as_str().unwrap_or("");
        let url = a["browser_download_url"].as_str().unwrap_or("");
        let size = a["size"].as_u64().unwrap_or(0);
        let lower = name.to_ascii_lowercase();
        if !lower.ends_with(".zip")
            || lower.starts_with("cudart")
            || !lower.contains("win")
            || !lower.contains("x64")
            || !lower.contains("cuda")
            || url.is_empty()
        {
            continue;
        }
        let ver = parse_cuda_version(&lower);
        let tier = match (preferred_cuda, ver) {
            (Some(pref), Some(v)) if v == pref => 3,
            (Some((pmaj, pmin)), Some((maj, min))) if maj == pmaj && min <= pmin => 2,
            (_, Some(_)) => 1,
            (_, None) => 0,
        };
        let (maj, min) = ver.unwrap_or((0, 0));
        let score = (tier, maj, min);
        if best.as_ref().is_none_or(|b| score > b.0) {
            best = Some((score, name.to_string(), url.to_string(), size));
        }
    }
    best.map(|(_, name, url, size)| (name, url, size))
        .ok_or_else(|| anyhow::anyhow!("no compatible win-cuda-x64 zip asset"))
}

/// Pick the newest release from GitHub `/releases` that exposes a compatible `win-cuda-x64` zip.
pub fn select_llama_release(
    releases: &[Value],
    preferred_cuda: Option<(u32, u32)>,
) -> anyhow::Result<(String, String, String, u64)> {
    for rel in releases {
        let tag = rel["tag_name"].as_str().unwrap_or("");
        if tag.is_empty() {
            continue;
        }
        let Some(assets) = rel["assets"].as_array() else {
            continue;
        };
        if let Ok((aname, url, size)) = select_llama_asset(assets, preferred_cuda) {
            return Ok((tag.to_string(), aname, url, size));
        }
    }
    if releases.len() == 1 {
        let tag = releases[0]["tag_name"].as_str().unwrap_or("?");
        anyhow::bail!("no compatible win-cuda-x64 zip asset in release {}", tag);
    }
    anyhow::bail!("no compatible win-cuda-x64 zip asset across {} release(s)", releases.len())
}

/// Pick a Windows CUDA x64 `cudart*.zip` for `exact_cuda`: exact (major, minor)
/// preferred, same-major fallback. Returns the asset `Value` so callers reuse
/// `name` / `browser_download_url` / `size`.
pub(crate) fn select_cudart_asset<'a>(
    assets: &'a [Value],
    exact_cuda: (u32, u32),
) -> Option<&'a Value> {
    let mut fallback: Option<&Value> = None;
    for a in assets {
        let name = a["name"].as_str().unwrap_or("");
        let url = a["browser_download_url"].as_str().unwrap_or("");
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with("cudart")
            || !lower.ends_with(".zip")
            || !lower.contains("win")
            || !lower.contains("x64")
            || !lower.contains("cuda")
            || url.is_empty()
        {
            continue;
        }
        let Some(ver) = parse_cuda_version(&lower) else { continue };
        if ver == exact_cuda {
            return Some(a);
        }
        if ver.0 == exact_cuda.0 && fallback.is_none() {
            fallback = Some(a);
        }
    }
    fallback
}

fn has_cudart_major(dir: &std::path::Path, major: u32) -> bool {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(&format!("cudart64_{major}.dll"))
        })
}

fn is_cuda_runtime_dll(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.ends_with(".dll") && (n.starts_with("cudart") || n.starts_with("cublas") || n.starts_with("gemm"))
}

fn copy_dlls_skip_existing(
    src: &std::path::Path,
    dst: &std::path::Path,
    cuda_only: bool,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let p = entry?.path();
        let Some(fname) = p.file_name() else { continue };
        let fname_str = fname.to_string_lossy();
        let keep = if cuda_only {
            is_cuda_runtime_dll(&fname_str)
        } else {
            p.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll"))
        };
        if !keep {
            continue;
        }
        let target = dst.join(fname);
        if !target.exists() {
            std::fs::copy(&p, &target)?;
        }
    }
    Ok(())
}

/// Fresh install: download latest win-cuda-x64 zip (+ cudart if needed) into
/// `engine_dest`, probe, then persist. `run_llama_update` is untouched.
/// Any failure before rename leaves config and `engine_dest` untouched.
pub async fn install_llama_fresh(
    state: Arc<AppState>,
    name: String,
    engine_dest: PathBuf,
    cudart_dest: PathBuf,
) -> Result<String, String> {
    let Some(e) = state.cfg.engines.iter().find(|e| e.name == name) else {
        return Err(format!("unknown engine '{}'", name));
    };
    let Some(repo) = e.repo.clone() else {
        return Err(format!("engine '{}' has no repo configured", name));
    };
    if !is_llama_repo(Some(&repo)) {
        return Err(format!("engine '{}' is not a llama.cpp repo", name));
    }
    if engine_dest.exists()
        && (!engine_dest.is_dir()
            || std::fs::read_dir(&engine_dest).map(|mut d| d.next().is_some()).unwrap_or(true))
    {
        return Err(format!(
            "engine dest '{}' exists and is not empty",
            engine_dest.display()
        ));
    }
    let target_canon = std::fs::canonicalize(&engine_dest)
        .unwrap_or_else(|_| engine_dest.clone())
        .to_string_lossy()
        .to_ascii_lowercase();
    for other in &state.cfg.engines {
        if other.name == name {
            continue;
        }
        let other_cmd = crate::router::effective_cmd(&state, other);
        if other_cmd.trim().is_empty() || other_cmd.contains("CHANGE-ME") {
            continue;
        }
        if let Some(parent) = std::path::Path::new(&other_cmd).parent() {
            let other_canon = std::fs::canonicalize(parent)
                .unwrap_or_else(|_| parent.to_path_buf())
                .to_string_lossy()
                .to_ascii_lowercase();
            if other_canon == target_canon {
                return Err(format!(
                    "directory '{}' is already used by '{}'",
                    engine_dest.display(),
                    other.name
                ));
            }
        }
    }
    if engine_dest == cudart_dest {
        return Err("engine dest and cudart dest must be different folders".into());
    }
    {
        let mut upd = state.updating.lock().await;
        if !upd.insert(name.clone()) {
            return Err(format!("'{}' install/update already in progress", name));
        }
    }
    let parent = engine_dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    if let Err(e) = std::fs::create_dir_all(&parent) {
        state.updating.lock().await.remove(&name);
        return Err(format!("create parent {}: {e}", parent.display()));
    }
    let pid = std::process::id();
    let stem = engine_dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "engine".into());
    let engine_staging = parent.join(format!(".{stem}.staging-{pid}"));
    let cudart_staging = parent.join(format!(".{name}.cudart.staging-{pid}"));
    let mut temp_zips: Vec<PathBuf> = Vec::new();
    let result: anyhow::Result<String> = async {
        use std::io::Write;
        let client = &state.http;
        let rel_val: Value = client
            .get(format!("https://api.github.com/repos/{repo}/releases?per_page=10"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let releases = rel_val
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("unexpected GitHub releases response"))?;
        let preferred = preferred_cuda_for_engine(&state, e, None);
        let (tag, aname, url, expected_size) = select_llama_release(releases, preferred)?;
        let Some(engine_cuda) = parse_cuda_version(&aname) else {
            anyhow::bail!("could not parse CUDA version from {aname}");
        };
        let zip_path = parent.join(format!(".{name}.{aname}.fresh-{pid}.zip"));
        temp_zips.push(zip_path.clone());
        {
            let mut zip_file = std::fs::File::create(&zip_path)?;
            let mut resp = client.get(&url).send().await?.error_for_status()?;
            let mut downloaded: u64 = 0;
            while let Some(chunk) = resp.chunk().await? {
                zip_file.write_all(&chunk)?;
                downloaded = downloaded.saturating_add(chunk.len() as u64);
            }
            zip_file.flush()?;
            if expected_size > 0 && downloaded != expected_size {
                anyhow::bail!("download size mismatch for {aname}: got {downloaded}, expected {expected_size}");
            }
        }
        let _ = std::fs::remove_dir_all(&engine_staging);
        std::fs::create_dir_all(&engine_staging)?;
        {
            let mut zip_reader = std::fs::File::open(&zip_path)?;
            extract_zip(&mut zip_reader, &engine_staging)?;
        }
        let _ = std::fs::remove_file(&zip_path);
        let cudart_name = format!("cudart64_{}.dll", engine_cuda.0);
        if !engine_staging.join(&cudart_name).is_file() {
            if has_cudart_major(&cudart_dest, engine_cuda.0) {
                copy_dlls_skip_existing(&cudart_dest, &engine_staging, true)?;
            } else {
                let release = releases
                    .iter()
                    .find(|r| r["tag_name"].as_str() == Some(tag.as_str()))
                    .ok_or_else(|| anyhow::anyhow!("release {tag} disappeared"))?;
                let assets = release["assets"].as_array().cloned().unwrap_or_default();
                let Some(cudart_asset) = select_cudart_asset(&assets, engine_cuda) else {
                    anyhow::bail!("no cudart asset for CUDA {engine_cuda:?} and {cudart_name} missing");
                };
                let cname = cudart_asset["name"].as_str().unwrap_or("cudart.zip");
                let curl = cudart_asset["browser_download_url"].as_str().unwrap_or("");
                let csize = cudart_asset["size"].as_u64().unwrap_or(0);
                let czip = parent.join(format!(".{name}.{cname}.fresh-{pid}.zip"));
                temp_zips.push(czip.clone());
                {
                    let mut cfile = std::fs::File::create(&czip)?;
                    let mut cresp = client.get(curl).send().await?.error_for_status()?;
                    let mut cdl: u64 = 0;
                    while let Some(chunk) = cresp.chunk().await? {
                        cfile.write_all(&chunk)?;
                        cdl = cdl.saturating_add(chunk.len() as u64);
                    }
                    cfile.flush()?;
                    if csize > 0 && cdl != csize {
                        anyhow::bail!("cudart download size mismatch: got {cdl}, expected {csize}");
                    }
                }
                let _ = std::fs::remove_dir_all(&cudart_staging);
                std::fs::create_dir_all(&cudart_staging)?;
                {
                    let mut czr = std::fs::File::open(&czip)?;
                    extract_zip(&mut czr, &cudart_staging)?;
                }
                let _ = std::fs::remove_file(&czip);
                copy_dlls_skip_existing(&cudart_staging, &cudart_dest, false)?;
                copy_dlls_skip_existing(&cudart_staging, &engine_staging, false)?;
                let _ = std::fs::remove_dir_all(&cudart_staging);
            }
        } else if !has_cudart_major(&cudart_dest, engine_cuda.0) {
            copy_dlls_skip_existing(&engine_staging, &cudart_dest, true)?;
        }
        let exe_name = crate::probe::exe_name_for_engine(&name);
        let exe_path = engine_staging.join(exe_name);
        if !exe_path.is_file() {
            anyhow::bail!("extracted staging has no {exe_name}");
        }
        let st_probe = Arc::clone(&state);
        let ep = exe_path.clone();
        let probed = tokio::task::spawn_blocking(move || st_probe.probe_engine_cmd(&ep))
            .await
            .map_err(|e| anyhow::anyhow!("probe task failed: {e}"))?;
        let Some(build) = probed else {
            anyhow::bail!("'{}' failed --version probe", exe_path.display());
        };
        if engine_dest.exists() {
            std::fs::remove_dir(&engine_dest)?;
        }
        if let Err(e) = std::fs::rename(&engine_staging, &engine_dest) {
            let _ = std::fs::create_dir_all(&engine_dest);
            return Err(anyhow::anyhow!("rename staging -> dest failed: {e}"));
        }
        let exe_str = engine_dest.join(exe_name).to_string_lossy().into_owned();
        let norm_ver = crate::probe::normalize_build(build);
        let cudart_str = cudart_dest.to_string_lossy().into_owned();
        set_toml_fields(
            &state.cfg_path,
            &name,
            &[
                ("cmd", toml::Value::String(exe_str.clone())),
                ("version", toml::Value::String(norm_ver.clone())),
                ("cwd", toml::Value::String(engine_dest.to_string_lossy().into_owned())),
                ("enabled", toml::Value::Boolean(true)),
                ("cudart_root", toml::Value::String(cudart_str.clone())),
            ],
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        crate::locks::write_recover(&state.cmd_override).insert(name.clone(), exe_str);
        crate::locks::write_recover(&state.enabled_override).insert(name.clone(), true);
        state.cudart_roots.lock().await.insert(name.clone(), cudart_str);
        if let Some(eng) = state.cfg.engines.iter().find(|e| e.name == name) {
            if crate::detect::gate_ok(eng.hardware_gate.as_ref(), crate::detect::max_compute_cap()) {
                crate::locks::write_recover(&state.routable).insert(name.clone());
            }
        }
        state.versions.lock().await.insert(name.clone(), norm_ver.clone());
        Ok(norm_ver)
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&engine_staging);
        let _ = std::fs::remove_dir_all(&cudart_staging);
        for z in &temp_zips {
            let _ = std::fs::remove_file(z);
        }
    }
    state.updating.lock().await.remove(&name);
    result.map_err(|e| e.to_string())
}

fn update_log_path(cfg_path: &std::path::Path, name: &str) -> std::path::PathBuf {
    let dir = cfg_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("logs"))
        .unwrap_or_else(|| std::path::PathBuf::from("logs"));
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{}-update.log", name))
}

fn append_update_log(logpath: &std::path::Path, line: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(logpath) {
        let _ = writeln!(f, "{}", line);
    }
}

/// Update llama.cpp: download + extract ke staging dir (install lama utuh) ->
/// swap dir (backup + rename) -> copy cudart ke staging -> bump version.
/// Engine baru dihentikan setelah staging tervalidasi; restart hanya jika
/// engine sedang jalan sebelum update. Tanpa digest kriptografis (sha2 tidak
/// tersedia offline): verifikasi = ukuran asset + CRC32 zip + exe di staging.
pub async fn run_llama_update(state: Arc<AppState>, name: String) -> Result<String, String> {
    let logpath = update_log_path(&state.cfg_path, &name);
    let fail = |msg: String| -> Result<String, String> {
        append_update_log(&logpath, &format!("[serve-win] ERROR: {}", msg));
        Err(msg)
    };
    let Some(e) = state.cfg.engines.iter().find(|e| e.name == name) else {
        return fail(format!("unknown engine '{}'", name));
    };
    if e.kind != crate::config::EngineKind::Llama {
        return fail(format!("engine '{}' is not a llama engine", name));
    }
    let eff_cmd = crate::router::effective_cmd(&state, e);
    if eff_cmd.contains("CHANGE-ME") {
        return fail(format!("engine '{}' is not installed", name));
    }
    let Some(repo) = e.repo.clone() else {
        return fail(format!("engine '{}' has no repo configured", name));
    };
    let mut prev_cfg = None;
    state.updating.lock().await.insert(name.clone());
    let cudart_root = state
        .cudart_roots
        .lock()
        .await
        .get(&name)
        .cloned()
        .or_else(|| e.cudart_root.clone());
    let preferred_cuda = preferred_cuda_for_engine(&state, e, cudart_root.as_deref());
    let cfg_path = state.cfg_path.clone();
    let state2 = Arc::clone(&state);
    let target = std::path::Path::new(&eff_cmd)
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();
    let pid = std::process::id();
    let stem = target
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "install".to_string());
    let staging = target.with_file_name(format!("{stem}.staging-{pid}"));
    let backup = target.with_file_name(format!("{stem}.backup-{pid}"));
    let zip_path = target
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .join(format!(".{stem}.update-{pid}.zip"));
    enum LlamaUpdateOutcome { Updated(String), UpToDate(String) }
    let result: anyhow::Result<LlamaUpdateOutcome> = async {
        use std::io::Write;
        let mut log = std::fs::File::create(&logpath)?;
        let client = &state2.http;
        let rel_val: Value = client
            .get(format!("https://api.github.com/repos/{}/releases?per_page=10", repo))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let releases = rel_val
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("unexpected GitHub releases response (expected array)"))?;
        let (tag, aname, url, expected_size) = select_llama_release(releases, preferred_cuda)?;
        let st_probe = Arc::clone(&state2);
        let cmd_probe = eff_cmd.clone();
        let probed = tokio::task::spawn_blocking(move || {
            st_probe.probe_engine_cmd(std::path::Path::new(&cmd_probe))
        })
        .await
        .ok()
        .flatten();
        if let (Some(cur_b), Some(tag_b)) = (probed, crate::probe::parse_build_from_tag(&tag)) {
            if cur_b >= tag_b {
                let norm = crate::probe::normalize_build(cur_b);
                writeln!(log, "[serve-win] {name} already at {norm} (target {tag}); skipping download")?;
                state2.versions.lock().await.insert(name.clone(), norm.clone());
                state2.updates.lock().await.remove(&name);
                state2.updating.lock().await.remove(&name);
                return Ok(LlamaUpdateOutcome::UpToDate(norm));
            }
        }
        // Jangan timpa dir install yang dipakai engine lain.
        if state2.cfg.engines.iter().any(|o| {
            if o.name == name { return false; }
            let o_cmd = crate::router::effective_cmd(&state2, o);
            std::path::Path::new(&o_cmd).parent() == Some(target.as_path())
        }) {
            anyhow::bail!("another engine is installed in {}", target.display());
        }
        writeln!(log, "[serve-win] update {} -> {} ({})", name, tag, aname)?;
        writeln!(log, "[serve-win] download {} ...", aname)?;
        let mut zip_file = std::fs::File::create(&zip_path)?;
        let mut resp = client
            .get(&url)
            .send()
            .await?
            .error_for_status()?;
        let mut downloaded: u64 = 0;
        while let Some(chunk) = resp.chunk().await? {
            zip_file.write_all(&chunk)?;
            downloaded = downloaded.saturating_add(chunk.len() as u64);
        }
        zip_file.flush()?;
        if expected_size > 0 && downloaded != expected_size {
            anyhow::bail!("download size mismatch for {aname}: got {downloaded}, expected {expected_size}");
        }
        writeln!(log, "[serve-win] {downloaded} bytes; extract ke {} ...", staging.display())?;
        writeln!(log, "[serve-win] note: SHA-256 digest not verified offline; using size + zip CRC32 + exe presence")?;
        std::fs::create_dir_all(&staging)?;
        let mut zip_reader = std::fs::File::open(&zip_path)?;
        extract_zip(&mut zip_reader, &staging)?;
        if !staging.join("llama.exe").exists() && !staging.join("llama-server.exe").exists() {
            anyhow::bail!("extracted staging has no llama.exe / llama-server.exe");
        }
        if let Some(root) = cudart_root.filter(|r| !r.is_empty()) {
            writeln!(log, "[serve-win] copy cudart/cublas/gemm dr {}", root)?;
            copy_cudart(std::path::Path::new(&root), &staging)?;
        }
        prev_cfg = state2.mgr.stop_returning_cfg(&name).await;
        if target.exists() {
            std::fs::rename(&target, &backup)?;
        }
        if let Err(e) = std::fs::rename(&staging, &target) {
            // Rollback: kembalikan install lama.
            if backup.exists() {
                if let Err(rb) = std::fs::rename(&backup, &target) {
                    anyhow::bail!(
                        "swap failed ({e}); rollback also failed ({rb}): \
                         install corrupted; backup at {} and staging at {}",
                        backup.display(),
                        staging.display()
                    );
                }
            }
            anyhow::bail!("swap failed: {e}");
        }
        let _ = std::fs::remove_dir_all(&backup);
        let _ = std::fs::remove_file(&zip_path);
        let norm_ver = crate::probe::parse_build_from_tag(&tag)
            .map(crate::probe::normalize_build)
            .unwrap_or_else(|| tag.clone());
        set_toml_fields(
            &cfg_path,
            &name,
            &[("version", toml::Value::String(norm_ver.clone()))],
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
        writeln!(log, "[serve-win] selesai: {}", norm_ver)?;
        Ok(LlamaUpdateOutcome::Updated(norm_ver))
    }
    .await;
    state.updating.lock().await.remove(&name);
    if result.is_err() {
        // Bersihkan artefak staging (backup hanya dihapus jika target sudah ada).
        let _ = std::fs::remove_dir_all(&staging);
        let _ = std::fs::remove_file(&zip_path);
    }
    match result {
        Ok(LlamaUpdateOutcome::UpToDate(ver)) => Ok(ver),
        Ok(LlamaUpdateOutcome::Updated(tag)) => {
            state.versions.lock().await.insert(name.clone(), tag.clone());
            if let Some(restart_cfg) = prepare_restart_cfg(&state, e, prev_cfg) {
                if state.mgr.start(&restart_cfg).await.is_ok()
                    && wait_ready(&state.http, restart_cfg.port, state.cfg.router.swap.swap_timeout_s).await
                {
                    *crate::locks::lock_recover(&state.active_model) = None;
                } else {
                    let _ = state.mgr.stop(&name).await;
                    let msg = format!("updated to {tag} but engine restart failed");
                    append_update_log(&logpath, &format!("[serve-win] ERROR: {msg}"));
                    let _ = check_updates(Arc::clone(&state)).await;
                    return Err(msg);
                }
            }
            let _ = check_updates(Arc::clone(&state)).await;
            Ok(tag)
        }
        Err(err) => {
            let msg = err.to_string();
            append_update_log(&logpath, &format!("[serve-win] ERROR: {}", msg));
            if !state.mgr.is_running(&name).await {
                if let Some(restart_cfg) = prepare_restart_cfg(&state, e, prev_cfg) {
                    let _ = state.mgr.start(&restart_cfg).await;
                }
            }
            let _ = check_updates(Arc::clone(&state)).await;
            Err(msg)
        }
    }
}

/// Poll GET /v1/models sampai up atau timeout.
pub(crate) async fn wait_ready(client: &reqwest::Client, port: u16, timeout_s: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    let url = format!("http://127.0.0.1:{}/v1/models", port);
    loop {
        if client.get(&url).send().await.map(|r| r.status().is_success()).unwrap_or(false) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Poll `ready_path` (fallback once to `/v1/models` on 404) until ready or timeout.
pub(crate) async fn wait_ready_external(
    client: &reqwest::Client,
    port: u16,
    ready_path: &str,
    timeout_s: u64,
    api_key: Option<&str>,
    mgr: &crate::engine::Manager,
    engine_name: &str,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(timeout_s);
    let mut current_path = if ready_path.starts_with('/') {
        ready_path.to_string()
    } else {
        format!("/{}", ready_path)
    };
    let mut fallback_used = false;
    while Instant::now() < deadline {
        if !mgr.is_running(engine_name).await {
            return Err(format!("engine '{}' exited before becoming ready", engine_name));
        }
        let url = format!("http://127.0.0.1:{}{}", port, current_path);
        let mut req = client.get(&url);
        if let Some(k) = api_key {
            if !k.is_empty() {
                req = req.bearer_auth(k);
            }
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    return Ok(());
                }
                if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
                    return Err(format!("engine '{}' ready probe failed: HTTP {}", engine_name, status));
                }
                if status == reqwest::StatusCode::NOT_FOUND {
                    if !fallback_used && current_path != "/v1/models" {
                        fallback_used = true;
                        current_path = "/v1/models".to_string();
                        continue;
                    }
                    return Err(format!("engine '{}' ready probe failed: HTTP 404 at {}", engine_name, current_path));
                }
                if status.is_server_error() {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
                return Err(format!("engine '{}' ready probe failed: HTTP {}", engine_name, status));
            }
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    }
    Err(format!("engine '{}' ready probe timed out after {}s", engine_name, timeout_s))
}

/// diverifikasi crate `zip` saat entry dibaca sampai EOF.
pub(crate) fn extract_zip_capped<R: std::io::Read + std::io::Seek>(
    reader: R,
    target: &std::path::Path,
    cap: u64,
) -> anyhow::Result<()> {
    let mut za = zip::ZipArchive::new(reader)?;
    for i in 0..za.len() {
        let mut f = za.by_index(i)?;
        let name = f.name().to_string();
        if name.contains("..") { continue; }
        let out = target.join(&name);
        // containment: entri absolut/prefix/drive jatuh di luar target setelah join
        if !out.starts_with(target) { continue; }
        if f.is_dir() { std::fs::create_dir_all(&out)?; continue; }
        if let Some(p) = out.parent() { std::fs::create_dir_all(p)?; }
        if f.size() > cap {
            anyhow::bail!("zip entry '{}' too large: {} > {}", name, f.size(), cap);
        }
        use std::io::Read;
        let mut dest = std::fs::File::create(&out)?;
        let written = std::io::copy(&mut f.by_ref().take(cap + 1), &mut dest)?;
        drop(dest);
        if written > cap {
            let _ = std::fs::remove_file(&out);
            anyhow::bail!("zip entry '{}' exceeded cap: > {} bytes", name, cap);
        }
    }
    Ok(())
}

pub(crate) fn extract_zip<R: std::io::Read + std::io::Seek>(reader: R, target: &std::path::Path) -> anyhow::Result<()> {
    extract_zip_capped(reader, target, 2 * 1024 * 1024 * 1024)
}

/// Copy .dll cudart/cublas/gemm dr root ke target.
pub(crate) fn copy_cudart(root: &std::path::Path, target: &std::path::Path) -> anyhow::Result<()> {
    if !root.is_dir() { return Ok(()); }
    for entry in std::fs::read_dir(root)? {
        let p = entry?.path();
        let Some(fname) = p.file_name() else { continue };
        if is_cuda_runtime_dll(&fname.to_string_lossy()) {
            std::fs::copy(&p, target.join(fname))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{select_cudart_asset, should_offer_update};

    #[test]
    fn should_offer_update_cases() {
        assert!(!should_offer_update("b13689", Some(13689), Some("b13171")));
        assert!(!should_offer_update("b13683", Some(13689), Some("b13689")));
        assert!(should_offer_update("b13700", Some(13689), Some("b13689")));
        assert!(should_offer_update("prism-b12390-abc1234", Some(12389), Some("b12389")));
        assert!(!should_offer_update("nightly-2026", Some(13689), Some("b13689")));
        assert!(should_offer_update("b13700", None, Some("b13689")));
        assert!(should_offer_update("v2.0", None, Some("v1.0")));
    }
    #[test]
    fn select_cudart_asset_exact_and_fallback() {
        let mk = |name: &str| serde_json::json!({"name": name, "browser_download_url": format!("https://example.invalid/{name}")});
        let assets = vec![
            mk("llama-b13700-bin-win-cuda-13.5-x64.zip"),
            mk("cudart-llama-bin-win-cuda-13.1-x64.zip"),
            mk("cudart-llama-bin-win-cuda-13.5-x64.zip"),
            mk("cudart-llama-bin-win-cuda-12.4-x64.zip"),
        ];
        assert_eq!(
            select_cudart_asset(&assets, (13, 5)).map(|a| a["name"].as_str()),
            Some(Some("cudart-llama-bin-win-cuda-13.5-x64.zip"))
        );
        // Exact missing: same-major fallback (13.1, not 12.4).
        assert_eq!(
            select_cudart_asset(&assets, (13, 3)).map(|a| a["name"].as_str()),
            Some(Some("cudart-llama-bin-win-cuda-13.1-x64.zip"))
        );
        // Wrong major only: no fallback across majors.
        assert_eq!(select_cudart_asset(&assets, (11, 8)), None);
    }
    #[test]
    fn copy_dlls_cuda_only_filters_engine_plugins() {
        let base = std::env::temp_dir().join(format!("rust-serve-cudart-test-{}", std::process::id()));
        let src = base.join("src");
        let dst = base.join("dst");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        for f in ["cudart64_12.dll", "cublas64_12.dll", "cublasLt64_12.dll", "ggml-cuda.dll", "llama.dll", "mtmd.dll"] {
            std::fs::write(src.join(f), b"new").unwrap();
        }
        std::fs::write(dst.join("cudart64_12.dll"), b"existing").unwrap();
        super::copy_dlls_skip_existing(&src, &dst, true).unwrap();
        assert_eq!(std::fs::read(dst.join("cudart64_12.dll")).unwrap(), b"existing");
        assert!(dst.join("cublas64_12.dll").is_file());
        assert!(dst.join("cublasLt64_12.dll").is_file());
        assert!(!dst.join("ggml-cuda.dll").exists());
        assert!(!dst.join("llama.dll").exists());
        assert!(!dst.join("mtmd.dll").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    // --- wait_ready_external ---

    async fn running_mgr() -> crate::engine::Manager {
        let mgr = crate::engine::Manager::default();
        let mut cfg = crate::config::EngineCfg::default();
        cfg.name = "ext-test".to_string();
        cfg.cmd = "cmd".to_string();
        cfg.args = vec!["/C".into(), "ping -n 100 127.0.0.1 > nul".into()];
        cfg.port = 1;
        mgr.start(&cfg).await.unwrap();
        mgr
    }

    async fn mock_server(
        status: impl Fn(&str) -> u16 + Send + Sync + 'static,
    ) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else { break };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&buf);
                let path = text.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("").to_string();
                let auth = text.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    (k.eq_ignore_ascii_case("authorization")).then(|| v.trim().to_string())
                });
                seen2.lock().unwrap().push((path.clone(), auth));
                let code = status(&path);
                let reason = match code { 200 => "OK", 401 => "Unauthorized", 404 => "Not Found", _ => "X" };
                let _ = stream.write_all(format!("HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await;
            }
        });
        (port, seen)
    }

    #[tokio::test]
    async fn wait_ready_external_2xx_sends_bearer() {
        let mgr = running_mgr().await;
        let (port, seen) = mock_server(|_| 200).await;
        let r = super::wait_ready_external(&reqwest::Client::new(), port, "/health", 5, Some("secret"), &mgr, "ext-test").await;
        assert!(r.is_ok(), "{r:?}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "/health");
        assert_eq!(seen[0].1.as_deref(), Some("Bearer secret"));
    }

    #[tokio::test]
    async fn wait_ready_external_401_fails_fast() {
        let mgr = running_mgr().await;
        let (port, _) = mock_server(|_| 401).await;
        let r = super::wait_ready_external(&reqwest::Client::new(), port, "/health", 5, None, &mgr, "ext-test").await;
        assert!(r.is_err());
    }

    #[tokio::test]
    async fn wait_ready_external_404_falls_back_once() {
        let mgr = running_mgr().await;
        let (port, seen) = mock_server(|p| if p == "/v1/models" { 200 } else { 404 }).await;
        let r = super::wait_ready_external(&reqwest::Client::new(), port, "/health", 5, None, &mgr, "ext-test").await;
        assert!(r.is_ok(), "{r:?}");
        let paths: Vec<_> = seen.lock().unwrap().iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(paths, vec!["/health", "/v1/models"]);
    }

    #[tokio::test]
    async fn wait_ready_external_double_404_fails_fast() {
        let mgr = running_mgr().await;
        let (port, seen) = mock_server(|_| 404).await;
        let r = super::wait_ready_external(&reqwest::Client::new(), port, "/health", 5, None, &mgr, "ext-test").await;
        assert!(r.is_err());
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

}
