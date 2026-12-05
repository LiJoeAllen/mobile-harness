//! rustagent-tools-device —— Android 原生能力工具集。
//!
//! - [`jni_glue`]：JNI 服务线程（Looper 化，可弹 Toast）
//! - [`native`]：各能力的 JNI 实现
//! - [`tools`]：包装为 [`rustagent_core::Tool`]（桌面 stub 报错）
//! - [`avf`]：AVF/Microdroid 本地沙箱宿主集成（Android 15+，M5）

#[cfg(target_os = "android")]
pub mod avf;
#[cfg(target_os = "android")]
pub mod jni_glue;
#[cfg(target_os = "android")]
pub mod native;

pub mod tools;

/// Android 启动时调用：初始化 JNI 服务线程 + 沉浸式全屏
#[cfg(target_os = "android")]
pub fn init_with_app(app: &android_activity::AndroidApp) -> anyhow::Result<()> {
    jni_glue::init(app)?;
    avf::init_probe();
    let _ = jni_glue::with_env(|env, act| native::set_immersive(env, act));
    Ok(())
}

/// 注册全部设备工具（桌面为 stub，报错文案一致）
pub fn register_all(reg: &mut rustagent_core::ToolRegistry) {
    tools::register_all(reg);
    #[cfg(target_os = "android")]
    avf::register_all(reg);
}
