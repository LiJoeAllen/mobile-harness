//! rustagent-core —— 智能体内核。
//!
//! - [`llm`]：OpenAI 兼容 SSE 流式客户端
//! - [`tools`]：`Tool` trait + 注册表（fs/http/clock 内置工具）
//! - [`agent`]：工具循环（LLM ↔ 工具迭代），事件流推给 UI
//! - [`store`]：设置 + 会话持久化（redb）
//! - [`types`]：消息类型

pub mod agent;
pub mod llm;
pub mod store;
pub mod tools;
pub mod types;

pub use agent::{rebuild_history, spawn_turn, AgentConfig, AgentEvent, AgentRun, Llm};
pub use llm::{DeltaSink, LlmClient, LlmConfig};
pub use store::{AppSettings, SessionMeta, Store};
pub use tools::{
    ClockTool, FsDeleteTool, FsListTool, FsReadTool, FsWriteTool, HttpFetchTool, Tool, ToolRegistry,
};
pub use types::{ChatMessage, Role, ToolCall, ToolDesc};
