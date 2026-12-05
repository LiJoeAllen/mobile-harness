//! 持久化：设置 + 会话/消息（redb，纯 Rust 嵌入式存储）。

use std::path::Path;

use anyhow::{Context, Result};
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

use crate::llm::LlmConfig;
use crate::types::ChatMessage;

const SETTINGS_TABLE: TableDefinition<&str, String> = TableDefinition::new("settings");
const SESSIONS_TABLE: TableDefinition<u64, String> = TableDefinition::new("sessions");
const MESSAGES_TABLE: TableDefinition<u128, String> = TableDefinition::new("messages");

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub llm: LlmConfig,
    #[serde(default)]
    pub gateway_url: String,
    #[serde(default)]
    pub gateway_token: String,
    #[serde(default = "default_image")]
    pub sandbox_image: String,
    #[serde(default = "default_max_iterations")]
    pub max_iterations: u32,
    #[serde(default)]
    pub system_prompt: String,
}

fn default_image() -> String {
    "python".into()
}
fn default_max_iterations() -> u32 {
    12
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            llm: LlmConfig::default(),
            gateway_url: String::new(),
            gateway_token: String::new(),
            sandbox_image: default_image(),
            max_iterations: default_max_iterations(),
            system_prompt: String::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: u64,
    pub title: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// 已追加消息数（同时是下一条消息的序号）
    pub seq: u64,
}

pub struct Store {
    db: Database,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Store {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        if let Some(parent) = path.as_ref().parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let db = Database::create(path.as_ref()).context("打开本地数据库失败")?;
        // 预建表，避免读写分支
        let wf = db.begin_write()?;
        {
            wf.open_table(SETTINGS_TABLE)?;
            wf.open_table(SESSIONS_TABLE)?;
            wf.open_table(MESSAGES_TABLE)?;
        }
        wf.commit()?;
        Ok(Self { db })
    }

    // ---- settings ----

    pub fn load_settings(&self) -> AppSettings {
        let default = AppSettings::default();
        let Ok(rf) = self.db.begin_read() else { return default };
        let Ok(table) = rf.open_table(SETTINGS_TABLE) else { return default };
        let Ok(Some(guard)) = table.get("app") else { return default };
        serde_json::from_str(&guard.value()).unwrap_or(default)
    }

    pub fn save_settings(&self, s: &AppSettings) -> Result<()> {
        let json = serde_json::to_string(s)?;
        let wf = self.db.begin_write()?;
        {
            let mut t = wf.open_table(SETTINGS_TABLE)?;
            t.insert("app", json)?;
        }
        wf.commit()?;
        Ok(())
    }

    // ---- sessions ----

    pub fn create_session(&self, title: impl Into<String>) -> Result<SessionMeta> {
        let meta = SessionMeta {
            id: now_ms(),
            title: title.into(),
            created_ms: now_ms(),
            updated_ms: now_ms(),
            seq: 0,
        };
        let wf = self.db.begin_write()?;
        {
            let mut t = wf.open_table(SESSIONS_TABLE)?;
            t.insert(meta.id, serde_json::to_string(&meta)?)?;
        }
        wf.commit()?;
        Ok(meta)
    }

    pub fn list_sessions(&self) -> Vec<SessionMeta> {
        let mut out = Vec::new();
        let Ok(rf) = self.db.begin_read() else { return out };
        let Ok(t) = rf.open_table(SESSIONS_TABLE) else { return out };
        let Ok(range) = t.iter() else { return out };
        for row in range.flatten() {
            if let Ok(m) = serde_json::from_str::<SessionMeta>(&row.1.value()) {
                out.push(m);
            }
        }
        out.sort_by_key(|m| std::cmp::Reverse(m.updated_ms));
        out
    }

    pub fn delete_session(&self, id: u64) -> Result<()> {
        let wf = self.db.begin_write()?;
        {
            let mut s = wf.open_table(SESSIONS_TABLE)?;
            s.remove(id)?;
            let mut m = wf.open_table(MESSAGES_TABLE)?;
            let lo = (id as u128) << 64;
            let hi = lo | u64::MAX as u128;
            let keys: Vec<u128> = m.range(lo..=hi)?.map(|r| r.map(|(k, _)| k.value())).collect::<Result<Vec<_>, _>>()?;
            for k in keys {
                m.remove(k)?;
            }
        }
        wf.commit()?;
        Ok(())
    }

    fn load_meta(&self, id: u64) -> Result<SessionMeta> {
        let rf = self.db.begin_read()?;
        let t = rf.open_table(SESSIONS_TABLE)?;
        let guard = t.get(id)?.context("会话不存在")?;
        Ok(serde_json::from_str(&guard.value())?)
    }

    pub fn touch_title(&self, id: u64, title: String) -> Result<()> {
        let mut meta = self.load_meta(id)?;
        meta.title = title;
        meta.updated_ms = now_ms();
        let wf = self.db.begin_write()?;
        {
            let mut t = wf.open_table(SESSIONS_TABLE)?;
            t.insert(id, serde_json::to_string(&meta)?)?;
        }
        wf.commit()?;
        Ok(())
    }

    // ---- messages ----

    fn msg_key(session_id: u64, seq: u64) -> u128 {
        ((session_id as u128) << 64) | seq as u128
    }

    /// 追加消息，返回序号
    pub fn append_message(&self, session_id: u64, msg: &ChatMessage) -> Result<u64> {
        let mut meta = self.load_meta(session_id)?;
        let seq = meta.seq;
        meta.seq += 1;
        meta.updated_ms = now_ms();
        let json = serde_json::to_string(msg)?;
        let wf = self.db.begin_write()?;
        {
            let mut m = wf.open_table(MESSAGES_TABLE)?;
            m.insert(Self::msg_key(session_id, seq), json)?;
            let mut s = wf.open_table(SESSIONS_TABLE)?;
            s.insert(session_id, serde_json::to_string(&meta)?)?;
        }
        wf.commit()?;
        Ok(seq)
    }

    pub fn messages(&self, session_id: u64) -> Vec<ChatMessage> {
        let mut out = Vec::new();
        let Ok(rf) = self.db.begin_read() else { return out };
        let Ok(t) = rf.open_table(MESSAGES_TABLE) else { return out };
        let lo = (session_id as u128) << 64;
        let hi = lo | u64::MAX as u128;
        let Ok(range) = t.range(lo..=hi) else { return out };
        for row in range.flatten() {
            if let Ok(m) = serde_json::from_str::<ChatMessage>(&row.1.value()) {
                out.push(m);
            }
        }
        out
    }

    /// 重建会话（清空消息，保留 meta）——「重试本轮」用
    pub fn clear_messages(&self, session_id: u64) -> Result<()> {
        let mut meta = self.load_meta(session_id)?;
        meta.seq = 0;
        let wf = self.db.begin_write()?;
        {
            let mut m = wf.open_table(MESSAGES_TABLE)?;
            let lo = (session_id as u128) << 64;
            let hi = lo | u64::MAX as u128;
            let keys: Vec<u128> = m.range(lo..=hi)?.map(|r| r.map(|(k, _)| k.value())).collect::<Result<Vec<_>, _>>()?;
            for k in keys {
                m.remove(k)?;
            }
            let mut s = wf.open_table(SESSIONS_TABLE)?;
            s.insert(session_id, serde_json::to_string(&meta)?)?;
        }
        wf.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rustagent-store-{}", std::process::id()));
        let path = dir.join("db.redb");
        let _ = std::fs::remove_dir_all(&dir);
        {
            let store = Store::open(&path).unwrap();
            let mut s = AppSettings::default();
            s.llm.model = "test-model".into();
            s.gateway_url = "http://10.0.2.2:8765".into();
            store.save_settings(&s).unwrap();
        }
        {
            let store = Store::open(&path).unwrap();
            let s = store.load_settings();
            assert_eq!(s.llm.model, "test-model");
            assert_eq!(s.gateway_url, "http://10.0.2.2:8765");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sessions_and_messages() {
        let dir = std::env::temp_dir().join(format!("rustagent-sess-{}", std::process::id()));
        let path = dir.join("db.redb");
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::open(&path).unwrap();

        let sess = store.create_session("测试").unwrap();
        store
            .append_message(sess.id, &ChatMessage::user("hi"))
            .unwrap();
        store
            .append_message(sess.id, &ChatMessage::assistant("hello"))
            .unwrap();

        let msgs = store.messages(sess.id);
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].content, "hello");

        let list = store.list_sessions();
        assert_eq!(list.len(), 1);

        store.delete_session(sess.id).unwrap();
        assert!(store.list_sessions().is_empty());
        assert!(store.messages(sess.id).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
