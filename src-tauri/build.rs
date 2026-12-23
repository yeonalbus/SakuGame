fn main() {
    println!("cargo:rerun-if-changed=icons");
    println!("cargo:rerun-if-changed=icons/icon.ico");
    println!("cargo:rerun-if-changed=icons/icon.png");
    println!("cargo:rerun-if-changed=icons/32x32.png");
    println!("cargo:rerun-if-changed=icons/128x128.png");
    println!("cargo:rerun-if-changed=icons/128x128@2x.png");
    tauri_build::build();
    // Tauri 默认仅给 bin 嵌入 resource.lib（含 Common-Controls v6 清单）；
    // tray-icon / muda 依赖 v6 入口，为测试目标同样链接 resource.lib，避免 Windows 下 0xc0000139。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        if let Ok(out_dir) = std::env::var("OUT_DIR") {
            let res_lib = std::path::Path::new(&out_dir).join("resource.lib");
            if res_lib.exists() {
                println!("cargo:rustc-link-arg-tests={}", res_lib.display());
            }
        }
    }
}
