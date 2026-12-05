//! 平台启动、tokio 全局 runtime、日志初始化。

use std::sync::OnceLock;

use tokio::runtime::Runtime;

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

/// 全局 tokio runtime：UI 线程不阻塞，所有异步工作（LLM 流式、工具执行、
/// 沙箱 RPC）都丢进这里。
pub fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .thread_name("harness-rt")
            .build()
            .expect("构建 tokio runtime 失败")
    })
}

pub fn init_logging() {
    #[cfg(target_os = "android")]
    {
        let _ = android_logger::init_once(
            android_logger::Config::default()
                .with_max_level(log::LevelFilter::Info)
                .with_tag("mobileharness"),
        );
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
            .try_init();
    }
}

#[cfg(target_os = "android")]
static ANDROID_APP: OnceLock<android_activity::AndroidApp> = OnceLock::new();

/// 全局 AndroidApp（UI/工具层读取数据目录、初始化 JNI 用）
#[cfg(target_os = "android")]
pub fn android_app() -> Option<&'static android_activity::AndroidApp> {
    ANDROID_APP.get()
}

/// App 私有数据目录
pub fn data_dir() -> std::path::PathBuf {
    #[cfg(target_os = "android")]
    {
        android_app()
            .and_then(|a| a.internal_data_path())
            .unwrap_or_else(std::path::PathBuf::new)
    }
    #[cfg(not(target_os = "android"))]
    {
        std::env::current_dir()
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join("data")
    }
}

#[cfg(target_os = "android")]
pub fn android_entry(app: android_activity::AndroidApp) {
    init_logging();
    log::info!("MobileHarness android_main 启动");

    if let Err(e) = harness_tools_device::init_with_app(&app) {
        log::error!("JNI 初始化失败: {e:#}");
    }
    let _ = ANDROID_APP.set(app);

    eframe::run_native(
        "MobileHarness",
        eframe::NativeOptions {
            android_app: Some(ANDROID_APP.get().expect("app").clone()),
            renderer: eframe::Renderer::Glow,
            ..Default::default()
        },
        Box::new(|cc| Ok(Box::new(crate::ui::App::new(cc)))),
    )
    .expect("eframe 启动失败");
}

#[cfg(not(target_os = "android"))]
pub fn desktop_entry() {
    init_logging();
    log::info!("MobileHarness 桌面模式启动");

    eframe::run_native(
        "MobileHarness (desktop)",
        eframe::NativeOptions {
            viewport: egui_viewport(),
            renderer: eframe::Renderer::Glow,
            ..Default::default()
        },
        Box::new(|cc| Ok(Box::new(crate::ui::App::new(cc)))),
    )
    .expect("eframe 启动失败");
}

#[cfg(not(target_os = "android"))]
fn egui_viewport() -> eframe::egui::ViewportBuilder {
    eframe::egui::ViewportBuilder::default().with_inner_size([420.0, 780.0])
}
