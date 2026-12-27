//! Startup local llama.cpp discovery.
//!
//! Scans candidate roots (engine cmd grandparent + exe dir + exe dir parent) for
//! llama.cpp distribution folders matching the engine's anchored name pattern,
//! probes the binaries, and adopts a newer (or placeholder-rescuing) build.
//! Discovery is silent/log-only: state changes happen only via `engines.toml`
//! persistence and the returned `DiscoveryResult`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::config::{Config, EngineCfg};

pub struct DiscoveryResult {
    pub adopted_cmds: HashMap<String, String>,
    pub probed_versions: HashMap<String, String>,
    pub probe_cache: crate::probe::ProbeCache,
}

/// Canonical, ASCII-lowercased key for a directory. Falls back to the lexical
/// path when the directory cannot be canonicalized (e.g. missing path).
fn dir_key(p: &Path) -> String {
    let canon = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canon.to_string_lossy().to_ascii_lowercase()
}

fn cmd_grandparent(cmd: &str) -> Option<&Path> {
    let gp = Path::new(cmd).parent()?.parent()?;
    // Shallow-cmd guard: never scan a filesystem root (e.g. `C:\llama\llama.exe`).
    gp.parent().map(|_| gp)
}

/// Strip Windows verbatim prefix (`\\?\` / `\\?\UNC\`) so persisted paths stay normal.
fn strip_verbatim(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p
    }
}

fn push_candidate_root(out: &mut Vec<PathBuf>, seen: &mut HashSet<String>, p: &Path) {
    if p.parent().is_none() {
        return;
    }
    let Ok(canon) = std::fs::canonicalize(p) else {
        return;
    };
    if canon.parent().is_none() {
        return;
    }
    let key = canon.to_string_lossy().to_ascii_lowercase();
    if seen.insert(key) {
        out.push(strip_verbatim(canon));
    }
}

fn candidate_roots(cfg: &Config, exe_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for e in &cfg.engines {
        if e.kind != crate::config::EngineKind::Llama { continue; }
        if e.cmd.trim().is_empty() || e.cmd.contains("CHANGE-ME") {
            continue;
        }
        if let Some(gp) = cmd_grandparent(&e.cmd) {
            push_candidate_root(&mut out, &mut seen, gp);
        }
    }
    if let Some(dir) = exe_dir {
        push_candidate_root(&mut out, &mut seen, dir);
        if let Some(parent) = dir.parent() {
            push_candidate_root(&mut out, &mut seen, parent);
        }
    }
    out
}

fn folder_matches(engine_name: &str, dir_name: &str) -> bool {
    if dir_name.contains(".staging-") || dir_name.contains(".backup-") || dir_name.contains(".superseded-") {
        return false;
    }
    let lower = dir_name.to_ascii_lowercase();
    if engine_name.to_ascii_lowercase().contains("prism") {
        let Some(rest) = lower.strip_prefix("llama-prism-b") else { return false };
        let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return false;
        }
        matches!(rest.as_bytes().get(digits), None | Some(b'-'))
    } else {
        let Some(rest) = lower.strip_prefix("llama-b") else { return false };
        let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits == 0 {
            return false;
        }
        rest[digits..].starts_with("-bin-win-cuda-")
    }
}

fn engine_eligible(e: &EngineCfg) -> bool {
    e.kind == crate::config::EngineKind::Llama && (e.enabled || e.cmd.contains("CHANGE-ME"))
}

fn current_cuda_tier(e: &EngineCfg, cur_is_placeholder: bool) -> Option<(u32, u32)> {
    e.cudart_root
        .as_deref()
        .and_then(crate::update::parse_cuda_version)
        .or_else(|| {
            if cur_is_placeholder {
                None
            } else {
                crate::update::parse_cuda_version(&e.cmd)
            }
        })
}

fn tier_allows(cur_build: Option<u32>, cur_tier: Option<(u32, u32)>, cand_tier: Option<(u32, u32)>) -> bool {
    if cur_build.is_none() {
        return true;
    }
    match (cur_tier, cand_tier) {
        (Some(ct), Some(kt)) => kt >= ct,
        _ => true,
    }
}

struct BestCandidate {
    build: u32,
    tier: (u32, u32),
    exe: PathBuf,
    dir_key: String,
}

pub fn discover_engines(
    cfg: &mut Config,
    cfg_path: &Path,
    exe_dir: Option<&Path>,
) -> DiscoveryResult {
    let mut probe_cache = crate::probe::ProbeCache::new();
    let roots = candidate_roots(cfg, exe_dir);

    let mut claimed_dirs: HashMap<String, String> = HashMap::new();
    for e in &cfg.engines {
        if e.kind != crate::config::EngineKind::Llama { continue; }
        if e.cmd.trim().is_empty() || e.cmd.contains("CHANGE-ME") {
            continue;
        }
        if let Some(parent) = Path::new(&e.cmd).parent() {
            if !parent.as_os_str().is_empty() {
                claimed_dirs.insert(dir_key(parent), e.name.clone());
            }
        }
    }

    let mut adopted_cmds: HashMap<String, String> = HashMap::new();
    let mut probed_versions: HashMap<String, String> = HashMap::new();

    for e in &mut cfg.engines {
        if e.kind != crate::config::EngineKind::Llama {
            continue;
        }
        if !engine_eligible(e) {
            continue;
        }
        let exe_name = crate::probe::exe_name_for_engine(&e.name);
        let cur_is_placeholder = e.cmd.contains("CHANGE-ME") || e.cmd.trim().is_empty();
        let cur_build = if cur_is_placeholder {
            None
        } else {
            probe_cache.probe_cached(Path::new(&e.cmd))
        };
        let cur_tier = current_cuda_tier(e, cur_is_placeholder);

        let mut best: Option<BestCandidate> = None;
        for root in &roots {
            let Ok(entries) = std::fs::read_dir(root) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else { continue };
                if !folder_matches(&e.name, dir_name) {
                    continue;
                }
                let key = dir_key(&path);
                if let Some(owner) = claimed_dirs.get(&key) {
                    if owner != &e.name {
                        continue;
                    }
                }
                let candidate_exe = path.join(exe_name);
                if !candidate_exe.is_file() {
                    continue;
                }
                let Some(build) = probe_cache.probe_cached(&candidate_exe) else { continue };
                let cand_tier = crate::update::parse_cuda_version(dir_name);
                if !tier_allows(cur_build, cur_tier, cand_tier) {
                    continue;
                }
                let tier = cand_tier.unwrap_or((0, 0));
                let rank = (build, tier);
                let better = match &best {
                    Some(b) => (b.build, b.tier) < rank,
                    None => true,
                };
                if better {
                    best = Some(BestCandidate {
                        build,
                        tier,
                        exe: candidate_exe,
                        dir_key: key,
                    });
                }
            }
        }

        let adopt = match &best {
            Some(b) => cur_build.map_or(true, |cur| b.build > cur),
            None => false,
        };

        if adopt {
            let best = best.unwrap();
            let was_change_me = e.cmd.contains("CHANGE-ME");
            let new_cmd = best.exe.to_string_lossy().into_owned();
            let new_ver = crate::probe::normalize_build(best.build);
            e.cmd = new_cmd.clone();
            e.version = Some(new_ver.clone());
            let new_cwd = if e.cwd.is_some() {
                best.exe
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            if let Some(cwd) = &new_cwd {
                e.cwd = Some(cwd.clone());
            }
            if was_change_me && !e.enabled {
                e.enabled = true;
            }
            let mut fields: Vec<(&str, toml::Value)> = vec![
                ("cmd", toml::Value::String(new_cmd.clone())),
                ("version", toml::Value::String(new_ver.clone())),
            ];
            if let Some(cwd) = new_cwd {
                fields.push(("cwd", toml::Value::String(cwd)));
            }
            if was_change_me {
                fields.push(("enabled", toml::Value::Boolean(true)));
            }
            if let Err(err) = crate::toml_edit::set_toml_fields(cfg_path, &e.name, &fields) {
                eprintln!("discover: persist {} failed: {err}", e.name);
            }
            adopted_cmds.insert(e.name.clone(), new_cmd);
            probed_versions.insert(e.name.clone(), new_ver);
            // Move ownership of the adopted folder from `e` to the new dir.
            claimed_dirs.retain(|_, owner| owner != &e.name);
            claimed_dirs.insert(best.dir_key, e.name.clone());
        } else if let Some(b) = cur_build {
            let norm = crate::probe::normalize_build(b);
            probed_versions.insert(e.name.clone(), norm.clone());
            if e.version.as_deref() != Some(norm.as_str()) {
                e.version = Some(norm.clone());
                let value = toml::Value::String(norm);
                if let Err(err) = crate::toml_edit::set_toml_fields(cfg_path, &e.name, &[("version", value)]) {
                    eprintln!("discover: persist version {} failed: {err}", e.name);
                }
            }
        }
    }

    DiscoveryResult {
        adopted_cmds,
        probed_versions,
        probe_cache,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(name: &str, cmd: &str, enabled: bool) -> EngineCfg {
        EngineCfg {
            name: name.to_string(),
            cmd: cmd.to_string(),
            args: Vec::new(),
            port: 9000,
            enabled,
            models: Vec::new(),
            hardware_gate: None,
            env: HashMap::new(),
            log: None,
            cwd: None,
            repo: None,
            version: None,
            update_cmd: None,
            cudart_root: None,
            kind: crate::config::EngineKind::Llama,
            console: false,
            ready_path: None,
            ready_timeout_s: None,
            stop_timeout_s: None,
            api_key: None,
            model_id: None,
        }
    }
    #[test]
    fn folder_pattern_official() {
        assert!(folder_matches("llama-official", "llama-b13683-bin-win-cuda-13.5-x64"));
        assert!(folder_matches("llama-official", "LLAMA-B13683-BIN-WIN-CUDA-13.5-X64"));
        assert!(!folder_matches("llama-official", "llama-b-bin-win-cuda-13.5-x64"));
        assert!(!folder_matches("llama-official", "llama-b123-bin-win-cpu-x64"));
        assert!(!folder_matches("llama-official", "llama-prism-b12389-d9963a7-bin-win-cuda-13.3-x64"));
    }

    #[test]
    fn folder_pattern_prism() {
        assert!(folder_matches("llama-prismml", "llama-prism-b12389-d9963a7-bin-win-cuda-13.3-x64"));
        assert!(folder_matches("llama-prismml", "llama-prism-b12389"));
        assert!(!folder_matches("llama-prismml", "llama-prism-b-bin-win-cuda-13.3-x64"));
        assert!(!folder_matches("llama-prismml", "llama-prism-b12389x"));
        assert!(!folder_matches("llama-prismml", "llama-b13683-bin-win-cuda-13.5-x64"));
    }

    #[test]
    fn folder_pattern_rejects_artefacts() {
        assert!(!folder_matches("llama-official", "llama-b13683-bin-win-cuda-13.5-x64.staging-123"));
        assert!(!folder_matches("llama-official", "llama-b13683-bin-win-cuda-13.5-x64.backup-123"));
        assert!(!folder_matches("llama-official", "llama-b13683-bin-win-cuda-13.5-x64.superseded-123"));
        assert!(!folder_matches("llama-prismml", "llama-prism-b12389-d9963a7-bin-win-cuda-13.3-x64.staging-9"));
    }

    #[test]
    fn shallow_cmd_grandparent_is_excluded() {
        assert!(cmd_grandparent("C:\\llama\\llama.exe").is_none());
        assert_eq!(
            cmd_grandparent("C:\\llama\\sub\\llama.exe"),
            Some(Path::new("C:\\llama"))
        );
        let mut cfg = Config {
            router: crate::config::RouterCfg {
                port: 8090,
                auto_swap: false,
                swap: crate::config::SwapCfg::default(),
            },
            engines: vec![engine("llama-official", "C:\\llama\\llama.exe", true)],
            scan_roots: Vec::new(),
        };
        cfg.engines[0].cmd = "C:\\llama\\llama.exe".to_string();
        let roots = candidate_roots(&cfg, None);
        assert!(roots.is_empty(), "shallow cmd must not add any scan root: {roots:?}");
    }

    #[test]
    fn cuda_tier_prefers_cudart_root() {
        let mut e = engine(
            "llama-official",
            "C:\\llama-b13171-bin-win-cuda-12.4-x64\\llama.exe",
            true,
        );
        e.cudart_root = Some("C:\\cudart-cuda-13.5".to_string());
        assert_eq!(current_cuda_tier(&e, false), Some((13, 5)));

        e.cudart_root = None;
        assert_eq!(current_cuda_tier(&e, false), Some((12, 4)));
        assert_eq!(current_cuda_tier(&e, true), None);
    }

    #[test]
    fn cuda_tier_guard_allows_healing_but_blocks_downgrade() {
        // No current build (placeholder/broken): tier guard disabled.
        assert!(tier_allows(None, Some((13, 5)), Some((12, 4))));
        // Current build exists and both tiers parse: lower candidate blocked.
        assert!(!tier_allows(Some(13689), Some((13, 5)), Some((12, 4))));
        assert!(tier_allows(Some(13689), Some((13, 5)), Some((13, 5))));
        assert!(!tier_allows(Some(13689), Some((13, 5)), Some((13, 3))));
        // Unparseable current/candidate tier: guard abstains.
        assert!(tier_allows(Some(13689), None, Some((12, 4))));
        assert!(tier_allows(Some(13689), Some((13, 5)), None));
    }

    #[test]
    fn enabled_false_real_cmd_is_skipped_but_change_me_is_eligible() {
        assert!(!engine_eligible(&engine("llama-official", "C:\\x\\llama.exe", false)));
        assert!(engine_eligible(&engine("llama-official", "CHANGE-ME", false)));
        assert!(engine_eligible(&engine("llama-official", "C:\\x\\llama.exe", true)));
    }

    #[test]
    fn strip_verbatim_normalizes_windows_paths() {
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\C:\llama\llama-b13689")),
            PathBuf::from(r"C:\llama\llama-b13689")
        );
        assert_eq!(
            strip_verbatim(PathBuf::from(r"\\?\UNC\server\share\llama")),
            PathBuf::from(r"\\server\share\llama")
        );
        assert_eq!(
            strip_verbatim(PathBuf::from(r"C:\llama\llama")),
            PathBuf::from(r"C:\llama\llama")
        );
    }

    #[test]
    fn external_engine_not_eligible_for_discovery() {
        let mut e = engine("maya", "C:\\maya\\maya.exe", true);
        e.kind = crate::config::EngineKind::External;
        assert!(!engine_eligible(&e));
    }
}
