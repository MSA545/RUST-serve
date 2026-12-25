use crate::config::HardwareGate;

/// max compute_cap across semua GPU terpasang, None kalau nvidia-smi gak ada.
pub fn max_compute_cap() -> Option<f64> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=compute_cap", "--format=csv,noheader"])
        .creation_flags(crate::engine::CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let mut max = 0.0f64;
    let mut any = false;
    for line in s.lines() {
        if let Ok(v) = line.trim().parse::<f64>() {
            if v > max {
                max = v;
            }
            any = true;
        }
    }
    if any { Some(max) } else { None }
}

/// Engine eligible kalau gak ada gate, atau cap >= min_compute_cap.
pub fn gate_ok(gate: Option<&HardwareGate>, cap: Option<f64>) -> bool {
    match gate {
        None => true,
        Some(g) => cap.is_some_and(|c| c >= g.min_compute_cap),
    }
}
