use crate::{config::{Config, EngineKind}, engine};
use crate::toml_edit::set_toml_field;
use crate::update::{wait_ready, wait_ready_external};
use axum::body::{Bytes, Body};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use futures::Stream;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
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
    /// Recent prefill & decode throughput series (each capped at TPS_HISTORY_CAP).
    pub tps_hist: std::sync::Mutex<TpsHistory>,
    /// (model, engine) metadata for the most recent recorded TpsSample.
    pub tps_last_meta: std::sync::Mutex<Option<(String, String)>>,
    /// Live mid-generation telemetry polled from the active engine's `/slots`.
    pub tps_live: std::sync::Mutex<LiveSlotState>,
    /// External-engine lifecycle state by engine name.
    pub external_state: std::sync::Mutex<HashMap<String, ExternalStatus>>,
    /// Audit channel (None = audit disabled); writer spawned by main.
    pub audit_tx: Option<tokio::sync::mpsc::Sender<crate::audit::AuditEvent>>,
    /// Count of audit events dropped due to bounded-channel backpressure.
    pub audit_dropped: std::sync::atomic::AtomicU64,
    /// In-memory ring of recent audit events for /admin/audit/tail.
    pub audit_ring: std::sync::Mutex<std::collections::VecDeque<crate::audit::AuditEvent>>,
    /// Last request activity (entry or stream completion); read by idle-stop watcher.
    pub last_activity: std::sync::Mutex<std::time::Instant>,
    /// Router process start time, for uptime reporting.
    pub started_at: std::time::Instant,
    /// True when running with --headless (no GUI).
    pub headless: bool,
    /// True when /admin routes should be mounted.
    pub admin_enabled: bool,
    /// Shared VRAM snapshot (used_gib, total_gib) filled by the poller thread in main.
    pub vram: std::sync::Arc<std::sync::Mutex<Option<(f64, f64)>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalStatus {
    Starting,
    Ready,
    Stopping,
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

/// Touch `last_activity` for idle-stop bookkeeping.
pub fn touch_activity(s: &AppState) {
    *crate::locks::lock_recover(&s.last_activity) = std::time::Instant::now();
}

/// Reserve an in-flight slot with a CAS check against `governance.max_in_flight`.
/// `max == 0` means unlimited. On saturation, returns a 429 response
/// (`Retry-After: 1`) and records a 429 audit event.
fn try_acquire_flight(s: &Shared) -> Result<FlightGuard, Response> {
    let max = s.cfg.router.governance.max_in_flight;
    if max > 0 {
        let reserved = s.in_flight.try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
            if cur < max { Some(cur + 1) } else { None }
        }).is_ok();
        if !reserved {
            crate::audit::record_audit(&s, crate::audit::AuditEvent {
                ts_utc: crate::audit::utc_now_rfc3339(),
                req_id: crate::audit::next_req_id(),
                method: "POST".to_string(),
                path: "/v1/chat/completions".to_string(),
                engine: String::new(),
                engine_kind: String::new(),
                model: String::new(),
                stream: false,
                status: 429,
                prompt_n: None,
                cache_n: None,
                completion_tokens: None,
                prompt_ms: None,
                predicted_ms: None,
                wall_ms: 0,
                error: Some("max_in_flight limit reached".to_string()),
            });
            return Err(Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header("Retry-After", "1")
                .body(Body::from(r#"{"error":"max_in_flight limit reached"}"#))
                .unwrap_or_else(|_| Response::new(Body::empty())));
        }
        return Ok(FlightGuard(s.clone()));
    }
    Ok(FlightGuard::acquire(s.clone()))
}

/// Parse a `timings` object from a stream tail, returning (prompt_ms, predicted_ms, predicted_n)
/// for audit purposes. Reuses `Timings` deserialization; returns `None` if no timings found.
pub fn extract_audit_timings(tail: &[u8]) -> Option<(Option<f64>, Option<f64>, Option<u32>)> {
    const NEEDLE: &[u8] = b"\"timings\"";
    let mut end = tail.len();
    while end >= NEEDLE.len() {
        let Some(pos) = tail[..end].windows(NEEDLE.len()).rposition(|w| w == NEEDLE) else { break; };
        if let Some(obj) = extract_json_object(&tail[pos + NEEDLE.len()..]) {
            if let Ok(t) = serde_json::from_slice::<Timings>(obj) {
                return Some((t.prompt_ms, t.predicted_ms, t.predicted_n.map(|v| v as u32)));
            }
        }
        end = pos;
    }
    None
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

pub async fn prune_dead_ready_externals(state: &Arc<AppState>) {
    let ready: Vec<String> = crate::locks::lock_recover(&state.external_state)
        .iter()
        .filter(|(_, st)| **st == ExternalStatus::Ready)
        .map(|(name, _)| name.clone())
        .collect();
    for name in ready {
        if !state.mgr.is_running(&name).await {
            let mut map = crate::locks::lock_recover(&state.external_state);
            if map.get(&name).is_some_and(|st| *st == ExternalStatus::Ready) {
                map.remove(&name);
            }
        }
    }
}

fn set_external_status(state: &Arc<AppState>, name: &str, status: ExternalStatus) {
    crate::locks::lock_recover(&state.external_state).insert(name.to_string(), status);
}

fn external_status(state: &AppState, name: &str) -> Option<ExternalStatus> {
    crate::locks::lock_recover(&state.external_state).get(name).copied()
}

fn clear_external_state(state: &Arc<AppState>, keep: Option<&str>) {
    let mut map = crate::locks::lock_recover(&state.external_state);
    map.retain(|name, _| Some(name.as_str()) == keep);
}

fn ready_external(state: &AppState, name: &str) -> bool {
    external_status(state, name) == Some(ExternalStatus::Ready)
}

struct ExternalTransitionGuard {
    state: Arc<AppState>,
    name: String,
    armed: bool,
}

impl ExternalTransitionGuard {
    fn new(state: &Arc<AppState>, name: &str) -> Self {
        Self {
            state: Arc::clone(state),
            name: name.to_string(),
            armed: true,
        }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ExternalTransitionGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut map = crate::locks::lock_recover(&self.state.external_state);
            if matches!(
                map.get(&self.name),
                Some(ExternalStatus::Starting) | Some(ExternalStatus::Stopping)
            ) {
                map.remove(&self.name);
            }
        }
    }
}

pub async fn start_external(state: &Arc<AppState>, engine_name: &str) -> Result<(), (StatusCode, String)> {
    let Some(eng_cfg) = state.cfg.engines.iter().find(|e| e.name == engine_name).cloned() else {
        return Err((StatusCode::NOT_FOUND, format!("unknown engine '{engine_name}'")));
    };
    if eng_cfg.kind != EngineKind::External {
        return Err((StatusCode::BAD_REQUEST, format!("engine '{engine_name}' is not external")));
    }
    if !effective_enabled(state, &eng_cfg) {
        return Err((StatusCode::BAD_REQUEST, format!("engine '{engine_name}' is disabled")));
    }
    {
        let mut map = crate::locks::lock_recover(&state.external_state);
        if matches!(
            map.get(engine_name),
            Some(ExternalStatus::Starting) | Some(ExternalStatus::Stopping)
        ) {
            return Err((StatusCode::CONFLICT, format!("engine '{engine_name}' is already transitioning")));
        }
        map.insert(engine_name.to_string(), ExternalStatus::Starting);
    }
    let mut guard = ExternalTransitionGuard::new(state, engine_name);
    let _swap = state.swap_lock.lock().await;
    set_external_status(state, engine_name, ExternalStatus::Starting);
    if state.cfg.router.auto_swap {
        clear_external_state(state, Some(engine_name));
        let _drain = DrainGuard::enter(Arc::clone(state));
        let deadline = Instant::now() + Duration::from_secs(state.cfg.router.swap.drain_timeout_s);
        while state.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        state.mgr.stop_all_except(Some(engine_name)).await;
        *crate::locks::lock_recover(&state.active_model) = None;
    }
    if state.mgr.is_running(engine_name).await {
        if !state.cfg.router.auto_swap {
            let _drain = DrainGuard::enter(Arc::clone(state));
            let deadline = Instant::now() + Duration::from_secs(state.cfg.router.swap.drain_timeout_s);
            while state.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        state.mgr.stop(engine_name).await;
    }
    if let Err(e) = state.mgr.start(&eng_cfg).await {
        return Err((StatusCode::BAD_GATEWAY, format!("engine start failed: {e}")));
    }
    let timeout = eng_cfg.effective_ready_timeout_s(state.cfg.router.swap.swap_timeout_s);
    match wait_ready_external(
        &state.http,
        eng_cfg.port,
        eng_cfg.effective_ready_path(),
        timeout,
        eng_cfg.api_key.as_deref(),
        &state.mgr,
        engine_name,
    )
    .await
    {
        Ok(()) => {
            set_external_status(state, engine_name, ExternalStatus::Ready);
            guard.disarm();
            Ok(())
        }
        Err(msg) => {
            state.mgr.stop(engine_name).await;
            Err((StatusCode::BAD_GATEWAY, msg))
        }
    }
}

pub async fn stop_external(state: &Arc<AppState>, engine_name: &str) {
    {
        let mut map = crate::locks::lock_recover(&state.external_state);
        if matches!(map.get(engine_name), Some(ExternalStatus::Stopping)) {
            return;
        }
        map.insert(engine_name.to_string(), ExternalStatus::Stopping);
    }
    let _guard = ExternalTransitionGuard::new(state, engine_name);
    let _swap = state.swap_lock.lock().await;
    set_external_status(state, engine_name, ExternalStatus::Stopping);
    {
        let _drain = DrainGuard::enter(Arc::clone(state));
        let deadline = Instant::now() + Duration::from_secs(state.cfg.router.swap.drain_timeout_s);
        while state.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    state.mgr.stop(engine_name).await;
}

pub const TPS_HISTORY_CAP: usize = 60;
const TPS_TAIL_CAP: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TpsSample {
    pub prefill: f32,
    pub decode: f32,
    pub prompt_n: u32,
    pub cache_n: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PrefillPoint {
    pub tps: f32,
    pub prompt_n: u32,
}

#[derive(Default)]
pub struct TpsHistory {
    pub prefill: VecDeque<PrefillPoint>,
    pub decode: VecDeque<f32>,
    pub last_prompt_n: u32,
    pub last_cache_n: u32,
}

impl TpsHistory {
    pub fn is_empty(&self) -> bool {
        self.prefill.is_empty() && self.decode.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LivePhase {
    #[default]
    Idle,
    Prefill,
    Decode,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LiveSlotState {
    pub phase: LivePhase,
    pub prompt_n: u32,
    pub cache_n: u32,
    pub prompt_total: u32,
    pub n_decoded: u32,
}

#[derive(serde::Deserialize)]
struct SlotNextToken {
    #[serde(default)]
    n_decoded: u32,
}

#[derive(serde::Deserialize)]
struct SlotInfo {
    #[serde(default)]
    id: i64,
    #[serde(default)]
    id_task: i64,
    #[serde(default)]
    is_processing: bool,
    #[serde(default)]
    n_prompt_tokens: u32,
    #[serde(default)]
    n_prompt_tokens_processed: u32,
    #[serde(default)]
    n_prompt_tokens_cache: u32,
    #[serde(default)]
    next_token: Vec<SlotNextToken>,
}

struct SlotTrack {
    task_id: i64,
    active: bool,
    pp_start: Instant,
    pp_base_n: u32,
    last_pp_n: u32,
    last_dec_n: u32,
    last_tg_tps: f32,
    last_poll: Instant,
    tg_win: VecDeque<(Instant, u32)>,
}

#[derive(Default)]
struct SlotsTracker {
    tracks: HashMap<i64, SlotTrack>,
}

impl SlotsTracker {
    fn reset(&mut self) {
        self.tracks.clear();
    }

    fn update(&mut self, slots: &[SlotInfo], now: Instant) -> (LiveSlotState, Option<TpsSample>) {
        if slots.is_empty() {
            self.tracks.clear();
            return (LiveSlotState::default(), None);
        }
        let seen: HashSet<i64> = slots.iter().map(|s| s.id).collect();
        self.tracks.retain(|id, _| seen.contains(id));

        let mut any_active = false;
        let mut any_decoding = false;
        let mut pp_progressed = false;
        let mut tg_progressed = false;
        let mut sum_pp_tps = 0.0_f32;
        let mut sum_tg_tps = 0.0_f32;
        let mut sum_prompt_n = 0_u32;
        let mut sum_cache_n = 0_u32;
        let mut sum_prompt_total = 0_u32;
        let mut sum_decoded = 0_u32;

        for slot in slots {
            let n_dec = slot.next_token.first().map(|t| t.n_decoded).unwrap_or(0);
            let track = self.tracks.entry(slot.id).or_insert_with(|| SlotTrack {
                task_id: slot.id_task,
                active: false,
                pp_start: now,
                pp_base_n: slot.n_prompt_tokens_processed,
                last_pp_n: slot.n_prompt_tokens_processed,
                last_dec_n: n_dec,
                last_tg_tps: 0.0,
                last_poll: now,
                tg_win: VecDeque::with_capacity(8),
            });

            if !slot.is_processing {
                track.active = false;
                track.last_poll = now;
                track.tg_win.clear();
                continue;
            }

            any_active = true;
            if n_dec > 0 {
                any_decoding = true;
            }

            if !track.active || track.task_id != slot.id_task {
                let gap = now.saturating_duration_since(track.last_poll);
                let pp_start = if !track.active && gap <= Duration::from_secs(2) {
                    track.last_poll + gap / 2
                } else {
                    now
                };
                track.task_id = slot.id_task;
                track.active = true;
                track.pp_start = pp_start;
                track.pp_base_n = slot.n_prompt_tokens_processed;
                track.last_pp_n = slot.n_prompt_tokens_processed;
                track.last_dec_n = n_dec;
                track.last_tg_tps = 0.0;
                track.tg_win.clear();
                if n_dec > 0 {
                    track.tg_win.push_back((now, n_dec));
                }
            } else {
                if slot.n_prompt_tokens_processed > track.last_pp_n {
                    let delta = slot.n_prompt_tokens_processed.saturating_sub(track.pp_base_n);
                    let dt = now.saturating_duration_since(track.pp_start).as_secs_f32();
                    if delta > 0 && dt >= 0.05 {
                        let r = delta as f32 / dt;
                        if r.is_finite() && r > 0.0 {
                            pp_progressed = true;
                            sum_pp_tps += r;
                        }
                    }
                    track.last_pp_n = slot.n_prompt_tokens_processed;
                }
                if n_dec > track.last_dec_n {
                    if track.tg_win.is_empty() && track.last_dec_n == 0 {
                        track.tg_win.push_back((track.last_poll, 0));
                    }
                    track.tg_win.push_back((now, n_dec));
                    while track.tg_win.len() > 2
                        && now.saturating_duration_since(track.tg_win[1].0) >= Duration::from_secs(1)
                    {
                        track.tg_win.pop_front();
                    }
                    if let (Some(&(t0, n0)), Some(&(t1, n1))) =
                        (track.tg_win.front(), track.tg_win.back())
                    {
                        let dt = t1.saturating_duration_since(t0).as_secs_f32();
                        let dn = n1.saturating_sub(n0);
                        if dn > 0 && dt >= 0.05 {
                            let r = dn as f32 / dt;
                            if r.is_finite() && r > 0.0 {
                                track.last_tg_tps = r;
                                tg_progressed = true;
                            }
                        }
                    }
                    track.last_dec_n = n_dec;
                }
            }
            track.last_poll = now;

            if n_dec > 0 && track.last_tg_tps > 0.0 {
                sum_tg_tps += track.last_tg_tps;
            }
            sum_prompt_n = sum_prompt_n.saturating_add(slot.n_prompt_tokens_processed);
            sum_cache_n = sum_cache_n.saturating_add(slot.n_prompt_tokens_cache);
            let pt_sum = slot
                .n_prompt_tokens_processed
                .saturating_add(slot.n_prompt_tokens_cache);
            let pt_total = if n_dec == 0 {
                slot.n_prompt_tokens.max(pt_sum)
            } else {
                pt_sum
            };
            sum_prompt_total = sum_prompt_total.saturating_add(pt_total);
            sum_decoded = sum_decoded.saturating_add(n_dec);
        }

        let phase = if !any_active {
            LivePhase::Idle
        } else if any_decoding {
            LivePhase::Decode
        } else {
            LivePhase::Prefill
        };
        let live = LiveSlotState {
            phase,
            prompt_n: sum_prompt_n,
            cache_n: sum_cache_n,
            prompt_total: sum_prompt_total,
            n_decoded: sum_decoded,
        };
        let prefill = if pp_progressed { sum_pp_tps } else { 0.0 };
        let decode = if tg_progressed { sum_tg_tps } else { 0.0 };
        let sample = if prefill > 0.0 || decode > 0.0 {
            Some(TpsSample {
                prefill,
                decode,
                prompt_n: sum_prompt_n,
                cache_n: sum_cache_n,
            })
        } else {
            None
        };
        (live, sample)
    }
}

async fn active_slots_target(state: &AppState) -> Option<(u16, String, String)> {
    let active = crate::locks::lock_recover(&state.active_model).clone();
    if let Some((model, eng_name)) = active {
        if let Some(eng) = state.cfg.engines.iter().find(|e| e.name == eng_name) {
            if eng.kind == EngineKind::Llama && state.mgr.is_running(&eng.name).await {
                return Some((eng.port, model, eng.name.clone()));
            }
        }
    }
    for eng in &state.cfg.engines {
        if eng.kind != EngineKind::Llama {
            continue;
        }
        if state.mgr.is_running(&eng.name).await {
            let model = crate::locks::lock_recover(&state.last_served)
                .get(&eng.name)
                .cloned()
                .unwrap_or_default();
            return Some((eng.port, model, eng.name.clone()));
        }
    }
    None
}

/// Poll the active llama.cpp engine's `/slots` endpoint for live mid-generation TPS.
pub async fn run_slots_poller(
    state: Shared,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut tracker = SlotsTracker::default();
    let mut last_target: Option<(u16, String)> = None;

    loop {
        if *shutdown.borrow() {
            break;
        }
        let mut delay = Duration::from_millis(500);

        if let Some((port, model, eng_name)) = active_slots_target(&state).await {
            let key = (port, model.clone());
            if last_target.as_ref() != Some(&key) {
                tracker.reset();
                *crate::locks::lock_recover(&state.tps_live) = LiveSlotState::default();
                last_target = Some(key);
            }

            let url = format!("http://127.0.0.1:{port}/slots");
            let mut req = state.http.get(&url).timeout(Duration::from_millis(400));
            if !model.is_empty() {
                req = req.query(&[("model", model.as_str())]);
            }

            match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(slots) = resp.json::<Vec<SlotInfo>>().await {
                        let (live, sample) = tracker.update(&slots, Instant::now());
                        *crate::locks::lock_recover(&state.tps_live) = live;
                        if let Some(s) = sample {
                            let meta_model = if model.is_empty() {
                                eng_name.clone()
                            } else {
                                model
                            };
                            record_tps(&state, s, meta_model, eng_name);
                        }
                        delay = if live.phase != LivePhase::Idle
                            || state.in_flight.load(Ordering::Relaxed) > 0
                        {
                            Duration::from_millis(250)
                        } else {
                            Duration::from_millis(400)
                        };
                    }
                }
                _ => {
                    tracker.reset();
                    *crate::locks::lock_recover(&state.tps_live) = LiveSlotState::default();
                }
            }
        } else if last_target.is_some() {
            tracker.reset();
            *crate::locks::lock_recover(&state.tps_live) = LiveSlotState::default();
            last_target = None;
        }

        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
        }
    }
}

#[derive(serde::Deserialize)]
struct Timings {
    #[serde(default)]
    prompt_per_second: Option<f32>,
    #[serde(default)]
    predicted_per_second: Option<f32>,
    #[serde(default)]
    prompt_ms: Option<f64>,
    #[serde(default)]
    predicted_ms: Option<f64>,
    #[serde(default)]
    predicted_n: Option<u64>,
    prompt_n: Option<u32>,
    #[serde(default)]
    cache_n: Option<u32>,
}

fn append_tail(tail: &mut Vec<u8>, chunk: &[u8]) {
    if chunk.len() >= TPS_TAIL_CAP {
        tail.clear();
        tail.extend_from_slice(&chunk[chunk.len() - TPS_TAIL_CAP..]);
        return;
    }
    let overflow = (tail.len() + chunk.len()).saturating_sub(TPS_TAIL_CAP);
    if overflow > 0 {
        tail.drain(..overflow);
    }
    tail.extend_from_slice(chunk);
}

fn extract_json_object(slice: &[u8]) -> Option<&[u8]> {
    let mut i = 0;
    while i < slice.len() && slice[i].is_ascii_whitespace() {
        i += 1;
    }
    if slice.get(i) != Some(&b':') {
        return None;
    }
    i += 1;
    while i < slice.len() && slice[i].is_ascii_whitespace() {
        i += 1;
    }
    if slice.get(i) != Some(&b'{') {
        return None;
    }
    let start = i;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    while i < slice.len() {
        let b = slice[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else {
            match b {
                b'"' => in_string = true,
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(&slice[start..=i]);
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn extract_timings_sample(tail: &[u8]) -> Option<TpsSample> {
    const NEEDLE: &[u8] = b"\"timings\"";
    let mut end = tail.len();
    while end >= NEEDLE.len() {
        let Some(pos) = tail[..end]
            .windows(NEEDLE.len())
            .rposition(|w| w == NEEDLE)
        else {
            break;
        };
        if let Some(obj) = extract_json_object(&tail[pos + NEEDLE.len()..]) {
            if let Ok(t) = serde_json::from_slice::<Timings>(obj) {
                let sanitize = |v: Option<f32>| v.filter(|x| x.is_finite() && *x > 0.0).unwrap_or(0.0);
                let prompt_n = t.prompt_n.unwrap_or(0);
                let cache_n = t.cache_n.unwrap_or(0);
                let prefill = if prompt_n > 0 { sanitize(t.prompt_per_second) } else { 0.0 };
                let decode = sanitize(t.predicted_per_second);
                if prefill > 0.0 || decode > 0.0 {
                    return Some(TpsSample { prefill, decode, prompt_n, cache_n });
                }
            }
        }
        end = pos;
    }
    None
}

fn record_tps(state: &AppState, sample: TpsSample, model: String, engine: String) {
    let mut hist = crate::locks::lock_recover(&state.tps_hist);
    if sample.prefill.is_finite() && sample.prefill > 0.0 {
        hist.prefill.push_back(PrefillPoint {
            tps: sample.prefill,
            prompt_n: sample.prompt_n,
        });
        while hist.prefill.len() > TPS_HISTORY_CAP {
            hist.prefill.pop_front();
        }
    }
    if sample.decode.is_finite() && sample.decode > 0.0 {
        hist.decode.push_back(sample.decode);
        while hist.decode.len() > TPS_HISTORY_CAP {
            hist.decode.pop_front();
        }
    }
    if sample.prompt_n > 0 || sample.cache_n > 0 {
        hist.last_prompt_n = sample.prompt_n;
        hist.last_cache_n = sample.cache_n;
    }
    drop(hist);
    *crate::locks::lock_recover(&state.tps_last_meta) = Some((model, engine));
}

/// Stream wrapper: pegang FlightGuard sampai stream EOF / client disconnect.
/// Observasional murni: buffer tail 4 KiB untuk parse `timings` di EOF tanpa mutasi request/response.
struct GuardedStream<S> {
    inner: Pin<Box<S>>,
    guard: FlightGuard,
    tail: Vec<u8>,
    capture: bool,
    errored: bool,
    recorded: bool,
    model: String,
    engine: String,
    req_id: String,
    endpoint: String,
    status: u16,
    stream: bool,
    started: std::time::Instant,
}
impl<S, B, E> Stream for GuardedStream<S>
where
    S: Stream<Item = Result<B, E>> + Send + 'static,
    B: AsRef<[u8]>,
{
    type Item = Result<B, E>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let poll = self.inner.as_mut().poll_next(cx);
        match &poll {
            Poll::Ready(Some(Ok(chunk))) => {
                if self.capture && !self.errored {
                    append_tail(&mut self.tail, chunk.as_ref());
                }
            }
            Poll::Ready(Some(Err(_))) => {
                self.errored = true;
                self.tail.clear();
            }
            Poll::Ready(None) => {
                self.finish(true);
            }
            Poll::Pending => {}
        }
        poll
    }
}
impl<S> GuardedStream<S> {
    fn finish(&mut self, clean_eof: bool) {
        if self.recorded { return; }
        self.recorded = true;
        let state = &self.guard.0;
        let mut sample_opt = None;
        if clean_eof && self.capture && !self.errored {
            sample_opt = extract_timings_sample(&self.tail);
        }
        if let Some(sample) = sample_opt {
            record_tps(state, sample, self.model.clone(), self.engine.clone());
        }
        let (prompt_ms, predicted_ms, completion_tokens) = if clean_eof && self.capture && !self.errored {
            extract_audit_timings(&self.tail).unwrap_or((None, None, None))
        } else { (None, None, None) };
        let (prompt_n, cache_n) = if clean_eof && self.capture && !self.errored {
            sample_opt.map(|s| (Some(s.prompt_n), Some(s.cache_n))).unwrap_or((None, None))
        } else { (None, None) };
        crate::audit::record_audit(state, crate::audit::AuditEvent {
            ts_utc: crate::audit::utc_now_rfc3339(),
            req_id: std::mem::take(&mut self.req_id),
            method: "POST".to_string(),
            path: self.endpoint.clone(),
            engine: self.engine.clone(),
            engine_kind: "llama".to_string(),
            model: self.model.clone(),
            stream: self.stream,
            status: self.status,
            prompt_n,
            cache_n,
            completion_tokens,
            prompt_ms,
            predicted_ms,
            wall_ms: self.started.elapsed().as_millis() as u64,
            error: if self.errored { Some("stream error".to_string()) } else if !clean_eof { Some("client_disconnected".to_string()) } else { None },
        });
        touch_activity(state);
    }
}
impl<S> Drop for GuardedStream<S> {
    fn drop(&mut self) {
        if !self.recorded { self.finish(false); }
    }
}
pub fn router(state: Shared) -> Router {
    let mut r = Router::new()
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat))
        .route("/v1/*tail", any(passthrough_v1));
    if state.admin_enabled {
        r = r.merge(crate::admin::admin_routes());
    }
    r.with_state(state)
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
    engine.kind == EngineKind::Llama
        && effective_enabled(state, engine)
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
        e.kind == EngineKind::Llama
            && effective_enabled(state, e)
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
        if e.kind != EngineKind::Llama {
            continue;
        }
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
    {
        let external = crate::locks::lock_recover(&s.external_state);
        for e in &s.cfg.engines {
            if e.kind != EngineKind::External
                || external.get(&e.name).copied() != Some(ExternalStatus::Ready)
            {
                continue;
            }
            let Some(id) = e.model_id.as_deref().filter(|id| !id.is_empty()) else {
                continue;
            };
            if !catalog_ids.insert(id.to_string()) {
                continue;
            }
            data.push(json!({
                "id": id, "object": "model", "owned_by": e.name,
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
    if state.cfg.router.auto_swap {
        clear_external_state(state, None);
        state.mgr.stop_all_except(Some(&engine.name)).await;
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

async fn chat(State(s): State<Shared>, mut headers: HeaderMap, body: Json<Value>) -> Response {
    if let Some(model) = body.0.get("model").and_then(|v| v.as_str()) {
        if let Some(eng) = s.cfg.engines.iter().find(|e| {
            e.kind == EngineKind::External
                && e.model_id.as_deref() == Some(model)
                && ready_external(&s, &e.name)
        }).cloned() {
            headers
                .entry(header::CONTENT_TYPE)
                .or_insert_with(|| header::HeaderValue::from_static("application/json"));
            return proxy_external(
                &s,
                &eng,
                Method::POST,
                "/v1/chat/completions",
                headers,
                Bytes::from(serde_json::to_vec(&body.0).unwrap_or_default()),
            )
            .await;
        }
    }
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
        match try_acquire_flight(&s) {
            Ok(g) => {
                if s.draining.load(Ordering::SeqCst) {
                    drop(g);
                    continue;
                }
                break g;
            }
            Err(resp) => return resp,
        }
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
        guard = loop {
            while s.draining.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            match try_acquire_flight(&s) {
                Ok(g) => {
                    if s.draining.load(Ordering::SeqCst) {
                        drop(g);
                        continue;
                    }
                    break g;
                }
                Err(resp) => return resp,
            }
        };
    }

    forward(&s, &cfg, model.to_string(), body, guard).await
}

async fn forward(
    state: &Shared,
    cfg: &crate::config::EngineCfg,
    model: String,
    body: Json<Value>,
    guard: FlightGuard,
) -> Response {
    let started = std::time::Instant::now();
    let url = format!("http://127.0.0.1:{}/v1/chat/completions", cfg.port);
    match state.http.post(&url).json(&body.0).send().await {
        Ok(r) => {
            let status = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::OK);
            let mut builder = Response::builder().status(status);
            if let Some(ct) = r.headers().get(reqwest::header::CONTENT_TYPE) {
                builder = builder.header(reqwest::header::CONTENT_TYPE, ct.clone());
            }
            let is_stream = r
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
            let stream = GuardedStream {
                inner: Box::pin(r.bytes_stream()),
                guard,
                tail: Vec::new(),
                capture: status.is_success(),
                errored: false,
                recorded: false,
                model,
                engine: cfg.name.clone(),
                req_id: crate::audit::next_req_id(),
                endpoint: "/v1/chat/completions".to_string(),
                status: status.as_u16(),
                stream: is_stream,
                started,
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

struct ProxyGuardedStream<S> {
    inner: Pin<Box<S>>,
    guard: FlightGuard,
    tail: Vec<u8>,
    errored: bool,
    recorded: bool,
    req_id: String,
    endpoint: String,
    engine: String,
    engine_kind: String,
    model: String,
    status: u16,
    stream: bool,
    started: std::time::Instant,
}
impl<S, B, E> Stream for ProxyGuardedStream<S>
where
    S: Stream<Item = Result<B, E>> + Send + 'static,
    B: AsRef<[u8]>,
{
    type Item = Result<B, E>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let poll = self.inner.as_mut().poll_next(cx);
        match &poll {
            Poll::Ready(Some(Ok(chunk))) => append_tail(&mut self.tail, chunk.as_ref()),
            Poll::Ready(Some(Err(_))) => {
                self.errored = true;
                self.tail.clear();
            }
            Poll::Ready(None) => self.finish(true),
            Poll::Pending => {}
        }
        poll
    }
}
impl<S> ProxyGuardedStream<S> {
    fn finish(&mut self, clean_eof: bool) {
        if self.recorded { return; }
        self.recorded = true;
        let state = &self.guard.0;
        let (prompt_ms, predicted_ms, completion_tokens) = if clean_eof && !self.errored {
            extract_audit_timings(&self.tail).unwrap_or((None, None, None))
        } else { (None, None, None) };
        let (prompt_n, cache_n) = if clean_eof && !self.errored {
            extract_timings_sample(&self.tail).map(|s| (Some(s.prompt_n), Some(s.cache_n))).unwrap_or((None, None))
        } else { (None, None) };
        crate::audit::record_audit(state, crate::audit::AuditEvent {
            ts_utc: crate::audit::utc_now_rfc3339(),
            req_id: std::mem::take(&mut self.req_id),
            method: "POST".to_string(),
            path: self.endpoint.clone(),
            engine: self.engine.clone(),
            engine_kind: self.engine_kind.clone(),
            model: self.model.clone(),
            stream: self.stream,
            status: self.status,
            prompt_n,
            cache_n,
            completion_tokens,
            prompt_ms,
            predicted_ms,
            wall_ms: self.started.elapsed().as_millis() as u64,
            error: if self.errored { Some("stream error".to_string()) } else if !clean_eof { Some("client_disconnected".to_string()) } else { None },
        });
        touch_activity(state);
    }
}
impl<S> Drop for ProxyGuardedStream<S> {
    fn drop(&mut self) {
        if !self.recorded { self.finish(false); }
    }
}

fn hop_by_hop(name: &header::HeaderName) -> bool {
    matches!(
        name.as_str().to_ascii_lowercase().as_str(),
        "host" | "connection" | "keep-alive" | "proxy-authenticate" | "proxy-authorization"
            | "te" | "trailers" | "transfer-encoding" | "upgrade" | "content-length"
    )
}

async fn proxy_external(
    state: &Shared,
    eng: &crate::config::EngineCfg,
    method: Method,
    path_and_query: &str,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let guard = loop {
        while state.draining.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        match try_acquire_flight(state) {
            Ok(g) => {
                if state.draining.load(Ordering::SeqCst) {
                    drop(g);
                    continue;
                }
                break g;
            }
            Err(resp) => return resp,
        }
    };
    touch_activity(state);
    if !ready_external(state, &eng.name) || !state.mgr.is_running(&eng.name).await {
        let mut map = crate::locks::lock_recover(&state.external_state);
        if map.get(&eng.name) == Some(&ExternalStatus::Ready) {
            map.remove(&eng.name);
        }
        drop(map);
        drop(guard);
        return (StatusCode::BAD_GATEWAY, Json(json!({ "error": format!("external engine '{}' is not running", eng.name) }))).into_response();
    }
    let started = std::time::Instant::now();
    let peek_model = if method != Method::GET && method != Method::HEAD {
        serde_json::from_slice::<Value>(&body).ok().and_then(|v| v.get("model").and_then(|m| m.as_str().map(String::from)))
    } else { None };
    let url = format!("http://127.0.0.1:{}{}", eng.port, path_and_query);
    let mut req = state.http.request(method, &url);
    let override_auth = eng.api_key.as_deref().filter(|k| !k.is_empty());
    for (name, value) in headers.iter() {
        if !hop_by_hop(name) && !(override_auth.is_some() && *name == header::AUTHORIZATION) {
            req = req.header(name.clone(), value.clone());
        }
    }
    if let Some(key) = override_auth {
        req = req.header(header::AUTHORIZATION, format!("Bearer {key}"));
    }
    req = req.body(body);
    match req.send().await {
        Ok(r) => {
            let status = StatusCode::from_u16(r.status().as_u16()).unwrap_or(StatusCode::OK);
            let mut builder = Response::builder().status(status);
            for (name, value) in r.headers().iter() {
                if !hop_by_hop(name) {
                    builder = builder.header(name.clone(), value.clone());
                }
            }
            let is_stream = r
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));
            let stream = ProxyGuardedStream {
                inner: Box::pin(r.bytes_stream()),
                guard,
                tail: Vec::new(),
                errored: false,
                recorded: false,
                req_id: crate::audit::next_req_id(),
                endpoint: path_and_query.to_string(),
                engine: eng.name.clone(),
                engine_kind: "external".to_string(),
                model: peek_model.unwrap_or_else(|| eng.model_id.clone().unwrap_or_default()),
                status: status.as_u16(),
                stream: is_stream,
                started,
            };
            builder
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }
        Err(e) => {
            drop(guard);
            (StatusCode::BAD_GATEWAY, Json(json!({ "error": e.to_string() }))).into_response()
        }
    }
}

async fn passthrough_v1(State(s): State<Shared>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let method = parts.method;
    let path_and_query = parts.uri.path_and_query().map(|pq| pq.as_str().to_string()).unwrap_or_else(|| "/v1/".to_string());
    let headers = parts.headers;
    let is_json = headers.get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/json"));
    let bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(b) => b,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))).into_response(),
    };
    let peek_model: Option<String> = if is_json && !matches!(method, Method::GET | Method::HEAD) {
        serde_json::from_slice::<Value>(&bytes).ok().and_then(|v| v.get("model").and_then(|m| m.as_str()).map(|m| m.to_string()))
    } else {
        None
    };
    if let Some(model) = peek_model {
        if let Some(eng) = s.cfg.engines.iter().find(|e| e.kind == EngineKind::External && e.model_id.as_deref() == Some(model.as_str()) && ready_external(&s, &e.name)).cloned() {
            return proxy_external(&s, &eng, method, &path_and_query, headers, bytes).await;
        }
        return (StatusCode::NOT_FOUND, Json(json!({ "error": format!("external model '{model}' is not ready") }))).into_response();
    }
    let ready: Vec<crate::config::EngineCfg> = s.cfg.engines.iter()
        .filter(|e| e.kind == EngineKind::External && ready_external(&s, &e.name))
        .cloned()
        .collect();
    match ready.len() {
        0 => (StatusCode::NOT_FOUND, Json(json!({ "error": "no ready external engine" }))).into_response(),
        1 => proxy_external(&s, &ready[0], method, &path_and_query, headers, bytes).await,
        _ => (StatusCode::BAD_REQUEST, Json(json!({ "error": "multiple ready external engines; specify model" }))).into_response(),
    }
}
/// Start an engine via the same choke point as the GUI Start button.
pub async fn admin_start_engine(s: &Shared, name: &str, model_override: Option<String>) -> Result<serde_json::Value, (StatusCode, String)> {
    let eng = s.cfg.engines.iter().find(|e| e.name == name).cloned()
        .ok_or((StatusCode::NOT_FOUND, format!("unknown engine '{name}'")))?;
    if !effective_enabled(s, &eng) {
        return Err((StatusCode::BAD_REQUEST, format!("engine '{name}' is disabled")));
    }
    match eng.kind {
        EngineKind::External => {
            start_external(s, name).await?;
            Ok(json!({ "ok": true, "engine": name, "model": eng.model_id }))
        }
        EngineKind::Llama => {
            let active = crate::locks::lock_recover(&s.active_model).clone();
            let mut model_id = model_override.filter(|m| !m.is_empty())
                .or_else(|| active.as_ref().and_then(|(m, e)| if e == &eng.name { Some(m.clone()) } else { None }))
                .unwrap_or_default();
            if model_id.is_empty() {
                if let Some(first) = crate::locks::read_recover(&s.routable)
                    .iter()
                    .filter_map(|n| s.cfg.engines.iter().find(|e| &e.name == n))
                    .filter(|e| e.name == name)
                    .flat_map(|e| &e.models)
                    .find(|m| !m.non_routable)
                {
                    model_id = first.id.clone();
                }
            }
            let model_path = if model_id.is_empty() { None } else {
                eng.models.iter().find(|m| m.id == model_id).and_then(|m| m.path.clone())
                    .or_else(|| crate::locks::read_recover(&s.registered_models).get(&model_id).cloned())
            };
            let _swap = s.swap_lock.lock().await;
            spawn_and_wait(s, &eng, &model_id, model_path.as_deref()).await?;
            Ok(json!({ "ok": true, "engine": name, "model": model_id }))
        }
    }
}

/// Stop an engine gracefully, using the kind-specific path.
pub async fn admin_stop_engine(s: &Shared, name: &str) -> Result<serde_json::Value, (StatusCode, String)> {
    let eng = s.cfg.engines.iter().find(|e| e.name == name).cloned()
        .ok_or((StatusCode::NOT_FOUND, format!("unknown engine '{name}'")))?;
    match eng.kind {
        EngineKind::External => {
            stop_external(s, name).await;
            Ok(json!({ "ok": true, "engine": name }))
        }
        EngineKind::Llama => {
            let _swap = s.swap_lock.lock().await;
            {
                let _drain = DrainGuard::enter(Arc::clone(s));
                let deadline = Instant::now() + Duration::from_secs(s.cfg.router.swap.drain_timeout_s);
                while s.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
            s.mgr.stop(name).await;
            {
                let mut active = crate::locks::lock_recover(&s.active_model);
                if active.as_ref().is_some_and(|(_, e)| e == name) { *active = None; }
            }
            Ok(json!({ "ok": true, "engine": name }))
        }
    }
}

/// Stop every running engine without shutting down the router.
pub async fn admin_stop_all(s: &Shared) -> Result<serde_json::Value, (StatusCode, String)> {
    let _swap = s.swap_lock.lock().await;
    {
        let _drain = DrainGuard::enter(Arc::clone(s));
        let deadline = Instant::now() + Duration::from_secs(s.cfg.router.swap.drain_timeout_s);
        while s.in_flight.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    s.mgr.stop_all().await;
    *crate::locks::lock_recover(&s.active_model) = None;
    crate::locks::lock_recover(&s.external_state).clear();
    Ok(json!({ "ok": true }))
}

/// Background watcher: stop all engines after `idle_stop_s` seconds of inactivity.
pub fn run_idle_stop_watcher(state: Shared, mut shutdown_rx: tokio::sync::watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let idle_stop_s = state.cfg.router.governance.idle_stop_s;
        if idle_stop_s == 0 { return; }
        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() { return; }
                }
                _ = tokio::time::sleep(Duration::from_secs(5)) => {
                    let idle = crate::locks::lock_recover(&state.last_activity).elapsed()
                        >= Duration::from_secs(idle_stop_s);
                    if state.in_flight.load(Ordering::SeqCst) == 0 && !state.draining.load(Ordering::SeqCst) && idle {
                        let _swap = state.swap_lock.lock().await;
                        let still_idle = crate::locks::lock_recover(&state.last_activity).elapsed()
                            >= Duration::from_secs(idle_stop_s);
                        if state.in_flight.load(Ordering::SeqCst) == 0 && !state.draining.load(Ordering::SeqCst) && still_idle {
                            if !state.mgr.running_names().await.is_empty() {
                                state.mgr.stop_all().await;
                                *crate::locks::lock_recover(&state.active_model) = None;
                                crate::locks::lock_recover(&state.external_state).clear();
                            }
                        }
                    }
                }
            }
        }
    })
}
/// `take(cap + 1)` memaksa enforcement walau metadata bohong. CRC32 zip

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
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
            ..Default::default()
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
            tps_hist: Default::default(),
            tps_last_meta: Default::default(),
            tps_live: Default::default(),
            external_state: Default::default(),
            audit_tx: None,
            audit_dropped: AtomicU64::new(0),
            audit_ring: std::sync::Mutex::new(std::collections::VecDeque::new()),
            last_activity: std::sync::Mutex::new(Instant::now()),
            started_at: Instant::now(),
            headless: false,
            admin_enabled: false,
            vram: Arc::new(std::sync::Mutex::new(None)),
            http: http_client(),
        }
    }

    #[test]
    fn effective_cmd_and_enabled_honor_runtime_overrides() {
        let mut eng = test_engine("llama-official", vec![test_model("m", false)]);
        eng.enabled = false;
        eng.cmd = "CHANGE-ME".into();
        let cfg = Config {
            router: crate::config::RouterCfg { port: 8090, auto_swap: false, swap: Default::default(), admin_api: false, audit: Default::default(), governance: Default::default() },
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
                admin_api: false,
                audit: Default::default(),
                governance: Default::default(),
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
                admin_api: false,
                audit: Default::default(),
                governance: Default::default(),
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
                admin_api: false,
                audit: Default::default(),
                governance: Default::default(),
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
            tps_hist: Default::default(),
            tps_last_meta: Default::default(),
            tps_live: Default::default(),
            external_state: Default::default(),
            audit_tx: None,
            audit_dropped: AtomicU64::new(0),
            audit_ring: std::sync::Mutex::new(std::collections::VecDeque::new()),
            last_activity: std::sync::Mutex::new(Instant::now()),
            started_at: Instant::now(),
            headless: false,
            admin_enabled: false,
            vram: Arc::new(std::sync::Mutex::new(None)),
            http: http_client(),
        });
        let resp = chat(
            State(state),
            HeaderMap::new(),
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
                admin_api: false,
                audit: Default::default(),
                governance: Default::default(),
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
            tps_hist: Default::default(),
            tps_last_meta: Default::default(),
            tps_live: Default::default(),
            external_state: Default::default(),
            audit_tx: None,
            audit_dropped: AtomicU64::new(0),
            audit_ring: std::sync::Mutex::new(std::collections::VecDeque::new()),
            last_activity: std::sync::Mutex::new(Instant::now()),
            started_at: Instant::now(),
            headless: false,
            admin_enabled: false,
            vram: Arc::new(std::sync::Mutex::new(None)),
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
            router: crate::config::RouterCfg { port: 8090, auto_swap: true, swap: Default::default(), admin_api: false, audit: Default::default(), governance: Default::default() },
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
                admin_api: false,
                audit: Default::default(),
                governance: Default::default(),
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
                admin_api: false,
                audit: Default::default(),
                governance: Default::default(),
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
            tps_hist: Default::default(),
            tps_last_meta: Default::default(),
            tps_live: Default::default(),
            external_state: Default::default(),
            audit_tx: None,
            audit_dropped: AtomicU64::new(0),
            audit_ring: std::sync::Mutex::new(std::collections::VecDeque::new()),
            last_activity: std::sync::Mutex::new(Instant::now()),
            started_at: Instant::now(),
            headless: false,
            admin_enabled: false,
            vram: Arc::new(std::sync::Mutex::new(None)),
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
                admin_api: false,
                audit: Default::default(),
                governance: Default::default(),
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
                admin_api: false,
                audit: Default::default(),
                governance: Default::default(),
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
            tps_hist: Default::default(),
            tps_last_meta: Default::default(),
            tps_live: Default::default(),
            external_state: Default::default(),
            audit_tx: None,
            audit_dropped: AtomicU64::new(0),
            audit_ring: std::sync::Mutex::new(std::collections::VecDeque::new()),
            last_activity: std::sync::Mutex::new(Instant::now()),
            started_at: Instant::now(),
            headless: false,
            admin_enabled: false,
            vram: Arc::new(std::sync::Mutex::new(None)),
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
        let resp = chat(State(Arc::clone(&state)), HeaderMap::new(), Json(json!({ "model": "stub-model", "messages": [] }))).await;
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
        let resp = chat(State(Arc::clone(&state)), HeaderMap::new(), Json(json!({ "model": "stub-model", "messages": [] }))).await;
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
                    admin_api: false,
                    audit: Default::default(),
                    governance: Default::default(),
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

    #[test]
    fn extract_timings_cold_json() {
        let raw = br#"{"choices":[],"timings":{"cache_n":0,"prompt_n":158,"prompt_ms":138.567,"prompt_per_second":1140.24,"predicted_n":4,"predicted_per_second":92.16}}"#;
        let s = extract_timings_sample(raw).expect("sample expected");
        assert_eq!(s.prompt_n, 158);
        assert_eq!(s.cache_n, 0);
        assert!((s.prefill - 1140.24).abs() < 0.01);
        assert!((s.decode - 92.16).abs() < 0.01);
    }

    #[test]
    fn extract_timings_sse_final_chunk_before_done() {
        let raw = b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":158},\"timings\":{\"cache_n\":153,\"prompt_n\":5,\"prompt_per_second\":81.9,\"predicted_per_second\":95.84}}\n\ndata: [DONE]\n\n";
        let s = extract_timings_sample(raw).expect("sample expected");
        assert_eq!(s.prompt_n, 5);
        assert_eq!(s.cache_n, 153);
        assert!((s.prefill - 81.9).abs() < 0.01);
        assert!((s.decode - 95.84).abs() < 0.01);
    }

    #[test]
    fn extract_timings_full_cache_hit_keeps_decode() {
        let raw = br#"{"timings":{"cache_n":158,"prompt_n":0,"prompt_per_second":null,"predicted_per_second":97.07}}"#;
        let s = extract_timings_sample(raw).expect("decode-only cache hit expected");
        assert_eq!(s.prefill, 0.0);
        assert!((s.decode - 97.07).abs() < 0.01);
        assert_eq!(s.prompt_n, 0);
        assert_eq!(s.cache_n, 158);
    }

    #[test]
    fn extract_timings_reverse_scan_ignores_prose_match() {
        let raw = br#"{"choices":[{"delta":{"content":"example \"timings\": {\"prompt_per_second\": 9999}"}}],"timings":{"prompt_n":10,"cache_n":0,"prompt_per_second":500.0,"predicted_per_second":50.0}}"#;
        let s = extract_timings_sample(raw).expect("trailing timings expected");
        assert!((s.prefill - 500.0).abs() < 0.01);
        assert!((s.decode - 50.0).abs() < 0.01);
    }

    #[test]
    fn extract_timings_after_rolling_tail_truncation() {
        let mut tail = Vec::new();
        let prefix = vec![b'x'; TPS_TAIL_CAP + 200];
        append_tail(&mut tail, &prefix);
        let suffix = br#"{"timings":{"prompt_n":12,"cache_n":4,"prompt_per_second":300.5,"predicted_per_second":42.25}}"#;
        append_tail(&mut tail, suffix);
        assert_eq!(tail.len(), TPS_TAIL_CAP);
        let s = extract_timings_sample(&tail).expect("trailing timings after truncation");
        assert!((s.prefill - 300.5).abs() < 0.01);
        assert!((s.decode - 42.25).abs() < 0.01);
    }

    #[test]
    fn record_tps_caps_history_at_limit() {
        let state = test_state(
            Config {
                router: crate::config::RouterCfg { port: 8090, auto_swap: false, swap: Default::default(), admin_api: false, audit: Default::default(), governance: Default::default() },
                engines: vec![],
                scan_roots: vec![],
            },
            HashSet::new(),
        );
        for i in 0..(TPS_HISTORY_CAP + 15) {
            record_tps(
                &state,
                TpsSample { prefill: i as f32 + 1.0, decode: 10.0, prompt_n: 1, cache_n: 0 },
                "m".into(),
                "llama-official".into(),
            );
        }
        let hist = crate::locks::lock_recover(&state.tps_hist);
        assert_eq!(hist.prefill.len(), TPS_HISTORY_CAP);
        assert_eq!(hist.decode.len(), TPS_HISTORY_CAP);
        assert_eq!(hist.prefill.front().unwrap().tps, 16.0);
        assert_eq!(hist.prefill.back().unwrap().tps, (TPS_HISTORY_CAP + 15) as f32);
        let meta = crate::locks::lock_recover(&state.tps_last_meta);
        assert_eq!(
            meta.as_ref().map(|(m, e)| (m.as_str(), e.as_str())),
            Some(("m", "llama-official"))
        );
    }

    #[tokio::test]
    async fn guarded_stream_records_clean_eof_and_skips_errors_non2xx_and_early_drop() {
        use futures::StreamExt;
        let make_state = || {
            Arc::new(test_state(
                Config {
                    router: crate::config::RouterCfg { port: 8090, auto_swap: false, swap: Default::default(), admin_api: false, audit: Default::default(), governance: Default::default() },
                    engines: vec![],
                    scan_roots: vec![],
                },
                HashSet::new(),
            ))
        };
        let payload = b"data: {\"timings\":{\"prompt_n\":10,\"cache_n\":2,\"prompt_per_second\":200.0,\"predicted_per_second\":40.0}}\n\ndata: [DONE]\n\n";

        // 1. Clean 2xx EOF records sample and preserves exact bytes.
        let st = make_state();
        let mut s = GuardedStream {
            inner: Box::pin(futures::stream::iter(vec![Ok::<_, &str>(payload.as_slice())])),
            guard: FlightGuard::acquire(Arc::clone(&st)),
            tail: Vec::new(),
            capture: true,
            errored: false,
            recorded: false,
            model: "m1".into(),
            engine: "llama-official".into(),
            req_id: "test".into(),
            endpoint: "/v1/chat/completions".into(),
            status: 200,
            stream: false,
            started: Instant::now(),
        };
        let mut got = Vec::new();
        while let Some(item) = s.next().await {
            got.extend_from_slice(item.unwrap());
        }
        assert_eq!(got.as_slice(), payload.as_slice());
        {
            let h = crate::locks::lock_recover(&st.tps_hist);
            assert_eq!(h.prefill.len(), 1);
            assert_eq!(h.decode.len(), 1);
        }
        assert_eq!(
            crate::locks::lock_recover(&st.tps_last_meta).as_ref(),
            Some(&("m1".into(), "llama-official".into()))
        );

        // 2. Stream yielding Err then None records nothing.
        let st = make_state();
        let mut s = GuardedStream {
            inner: Box::pin(futures::stream::iter(vec![
                Ok::<_, &str>(payload.as_slice()),
                Err("boom"),
            ])),
            guard: FlightGuard::acquire(Arc::clone(&st)),
            tail: Vec::new(),
            capture: true,
            errored: false,
            recorded: false,
            model: "m1".into(),
            engine: "llama-official".into(),
            req_id: "test".into(),
            endpoint: "/v1/chat/completions".into(),
            status: 200,
            stream: false,
            started: Instant::now(),
        };
        while let Some(_) = s.next().await {}
        assert!(crate::locks::lock_recover(&st.tps_hist).is_empty());

        // 3. Non-2xx (capture: false) records nothing.
        let st = make_state();
        let mut s = GuardedStream {
            inner: Box::pin(futures::stream::iter(vec![Ok::<_, &str>(payload.as_slice())])),
            guard: FlightGuard::acquire(Arc::clone(&st)),
            tail: Vec::new(),
            capture: false,
            errored: false,
            recorded: false,
            model: "m1".into(),
            engine: "llama-official".into(),
            req_id: "test".into(),
            endpoint: "/v1/chat/completions".into(),
            status: 200,
            stream: false,
            started: Instant::now(),
        };
        while let Some(_) = s.next().await {}
        assert!(crate::locks::lock_recover(&st.tps_hist).is_empty());

        // 4. Early drop before EOF records nothing.
        let st = make_state();
        let mut s = GuardedStream {
            inner: Box::pin(futures::stream::iter(vec![Ok::<_, &str>(payload.as_slice())])),
            guard: FlightGuard::acquire(Arc::clone(&st)),
            tail: Vec::new(),
            capture: true,
            errored: false,
            recorded: false,
            model: "m1".into(),
            engine: "llama-official".into(),
            req_id: "test".into(),
            endpoint: "/v1/chat/completions".into(),
            status: 200,
            stream: false,
            started: Instant::now(),
        };
        assert!(s.next().await.is_some());
        drop(s);
        assert!(crate::locks::lock_recover(&st.tps_hist).is_empty());
    }

    #[test]
    fn slots_tracker_measures_live_prefill_and_decode_and_resets_idle() {
        let mut tr = SlotsTracker::default();
        let t0 = Instant::now();
        let slot = |proc: bool, task: i64, pt: u32, pt_proc: u32, cache: u32, dec: u32| SlotInfo {
            id: 0,
            id_task: task,
            is_processing: proc,
            n_prompt_tokens: pt,
            n_prompt_tokens_processed: pt_proc,
            n_prompt_tokens_cache: cache,
            next_token: vec![SlotNextToken { n_decoded: dec }],
        };

        // 1. Idle baseline sets last_poll for midpoint prefill start estimate.
        let (live, smp) = tr.update(&[slot(false, 1, 0, 0, 0, 0)], t0);
        assert_eq!(live.phase, LivePhase::Idle);
        assert!(smp.is_none());

        // 2. Task 2 starts prefill (batch 1 in flight: processed still 0).
        let t1 = t0 + Duration::from_millis(300);
        let (live, smp) = tr.update(&[slot(true, 2, 4096, 0, 128, 0)], t1);
        assert_eq!(live.phase, LivePhase::Prefill);
        assert_eq!(live.prompt_total, 4096);
        assert!(smp.is_none());

        // 3. Batch 1 completes: 3840 tokens processed; midpoint start = t0 + 150ms -> dt = 1.45s.
        let t2 = t0 + Duration::from_millis(1600);
        let (live, smp) = tr.update(&[slot(true, 2, 5000, 3840, 128, 0)], t2);
        assert_eq!(live.phase, LivePhase::Prefill);
        let s = smp.expect("prefill batch should emit live sample");
        assert!((s.prefill - (3840.0 / 1.45)).abs() < 1.0, "got {}", s.prefill);
        assert_eq!(s.decode, 0.0);

        // 4. Decode starts: 30 tokens decoded over 250ms -> 120 t/s.
        let t3 = t2 + Duration::from_millis(250);
        let (live, smp) = tr.update(&[slot(true, 2, 5030, 4872, 128, 30)], t3);
        assert_eq!(live.phase, LivePhase::Decode);
        assert_eq!(live.n_decoded, 30);
        assert_eq!(live.prompt_total, 5000);
        let s = smp.expect("decode should emit live sample");
        assert!((s.decode - 120.0).abs() < 0.5, "got {}", s.decode);
        assert!(s.prefill > 0.0);

        // 5. Decode continues: 60 tokens total after +250ms -> 60 / 0.5s = 120 t/s;
        //    prefill did NOT advance so s.prefill must be 0.0 (doesn't repeat into prefill series).
        let t4 = t3 + Duration::from_millis(250);
        let (_, smp) = tr.update(&[slot(true, 2, 5060, 4872, 128, 60)], t4);
        let s = smp.expect("decode tick 2 should emit live sample");
        assert!((s.decode - 120.0).abs() < 0.5, "got {}", s.decode);
        assert_eq!(s.prefill, 0.0);
        // 6. Stall (no new tokens) emits no duplicate sample.
        let t5 = t4 + Duration::from_millis(250);
        let (live, smp) = tr.update(&[slot(true, 2, 5060, 4872, 128, 60)], t5);
        assert_eq!(live.phase, LivePhase::Decode);
        assert!(smp.is_none());

        // 7. Returns to idle without emitting a zero sample.
        let t6 = t5 + Duration::from_millis(250);
        let (live, smp) = tr.update(&[slot(false, 2, 5060, 0, 0, 0)], t6);
        assert_eq!(live.phase, LivePhase::Idle);
        assert!(smp.is_none());
    }

    #[test]
    fn slots_tracker_mid_prefill_join_has_no_spike() {
        let mut tr = SlotsTracker::default();
        let t0 = Instant::now();
        let mk = |pt_proc: u32| SlotInfo {
            id: 0,
            id_task: 9,
            is_processing: true,
            n_prompt_tokens: 20000,
            n_prompt_tokens_processed: pt_proc,
            n_prompt_tokens_cache: 0,
            next_token: vec![SlotNextToken { n_decoded: 0 }],
        };
        // First seen already at 8192 tokens processed -> base = 8192, no spike sample yet.
        let (_, smp) = tr.update(&[mk(8192)], t0);
        assert!(smp.is_none());
        // 1s later reaches 10192 (+2000) -> rate is 2000 t/s, NOT 10192 t/s.
        let (_, smp) = tr.update(&[mk(10192)], t0 + Duration::from_secs(1));
        let s = smp.expect("expected delta prefill sample");
        assert!((s.prefill - 2000.0).abs() < 1.0, "got {}", s.prefill);
    }

    #[test]
    fn record_tps_decouples_prefill_and_decode_series() {
        let state = test_state(
            Config {
                router: crate::config::RouterCfg { port: 8090, auto_swap: false, swap: Default::default(), admin_api: false, audit: Default::default(), governance: Default::default() },
                engines: vec![],
                scan_roots: vec![],
            },
            HashSet::new(),
        );
        // Prefill-only tick must not push 0 into decode.
        record_tps(
            &state,
            TpsSample { prefill: 1800.0, decode: 0.0, prompt_n: 4096, cache_n: 100 },
            "m".into(),
            "llama-official".into(),
        );
        // Decode-only ticks (e.g. fast/cached prefill or ongoing decode) must not push 0 into prefill.
        for d in [120.0, 130.0, 125.0] {
            record_tps(
                &state,
                TpsSample { prefill: 0.0, decode: d, prompt_n: 4096, cache_n: 100 },
                "m".into(),
                "llama-official".into(),
            );
        }
        let h = crate::locks::lock_recover(&state.tps_hist);
        assert_eq!(h.prefill.len(), 1);
        assert_eq!(h.prefill[0].tps, 1800.0);
        assert_eq!(h.decode.len(), 3);
        assert_eq!(h.decode[0], 120.0);
        assert_eq!(h.decode[2], 125.0);
        assert_eq!(h.last_prompt_n, 4096);
        assert_eq!(h.last_cache_n, 100);
    }

    #[test]
    fn external_engine_rejected_by_llama_resolution() {
        let mut ext = test_engine("ext", vec![]);
        ext.kind = EngineKind::External;
        ext.args = vec!["--model".into(), "x.gguf".into()];
        ext.model_id = Some("ext-model".into());
        let cfg = Config {
            router: crate::config::RouterCfg { port: 8090, auto_swap: false, swap: Default::default(), admin_api: false, audit: Default::default(), governance: Default::default() },
            engines: vec![ext.clone()],
            scan_roots: vec![],
        };
        let state = test_state(cfg, ["ext".to_string()].into_iter().collect());
        assert!(!is_engine_usable(&state, &ext));
        assert!(compatible_engines_for_model(&state, &HashMap::new(), "ext-model", None, &HashMap::new()).is_empty());
        assert!(supported_models_for_engine(&state, &HashMap::new(), "ext", &HashMap::new()).is_empty());
    }

    #[test]
    fn list_models_emits_only_ready_external() {
        let mut ext = test_engine("ext", vec![]);
        ext.kind = EngineKind::External;
        ext.model_id = Some("ext-model".into());
        let mut starting = test_engine("starting", vec![]);
        starting.kind = EngineKind::External;
        starting.model_id = Some("starting-model".into());
        let mut stopping = test_engine("stopping", vec![]);
        stopping.kind = EngineKind::External;
        stopping.model_id = Some("stopping-model".into());
        let mut stopped = test_engine("stopped", vec![]);
        stopped.kind = EngineKind::External;
        stopped.model_id = Some("stopped-model".into());
        let cfg = Config {
            router: crate::config::RouterCfg { port: 8090, auto_swap: false, swap: Default::default(), admin_api: false, audit: Default::default(), governance: Default::default() },
            engines: vec![ext, starting, stopping, stopped],
            scan_roots: vec![],
        };
        let state = test_state(cfg, HashSet::new());
        *crate::locks::lock_recover(&state.external_state) = [
            ("ext".to_string(), ExternalStatus::Ready),
            ("starting".to_string(), ExternalStatus::Starting),
            ("stopping".to_string(), ExternalStatus::Stopping),
        ].into_iter().collect();
        let data = list_models_value(&state)["data"].as_array().unwrap().clone();
        let ids: Vec<&str> = data.iter().filter_map(|v| v["id"].as_str()).collect();
        assert_eq!(ids, vec!["ext-model"]);
        assert_eq!(data[0]["owned_by"], "ext");
        assert_eq!(data[0]["object"], "model");
    }

    #[tokio::test]
    async fn external_router_lifecycle_chat_and_passthrough() {
        #[derive(Clone, Default)]
        struct Seen {
            calls: Arc<std::sync::Mutex<Vec<(String, Option<String>, Vec<String>, Option<String>, String)>>>,
        }
        let seen = Seen::default();
        let seen_clone = seen.clone();
        let upstream = Router::new()
            .route("/health", get(|| async { StatusCode::OK }))
            .route(
                "/v1/*tail",
                any(move |req: Request| {
                    let seen = seen_clone.clone();
                    async move {
                        let path = req.uri().path().to_string();
                        let ct = req
                            .headers()
                            .get(header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let auths: Vec<String> = req
                            .headers()
                            .get_all(header::AUTHORIZATION)
                            .iter()
                            .filter_map(|v| v.to_str().ok().map(str::to_string))
                            .collect();
                        let custom = req
                            .headers()
                            .get("x-custom-client")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        let body = axum::body::to_bytes(req.into_body(), usize::MAX)
                            .await
                            .unwrap_or_default();
                        let body_s = String::from_utf8_lossy(&body).into_owned();
                        crate::locks::lock_recover(&seen.calls).push((path.clone(), ct, auths, custom, body_s));
                        Json(json!({ "ok": true, "path": path }))
                    }
                }),
            );
        let up_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up_listener.local_addr().unwrap().port();
        let up_task = tokio::spawn(async move {
            let _ = axum::serve(up_listener, upstream).await;
        });

        let ext = crate::config::EngineCfg {
            name: "ext-mock".to_string(),
            cmd: std::env::var("ComSpec").unwrap_or_else(|_| r"C:\Windows\System32\cmd.exe".into()),
            args: vec!["/C".into(), "set".into(), "/p".into(), "x=".into()],
            port: up_port,
            enabled: true,
            kind: EngineKind::External,
            ready_path: Some("/health".into()),
            ready_timeout_s: Some(5),
            stop_timeout_s: Some(1),
            api_key: Some("secret-ext-key".into()),
            model_id: Some("ext-chat".into()),
            icon: None,
            ..Default::default()
        };
        let cfg = Config {
            router: crate::config::RouterCfg {
                port: 0,
                auto_swap: true,
                swap: Default::default(),
                admin_api: false,
                audit: Default::default(),
                governance: Default::default(),
            },
            engines: vec![ext],
            scan_roots: vec![],
        };
        let state = Arc::new(test_state(cfg, HashSet::new()));

        start_external(&state, "ext-mock").await.expect("start_external");
        assert_eq!(
            crate::locks::lock_recover(&state.external_state).get("ext-mock").copied(),
            Some(ExternalStatus::Ready)
        );

        let router_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let router_port = router_listener.local_addr().unwrap().port();
        let app = router(Arc::clone(&state));
        let router_task = tokio::spawn(async move {
            let _ = axum::serve(router_listener, app).await;
        });

        let client = reqwest::Client::new();
        let chat_resp = client
            .post(format!("http://127.0.0.1:{router_port}/v1/chat/completions"))
            .header("x-custom-client", "reina-check")
            .header(header::AUTHORIZATION, "Bearer old-client-token")
            .json(&json!({ "model": "ext-chat", "messages": [{"role": "user", "content": "hi"}] }))
            .send()
            .await
            .unwrap();
        assert_eq!(chat_resp.status(), StatusCode::OK);
        let chat_json: Value = chat_resp.json().await.unwrap();
        assert_eq!(chat_json["path"], "/v1/chat/completions");

        let comp_resp = client
            .post(format!("http://127.0.0.1:{router_port}/v1/completions"))
            .json(&json!({ "prompt": "hello" }))
            .send()
            .await
            .unwrap();
        assert_eq!(comp_resp.status(), StatusCode::OK);
        let comp_json: Value = comp_resp.json().await.unwrap();
        assert_eq!(comp_json["path"], "/v1/completions");

        let recorded = crate::locks::lock_recover(&seen.calls).clone();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0].0, "/v1/chat/completions");
        assert_eq!(recorded[0].1.as_deref(), Some("application/json"));
        assert_eq!(recorded[0].2, vec!["Bearer secret-ext-key"]);
        assert_eq!(recorded[0].3.as_deref(), Some("reina-check"));
        assert!(recorded[0].4.contains("\"ext-chat\""));
        assert_eq!(recorded[1].0, "/v1/completions");
        assert_eq!(recorded[1].1.as_deref(), Some("application/json"));
        assert_eq!(recorded[1].2, vec!["Bearer secret-ext-key"]);

        stop_external(&state, "ext-mock").await;
        assert!(!state.mgr.is_running("ext-mock").await);
        assert!(!crate::locks::lock_recover(&state.external_state).contains_key("ext-mock"));

        router_task.abort();
        up_task.abort();
    }

    #[tokio::test]
    async fn try_acquire_flight_cas_limit_returns_429_and_releases_on_drop() {
        let cfg = Config {
            router: crate::config::RouterCfg { port: 8090, auto_swap: false, swap: Default::default(), admin_api: false, audit: Default::default(), governance: crate::config::GovernanceCfg { max_in_flight: 1, idle_stop_s: 0 } },
            engines: vec![],
            scan_roots: vec![],
        };
        let state = Arc::new(test_state(cfg, HashSet::new()));
        let g1 = try_acquire_flight(&state).expect("first acquire must succeed");
        assert_eq!(state.in_flight.load(Ordering::SeqCst), 1);
        let err = match try_acquire_flight(&state) {
            Ok(_) => panic!("second acquire must 429"),
            Err(r) => r,
        };
        assert_eq!(err.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(err.headers().get("Retry-After").and_then(|v| v.to_str().ok()), Some("1"));
        drop(g1);
        assert_eq!(state.in_flight.load(Ordering::SeqCst), 0);
        let g2 = try_acquire_flight(&state).expect("acquire after drop must succeed");
        drop(g2);
    }

    #[test]
    fn extract_audit_timings_parses_prompt_predicted_ms_and_n() {
        let raw = br#"{"choices":[],"timings":{"cache_n":0,"prompt_n":158,"prompt_ms":138.567,"prompt_per_second":1140.24,"predicted_n":4,"predicted_ms":43.21,"predicted_per_second":92.16}}"#;
        let (prompt_ms, predicted_ms, predicted_n) = extract_audit_timings(raw).expect("audit timings expected");
        assert!((prompt_ms.unwrap() - 138.567).abs() < 0.001);
        assert!((predicted_ms.unwrap() - 43.21).abs() < 0.001);
        assert_eq!(predicted_n, Some(4));
        assert!(extract_audit_timings(br#"{"choices":[]}"#).is_none());
    }

    #[tokio::test]
    async fn idle_stop_watcher_does_not_stop_while_in_flight() {
        let state = Arc::new(test_state(
            Config {
                router: crate::config::RouterCfg { port: 8090, auto_swap: false, swap: Default::default(), admin_api: false, audit: Default::default(), governance: crate::config::GovernanceCfg { max_in_flight: 0, idle_stop_s: 1 } },
                engines: vec![],
                scan_roots: vec![],
            },
            HashSet::new(),
        ));
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        let _watcher = run_idle_stop_watcher(Arc::clone(&state), shutdown_rx);
        let held = FlightGuard::acquire(Arc::clone(&state));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(state.in_flight.load(Ordering::SeqCst), 1);
        drop(held);
        let _ = shutdown_tx.send(true);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(state.in_flight.load(Ordering::SeqCst), 0);
    }
}
