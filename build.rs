fn main() {
    // Part of what tells types in a heap's file apart: how they are laid out can change with the compiler
    let rustc = std::env::var_os("RUSTC").expect("set by cargo");
    let version = std::process::Command::new(rustc).arg("-vV").output().expect("the compiler runs").stdout;
    let version = String::from_utf8(version).expect("a version is text");
    let line = |name: &str| version.lines().find_map(|l| l.strip_prefix(name)).unwrap_or_default().trim().to_owned();
    println!("cargo::rustc-env=PARAGC_RUSTC={} {}", line("release:"), line("commit-hash:"));
    println!("cargo::rustc-check-cfg=cfg(mapped)");
    println!("cargo::rustc-check-cfg=cfg(paragc_share_all)");
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "linux" || os == "macos") {
        println!("cargo::rustc-cfg=mapped");
    }
}
