fn main() {
    println!("cargo::rustc-check-cfg=cfg(mapped)");
    println!("cargo::rustc-check-cfg=cfg(paragc_share_all)");
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "linux" || os == "macos") {
        println!("cargo::rustc-cfg=mapped");
    }
}
