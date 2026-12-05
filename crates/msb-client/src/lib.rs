//! rustagent-msb-client —— 远程 microsandbox 网关客户端 + `sandbox_run` 工具。
//!
//! App 侧通过 HTTP 调用宿主机上的 rustagent-msb-gateway，把不可信代码
//! 丢进 microVM 执行。模拟器内网关地址用 `http://10.0.2.2:<port>`。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use rustagent_core::{Tool, ToolRegistry};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GatewayConfig {
    /// 如 http://10.0.2.2:8765 或 http://192.168.1.5:8765
    pub url: String,
    #[serde(default)]
    pub token: String,
}

impl GatewayConfig {
    pub fn enabled(&self) -> bool {
        !self.url.trim().is_empty()
    }
}

pub struct GatewayClient {
    cfg: GatewayConfig,
    http: reqwest::Client,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
}

impl GatewayClient {
    pub fn new(cfg: GatewayConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(180))
            .build()?;
        Ok(Self { cfg, http })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.cfg.url.trim_end_matches('/'), path)
    }

    fn auth(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if self.cfg.token.is_empty() {
            req
        } else {
            req.bearer_auth(&self.cfg.token)
        }
    }

    pub async fn health(&self) -> Result<serde_json::Value> {
        let resp = self
            .http
            .get(self.url("/v1/health"))
            .send()
            .await
            .context("连不上网关")?;
        Ok(resp.json().await?)
    }

    pub async fn create(&self, image: &str, cpus: u8, memory_mb: u32, ttl_s: u64) -> Result<String> {
        let body = json!({ "image": image, "cpus": cpus, "memory_mb": memory_mb, "ttl_s": ttl_s });
        let resp = self
            .auth(self.http.post(self.url("/v1/sandboxes")))
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow!("创建沙箱失败 [{status}]: {text}"));
        }
        let v: serde_json::Value = serde_json::from_str(&text).context("网关响应不是 JSON")?;
        Ok(v["name"]
            .as_str()
            .map(String::from)
            .ok_or_else(|| anyhow!("网关响应缺少 name"))?)
    }

    pub async fn exec(&self, name: &str, program: &str, args: &[String]) -> Result<ExecResult> {
        let body = json!({ "program": program, "args": args });
        let resp = self
            .auth(self.http.post(self.url(&format!("/v1/sandboxes/{name}/exec"))))
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(anyhow!("exec 失败 [{status}]: {text}"));
        }
        let v: serde_json::Value = serde_json::from_str(&text).context("网关响应不是 JSON")?;
        Ok(ExecResult {
            stdout: v["stdout"].as_str().unwrap_or_default().to_string(),
            stderr: v["stderr"].as_str().unwrap_or_default().to_string(),
        })
    }

    pub async fn stop(&self, name: &str) -> Result<()> {
        self.auth(self.http.delete(self.url(&format!("/v1/sandboxes/{name}"))))
            .send()
            .await?;
        Ok(())
    }
}

/// `sandbox_run` 工具：在远程 microVM 里执行一段代码。
pub struct SandboxRunTool {
    client: Arc<GatewayClient>,
    default_image: String,
}

impl SandboxRunTool {
    pub fn new(client: Arc<GatewayClient>, default_image: impl Into<String>) -> Self {
        Self { client, default_image: default_image.into() }
    }

    pub fn register(self, reg: &mut ToolRegistry) {
        reg.register(Arc::new(self));
    }
}

/// 语言 → (镜像, 程序, 参数前缀)
fn resolve_lang(lang: &str) -> (&'static str, &'static str, &'static str) {
    match lang.to_lowercase().as_str() {
        "python" | "python3" | "py" => ("python", "python3", "-c"),
        "shell" | "sh" | "bash" => ("alpine", "sh", "-c"),
        "node" | "js" | "javascript" => ("node", "node", "-e"),
        _ => ("python", "python3", "-c"),
    }
}

#[async_trait]
impl Tool for SandboxRunTool {
    fn name(&self) -> &str {
        "sandbox_run"
    }

    fn description(&self) -> &str {
        "在远程 microVM 沙箱中隔离执行代码（不可信代码必走这里）。返回 stdout/stderr。"
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {
                "code": {"type": "string", "description": "要执行的代码/脚本"},
                "language": {"type": "string", "enum": ["python", "shell", "node"], "description": "默认 python"},
                "image": {"type": "string", "description": "自定义 OCI 镜像，默认按 language 选择"},
                "timeout_s": {"type": "integer", "description": "网关侧执行超时，默认 120"}
            },
            "required": ["code"]
        })
    }

    async fn execute(&self, args: &str) -> Result<String> {
        let v: serde_json::Value =
            serde_json::from_str(args).map_err(|e| anyhow!("参数 JSON 不合法: {e}"))?;
        let code = v["code"]
            .as_str()
            .ok_or_else(|| anyhow!("缺少 code"))?
            .to_string();
        let lang = v["language"].as_str().unwrap_or("python").to_string();
        let (lang_image, _, _) = resolve_lang(&lang);
        let image = v["image"]
            .as_str()
            .map(String::from)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                // 设置里配了默认镜像则优先；否则按语言选
                if self.default_image.trim().is_empty() {
                    None
                } else {
                    Some(self.default_image.clone())
                }
            })
            .unwrap_or_else(|| lang_image.to_string());
        let _timeout = v["timeout_s"].as_u64().unwrap_or(120);

        let (_, program, flag) = resolve_lang(&lang);

        let name = self.client.create(&image, 1, 512, 300).await?;
        log::info!("沙箱已创建: {name} (image={image})");

        let result = self.client.exec(&name, program, &[flag.to_string(), code]).await;

        // 无论成功失败都回收沙箱（网关另有 TTL 兜底）
        let _ = self.client.stop(&name).await;

        let r = result?;
        Ok(json!({
            "sandbox": name,
            "image": image,
            "stdout": r.stdout,
            "stderr": r.stderr,
        })
        .to_string())
    }
}
