use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

fn default_true() -> bool { true }
fn default_audit_path() -> String { "logs/audit.jsonl".to_string() }
fn default_rotate_mb() -> u64 { 50 }

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AuditCfg {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_audit_path")]
    pub path: String,
    #[serde(default = "default_rotate_mb")]
    pub rotate_mb: u64,
    #[serde(default = "default_true")]
    pub redact_prompts: bool,
}

impl Default for AuditCfg {
    fn default() -> Self {
        Self {
            enabled: false,
            path: default_audit_path(),
            rotate_mb: default_rotate_mb(),
            redact_prompts: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct GovernanceCfg {
    #[serde(default)]
    pub max_in_flight: usize,
    #[serde(default)]
    pub idle_stop_s: u64,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct SwapCfg {
    #[serde(default = "d30")]
    pub drain_timeout_s: u64,
    #[serde(default = "d150")]
    pub swap_timeout_s: u64,
}
fn d30() -> u64 { 30 }
fn d150() -> u64 { 150 }
impl Default for SwapCfg {
    fn default() -> Self {
        Self { drain_timeout_s: 30, swap_timeout_s: 150 }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct RouterCfg {
    pub port: u16,
    #[serde(default)]
    pub auto_swap: bool,
    #[serde(default)]
    pub swap: SwapCfg,
    #[serde(default)]
    pub admin_api: bool,
    #[serde(default)]
    pub audit: AuditCfg,
    #[serde(default)]
    pub governance: GovernanceCfg,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct ModelCfg {
    pub id: String,
    #[serde(default)]
    pub size_gib: f64,
    /// Path file/folder model di disk (untuk tombol folder); None = fallback --model engine
    #[serde(default)]
    pub path: Option<String>,
    /// True = tampil di UI tapi TIDAK routable (engine belum bisa serve model ini;
    /// request akan diam-diam serve model lain -> jangan di catalog router)
    #[serde(default)]
    pub non_routable: bool,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct HardwareGate {
    pub min_compute_cap: f64,
}

#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    #[default]
    Llama,
    External,
}

#[derive(Deserialize, Clone, Debug, Default)]
#[serde(deny_unknown_fields)]
pub struct EngineCfg {
    pub name: String,
    pub cmd: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub port: u16,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub models: Vec<ModelCfg>,
    #[serde(default)]
    pub hardware_gate: Option<HardwareGate>,
    /// Env var tambahan buat spawn (mis. LLAMA_MTP_PREFILL_LEAN).
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// File log stdout/stderr engine. None = null (gak ke-capture).
    #[serde(default)]
    pub log: Option<String>,
    /// cwd buat spawn engine. None = cwd parent.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Repo GitHub (owner/repo) buat check update. None = gak di-check.
    #[serde(default)]
    pub repo: Option<String>,
    /// Versi terpasang sekarang; dibandingin dgn release latest.
    #[serde(default)]
    pub version: Option<String>,
    /// Command update per engine (dijalanin klo Update diklik). None = fallback buka release page.
    #[serde(default)]
    pub update_cmd: Option<String>,
    /// Root folder CUDA runtime DLLs (cudart/cublas/gemm) — source pas update llama.cpp.
    #[serde(default)]
    pub cudart_root: Option<String>,
    /// Engine kind: llama (default) or external.
    #[serde(default)]
    pub kind: EngineKind,
    /// Run external engine with console semantics (skip stdin-EOF graceful stop).
    #[serde(default)]
    pub console: bool,
    /// Readiness probe path for external engines (defaults to "/health").
    #[serde(default)]
    pub ready_path: Option<String>,
    /// Readiness probe timeout in seconds.
    #[serde(default)]
    pub ready_timeout_s: Option<u64>,
    /// Graceful stop timeout in seconds (defaults to 15).
    #[serde(default)]
    pub stop_timeout_s: Option<u64>,
    /// Optional Bearer API key for external engine readiness/proxy requests.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Optional model ID advertised for external engines.
    #[serde(default)]
    pub model_id: Option<String>,
    /// Ikon kustom per engine (key di assets/icons, mis. "maya"). None = fallback nama/kind.
    #[serde(default)]
    pub icon: Option<String>,
}

impl EngineCfg {
    pub fn effective_ready_path(&self) -> &str {
        self.ready_path.as_deref().unwrap_or("/health")
    }

    pub fn effective_stop_timeout_s(&self) -> u64 {
        self.stop_timeout_s.unwrap_or(15)
    }

    pub fn effective_ready_timeout_s(&self, fallback: u64) -> u64 {
        self.ready_timeout_s.unwrap_or(fallback)
    }
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub router: RouterCfg,
    pub engines: Vec<EngineCfg>,
    /// Root folder buat tombol Scan di Models view (di luar catalog)
    #[serde(default)]
    pub scan_roots: Vec<String>,
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let s = std::fs::read_to_string(path)?;
        let mut cfg: Self = toml::from_str(&s)?;
        cfg.finalize_and_validate()?;
        Ok(cfg)
    }

    fn finalize_and_validate(&mut self) -> anyhow::Result<()> {
        if self.router.audit.enabled && self.router.audit.rotate_mb == 0 {
            anyhow::bail!("router.audit.rotate_mb must be > 0 when audit is enabled");
        }
        if !self.router.audit.redact_prompts {
            anyhow::bail!("router.audit.redact_prompts must remain true");
        }
        if self.router.governance.idle_stop_s > 0 && self.router.governance.idle_stop_s < 30 {
            anyhow::bail!("router.governance.idle_stop_s must be 0 (disabled) or >= 30");
        }
        for e in &mut self.engines {
            if e.kind == EngineKind::External && e.ready_path.is_none() {
                e.ready_path = Some("/health".to_string());
            }
        }
        self.validate_ports()?;
        let mut seen_models: HashMap<&str, &str> = HashMap::new();
        for e in &self.engines {
            if e.ready_timeout_s == Some(0) {
                anyhow::bail!("engine '{}' ready_timeout_s must be > 0", e.name);
            }
            if e.stop_timeout_s == Some(0) {
                anyhow::bail!("engine '{}' stop_timeout_s must be > 0", e.name);
            }
            if !e.enabled {
                continue;
            }
            if let Some(mid) = e.model_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(prev) = seen_models.insert(mid, &e.name) {
                    anyhow::bail!(
                        "enabled engines '{}' and '{}' share model_id '{}'",
                        prev,
                        e.name,
                        mid
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) fn validate_ports(&self) -> anyhow::Result<()> {
        let mut seen: HashMap<u16, &str> = HashMap::new();
        for e in &self.engines {
            if !e.enabled {
                continue;
            }
            if e.port == self.router.port {
                anyhow::bail!(
                    "engine '{}' uses port {} which conflicts with router.port",
                    e.name,
                    e.port
                );
            }
            if let Some(prev) = seen.insert(e.port, &e.name) {
                anyhow::bail!(
                    "enabled engines '{}' and '{}' share port {}",
                    prev,
                    e.name,
                    e.port
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_and_validate(raw: &str) -> anyhow::Result<Config> {
        let mut cfg: Config = toml::from_str(raw)?;
        cfg.finalize_and_validate()?;
        Ok(cfg)
    }

    #[test]
    fn denies_unknown_fields() {
        let raw = r#"
[router]
port = 8090
[router.swap]
drain_timeout_s = 30
idle_grace_s = 10
engines = []
"#;
        assert!(parse_and_validate(raw).is_err());
    }

    #[test]
    fn rejects_duplicate_enabled_port() {
        let raw = r#"
[router]
port = 8090
[[engines]]
name = "a"
cmd = "a.exe"
port = 9000
enabled = true
[[engines]]
name = "b"
cmd = "b.exe"
port = 9000
enabled = true
"#;
        let err = parse_and_validate(raw).unwrap_err().to_string();
        assert!(err.contains("a") && err.contains("b") && err.contains("9000"));
    }

    #[test]
    fn rejects_enabled_engine_on_router_port() {
        let raw = r#"
[router]
port = 8090
[[engines]]
name = "clash"
cmd = "c.exe"
port = 8090
enabled = true
"#;
        let err = parse_and_validate(raw).unwrap_err().to_string();
        assert!(err.contains("clash") && err.contains("8090"));
    }

    #[test]
    fn allows_disabled_engine_with_duplicate_port() {
        let raw = r#"
[router]
port = 8090
[[engines]]
name = "active"
cmd = "a.exe"
port = 9000
enabled = true
[[engines]]
name = "disabled"
cmd = "b.exe"
port = 9000
enabled = false
[[engines]]
name = "disabled_router_port"
cmd = "c.exe"
port = 8090
enabled = false
"#;
        assert!(parse_and_validate(raw).is_ok());
    }

    #[test]
    fn loads_repo_engines_toml() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("engines.toml");
        let cfg = Config::load(&path).expect("repo engines.toml must parse with deny_unknown_fields and valid ports");
        assert!(!cfg.engines.is_empty());
    }

    #[test]
    fn parses_external_engine_defaults() {
        let raw = r#"
[router]
port = 8090
[[engines]]
name = "ext"
kind = "external"
cmd = "python.exe"
port = 5000
enabled = true
"#;
        let cfg = parse_and_validate(raw).expect("external engine config should parse");
        let e = &cfg.engines[0];
        assert_eq!(e.kind, EngineKind::External);
        assert_eq!(e.ready_path.as_deref(), Some("/health"));
        assert_eq!(e.effective_ready_path(), "/health");
        assert_eq!(e.effective_stop_timeout_s(), 15);
        assert_eq!(e.effective_ready_timeout_s(90), 90);
        assert!(!e.console);
        assert!(e.hardware_gate.is_none());
        assert!(e.log.is_none());
    }

    #[test]
    fn rejects_duplicate_model_id_across_enabled_engines() {
        let raw = r#"
[router]
port = 8090
[[engines]]
name = "a"
kind = "external"
cmd = "a.exe"
port = 5000
enabled = true
model_id = "shared-model"
[[engines]]
name = "b"
kind = "external"
cmd = "b.exe"
port = 5001
enabled = true
model_id = "shared-model"
"#;
        let err = parse_and_validate(raw).unwrap_err().to_string();
        assert!(err.contains("shared-model"), "unexpected err: {err}");
    }

    #[test]
    fn rejects_zero_timeouts() {
        let raw_ready = r#"
[router]
port = 8090
[[engines]]
name = "a"
cmd = "a.exe"
port = 5000
ready_timeout_s = 0
"#;
        let err = parse_and_validate(raw_ready).unwrap_err().to_string();
        assert!(err.contains("ready_timeout_s"), "unexpected err: {err}");

        let raw_stop = r#"
[router]
port = 8090
[[engines]]
name = "a"
cmd = "a.exe"
port = 5000
stop_timeout_s = 0
"#;
        let err = parse_and_validate(raw_stop).unwrap_err().to_string();
        assert!(err.contains("stop_timeout_s"), "unexpected err: {err}");
    }

    #[test]
    fn defaults_missing_kind_to_llama() {
        let raw = r#"
[router]
port = 8090
[[engines]]
name = "legacy"
cmd = "llama.exe"
port = 9931
enabled = true
"#;
        let cfg = parse_and_validate(raw).expect("legacy config should parse");
        assert_eq!(cfg.engines[0].kind, EngineKind::Llama);
        assert!(cfg.engines[0].ready_path.is_none());
    }

    #[test]
    fn backward_compat_defaults_for_v040_router_fields() {
        let raw = r#"
engines = []
[router]
port = 8090
"#;
        let cfg = parse_and_validate(raw).expect("config without v0.4.0 fields must parse");
        assert!(!cfg.router.admin_api);
        assert!(!cfg.router.audit.enabled);
        assert_eq!(cfg.router.audit.path, "logs/audit.jsonl");
        assert_eq!(cfg.router.audit.rotate_mb, 50);
        assert!(cfg.router.audit.redact_prompts);
        assert_eq!(cfg.router.governance.max_in_flight, 0);
        assert_eq!(cfg.router.governance.idle_stop_s, 0);
    }

    #[test]
    fn denies_unknown_fields_in_audit_and_governance() {
        let bad_audit = r#"
engines = []
[router]
port = 8090
[router.audit]
enabled = true
bogus = 1
"#;
        assert!(parse_and_validate(bad_audit).is_err());

        let bad_gov = r#"
engines = []
[router]
port = 8090
[router.governance]
max_in_flight = 4
bogus = 1
"#;
        assert!(parse_and_validate(bad_gov).is_err());
    }

    #[test]
    fn validates_audit_and_governance_constraints() {
        let zero_rotate = r#"
engines = []
[router]
port = 8090
[router.audit]
enabled = true
rotate_mb = 0
"#;
        let err = parse_and_validate(zero_rotate).unwrap_err().to_string();
        assert!(err.contains("rotate_mb"), "unexpected err: {err}");

        let no_redact = r#"
engines = []
[router]
port = 8090
[router.audit]
redact_prompts = false
"#;
        let err = parse_and_validate(no_redact).unwrap_err().to_string();
        assert!(err.contains("redact_prompts"), "unexpected err: {err}");

        let short_idle = r#"
engines = []
[router]
port = 8090
[router.governance]
idle_stop_s = 10
"#;
        let err = parse_and_validate(short_idle).unwrap_err().to_string();
        assert!(err.contains("idle_stop_s"), "unexpected err: {err}");

        let ok_zero = r#"
engines = []
[router]
port = 8090
[router.governance]
idle_stop_s = 0
"#;
        assert!(parse_and_validate(ok_zero).is_ok());

        let ok_thirty = r#"
engines = []
[router]
port = 8090
[router.governance]
idle_stop_s = 30
"#;
        assert!(parse_and_validate(ok_thirty).is_ok());
    }
}
