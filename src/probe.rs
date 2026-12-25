//! Binary `--version` probing, tag/build parsing, and `(path, mtime, size)` probe cache.

use std::collections::HashMap;
use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const PROBE_TIMEOUT: Duration = Duration::from_secs(4);

/// Parse the first `build <digits>` occurrence from `--version` output (stdout/stderr).
pub fn parse_build_from_version_output(text: &str) -> Option<u32> {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("build") {
        let start = pos + rel;
        let after = start + 5;
        pos = after;
        if start > 0 && bytes[start - 1].is_ascii_alphanumeric() {
            continue;
        }
        let mut idx = after;
        if idx >= bytes.len() || !matches!(bytes[idx], b' ' | b'\t' | b':') {
            continue;
        }
        while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t' | b':') {
            idx += 1;
        }
        let dstart = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx > dstart {
            if let Ok(n) = lower[dstart..idx].parse::<u32>() {
                return Some(n);
            }
        }
    }
    None
}

/// Parse a llama.cpp build number from a GitHub release tag or folder name
/// (e.g. `b13689`, `prism-b12389`, `prism-b12389-d9963a7`, `llama-b13683-bin-win-...`).
pub fn parse_build_from_tag(tag: &str) -> Option<u32> {
    let lower = tag.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'b' {
            let boundary_before = i == 0 || matches!(bytes[i - 1], b'-' | b'_' | b'/' | b'\\' | b' ');
            if boundary_before {
                let dstart = i + 1;
                let mut dend = dstart;
                while dend < bytes.len() && bytes[dend].is_ascii_digit() {
                    dend += 1;
                }
                let boundary_after = dend == bytes.len() || !bytes[dend].is_ascii_alphanumeric();
                if dend > dstart && boundary_after {
                    if let Ok(n) = lower[dstart..dend].parse::<u32>() {
                        return Some(n);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Canonical persisted version string for a probed build number.
pub fn normalize_build(build: u32) -> String {
    format!("b{build}")
}

/// Expected executable basename for a llama.cpp engine.
pub fn exe_name_for_engine(engine_name: &str) -> &'static str {
    if engine_name.to_ascii_lowercase().contains("prism") {
        "llama-server.exe"
    } else {
        "llama.exe"
    }
}

/// Run `<exe> --version` hidden (`CREATE_NO_WINDOW`) with a bounded timeout and parse `build <N>`.
pub fn probe_build(exe: &Path) -> Option<u32> {
    if !exe.is_file() {
        return None;
    }
    let mut cmd = Command::new(exe);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(crate::engine::CREATE_NO_WINDOW);
    let mut child = cmd.spawn().ok()?;

    let out_handle = child.stdout.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });
    let err_handle = child.stderr.take().map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = s.read_to_end(&mut buf);
            buf
        })
    });

    let deadline = Instant::now() + PROBE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };

    let stdout = out_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = err_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    let status = status?;
    let mut combined = String::from_utf8_lossy(&stdout).into_owned();
    if !stderr.is_empty() {
        combined.push('\n');
        combined.push_str(&String::from_utf8_lossy(&stderr));
    }
    if !status.success() && !combined.to_ascii_lowercase().contains("build ") {
        return None;
    }
    parse_build_from_version_output(&combined)
}

#[derive(Default, Debug)]
pub struct ProbeCache {
    entries: HashMap<(PathBuf, SystemTime, u64), u32>,
}

impl ProbeCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Probe `exe`, caching successful results keyed by `(canonical_path, mtime, len)`.
    /// Failures (`None`) are never cached.
    pub fn probe_cached(&mut self, exe: &Path) -> Option<u32> {
        let meta = std::fs::metadata(exe).ok()?;
        let mtime = meta.modified().ok()?;
        let len = meta.len();
        let canon = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
        let key = (canon, mtime, len);
        if let Some(&v) = self.entries.get(&key) {
            return Some(v);
        }
        let build = probe_build(exe)?;
        self.entries.insert(key, build);
        Some(build)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_output_cases() {
        assert_eq!(parse_build_from_version_output("version: 13689 (build 13689)"), Some(13689));
        assert_eq!(
            parse_build_from_version_output("build 12389, commit d9963a723\n"),
            Some(12389)
        );
        assert_eq!(parse_build_from_version_output("rebuild 999\nbuild 42"), Some(42));
        assert_eq!(parse_build_from_version_output("no version here"), None);
    }

    #[test]
    fn parse_tag_cases() {
        assert_eq!(parse_build_from_tag("b13689"), Some(13689));
        assert_eq!(parse_build_from_tag("prism-b12389"), Some(12389));
        assert_eq!(parse_build_from_tag("prism-b12389-d9963a7"), Some(12389));
        assert_eq!(parse_build_from_tag("llama-b13683-bin-win-cuda-13.5-x64"), Some(13683));
        assert_eq!(parse_build_from_tag("v2.0"), None);
        assert_eq!(parse_build_from_tag("b12x"), None);
    }

    #[test]
    fn normalize_and_exe_name() {
        assert_eq!(normalize_build(13689), "b13689");
        assert_eq!(exe_name_for_engine("llama-official"), "llama.exe");
        assert_eq!(exe_name_for_engine("llama-prismml"), "llama-server.exe");
        assert_eq!(exe_name_for_engine("PRISM-fork"), "llama-server.exe");
    }

    #[test]
    fn probe_cache_does_not_cache_missing_file() {
        let mut cache = ProbeCache::new();
        let missing = Path::new("Z:\\__nonexistent_rust_serve_probe_test__\\llama.exe");
        assert_eq!(cache.probe_cached(missing), None);
        assert!(cache.entries.is_empty());
    }
}
