//! 端到端联调用的 mock LLM（OpenAI /v1/chat/completions，SSE 流式）。
//!
//! 脚本化行为：
//! - 第 1 轮（历史里没有工具消息）：发起 fs_write 工具调用
//! - 第 2 轮（已有工具结果）：给出最终回答
//!
//! 运行：cargo run -p harness-msb-gateway --example mock_llm -- --port 9999
//! App 设置：Base URL = http://127.0.0.1:9999/v1（配合 adb reverse tcp:9999）

use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use futures_util::StreamExt;
use serde_json::json;
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static CALL_ID: AtomicU64 = AtomicU64::new(1);

fn sse_chunk(delta: serde_json::Value, finish: Option<&str>) -> String {
    json!({
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish,
        }]
    })
    .to_string()
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({"ok": true, "service": "mock-llm"}))
}

async fn completions(
    State(state): State<Arc<AtomicU64>>,
    Json(body): Json<serde_json::Value>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let _ = state;
    let has_tool_msg = body["messages"]
        .as_array()
        .map(|msgs| msgs.iter().any(|m| m["role"] == "tool"))
        .unwrap_or(false);

    let (chunks, finish) = if !has_tool_msg {
        let call_id = format!("call_{}", CALL_ID.fetch_add(1, Ordering::Relaxed));
        let args = json!({
            "path": "notes.txt",
            "content": "你好！这段文字由模拟器里的 MobileHarness 通过 fs_write 工具写入。"
        });
        let call_head = json!({
            "tool_calls": [{
                "index": 0,
                "id": call_id,
                "type": "function",
                "function": {"name": "fs_write", "arguments": ""}
            }]
        });
        let call_args = json!({
            "tool_calls": [{
                "index": 0,
                "function": {"arguments": args.to_string()}
            }]
        });
        let role = json!({"role": "assistant"});
        (
            vec![
                sse_chunk(role, None),
                sse_chunk(call_head, None),
                sse_chunk(call_args, None),
            ],
            "tool_calls",
        )
    } else {
        let c1 = json!({"role": "assistant", "content": "好的，我已经用 "});
        let c2 = json!({"content": "`fs_write` 工具把问候语写入了 notes.txt。"});
        let c3 = json!({"content": "工具循环、SSE 流式与本地存储链路全部打通 ✅"});
        (vec![sse_chunk(c1, None), sse_chunk(c2, None), sse_chunk(c3, None)], "stop")
    };

    let stream = futures_util::stream::iter(chunks.into_iter().map(|data| {
        Ok::<_, Infallible>(Event::default().data(data))
    }))
    .chain(futures_util::stream::once(async move {
        Ok::<_, Infallible>(Event::default().data("[DONE]"))
    }));

    let _ = finish;
    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut port = 9999u16;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--port" {
            port = args.next().and_then(|v| v.parse().ok()).unwrap_or(port);
        }
    }
    let app = Router::new()
        .route("/health", get(health))
        .route("/v1/chat/completions", post(completions))
        .with_state(Arc::new(AtomicU64::new(1)));
    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    println!("mock-llm 监听 http://{addr}（/v1/chat/completions）");
    axum::serve(listener, app).await?;
    Ok(())
}
