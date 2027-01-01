fn main() {
    // Part of what tells types in a heap's file apart: how they are laid out can change with the compiler
    let rustc = std::env::var_os("RUSTC").expect("set by cargo");
    let version = std::process::Command::new(rustc).arg("-vV").output().expect("the compiler runs").stdout;
    let version = String::from_utf8(version).expect("a version is text");
    let line = |name: &str| version.lines().find_map(|l| l.strip_prefix(name)).unwrap_or_default().trim().to_owned();
    println!("cargo::rustc-env=PARAGC_RUSTC={} {}", line("release:"), line("commit-hash:"));
    println!("cargo::rustc-check-cfg=cfg(mapped)");
    println!("cargo::rustc-check-cfg=cfg(filed)");
    println!("cargo::rustc-check-cfg=cfg(paragc_share_all)");
    // Without `std` memory comes from the allocator
    if std::env::var_os("CARGO_FEATURE_STD").is_none() {
        return;
    }
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    // A heap is one stretch of memory
    if ["linux", "macos", "windows"].contains(&&*os) {
        println!("cargo::rustc-cfg=mapped");
    }
    // It can be a file
    if ["linux", "macos"].contains(&&*os) {
        println!("cargo::rustc-cfg=filed");
    }
}
