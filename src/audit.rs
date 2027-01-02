use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const AUDIT_RING_CAP: usize = 200;
pub const AUDIT_CHANNEL_CAP: usize = 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub ts_utc: String,
    pub req_id: String,
    pub method: String,
    pub path: String,
    pub engine: String,
    pub engine_kind: String,
    pub model: String,
    pub stream: bool,
    pub status: u16,
    pub prompt_n: Option<u32>,
    pub cache_n: Option<u32>,
    pub completion_tokens: Option<u32>,
    pub prompt_ms: Option<f64>,
    pub predicted_ms: Option<f64>,
    pub wall_ms: u64,
    pub error: Option<String>,
}

static REQ_COUNTER: AtomicU64 = AtomicU64::new(1);

pub fn next_req_id() -> String {
    let id = REQ_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:08x}", id)
}

pub fn utc_now_rfc3339() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();

    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
    let z = (total_secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = if m <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year, m, d, hour, minute, second, millis
    )
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

fn write_event_with_limit(path: &Path, ev: &AuditEvent, max_bytes: u64) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    if max_bytes > 0 {
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.len() >= max_bytes {
                let backup = rotated_path(path);
                let _ = std::fs::remove_file(&backup);
                std::fs::rename(path, &backup)?;
            }
        }
    }

    let mut line = serde_json::to_string(ev)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push('\n');

    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(line.as_bytes())
}

pub fn spawn_audit_writer(
    path: PathBuf,
    rotate_mb: u64,
) -> (
    tokio::sync::mpsc::Sender<AuditEvent>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AuditEvent>(AUDIT_CHANNEL_CAP);
    let max_bytes = rotate_mb.saturating_mul(1024 * 1024);

    let handle = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if let Err(err) = write_event_with_limit(&path, &ev, max_bytes) {
                eprintln!("audit writer error ({}): {}", path.display(), err);
            }
        }
    });

    (tx, handle)
}

pub fn record_audit(state: &crate::router::AppState, event: AuditEvent) {
    {
        let mut ring = crate::locks::lock_recover(&state.audit_ring);
        while ring.len() >= AUDIT_RING_CAP {
            ring.pop_front();
        }
        ring.push_back(event.clone());
    }
    if let Some(tx) = &state.audit_tx {
        if tx.try_send(event).is_err() {
            state.audit_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event() -> AuditEvent {
        AuditEvent {
            ts_utc: utc_now_rfc3339(),
            req_id: next_req_id(),
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            engine: "llama-official".to_string(),
            engine_kind: "llama".to_string(),
            model: "test-model".to_string(),
            stream: true,
            status: 200,
            prompt_n: Some(12),
            cache_n: Some(34),
            completion_tokens: Some(56),
            prompt_ms: Some(10.5),
            predicted_ms: Some(25.25),
            wall_ms: 40,
            error: None,
        }
    }

    #[test]
    fn utc_now_rfc3339_matches_expected_format() {
        let ts = utc_now_rfc3339();
        let b = ts.as_bytes();
        assert_eq!(b.len(), 24, "unexpected timestamp: {ts}");
        assert_eq!(b[4], b'-');
        assert_eq!(b[7], b'-');
        assert_eq!(b[10], b'T');
        assert_eq!(b[13], b':');
        assert_eq!(b[16], b':');
        assert_eq!(b[19], b'.');
        assert_eq!(b[23], b'Z');
    }

    #[test]
    fn next_req_id_is_unique_and_hex() {
        let a = next_req_id();
        let b = next_req_id();
        assert_ne!(a, b);
        assert!(a.len() >= 8 && a.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(b.len() >= 8 && b.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn audit_event_json_omits_sensitive_keys() {
        let val = serde_json::to_value(sample_event()).expect("serialize AuditEvent");
        let obj = val.as_object().expect("AuditEvent must serialize to object");
        for forbidden in ["prompt", "content", "messages", "authorization"] {
            assert!(!obj.contains_key(forbidden), "unexpected key: {forbidden}");
        }
    }

    #[test]
    fn write_event_with_limit_rotates_to_dot_1() {
        let dir = std::env::temp_dir().join(format!("rust_serve_audit_test_{}", next_req_id()));
        let path = dir.join("audit.jsonl");
        let backup = rotated_path(&path);
        let ev = sample_event();

        write_event_with_limit(&path, &ev, 1024 * 1024).expect("first write");
        assert!(path.exists());
        assert!(!backup.exists());

        write_event_with_limit(&path, &ev, 1).expect("rotating write");
        assert!(path.exists());
        assert!(backup.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn try_send_full_channel_reports_drop() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<AuditEvent>(1);
        let ev1 = sample_event();
        let ev2 = sample_event();
        assert!(tx.try_send(ev1).is_ok());
        assert!(tx.try_send(ev2).is_err());
    }
}
