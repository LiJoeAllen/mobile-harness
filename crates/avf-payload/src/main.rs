//! rustagent-avf-payload —— Microdroid VM 内的静态执行器。
//!
//! 由 cargo-ndk 交叉编译为 aarch64 静态 ELF，作为 AVF 非保护 VM 的
//! binary payload 执行。对外提供三种通道（任一可用即可）：
//! - vsock 监听 4567（host 若有 vsock 客户端能力可直连）
//! - TCP 监听 0.0.0.0:4568
//! - 出站 TCP 连接 <默认网关>:4569（guest→host 方向，宿主 App 监听）
//!
//! 协议：换行分隔 JSON。请求 {"id":u64,"method":"…","params":{}}，
//! 响应 {"id":u64,"ok":bool,"result"/"error":…}。
//! 方法：ping / exec / fs_read / fs_write / fs_list / fs_delete

#![cfg_attr(not(target_os = "android"), allow(unused))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
#[allow(unused_imports)]
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

const VSOCK_PORT: u32 = 4567;
const TCP_PORT: u16 = 4568;
const HOST_PORT: u16 = 4569;
const MAX_OUTPUT: usize = 256 * 1024;
const WORK_ROOT: &str = "/data/agent";

// ---------------------------------------------------------------------------
// 消息
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct Request {
    id: u64,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct Response {
    id: u64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Response {
    fn ok(id: u64, result: Value) -> Self {
        Self { id, ok: true, result: Some(result), error: None }
    }
    fn err(id: u64, error: String) -> Self {
        Self { id, ok: false, result: None, error: Some(error) }
    }
}

// ---------------------------------------------------------------------------
// 请求处理
// ---------------------------------------------------------------------------

fn handle(req: &Request) -> Response {
    match req.method.as_str() {
        "ping" => Response::ok(
            req.id,
            serde_json::json!({
                "pong": true,
                "pid": std::process::id(),
                "work_root": WORK_ROOT,
            }),
        ),
        "exec" => handle_exec(req),
        "fs_read" => handle_fs_read(req),
        "fs_write" => handle_fs_write(req),
        "fs_list" => handle_fs_list(req),
        "fs_delete" => handle_fs_delete(req),
        other => Response::err(req.id, format!("未知方法 {other}")),
    }
}

fn safe_path(rel: &str) -> Result<PathBuf, String> {
    let root = Path::new(WORK_ROOT);
    let p = Path::new(rel);
    let mut out = root.to_path_buf();
    for comp in p.components() {
        match comp {
            std::path::Component::Normal(c) => out.push(c),
            std::path::Component::CurDir => {}
            _ => return Err(format!("非法路径组件: {rel}")),
        }
    }
    Ok(out)
}

fn handle_exec(req: &Request) -> Response {
    let program = match req.params["program"].as_str() {
        Some(p) => p.to_string(),
        None => return Response::err(req.id, "缺少 program".into()),
    };
    let args: Vec<String> = req.params["args"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let timeout_ms = req.params["timeout_ms"].as_u64().unwrap_or(30_000);
    let stdin_data = req.params["input"].as_str().unwrap_or("").to_string();

    let mut child = match Command::new(&program)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return Response::err(req.id, format!("spawn {program} 失败: {e}")),
    };

    // stdin
    if let Some(mut si) = child.stdin.take() {
        let data = stdin_data.clone();
        thread::spawn(move || {
            let _ = si.write_all(data.as_bytes());
        });
    }

    // stdout/stderr 读取线程（限长）
    let (tx, rx) = mpsc::channel::<(bool, Vec<u8>)>();
    let pipes: Vec<(Option<Box<dyn Read + Send>>, bool)> = vec![
        (
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
            true,
        ),
        (
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
            false,
        ),
    ];
    for (piped, is_stdout) in pipes {
        if let Some(p) = piped {
            let tx = tx.clone();
            thread::spawn(move || {
                let mut reader = BufReader::new(p);
                let mut buf = Vec::new();
                let mut chunk = [0u8; 8192];
                loop {
                    match reader.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if buf.len() < MAX_OUTPUT {
                                buf.extend_from_slice(&chunk[..n]);
                            }
                        }
                    }
                }
                let _ = tx.send((is_stdout, buf));
            });
        }
    }
    drop(tx);

    // 超时等待
    let start = Instant::now();
    let mut timed_out = false;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if start.elapsed() > Duration::from_millis(timeout_ms) {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Response::err(req.id, format!("wait 失败: {e}")),
        }
    }

    let code = child.try_wait().ok().flatten().and_then(|s| s.code()).unwrap_or(-1);
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    for (is_stdout, buf) in rx.into_iter() {
        if is_stdout {
            stdout = buf;
        } else {
            stderr = buf;
        }
    }

    Response::ok(
        req.id,
        serde_json::json!({
            "exit_code": code,
            "timed_out": timed_out,
            "stdout": String::from_utf8_lossy(&stdout),
            "stderr": String::from_utf8_lossy(&stderr),
        }),
    )
}

fn handle_fs_read(req: &Request) -> Response {
    let rel = req.params["path"].as_str().unwrap_or(".");
    let path = match safe_path(rel) {
        Ok(p) => p,
        Err(e) => return Response::err(req.id, e),
    };
    match std::fs::read(&path) {
        Ok(bytes) => Response::ok(
            req.id,
            serde_json::json!({
                "size": bytes.len(),
                "content_base64_or_text": String::from_utf8_lossy(&bytes),
            }),
        ),
        Err(e) => Response::err(req.id, format!("读取失败: {e}")),
    }
}

fn handle_fs_write(req: &Request) -> Response {
    let rel = req.params["path"].as_str().unwrap_or("");
    let content = req.params["content"].as_str().unwrap_or("");
    if rel.is_empty() {
        return Response::err(req.id, "缺少 path".into());
    }
    let path = match safe_path(rel) {
        Ok(p) => p,
        Err(e) => return Response::err(req.id, e),
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(&path, content) {
        Ok(()) => Response::ok(req.id, serde_json::json!({"ok": true, "bytes": content.len()})),
        Err(e) => Response::err(req.id, format!("写入失败: {e}")),
    }
}

fn handle_fs_list(req: &Request) -> Response {
    let rel = req.params["path"].as_str().unwrap_or(".");
    let path = match safe_path(rel) {
        Ok(p) => p,
        Err(e) => return Response::err(req.id, e),
    };
    let mut items = Vec::new();
    match std::fs::read_dir(&path) {
        Ok(rd) => {
            for e in rd.flatten() {
                let meta = e.metadata();
                items.push(serde_json::json!({
                    "name": e.file_name().to_string_lossy(),
                    "type": meta.as_ref().map(|m| if m.is_dir() { "dir" } else { "file" }).unwrap_or("?"),
                    "size": meta.as_ref().map(|m| m.len()).unwrap_or(0),
                }));
            }
            Response::ok(req.id, serde_json::json!({"items": items}))
        }
        Err(e) => Response::err(req.id, format!("读取目录失败: {e}")),
    }
}

fn handle_fs_delete(req: &Request) -> Response {
    let rel = req.params["path"].as_str().unwrap_or("");
    let path = match safe_path(rel) {
        Ok(p) => p,
        Err(e) => return Response::err(req.id, e),
    };
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) => return Response::err(req.id, format!("目标不存在: {e}")),
    };
    let r = if meta.is_dir() {
        std::fs::remove_dir_all(&path)
    } else {
        std::fs::remove_file(&path)
    };
    match r {
        Ok(()) => Response::ok(req.id, serde_json::json!({"ok": true})),
        Err(e) => Response::err(req.id, format!("删除失败: {e}")),
    }
}

// ---------------------------------------------------------------------------
// 通道
// ---------------------------------------------------------------------------

fn serve_stream<W: Write>(write: W, read: Box<dyn BufRead + Send>) {
    // 由调用方保证线程内运行；循环读请求→处理→写响应
    serve_inner(write, read);
}

fn serve_inner<W: Write>(mut write: W, mut read: Box<dyn BufRead + Send>) {
    let _ = std::fs::create_dir_all(WORK_ROOT);
    let mut line = String::new();
    loop {
        line.clear();
        match read.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<Request>(trimmed) {
            Ok(req) => handle(&req),
            Err(e) => Response {
                id: 0,
                ok: false,
                result: None,
                error: Some(format!("请求 JSON 不合法: {e}")),
            },
        };
        let mut out = serde_json::to_string(&resp).unwrap_or_else(|_| {
            format!("{{\"id\":{},\"ok\":false,\"error\":\"序列化失败\"}}", resp.id)
        });
        out.push('\n');
        if write.write_all(out.as_bytes()).is_err() || write.flush().is_err() {
            return;
        }
    }
}

#[cfg(target_os = "android")]
fn start_vsock_listener() {
    thread::spawn(|| {
        let listener = match vsock::VsockListener::bind_with_cid_port(vsock::VMADDR_CID_ANY, VSOCK_PORT) {
            Ok(l) => l,
            Err(_) => return,
        };
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut s = stream;
                // 读写分离：vsock::VsockStream 实现 Read+Write
                let read = Box::new(BufReader::new(match s.try_clone() {
                    Ok(c) => c,
                    Err(_) => return,
                }));
                serve_stream(&mut s, read);
            });
        }
    });
}

#[cfg(target_os = "android")]
fn start_tcp_listener() {
    thread::spawn(move || {
        let listener = match TcpListener::bind(("0.0.0.0", TCP_PORT)) {
            Ok(l) => l,
            Err(_) => return,
        };
        for stream in listener.incoming().flatten() {
            thread::spawn(move || {
                let mut s = stream;
                let read = Box::new(BufReader::new(match s.try_clone() {
                    Ok(c) => c,
                    Err(_) => return,
                }));
                serve_stream(&mut s, read);
            });
        }
    });
}

/// 出站模式：反复尝试连接默认网关（宿主 App 监听端）
#[cfg(target_os = "android")]
fn start_outbound_connector() {
    thread::spawn(|| {
        loop {
            if let Some(gw) = default_gateway() {
                if let Ok(mut s) = TcpStream::connect((gw.as_str(), HOST_PORT)) {
                    let read = Box::new(BufReader::new(match s.try_clone() {
                        Ok(c) => c,
                        Err(_) => return,
                    }));
                    serve_stream(&mut s, read);
                }
            }
            thread::sleep(Duration::from_secs(3));
        }
    });
}

/// 解析 /proc/net/route 的默认网关（AVF guest 的网关即宿主侧）
#[cfg(target_os = "android")]
fn default_gateway() -> Option<String> {
    let data = std::fs::read_to_string("/proc/net/route").ok()?;
    for line in data.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() > 2 && cols[1] == "00000000" {
            // Destination 列为默认路由标记；Gateway 是 cols[2]，小端 hex
            let hex = cols[2];
            if hex.len() == 8 {
                let b = (0..4)
                    .rev()
                    .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0))
                    .collect::<Vec<_>>();
                return Some(format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]));
            }
        }
    }
    None
}

fn main() {
    let _ = std::fs::create_dir_all(WORK_ROOT);

    #[cfg(target_os = "android")]
    {
        start_vsock_listener();
        start_tcp_listener();
        start_outbound_connector();
    }
    #[cfg(not(target_os = "android"))]
    {
        // 宿主调试：普通 TCP 模式
        let listener = TcpListener::bind(("127.0.0.1", TCP_PORT)).expect("bind");
        println!("avf-payload 调试模式: 127.0.0.1:{TCP_PORT}");
        for stream in listener.incoming().flatten() {
            let mut s = stream;
            let read = Box::new(BufReader::new(s.try_clone().expect("clone")));
            serve_stream(&mut s, read);
        }
    }
    // 主线程保持存活
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}
