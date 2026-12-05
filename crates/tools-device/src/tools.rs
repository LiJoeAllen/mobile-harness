//! 把原生能力包装成 [`rustagent_core::Tool`]，注册进工具表。

#[cfg(target_os = "android")]
use std::sync::Arc;

use anyhow::{anyhow, Result};
use async_trait::async_trait;
use rustagent_core::ToolRegistry;
use serde_json::{json, Value};

#[cfg(target_os = "android")]
use crate::jni_glue;

pub struct DeviceTool {
    name: &'static str,
    desc: &'static str,
    schema: Value,
    #[cfg(target_os = "android")]
    run: Arc<dyn Fn(&str) -> Result<String> + Send + Sync>,
}

#[async_trait]
impl rustagent_core::Tool for DeviceTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.desc
    }

    fn parameters(&self) -> Value {
        self.schema.clone()
    }

    async fn execute(&self, args: &str) -> Result<String> {
        #[cfg(target_os = "android")]
        {
            let run = Arc::clone(&self.run);
            let args = args.to_string();
            tokio::task::spawn_blocking(move || run(&args))
                .await
                .map_err(|e| anyhow!("JNI 任务失败: {e}"))?
        }
        #[cfg(not(target_os = "android"))]
        {
            let _ = args;
            Err(anyhow!("该工具仅在 Android 设备上可用（桌面为 stub）"))
        }
    }
}

#[allow(dead_code)] // 桌面构建不引用
fn jargs(args: &str) -> Result<Value> {
    serde_json::from_str(args).map_err(|e| anyhow!("参数 JSON 不合法: {e}"))
}

#[allow(dead_code)] // 桌面构建不引用
fn need_str(v: &Value, key: &str) -> Result<String> {
    Ok(v[key]
        .as_str()
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("缺少字符串参数 {key}"))?)
}

#[allow(dead_code)] // 桌面构建不引用
fn ok_json() -> String {
    json!({"ok": true}).to_string()
}

/// 注册全部设备工具。桌面环境同样注册（执行时返回明确错误），保证
/// LLM 在桌面调试时看到一致的工具清单。
pub fn register_all(reg: &mut ToolRegistry) {
    #[cfg(not(target_os = "android"))]
    let _ = reg;
    #[cfg(target_os = "android")]
    let t = |name: &'static str,
             desc: &'static str,
             schema: Value,
             run: Arc<dyn Fn(&str) -> Result<String> + Send + Sync>|
     -> Arc<dyn rustagent_core::Tool> {
        Arc::new(DeviceTool {
            name,
            desc,
            schema,
            run,
        })
    };


    #[cfg(target_os = "android")]
    {
        // ---- 基础能力 ----

        reg.register(t(
            "clipboard_set",
            "把文本写入系统剪贴板",
            json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
            Arc::new(|args| {
                let v = jargs(args)?;
                let text = need_str(&v, "text")?;
                jni_glue::with_env(move |env, act| crate::native::clipboard_set(env, act, &text))?;
                Ok(ok_json())
            }),
        ));

        reg.register(t(
            "clipboard_get",
            "读取系统剪贴板文本",
            json!({"type":"object","properties":{},"required":[]}),
            Arc::new(|_args| {
                let text = jni_glue::with_env(move |env, act| crate::native::clipboard_get(env, act))?;
                Ok(json!({"text": text}).to_string())
            }),
        ));

        reg.register(t(
            "toast",
            "弹出 Android Toast 提示",
            json!({"type":"object","properties":{"message":{"type":"string"}},"required":["message"]}),
            Arc::new(|args| {
                let v = jargs(args)?;
                let msg = need_str(&v, "message")?;
                jni_glue::with_env(move |env, act| crate::native::toast(env, act, &msg))?;
                Ok(ok_json())
            }),
        ));

        reg.register(t(
            "vibrate",
            "设备震动（毫秒，≤3000）",
            json!({"type":"object","properties":{"ms":{"type":"integer","minimum":10,"maximum":3000}},"required":["ms"]}),
            Arc::new(|args| {
                let v = jargs(args)?;
                let ms = v["ms"].as_u64().unwrap_or(100).min(3000);
                jni_glue::with_env(move |env, act| crate::native::vibrate(env, act, ms))?;
                Ok(ok_json())
            }),
        ));

        reg.register(t(
            "device_info",
            "设备信息（厂商/型号/系统版本/ABI）",
            json!({"type":"object","properties":{},"required":[]}),
            Arc::new(|_args| {
                let info = jni_glue::with_env(move |env, act| crate::native::device_info(env, act))?;
                Ok(info.to_string())
            }),
        ));

        reg.register(t(
            "network_status",
            "网络状态（在线/类型/上下行）",
            json!({"type":"object","properties":{},"required":[]}),
            Arc::new(|_args| {
                let s = jni_glue::with_env(move |env, act| crate::native::network_status(env, act))?;
                Ok(s.to_string())
            }),
        ));

        reg.register(t(
            "battery",
            "电池电量百分比",
            json!({"type":"object","properties":{},"required":[]}),
            Arc::new(|_args| {
                let s = jni_glue::with_env(move |env, act| crate::native::battery(env, act))?;
                Ok(s.to_string())
            }),
        ));

        reg.register(t(
            "installed_apps",
            "列出已安装应用（包名+版本，可过滤）",
            json!({"type":"object","properties":{"filter":{"type":"string"},"limit":{"type":"integer","maximum":200}},"required":[]}),
            Arc::new(|args| {
                let v = jargs(args).unwrap_or(Value::Null);
                let filter = v["filter"].as_str().unwrap_or("").to_string();
                let limit = v["limit"].as_u64().unwrap_or(50).min(200) as usize;
                let apps =
                    jni_glue::with_env(move |env, act| crate::native::installed_apps(env, act, &filter, limit))?;
                Ok(json!({"apps": apps}).to_string())
            }),
        ));

        reg.register(t(
            "open_url",
            "用系统浏览器/对应应用打开 URL",
            json!({"type":"object","properties":{"url":{"type":"string"}},"required":["url"]}),
            Arc::new(|args| {
                let v = jargs(args)?;
                let url = need_str(&v, "url")?;
                jni_glue::with_env(move |env, act| crate::native::open_url(env, act, &url))?;
                Ok(ok_json())
            }),
        ));

        reg.register(t(
            "share_text",
            "调起系统分享面板",
            json!({"type":"object","properties":{"text":{"type":"string"},"title":{"type":"string"}},"required":["text"]}),
            Arc::new(|args| {
                let v = jargs(args)?;
                let text = need_str(&v, "text")?;
                let title = v["title"].as_str().unwrap_or("").to_string();
                jni_glue::with_env(move |env, act| crate::native::share_text(env, act, &text, &title))?;
                Ok(ok_json())
            }),
        ));

        // ---- 敏感能力（运行时权限） ----

        reg.register(t(
            "contacts_query",
            "按姓名模糊查询通讯录联系人及电话（需 READ_CONTACTS 授权）",
            json!({"type":"object","properties":{"name_contains":{"type":"string"},"limit":{"type":"integer","maximum":50}},"required":[]}),
            Arc::new(|args| {
                let v = jargs(args).unwrap_or(Value::Null);
                let filter = v["name_contains"].as_str().unwrap_or("").to_string();
                let limit = v["limit"].as_u64().unwrap_or(10).min(50) as usize;
                let rows = jni_glue::with_env(move |env, act| {
                    crate::native::contacts_query(env, act, &filter, limit)
                })?;
                Ok(json!({"contacts": rows}).to_string())
            }),
        ));

        reg.register(t(
            "sms_query",
            "读取最近短信（需 READ_SMS 授权）",
            json!({"type":"object","properties":{"limit":{"type":"integer","maximum":50}},"required":[]}),
            Arc::new(|args| {
                let v = jargs(args).unwrap_or(Value::Null);
                let limit = v["limit"].as_u64().unwrap_or(10).min(50) as usize;
                let rows = jni_glue::with_env(move |env, act| crate::native::sms_query(env, act, limit))?;
                Ok(json!({"sms": rows}).to_string())
            }),
        ));

        reg.register(t(
            "calllog_query",
            "读取最近通话记录（需 READ_CALL_LOG 授权）",
            json!({"type":"object","properties":{"limit":{"type":"integer","maximum":50}},"required":[]}),
            Arc::new(|args| {
                let v = jargs(args).unwrap_or(Value::Null);
                let limit = v["limit"].as_u64().unwrap_or(10).min(50) as usize;
                let rows = jni_glue::with_env(move |env, act| crate::native::calllog_query(env, act, limit))?;
                Ok(json!({"calls": rows}).to_string())
            }),
        ));

        reg.register(t(
            "permissions_status",
            "查询权限授权状态，permissions 为 Android 权限全名数组",
            json!({"type":"object","properties":{"permissions":{"type":"array","items":{"type":"string"}}},"required":["permissions"]}),
            Arc::new(|args| {
                let v = jargs(args)?;
                let perms: Vec<String> = v["permissions"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                let s =
                    jni_glue::with_env(move |env, act| crate::native::permissions_status(env, act, &perms))?;
                Ok(s.to_string())
            }),
        ));

        reg.register(t(
            "permissions_request",
            "触发系统权限授权弹窗（异步授权，完成后用 permissions_status 确认）",
            json!({"type":"object","properties":{"permissions":{"type":"array","items":{"type":"string"}}},"required":["permissions"]}),
            Arc::new(|args| {
                let v = jargs(args)?;
                let perms: Vec<String> = v["permissions"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|s| s.as_str().map(String::from)).collect())
                    .unwrap_or_default();
                if perms.is_empty() {
                    return Err(anyhow!("permissions 数组为空"));
                }
                let perms_requested = perms.clone();
                jni_glue::with_env(move |env, act| crate::native::permissions_request(env, act, &perms))?;
                Ok(json!({"requested": perms_requested, "note": "请在系统弹窗中授权；若未弹出请到系统设置手动开启，然后调用 permissions_status 确认"}).to_string())
            }),
        ));
    }
}
