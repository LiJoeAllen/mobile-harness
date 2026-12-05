//! rustagent-msb-gateway —— 宿主侧沙箱网关。
//!
//! 跑在有硬件虚拟化的机器上（Windows WHP / Linux KVM / macOS Apple Silicon），
//! 用 microsandbox Rust SDK 管理 microVM；手机 App 通过 HTTP 调用。
//!
//! ```text
//! cargo run -p rustagent-msb-gateway -- --port 8765 --token my-secret
//! ```
//!
//! 端点：
//! - `GET  /v1/health`                       → 存活检查
//! - `POST /v1/sandboxes`                    → 创建沙箱 {image, cpus, memory_mb, ttl_s}
//! - `POST /v1/sandboxes/{name}/exec`        → 执行命令 {program, args}
//! - `DELETE /v1/sandboxes/{name}`           → 停止并移除沙箱

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use microsandbox::Sandbox;
use serde::{Deserialize, Serialize};

struct AppState {
    token: Option<String>,
    live: Mutex<HashMap<String, Arc<Sandbox>>>,
}

#[derive(Deserialize)]
struct CreateReq {
    #[serde(default = "default_image")]
    image: String,
    #[serde(default)]
    cpus: Option<u8>,
    /// MiB
    #[serde(default)]
    memory_mb: Option<u32>,
    /// 秒；到期网关自动 stop
    #[serde(default = "default_ttl")]
    ttl_s: u64,
}

fn default_image() -> String {
    "python".into()
}
fn default_ttl() -> u64 {
    600
}

#[derive(Serialize)]
struct CreateResp {
    name: String,
    image: String,
    ttl_s: u64,
}

#[derive(Deserialize)]
struct ExecReq {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    /// 秒；默认 120
    #[serde(default = "default_exec_timeout")]
    timeout_s: u64,
}

fn default_exec_timeout() -> u64 {
    120
}

#[derive(Serialize)]
struct ExecResp {
    name: String,
    stdout: String,
    stderr: String,
    note: String,
}

fn rand_suffix() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{:x}", t & 0xffff_ffff)
}

fn err_json(status: StatusCode, msg: impl Into<String>) -> axum::response::Response {
    (status, Json(serde_json::json!({ "error": msg.into() }))).into_response()
}

fn check_auth(state: &AppState, headers: &HeaderMap) -> Result<(), axum::response::Response> {
    if let Some(expect) = &state.token {
        let ok = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(|v| v == format!("Bearer {expect}"))
            .unwrap_or(false);
        if !ok {
            return Err(err_json(StatusCode::UNAUTHORIZED, "token 无效"));
        }
    }
    Ok(())
}

async fn health() -> impl IntoResponse {
    Json(serde_json::json!({ "ok": true, "service": "rustagent-msb-gateway", "version": env!("CARGO_PKG_VERSION") }))
}

async fn create_sandbox(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreateReq>,
) -> axum::response::Response {
    if let Err(e) = check_auth(&state, &headers) {
        return e;
    }
    let name = format!("ra-{}", rand_suffix());
    let mut builder = Sandbox::builder(&name).image(req.image.as_str());
    if let Some(c) = req.cpus {
        builder = builder.cpus(c);
    }
    if let Some(m) = req.memory_mb {
        builder = builder.memory(m);
    }
    let sandbox = match builder.create().await {
        Ok(s) => s,
        Err(e) => return err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("创建沙箱失败: {e}")),
    };
    let sandbox = Arc::new(sandbox);

    // TTL 到期自动回收（如果还在表里）
    {
        let state2 = Arc::clone(&state);
        let name2 = name.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(req.ttl_s)).await;
            // 先取出再 await，避免 MutexGuard 跨 await（future 必须 Send）
            let sb = {
                let mut map = state2.live.lock().unwrap();
                map.remove(&name2)
            };
            if let Some(sb) = sb {
                let _ = sb.stop().await;
                log::info!("沙箱 {name2} TTL 到期已回收");
            }
        });
    }
    state.live.lock().unwrap().insert(name.clone(), sandbox);

    Json(CreateResp { name, image: req.image, ttl_s: req.ttl_s }).into_response()
}

async fn exec_in_sandbox(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(req): Json<ExecReq>,
) -> axum::response::Response {
    if let Err(e) = check_auth(&state, &headers) {
        return e;
    }
    let sandbox = {
        let map = state.live.lock().unwrap();
        map.get(&name).cloned()
    };
    let Some(sandbox) = sandbox else {
        return err_json(StatusCode::NOT_FOUND, format!("沙箱 {name} 不存在或已过期"));
    };

    let exec = sandbox.exec(&req.program, req.args);
    let result = match tokio::time::timeout(Duration::from_secs(req.timeout_s), exec).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("exec 失败: {e}"))
        }
        Err(_) => return err_json(StatusCode::GATEWAY_TIMEOUT, format!("exec 超时({}s)", req.timeout_s)),
    };

    // microsandbox ExecOutput 的 stdout()/stderr() 返回 Result<impl Display>
    let stdout = match result.stdout() {
        Ok(s) => s.to_string(),
        Err(e) => format!("<stdout 读取失败: {e}>"),
    };
    let stderr = match result.stderr() {
        Ok(s) => s.to_string(),
        Err(e) => format!("<stderr 读取失败: {e}>"),
    };

    Json(ExecResp { name, stdout, stderr, note: String::new() }).into_response()
}

async fn stop_sandbox(
    State(state): State<Arc<AppState>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> axum::response::Response {
    if let Err(e) = check_auth(&state, &headers) {
        return e;
    }
    let sandbox = state.live.lock().unwrap().remove(&name);
    if let Some(sb) = sandbox {
        if let Err(e) = sb.stop().await {
            return err_json(StatusCode::INTERNAL_SERVER_ERROR, format!("停止失败: {e}"));
        }
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut port: u16 = 8765;
    let mut token: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--port" => port = args.next().and_then(|v| v.parse().ok()).unwrap_or(port),
            "--token" => token = args.next(),
            "--help" | "-h" => {
                println!("用法: rustagent-msb-gateway [--port 8765] [--token <secret>]");
                println!("前置条件: Windows 需启用 WHP；Linux 需 KVM；macOS 需 Apple Silicon。");
                return Ok(());
            }
            _ => {}
        }
    }

    let state = Arc::new(AppState { token, live: Mutex::new(HashMap::new()) });

    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/sandboxes", post(create_sandbox))
        .route("/v1/sandboxes/{name}/exec", post(exec_in_sandbox))
        .route("/v1/sandboxes/{name}", delete(stop_sandbox))
        .with_state(state);

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("rustagent-msb-gateway 监听 http://{addr}");
    println!("提示: 模拟器内请使用 http://10.0.2.2:{port} 访问宿主机");
    axum::serve(listener, app).await?;
    Ok(())
}
