//! Line-edit engines.toml tanpa parse ulang (komentar & formatting aman).

/// Replace/insert satu field di blok `[[engines]]` milik `name` dlm engines.toml (line edit, komentar aman).
fn toml_line_is_key(line: &str, key: &str) -> bool {
    let Some((k, _)) = line.split_once('=') else { return false };
    k.trim() == key
}

static CFG_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Replace/insert satu atau beberapa field di blok `[[engines]]` milik `name` dlm engines.toml
/// (line edit, komentar & formatting aman) secara atomik dan diserialisasi via `CFG_WRITE_LOCK`.
pub(crate) fn set_toml_fields(
    cfg_path: &std::path::Path,
    name: &str,
    fields: &[(&str, toml::Value)],
) -> Result<(), String> {
    if fields.is_empty() {
        return Ok(());
    }
    let _guard = crate::locks::lock_recover(&CFG_WRITE_LOCK);
    let txt = std::fs::read_to_string(cfg_path).map_err(|e| format!("read {}: {e}", cfg_path.display()))?;
    let crlf = txt.contains("\r\n");
    let nl = if crlf { "\r\n" } else { "\n" };
    let rendered: Vec<(&str, String)> = fields
        .iter()
        .map(|(k, v)| (*k, format!("{} = {}", k, v)))
        .collect();
    let mut out: Vec<String> = Vec::new();
    let mut buf: Vec<String> = Vec::new();
    let mut in_block = false;
    let mut in_any = false;
    let mut done = false;
    let flush = |buf: &mut Vec<String>, out: &mut Vec<String>| {
        if let Some(name_pos) = buf.iter().position(|b| toml_line_is_key(b, "name")) {
            let mut insert_at = name_pos + 1;
            for (k, line) in &rendered {
                if !buf.iter().any(|b| toml_line_is_key(b, k)) {
                    buf.insert(insert_at, line.clone());
                    insert_at += 1;
                }
            }
        }
        out.append(buf);
    };
    for l in txt.lines() {
        let t = l.trim();
        if t.starts_with('[') {
            if in_block && !done {
                flush(&mut buf, &mut out);
                done = true;
            }
            in_block = false;
            in_any = t == "[[engines]]";
            out.push(l.to_string());
            continue;
        }
        if in_any && !in_block && toml_line_is_key(l, "name") {
            let v = l
                .split_once('=')
                .map(|(_, v)| v.trim().trim_matches(|c| c == '"' || c == '\''))
                .unwrap_or("");
            if v == name {
                in_block = true;
                buf.push(l.to_string());
                continue;
            }
        }
        if in_block {
            if let Some((_, line)) = rendered.iter().find(|(k, _)| toml_line_is_key(l, k)) {
                buf.push(line.clone());
            } else {
                buf.push(l.to_string());
            }
            continue;
        }
        out.push(l.to_string());
    }
    if in_block && !done {
        flush(&mut buf, &mut out);
        done = true;
    }
    if !done {
        return Err(format!("engine '{name}' not found in {}", cfg_path.display()));
    }
    let mut new_txt = out.join(nl);
    if txt.ends_with('\n') {
        new_txt.push_str(nl);
    }
    let _ = toml::from_str::<toml::Value>(&new_txt)
        .map_err(|e| format!("set fields for '{name}' would produce invalid TOML: {e}"))?;
    let tmp = cfg_path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, &new_txt).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, cfg_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {} -> {}: {e}", tmp.display(), cfg_path.display())
    })?;
    Ok(())
}

/// Replace/insert satu field di blok `[[engines]]` milik `name` dlm engines.toml (line edit, komentar aman).
/// Nilai dirender via `toml::Value` agar escaping selalu valid; hasil divalidasi
/// sebelum ditulis atomik (temp file + rename). Gagal = `Err`, tidak diam-diam.
pub(crate) fn set_toml_field(cfg_path: &std::path::Path, name: &str, key: &str, value: &toml::Value) -> Result<(), String> {
    set_toml_fields(cfg_path, name, &[(key, value.clone())])
}

fn toml_bracket_delta(s: &str) -> i32 {
    let mut delta = 0_i32;
    let mut in_dquote = false;
    let mut in_squote = false;
    let mut escaped = false;
    for c in s.chars() {
        if in_dquote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_dquote = false;
            }
        } else if in_squote {
            if c == '\'' {
                in_squote = false;
            }
        } else {
            match c {
                '#' => break,
                '"' => in_dquote = true,
                '\'' => in_squote = true,
                '[' => delta += 1,
                ']' => delta -= 1,
                _ => {}
            }
        }
    }
    delta
}

/// Replace/insert satu top-level field (sebelum header `[section]` pertama) di engines.toml
/// (line edit, komentar & formatting aman) secara atomik via `CFG_WRITE_LOCK`.
pub(crate) fn set_top_level_field(
    cfg_path: &std::path::Path,
    key: &str,
    value: &toml::Value,
) -> Result<(), String> {
    let _guard = crate::locks::lock_recover(&CFG_WRITE_LOCK);
    let txt = std::fs::read_to_string(cfg_path).map_err(|e| format!("read {}: {e}", cfg_path.display()))?;
    let crlf = txt.contains("\r\n");
    let nl = if crlf { "\r\n" } else { "\n" };
    let rendered = format!("{key} = {value}");
    let mut out: Vec<String> = Vec::new();
    let mut in_top = true;
    let mut replaced = false;
    let mut skip_depth: i32 = 0;
    for l in txt.lines() {
        if skip_depth > 0 {
            skip_depth = (skip_depth + toml_bracket_delta(l)).max(0);
            continue;
        }
        if in_top {
            let t = l.trim();
            if t.starts_with('[') {
                if !replaced {
                    out.push(rendered.clone());
                    replaced = true;
                }
                in_top = false;
                out.push(l.to_string());
                continue;
            }
            if toml_line_is_key(l, key) {
                out.push(rendered.clone());
                replaced = true;
                if let Some((_, rhs)) = l.split_once('=') {
                    skip_depth = toml_bracket_delta(rhs).max(0);
                }
                continue;
            }
        }
        out.push(l.to_string());
    }
    if !replaced {
        out.push(rendered);
    }
    let mut new_txt = out.join(nl);
    if txt.ends_with('\n') {
        new_txt.push_str(nl);
    }
    let _ = toml::from_str::<toml::Value>(&new_txt)
        .map_err(|e| format!("set top-level '{key}' would produce invalid TOML: {e}"))?;
    let tmp = cfg_path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, &new_txt).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, cfg_path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {} -> {}: {e}", tmp.display(), cfg_path.display())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_toml(name: &str, content: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "rust-serve-toml-edit-{}-{}.toml",
            std::process::id(),
            name
        ));
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn set_toml_fields_replaces_and_inserts_preserving_comments_and_crlf() {
        let orig = "# header comment\r\n[[engines]]\r\nname = \"llama-official\"\r\ncmd = \"CHANGE-ME\"\r\nenabled = false\r\n# trailing comment\r\n";
        let p = temp_toml("replace_insert", orig);
        set_toml_fields(
            &p,
            "llama-official",
            &[
                ("cmd", toml::Value::String("C:\\llama\\llama.exe".into())),
                ("enabled", toml::Value::Boolean(true)),
                ("version", toml::Value::String("b13689".into())),
            ],
        )
        .unwrap();
        let updated = std::fs::read_to_string(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert!(updated.contains("# header comment\r\n"));
        assert!(updated.contains("# trailing comment\r\n"));
        assert!(updated.contains("version = \"b13689\"\r\n"));
        assert!(updated.contains("enabled = true\r\n"));
        let parsed: toml::Value = toml::from_str(&updated).unwrap();
        let eng = &parsed["engines"][0];
        assert_eq!(eng["cmd"].as_str(), Some("C:\\llama\\llama.exe"));
        assert_eq!(eng["enabled"].as_bool(), Some(true));
        assert_eq!(eng["version"].as_str(), Some("b13689"));
    }

    #[test]
    fn set_toml_fields_unknown_engine_errors() {
        let orig = "[[engines]]\nname = \"llama-official\"\ncmd = \"CHANGE-ME\"\n";
        let p = temp_toml("unknown", orig);
        let err = set_toml_fields(
            &p,
            "missing-engine",
            &[("enabled", toml::Value::Boolean(true))],
        )
        .unwrap_err();
        let _ = std::fs::remove_file(&p);
        assert!(err.contains("missing-engine"));
    }

    #[test]
    fn set_top_level_field_inserts_before_first_section_and_loads_config() {
        let orig = "# header\r\n\r\n[router]\r\nport = 8090\r\n\r\n[[engines]]\r\nname = \"llama-official\"\r\ncmd = \"CHANGE-ME\"\r\nport = 9931\r\nenabled = false\r\n";
        let p = temp_toml("top_insert", orig);
        let val = toml::Value::Array(vec![
            toml::Value::String("D:\\models".into()),
            toml::Value::String("E:\\llm\\gguf".into()),
        ]);
        set_top_level_field(&p, "scan_roots", &val).unwrap();
        let cfg = crate::config::Config::load(&p).unwrap();
        let updated = std::fs::read_to_string(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(cfg.scan_roots, vec!["D:\\models", "E:\\llm\\gguf"]);
        assert!(updated.contains("# header\r\n"));
        assert!(updated.contains("[router]\r\n"));
    }

    #[test]
    fn set_top_level_field_replaces_multiline_array() {
        let orig = "# keep\nscan_roots = [\n  \"D:\\\\models[1]\",\n  \"E:\\\\old\",\n]\n\n[router]\nport = 8090\n\n[[engines]]\nname = \"llama-official\"\ncmd = \"CHANGE-ME\"\nport = 9931\nenabled = false\n";
        let p = temp_toml("top_replace_multiline", orig);
        let val = toml::Value::Array(vec![
            toml::Value::String("D:\\models[1]".into()),
            toml::Value::String("F:\\new".into()),
        ]);
        set_top_level_field(&p, "scan_roots", &val).unwrap();
        let cfg = crate::config::Config::load(&p).unwrap();
        let updated = std::fs::read_to_string(&p).unwrap();
        let _ = std::fs::remove_file(&p);
        assert_eq!(cfg.scan_roots, vec!["D:\\models[1]", "F:\\new"]);
        assert!(updated.contains("# keep\n"));
        assert!(!updated.contains("E:\\\\old"));
    }
}
