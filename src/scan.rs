//! Disk scan: *.gguf discovery (shard grouping, dedup, caps) and the
//! scanned-catalog build that merges discovered files with engines.toml.

use crate::router::parse_gguf_shard_base;
use crate::{config, custom_args, router, GIB};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) fn infer_quant_note(model_id: &str, path: Option<&str>, engine: &config::EngineCfg) -> String {
    let hay = format!("{} {}", model_id, path.unwrap_or(""));
    let upper = hay.to_uppercase();
    let mut tags = Vec::new();
    for q in [
        "PTQ1_0", "IQ3_S", "IQ4_XS", "Q4_K_M", "Q4_K_S", "Q5_K_M", "Q6_K", "Q8_0", "FP8", "BF16",
    ] {
        if upper.contains(q) {
            tags.push(q.to_string());
            break;
        }
    }
    if let Some(pos) = upper.find("BPW") {
        let prefix = &hay[..pos];
        let num: String = prefix
            .chars()
            .rev()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect::<String>()
            .chars()
            .rev()
            .collect();
        if !num.is_empty() {
            tags.push(format!("{}bpw", num));
        }
    }
    if upper.contains("MTP") {
        tags.push("MTP".to_string());
    }
    if upper.contains(".GGUF") {
        tags.push("GGUF".to_string());
    }
    if tags.is_empty() {
        if engine.args.iter().any(|arg| arg == "--models-preset") {
            "GGUF".to_string()
        } else {
            "Local weights".to_string()
        }
    } else {
        tags.join(" · ")
    }
}

#[derive(Clone)]
pub(crate) struct DiscModel {
    pub(crate) id: String,
    pub(crate) size_gib: f64,
    pub(crate) path: String,
    pub(crate) kind: &'static str,
}

pub(crate) struct ScannedCatalogRow {
    pub(crate) engine: config::EngineCfg,
    pub(crate) model: config::ModelCfg,
    pub(crate) path: String,
    pub(crate) quant: String,
}

pub(crate) struct ScannedCatalog {
    pub(crate) rows: Vec<ScannedCatalogRow>,
    pub(crate) registered: HashMap<String, String>,
    pub(crate) catalog_ids: HashSet<String>,
}


pub(crate) fn build_scanned_catalog(
    state: &router::AppState,
    installed_engines: &HashSet<String>,
    engine_custom_args: &custom_args::CustomArgs,
    discovered: &[DiscModel],
    selected_engine_by_model: &mut HashMap<String, String>,
) -> ScannedCatalog {
    let catalog_ids: HashSet<String> = state.cfg.engines.iter()
        .flat_map(|engine| engine.models.iter().map(|model| model.id.clone()))
        .collect();
    let no_registered_models = HashMap::new();
    let mut rows = Vec::new();
    let mut registered = HashMap::new();

    for model in discovered {
        if catalog_ids.contains(&model.id) || registered.contains_key(&model.id) {
            continue;
        }
        let compatible = router::compatible_engines_for_model(
            state,
            &no_registered_models,
            &model.id,
            Some(&model.path),
            engine_custom_args,
        );
        let Some(default_engine) = compatible.iter().copied()
            .find(|engine| installed_engines.contains(&engine.name))
        else {
            continue;
        };
        let selected_name = selected_engine_by_model
            .get(&model.id)
            .filter(|selected| compatible.iter().any(|engine| {
                installed_engines.contains(&engine.name) && &engine.name == *selected
            }))
            .cloned()
            .unwrap_or_else(|| default_engine.name.clone());
        let selected_engine = compatible.iter().copied()
            .find(|candidate| {
                installed_engines.contains(&candidate.name)
                    && candidate.name.as_str() == selected_name.as_str()
            })
            .unwrap_or(default_engine);
        let engine = (*selected_engine).clone();

        selected_engine_by_model.insert(model.id.clone(), selected_name);
        registered.insert(model.id.clone(), model.path.clone());
        let model_cfg = config::ModelCfg {
            id: model.id.clone(),
            size_gib: model.size_gib,
            path: Some(model.path.clone()),
            non_routable: false,
        };
        let quant = infer_quant_note(&model_cfg.id, Some(&model.path), &engine);
        rows.push(ScannedCatalogRow {
            engine,
            model: model_cfg,
            path: model.path.clone(),
            quant,
        });
    }

    ScannedCatalog {
        rows,
        registered,
        catalog_ids,
    }
}


/// Scan root folder: *.gguf (skip mmproj/ngram/draft).
#[cfg(test)]
pub(crate) fn scan_discovered(roots: &[String]) -> Vec<DiscModel> {
    scan_discovered_capped(roots).0
}

pub(crate) fn scan_discovered_capped(roots: &[String]) -> (Vec<DiscModel>, bool) {
    const MAX_SCAN_ENTRIES: usize = 20_000;
    const MAX_SCAN_DURATION: Duration = Duration::from_secs(10);
    const SKIP_DIRS: &[&str] = &[
        ".cache",
        ".git",
        "windows",
        "system volume information",
        "$recycle.bin",
        "program files",
        "program files (x86)",
        "programdata",
        "appdata",
        "node_modules",
        ".venv",
        "__pycache__",
    ];

    struct ScanState {
        out: Vec<DiscModel>,
        visited_dirs: HashMap<PathBuf, u8>,
        visited_files: HashSet<PathBuf>,
        shard_idx: HashMap<(PathBuf, String), usize>,
        deadline: Instant,
        entries_seen: usize,
        truncated: bool,
    }
    fn walk(dir: &Path, depth: u8, state: &mut ScanState) {
        let Ok(canon_dir) = std::fs::canonicalize(dir) else { return };
        if let Some(&prev_depth) = state.visited_dirs.get(&canon_dir) {
            if prev_depth >= depth {
                return;
            }
        }
        state.visited_dirs.insert(canon_dir.clone(), depth);

        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut gguf_files: Vec<(PathBuf, u64)> = Vec::new();
        let mut subdirs: Vec<PathBuf> = Vec::new();

        for ent in rd.flatten() {
            if state.entries_seen >= MAX_SCAN_ENTRIES || Instant::now() >= state.deadline {
                state.truncated = true;
                return;
            }
            state.entries_seen += 1;
            let p = ent.path();
            let Ok(meta) = ent.metadata() else { continue };
            let ft = meta.file_type();
            if ft.is_file() {
                let Some(fname) = p.file_name() else { continue };
                let lower = fname.to_string_lossy().to_lowercase();
                // komponen auxiliary (mmproj/ngram/draft) bukan model standalone
                if depth > 0
                    && lower.ends_with(".gguf")
                    && !lower.contains("mmproj")
                    && !lower.contains("ngram")
                    && !lower.contains("draft")
                {
                    gguf_files.push((p, meta.len()));
                }
            } else if ft.is_dir() && depth > 0 {
                let name = ent.file_name().to_string_lossy().to_lowercase();
                if !SKIP_DIRS.contains(&name.as_str()) {
                    subdirs.push(p);
                }
            }
        }

        if depth == 0 {
            return;
        }

        for (p, len) in gguf_files {
            let Ok(canon_file) = std::fs::canonicalize(&p) else { continue };
            if !state.visited_files.insert(canon_file.clone()) {
                continue;
            }
            let sz = len as f64 / GIB;
            let stem = p.file_stem().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
            if let Some(base) = parse_gguf_shard_base(&stem) {
                let parent_path = p.parent().unwrap_or(dir);
                let canon_parent = canon_file
                    .parent()
                    .map(|x| x.to_path_buf())
                    .unwrap_or_else(|| canon_dir.clone());
                let key = (canon_parent, base.to_string());
                if let Some(&idx) = state.shard_idx.get(&key) {
                    state.out[idx].size_gib += sz;
                } else {
                    let idx = state.out.len();
                    state.shard_idx.insert(key, idx);
                    state.out.push(DiscModel {
                        id: base.to_string(),
                        size_gib: sz,
                        path: parent_path.to_string_lossy().into_owned(),
                        kind: "sharded",
                    });
                }
            } else {
                state.out.push(DiscModel {
                    id: stem,
                    size_gib: sz,
                    path: p.to_string_lossy().into_owned(),
                    kind: "GGUF",
                });
            }
        }

        subdirs.sort();
        for sub in subdirs {
            if state.truncated {
                return;
            }
            walk(&sub, depth - 1, state);
        }
    }

    let mut state = ScanState {
        out: Vec::new(),
        visited_dirs: HashMap::new(),
        visited_files: HashSet::new(),
        shard_idx: HashMap::new(),
        deadline: Instant::now() + MAX_SCAN_DURATION,
        entries_seen: 0,
        truncated: false,
    };
    let mut seen_roots = HashSet::new();
    for r in roots {
        let rp = Path::new(r);
        let Ok(canon) = std::fs::canonicalize(rp) else { continue };
        if !seen_roots.insert(canon) {
            continue;
        }
        walk(rp, 3, &mut state);
    }
    state.out.sort_by(|a, b| a.id.cmp(&b.id).then_with(|| a.path.cmp(&b.path)));
    (state.out, state.truncated)
}
