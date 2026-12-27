fn main() {
    // Rust's ARCH is just "arm" even for ARMv6. Never upgrade those builds to ARMv7.
    // Rust 的 ARCH 无法区分 ARMv6 和 ARMv7，按构建目标精确识别发布平台。
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(agent_armv7)");
    if std::env::var("TARGET").as_deref() == Ok("armv7-unknown-linux-musleabihf") {
        println!("cargo:rustc-cfg=agent_armv7");
    }
}
