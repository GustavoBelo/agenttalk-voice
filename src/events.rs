//! Normalized session lifecycle events and stdin control commands matching
//! the local CLI contract shared with `agenttalk-omarchy`.

use crate::config::validate_https_only;
use crate::stt_router::SttLocation;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{self, BufRead, Write};
use std::str::FromStr;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;

pub const STATE_STARTING: &str = "starting";
pub const STATE_LISTENING: &str = "listening";
pub const STATE_PROCESSING: &str = "processing";
pub const STATE_SPEAKING: &str = "speaking";
pub const STATE_AUTHORIZE: &str = "authorize";
pub const STATE_ERROR: &str = "error";
pub const STATE_CLOSING: &str = "closing";

pub const ENGINE_GEMINI_LIVE: &str = "gemini-live";
pub const ENGINE_GPT_LIVE_SUBSCRIPTION: &str = "gpt-live-subscription";
pub const ENGINE_LOCAL_CASCADE: &str = "local-cascade";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnginePreference {
    Auto,
    GeminiLive,
    GptLiveSubscription,
    LocalCascade,
}

impl EnginePreference {
    pub fn as_str(self) -> &'static str {
        match self {
            EnginePreference::Auto => "auto",
            EnginePreference::GeminiLive => ENGINE_GEMINI_LIVE,
            EnginePreference::GptLiveSubscription => ENGINE_GPT_LIVE_SUBSCRIPTION,
            EnginePreference::LocalCascade => ENGINE_LOCAL_CASCADE,
        }
    }
}

impl fmt::Display for EnginePreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EnginePreference {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(EnginePreference::Auto),
            ENGINE_GEMINI_LIVE => Ok(EnginePreference::GeminiLive),
            ENGINE_GPT_LIVE_SUBSCRIPTION => Ok(EnginePreference::GptLiveSubscription),
            ENGINE_LOCAL_CASCADE => Ok(EnginePreference::LocalCascade),
            other => Err(format!(
                "unsupported engine {other:?} (want auto, gemini-live, gpt-live-subscription, or local-cascade)"
            )),
        }
    }
}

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

/// Metadata event emitted alongside `state` events for overlays and status UIs.
/// Clients that only understand `type: "state"` safely ignore `type: "meta"`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MetaEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub engine: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gemini_credit_remaining_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gemini_credit_cap_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gemini_credit_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt_location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt_worker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stt_latency_ms: Option<u64>,
}

impl MetaEvent {
    pub fn new(engine: impl Into<String>) -> Self {
        Self {
            kind: "meta".into(),
            engine: engine.into(),
            gemini_credit_remaining_usd: None,
            gemini_credit_cap_usd: None,
            gemini_credit_status: None,
            fallback_reason: None,
            stt_location: None,
            stt_worker: None,
            stt_latency_ms: None,
        }
    }
}

/// Live control commands accepted over `stdin` JSONL from overlays such as `agenttalk-omarchy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlCommand {
    SetSttLocation(SttLocation),
    SetEngine(EnginePreference),
}

/// Parses one JSONL line from `stdin` into a `ControlCommand`.
/// Blank lines and non-`cmd` objects return `Ok(None)` so unknown framing stays non-fatal.
pub fn parse_control_line(line: &str) -> Result<Option<ControlCommand>, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    #[derive(Deserialize)]
    struct RawCmd {
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        action: String,
        #[serde(default)]
        value: String,
    }

    let raw: RawCmd =
        serde_json::from_str(trimmed).map_err(|e| format!("parse control json: {e}"))?;
    if raw.kind != "cmd" {
        return Ok(None);
    }

    match raw.action.trim() {
        "set_stt_location" => Ok(Some(ControlCommand::SetSttLocation(SttLocation::from_str(
            &raw.value,
        )?))),
        "set_engine" => Ok(Some(ControlCommand::SetEngine(EnginePreference::from_str(
            &raw.value,
        )?))),
        other => Err(format!("unsupported control action {other:?}")),
    }
}

/// Spawns a detached daemon reader over a `BufRead` source (typically `stdin`).
/// EOF exits the reader quietly without terminating the voice session so
/// callers that launch with `/dev/null` remain unaffected.
pub fn spawn_control_reader<R: BufRead + Send + 'static>(
    mut reader: R,
) -> Receiver<ControlCommand> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => return,
                Ok(_) => match parse_control_line(&line) {
                    Ok(Some(cmd)) => {
                        if tx.send(cmd).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {}
                    Err(e) => eprintln!("agenttalk-voice: ignoring invalid control line: {e}"),
                },
                Err(_) => return,
            }
        }
    });
    rx
}

/// Thread-safe emitter writing state and meta events to stdout or a custom writer.
#[derive(Clone)]
pub struct Emitter {
    jsonl: bool,
    out: Arc<Mutex<Box<dyn Write + Send>>>,
    last_state: Arc<Mutex<Option<String>>>,
}

impl Emitter {
    pub fn stdout(mode: &str) -> Self {
        Self::new(mode, Box::new(io::stdout()))
    }

    pub fn new(mode: &str, writer: Box<dyn Write + Send>) -> Self {
        Self {
            jsonl: mode == "jsonl",
            out: Arc::new(Mutex::new(writer)),
            last_state: Arc::new(Mutex::new(None)),
        }
    }

    pub fn state(&self, state: &str) {
        if let Ok(mut last) = self.last_state.lock() {
            if last.as_deref() == Some(state) {
                return;
            }
            *last = Some(state.to_owned());
        }
        self.emit(Event {
            kind: "state".into(),
            state: state.into(),
            message: None,
            url: None,
        });
    }

    pub fn error(&self, message: &str) {
        if let Ok(mut last) = self.last_state.lock() {
            *last = None;
        }
        let trimmed = message.trim();
        self.emit(Event {
            kind: "state".into(),
            state: STATE_ERROR.into(),
            message: (!trimmed.is_empty()).then(|| trimmed.to_owned()),
            url: None,
        });
    }

    pub fn authorize(&self, auth_url: &str, message: &str) -> Result<(), String> {
        if let Ok(mut last) = self.last_state.lock() {
            *last = None;
        }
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

    /// Emits a `type: "meta"` event with engine, Gemini credit, and STT routing metadata.
    pub fn meta(&self, mut event: MetaEvent) {
        event.kind = "meta".into();
        if let Ok(mut out) = self.out.lock() {
            if self.jsonl {
                if let Ok(line) = serde_json::to_string(&event) {
                    let _ = writeln!(out, "{line}");
                    let _ = out.flush();
                }
            } else {
                let mut line = format!("[agenttalk-voice] meta engine={}", event.engine);
                if let Some(rem) = event.gemini_credit_remaining_usd {
                    line.push_str(&format!(" gemini_remaining=${rem:.2}"));
                }
                if let Some(cap) = event.gemini_credit_cap_usd {
                    line.push_str(&format!(" gemini_cap=${cap:.2}"));
                }
                if let Some(status) = &event.gemini_credit_status {
                    line.push_str(&format!(" gemini_status={status}"));
                }
                if let Some(reason) = &event.fallback_reason {
                    line.push_str(&format!(" fallback={reason}"));
                }
                if let Some(loc) = &event.stt_location {
                    line.push_str(&format!(" stt_location={loc}"));
                }
                if let Some(worker) = &event.stt_worker {
                    line.push_str(&format!(" stt_worker={worker}"));
                }
                if let Some(ms) = event.stt_latency_ms {
                    line.push_str(&format!(" stt_latency_ms={ms}"));
                }
                let _ = writeln!(out, "{line}");
                let _ = out.flush();
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_meta_event_jsonl_schema() {
        let mut meta = MetaEvent::new(ENGINE_GEMINI_LIVE);
        meta.gemini_credit_remaining_usd = Some(8.42);
        meta.gemini_credit_cap_usd = Some(9.00);
        meta.gemini_credit_status = Some("ok".into());
        meta.stt_location = Some("auto".into());
        meta.stt_worker = Some("omarchy".into());
        meta.stt_latency_ms = Some(270);

        let val: serde_json::Value = serde_json::to_value(&meta).unwrap();
        assert_eq!(val["type"], "meta");
        assert_eq!(val["engine"], "gemini-live");
        assert_eq!(val["gemini_credit_remaining_usd"], 8.42);
        assert_eq!(val["gemini_credit_cap_usd"], 9.00);
        assert_eq!(val["gemini_credit_status"], "ok");
        assert_eq!(val["stt_location"], "auto");
        assert_eq!(val["stt_worker"], "omarchy");
        assert_eq!(val["stt_latency_ms"], 270);
        assert!(val.get("fallback_reason").is_none());
    }

    #[test]
    fn test_parse_control_commands() {
        assert_eq!(
            parse_control_line(r#"{"type":"cmd","action":"set_stt_location","value":"mac"}"#)
                .unwrap(),
            Some(ControlCommand::SetSttLocation(SttLocation::Mac))
        );
        assert_eq!(
            parse_control_line(
                r#"{"type":"cmd","action":"set_engine","value":"gpt-live-subscription"}"#
            )
            .unwrap(),
            Some(ControlCommand::SetEngine(
                EnginePreference::GptLiveSubscription
            ))
        );
        assert_eq!(parse_control_line("   \n").unwrap(), None);
        assert_eq!(parse_control_line(r#"{"type":"other"}"#).unwrap(), None);
        assert!(
            parse_control_line(r#"{"type":"cmd","action":"set_stt_location","value":"mars"}"#)
                .is_err()
        );
        assert!(parse_control_line(r#"{"type":"cmd","action":"unknown","value":"x"}"#).is_err());
    }
}
