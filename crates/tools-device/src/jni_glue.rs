//! JNI 胶水层（仅 Android）。
//!
//! 设计：一个常驻「JNI 服务线程」（先 `Looper.prepare()`，使其可弹 Toast），
//! 所有 JNI 调用经由 [`with_env`] 串行投递到该线程执行——既避免多线程
//! attach/detach 抖动，也让 Toast 等 UI 相关 API 有合法的线程环境。

use std::sync::mpsc::Sender;
use std::sync::OnceLock;

use anyhow::{anyhow, Context, Result};
use jni::objects::{GlobalRef, JObject};
use jni::sys::jobject;
use jni::{JNIEnv, JavaVM};

type Job = Box<dyn FnOnce(&mut JNIEnv, &JObject) + Send>;

/// 裸指针的 Send 包装（仅用于把 AndroidApp 的 JNI 指针送进服务线程）
struct SendPtr(*mut std::ffi::c_void);
unsafe impl Send for SendPtr {}

struct JniService {
    vm: JavaVM,
    activity: GlobalRef,
    tx: Sender<Job>,
}

static SERVICE: OnceLock<JniService> = OnceLock::new();

/// 在 `android_main` 早期调用一次
pub fn init(app: &android_activity::AndroidApp) -> Result<()> {
    // SAFETY: vm_as_ptr/activity_as_ptr 由 android-activity 提供有效的 JNI 指针。
    // Box 包一层：2021 edition 精确捕获会把单字段结构体的移动降级为字段捕获
    // （裸指针不 Send），Box 让闭包捕获的是 Send 的 Box<SendPtr> 本身。
    let vm_ptr = Box::new(SendPtr(app.vm_as_ptr()));
    let act_ptr = Box::new(SendPtr(app.activity_as_ptr()));
    let (tx, rx) = std::sync::mpsc::channel::<Job>();

    let vm = unsafe { JavaVM::from_raw(vm_ptr.0.cast()) }.context("获取 JavaVM 失败")?;

    // 在 android_main 线程创建 activity 的全局引用（attach 当前线程拿 env）
    let mut guard = vm.attach_current_thread().context("attach 失败")?;
    let activity_obj = unsafe { JObject::from_raw(act_ptr.0 as jobject) };
    let activity = (&mut *guard)
        .new_global_ref(&activity_obj)
        .context("创建全局引用失败")?;
    drop(guard); // detach android_main 线程（GlobalRef 不受影响）

    let act_ref = activity.clone();
    std::thread::Builder::new()
        .name("rustagent-jni".into())
        .spawn(move || {
            let vm = match unsafe { JavaVM::from_raw(vm_ptr.0.cast()) } {
                Ok(v) => v,
                Err(_) => return,
            };
            let mut guard = match vm.attach_current_thread() {
                Ok(g) => g,
                Err(_) => return,
            };
            let env = &mut *guard;
            let act: &JObject = act_ref.as_obj();

            // 本线程具备 Looper → 可弹 Toast
            if let Ok(looper) = env.find_class("android/os/Looper") {
                let _ = env.call_static_method(looper, "prepare", "()V", &[]);
                let _ = env.exception_clear();
            }

            for job in rx.iter() {
                job(env, act);
            }
        })
        .context("启动 JNI 服务线程失败")?;

    let _ = SERVICE.set(JniService { vm, activity, tx });
    Ok(())
}

/// JNI 服务线程的 JavaVM（供 AVF 等其他模块使用）
pub fn vm() -> Option<&'static JavaVM> {
    SERVICE.get().map(|s| &s.vm)
}

/// 在 JNI 服务线程上执行闭包（阻塞等待结果）
pub fn with_env<T: Send + 'static>(
    f: impl FnOnce(&mut JNIEnv, &JObject) -> Result<T> + Send + 'static,
) -> Result<T> {
    let service = SERVICE.get().ok_or_else(|| anyhow!("JNI 服务未初始化"))?;
    let (tx, rx) = std::sync::mpsc::sync_channel::<Result<T>>(1);
    service
        .tx
        .send(Box::new(move |env, act| {
            // 出错时清掉挂起的 Java 异常，避免污染后续调用
            let r = f(env, act).inspect_err(|_| {
                let _ = env.exception_clear();
            });
            let _ = tx.send(r);
        }))
        .map_err(|_| anyhow!("JNI 服务线程已退出"))?;
    rx.recv().map_err(|_| anyhow!("JNI 服务无响应"))?
}

/// JNI 错误统一转换（含异常清理）
pub fn jerr(env: &mut JNIEnv, e: jni::errors::Error) -> anyhow::Error {
    let _ = env.exception_clear();
    anyhow!("JNI: {e}")
}
