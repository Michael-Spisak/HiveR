//! AI wire types: app requests, the agent WebSocket frames, and model placement over heartbeat.
//! App requests are validated by type (unknown fields rejected). The server forwards the re-serialized
//! struct, never the raw body, so the agent only sees fields we know.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const MAX_TOKENS_CAP: u32 = 4096;
pub const MAX_MESSAGES: usize = 64;
pub const MAX_EMBED_INPUTS: usize = 64;
pub const CHAT_PATH: &str = "/v1/chat/completions";
pub const EMBED_PATH: &str = "/v1/embeddings";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
    #[serde(default)]
    pub stream: bool,
}

impl ChatRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.messages.is_empty() || self.messages.len() > MAX_MESSAGES {
            return Err("messages: 1 to 64 entries");
        }
        if self
            .messages
            .iter()
            .any(|m| !matches!(m.role.as_str(), "system" | "user" | "assistant"))
        {
            return Err("messages.role: system, user or assistant");
        }
        if self
            .max_tokens
            .is_some_and(|t| t == 0 || t > MAX_TOKENS_CAP)
        {
            return Err("max_tokens: 1 to 4096");
        }
        if self.n.is_some_and(|n| n != 1) {
            return Err("n: only 1 is supported");
        }
        if self.temperature.is_some_and(|t| !(0.0..=2.0).contains(&t)) {
            return Err("temperature: 0 to 2");
        }
        if self.top_p.is_some_and(|t| !(0.0..=1.0).contains(&t)) {
            return Err("top_p: 0 to 1");
        }
        if self
            .stop
            .as_ref()
            .is_some_and(|s| s.len() > 4 || s.iter().any(|x| x.len() > 64))
        {
            return Err("stop: up to 4 strings of 64 bytes");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct EmbedRequest {
    pub model: String,
    pub input: Vec<String>,
}

impl EmbedRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.input.is_empty() || self.input.len() > MAX_EMBED_INPUTS {
            return Err("input: 1 to 64 strings");
        }
        if self.input.iter().any(|s| s.len() > 32 * 1024) {
            return Err("input: each string at most 32 KiB");
        }
        Ok(())
    }
}

// ------------------------------------------------------------------ agent socket

/// server -> agent
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ServerFrame {
    #[serde(rename = "ai.request")]
    AiRequest {
        req_id: Uuid,
        path: String,
        body: serde_json::Value,
        stream: bool,
    },
    #[serde(rename = "ai.cancel")]
    AiCancel { req_id: Uuid },
}

/// agent -> server
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum AgentFrame {
    /// Sent on connect and whenever the loaded set changes.
    #[serde(rename = "models")]
    Models { loaded: Vec<String> },
    #[serde(rename = "ai.chunk")]
    AiChunk { req_id: Uuid, data: String },
    #[serde(rename = "ai.end")]
    AiEnd { req_id: Uuid },
    #[serde(rename = "ai.error")]
    AiError { req_id: Uuid, code: String },
}

// ------------------------------------------------------------------ placements over heartbeat

/// What a node should have loaded. The agent reconciles toward this list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlacementSpec {
    pub name: String,
    /// chat | embed
    pub kind: String,
    pub file_url: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub ctx_size: u32,
    pub gpu_layers: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelStatus {
    pub name: String,
    /// downloading | loading | loaded | error
    pub state: String,
    #[serde(default)]
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chat(v: serde_json::Value) -> Result<ChatRequest, serde_json::Error> {
        serde_json::from_value(v)
    }

    #[test]
    fn unknown_fields_are_rejected() {
        assert!(
            chat(json!({"model":"m","messages":[{"role":"user","content":"hi"}],"logit_bias":{}}))
                .is_err()
        );
        assert!(
            chat(json!({"model":"m","messages":[{"role":"user","content":"hi","name":"x"}]}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<EmbedRequest>(json!({"model":"m","input":["a"],"x":1}))
                .is_err()
        );
    }

    #[test]
    fn limits() {
        let ok = chat(
            json!({"model":"m","messages":[{"role":"user","content":"hi"}],"max_tokens":100,"n":1}),
        )
        .unwrap();
        assert!(ok.validate().is_ok());
        for bad in [
            json!({"model":"m","messages":[]}),
            json!({"model":"m","messages":[{"role":"tool","content":"x"}]}),
            json!({"model":"m","messages":[{"role":"user","content":"x"}],"max_tokens":99999}),
            json!({"model":"m","messages":[{"role":"user","content":"x"}],"max_tokens":0}),
            json!({"model":"m","messages":[{"role":"user","content":"x"}],"n":2}),
            json!({"model":"m","messages":[{"role":"user","content":"x"}],"temperature":9.0}),
        ] {
            assert!(chat(bad.clone()).unwrap().validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn frames_round_trip() {
        let id = Uuid::new_v4();
        let f = ServerFrame::AiRequest {
            req_id: id,
            path: CHAT_PATH.into(),
            body: json!({}),
            stream: true,
        };
        let s = serde_json::to_string(&f).unwrap();
        assert!(s.contains("\"type\":\"ai.request\""));
        assert!(matches!(
            serde_json::from_str::<ServerFrame>(&s).unwrap(),
            ServerFrame::AiRequest { .. }
        ));
        assert!(serde_json::from_str::<AgentFrame>("{\"type\":\"evil\"}").is_err());
    }
}
