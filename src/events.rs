//! Normalized session lifecycle events matching the local CLI contract
//! shared with `agenttalk-omarchy`.

use crate::config::validate_https_only;
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
use std::sync::{Arc, Mutex};

pub const STATE_STARTING: &str = "starting";
pub const STATE_LISTENING: &str = "listening";
pub const STATE_PROCESSING: &str = "processing";
pub const STATE_SPEAKING: &str = "speaking";
pub const STATE_AUTHORIZE: &str = "authorize";
pub const STATE_ERROR: &str = "error";
pub const STATE_CLOSING: &str = "closing";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Event {
    #[serde(rename = "type")]
    pub kind: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Thread-safe emitter writing state transitions to stdout or a custom writer.
#[derive(Clone)]
pub struct Emitter {
    jsonl: bool,
    out: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl Emitter {
    pub fn stdout(mode: &str) -> Self {
        Self::new(mode, Box::new(io::stdout()))
    }

    pub fn new(mode: &str, writer: Box<dyn Write + Send>) -> Self {
        Self {
            jsonl: mode == "jsonl",
            out: Arc::new(Mutex::new(writer)),
        }
    }

    pub fn state(&self, state: &str) {
        self.emit(Event {
            kind: "state".into(),
            state: state.into(),
            message: None,
            url: None,
        });
    }

    pub fn error(&self, message: &str) {
        let trimmed = message.trim();
        self.emit(Event {
            kind: "state".into(),
            state: STATE_ERROR.into(),
            message: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
            url: None,
        });
    }

    pub fn authorize(&self, auth_url: &str, message: &str) -> Result<(), String> {
        let trimmed_url = auth_url.trim();
        validate_https_only(trimmed_url)?;
        let trimmed_msg = message.trim();
        self.emit(Event {
            kind: "state".into(),
            state: STATE_AUTHORIZE.into(),
            message: (!trimmed_msg.is_empty()).then(|| trimmed_msg.to_owned()),
            url: Some(trimmed_url.to_owned()),
        });
        Ok(())
    }

    /// Logs user/assistant transcripts in `text` mode only so `jsonl` stdout stays clean.
    pub fn transcript(&self, role: &str, text: &str) {
        if self.jsonl {
            return;
        }
        if let Ok(mut out) = self.out.lock() {
            let _ = writeln!(out, "[agenttalk-voice] {role}: {}", text.trim());
            let _ = out.flush();
        }
    }

    pub fn emit(&self, event: Event) {
        if let Ok(mut out) = self.out.lock() {
            if self.jsonl {
                if let Ok(line) = serde_json::to_string(&event) {
                    let _ = writeln!(out, "{line}");
                    let _ = out.flush();
                }
            } else {
                let mut line = format!("[agenttalk-voice] state={}", event.state);
                if let Some(msg) = &event.message {
                    line.push_str(&format!(" message={msg:?}"));
                }
                if let Some(url) = &event.url {
                    line.push_str(&format!(" url={url}"));
                }
                let _ = writeln!(out, "{line}");
                let _ = out.flush();
            }
        }
    }
}
