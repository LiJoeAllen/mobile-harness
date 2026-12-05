//! MobileHarness —— Android 原生智能体。
//!
//! 全 Rust 技术栈：
//! - UI：egui（eframe，android-native-activity glue）
//! - 智能体：[`harness_core`]（LLM SSE 流式 + 工具循环）
//! - 沙箱：远程 microsandbox 网关 / 设备端 AVF Microdroid microVM

pub mod platform;
pub mod ui;

#[cfg(target_os = "android")]
use android_activity::AndroidApp;

/// Android 入口（cargo-apk / NativeActivity glue 调用）
#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: AndroidApp) {
    platform::android_entry(app);
}

/// 桌面入口（Windows/Linux/macOS），UI 快速迭代用
pub fn run_desktop() {
    #[cfg(not(target_os = "android"))]
    platform::desktop_entry();
}
