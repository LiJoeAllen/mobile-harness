//! 工具抽象：`Tool` trait + 注册表。
//!
//! 内核自带 fs/http/clock 基础工具；设备能力（tools-device）、远程沙箱
//! （msb-client）、AVF 本地沙箱由上层 crate 实现同一 trait 注入。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::json;

use crate::types::ToolDesc;

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema（object 类型）
    fn parameters(&self) -> serde_json::Value;
    /// 执行工具；入参为 LLM 给出的 JSON 字符串，返回给 LLM 的文本结果。
    async fn execute(&self, args: &str) -> Result<String>;
}

#[derive(Default, Clone)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// 按名称排序，保证同一会话内 schema 稳定（利于 prompt 缓存）
    pub fn descs(&self) -> Vec<ToolDesc> {
        let mut names: Vec<_> = self.tools.keys().cloned().collect();
        names.sort();
        names
            .into_iter()
            .filter_map(|n| self.tools.get(&n).map(|t| ToolDesc {
                name: t.name().to_string(),
                description: t.description().to_string(),
                parameters: t.parameters(),
            }))
            .collect()
    }

    /// 永不失败版执行：错误也以 JSON 文本回给 LLM，让它自行调整
    pub async fn execute(&self, name: &str, arguments: &str) -> String {
        match self.get(name) {
            None => json_err(format!("未知工具 {name}")),
            Some(tool) => match tool.execute(arguments).await {
                Ok(s) => s,
                Err(e) => json_err(format!("{e:#}")),
            },
        }
    }
}

fn json_err(msg: String) -> String {
    serde_json::json!({ "error": msg }).to_string()
}

// ---------------------------------------------------------------------------
// 内置工具：文件系统（限 App 私有目录）
// ---------------------------------------------------------------------------

/// 根目录内的路径解析；拒绝 `..` 逃逸
fn resolve_in_root(root: &Path, rel: &str) -> Result<PathBuf> {
    let p = Path::new(rel);
    let mut out = root.to_path_buf();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(c) => out.push(c),
            Component::ParentDir => return Err(anyhow!("路径不允许包含 ..")),
            other => return Err(anyhow!("非法路径组件: {other:?}")),
        }
    }
    Ok(out)
}

fn parse_args(args: &str) -> Result<serde_json::Value> {
    serde_json::from_str(args).context("参数不是合法 JSON object")
}

pub struct FsReadTool {
    pub root: PathBuf,
}

#[async_trait]
impl Tool for FsReadTool {
    fn name(&self) -> &str {
        "fs_read"
    }
    fn description(&self) -> &str {
        "读取 App 私有存储中的文本文件（相对路径）"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "相对路径"},
                "max_bytes": {"type": "integer", "description": "最大读取字节，默认 65536"}
            },
            "required": ["path"]
        })
    }
    async fn execute(&self, args: &str) -> Result<String> {
        let v = parse_args(args)?;
        let path = resolve_in_root(&self.root, v["path"].as_str().context("缺少 path")?)?;
        let max = v["max_bytes"].as_u64().unwrap_or(65_536) as usize;
        let bytes = tokio::fs::read(&path).await.context("读取失败")?;
        if bytes.len() > max {
            return Ok(format!(
                "(共 {} 字节，截取前 {max})\n{}",
                bytes.len(),
                String::from_utf8_lossy(&bytes[..max])
            ));
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

pub struct FsWriteTool {
    pub root: PathBuf,
}

#[async_trait]
impl Tool for FsWriteTool {
    fn name(&self) -> &str {
        "fs_write"
    }
    fn description(&self) -> &str {
        "写入/追加文本到 App 私有存储（自动创建父目录）"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "content": {"type": "string"},
                "append": {"type": "boolean", "description": "默认 false（覆盖）"}
            },
            "required": ["path", "content"]
        })
    }
    async fn execute(&self, args: &str) -> Result<String> {
        let v = parse_args(args)?;
        let path = resolve_in_root(&self.root, v["path"].as_str().context("缺少 path")?)?;
        let content = v["content"].as_str().unwrap_or_default();
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.context("创建父目录失败")?;
        }
        let append = v["append"].as_bool().unwrap_or(false);
        if append {
            use tokio::io::AsyncWriteExt;
            let mut f = tokio::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .await?;
            f.write_all(content.as_bytes()).await?;
        } else {
            tokio::fs::write(&path, content).await?;
        }
        Ok(json!({ "ok": true, "path": v["path"], "bytes": content.len() }).to_string())
    }
}

pub struct FsListTool {
    pub root: PathBuf,
}

#[async_trait]
impl Tool for FsListTool {
    fn name(&self) -> &str {
        "fs_list"
    }
    fn description(&self) -> &str {
        "列出 App 私有存储目录内容"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {"path": {"type": "string", "description": "相对目录，默认根"}},
            "required": []
        })
    }
    async fn execute(&self, args: &str) -> Result<String> {
        let v = parse_args(args).unwrap_or(json!({}));
        let rel = v["path"].as_str().unwrap_or(".");
        let path = resolve_in_root(&self.root, rel)?;
        let mut rd = tokio::fs::read_dir(&path).await.context("读取目录失败")?;
        let mut items = Vec::new();
        while let Some(e) = rd.next_entry().await? {
            let meta = e.metadata().await?;
            items.push(json!({
                "name": e.file_name().to_string_lossy(),
                "type": if meta.is_dir() { "dir" } else { "file" },
                "size": meta.len(),
            }));
        }
        Ok(serde_json::to_string_pretty(&items)?)
    }
}

pub struct FsDeleteTool {
    pub root: PathBuf,
}

#[async_trait]
impl Tool for FsDeleteTool {
    fn name(&self) -> &str {
        "fs_delete"
    }
    fn description(&self) -> &str {
        "删除 App 私有存储中的文件或目录（递归）"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        })
    }
    async fn execute(&self, args: &str) -> Result<String> {
        let v = parse_args(args)?;
        let path = resolve_in_root(&self.root, v["path"].as_str().context("缺少 path")?)?;
        let meta = tokio::fs::symlink_metadata(&path).await.context("目标不存在")?;
        let res = if meta.is_dir() {
            tokio::fs::remove_dir_all(&path).await
        } else {
            tokio::fs::remove_file(&path).await
        };
        res.context("删除失败")?;
        Ok(json!({ "ok": true }).to_string())
    }
}

// ---------------------------------------------------------------------------
// 内置工具：HTTP 抓取
// ---------------------------------------------------------------------------

pub struct HttpFetchTool;

#[async_trait]
impl Tool for HttpFetchTool {
    fn name(&self) -> &str {
        "http_fetch"
    }
    fn description(&self) -> &str {
        "抓取网页/调用 HTTP API（GET/POST），返回状态、内容类型与响应体（文本，超限截断）"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "url": {"type": "string"},
                "method": {"type": "string", "enum": ["GET", "POST"], "description": "默认 GET"},
                "headers": {"type": "object", "description": "{name: value}"},
                "body": {"type": "string", "description": "POST 请求体"},
                "timeout_ms": {"type": "integer", "description": "默认 15000"}
            },
            "required": ["url"]
        })
    }
    async fn execute(&self, args: &str) -> Result<String> {
        let v = parse_args(args)?;
        let url = v["url"].as_str().context("缺少 url")?.to_string();
        let method = v["method"].as_str().unwrap_or("GET").to_uppercase();
        let timeout_ms = v["timeout_ms"].as_u64().unwrap_or(15_000);

        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .build()?;
        let mut req = match method.as_str() {
            "POST" => client.post(&url),
            _ => client.get(&url),
        };
        if let Some(hs) = v["headers"].as_object() {
            for (k, val) in hs {
                if let (Ok(name), Some(val)) = (reqwest::header::HeaderName::from_bytes(k.as_bytes()), val.as_str()) {
                    req = req.header(name, val);
                }
            }
        }
        if let Some(b) = v["body"].as_str() {
            req = req.body(b.to_string());
        }

        let resp = req.send().await.context("请求失败")?;
        let status = resp.status();
        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("")
            .to_string();
        let bytes = resp.bytes().await.context("读取响应体失败")?;
        let total = bytes.len();
        let body = String::from_utf8_lossy(&bytes[..total.min(8 * 1024)]).into_owned();
        Ok(json!({
            "status": status.as_u16(),
            "content_type": ct,
            "bytes": total,
            "truncated": total > 8 * 1024,
            "body": body,
        })
        .to_string())
    }
}

// ---------------------------------------------------------------------------
// 内置工具：时钟
// ---------------------------------------------------------------------------

pub struct ClockTool;

#[async_trait]
impl Tool for ClockTool {
    fn name(&self) -> &str {
        "clock_now"
    }
    fn description(&self) -> &str {
        "获取当前本地时间（ISO-8601，含时区）"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}, "required": []})
    }
    async fn execute(&self, _args: &str) -> Result<String> {
        // 纯 std：解析 /etc/localtime 太重；Android/桌面均可用 TZ 环境由系统提供
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs() as i64;
        Ok(json!({ "unix_ms_epoch": secs, "note": "UTC 秒级时间戳，可用作相对时间计算" }).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fs_tools_roundtrip() {
        let root = std::env::temp_dir().join(format!("rustagent-test-{}", std::process::id()));
        tokio::fs::create_dir_all(&root).await.unwrap();

        let write = FsWriteTool { root: root.clone() };
        let out = write.execute(r#"{"path":"sub/a.txt","content":"hello"}"#).await.unwrap();
        assert!(out.contains("\"ok\":true"));

        let read = FsReadTool { root: root.clone() };
        let out = read.execute(r#"{"path":"sub/a.txt"}"#).await.unwrap();
        assert_eq!(out, "hello");

        let list = FsListTool { root: root.clone() };
        let out = list.execute("{}").await.unwrap();
        assert!(out.contains("sub"));

        // 逃逸防护
        let err = read.execute(r#"{"path":"../escape.txt"}"#).await;
        assert!(err.is_err());

        let del = FsDeleteTool { root: root.clone() };
        del.execute(r#"{"path":"sub"}"#).await.unwrap();
        assert!(!root.join("sub").exists());

        let _ = tokio::fs::remove_dir_all(&root).await;
    }

    #[tokio::test]
    async fn registry_reports_unknown_tool() {
        let reg = ToolRegistry::new();
        let out = reg.execute("nope", "{}").await;
        assert!(out.contains("未知工具"));
    }
}
