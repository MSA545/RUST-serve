use crate::{config::Config, engine};
use crate::toml_edit::set_toml_field;
use crate::update::wait_ready;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures::Stream;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

pub type Shared = Arc<AppState>;

pub struct AppState {
    pub cfg: Config,
    pub mgr: engine::Manager,
    /// Engine yang enabled AND gate-ok (dihitung di main).
    pub routable: std::sync::RwLock<HashSet<String>>,
    /// Runtime cmd override per engine (install/discovery; persist-first, in-memory terapkan segera).
    pub cmd_override: std::sync::RwLock<HashMap<String, String>>,
    /// Runtime enabled override per engine (install/remove; persist-first).
    pub enabled_override: std::sync::RwLock<HashMap<String, bool>>,
    /// Cache hasil probe `--version` (success only).
    pub probe_cache: std::sync::Mutex<crate::probe::ProbeCache>,
    /// Serialize concurrent swaps.
    pub swap_lock: tokio::sync::Mutex<()>,
    /// Request yang lagi diproses/di-stream (buat drain-in-flight).
    pub in_flight: AtomicUsize,
    /// true pas swap dalam proses; request baru nunggu sampai false.
    pub draining: AtomicBool,
    /// engine -> latest tag, hasil check_updates.
    pub updates: Arc<tokio::sync::Mutex<HashMap<String, String>>>,
    /// Engine yang update_cmd-nya lagi jalan (buat status tombol).
    pub updating: Arc<tokio::sync::Mutex<HashSet<String>>>,
    /// Path engines.toml (dipakai updater buat nulis cudart_root/version).
    pub cfg_path: std::path::PathBuf,
    /// Override cudart_root per engine (di-edit via UI bar; persist ke engines.toml).
    pub cudart_roots: Arc<tokio::sync::Mutex<HashMap<String, String>>>,
    /// Runtime version per engine (dibump pas update); penggantian cfg immutable.
    pub versions: Arc<tokio::sync::Mutex<HashMap<String, String>>>,
    /// Runtime-registered models (id -> disk path) from Scan.
    pub registered_models: std::sync::RwLock<HashMap<String, String>>,
    /// Per-engine multi-profile custom serve args (synced live from UI Save/Clear/Delete).
    pub custom_args: std::sync::RwLock<crate::custom_args::CustomArgs>,
    /// Active (model_id, engine_name) currently served.
    pub active_model: std::sync::Mutex<Option<(String, String)>>,
    /// Preferred engine per model_id (set by Serve / auto-swap).
    pub preferred: std::sync::Mutex<HashMap<String, String>>,
    /// Per-model preferred engine (model id -> engine name), set by every successful
    /// spawn (manual Serve or auto-swap) so later chat requests stay on that engine.
    /// Last model spawned per engine (engine -> model id), for single-model subtitles.
    pub last_served: std::sync::Mutex<HashMap<String, String>>,
    /// Shared HTTP client: connect/idle-stream timeouts only, never a total
    /// timeout (long streaming chats are legitimate). Built once in http_client().
    pub http: reqwest::Client,
}

/// Build the shared HTTP client. `read_timeout` bounds each read (including the
/// wait for response headers) and resets on a successful read, so a stalled
/// stream fails instead of hanging forever while long prefill/streaming is
/// still allowed. No total `timeout()`: that would kill legitimate streams.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("serve-win")
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(600))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

impl AppState {
    pub fn register_models(&self, models: HashMap<String, String>) {
        *crate::locks::write_recover(&self.registered_models) = models;
    }

    pub fn probe_engine_cmd(&self, exe: &std::path::Path) -> Option<u32> {
        crate::locks::lock_recover(&self.probe_cache).probe_cached(exe)
    }
}

/// Effective cmd: runtime override wins over the (immutable) config value.
pub fn effective_cmd(state: &AppState, engine: &crate::config::EngineCfg) -> String {
    crate::locks::read_recover(&state.cmd_override)
        .get(&engine.name)
        .cloned()
        .unwrap_or_else(|| engine.cmd.clone())
}

/// Effective enabled flag: runtime override wins over the config value.
pub fn effective_enabled(state: &AppState, engine: &crate::config::EngineCfg) -> bool {
    crate::locks::read_recover(&state.enabled_override)
        .get(&engine.name)
        .copied()
        .unwrap_or(engine.enabled)
}

/// Clone `EngineCfg` with active runtime `cmd` (and synced `cwd` when `cmd_override` is set).
pub fn effective_engine_cfg(state: &AppState, engine: &crate::config::EngineCfg) -> crate::config::EngineCfg {
    let mut cfg = engine.clone();
    if let Some(over) = crate::locks::read_recover(&state.cmd_override).get(&engine.name).cloned() {
        if let Some(parent) = std::path::Path::new(&over).parent() {
            let p = parent.to_string_lossy().into_owned();
            if !p.is_empty() {
                cfg.cwd = Some(p);
            }
        }
        cfg.cmd = over;
    }
    cfg
}




/// Set cudart_root engine: persist dulu, baru update runtime map (biar tidak divergen).
pub async fn set_cudart_root(state: Arc<AppState>, name: String, value: String) -> Result<(), String> {
    set_toml_field(&state.cfg_path, &name, "cudart_root", &toml::Value::String(value.clone()))?;
    state.cudart_roots.lock().await.insert(name, value);
    Ok(())
}
/// Persist uninstall engine: stop proses, enabled=false saja (cmd tetap disimpan agar
/// startup discovery tidak mengira ini template CHANGE-ME dan me-re-enable),
/// lalu update runtime override + routable + versions.
pub async fn remove_engine(state: Arc<AppState>, name: String) -> Result<(), String> {
    state.mgr.stop(&name).await;
    state.updates.lock().await.remove(&name);
    state.versions.lock().await.remove(&name);
    {
        let mut m = crate::locks::lock_recover(&state.active_model);
        if m.as_ref().map(|(_, e)| e.as_str()) == Some(name.as_str()) { *m = None; }
    }
    crate::locks::lock_recover(&state.preferred).retain(|_, e| e != &name);
    crate::locks::lock_recover(&state.last_served).remove(&name);
    crate::toml_edit::set_toml_fields(
        &state.cfg_path,
        &name,
        &[("enabled", toml::Value::Boolean(false))],
    )?;
    crate::locks::write_recover(&state.enabled_override).insert(name.clone(), false);
    crate::locks::write_recover(&state.routable).remove(&name);
    Ok(())
}

/// Install engine dir: validate exe by engine name, check exclusivity, probe, then persist
/// (cmd + version + cwd + enabled) in one batched write and update runtime state so
/// Start works without restart. Any failure touches nothing.
pub async fn install_engine_dir(state: Arc<AppState>, name: String, dir: String) -> Result<(), String> {
    let dir_path = std::path::Path::new(&dir);
    let exe_name = crate::probe::exe_name_for_engine(&name);
    let exe_path = dir_path.join(exe_name);
    if !exe_path.is_file() {
        return Err(format!(
            "engine '{}': expected exe '{}' not found in '{}'",
            name, exe_name, dir
        ));
    }
    let target_canon = std::fs::canonicalize(dir_path)
        .unwrap_or_else(|_| dir_path.to_path_buf())
        .to_string_lossy()
        .to_ascii_lowercase();
    for other in &state.cfg.engines {
        if other.name == name {
            continue;
        }
        let other_cmd = effective_cmd(&state, other);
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
                    "engine '{}': directory '{}' is already used by '{}'",
                    name, dir, other.name
                ));
            }
        }
    }
    let st_probe = Arc::clone(&state);
    let exe_probe = exe_path.clone();
    let probed = tokio::task::spawn_blocking(move || st_probe.probe_engine_cmd(&exe_probe))
        .await
        .map_err(|e| format!("probe task failed: {e}"))?;
    let Some(build) = probed else {
        return Err(format!(
            "engine '{}': '{}' failed --version probe",
            name,
            exe_path.display()
        ));
    };
    let exe_str = exe_path.to_string_lossy().into_owned();
    let norm_ver = crate::probe::normalize_build(build);
    let fields: Vec<(&str, toml::Value)> = vec![
        ("cmd", toml::Value::String(exe_str.clone())),
        ("version", toml::Value::String(norm_ver.clone())),
        ("cwd", toml::Value::String(dir)),
        ("enabled", toml::Value::Boolean(true)),
    ];
    crate::toml_edit::set_toml_fields(&state.cfg_path, &name, &fields)?;
    crate::locks::write_recover(&state.cmd_override).insert(name.clone(), exe_str);
    crate::locks::write_recover(&state.enabled_override).insert(name.clone(), true);
    if let Some(eng) = state.cfg.engines.iter().find(|e| e.name == name) {
        if crate::detect::gate_ok(eng.hardware_gate.as_ref(), crate::detect::max_compute_cap()) {
            crate::locks::write_recover(&state.routable).insert(name.clone());
        }
    }
    state.versions.lock().await.insert(name, norm_ver);
    Ok(())
}
/// RAII in-flight counter: +1 pas acquire, -1 pas drop.
/// Drop ke-cover client cancel / future drop -> gak bocor.
struct FlightGuard(Shared);
impl FlightGuard {
    fn acquire(s: Shared) -> Self {
        s.in_flight.fetch_add(1, Ordering::SeqCst);
        FlightGuard(s)
    }
}
impl Drop for FlightGuard {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// RAII draining flag: set true pas enter, false pas drop.
/// Drop ke-cover cancel saat drain/wait_ready/start -> gak nyangkut.
pub(crate) struct DrainGuard(Shared);
impl DrainGuard {
    pub(crate) fn enter(s: Shared) -> Self {
        s.draining.store(true, Ordering::SeqCst);
        DrainGuard(s)
    }
}
impl Drop for DrainGuard {
    fn drop(&mut self) {
        self.0.draining.store(false, Ordering::SeqCst);
    }
}

/// Stream wrapper: pegang FlightGuard sampai stream EOF / client disconnect.
struct GuardedStream<S> {
    inner: Pin<Box<S>>,
    _guard: FlightGuard,
}
impl<S: Stream + Send + 'static> Stream for GuardedStream<S> {
    type Item = S::Item;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

pub fn router(state: Shared) -> Router {
    Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat))
        .with_state(state)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupportedModel {
    pub id: String,
    pub path: Option<String>,
    pub is_catalog_native: bool,
}

pub fn has_model_arg(engine: &crate::config::EngineCfg) -> bool {
    crate::custom_args::custom_args_have_model_arg(&engine.args)
}

pub fn extract_model_path(engine: &crate::config::EngineCfg) -> Option<String> {
    crate::custom_args::extract_model_value(&engine.args)
}

/// Parse trailing numeric shard suffix (`-<idx>-of-<total>`, case-insensitive `-of-`)
/// and return the base model stem if present.
pub fn parse_gguf_shard_base(stem: &str) -> Option<&str> {
    let lower = stem.to_ascii_lowercase();
    let of_pos = lower.rfind("-of-")?;
    let before_of = &stem[..of_pos];
    let total_part = &stem[of_pos + 4..];
    if total_part.is_empty()
        || !total_part.bytes().all(|b| b.is_ascii_digit())
        || !total_part.bytes().any(|b| b != b'0')
    {
        return None;
    }
    let (base, idx_part) = before_of.rsplit_once('-')?;
    if base.is_empty() || idx_part.is_empty() || !idx_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(base)
}

/// Resolve launch path for `--model`: when `path` is a sharded GGUF parent directory,
/// pick the lexicographically first matching shard `.gguf` file (`*-00001-of-*.gguf`).
/// Keeps Explorer's `DiscModel.path` directory intact and separate.
pub fn resolve_launch_path(path: &str, model_id: &str) -> Option<String> {
    let p = std::path::Path::new(path);
    if !p.is_dir() {
        return Some(path.to_string());
    }
    let rd = std::fs::read_dir(p).ok()?;
    let mut matches: Vec<(String, std::path::PathBuf)> = Vec::new();
    for ent in rd.flatten() {
        if !ent.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let fname = ent.file_name().to_string_lossy().into_owned();
        let lower = fname.to_ascii_lowercase();
        if !lower.ends_with(".gguf")
            || lower.contains("mmproj")
            || lower.contains("ngram")
            || lower.contains("draft")
        {
            continue;
        }
        let fp = ent.path();
        let stem = fp.file_stem().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
        if parse_gguf_shard_base(&stem) == Some(model_id) {
            matches.push((fname, fp));
        }
    }
    matches.sort_by(|a, b| a.0.cmp(&b.0));
    matches.into_iter().next().map(|(_, fp)| fp.to_string_lossy().into_owned())
}

pub fn is_gguf_path(path: &str, model_id: &str) -> bool {
    if path.to_ascii_lowercase().ends_with(".gguf") {
        return true;
    }
    let p = std::path::Path::new(path);
    p.is_dir() && resolve_launch_path(path, model_id).is_some()
}

pub fn is_engine_usable(state: &AppState, engine: &crate::config::EngineCfg) -> bool {
    effective_enabled(state, engine)
        && crate::locks::read_recover(&state.routable).contains(&engine.name)
        && !effective_cmd(state, engine).contains("CHANGE-ME")
        && !effective_cmd(state, engine).is_empty()
}

fn is_blocked_in_catalog(state: &AppState, model_id: &str) -> bool {
    let cfg = &state.cfg;
    let has_routable = cfg.engines.iter().any(|e| {
        is_engine_usable(state, e)
            && e.models.iter().any(|m| !m.non_routable && m.id == model_id)
    });
    if has_routable {
        return false;
    }
    let routable = crate::locks::read_recover(&state.routable);
    cfg.engines.iter().any(|e| {
        routable.contains(&e.name) && e.models.iter().any(|m| m.non_routable && m.id == model_id)
    })
}

pub fn effective_model_path(
    state: &AppState,
    registered: &HashMap<String, String>,
    model_id: &str,
    explicit_path: Option<&str>,
    custom: &crate::custom_args::CustomArgs,
) -> Option<String> {
    let cfg = &state.cfg;
    if let Some(p) = explicit_path {
        return Some(p.to_string());
    }
    if let Some(p) = cfg
        .engines
        .iter()
        .filter(|e| is_engine_usable(state, e))
        .find_map(|e| {
            e.models
                .iter()
                .find(|m| !m.non_routable && m.id == model_id)
                .and_then(|m| m.path.clone().or_else(|| extract_model_path(e)))
        })
    {
        return Some(p);
    }
    if let Some(p) = registered.get(model_id) {
        return Some(p.clone());
    }
    cfg.engines
        .iter()
        .filter(|e| is_engine_usable(state, e))
        .find_map(|e| {
            let profiles = custom.get(&e.name)?;
            let (_, raw) = crate::custom_args::select_profile(profiles, model_id, None)?;
            crate::custom_args::parse_custom_args(raw).model_path
        })
}

/// Shared compatibility helper: returns usable engines capable of serving `model_id`
/// (catalog-native engines first, then `--model` engines when the model path is GGUF).
/// Non-`--model` engines never appear as cross-engine targets.
pub fn compatible_engines_for_model<'a>(
    state: &'a AppState,
    registered: &HashMap<String, String>,
    model_id: &str,
    explicit_path: Option<&str>,
    custom: &crate::custom_args::CustomArgs,
) -> Vec<&'a crate::config::EngineCfg> {
    let cfg = &state.cfg;
    if is_blocked_in_catalog(state, model_id) {
        return Vec::new();
    }
    let path = effective_model_path(state, registered, model_id, explicit_path, custom);
    let custom_claimed = cfg.engines.iter().any(|e| {
        effective_enabled(state, e)
            && custom.get(&e.name).is_some_and(|p| {
                crate::custom_args::profile_expands_model(p, model_id, path.as_deref())
            })
    });
    if custom_claimed {
        return cfg
            .engines
            .iter()
            .filter(|e| {
                is_engine_usable(state, e)
                    && custom.get(&e.name).is_some_and(|p| {
                        crate::custom_args::profile_expands_model(p, model_id, path.as_deref())
                    })
            })
            .collect();
    }
    let is_gguf = path
        .as_deref()
        .map(|p| is_gguf_path(p, model_id))
        .unwrap_or(false);
    let mut out: Vec<&'a crate::config::EngineCfg> = Vec::new();
    for e in &cfg.engines {
        if is_engine_usable(state, e)
            && e.models.iter().any(|m| !m.non_routable && m.id == model_id)
        {
            out.push(e);
        }
    }
    if is_gguf {
        for e in &cfg.engines {
            if is_engine_usable(state, e)
                && (has_model_arg(e)
                    || custom.get(&e.name).is_some_and(|p| {
                        crate::custom_args::profile_expands_model(p, model_id, path.as_deref())
                    }))
                && !out.iter().any(|x| x.name == e.name)
            {
                out.push(e);
            }
        }
    }
    out
}

/// Shared compatibility helper: returns all routable models that `engine_name` can serve
/// (its own catalog models first, then other routable/scanned GGUF models if `has_model_arg`).
pub fn supported_models_for_engine(
    state: &AppState,
    registered: &HashMap<String, String>,
    engine_name: &str,
    custom: &crate::custom_args::CustomArgs,
) -> Vec<SupportedModel> {
    let cfg = &state.cfg;
    let Some(eng) = cfg.engines.iter().find(|e| e.name == engine_name) else {
        return Vec::new();
    };
    if !is_engine_usable(state, eng) {
        return Vec::new();
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for m in &eng.models {
        if m.non_routable || !seen.insert(m.id.clone()) {
            continue;
        }
        let path = m.path.clone().or_else(|| extract_model_path(eng));
        out.push(SupportedModel {
            id: m.id.clone(),
            path,
            is_catalog_native: true,
        });
    }
    let eng_profiles = custom.get(&eng.name);
    let can_serve_cross = |id: &str, path: Option<&str>| {
        has_model_arg(eng)
            || eng_profiles
                .is_some_and(|p| crate::custom_args::profile_expands_model(p, id, path))
    };
    if has_model_arg(eng) || eng_profiles.is_some_and(|p| p.keys().any(|k| k != "*")) {
        for other in &cfg.engines {
            if !is_engine_usable(state, other) {
                continue;
            }
            for m in &other.models {
                if m.non_routable
                    || seen.contains(&m.id)
                    || is_blocked_in_catalog(state, &m.id)
                {
                    continue;
                }
                let path = m.path.clone().or_else(|| extract_model_path(other));
                if can_serve_cross(&m.id, path.as_deref())
                    && path
                        .as_deref()
                        .map(|p| is_gguf_path(p, &m.id))
                        .unwrap_or(false)
                {
                    seen.insert(m.id.clone());
                    out.push(SupportedModel {
                        id: m.id.clone(),
                        path,
                        is_catalog_native: false,
                    });
                }
            }
        }
        let mut reg_ids: Vec<(&String, &String)> = registered.iter().collect();
        reg_ids.sort_by(|a, b| a.0.cmp(b.0));
        for (id, path) in reg_ids {
            if seen.contains(id)
                || is_blocked_in_catalog(state, id)
                || !is_gguf_path(path, id)
                || !can_serve_cross(id, Some(path.as_str()))
            {
                continue;
            }
            seen.insert(id.clone());
            out.push(SupportedModel {
                id: id.clone(),
                path: Some(path.clone()),
                is_catalog_native: false,
            });
        }
    }
    out
}

/// Compute engine row subtitle `(text, is_active)`:
/// - When running that engine and active model is recorded (or single supported model), show `active: <model>`.
/// - Otherwise show supported model IDs joined by `, `.
pub fn engine_subtitle(
    engine_name: &str,
    running: bool,
    active_model: Option<&(String, String)>,
    last_served: Option<&str>,
    supported: &[SupportedModel],
) -> (String, bool) {
    if running {
        if let Some((model_id, active_eng)) = active_model {
            if active_eng == engine_name {
                return (format!("active: {}", model_id), true);
            }
        }
        if supported.len() == 1 {
            return (format!("active: {}", supported[0].id), true);
        }
    }
    // One model only: last loaded on this engine, else first supported.
    let text = match last_served {
        Some(m) => m.to_string(),
        None => supported.first().map(|m| m.id.clone()).unwrap_or_default(),
    };
    (text, false)
}

/// Name-only Qwen4 n-gram PLE check (no `is_file()`): basename starts with
/// `qwen4-`, contains `ngram`, ends with `.gguf` (all case-insensitive).
pub(crate) fn is_qwen4_ngram_ple(path: &str) -> bool {
    let Some(name) = std::path::Path::new(path).file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.starts_with("qwen4-") && lower.contains("ngram") && lower.ends_with(".gguf")
}

/// True iff `args` carries `--ple <path>` / `--ple=<path>` pointing at a
/// Qwen4 n-gram PLE GGUF (name-based only, safe on the UI render path).
pub(crate) fn args_have_qwen4_ngram_ple(args: &[String]) -> bool {
    args.iter().enumerate().any(|(idx, arg)| {
        if arg == "--ple" {
            args.get(idx + 1).is_some_and(|ple| is_qwen4_ngram_ple(ple.as_str()))
        } else {
            arg.strip_prefix("--ple=").is_some_and(|ple| is_qwen4_ngram_ple(ple))
        }
    })
}

/// Return the first missing numbered GGUF shard, unless `--ple` supplies Qwen4's
/// second logical shard as an existing n-gram table.

pub fn missing_shards_with_ple(path: &str, args: &[String]) -> Option<String> {
    let p = if std::path::Path::new(path).is_dir() {
        let mut first: Vec<(String, std::path::PathBuf)> = Vec::new();
        for ent in std::fs::read_dir(path).ok()? {
            let Ok(ent) = ent else { continue };
            if !ent.file_type().map(|t| t.is_file()).unwrap_or(false) { continue; }
            let fname = ent.file_name().to_string_lossy().into_owned();
            let lower = fname.to_ascii_lowercase();
            if lower.contains("-00001-of-") && lower.ends_with(".gguf") {
                first.push((fname, ent.path()));
            }
        }
        first.sort();
        first.into_iter().next()?.1
    } else {
        std::path::PathBuf::from(path)
    };
    let name = p.file_name()?.to_string_lossy().into_owned();
    let head = name.split("-00001-of-").next()?;
    let total: usize = name.split("-of-").nth(1)?.split('.').next()?.parse().ok()?;
    let dir = p.parent()?;
    let ple_companion_exists = total == 2
        && head.to_ascii_lowercase().starts_with("qwen4-")
        && args.iter().enumerate().any(|(idx, arg)| {
            if arg == "--ple" {
                args.get(idx + 1)
                    .is_some_and(|ple| std::path::Path::new(ple).is_file() && is_qwen4_ngram_ple(ple))
            } else {
                arg.strip_prefix("--ple=")
                    .is_some_and(|ple| std::path::Path::new(ple).is_file() && is_qwen4_ngram_ple(ple))
            }
        });
    for k in 1..=total {
        if k == 2 && ple_companion_exists {
            continue;
        }
        let cand = dir.join(format!("{}-{:05}-of-{:05}.gguf", head, k, total));
        if !cand.exists() {
            return Some(cand.file_name().unwrap().to_string_lossy().into_owned());
        }
    }
    None
}


/// Build `/v1/models` JSON payload: routable catalog + runtime-registered models.
fn list_models_value(s: &AppState) -> Value {
    let mut data = Vec::new();
    let mut catalog_ids = HashSet::new();
    for e in &s.cfg.engines {
        if !crate::locks::read_recover(&s.routable).contains(&e.name) {
            continue;
        }
        for m in &e.models {
            catalog_ids.insert(m.id.clone());
            if m.non_routable { continue; }
            data.push(json!({
                "id": m.id, "object": "model", "owned_by": e.name, "size_gib": m.size_gib,
            }));
        }
    }
    let reg = crate::locks::read_recover(&s.registered_models);
    let mut reg_ids: Vec<String> = reg
        .keys()
        .filter(|id| !catalog_ids.contains(*id))
        .cloned()
        .collect();
    reg_ids.sort();
    let custom = crate::locks::read_recover(&s.custom_args);
    for id in reg_ids {
        if let Some(eng) = compatible_engines_for_model(s, &reg, &id, None, &custom).into_iter().next() {
            data.push(json!({
                "id": id, "object": "model", "owned_by": eng.name,
            }));
        }
    }
    json!({ "object": "list", "data": data })
}

/// Catalog merged dari config, HANYA engine routable, plus runtime-registered models.
async fn list_models(State(s): State<Shared>) -> impl IntoResponse {
    Json(list_models_value(&s))
}

/// Preferred engine for a model (set by last successful spawn), if still valid.
fn apply_preferred<'a>(
    cfg: &'a Config,
    preferred: &HashMap<String, String>,
    model: &str,
) -> Option<&'a crate::config::EngineCfg> {
    let name = preferred.get(model)?;
    cfg.engines.iter().find(|e| e.name == *name)
}

/// Resolve model id ke `(engine, optional disk path)` using `compatible_engines_for_model`.
fn resolve_model_engine<'a>(
    state: &'a AppState,
    registered: &HashMap<String, String>,
    model: &str,
    custom: &crate::custom_args::CustomArgs,
) -> Option<(&'a crate::config::EngineCfg, Option<String>)> {
    let eng = compatible_engines_for_model(state, registered, model, None, custom)
        .into_iter()
        .next()?;
    let catalog_path = eng
        .models
        .iter()
        .find(|m| !m.non_routable && m.id == model)
        .map(|m| m.path.clone());
    let path = match catalog_path {
        Some(p) => p,
        None => registered.get(model).cloned(),
    };
    Some((eng, path))
}

/// Shared spawn helper untuk router auto-swap dan manual Serve:
/// drain in-flight -> stop engine aktif lama + target -> start (substituted args jika ada path) -> wait_ready -> simpan active model.
/// Caller harus pegang `swap_lock`.
pub async fn spawn_and_wait(
    state: &Arc<AppState>,
    engine: &crate::config::EngineCfg,
    model_id: &str,
    path: Option<&str>,
) -> Result<(), (StatusCode, String)> {
    let effective = {
        let custom = crate::locks::read_recover(&state.custom_args);
        crate::custom_args::effective_args(engine, model_id, path, &custom)
    };
    // Reject empty `--model ""` / `-m ""` / `--model=` / `-m=` sentinel before draining/stopping;
    // capture the last non-empty model path for `missing_shards_with_ple`.
    let mut last_model: Option<String> = None;
    {
        let mut iter = effective.iter();
        while let Some(tok) = iter.next() {
            if tok == "--model" || tok == "-m" {
                match iter.next() {
                    Some(v) if !v.trim().is_empty() => last_model = Some(v.clone()),
                    _ => {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            format!("engine '{}' has empty --model value; select a model or set --model in custom args", engine.name),
                        ));
                    }
                }
            } else if let Some(val) = tok.strip_prefix("--model=").or_else(|| tok.strip_prefix("-m=")) {
                if val.trim().is_empty() {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        format!("engine '{}' has empty --model value; select a model or set --model in custom args", engine.name),
                    ));
                }
                last_model = Some(val.to_string());
            }
        }
    }
    let check_path = path.map(|p| p.to_string()).or(last_model);
    if let Some(cp) = check_path.as_deref() {
        if let Some(missing) = missing_shards_with_ple(cp, &effective) {
            return Err((StatusCode::BAD_REQUEST, format!("missing shard: {}", missing)));
        }
    }
    let _drain = DrainGuard::enter(Arc::clone(state));
    let drain_to = state.cfg.router.swap.drain_timeout_s;
    let deadline = Instant::now() + Duration::from_secs(drain_to);
    while state.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Selective stop: only the previously active engine and target, not stop_all.
    let prev_active = {
        let mut m = crate::locks::lock_recover(&state.active_model);
        m.take().map(|(_, e)| e)
    };
    if let Some(prev) = &prev_active {
        if *prev != engine.name {
            state.mgr.stop(prev).await;
        }
    }
    if state.mgr.is_running(&engine.name).await {
        state.mgr.stop(&engine.name).await;
    }
    let mut spawn_cfg = effective_engine_cfg(state, engine);
    spawn_cfg.args = effective;
    if let Err(e) = state.mgr.start(&spawn_cfg).await {
        return Err((StatusCode::BAD_GATEWAY, format!("engine start failed: {e}")));
    }
    let timeout = state.cfg.router.swap.swap_timeout_s;
    if !wait_ready(&state.http, spawn_cfg.port, timeout).await {
        state.mgr.stop(&spawn_cfg.name).await;
        return Err((
            StatusCode::GATEWAY_TIMEOUT,
            format!("engine {} not ready within {}s", spawn_cfg.name, timeout),
        ));
    }
    *crate::locks::lock_recover(&state.active_model) = Some((model_id.to_string(), spawn_cfg.name.clone()));
    crate::locks::lock_recover(&state.preferred).insert(model_id.to_string(), spawn_cfg.name.clone());
    crate::locks::lock_recover(&state.last_served).insert(spawn_cfg.name.clone(), model_id.to_string());
    Ok(())
}

async fn chat(State(s): State<Shared>, body: Json<Value>) -> Response {
    let model = body.0.get("model").and_then(|v| v.as_str()).unwrap_or("");
    let (cfg, model_path, has_custom_model) = {
        let reg = crate::locks::read_recover(&s.registered_models);
        let custom = crate::locks::read_recover(&s.custom_args);
        // falling back to compatible-engine ordering (catalog-native first).
        let pref = apply_preferred(&s.cfg, &crate::locks::lock_recover(&s.preferred), model)
            .filter(|e| crate::locks::read_recover(&s.routable).contains(&e.name));
        if let Some(e) = pref {
            let path = e
                .models
                .iter()
                .find(|m| !m.non_routable && m.id == model)
                .and_then(|m| m.path.clone())
                .or_else(|| reg.get(model).cloned());
            let has_cm = crate::custom_args::custom_args_have_model_arg(
                &crate::custom_args::effective_args(e, model, path.as_deref(), &custom),
            );
            (e.clone(), path, has_cm)
        } else {
        match resolve_model_engine(&s, &reg, model, &custom) {
            Some((c, p)) => {
                let has_cm = crate::custom_args::custom_args_have_model_arg(&crate::custom_args::effective_args(c, model, p.as_deref(), &custom));
                (c.clone(), p, has_cm)
            }
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": format!("unknown model '{model}'") })),
                )
                    .into_response();
            }
        }
        }
    };

    let needs_switch = |running: bool| -> bool {
        if !running {
            return true;
        }
        if !has_model_arg(&cfg) && !has_custom_model {
            return false;
        }
        crate::locks::lock_recover(&s.active_model)
            .as_ref()
            .map(|(m, e)| e != &cfg.name || m != model)
            .unwrap_or(model_path.is_some())
    };

    // Acquire guard dengan re-check draining: nutup race "draining nyala tepat
    // setelah kita lolos cek" -> kalau ketemu, buang guard & retry.
    let mut guard = loop {
        while s.draining.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let g = FlightGuard::acquire(s.clone());
        if s.draining.load(Ordering::SeqCst) {
            drop(g);
            continue;
        }
        break g;
    };

    // auto_swap=true + (engine belum jalan ATAU model beda di engine --model) -> swap.
    // auto_swap=false -> skip swap, forward langsung (user manage engine eksternal).
    if s.cfg.router.auto_swap && needs_switch(s.mgr.is_running(&cfg.name).await) {
        drop(guard);
        let _swap = s.swap_lock.lock().await;
        if needs_switch(s.mgr.is_running(&cfg.name).await) {
            if let Err((status, msg)) = spawn_and_wait(&s, &cfg, model, model_path.as_deref()).await {
                return (status, Json(json!({ "error": msg }))).into_response();
            }
        }
        guard = FlightGuard::acquire(s.clone());
    }

    forward(&s, &cfg, body, guard).await
}

async fn forward(state: &Shared, cfg: &crate::config::EngineCfg, body: Json<Value>, guard: FlightGuard) -> Response {
    let url = format!("http://127.0.0.1:{}/v1/chat/completions", cfg.port);
    match state.http.post(&url).json(&body.0).send().await {
        Ok(r) => {
            let status = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::OK);
            let mut builder = Response::builder().status(status);
            if let Some(ct) = r.headers().get(reqwest::header::CONTENT_TYPE) {
                builder = builder.header(reqwest::header::CONTENT_TYPE, ct.clone());
            }
            let stream = GuardedStream {
                inner: Box::pin(r.bytes_stream()),
                _guard: guard,
            };
            builder
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            Json(json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

/// Extract zip ke dir target (zip-slip guard), streaming langsung ke disk.
/// Cap per entry melindungi dari zip bomb; metadata `size` dicek dulu, lalu
/// `take(cap + 1)` memaksa enforcement walau metadata bohong. CRC32 zip

#[cfg(test)]
mod tests {
    use super::*;
use crate::toml_edit::set_toml_field;
use crate::update::{
    copy_cudart, extract_zip, extract_zip_capped, run_llama_update,
    select_llama_asset, select_llama_release,
};

    #[test]
    fn set_toml_field_insert_replace_roundtrip() {
        let dir = std::env::temp_dir().join(format!("servewin-toml-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("engines.toml");
        std::fs::write(&path, "[router]\nport = 11230\n\n[[engines]]\nname = \"llama-official\"\ncmd = \"x.exe\"\nport = 9931\n").unwrap();
        // insert cudart_root (absen) -> masuk setelah name
        set_toml_field(&path, "llama-official", "cudart_root", &toml::Value::String(r"D:\cudart".into())).unwrap();
        let txt = std::fs::read_to_string(&path).unwrap();
        assert!(txt.contains("cudart_root = "), "insert gagal: {}", txt);
        let cfg0 = crate::config::Config::load(&path).unwrap();
        assert_eq!(cfg0.engines[0].cudart_root.as_deref(), Some(r"D:\cudart"));
        // insert version -> cuma 1 key
        set_toml_field(&path, "llama-official", "version", &toml::Value::String("b99999".into())).unwrap();
        let txt = std::fs::read_to_string(&path).unwrap();
        assert_eq!(txt.matches("version = ").count(), 1, "duplikat key: {}", txt);
        // replace cudart_root lagi (existing) -> tetap 1 key, nilai baru
        set_toml_field(&path, "llama-official", "cudart_root", &toml::Value::String(r"C:\cudart2".into())).unwrap();
        let txt = std::fs::read_to_string(&path).unwrap();
        assert_eq!(txt.matches("cudart_root = ").count(), 1, "duplikat key: {}", txt);
        // round-trip: Config::load sukses + nilai kebaca
        let cfg = crate::config::Config::load(&path).unwrap();
        assert_eq!(cfg.engines[0].cudart_root.as_deref(), Some("C:\\cudart2"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn extract_zip_and_copy_cudart() {
        let dir = std::env::temp_dir().join(format!("servewin-zip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let mut buf = Vec::new();
        {
            use std::io::Write;
            let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("llama.exe", opts).unwrap();
            zw.write_all(b"EXE").unwrap();
            zw.add_directory("sub/", opts).unwrap();
            zw.start_file("sub/cudart64_13.dll", opts).unwrap();
            zw.write_all(b"DLL").unwrap();
            zw.finish().unwrap();
        }
        extract_zip(std::io::Cursor::new(&buf[..]), &target).unwrap();
        assert_eq!(std::fs::read(target.join("llama.exe")).unwrap(), b"EXE");
        assert_eq!(std::fs::read(target.join("sub/cudart64_13.dll")).unwrap(), b"DLL");
        // cudart copy: cuma .dll cudart/cublas/gemm yang dicopy
        let root = dir.join("cudart-root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("cublas.dll"), b"C").unwrap();
        std::fs::write(root.join("notdll.txt"), b"x").unwrap();
        copy_cudart(&root, &target).unwrap();
        assert!(target.join("cublas.dll").exists());
        assert!(!target.join("notdll.txt").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn extract_zip_rejects_rooted_and_slip_entries() {
        let dir = std::env::temp_dir().join("serve-win-zipslip-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut bytes = Vec::new();
        {
            use std::io::Write;
            let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut bytes));
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("C:\\evil.dll", opts).unwrap();
            zw.write_all(b"X").unwrap();
            zw.start_file("..\\slip.txt", opts).unwrap();
            zw.write_all(b"Y").unwrap();
            zw.start_file("/root.txt", opts).unwrap();
            zw.write_all(b"Z").unwrap();
            zw.start_file("ok.txt", opts).unwrap();
            zw.write_all(b"K").unwrap();
            zw.finish().unwrap();
        }
        extract_zip(std::io::Cursor::new(&bytes[..]), &dir).unwrap();
        assert!(dir.join("ok.txt").exists());
        assert!(!dir.join("slip.txt").exists());
    }
    fn test_engine(name: &str, models: Vec<crate::config::ModelCfg>) -> crate::config::EngineCfg {
        crate::config::EngineCfg {
            name: name.to_string(),
            cmd: "dummy.exe".to_string(),
            args: vec![],
            port: 19999,
            enabled: true,
            models,
            hardware_gate: None,
            env: HashMap::new(),
            log: None,
            cwd: None,
            repo: None,
            version: None,
            update_cmd: None,
            cudart_root: None,
        }
    }

    fn test_model(id: &str, non_routable: bool) -> crate::config::ModelCfg {
        crate::config::ModelCfg {
            id: id.to_string(),
            size_gib: 10.0,
            path: None,
            non_routable,
        }
    }

    fn test_state(cfg: Config, routable: HashSet<String>) -> AppState {
        AppState {
            cfg,
            mgr: engine::Manager::default(),
            routable: std::sync::RwLock::new(routable),
            cmd_override: std::sync::RwLock::new(HashMap::new()),
            enabled_override: std::sync::RwLock::new(HashMap::new()),
            probe_cache: std::sync::Mutex::new(crate::probe::ProbeCache::new()),
            swap_lock: tokio::sync::Mutex::new(()),
            in_flight: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            updates: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            updating: Arc::new(tokio::sync::Mutex::new(HashSet::new())),
            cfg_path: std::path::PathBuf::from("engines.toml"),
            cudart_roots: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            versions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            registered_models: std::sync::RwLock::new(HashMap::new()),
            custom_args: std::sync::RwLock::new(HashMap::new()),
            active_model: std::sync::Mutex::new(None),
            preferred: Default::default(),
            last_served: Default::default(),
            http: http_client(),
        }
    }

    #[test]
    fn effective_cmd_and_enabled_honor_runtime_overrides() {
        let mut eng = test_engine("llama-official", vec![test_model("m", false)]);
        eng.enabled = false;
        eng.cmd = "CHANGE-ME".into();
        let cfg = Config {
            router: crate::config::RouterCfg { port: 8090, auto_swap: false, swap: Default::default() },
            engines: vec![eng.clone()],
            scan_roots: vec![],
        };
        let state = test_state(cfg, ["llama-official".to_string()].into_iter().collect());
        assert!(!is_engine_usable(&state, &eng));
        crate::locks::write_recover(&state.enabled_override).insert("llama-official".into(), true);
        crate::locks::write_recover(&state.cmd_override).insert("llama-official".into(), r"C:\llama.exe".into());
        assert_eq!(effective_cmd(&state, &eng), r"C:\llama.exe");
        assert!(effective_enabled(&state, &eng));
        assert!(is_engine_usable(&state, &eng));
    }

    #[test]
    fn resolve_model_engine_respects_non_routable_and_routable_set() {
        let cfg = Config {
            router: crate::config::RouterCfg {
                port: 8090,
                auto_swap: false,
                swap: Default::default(),
            },
            engines: vec![
                test_engine(
                    "llama-official",
                    vec![
                        test_model("served-model", false),
                        test_model("catalog-only-model", true),
                        test_model("shared-id", true),
                    ],
                ),
                test_engine("llama-prismml", vec![test_model("shared-id", false)]),
                test_engine("disabled-eng", vec![test_model("hidden-model", false)]),
            ],
            scan_roots: vec![],
        };
        let routable: HashSet<String> = ["llama-official".to_string(), "llama-prismml".to_string()]
            .into_iter()
            .collect();
        let state = test_state(cfg, routable);
        let reg = HashMap::new();

        assert_eq!(
            resolve_model_engine(&state, &reg, "served-model", &HashMap::new()).map(|(e, _)| e.name.as_str()),
            Some("llama-official")
        );
        assert!(
            resolve_model_engine(&state, &reg, "catalog-only-model", &HashMap::new()).is_none(),
            "non_routable model must not resolve"
        );
        assert_eq!(
            resolve_model_engine(&state, &reg, "shared-id", &HashMap::new()).map(|(e, _)| e.name.as_str()),
            Some("llama-prismml"),
            "must skip non_routable entry on first engine and match routable entry on second"
        );
        assert!(
            resolve_model_engine(&state, &reg, "hidden-model", &HashMap::new()).is_none(),
            "non-routable engine must not resolve"
        );
    }

    #[test]
    fn effective_args_replaces_model_and_alias_and_leaves_non_llama_untouched() {
        let mut llama = test_engine("llama-official", vec![]);
        llama.args = vec![
            "serve", "--host", "127.0.0.1", "--port", "9931",
            "--alias", "model-alpha",
            "--model", r"C:\old\alpha.gguf",
            "--ctx-size", "262144",
        ]
        .into_iter()
        .map(String::from)
        .collect();

        let got = crate::custom_args::effective_args(&llama, "qwen-scanned", Some(r"D:\models\qwen-scanned.gguf"), &HashMap::new());
        assert_eq!(
            got,
            vec![
                "serve", "--host", "127.0.0.1", "--port", "9931",
                "--alias", "qwen-scanned",
                "--model", r"D:\models\qwen-scanned.gguf",
                "--ctx-size", "262144",
            ]
        );

        let mut short_flag = test_engine("llama-short", vec![]);
        short_flag.args = vec!["-m", "old.gguf", "--port", "8000"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            crate::custom_args::effective_args(&short_flag, "new-id", Some(r"D:\new.gguf"), &HashMap::new()),
            vec!["-m", r"D:\new.gguf", "--port", "8000"]
        );

        let mut no_model_eng = test_engine("llama-no-model", vec![]);
        no_model_eng.args = vec!["serve", "--config", "cfg.json", "--alias", "keep-me", "--port", "8080"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            crate::custom_args::effective_args(&no_model_eng, "other", Some(r"D:\other.gguf"), &HashMap::new()),
            no_model_eng.args,
            "engine without --model or --models-preset must remain untouched"
        );
    }

    #[test]
    fn resolve_model_engine_falls_back_to_registered_and_rejects_unknown_or_non_routable() {
        let mut disabled_llama = test_engine("llama-disabled", vec![]);
        disabled_llama.enabled = false;
        disabled_llama.args = vec!["--model".into(), "x.gguf".into()];

        let mut no_model = test_engine(
            "llama-static",
            vec![
                test_model("served-static", false),
                test_model("blocked-static", true),
            ],
        );
        no_model.args = vec!["serve".into()];

        let mut llama_ok = test_engine("llama-official", vec![test_model("model-alpha", false)]);
        llama_ok.args = vec!["--alias".into(), "model-alpha".into(), "--model".into(), "alpha.gguf".into()];

        let cfg = Config {
            router: crate::config::RouterCfg {
                port: 8090,
                auto_swap: false,
                swap: Default::default(),
            },
            engines: vec![disabled_llama, no_model, llama_ok],
            scan_roots: vec![],
        };
        let state = test_state(cfg, ["llama-disabled".to_string(), "llama-static".to_string(), "llama-official".to_string()].into_iter().collect());
        let reg: HashMap<String, String> = [
            ("scanned-gguf".to_string(), r"D:\models\scanned.gguf".to_string()),
            ("blocked-static".to_string(), r"D:\models\blocked".to_string()),
            ("served-static".to_string(), r"D:\models\shadow.gguf".to_string()),
        ]
        .into_iter()
        .collect();

        // Catalog priority over registered map
        assert_eq!(
            resolve_model_engine(&state, &reg, "served-static", &HashMap::new()).map(|(e, p)| (e.name.as_str(), p)),
            Some(("llama-static", None))
        );
        // Registered fallback skips disabled and non-`--model` engines, picks llama-official
        assert_eq!(
            resolve_model_engine(&state, &reg, "scanned-gguf", &HashMap::new()).map(|(e, p)| (e.name.as_str(), p)),
            Some(("llama-official", Some(r"D:\models\scanned.gguf".to_string())))
        );
        // non_routable catalog model stays rejected even if present in registered map
        assert!(resolve_model_engine(&state, &reg, "blocked-static", &HashMap::new()).is_none());
    }

    #[tokio::test]
    async fn chat_rejects_non_routable_model_with_not_found() {
        let cfg = Config {
            router: crate::config::RouterCfg {
                port: 8090,
                auto_swap: false,
                swap: Default::default(),
            },
            engines: vec![test_engine(
                "llama-official",
                vec![test_model("catalog-only-model", true)],
            )],
            scan_roots: vec![],
        };
        let state = Arc::new(AppState {
            cfg,
            mgr: engine::Manager::default(),
            routable: std::sync::RwLock::new(["llama-official".to_string()].into_iter().collect()),
            cmd_override: std::sync::RwLock::new(HashMap::new()),
            enabled_override: std::sync::RwLock::new(HashMap::new()),
            probe_cache: std::sync::Mutex::new(crate::probe::ProbeCache::new()),
            swap_lock: tokio::sync::Mutex::new(()),
            in_flight: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            updates: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            updating: Arc::new(tokio::sync::Mutex::new(HashSet::new())),
            cfg_path: std::path::PathBuf::from("engines.toml"),
            cudart_roots: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            versions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            registered_models: std::sync::RwLock::new(HashMap::new()),
            custom_args: std::sync::RwLock::new(HashMap::new()),
            active_model: std::sync::Mutex::new(None),
            preferred: Default::default(),
            last_served: Default::default(),
            http: http_client(),
        });
        let resp = chat(
            State(state),
            Json(json!({ "model": "catalog-only-model", "messages": [] })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
    #[test]
    fn list_models_includes_registered_models_and_excludes_non_routable() {
        let mut prismml = test_engine(
            "llama-prismml",
            vec![
                test_model("served-prismml", false),
                test_model("blocked-prismml", true),
            ],
        );
        prismml.args = vec!["serve".into()];
        let mut llama = test_engine("llama-official", vec![test_model("model-alpha", false)]);
        llama.args = vec!["--model".into(), "alpha.gguf".into()];
        let cfg = Config {
            router: crate::config::RouterCfg {
                port: 8090,
                auto_swap: false,
                swap: Default::default(),
            },
            engines: vec![prismml, llama],
            scan_roots: vec![],
        };
        let state = AppState {
            cfg,
            mgr: engine::Manager::default(),
            routable: std::sync::RwLock::new(["llama-prismml".to_string(), "llama-official".to_string()].into_iter().collect()),
            cmd_override: std::sync::RwLock::new(HashMap::new()),
            enabled_override: std::sync::RwLock::new(HashMap::new()),
            probe_cache: std::sync::Mutex::new(crate::probe::ProbeCache::new()),
            swap_lock: tokio::sync::Mutex::new(()),
            in_flight: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            updates: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            updating: Arc::new(tokio::sync::Mutex::new(HashSet::new())),
            cfg_path: std::path::PathBuf::from("engines.toml"),
            cudart_roots: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            versions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            registered_models: std::sync::RwLock::new(HashMap::new()),
            custom_args: std::sync::RwLock::new(HashMap::new()),
            active_model: std::sync::Mutex::new(None),
            preferred: Default::default(),
            last_served: Default::default(),
            http: http_client(),
        };
        state.register_models([
            ("scanned-a".to_string(), r"D:\models\a.gguf".to_string()),
            ("blocked-prismml".to_string(), r"D:\models\blocked".to_string()),
            ("model-alpha".to_string(), r"D:\models\dup.gguf".to_string()),
        ].into_iter().collect());

        let body = list_models_value(&state);
        let data = body["data"].as_array().unwrap();
        let items: Vec<(&str, &str)> = data
            .iter()
            .map(|v| (v["id"].as_str().unwrap(), v["owned_by"].as_str().unwrap()))
            .collect();
        assert_eq!(
            items,
            vec![
                ("served-prismml", "llama-prismml"),
                ("model-alpha", "llama-official"),
                ("scanned-a", "llama-official"),
            ]
        );
    }

    #[tokio::test]
    async fn spawn_and_wait_rejects_missing_shard_before_stopping() {
        let dir = std::env::temp_dir().join(format!("serve-win-prestop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("m-00001-of-00002.gguf");
        std::fs::write(&first, b"x").unwrap();

        let mut eng = test_engine("stub-eng", vec![]);
        eng.args = vec!["--model".into(), first.to_string_lossy().to_string()];
        let state = stub_state(eng.clone(), true);
        *crate::locks::lock_recover(&state.active_model) = Some(("other".into(), "stub-eng".into()));

        let res = spawn_and_wait(&state, &eng, "m", Some(first.to_str().unwrap())).await;
        assert_eq!(res.unwrap_err().0, StatusCode::BAD_REQUEST);
        assert_eq!(
            *crate::locks::lock_recover(&state.active_model),
            Some(("other".into(), "stub-eng".into())),
            "must reject missing shard before touching active_model/DrainGuard"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn effective_args_selects_preset_section_for_preset_engines() {
        let mut e = test_engine("llama-official", vec![]);
        e.args = vec!["serve".into(), "--models-preset".into(), "p.ini".into()];
        let out = crate::custom_args::effective_args(&e, "model-alpha", None, &HashMap::new());
        assert_eq!(&out[out.len() - 4..], ["--model", "model-alpha", "--alias", "model-alpha"]);
    }

    #[test]
    fn missing_shards_detects_incomplete_download_and_accepts_qwen4_ple_companion() {
        let dir = std::env::temp_dir().join(format!("serve-win-shard-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("m-00001-of-00002.gguf");
        std::fs::write(&first, b"x").unwrap();
        assert_eq!(missing_shards_with_ple(first.to_str().unwrap(), &[]).as_deref(), Some("m-00002-of-00002.gguf"));

        let qwen_first = dir.join("Qwen4-35B-A3B-GSQ-RCO-Q3_K-00001-of-00002.gguf");
        let ple = dir.join("Qwen4-35B-A3B-ngram-BF16.gguf");
        std::fs::write(&qwen_first, b"x").unwrap();
        std::fs::write(&ple, b"x").unwrap();
        let ple_args = vec!["--ple".to_string(), ple.to_string_lossy().into_owned()];
        assert_eq!(
            missing_shards_with_ple(first.to_str().unwrap(), &ple_args).as_deref(),
            Some("m-00002-of-00002.gguf")
        );
        let non_ngram_ple = dir.join("Qwen4-35B-A3B-mmproj-BF16.gguf");
        std::fs::write(&non_ngram_ple, b"x").unwrap();
        assert_eq!(
            missing_shards_with_ple(
                qwen_first.to_str().unwrap(),
                &["--ple".to_string(), non_ngram_ple.to_string_lossy().into_owned()]
            )
            .as_deref(),
            Some("Qwen4-35B-A3B-GSQ-RCO-Q3_K-00002-of-00002.gguf")
        );
        assert_eq!(missing_shards_with_ple(qwen_first.to_str().unwrap(), &ple_args), None);
        assert_eq!(
            missing_shards_with_ple(
                qwen_first.to_str().unwrap(),
                &["--ple".to_string(), dir.join("missing-ngram.gguf").to_string_lossy().into_owned()]
            )
            .as_deref(),
            Some("Qwen4-35B-A3B-GSQ-RCO-Q3_K-00002-of-00002.gguf")
        );
        assert_eq!(
            missing_shards_with_ple(
                qwen_first.to_str().unwrap(),
                &[format!("--ple={}", ple.to_string_lossy())]
            ),
            None
        );

        let three_first = dir.join("m-00001-of-00003.gguf");
        std::fs::write(&three_first, b"x").unwrap();
        assert_eq!(
            missing_shards_with_ple(three_first.to_str().unwrap(), &ple_args).as_deref(),
            Some("m-00002-of-00003.gguf")
        );

        std::fs::write(dir.join("m-00002-of-00002.gguf"), b"x").unwrap();
        assert_eq!(missing_shards_with_ple(first.to_str().unwrap(), &[]), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn args_have_qwen4_ngram_ple_matches_ple_forms_only() {
        let ple = "C:\\models\\Qwen4-35B-ngram-BF16.gguf".to_string();
        assert!(args_have_qwen4_ngram_ple(&["--ple".to_string(), ple.clone()]));
        assert!(args_have_qwen4_ngram_ple(&[format!("--ple={}", ple)]));
        assert!(args_have_qwen4_ngram_ple(&["--ple=QWEN4-35B-NGRAM-BF16.GGUF".to_string()]));
        assert!(!args_have_qwen4_ngram_ple(&["--ple".to_string(), "Qwen3-8B-ngram-BF16.gguf".to_string()]));
        assert!(!args_have_qwen4_ngram_ple(&["--ple".to_string(), "Qwen4-35B-mmproj-BF16.gguf".to_string()]));
        assert!(!args_have_qwen4_ngram_ple(&["--model".to_string(), ple]));
        assert!(!args_have_qwen4_ngram_ple(&[]));
    }

    #[test]
    fn apply_preferred_keeps_last_served_engine_when_still_valid() {
        let cfg = Config {
            router: crate::config::RouterCfg { port: 8090, auto_swap: true, swap: Default::default() },
            engines: vec![test_engine("llama-official", vec![]), test_engine("llama-alt", vec![])],
            scan_roots: vec![],
        };
        let mut pref = HashMap::new();
        pref.insert("m".to_string(), "llama-alt".to_string());
        assert_eq!(apply_preferred(&cfg, &pref, "m").map(|e| e.name.clone()), Some("llama-alt".to_string()));
        assert!(apply_preferred(&cfg, &pref, "other").is_none());
        pref.insert("x".to_string(), "gone".to_string());
        assert!(apply_preferred(&cfg, &pref, "x").is_none());
    }

    #[test]
    fn engine_subtitle_shows_active_when_running_and_supported_when_idle() {
        let supported = vec![
            SupportedModel {
                id: "model-alpha".into(),
                path: Some(r"C:\models\alpha.gguf".into()),
                is_catalog_native: true,
            },
            SupportedModel {
                id: "model-beta".into(),
                path: Some(r"C:\models\beta.gguf".into()),
                is_catalog_native: false,
            },
        ];
        assert_eq!(
            engine_subtitle("llama-official", false, None, None, &supported),
            ("model-alpha".to_string(), false)
        );
        assert_eq!(
            engine_subtitle("llama-official", false, None, Some("model-gamma"), &supported),
            ("model-gamma".to_string(), false)
        );
        let other_active = ("model-beta".to_string(), "llama-prismml".to_string());
        assert_eq!(
            engine_subtitle("llama-official", false, Some(&other_active), None, &supported),
            ("model-alpha".to_string(), false)
        );
        let same_active = ("model-beta".to_string(), "llama-official".to_string());
        assert_eq!(
            engine_subtitle("llama-official", true, Some(&same_active), None, &supported),
            ("active: model-beta".to_string(), true)
        );
    }

    #[test]
    fn compatible_engines_and_supported_models_cross_engine_gguf_and_non_routable() {
        let mut llama_official = test_engine("llama-official", vec![test_model("model-alpha", false)]);
        llama_official.args = vec!["--model".into(), r"C:\models\alpha.gguf".into(), "--alias".into(), "model-alpha".into()];

        let mut llama_prismml = test_engine("llama-prismml", vec![test_model("model-beta", false)]);
        llama_prismml.args = vec!["--model".into(), r"C:\models\beta.gguf".into(), "--alias".into(), "model-beta".into()];

        let mut static_eng = test_engine(
            "llama-static",
            vec![
                crate::config::ModelCfg {
                    id: "qwen-static-gguf".into(),
                    size_gib: 16.6,
                    path: Some(r"D:\models\qwen-00001-of-00002.gguf".into()),
                    non_routable: false,
                },
                crate::config::ModelCfg {
                    id: "blocked-model".into(),
                    size_gib: 41.1,
                    path: Some(r"D:\models\blocked-dir".into()),
                    non_routable: true,
                },
            ],
        );
        static_eng.args = vec!["serve".into()];

        let cfg = Config {
            router: crate::config::RouterCfg {
                port: 8090,
                auto_swap: false,
                swap: Default::default(),
            },
            engines: vec![llama_official, llama_prismml, static_eng],
            scan_roots: vec![],
        };
        let state = test_state(cfg, ["llama-official", "llama-prismml", "llama-static"].into_iter().map(String::from).collect());
        let reg: HashMap<String, String> = [
            ("scanned-gguf".to_string(), r"D:\models\scanned.gguf".to_string()),
            ("scanned-non-gguf".to_string(), r"D:\models\scanned-non-gguf".to_string()),
        ]
        .into_iter()
        .collect();

        fn names<'a>(v: Vec<&'a crate::config::EngineCfg>) -> Vec<&'a str> {
            v.into_iter().map(|e| e.name.as_str()).collect()
        }

        // Static engine's GGUF model can run on llama-static (catalog) OR llama-official / llama-prismml (--model)
        assert_eq!(
            names(compatible_engines_for_model(&state, &reg, "qwen-static-gguf", None, &HashMap::new())),
            vec!["llama-static", "llama-official", "llama-prismml"]
        );
        // Official GGUF model can run on llama-official or llama-prismml, NEVER llama-static
        assert_eq!(
            names(compatible_engines_for_model(&state, &reg, "model-alpha", None, &HashMap::new())),
            vec!["llama-official", "llama-prismml"]
        );
        // Scanned GGUF can run on both --model llama engines, NEVER llama-static
        assert_eq!(
            names(compatible_engines_for_model(&state, &reg, "scanned-gguf", None, &HashMap::new())),
            vec!["llama-official", "llama-prismml"]
        );
        // non_routable and non-GGUF have no compatible engines
        assert!(compatible_engines_for_model(&state, &reg, "blocked-model", None, &HashMap::new()).is_empty());
        assert!(compatible_engines_for_model(&state, &reg, "scanned-non-gguf", None, &HashMap::new()).is_empty());

        // Engine-side supported models: llama-official sees all GGUFs; llama-static keeps only its catalog model
        let llama_models: Vec<String> = supported_models_for_engine(&state, &reg, "llama-official", &HashMap::new())
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            llama_models,
            vec!["model-alpha", "model-beta", "qwen-static-gguf", "scanned-gguf"]
        );
        let static_models: Vec<String> = supported_models_for_engine(&state, &reg, "llama-static", &HashMap::new())
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(static_models, vec!["qwen-static-gguf"]);
    }
    #[test]
    fn select_llama_asset_prefers_cuda13_falls_back_to_cuda12_and_errors_when_none() {
        let mk = |name: &str| {
            json!({
                "name": name,
                "browser_download_url": format!("https://example.invalid/{}", name)
            })
        };
        // Prefers CUDA 13.5 over cuda_13_1 and cuda-12.4
        let mixed = vec![
            mk("cudart-llama-bin-win-cuda-13.5-x64.zip"),
            mk("llama-b13343-bin-win-cuda_13_1-x64.zip"),
            mk("llama-b13343-bin-win-cuda-12.4-x64.zip"),
            mk("llama-b13343-bin-win-cuda-13.5-x64.zip"),
            mk("llama-b13343-bin-win-cuda-13.5-arm64.zip"),
        ];
        let (name, _, _) = select_llama_asset(&mixed, Some((13, 5))).unwrap();
        assert_eq!(name, "llama-b13343-bin-win-cuda-13.5-x64.zip");

        // Even without explicit preference, picks highest CUDA 13.5 instead of first cuda_13_1
        let (name_auto, _, _) = select_llama_asset(&mixed, None).unwrap();
        assert_eq!(name_auto, "llama-b13343-bin-win-cuda-13.5-x64.zip");

        // Release with cuda-12 only falls back cleanly to cuda-12 (skips cudart/cpu/arm64)
        let cuda12_only = vec![
            mk("cudart-llama-bin-win-cuda-12.4-x64.zip"),
            mk("llama-b13343-bin-win-cpu-x64.zip"),
            mk("llama-b13343-bin-win-cuda-13.5-arm64.zip"),
            mk("llama-b13343-bin-win-cuda-12.4-x64.zip"),
        ];
        let (name12, _, _) = select_llama_asset(&cuda12_only, Some((13, 5))).unwrap();
        assert_eq!(name12, "llama-b13343-bin-win-cuda-12.4-x64.zip");

        // No win-cuda-x64 asset -> Err instead of picking cudart/cpu/arm64
        let none_valid = vec![
            mk("cudart-llama-bin-win-cuda-12.4-x64.zip"),
            mk("llama-b13344-bin-win-cpu-x64.zip"),
            mk("llama-b13344-bin-win-cuda-13.5-arm64.zip"),
        ];
        assert!(select_llama_asset(&none_valid, Some((13, 5))).is_err());
    }

    #[test]
    fn select_llama_release_skips_incomplete_and_propagates_no_asset_error() {
        let releases = vec![
            json!({
                "tag_name": "b13344",
                "assets": [
                    { "name": "cudart-llama-bin-win-cuda-12.4-x64.zip", "browser_download_url": "https://x/c.zip" },
                    { "name": "llama-b13344-bin-win-cpu-x64.zip", "browser_download_url": "https://x/cpu.zip" }
                ]
            }),
            json!({
                "tag_name": "b13343",
                "assets": [
                    { "name": "llama-b13343-bin-win-cuda-12.4-x64.zip", "browser_download_url": "https://x/12.zip" }
                ]
            }),
        ];
        let (tag, aname, _, _) = select_llama_release(&releases, Some((13, 5))).unwrap();
        assert_eq!(tag, "b13343");
        assert_eq!(aname, "llama-b13343-bin-win-cuda-12.4-x64.zip");

        let no_assets = vec![json!({ "tag_name": "v1.1.1", "assets": [{ "name": "nightly-tag.txt", "browser_download_url": "https://x/n.txt" }] })];
        let err = select_llama_release(&no_assets, Some((13, 5))).unwrap_err();
        assert!(err.to_string().contains("v1.1.1"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn run_llama_update_logs_and_returns_error_on_missing_engine_or_repo() {
        let dir = std::env::temp_dir().join(format!("servewin-upd-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("engines.toml");
        std::fs::write(&cfg_path, "").unwrap();

        let mut no_repo = test_engine("llama-norepo", vec![]);
        no_repo.repo = None;
        let cfg = Config {
            router: crate::config::RouterCfg {
                port: 8090,
                auto_swap: false,
                swap: Default::default(),
            },
            engines: vec![no_repo],
            scan_roots: vec![],
        };
        let state = Arc::new(AppState {
            cfg,
            mgr: engine::Manager::default(),
            routable: std::sync::RwLock::new(["llama-norepo".to_string()].into_iter().collect()),
            cmd_override: std::sync::RwLock::new(HashMap::new()),
            enabled_override: std::sync::RwLock::new(HashMap::new()),
            probe_cache: std::sync::Mutex::new(crate::probe::ProbeCache::new()),
            swap_lock: tokio::sync::Mutex::new(()),
            in_flight: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            updates: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            updating: Arc::new(tokio::sync::Mutex::new(HashSet::new())),
            cfg_path: cfg_path.clone(),
            cudart_roots: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            versions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            registered_models: std::sync::RwLock::new(HashMap::new()),
            custom_args: std::sync::RwLock::new(HashMap::new()),
            active_model: std::sync::Mutex::new(None),
            preferred: Default::default(),
            last_served: Default::default(),
            http: http_client(),
        });

        let err = run_llama_update(Arc::clone(&state), "llama-norepo".into())
            .await
            .unwrap_err();
        assert!(err.contains("no repo"), "unexpected err: {err}");
        let log_txt = std::fs::read_to_string(dir.join("logs").join("llama-norepo-update.log")).unwrap();
        assert!(log_txt.contains("ERROR: engine 'llama-norepo' has no repo configured"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compatible_engines_handles_sharded_gguf_dir_and_rejects_non_gguf_dir() {
        let dir = std::env::temp_dir().join(format!("servewin-shard-compat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let gguf_dir = dir.join("sharded");
        let non_gguf_dir = dir.join("other");
        std::fs::create_dir_all(&gguf_dir).unwrap();
        std::fs::create_dir_all(&non_gguf_dir).unwrap();
        std::fs::write(gguf_dir.join("Big-00001-of-00002.gguf"), b"G").unwrap();
        std::fs::write(gguf_dir.join("Big-00002-of-00002.gguf"), b"G").unwrap();
        std::fs::write(non_gguf_dir.join("config.json"), b"{}").unwrap();
        std::fs::write(non_gguf_dir.join("weights.bin"), b"S").unwrap();
        let mut llama = test_engine("llama-official", vec![]);
        llama.args = vec!["--model".into(), "alpha.gguf".into()];
        let mut prismml = test_engine("llama-prismml", vec![]);
        prismml.args = vec!["--model".into(), "beta.gguf".into()];
        let cfg = Config {
            router: crate::config::RouterCfg {
                port: 8090,
                auto_swap: false,
                swap: Default::default(),
            },
            engines: vec![llama, prismml],
            scan_roots: vec![],
        };
        let state = test_state(cfg, ["llama-official", "llama-prismml"].into_iter().map(String::from).collect());
        let reg = HashMap::new();

        let gguf_cands: Vec<&str> = compatible_engines_for_model(
            &state,
            &reg,
            "Big",
            Some(&gguf_dir.to_string_lossy()),
            &HashMap::new(),
        )
        .into_iter()
        .map(|e| e.name.as_str())
        .collect();
        assert_eq!(gguf_cands, vec!["llama-official", "llama-prismml"]);

        assert!(compatible_engines_for_model(
            &state,
            &reg,
            "OtherModel",
            Some(&non_gguf_dir.to_string_lossy()),
            &HashMap::new(),
        )
        .is_empty());
    }
    #[test]
    fn extract_zip_capped_rejects_oversized_entry() {
        let dir = std::env::temp_dir().join(format!("servewin-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut buf = Vec::new();
        {
            use std::io::Write;
            let mut zw = zip::ZipWriter::new(std::io::Cursor::new(&mut buf));
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("big.bin", opts).unwrap();
            zw.write_all(&[b'x'; 64]).unwrap();
            zw.finish().unwrap();
        }
        let err = extract_zip_capped(std::io::Cursor::new(&buf[..]), &dir, 32)
            .unwrap_err();
        assert!(err.to_string().contains("too large"), "unexpected err: {err}");
        assert!(!dir.join("big.bin").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn stub_state(engine: crate::config::EngineCfg, auto_swap: bool) -> Arc<AppState> {
        let mut cfg = Config {
            router: crate::config::RouterCfg {
                port: 8090,
                auto_swap,
                swap: crate::config::SwapCfg {
                    drain_timeout_s: 1,
                    swap_timeout_s: 10,
                },
            },
            engines: vec![engine],
            scan_roots: vec![],
        };
        cfg.engines[0].cmd = "cmd".into();
        cfg.engines[0].args = vec!["/C".into(), "ping".into(), "-n".into(), "60".into(), "127.0.0.1".into()];
        Arc::new(AppState {
            cfg,
            mgr: engine::Manager::default(),
            routable: std::sync::RwLock::new(["stub-eng".to_string()].into_iter().collect()),
            cmd_override: std::sync::RwLock::new(HashMap::new()),
            enabled_override: std::sync::RwLock::new(HashMap::new()),
            probe_cache: std::sync::Mutex::new(crate::probe::ProbeCache::new()),
            swap_lock: tokio::sync::Mutex::new(()),
            in_flight: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            updates: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            updating: Arc::new(tokio::sync::Mutex::new(HashSet::new())),
            cfg_path: std::path::PathBuf::from("engines.toml"),
            cudart_roots: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            versions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            registered_models: std::sync::RwLock::new(HashMap::new()),
            custom_args: std::sync::RwLock::new(HashMap::new()),
            active_model: std::sync::Mutex::new(None),
            preferred: Default::default(),
            last_served: Default::default(),
            http: http_client(),
        })
    }

    async fn start_stub(port: u16) -> tokio::task::JoinHandle<()> {
        let app = axum::Router::new()
            .route("/v1/models", get(|| async { Json(json!({ "object": "list", "data": [] })) }))
            .route("/v1/chat/completions", post(|| async { "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n" }));
        let listener = tokio::net::TcpListener::bind(format!("127.0.0.1:{port}")).await.unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        })
    }

    fn stub_engine(port: u16) -> crate::config::EngineCfg {
        let mut e = test_engine("stub-eng", vec![test_model("stub-model", false)]);
        e.port = port;
        e.args = vec!["--host".into(), "127.0.0.1".into(), "--port".into(), port.to_string()];
        e
    }

    #[tokio::test]
    async fn t1_swap_dormant_engine_and_forward() {
        // Free port for the stub, then use it as the engine port.
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let _stub = start_stub(port).await;
        let state = stub_state(stub_engine(port), true);
        assert!(!state.mgr.is_running("stub-eng").await);
        let resp = chat(State(Arc::clone(&state)), Json(json!({ "model": "stub-model", "messages": [] }))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(state.mgr.is_running("stub-eng").await);
        assert!(crate::locks::lock_recover(&state.active_model).is_some());
        state.mgr.stop_all().await;
    }

    #[tokio::test]
    async fn t1_auto_swap_off_does_not_touch_manager() {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let _stub = start_stub(port).await;
        let state = stub_state(stub_engine(port), false);
        let resp = chat(State(Arc::clone(&state)), Json(json!({ "model": "stub-model", "messages": [] }))).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!state.mgr.is_running("stub-eng").await);
        drop(resp);
        assert_eq!(state.in_flight.load(Ordering::SeqCst), 0);
        state.mgr.stop_all().await;
    }

    #[tokio::test]
    async fn t1_drain_waits_for_in_flight_then_best_effort_timeout() {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let _stub = start_stub(port).await;
        let state = stub_state(stub_engine(port), true);
        // Hold an in-flight stream for 300ms; drain (1s) must wait it out.
        let held = FlightGuard::acquire(Arc::clone(&state));
        let started = Instant::now();
        let st = Arc::clone(&state);
        let eng = state.cfg.engines[0].clone();
        let drain_task = tokio::spawn(async move {
            spawn_and_wait(&st, &eng, "stub-model", None).await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(held);
        let res = drain_task.await.unwrap();
        assert!(res.is_ok(), "spawn_and_wait failed: {res:?}");
        assert!(started.elapsed() >= Duration::from_millis(300));
        state.mgr.stop_all().await;

        // Best-effort: with drain_timeout_s = 1, a permanently held guard is
        // abandoned after the deadline (spawn still proceeds).
        let state2 = stub_state(stub_engine(port), true);
        let _held = FlightGuard::acquire(Arc::clone(&state2));
        let t2 = Instant::now();
        let res2 = spawn_and_wait(&state2, &state2.cfg.engines[0], "stub-model", None).await;
        assert!(t2.elapsed() < Duration::from_secs(3), "drain did not time out");
        assert!(res2.is_ok());
        drop(_held);
        state2.mgr.stop_all().await;
    }

    #[tokio::test]
    async fn spawn_and_wait_rejects_empty_model_sentinel() {
        let mut eng = test_engine("llama-official", vec![]);
        eng.args = vec![
            "serve".into(),
            "--alias".into(),
            "default".into(),
            "--model".into(),
            "".into(),
        ];
        assert!(has_model_arg(&eng));
        assert_eq!(extract_model_path(&eng), None);
        let state = Arc::new(test_state(
            Config {
                router: crate::config::RouterCfg {
                    port: 8090,
                    auto_swap: true,
                    swap: Default::default(),
                },
                engines: vec![eng.clone()],
                scan_roots: vec![],
            },
            ["llama-official".to_string()].into_iter().collect(),
        ));
        let err = spawn_and_wait(&state, &eng, "missing-model", None)
            .await
            .expect_err("empty --model sentinel must be rejected before spawn");
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(err.1.contains("has empty --model value"));
    }
}
