//! AVF / Microdroid 本地沙箱（Android 宿主侧，M5）。
//!
//! 链路：
//! 1. 探测：API ≥ 35 且声明 `android.software.virtualization_framework`（pKVM 设备）
//! 2. 启动：JNI → `VirtualizationManager.createVirtualMachine`（非保护 VM），
//!    payload = APK nativeLibraryDir 里的 `libavf_payload.so`（scripts/build-ndk.ps1 打包）
//! 3. 通道：payload 在 guest 内出站 TCP 连接宿主的 4569 端口（网关地址取自
//!    guest 默认路由 = 宿主侧），规避宿主 vsock API 不可用的风险
//! 4. `vm_exec` 工具经该连接发 JSON-RPC（换行分隔）给 payload 执行命令
//!
//! 不满足探测条件时工具返回明确错误，智能体应转用 `sandbox_run`（远程网关）。

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use jni::objects::{JObject, JValue};
use jni::sys::jint;
use jni::JNIEnv;
use rustagent_core::ToolRegistry;
use serde_json::json;

use crate::jni_glue::{self, jerr, with_env};

const HOST_LISTEN_PORT: u16 = 4569;
const CONNECT_WAIT_SECS: u64 = 30;

static VM_STARTED: AtomicBool = AtomicBool::new(false);

/// guest 出站连接（payload 每 3s 重试直到连上）
static GUEST_CONN: OnceLock<Arc<Mutex<Option<TcpStream>>>> = OnceLock::new();

fn conn_slot() -> &'static Arc<Mutex<Option<TcpStream>>> {
    GUEST_CONN.get_or_init(|| Arc::new(Mutex::new(None)))
}

/// 启动时调用：开启宿主监听（接受 guest 出站连接）
pub fn init_probe() {
    std::thread::Builder::new()
        .name("rustagent-vm-listen".into())
        .spawn(|| {
            let listener = match std::net::TcpListener::bind(("127.0.0.1", HOST_LISTEN_PORT)) {
                Ok(l) => l,
                Err(_) => return,
            };
            for stream in listener.incoming().flatten() {
                log::info!("AVF guest 已连入 127.0.0.1:{HOST_LISTEN_PORT}");
                *conn_slot().lock().unwrap() = Some(stream);
            }
        })
        .ok();
    // 后台探测（不阻塞 android_main）
    std::thread::spawn(|| {
        let _ = supported();
    });
}

// ---------------------------------------------------------------------------
// 探测
// ---------------------------------------------------------------------------

static SUPPORTED: AtomicBool = AtomicBool::new(false);
static PROBED: AtomicBool = AtomicBool::new(false);

/// 设备是否支持 AVF（API≥35 + FEATURE_VIRTUALIZATION_FRAMEWORK）
pub fn supported() -> bool {
    if PROBED.load(Ordering::Acquire) {
        return SUPPORTED.load(Ordering::Acquire);
    }
    let ok = with_env(move |env, act| {
        let sdk = env
            .get_static_field("android/os/Build$VERSION", "SDK_INT", "I")
            .map_err(|e| jerr(env, e))?
            .i()
            .map_err(|e| jerr(env, e))?;
        if sdk < 35 {
            return Ok(false);
        }
        let feature = env
            .new_string("android.software.virtualization_framework")
            .map_err(|e| jerr(env, e))?;
        let pm = env
            .call_method(act, "getPackageManager", "()Landroid/content/pm/PackageManager;", &[])
            .map_err(|e| jerr(env, e))?
            .l()
            .map_err(|e| jerr(env, e))?;
        let has = env
            .call_method(&pm, "hasSystemFeature", "(Ljava/lang/String;)Z", &[
                JValue::Object(&feature),
            ])
            .map_err(|e| jerr(env, e))?
            .z()
            .map_err(|e| jerr(env, e))?;
        Ok(has)
    })
    .unwrap_or(false);
    SUPPORTED.store(ok, Ordering::Release);
    PROBED.store(true, Ordering::Release);
    ok
}

// ---------------------------------------------------------------------------
// VM 生命周期（JNI）
// ---------------------------------------------------------------------------

fn native_lib_dir(env: &mut JNIEnv, act: &JObject) -> Result<String> {
    let info = env
        .call_method(act, "getApplicationInfo", "()Landroid/content/pm/ApplicationInfo;", &[])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    let dir = env
        .get_field(&info, "nativeLibraryDir", "Ljava/lang/String;")
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;
    let js = jni::objects::JString::from(dir);
    let s = env.get_string(&js).map_err(|e| jerr(env, e))?;
    Ok(s.to_string_lossy().into_owned())
}

fn ensure_vm_started(env: &mut JNIEnv, act: &JObject) -> Result<()> {
    if VM_STARTED.load(Ordering::Acquire) {
        return Ok(());
    }
    let vmm = {
        let name = env
            .new_string("virtualization")
            .map_err(|e| jerr(env, e))?
            .into();
        let v = env
            .call_method(
                act,
                "getSystemService",
                "(Ljava/lang/String;)Ljava/lang/Object;",
                &[JValue::Object(&name)],
            )
            .map_err(|e| jerr(env, e))?
            .l()
            .map_err(|e| jerr(env, e))?;
        if v.is_null() {
            return Err(anyhow!("VirtualizationManager 服务不可用（需要 Android 15+ pKVM 设备）"));
        }
        v
    };

    let lib_dir = native_lib_dir(env, act)?;
    let payload_path = format!("{lib_dir}/libavf_payload.so");

    let builder_cls = "android/system/virtualmachine/VirtualMachineConfig$Builder";
    let builder_sig = "Landroid/system/virtualmachine/VirtualMachineConfig$Builder;";

    let builder = env
        .new_object(builder_cls, "(Landroid/content/Context;)V", &[JValue::Object(act)])
        .map_err(|e| jerr(env, e))?;

    // setBinaryPath（先试绝对路径）
    let path_s = env.new_string(&payload_path).map_err(|e| jerr(env, e))?.into();
    let _ = env
        .call_method(&builder, "setBinaryPath", &format!("(Ljava/lang/String;){builder_sig}"), &[
            JValue::Object(&path_s),
        ])
        .map_err(|e| jerr(env, e))?;

    // 非保护 VM + FULL 调试级别（允许任意 payload 路径与未签名镜像）
    let _ = env
        .call_method(&builder, "setProtected", &format!("(Z){builder_sig}"), &[JValue::Bool(0)])
        .map_err(|e| jerr(env, e))?;
    let debug_level = env
        .get_static_field(
            "android/system/virtualmachine/VirtualMachineConfig",
            "DEBUG_LEVEL_FULL",
            "I",
        )
        .map_err(|e| jerr(env, e))?
        .i()
        .map_err(|e| jerr(env, e))?;
    let _ = env
        .call_method(&builder, "setDebugLevel", &format!("(I){builder_sig}"), &[
            JValue::Int(debug_level),
        ])
        .map_err(|e| jerr(env, e))?;

    let config = env
        .call_method(&builder, "build", &format!("(){builder_sig}"), &[])
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;

    let vm_name = env.new_string("rustagent-vm").map_err(|e| jerr(env, e))?.into();
    let vm = env
        .call_method(
            &vmm,
            "createVirtualMachine",
            &format!(
                "(Ljava/lang/String;Landroid/system/virtualmachine/VirtualMachineConfig;)Landroid/system/virtualmachine/VirtualMachine;"
            ),
            &[JValue::Object(&vm_name), JValue::Object(&config)],
        )
        .map_err(|e| jerr(env, e))?
        .l()
        .map_err(|e| jerr(env, e))?;

    // API 35 为 run()；兜底 start()
    let started = env.call_method(&vm, "run", "()V", &[]);
    if started.is_err() {
        env.exception_clear();
        env.call_method(&vm, "start", "()V", &[]).map_err(|e| jerr(env, e))?;
    }

    VM_STARTED.store(true, Ordering::Release);
    log::info!("AVF VM 已启动，payload: {payload_path}");
    Ok(())
}

fn wait_guest_connected(timeout: Duration) -> Result<TcpStream> {
    let start = Instant::now();
    loop {
        {
            let mut slot = conn_slot().lock().unwrap();
            if let Some(s) = slot.take() {
                return Ok(s);
            }
        }
        if start.elapsed() > timeout {
            return Err(anyhow!(
                "等待 VM 内 payload 连接超时（{CONNECT_WAIT_SECS}s）。\
                 VM 可能未启动或 payload 未运行——可用 vm_status 检查，\
                 或改用远程网关 sandbox_run"
            ));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn rpc_call(mut stream: TcpStream, method: &str, params: serde_json::Value, timeout: Duration) -> Result<serde_json::Value> {
    let id: u64 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(1);
    let req = json!({ "id": id, "method": method, "params": params });
    let mut line = req.to_string();
    line.push('\n');
    stream.set_read_timeout(Some(Duration::from_millis(200))).ok();

    // 写请求（写之前顺带把对端可能堆着的旧数据清不掉也没关系——单请求协议）
    stream.write_all(line.as_bytes())?;
    stream.flush()?;

    let deadline = Instant::now() + timeout;
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(c) => c,
        Err(e) => return Err(anyhow!("clone stream 失败: {e}")),
    });
    let mut resp_line = String::new();
    loop {
        if Instant::now() > deadline {
            return Err(anyhow!("VM 内执行超时（{}s）", timeout.as_secs()));
        }
        match reader.read_line(&mut resp_line) {
            Ok(0) => return Err(anyhow!("VM 连接已断开")),
            Ok(_) => break,
            Err(_) => {
                // 读超时轮询，直至 deadline
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    let v: serde_json::Value = serde_json::from_str(resp_line.trim())
        .map_err(|e| anyhow!("payload 响应不合法: {e}"))?;
    if v["ok"].as_bool().unwrap_or(false) {
        Ok(v["result"].clone())
    } else {
        Err(anyhow!("VM 内错误: {}", v["error"].as_str().unwrap_or("未知")))
    }
}

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------

struct VmStatusTool;
struct VmExecTool;

pub fn register_all(reg: &mut ToolRegistry) {
    reg.register(Arc::new(VmStatusTool));
    reg.register(Arc::new(VmExecTool));
}

#[async_trait]
impl rustagent_core::Tool for VmStatusTool {
    fn name(&self) -> &str {
        "vm_status"
    }
    fn description(&self) -> &str {
        "查看本地 AVF 虚拟机沙箱状态（设备支持性/VM 启动/连接）"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}, "required": []})
    }
    async fn execute(&self, _args: &str) -> Result<String> {
        if !supported() {
            return Ok(json!({
                "avf_supported": false,
                "note": "本设备不支持 AVF（需要 Android 15+ 与 pKVM，如 Pixel 8/9）。请改用远程网关 sandbox_run"
            })
            .to_string());
        }
        let started = VM_STARTED.load(Ordering::Acquire);
        let connected = conn_slot().lock().unwrap().is_some();
        Ok(json!({ "avf_supported": true, "vm_started": started, "guest_connected": connected }).to_string())
    }
}

#[async_trait]
impl rustagent_core::Tool for VmExecTool {
    fn name(&self) -> &str {
        "vm_exec"
    }
    fn description(&self) -> &str {
        "在设备端 AVF microVM（Microdroid）中隔离执行命令——不可信代码的本地沙箱"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "program": {"type": "string", "description": "可执行文件/命令"},
                "args": {"type": "array", "items": {"type": "string"}},
                "input": {"type": "string", "description": "stdin 内容"},
                "timeout_s": {"type": "integer", "description": "默认 60"}
            },
            "required": ["program"]
        })
    }
    async fn execute(&self, args: &str) -> Result<String> {
        if !supported() {
            return Err(anyhow!(
                "本设备不支持 AVF（需要 Android 15+ pKVM）。请改用远程网关工具 sandbox_run"
            ));
        }
        let v: serde_json::Value = serde_json::from_str(args).map_err(|e| anyhow!("{e}"))?;
        let program = v["program"]
            .as_str()
            .ok_or_else(|| anyhow!("缺少 program"))?
            .to_string();
        let cmd_args: Vec<String> = v["args"]
            .as_array()
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();
        let input = v["input"].as_str().unwrap_or("").to_string();
        let timeout_s = v["timeout_s"].as_u64().unwrap_or(60).min(300);

        // 1) 确保 VM 已启动（JNI，阻塞 → spawn_blocking）
        {
            let ensure = || {
                with_env(move |env, act| ensure_vm_started(env, act))
            };
            let h = tokio::task::spawn_blocking(ensure)
                .await
                .map_err(|e| anyhow!("{e}"))?;
            h.map_err(|e| anyhow!("启动 VM 失败: {e:#}"))?;
        }

        // 2) 等 guest 连入并 RPC
        let stream = tokio::task::spawn_blocking(|| wait_guest_connected(Duration::from_secs(CONNECT_WAIT_SECS)))
            .await
            .map_err(|e| anyhow!("{e}"))??;

        let result = tokio::task::spawn_blocking(move || {
            rpc_call(
                stream,
                "exec",
                json!({
                    "program": program,
                    "args": cmd_args,
                    "input": input,
                    "timeout_ms": timeout_s * 1000,
                }),
                Duration::from_secs(timeout_s + 10),
            )
        })
        .await
        .map_err(|e| anyhow!("{e}"))??;

        Ok(result.to_string())
    }
}
