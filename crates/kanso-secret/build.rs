//! macOS：把 `swift/otp.swift` 编译成静态库。CryptoKit 只有 Swift 接口，Rust 无法直接调用。

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=swift/otp.swift");
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").expect("cargo 提供 OUT_DIR"));
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        _ => "x86_64",
    };
    let version = env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "14.0".to_owned());
    let status = Command::new("xcrun")
        .args(["--sdk", "macosx", "swiftc"])
        .args(["-O", "-wmo", "-parse-as-library", "-swift-version", "5"])
        .args(["-emit-library", "-static", "-module-name", "KansoOtp"])
        .args(["-target", &format!("{arch}-apple-macosx{version}")])
        .arg("-o")
        .arg(out.join("libkanso_otp.a"))
        .arg("swift/otp.swift")
        .status()
        .expect("需要 Xcode 或命令行工具里的 swiftc");
    assert!(status.success(), "编译 swift/otp.swift 失败");

    println!("cargo:rustc-link-search=native={}", out.display());
    println!("cargo:rustc-link-lib=static=kanso_otp");
    // Swift 运行时随系统提供（/usr/lib/swift），链接时要能找到 SDK 与工具链里的桩文件。
    let sdk = xcrun(&["--sdk", "macosx", "--show-sdk-path"]);
    println!("cargo:rustc-link-search=native={sdk}/usr/lib/swift");
    let swiftc = PathBuf::from(xcrun(&["--sdk", "macosx", "--find", "swiftc"]));
    if let Some(usr) = swiftc.parent().and_then(|bin| bin.parent()) {
        println!(
            "cargo:rustc-link-search=native={}/lib/swift/macosx",
            usr.display()
        );
    }
}

fn xcrun(args: &[&str]) -> String {
    let out = Command::new("xcrun")
        .args(args)
        .output()
        .expect("需要 xcrun");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}
