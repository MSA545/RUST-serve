use crate::router::parse_gguf_shard_base;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Engine name -> profile key (`"*"` global default or a model id) -> raw custom args.
pub type CustomArgs = HashMap<String, BTreeMap<String, String>>;

#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct ParsedArgs {
    pub error: Option<String>,
    pub tokens: Vec<String>,
    pub stripped: Vec<String>,
    pub flags: usize,
    pub alias: Option<String>,
    pub model_path: Option<String>,
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|v| !v.is_empty())
}

fn normalize_path(s: &str) -> String {
    s.trim().replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

impl ParsedArgs {
    pub fn derived(&self) -> Option<String> {
        let model_path = non_empty(&self.model_path)?;
        let base = model_path.rsplit(['\\', '/']).next().unwrap_or("");
        let stem = if base.len() >= 5 && base[base.len() - 5..].eq_ignore_ascii_case(".gguf") {
            &base[..base.len() - 5]
        } else {
            base
        };
        if stem.is_empty() {
            return None;
        }
        Some(parse_gguf_shard_base(stem).unwrap_or(stem).to_string())
    }

    pub fn target(&self) -> Option<String> {
        if let Some(alias) = non_empty(&self.alias) {
            return Some(alias.to_string());
        }
        self.derived()
    }

    pub fn applies_to(&self, model_id: &str, explicit_path: Option<&str>) -> bool {
        if self.error.is_some() || self.tokens.is_empty() {
            return false;
        }
        if non_empty(&self.alias).is_none() && non_empty(&self.model_path).is_none() {
            return true;
        }
        let id = model_id.to_lowercase();
        if let Some(alias) = non_empty(&self.alias) {
            if model_id_matches_alias(alias, model_id) {
                return true;
            }
        }
        if self.derived().as_deref().map(str::to_lowercase).as_deref() == Some(id.as_str()) {
            return true;
        }
        if let (Some(model_path), Some(path)) = (non_empty(&self.model_path), explicit_path) {
            if normalize_path(model_path) == normalize_path(path) {
                return true;
            }
        }
        false
    }
}

/// An alias targets an exact model or a hyphen-delimited variant of it.
pub fn model_id_matches_alias(alias: &str, model_id: &str) -> bool {
    if alias.is_empty() {
        return false;
    }
    let alias = alias.to_lowercase();
    let model_id = model_id.to_lowercase();
    alias == model_id
        || model_id
            .strip_prefix(&alias)
            .map(|suffix| suffix.starts_with('-'))
            .unwrap_or(false)
}

pub fn add_model_arg_targets(parsed: &ParsedArgs, targets: &mut HashSet<String>) {
    if let Some(alias) = non_empty(&parsed.alias) {
        targets.insert(alias.to_lowercase());
    }
    if let Some(derived) = parsed.derived() {
        targets.insert(derived.to_lowercase());
    }
}

pub fn custom_args_have_model_arg(tokens: &[String]) -> bool {
    tokens.iter().any(|t| {
        t == "--model" || t == "-m" || t.starts_with("--model=") || t.starts_with("-m=")
    })
}

/// Last non-empty model value in `args`: `--model <v>`, `-m <v>`,
/// `--model=<v>`, or `-m=<v>` (separate-token forms consume the next token).
pub fn extract_model_value(args: &[String]) -> Option<String> {
    let mut result = None;
    let mut i = 0;
    while i < args.len() {
        let t = &args[i];
        if t == "--model" || t == "-m" {
            if let Some(v) = args.get(i + 1) {
                if !v.trim().is_empty() {
                    result = Some(v.trim().to_string());
                }
            }
            i += 2;
        } else if let Some(v) = t.strip_prefix("--model=").or_else(|| t.strip_prefix("-m=")) {
            if !v.trim().is_empty() {
                result = Some(v.trim().to_string());
            }
            i += 1;
        } else {
            i += 1;
        }
    }
    result
}

/// Tokenize custom args: quotes, `\"` escapes, `^`/`\` line continuations.
/// A leading `serve` token is dropped (never synthesized); managed
/// `--host`/`--port` are stripped and recorded in `stripped`.
pub fn parse_custom_args(raw: &str) -> ParsedArgs {
    let s = raw.replace("\r\n", "\n").replace('\r', "\n");
    let c: Vec<char> = s.chars().collect();
    let (mut toks, mut cur, mut in_cur, mut quote): (Vec<String>, String, bool, Option<char>) =
        (Vec::new(), String::new(), false, None);
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if ch == '\\' && q == '"' && c.get(i + 1) == Some(&'"') {
                cur.push('"');
                i += 2;
                continue;
            } else if ch == '\n' {
                // Newline inside a quoted token (pasted multi-line args): collapse
                // to a space so paths stay valid instead of carrying a raw CR/LF.
                cur.push(' ');
            } else {
                cur.push(ch);
            }
            i += 1;
            continue;
        }
        if (ch == '^' || ch == '\\') && i + 1 < c.len() {
            let mut j = i + 1;
            while j < c.len() && (c[j] == ' ' || c[j] == '\t') {
                j += 1;
            }
            if c.get(j) == Some(&'\n') {
                if in_cur {
                    toks.push(std::mem::take(&mut cur));
                    in_cur = false;
                }
                i = j + 1;
                continue;
            }
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            in_cur = true;
        } else if ch.is_whitespace() {
            if in_cur {
                toks.push(std::mem::take(&mut cur));
                in_cur = false;
            }
        } else {
            cur.push(ch);
            in_cur = true;
        }
        i += 1;
    }
    if quote.is_some() {
        return ParsedArgs {
            error: Some("Unclosed quote in arguments".to_string()),
            ..Default::default()
        };
    }
    if in_cur {
        toks.push(cur);
    }
    // Drop a leading `serve` token from custom input only.
    if toks.first().map(String::as_str) == Some("serve") {
        toks.remove(0);
    }

    let mut out = ParsedArgs::default();
    let mut k = 0;
    while k < toks.len() {
        let t = &toks[k];
        if t == "--host" || t == "--port" {
            out.stripped.push(t.clone());
            if k + 1 < toks.len() && !toks[k + 1].starts_with('-') {
                k += 1;
            }
        } else if t.starts_with("--host=") || t.starts_with("--port=") {
            out.stripped.push(t.split('=').next().unwrap_or("").to_string());
        } else {
            out.tokens.push(t.clone());
        }
        k += 1;
    }
    let mut k = 0;
    while k < out.tokens.len() {
        let t = out.tokens[k].clone();
        let next = out.tokens.get(k + 1).cloned();
        let next_is_value = next.as_deref().map(|v| !v.starts_with('-')).unwrap_or(false);
        if t == "--alias" && next_is_value {
            out.alias = next;
            k += 1;
        } else if let Some(v) = t.strip_prefix("--alias=") {
            out.alias = Some(v.to_string());
        } else if (t == "--model" || t == "-m") && next_is_value {
            out.model_path = next;
            k += 1;
        } else if let Some(v) = t.strip_prefix("--model=") {
            out.model_path = Some(v.to_string());
        } else if let Some(v) = t.strip_prefix("-m=") {
            out.model_path = Some(v.to_string());
        }
        k += 1;
    }
    out.flags = out.tokens.iter().filter(|t| t.starts_with('-')).count();
    out
}

pub fn engine_custom_args_path(cfg_path: &Path) -> PathBuf {
    cfg_path.with_extension("custom-args.json")
}

pub fn load_engine_custom_args(cfg_path: &Path) -> Result<CustomArgs, String> {
    let path = engine_custom_args_path(cfg_path);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(err) => return Err(format!("{}: {}", path.display(), err)),
    };
    if let Ok(args) = serde_json::from_slice::<CustomArgs>(&bytes) {
        return Ok(args);
    }
    // Legacy format: engine -> single raw args string. Migrate in memory;
    // the next save writes the new per-profile format.
    let legacy: HashMap<String, String> = serde_json::from_slice(&bytes)
        .map_err(|err| format!("{}: {}", path.display(), err))?;
    let mut out: CustomArgs = HashMap::new();
    for (engine, raw) in legacy {
        if raw.trim().is_empty() {
            continue;
        }
        let key = parse_custom_args(&raw)
            .target()
            .unwrap_or_else(|| "*".to_string());
        out.entry(engine).or_default().insert(key, raw);
    }
    Ok(out)
}

pub fn save_engine_custom_args(cfg_path: &Path, args: &CustomArgs) -> Result<(), String> {
    let path = engine_custom_args_path(cfg_path);
    let mut pruned: CustomArgs = HashMap::new();
    for (engine, profiles) in args {
        let kept: BTreeMap<String, String> = profiles
            .iter()
            .filter(|(_, raw)| !raw.trim().is_empty())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !kept.is_empty() {
            pruned.insert(engine.clone(), kept);
        }
    }
    let bytes = serde_json::to_vec_pretty(&pruned)
        .map_err(|err| format!("{}: {}", path.display(), err))?;
    std::fs::write(&path, bytes).map_err(|err| format!("{}: {}", path.display(), err))
}

/// Select the winning profile: exact case-insensitive key > normalized
/// `--model` path equality > derived shard-base exact (case-insensitive) >
/// alias prefix (longest alias wins) > `"*"` fallback.
pub fn select_profile<'a>(
    profiles: &'a BTreeMap<String, String>,
    model_id: &str,
    path: Option<&str>,
) -> Option<(&'a str, &'a str)> {
    if let Some((key, raw)) = profiles
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(model_id))
    {
        return Some((key.as_str(), raw.as_str()));
    }
    // Parse non-"*" profiles once for the remaining tiers.
    let parsed: Vec<(&'a str, &'a str, ParsedArgs)> = profiles
        .iter()
        .filter(|(key, _)| key.as_str() != "*")
        .map(|(key, raw)| (key.as_str(), raw.as_str(), parse_custom_args(raw)))
        .filter(|(_, _, p)| p.error.is_none())
        .collect();
    if let Some(path) = path {
        let want = normalize_path(path);
        if let Some((key, raw, _p)) = parsed.iter().find(|(_, _, p)| {
            non_empty(&p.model_path).map(normalize_path).as_deref() == Some(want.as_str())
        }) {
            return Some((key, raw));
        }
    }
    let id_lower = model_id.to_lowercase();
    if let Some((key, raw, _)) = parsed.iter().find(|(_, _, p)| {
        p.derived()
            .as_deref()
            .map(str::to_lowercase)
            .as_deref()
            == Some(id_lower.as_str())
    }) {
        return Some((key, raw));
    }
    // Alias prefix: longest alias wins; BTreeMap order breaks ties deterministically.
    let mut best: Option<(&'a str, &'a str, usize)> = None;
    for (key, raw, p) in &parsed {
        if let Some(alias) = non_empty(&p.alias) {
            if model_id_matches_alias(alias, model_id) && best.map(|(_, _, len)| alias.len() > len).unwrap_or(true)
            {
                best = Some((key, raw, alias.len()));
            }
        }
    }
    if let Some((key, raw, _)) = best {
        return Some((key, raw));
    }
    profiles.get("*").map(|raw| ("*", raw.as_str()))
}

/// True iff any non-`"*"`, cleanly-parsed profile applies to `model_id` and
/// supplies a direct `--model`/`-m` (i.e. it can expand compatibility).
pub fn profile_expands_model(
    profiles: &BTreeMap<String, String>,
    model_id: &str,
    path: Option<&str>,
) -> bool {
    profiles.iter().any(|(key, raw)| {
        key != "*"
            && {
                let parsed = parse_custom_args(raw);
                parsed.error.is_none()
                    && parsed.applies_to(model_id, path)
                    && custom_args_have_model_arg(&parsed.tokens)
            }
    })
}

/// Singleton flag key for dedup, or `None` for repeatable flags.
fn singleton_key(tok: &str) -> Option<&'static str> {
    match tok {
        "--model" | "-m" => Some("model"),
        "--alias" => Some("alias"),
        "--models-preset" => Some("models-preset"),
        "--host" => Some("host"),
        "--port" => Some("port"),
        "--ple" => Some("ple"),
        "--mmproj" => Some("mmproj"),
        _ if tok.starts_with("--model=") || tok.starts_with("-m=") => Some("model"),
        _ if tok.starts_with("--alias=") => Some("alias"),
        _ if tok.starts_with("--models-preset=") => Some("models-preset"),
        _ if tok.starts_with("--host=") => Some("host"),
        _ if tok.starts_with("--port=") => Some("port"),
        _ if tok.starts_with("--ple=") => Some("ple"),
        _ if tok.starts_with("--mmproj=") => Some("mmproj"),
        _ => None,
    }
}

fn has_flag(args: &[String], key: &str) -> bool {
    args.iter().any(|t| singleton_key(t) == Some(key))
}

fn strip_preset(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        if singleton_key(&args[i]) == Some("models-preset") {
            // Drop the flag and its value (space form); `=` form is one token.
            if !args[i].contains('=') && i + 1 < args.len() && !args[i + 1].starts_with('-') {
                i += 2;
            } else {
                i += 1;
            }
        } else {
            out.push(args[i].clone());
            i += 1;
        }
    }
    out
}

fn rewrite_base_model_and_alias(
    args: &[String],
    model_id: &str,
    path: Option<&str>,
    custom_has_alias: bool,
) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let t = &args[i];
        if (t == "--model" || t == "-m") && matches!(path, Some(p) if !p.is_empty()) {
            out.push(t.clone());
            if i + 1 < args.len() {
                out.push(path.unwrap().to_string());
                i += 2;
            } else {
                i += 1;
            }
        } else if let Some(prefix) = t
            .strip_prefix("--model=")
            .map(|_| "--model=")
            .or_else(|| t.strip_prefix("-m=").map(|_| "-m="))
        {
            if let Some(p) = path.filter(|p| !p.is_empty()) {
                out.push(format!("{prefix}{p}"));
            } else {
                out.push(t.clone());
            }
            i += 1;
        } else if t == "--alias" && !custom_has_alias {
            out.push(t.clone());
            if i + 1 < args.len() {
                out.push(model_id.to_string());
                i += 2;
            } else {
                i += 1;
            }
        } else if t.starts_with("--alias=") && !custom_has_alias {
            out.push(format!("--alias={model_id}"));
            i += 1;
        } else {
            out.push(t.clone());
            i += 1;
        }
    }
    out
}

/// Resolve the effective spawn args for `(engine, model_id)`: base args with
/// the winning custom profile applied exactly once. Base `serve` is never
/// touched or synthesized; repeatable flags pass through in order.
pub fn effective_args(
    engine: &crate::config::EngineCfg,
    model_id: &str,
    path: Option<&str>,
    custom: &CustomArgs,
) -> Vec<String> {
    let selected = custom
        .get(&engine.name)
        .and_then(|profiles| select_profile(profiles, model_id, path));
    let parsed = selected.and_then(|(_, raw)| {
        let p = parse_custom_args(raw);
        if p.error.is_none() {
            Some(p)
        } else {
            None
        }
    });
    let custom_tokens: &[String] = parsed.as_ref().map(|p| p.tokens.as_slice()).unwrap_or(&[]);
    let custom_has_model = parsed
        .as_ref()
        .map(|p| custom_args_have_model_arg(&p.tokens))
        .unwrap_or(false);
    let custom_has_alias = parsed
        .as_ref()
        .and_then(|p| non_empty(&p.alias))
        .is_some();
    let base_has_model = has_flag(&engine.args, "model");
    let base_has_preset = has_flag(&engine.args, "models-preset");

    let mut base: Vec<String> = engine.args.clone();
    if custom_has_model {
        base = strip_preset(&base);
        if !custom_has_alias {
            base = rewrite_base_model_and_alias(&base, model_id, None, false);
        }
    } else if base_has_model {
        base = rewrite_base_model_and_alias(&base, model_id, path, custom_has_alias);
    }
    if !base_has_model && !custom_has_model && base_has_preset {
        base.push("--model".to_string());
        base.push(model_id.to_string());
        base.push("--alias".to_string());
        base.push(model_id.to_string());
    }

    let mut combined: Vec<String> = base;
    combined.extend_from_slice(custom_tokens);

    // Singleton dedup, last wins: keep only the last occurrence of each
    // singleton flag (and its space-form value), in combined order.
    let mut last: HashMap<&'static str, usize> = HashMap::new();
    for (idx, tok) in combined.iter().enumerate() {
        if let Some(key) = singleton_key(tok) {
            last.insert(key, idx);
        }
    }
    let mut out: Vec<String> = Vec::with_capacity(combined.len());
    let mut i = 0;
    while i < combined.len() {
        let tok = &combined[i];
        if let Some(key) = singleton_key(tok) {
            if last.get(key).copied() != Some(i) {
                // Skip a superseded occurrence and its space-form value.
                if !tok.contains('=')
                    && i + 1 < combined.len()
                    && !combined[i + 1].starts_with('-')
                {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            out.push(tok.clone());
            if !tok.contains('=')
                && i + 1 < combined.len()
                && !combined[i + 1].starts_with('-')
            {
                out.push(combined[i + 1].clone());
                i += 2;
            } else {
                i += 1;
            }
        } else {
            out.push(tok.clone());
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn test_engine(name: &str, args: Vec<&str>) -> crate::config::EngineCfg {
        crate::config::EngineCfg {
            name: name.to_string(),
            cmd: "llama.exe".to_string(),
            args: args.into_iter().map(String::from).collect(),
            port: 9931,
            enabled: true,
            models: Vec::new(),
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

    fn count(args: &[String], pred: impl Fn(&str) -> bool) -> usize {
        args.iter().filter(|t| pred(t)).count()
    }

    fn tmp_cfg(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "serve-win-custom-args-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("engines.toml")
    }

    fn preset_engine() -> crate::config::EngineCfg {
        test_engine(
            "llama-official",
            vec![
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "9931",
                "--jinja",
                "--models-preset",
                r"C:\llama\presets.ini",
            ],
        )
    }

    // --- parser ---------------------------------------------------------

    #[test]
    fn parse_quoted_paths_continuations_and_managed_stripping() {
        let raw = r#"--alias "Foo Bar" ^
--model "D:\models\a b\a-00001-of-00002.gguf" ^
--host 0.0.0.0 --port=1 --ple "D:\models\ngram-BF16.gguf""#;
        let p = parse_custom_args(raw);
        assert!(p.error.is_none());
        assert_eq!(p.alias.as_deref(), Some("Foo Bar"));
        assert_eq!(
            p.model_path.as_deref(),
            Some(r"D:\models\a b\a-00001-of-00002.gguf")
        );
        assert_eq!(p.stripped, vec!["--host".to_string(), "--port".to_string()]);
        assert!(!p.tokens.iter().any(|t| t.starts_with("--host") || t.starts_with("--port")));
        assert_eq!(p.derived().as_deref(), Some("a"));
        assert_eq!(p.target().as_deref(), Some("Foo Bar"));
        assert!(p.applies_to("foo bar", None));
        assert!(p.applies_to("a", None));
        assert!(p.applies_to("other", Some(r"D:\models\a b\a-00001-of-00002.gguf")));
        assert!(!p.applies_to("other", None));
    }

    #[test]
    fn parse_equals_forms_leading_serve_and_unclosed_quote() {
        let p = parse_custom_args(r#"serve --alias=Foo --model=D:\m\x.gguf -m=ignored.gguf"#);
        assert!(p.error.is_none());
        assert_eq!(p.tokens[0], "--alias=Foo");
        // Last `--model`/`-m` extraction wins.
        assert_eq!(p.model_path.as_deref(), Some("ignored.gguf"));

        let p = parse_custom_args("--alias \"x");
        assert!(p.error.is_some());
        assert!(p.tokens.is_empty());

        assert!(custom_args_have_model_arg(&["-m=".to_string(), "x".to_string()]));
        assert!(custom_args_have_model_arg(&["--model=".to_string()]));
        assert!(!custom_args_have_model_arg(&["--ple".to_string(), "x".to_string()]));
    }

    #[test]
    fn global_profile_applies_to_everything() {
        let p = parse_custom_args("--ctx-size 1");
        assert!(p.applies_to("anything", None));
        assert_eq!(p.target(), None);
    }

    // --- persistence ----------------------------------------------------

    #[test]
    fn legacy_migration_targeted_and_global_and_save_pruning() {
        let cfg_path = tmp_cfg("legacy");
        fs::write(
            engine_custom_args_path(&cfg_path),
            r#"{
  "llama-official": "--alias \"model-alpha\" --model \"C:\\models\\alpha\\alpha.gguf\" --ctx-size 262144",
  "llama-prismml": "--ctx-size 362144",
  "empty-eng": "   "
}"#,
        )
        .unwrap();
        let loaded = load_engine_custom_args(&cfg_path).unwrap();
        assert_eq!(loaded["llama-official"].len(), 1);
        assert!(loaded["llama-official"].contains_key("model-alpha"));
        assert_eq!(loaded["llama-prismml"].len(), 1);
        assert!(loaded["llama-prismml"].contains_key("*"));
        assert!(!loaded.contains_key("empty-eng"));

        let mut args: CustomArgs = HashMap::new();
        args.insert(
            "llama-official".to_string(),
            BTreeMap::from([
                ("model-alpha".to_string(), "--ctx-size 1".to_string()),
                ("blank".to_string(), "  ".to_string()),
            ]),
        );
        args.insert("gone".to_string(), BTreeMap::from([("x".to_string(), "".to_string())]));
        save_engine_custom_args(&cfg_path, &args).unwrap();
        let reloaded = load_engine_custom_args(&cfg_path).unwrap();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded["llama-official"].len(), 1);
        assert!(reloaded["llama-official"].contains_key("model-alpha"));
        let _ = fs::remove_dir_all(cfg_path.parent().unwrap());
    }

    #[test]
    fn load_missing_file_is_empty_and_new_format_round_trips() {
        let cfg_path = tmp_cfg("missing");
        assert!(load_engine_custom_args(&cfg_path).unwrap().is_empty());
        let mut args: CustomArgs = HashMap::new();
        args.insert(
            "e".to_string(),
            BTreeMap::from([("*".to_string(), "--ctx-size 1".to_string())]),
        );
        save_engine_custom_args(&cfg_path, &args).unwrap();
        assert_eq!(load_engine_custom_args(&cfg_path).unwrap(), args);
        let _ = fs::remove_dir_all(cfg_path.parent().unwrap());
    }

    // --- select_profile precedence --------------------------------------

    #[test]
    fn precedence_exact_beats_alias_prefix() {
        let profiles: BTreeMap<String, String> = BTreeMap::from([
            (
                "Qwen4-35B-A3B-GSQ-RCO".to_string(),
                "--alias \"Qwen4-35B-A3B-GSQ-RCO\" --ctx-size 1".to_string(),
            ),
            (
                "Qwen4-35B-A3B-GSQ-RCO-Q3_K".to_string(),
                "--alias \"Qwen4-35B-A3B-GSQ-RCO-Q3_K\" --ctx-size 2".to_string(),
            ),
        ]);
        assert_eq!(
            select_profile(&profiles, "Qwen4-35B-A3B-GSQ-RCO-Q3_K", None)
                .map(|(k, _)| k),
            Some("Qwen4-35B-A3B-GSQ-RCO-Q3_K")
        );
        // Case-insensitive exact key.
        assert_eq!(
            select_profile(&profiles, "qwen4-35b-a3b-gsq-rco-q3_k", None)
                .map(|(k, _)| k),
            Some("Qwen4-35B-A3B-GSQ-RCO-Q3_K")
        );
    }

    #[test]
    fn precedence_path_beats_derived_and_derived_beats_alias() {
        let profiles: BTreeMap<String, String> = BTreeMap::from([
            (
                "derived-win".to_string(),
                r#"--model "D:\x\target-00001-of-00002.gguf" --ctx-size 4"#.to_string(),
            ),
            (
                "path-win".to_string(),
                r#"--model "D:\y\other.gguf" --ctx-size 2"#.to_string(),
            ),
            (
                "alias-win".to_string(),
                "--alias \"tar\" --ctx-size 3".to_string(),
            ),
        ]);
        assert_eq!(
            select_profile(&profiles, "target", Some(r"D:\y\other.gguf"))
                .map(|(k, _)| k),
            Some("path-win")
        );
        assert_eq!(
            select_profile(&profiles, "target", None).map(|(k, _)| k),
            Some("derived-win")
        );
    }

    #[test]
    fn precedence_longest_alias_beats_star() {
        let profiles: BTreeMap<String, String> = BTreeMap::from([
            (
                "short".to_string(),
                "--alias \"Qwen4-35B-A3B-GSQ-RCO\" --ctx-size 5".to_string(),
            ),
            (
                "long".to_string(),
                "--alias \"Qwen4-35B-A3B-GSQ-RCO-Q3_K\" --ctx-size 6".to_string(),
            ),
            ("*".to_string(), "--ctx-size 9".to_string()),
        ]);
        assert_eq!(
            select_profile(&profiles, "Qwen4-35B-A3B-GSQ-RCO-Q3_K-XL", None)
                .map(|(k, _)| k),
            Some("long")
        );
        assert_eq!(
            select_profile(&profiles, "unrelated", None).map(|(k, _)| k),
            Some("*")
        );
    }

    #[test]
    fn profile_expands_only_non_star_model_profiles() {
        let profiles: BTreeMap<String, String> = BTreeMap::from([
            (
                "m1".to_string(),
                "--alias \"m1\" --model \"D:\\m\\m1.gguf\"".to_string(),
            ),
            ("*".to_string(), "--model \"D:\\m\\global.gguf\"".to_string()),
            ("n".to_string(), "--ctx-size 1".to_string()),
        ]);
        assert!(profile_expands_model(&profiles, "m1", None));
        assert!(!profile_expands_model(&profiles, "unrelated", None));
    }

    // --- effective_args ---------------------------------------------------

    #[test]
    fn multi_model_blocks_no_leakage_and_star_fallback() {
        let mut profiles: BTreeMap<String, String> = BTreeMap::new();
        profiles.insert(
            "model-alpha".to_string(),
            r#"--alias "model-alpha" ^
  --model "C:\models\custom models\alpha\alpha.gguf" ^
  --mmproj "C:\models\custom models\alpha\mmproj-alpha.gguf" ^
  --ctx-size 262144 ^"#.to_string(),
        );
        profiles.insert(
            "model-beta-IQ3_S".to_string(),
            r#"--alias "model-beta-IQ3_S" ^
  --model "C:\models\beta\model-beta-IQ3_S-00001-of-00002.gguf" ^
  --ple "C:\models\beta\model-beta-ngram-BF16.gguf" ^
  --ctx-size 262144 ^"#.to_string(),
        );
        profiles.insert(
            "model-gamma-30b".to_string(),
            r#"--alias "model-gamma-30b" ^
  --model "C:\models\gamma\model-gamma-30B-Q4_K.gguf" ^
  --ctx-size 262144 ^
  --spec-type draft-dflash ^"#.to_string(),
        );
        profiles.insert("*".to_string(), "--ctx-size 9999 --flash-attn on".to_string());
        let mut custom: CustomArgs = HashMap::new();
        custom.insert("llama-official".to_string(), profiles);
        let eng = preset_engine();

        let alpha = effective_args(&eng, "model-alpha", None, &custom);
        assert!(alpha.iter().any(|t| t.ends_with("alpha.gguf")));
        assert!(!alpha.iter().any(|t| t.contains("model-beta") || t.contains("model-gamma") || t == "--ple"));
        assert!(!alpha.iter().any(|t| t == "--models-preset"));
        assert_eq!(count(&alpha, |t| t == "--mmproj"), 1);

        let beta = effective_args(&eng, "model-beta-IQ3_S", None, &custom);
        assert_eq!(count(&beta, |t| t == "--ple"), 1);
        assert!(beta.iter().any(|t| t.contains("ngram-BF16")));
        assert!(!beta.iter().any(|t| t.contains("model-alpha") || t.contains("model-gamma") || t.contains("draft-dflash")));

        let gamma = effective_args(&eng, "model-gamma-30b", None, &custom);
        assert!(gamma.iter().any(|t| t == "draft-dflash"));
        assert!(!gamma.iter().any(|t| t.contains("model-beta") || t.contains("model-alpha") || t == "--ple"));

        let unknown = effective_args(&eng, "unknown-model", None, &custom);
        assert!(unknown.iter().any(|t| t == "9999"));
        assert!(!unknown.iter().any(|t| t.contains("model-alpha") || t.contains("model-beta") || t.contains("model-gamma")));
    }

    #[test]
    fn custom_model_strips_preset_and_dedups_singletons() {
        let mut profiles: BTreeMap<String, String> = BTreeMap::new();
        profiles.insert(
            "m1".to_string(),
            r#"--alias "m1" --model "D:\m\m1.gguf" --host 0.0.0.0 --port=1 --ple "D:\m\ngram.gguf" --mmproj "D:\m\mm.gguf" --ctx-size 111"#.to_string(),
        );
        let mut custom: CustomArgs = HashMap::new();
        custom.insert("llama-official".to_string(), profiles);
        let eng = preset_engine();
        let got = effective_args(&eng, "m1", None, &custom);
        assert_eq!(got.first().map(String::as_str), Some("serve"));
        assert_eq!(count(&got, |t| t == "--models-preset" || t.starts_with("--models-preset=")), 0);
        assert_eq!(count(&got, |t| t == "--model" || t == "-m" || t.starts_with("--model=") || t.starts_with("-m=")), 1);
        assert_eq!(count(&got, |t| t == "--alias" || t.starts_with("--alias=")), 1);
        assert_eq!(count(&got, |t| t == "--host" || t.starts_with("--host=")), 1);
        assert_eq!(count(&got, |t| t == "--port" || t.starts_with("--port=")), 1);
        assert_eq!(count(&got, |t| t == "--ple" || t.starts_with("--ple=")), 1);
        assert_eq!(count(&got, |t| t == "--mmproj" || t.starts_with("--mmproj=")), 1);
        // Base managed host/port survive; custom ones were stripped by the parser.
        assert!(got.iter().any(|t| t == "127.0.0.1"));
        assert!(got.iter().any(|t| t == "9931"));
        assert!(got.iter().any(|t| t == r"D:\m\m1.gguf"));
    }

    #[test]
    fn preset_append_when_no_direct_model() {
        let eng = preset_engine();
        let got = effective_args(&eng, "model-alpha", None, &HashMap::new());
        assert_eq!(
            &got[got.len() - 4..],
            ["--model", "model-alpha", "--alias", "model-alpha"]
        );
        assert_eq!(count(&got, |t| t == "serve"), 1);
        assert_eq!(count(&got, |t| t == "--models-preset"), 1);
    }

    #[test]
    fn base_model_rewritten_to_path_and_alias_when_custom_has_no_model() {
        let eng = test_engine(
            "llama-prismml",
            vec!["--alias", "old", "--model", r"D:\old\old.gguf", "--ctx-size", "10"],
        );
        let mut profiles: BTreeMap<String, String> = BTreeMap::new();
        profiles.insert("m1".to_string(), "--ctx-size 20".to_string());
        let mut custom: CustomArgs = HashMap::new();
        custom.insert("llama-prismml".to_string(), profiles);
        let got = effective_args(&eng, "m1", Some(r"D:\new\m1.gguf"), &custom);
        assert!(got.iter().any(|t| t == r"D:\new\m1.gguf"));
        assert!(!got.iter().any(|t| t.contains("old.gguf")));
        assert!(got.iter().any(|t| t == "m1"));
        assert_eq!(count(&got, |t| t == "--model" || t == "-m"), 1);
        // Repeatable flag passes through, custom occurrence kept (both present).
        assert_eq!(count(&got, |t| t == "--ctx-size"), 2);
    }

    #[test]
    fn custom_leading_serve_stripped_and_base_serve_kept_once() {
        let mut profiles: BTreeMap<String, String> = BTreeMap::new();
        profiles.insert(
            "m1".to_string(),
            "serve --alias \"m1\" --model \"D:\\m\\m1.gguf\"".to_string(),
        );
        let mut custom: CustomArgs = HashMap::new();
        custom.insert("llama-official".to_string(), profiles);
        let got = effective_args(&preset_engine(), "m1", None, &custom);
        assert_eq!(count(&got, |t| t == "serve"), 1);
        assert_eq!(got.first().map(String::as_str), Some("serve"));
    }

    #[test]
    fn custom_model_without_alias_rewrites_base_alias_to_model_id() {
        let eng = test_engine(
            "llama-official",
            vec!["serve", "--alias", "default", "--jinja", "--model", ""],
        );
        let mut profiles: BTreeMap<String, String> = BTreeMap::new();
        profiles.insert(
            "model-alpha".to_string(),
            r#"--model "C:\models\alpha.gguf" --ctx-size 65536"#.to_string(),
        );
        let mut custom: CustomArgs = HashMap::new();
        custom.insert("llama-official".to_string(), profiles);
        let got = effective_args(&eng, "model-alpha", None, &custom);
        let alias_val = got
            .windows(2)
            .find(|w| w[0] == "--alias")
            .map(|w| w[1].as_str());
        assert_eq!(alias_val, Some("model-alpha"));
        assert!(got.iter().any(|t| t == r"C:\models\alpha.gguf"));
        assert!(!got.iter().any(|t| t == "default"));
    }
    #[test]
    fn quoted_newline_collapsed_to_space() {
        let p = parse_custom_args("--spec-draft-model \"C:\\models\\custom models\\sample\n1.5\\dflash.gguf\" --ctx-size 8192");
        assert_eq!(p.error, None);
        let spec = p.tokens.iter().position(|t| t == "--spec-draft-model").unwrap();
        assert_eq!(
            p.tokens[spec + 1],
            "C:\\models\\custom models\\sample 1.5\\dflash.gguf"
        );
        assert!(!p.tokens.iter().any(|t| t.contains('\n') || t.contains('\r')));
    }

    #[test]
    fn extract_model_value_forms_whitespace_and_last_wins() {
        let v = |s: &[&str]| extract_model_value(&s.iter().copied().map(String::from).collect::<Vec<_>>());
        assert_eq!(v(&["--model", "a.gguf"]).as_deref(), Some("a.gguf"));
        assert_eq!(v(&["-m", "b.gguf"]).as_deref(), Some("b.gguf"));
        assert_eq!(v(&["--model=c.gguf"]).as_deref(), Some("c.gguf"));
        assert_eq!(v(&["-m=d.gguf"]).as_deref(), Some("d.gguf"));
        assert_eq!(v(&["--model", "  ", "--model", "real.gguf"]).as_deref(), Some("real.gguf"));
        assert_eq!(v(&["--model=  ", "-m", "   "]), None);
        assert_eq!(v(&["--model", "first.gguf", "--model", "last.gguf"]).as_deref(), Some("last.gguf"));
        assert_eq!(v(&["--ctx-size", "4"]), None);
    }
}
