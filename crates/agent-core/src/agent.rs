//! 智能体循环：user 消息 → LLM（流式）→ 工具调用 → 循环 → 最终回答。
//!
//! 事件经无界通道推给 UI；`DeltaSink` 抽象使 LLM 可替换（测试用 mock）。

use std::sync::{Arc, Mutex};

use anyhow::Result;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::LlmClient;
use crate::store::{Store, SessionMeta};
use crate::tools::ToolRegistry;
use crate::types::{ChatMessage, ToolDesc};

/// LLM 抽象（生产用 [`LlmClient`]，测试用 mock）
#[async_trait::async_trait]
pub trait Llm: Send + Sync {
    async fn stream_chat(
        &self,
        history: &[ChatMessage],
        tools: &[ToolDesc],
        sink: crate::llm::DeltaSink,
    ) -> Result<ChatMessage>;
}

#[async_trait::async_trait]
impl Llm for LlmClient {
    async fn stream_chat(
        &self,
        history: &[ChatMessage],
        tools: &[ToolDesc],
        sink: crate::llm::DeltaSink,
    ) -> Result<ChatMessage> {
        LlmClient::stream_chat(self, history, tools, sink).await
    }
}

#[derive(Clone, Debug)]
pub enum AgentEvent {
    /// 用户消息已进入循环
    UserMessage(String),
    /// 助手文本增量
    AssistantDelta(String),
    /// 工具调用开始
    ToolStarted { call_id: String, name: String, args: String },
    /// 工具调用结束
    ToolFinished { call_id: String, name: String, ok: bool, result_preview: String },
    /// 一轮最终回答完成
    AssistantDone(String),
    /// 整轮结束（含错误路径）
    TurnDone,
    Error(String),
}

#[derive(Clone)]
pub struct AgentConfig {
    pub llm: Arc<dyn Llm>,
    pub registry: Arc<ToolRegistry>,
    pub system_prompt: String,
    pub max_iterations: u32,
    /// 可选持久化：写入会话消息（UI 端从 store 重建历史）
    pub store: Option<Arc<Store>>,
    pub session_id: Option<u64>,
    /// tokio runtime handle：UI 线程无 runtime 上下文时必须提供
    pub rt: Option<tokio::runtime::Handle>,
}

pub struct AgentRun {
    pub events: mpsc::UnboundedReceiver<AgentEvent>,
    cancel: CancellationToken,
    join: tokio::task::JoinHandle<()>,
}

impl AgentRun {
    pub fn try_recv(&mut self) -> Option<AgentEvent> {
        self.events.try_recv().ok()
    }

    pub fn is_busy(&self) -> bool {
        !self.join.is_finished()
    }

    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

fn preview(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max).collect();
        format!("{t}…")
    }
}

/// 发起一轮对话（异步执行，立即返回事件通道）。
pub fn spawn_turn(
    cfg: AgentConfig,
    mut history: Vec<ChatMessage>,
    user_message: String,
) -> AgentRun {
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();

    let fut = async move {
        let cancel = task_cancel;
        let user = ChatMessage::user(user_message.clone());
        history.push(user.clone());
        if let (Some(store), Some(sess)) = (&cfg.store, cfg.session_id) {
            if let Err(e) = store.append_message(sess, &user) {
                log::warn!("持久化用户消息失败: {e:#}");
            }
        }
        let _ = tx.send(AgentEvent::UserMessage(user_message));

        let tools = cfg.registry.descs();
        let mut iterations = 0u32;

        loop {
            if cancel.is_cancelled() {
                let _ = tx.send(AgentEvent::Error("已取消".into()));
                break;
            }
            iterations += 1;
            if iterations > cfg.max_iterations {
                let _ = tx.send(AgentEvent::Error(format!(
                    "已连续执行 {} 次工具仍未得到最终回答，中止本轮",
                    cfg.max_iterations
                )));
                break;
            }

            let sink: crate::llm::DeltaSink = {
                let tx2 = tx.clone();
                Arc::new(Mutex::new(move |d: &str| {
                    let _ = tx2.send(AgentEvent::AssistantDelta(d.to_string()));
                }))
            };

            let msg = tokio::select! {
                () = cancel.cancelled() => {
                    let _ = tx.send(AgentEvent::Error("已取消".into()));
                    break;
                }
                r = cfg.llm.stream_chat(&history, &tools, sink) => match r {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = tx.send(AgentEvent::Error(format!("LLM 调用失败: {e:#}")));
                        break;
                    }
                }
            };

            if msg.tool_calls.is_empty() {
                if let (Some(store), Some(sess)) = (&cfg.store, cfg.session_id) {
                    if let Err(e) = store.append_message(sess, &msg) {
                        log::warn!("持久化助手消息失败: {e:#}");
                    }
                }
                let _ = tx.send(AgentEvent::AssistantDone(msg.content.clone()));
                break;
            }

            // 助手请求工具调用：先持久化，再逐个执行
            history.push(msg.clone());
            if let (Some(store), Some(sess)) = (&cfg.store, cfg.session_id) {
                if let Err(e) = store.append_message(sess, &msg) {
                    log::warn!("持久化工具请求失败: {e:#}");
                }
            }

            for call in &msg.tool_calls {
                let _ = tx.send(AgentEvent::ToolStarted {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    args: call.arguments.clone(),
                });

                let result = cfg.registry.execute(&call.name, &call.arguments).await;
                let ok = !result.contains("\"error\"");
                let _ = tx.send(AgentEvent::ToolFinished {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    ok,
                    result_preview: preview(&result, 400),
                });

                let tool_msg = ChatMessage::tool_result(&call.id, &call.name, result);
                history.push(tool_msg.clone());
                if let (Some(store), Some(sess)) = (&cfg.store, cfg.session_id) {
                    if let Err(e) = store.append_message(sess, &tool_msg) {
                        log::warn!("持久化工具结果失败: {e:#}");
                    }
                }
            }
        }

        let _ = tx.send(AgentEvent::TurnDone);
    };

    let join = match cfg.rt.clone() {
        Some(h) => h.spawn(fut),
        None => tokio::spawn(fut),
    };

    AgentRun { events: rx, cancel, join }
}

/// 从持久化历史重建上下文（不含 system prompt，由循环内部头部插入）
pub fn rebuild_history(store: &Store, session: &SessionMeta, system_prompt: &str) -> Vec<ChatMessage> {
    let mut history = Vec::new();
    if !system_prompt.trim().is_empty() {
        history.push(ChatMessage::system(system_prompt));
    }
    history.extend(store.messages(session.id));
    history
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{Tool, ToolRegistry};
    use async_trait::async_trait;
    use serde_json::json;

    struct MockLlm {
        script: Mutex<Vec<ChatMessage>>,
    }

    #[async_trait]
    impl Llm for MockLlm {
        async fn stream_chat(
            &self,
            _history: &[ChatMessage],
            _tools: &[ToolDesc],
            _sink: crate::llm::DeltaSink,
        ) -> Result<ChatMessage> {
            let mut s = self.script.lock().unwrap();
            if s.is_empty() {
                Ok(ChatMessage::assistant("done"))
            } else {
                Ok(s.remove(0))
            }
        }
    }

    struct EchoTool;

    #[async_trait]
    impl Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "echo input"
        }
        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]})
        }
        async fn execute(&self, args: &str) -> Result<String> {
            let v: serde_json::Value = serde_json::from_str(args)?;
            Ok(v["text"].as_str().unwrap_or("").to_string())
        }
    }

    #[tokio::test]
    async fn tool_loop_completes() {
        let mock = Arc::new(MockLlm {
            script: Mutex::new(vec![ChatMessage::assistant("").with_tool_calls(vec![
                crate::types::ToolCall {
                    id: "c1".into(),
                    name: "echo".into(),
                    arguments: r#"{"text":"hi"}"#.into(),
                },
            ])]),
        });

        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));

        // 带持久化路径：验证消息落库
        let dir = std::env::temp_dir().join(format!("rustagent-agent-{}", std::process::id()));
        let store = Arc::new(Store::open(dir.join("db.redb")).unwrap());
        let sess = store.create_session("t").unwrap();

        let cfg = AgentConfig {
            llm: mock,
            registry: Arc::new(reg),
            system_prompt: "你是测试助手".into(),
            max_iterations: 5,
            store: Some(store.clone()),
            session_id: Some(sess.id),
            rt: None,
        };

        let mut run = spawn_turn(cfg, Vec::new(), "开始".into());
        let mut saw_tool = false;
        let mut final_text = String::new();
        // spawn_turn 异步执行：轮询直到任务结束并取空事件
        loop {
            while let Some(ev) = run.try_recv() {
                match ev {
                    AgentEvent::ToolStarted { name, .. } => {
                        saw_tool = true;
                        assert_eq!(name, "echo");
                    }
                    AgentEvent::AssistantDone(t) => final_text = t,
                    AgentEvent::Error(e) => panic!("意外错误: {e}"),
                    _ => {}
                }
            }
            if !run.is_busy() {
                while let Some(ev) = run.try_recv() {
                    if let AgentEvent::Error(e) = ev {
                        panic!("意外错误: {e}");
                    }
                }
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(saw_tool);
        assert_eq!(final_text, "done");

        // user + assistant(tool_calls) + tool + assistant(final)
        assert_eq!(store.messages(sess.id).len(), 4);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
