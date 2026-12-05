//! OpenAI 兼容 LLM 客户端：SSE 流式 `chat/completions`，支持 tool_calls。

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::types::{ChatMessage, ToolCall, ToolDesc};

/// 流式增量回调句柄：跨线程共享给 SSE 解析循环
pub type DeltaSink = std::sync::Arc<std::sync::Mutex<dyn FnMut(&str) + Send>>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LlmConfig {
    /// 形如 `https://api.openai.com/v1`（自动拼 /chat/completions）
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    #[serde(default)]
    pub temperature: Option<f64>,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            base_url: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "gpt-4o-mini".into(),
            temperature: None,
        }
    }
}

pub struct LlmClient {
    cfg: LlmConfig,
    http: reqwest::Client,
}

impl LlmClient {
    pub fn new(cfg: LlmConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            // 流式响应可能很长，不设整体超时；读超时由 reqwest 默认（无）控制
            .build()
            .context("构建 HTTP 客户端失败")?;
        Ok(Self { cfg, http })
    }

    pub fn config(&self) -> &LlmConfig {
        &self.cfg
    }

    /// 发起一轮流式补全。
    ///
    /// `sink` 在收到文本增量时被同步调用（用于 UI 流式渲染）。
    /// 返回完整助手消息（可能带 tool_calls）。
    pub async fn stream_chat(
        &self,
        history: &[ChatMessage],
        tools: &[ToolDesc],
        sink: DeltaSink,
    ) -> Result<ChatMessage> {
        if self.cfg.api_key.is_empty() {
            return Err(anyhow!("未配置 LLM API Key，请到「设置」页填写"));
        }

        let mut body = json!({
            "model": self.cfg.model,
            "messages": history,
            "stream": true,
        });
        if let Some(t) = self.cfg.temperature {
            body["temperature"] = json!(t);
        }
        if !tools.is_empty() {
            body["tools"] = json!(
                tools.iter()
                    .map(|t| json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    }))
                    .collect::<Vec<_>>()
            );
        }

        let url = format!("{}/chat/completions", self.cfg.base_url.trim_end_matches('/'));
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.cfg.api_key)
            .json(&body)
            .send()
            .await
            .context("连接 LLM API 失败")?;

        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(anyhow!("LLM API 返回 {status}: {}", truncate(&text, 800)));
        }

        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.contains("text/event-stream"))
            .unwrap_or(false);

        if is_sse {
            self.parse_sse(resp, sink).await
        } else {
            // 服务端忽略 stream=true，退化为一次性 JSON
            let full: serde_json::Value = resp.json().await.context("LLM 响应不是合法 JSON")?;
            let msg = full
                .pointer("/choices/0/message")
                .ok_or_else(|| anyhow!("LLM 响应缺少 choices[0].message"))?
                .clone();
            message_from_json(&msg)
        }
    }

    async fn parse_sse(
        &self,
        resp: reqwest::Response,
        sink: DeltaSink,
    ) -> Result<ChatMessage> {
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut content = String::new();
        // index → (id, name, arguments) 按 index 聚合
        let mut calls: BTreeMap<u64, (Option<String>, Option<String>, String)> = BTreeMap::new();
        let mut done = false;

        while let Some(chunk) = stream.next().await {
            let bytes = chunk?;
            buf.push_str(&String::from_utf8_lossy(&bytes));
            // 逐行处理，最后一段可能是不完整行，留在 buf
            while let Some(pos) = buf.find('\n') {
                let line: String = buf.drain(..=pos).collect();
                let line = line.trim_end_matches(['\n', '\r']);
                let Some(payload) = line.strip_prefix("data:") else { continue };
                let payload = payload.trim();
                if payload == "[DONE]" {
                    done = true;
                    break;
                }
                if payload.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<serde_json::Value>(payload) else {
                    continue; // 心跳/注释行
                };
                let Some(delta) = v.pointer("/choices/0/delta") else { continue };
                if let Some(c) = delta.get("content").and_then(|c| c.as_str()) {
                    if !c.is_empty() {
                        {
                            let mut f = sink.lock().expect("DeltaSink 已中毒");
                            f(c);
                        }
                        content.push_str(c);
                    }
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                    for tc in tcs {
                        let idx = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0);
                        let entry = calls.entry(idx).or_default();
                        if entry.0.is_none() {
                            entry.0 = tc.get("id").and_then(|i| i.as_str()).map(String::from);
                        }
                        if entry.1.is_none() {
                            entry.1 = tc
                                .pointer("/function/name")
                                .and_then(|n| n.as_str())
                                .map(String::from);
                        }
                        if let Some(args) = tc.pointer("/function/arguments").and_then(|a| a.as_str())
                        {
                            entry.2.push_str(args);
                        }
                    }
                }
            }
            if done {
                break;
            }
        }

        if content.is_empty() && calls.is_empty() && !done {
            return Err(anyhow!("流式响应提前结束"));
        }

        let tool_calls = calls
            .into_iter()
            .map(|(i, (id, name, args))| ToolCall {
                id: id.unwrap_or_else(|| format!("call_{i}")),
                name: name.unwrap_or_default(),
                arguments: if args.is_empty() { "{}".into() } else { args },
            })
            .collect();

        Ok(ChatMessage::assistant(content).with_tool_calls(tool_calls))
    }
}

/// 兼容一次性返回体（非流式 fallback）
fn message_from_json(msg: &serde_json::Value) -> Result<ChatMessage> {
    let content = msg
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or_default()
        .to_string();
    let mut tool_calls = Vec::new();
    if let Some(arr) = msg.get("tool_calls").and_then(|t| t.as_array()) {
        for (i, tc) in arr.iter().enumerate() {
            tool_calls.push(ToolCall {
                id: tc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| format!("call_{i}")),
                name: tc
                    .pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                arguments: tc
                    .pointer("/function/arguments")
                    .and_then(|v| v.as_str())
                    .unwrap_or("{}")
                    .to_string(),
            });
        }
    }
    let mut m = ChatMessage::assistant("");
    m.content = content;
    m.tool_calls = tool_calls;
    Ok(m)
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("{}…(截断)", &s[..max])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_json_roundtrip() {
        let msg = ChatMessage::assistant("hi").with_tool_calls(vec![ToolCall {
            id: "call_1".into(),
            name: "fs_read".into(),
            arguments: r#"{"path":"a.txt"}"#.into(),
        }]);
        let v = serde_json::to_value(&msg).unwrap();
        let de: ChatMessage = serde_json::from_value(v).unwrap();
        assert_eq!(de, msg);
    }
}
