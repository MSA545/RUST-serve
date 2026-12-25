use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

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

#[derive(Deserialize, Clone, Debug)]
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
    pub hardware_gate: Option<HardwareGate>,
    /// Env var tambahan buat spawn (mis. LLAMA_MTP_PREFILL_LEAN).
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// File log stdout/stderr engine. None = null (gak ke-capture).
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
        let cfg: Self = toml::from_str(&s)?;
        cfg.validate_ports()?;
        Ok(cfg)
    }

    fn validate_ports(&self) -> anyhow::Result<()> {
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
        let cfg: Config = toml::from_str(raw)?;
        cfg.validate_ports()?;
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
}
