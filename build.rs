fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }
    let Some(rc) = find_rc_exe() else {
        println!("cargo:warning=rc.exe not found (Windows SDK); skipping embedded icon");
        return;
    };
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let out_dir = std::env::var("OUT_DIR").unwrap();
    let icon = format!("{manifest_dir}\\assets\\icons\\rust-serve.ico");
    let rc_file = format!("{out_dir}\\rust-serve.rc");
    let res_file = format!("{out_dir}\\rust-serve.res");
    let icon_fwd = icon.replace('\\', "/");
    std::fs::write(&rc_file, format!("1 ICON \"{icon_fwd}\"\n")).unwrap();
    let status = std::process::Command::new(&rc)
        .args(["/nologo", "/fo", &res_file, &rc_file])
        .status()
        .unwrap();
    assert!(status.success(), "rc.exe failed to compile icon resource");
    println!("cargo:rustc-link-arg-bins={res_file}");
    println!("cargo:rerun-if-changed=assets/icons/rust-serve.ico");
    println!("cargo:rerun-if-changed=build.rs");
}

fn find_rc_exe() -> Option<String> {
    if let Ok(rc) = std::env::var("RC") {
        if std::path::Path::new(&rc).is_file() {
            return Some(rc);
        }
    }
    let kits = std::path::Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<_> = std::fs::read_dir(kits)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .collect();
    versions.sort_by_key(|e| std::cmp::Reverse(e.path()));
    for entry in versions {
        for arch in ["x64", "x86"] {
            let candidate = entry.path().join(arch).join("rc.exe");
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}
