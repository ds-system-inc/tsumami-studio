fn main() {
    // ScreenCaptureKit(画面の取り込み)は macOS 12.3 以降にしかないので弱リンクにする.
    // 古い macOS でも起動でき、取り込みは xcap に戻る(crates/engine/src/video/screen)
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }
    tauri_build::build()
}
