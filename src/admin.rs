//! Loopback-only admin API (`/admin/*`), mounted by `router::router()`
//! only when `state.admin_enabled == true`.
//!
//! Zero new crates: axum, serde, serde_json, tokio, std only.

use crate::audit::AuditEvent;
use crate::locks::lock_recover;
use crate::router::{admin_start_engine, admin_stop_engine, Shared};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::time::Instant;

/// Admin routes, merged into the main router when enabled.
pub fn admin_routes() -> Router<Shared> {
    Router::new()
        .route("/admin/status", get(status))
        .route("/admin/engines", get(engines))
        .route("/admin/engines/:name/start", post(start_engine))
        .route("/admin/engines/:name/stop", post(stop_engine))
        .route("/admin/stop-all", post(stop_all))
        .route("/admin/audit/tail", get(audit_tail))
}

async fn status(State(state): State<Shared>) -> Json<serde_json::Value> {
    let (vram_used_mib, vram_total_mib) = match *lock_recover(&state.vram) {
        Some((used_gib, total_gib)) => (Some(used_gib * 1024.0), Some(total_gib * 1024.0)),
        None => (None, None),
    };
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "headless": state.headless,
        "uptime_s": state.started_at.elapsed().as_secs(),
        "port": state.cfg.router.port,
        "in_flight": state.in_flight.load(Ordering::SeqCst),
        "draining": state.draining.load(Ordering::SeqCst),
        "active_model": lock_recover(&state.active_model).clone(),
        "max_in_flight": state.cfg.router.governance.max_in_flight,
        "idle_stop_s": state.cfg.router.governance.idle_stop_s,
        "idle_elapsed_s": lock_recover(&state.last_activity).elapsed().as_secs(),
        "audit_enabled": state.cfg.router.audit.enabled,
        "audit_dropped": state.audit_dropped.load(Ordering::SeqCst),
        "vram_used_mib": vram_used_mib,
        "vram_total_mib": vram_total_mib,
    }))
}

async fn engines(State(state): State<Shared>) -> Json<serde_json::Value> {
    let active = lock_recover(&state.active_model).clone();
    let mut list = Vec::new();
    for e in &state.cfg.engines {
        let active_model = active
            .as_ref()
            .and_then(|(model, eng)| (eng == &e.name).then(|| model.as_str()));
        list.push(json!({
            "name": e.name,
            "kind": match e.kind {
                crate::config::EngineKind::Llama => "llama",
                crate::config::EngineKind::External => "external",
            },
            "enabled": crate::router::effective_enabled(&state, e),
            "port": e.port,
            "running": state.mgr.is_running(&e.name).await,
            "active_model": active_model,
        }));
    }
    Json(json!(list))
}

#[derive(Deserialize)]
struct StartBody {
    #[serde(default)]
    model: Option<String>,
}

async fn start_engine(
    State(state): State<Shared>,
    Path(name): Path<String>,
    body: Option<Json<StartBody>>,
) -> Response {
    let model = body.and_then(|Json(b)| b.model);
    match admin_start_engine(&state, &name, model).await {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err((status, msg)) => (status, Json(json!({ "error": msg }))).into_response(),
    }
}

async fn stop_engine(State(state): State<Shared>, Path(name): Path<String>) -> Response {
    match admin_stop_engine(&state, &name).await {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err((status, msg)) => (status, Json(json!({ "error": msg }))).into_response(),
    }
}

async fn stop_all(State(state): State<Shared>) -> Json<serde_json::Value> {
    match crate::router::admin_stop_all(&state).await {
        Ok(v) => Json(v),
        Err((_, msg)) => Json(json!({ "ok": false, "error": msg })),
    }
}

#[derive(Deserialize)]
struct TailQuery {
    #[serde(default = "default_tail_n")]
    n: usize,
}
fn default_tail_n() -> usize {
    50
}

async fn audit_tail(State(state): State<Shared>, Query(q): Query<TailQuery>) -> Json<serde_json::Value> {
    let n = q.n.clamp(1, crate::audit::AUDIT_RING_CAP);
    let ring = lock_recover(&state.audit_ring);
    let events: Vec<&AuditEvent> = ring.iter().skip(ring.len().saturating_sub(n)).collect();
    Json(json!({
        "count": events.len(),
        "dropped": state.audit_dropped.load(Ordering::SeqCst),
        "events": events,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, EngineCfg, RouterCfg};
    use crate::router::AppState;
    use std::collections::{HashMap, HashSet, VecDeque};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
    use std::sync::{Arc, Mutex, RwLock};

    fn test_engine(name: &str) -> EngineCfg {
        EngineCfg {
            name: name.to_string(),
            cmd: "dummy.exe".to_string(),
            args: vec![],
            port: 19999,
            enabled: true,
            models: vec![],
            ..Default::default()
        }
    }

    fn test_state(admin_enabled: bool) -> Arc<AppState> {
        Arc::new(AppState {
            cfg: Config {
                router: RouterCfg {
                    port: 8090,
                    auto_swap: false,
                    swap: Default::default(),
                    admin_api: admin_enabled,
                    audit: Default::default(),
                    governance: Default::default(),
                },
                engines: vec![test_engine("llama-official")],
                scan_roots: vec![],
            },
            mgr: crate::engine::Manager::default(),
            routable: RwLock::new(["llama-official".to_string()].into_iter().collect()),
            cmd_override: RwLock::new(HashMap::new()),
            enabled_override: RwLock::new(HashMap::new()),
            probe_cache: Mutex::new(crate::probe::ProbeCache::new()),
            swap_lock: tokio::sync::Mutex::new(()),
            in_flight: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
            updates: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            updating: Arc::new(tokio::sync::Mutex::new(HashSet::new())),
            cfg_path: std::path::PathBuf::from("engines.toml"),
            cudart_roots: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            versions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            registered_models: RwLock::new(HashMap::new()),
            custom_args: RwLock::new(crate::custom_args::CustomArgs::default()),
            active_model: Mutex::new(None),
            preferred: Default::default(),
            last_served: Default::default(),
            http: crate::router::http_client(),
            tps_hist: Default::default(),
            tps_last_meta: Default::default(),
            tps_live: Default::default(),
            external_state: Default::default(),
            // v0.4.0 admin / audit fields
            audit_tx: None,
            audit_dropped: AtomicU64::new(0),
            audit_ring: Mutex::new(VecDeque::new()),
            last_activity: Mutex::new(Instant::now()),
            started_at: Instant::now(),
            headless: false,
            admin_enabled,
            vram: Arc::new(Mutex::new(None)),
        })
    }

    fn test_event(req_id: &str) -> AuditEvent {
        AuditEvent {
            ts_utc: "2027-01-02T00:00:00Z".to_string(),
            req_id: req_id.to_string(),
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            engine: "llama-official".to_string(),
            engine_kind: "llama".to_string(),
            model: "test-model".to_string(),
            stream: false,
            status: 200,
            prompt_n: Some(10),
            cache_n: Some(0),
            completion_tokens: Some(5),
            prompt_ms: Some(1.0),
            predicted_ms: Some(10.0),
            wall_ms: 11,
            error: None,
        }
    }

    #[tokio::test]
    async fn status_returns_200_with_expected_fields() {
        let resp = status(State(test_state(true))).await;
        assert_eq!(resp.0["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(resp.0["port"], 8090);
        assert_eq!(resp.0["headless"], false);
        assert_eq!(resp.0["in_flight"], 0);
        assert!(resp.0.get("uptime_s").is_some());
        assert!(resp.0.get("audit_dropped").is_some());
        assert!(resp.0.get("vram_used_mib").is_some());
    }

    #[tokio::test]
    async fn engines_returns_configured_list() {
        let resp = engines(State(test_state(true))).await;
        let arr = resp.0.as_array().expect("engines is an array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"], "llama-official");
        assert_eq!(arr[0]["kind"], "llama");
        assert_eq!(arr[0]["running"], false);
    }

    #[tokio::test]
    async fn engines_scopes_active_model_and_uses_effective_enabled() {
        let mut state_inner = Arc::try_unwrap(test_state(true)).ok().unwrap();
        let mut second = test_engine("llama-prismml");
        second.port = 20000;
        state_inner.cfg.engines.push(second);
        let state = Arc::new(state_inner);
        *lock_recover(&state.active_model) =
            Some(("qwen-3".to_string(), "llama-official".to_string()));
        crate::locks::write_recover(&state.enabled_override)
            .insert("llama-prismml".to_string(), false);

        let resp = engines(State(state)).await;
        let arr = resp.0.as_array().expect("engines is an array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["name"], "llama-official");
        assert_eq!(arr[0]["enabled"], true);
        assert_eq!(arr[0]["active_model"], "qwen-3");
        assert_eq!(arr[1]["name"], "llama-prismml");
        assert_eq!(arr[1]["enabled"], false);
        assert!(arr[1]["active_model"].is_null());
    }

    #[tokio::test]
    async fn audit_tail_returns_newest_n_chronologically() {
        let state = test_state(true);
        {
            let mut ring = lock_recover(&state.audit_ring);
            ring.push_back(test_event("00000001"));
            ring.push_back(test_event("00000002"));
            ring.push_back(test_event("00000003"));
        }
        state.audit_dropped.store(7, Ordering::SeqCst);
        let resp = audit_tail(State(state), Query(TailQuery { n: 2 })).await;
        assert_eq!(resp.0["count"], 2);
        assert_eq!(resp.0["dropped"], 7);
        assert_eq!(resp.0["events"][0]["req_id"], "00000002");
        assert_eq!(resp.0["events"][1]["req_id"], "00000003");
    }

    #[tokio::test]
    async fn stop_all_returns_ok() {
        let resp = stop_all(State(test_state(true))).await;
        assert_eq!(resp.0["ok"], true);
    }

    #[tokio::test]
    async fn start_nonexistent_engine_returns_404() {
        let resp = start_engine(State(test_state(true)), Path("nonexistent".to_string()), None).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn admin_routes_missing_when_disabled() {
        let app = crate::router::router(test_state(false));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let resp = reqwest::get(format!("http://{addr}/admin/status")).await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
        server.abort();
    }
}