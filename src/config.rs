use serde::{Deserialize, Serialize};
use std::env;
use std::fs;
use std::path::Path;

/// Runtime configuration for `agenttalk-voice`.
/// Precedence: CLI flags > `AGENTTALK_*` env vars > JSON config file > defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub events: String,
    pub gateway: GatewayConfig,
    pub audio: AudioConfig,
    pub stt: SttConfig,
    pub tts: TtsConfig,
    pub adapter: AdapterConfig,
    pub history: HistoryConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GatewayConfig {
    pub url: String,
    pub protocol: String, // "http", "mcp", "mock"
    pub sessions_path: String,
    pub refresh_path: String,
    pub tool_name: String,
    pub channel: String,
    pub session_id: String,
    pub resume: bool,
    pub timeout_ms: u64,
    pub allow_insecure_loopback: bool,
    pub auth: AuthConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AuthConfig {
    pub mode: String, // "none", "bearer", "oauth"
    pub token_env: String,
    pub refresh_token_env: String,
    pub token_endpoint: String,
    pub authorize_url: String,
    pub client_id: String,
    pub keyring_service: String,
    pub remember: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub backend: String, // "adapter", "mock"
    pub device: String,
    pub input_device: String,
    pub output_device: String,
    pub threshold: u16,
    pub speaker_guard: bool,
    pub echo_decay_ms: u64,
    pub mock_utterances: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SttConfig {
    pub provider: String, // "faster-whisper", "mock"
    pub model: String,
    pub language: String,
    pub device: String,
    pub compute_type: String,
    pub cpu_threads: u32,
    pub local_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TtsConfig {
    pub provider: String, // "edge-tts", "piper", "mock"
    pub voice: String,
    pub piper_model: String,
    pub private_provider: String, // "piper" (default) or "mock"
    pub private_piper_model: String,
    pub edge_tts_bin: String,
    pub ffmpeg_bin: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AdapterConfig {
    pub python_bin: String,
    pub script_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    pub max_turns: usize,
    pub max_runes: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            events: "text".into(),
            gateway: GatewayConfig::default(),
            audio: AudioConfig::default(),
            stt: SttConfig::default(),
            tts: TtsConfig::default(),
            adapter: AdapterConfig::default(),
            history: HistoryConfig::default(),
        }
    }
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            protocol: "http".into(),
            sessions_path: "/v1/sessions".into(),
            refresh_path: "/v1/sessions/refresh".into(),
            tool_name: "ask_agent".into(),
            channel: "voice".into(),
            session_id: String::new(),
            resume: false,
            timeout_ms: 40_000,
            allow_insecure_loopback: false,
            auth: AuthConfig::default(),
        }
    }
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            mode: "none".into(),
            token_env: "AGENTTALK_TOKEN".into(),
            refresh_token_env: "AGENTTALK_REFRESH_TOKEN".into(),
            token_endpoint: String::new(),
            authorize_url: String::new(),
            client_id: String::new(),
            keyring_service: "agenttalk-voice".into(),
            remember: false,
        }
    }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            backend: "adapter".into(),
            device: String::new(),
            input_device: String::new(),
            output_device: String::new(),
            threshold: 0,
            speaker_guard: false,
            echo_decay_ms: 550,
            mock_utterances: Vec::new(),
        }
    }
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            provider: "faster-whisper".into(),
            model: "large-v3".into(),
            language: "pt".into(),
            device: "cpu".into(),
            compute_type: "int8".into(),
            cpu_threads: 4,
            local_only: true,
        }
    }
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            provider: "edge-tts".into(),
            voice: "pt-BR-FranciscaNeural".into(),
            piper_model: String::new(),
            private_provider: "piper".into(),
            private_piper_model: String::new(),
            edge_tts_bin: "edge-tts".into(),
            ffmpeg_bin: "ffmpeg".into(),
        }
    }
}

impl Default for AdapterConfig {
    fn default() -> Self {
        Self {
            python_bin: "python3".into(),
            script_path: String::new(),
        }
    }
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            max_turns: 1,
            max_runes: 1000,
        }
    }
}

impl Config {
    pub fn load(path: Option<&str>) -> Result<Self, String> {
        let env_path = env::var("AGENTTALK_CONFIG").ok().filter(|v| !v.is_empty());
        let resolved = path.filter(|v| !v.is_empty()).map(str::to_owned).or(env_path);

        let mut cfg = if let Some(file_path) = resolved {
            let raw = fs::read_to_string(Path::new(&file_path))
                .map_err(|e| format!("read config {file_path}: {e}"))?;
            serde_json::from_str::<Config>(&raw)
                .map_err(|e| format!("parse config {file_path}: {e}"))?
        } else {
            Config::default()
        };
        cfg.apply_env();
        Ok(cfg)
    }

    pub fn apply_env(&mut self) {
        let set = |key: &str, target: &mut String| {
            if let Ok(v) = env::var(key)
                && !v.is_empty()
            {
                *target = v;
            }
        };

        set("AGENTTALK_EVENTS", &mut self.events);
        set("AGENTTALK_GATEWAY_URL", &mut self.gateway.url);
        set("AGENTTALK_GATEWAY_PROTOCOL", &mut self.gateway.protocol);
        set("AGENTTALK_GATEWAY_SESSIONS_PATH", &mut self.gateway.sessions_path);
        set("AGENTTALK_GATEWAY_REFRESH_PATH", &mut self.gateway.refresh_path);
        set("AGENTTALK_GATEWAY_TOOL", &mut self.gateway.tool_name);
        set("AGENTTALK_CHANNEL", &mut self.gateway.channel);
        set("AGENTTALK_SESSION_ID", &mut self.gateway.session_id);
        set("AGENTTALK_AUTH_MODE", &mut self.gateway.auth.mode);
        set("AGENTTALK_TOKEN_ENDPOINT", &mut self.gateway.auth.token_endpoint);
        set("AGENTTALK_AUTHORIZE_URL", &mut self.gateway.auth.authorize_url);
        set("AGENTTALK_CLIENT_ID", &mut self.gateway.auth.client_id);

        if env::var("AGENTTALK_SESSION_RESUME").as_deref() == Ok("1") {
            self.gateway.resume = true;
        }
        if env::var("AGENTTALK_ALLOW_INSECURE_LOOPBACK").as_deref() == Ok("1") {
            self.gateway.allow_insecure_loopback = true;
        }
        if env::var("AGENTTALK_REMEMBER").as_deref() == Ok("1") {
            self.gateway.auth.remember = true;
        }

        set("AGENTTALK_AUDIO_BACKEND", &mut self.audio.backend);
        set("AGENTTALK_AUDIO_DEVICE", &mut self.audio.device);
        set("AGENTTALK_INPUT_DEVICE", &mut self.audio.input_device);
        set("AGENTTALK_OUTPUT_DEVICE", &mut self.audio.output_device);
        if let Ok(v) = env::var("AGENTTALK_THRESHOLD")
            && let Ok(parsed) = v.parse::<u16>()
        {
            self.audio.threshold = parsed;
        }
        if env::var("AGENTTALK_SPEAKER_GUARD").as_deref() == Ok("1") {
            self.audio.speaker_guard = true;
        }

        set("AGENTTALK_STT_PROVIDER", &mut self.stt.provider);
        set("AGENTTALK_WHISPER_MODEL", &mut self.stt.model);
        set("AGENTTALK_STT_LANGUAGE", &mut self.stt.language);

        set("AGENTTALK_TTS_PROVIDER", &mut self.tts.provider);
        set("AGENTTALK_TTS_VOICE", &mut self.tts.voice);
        set("AGENTTALK_PIPER_MODEL", &mut self.tts.piper_model);
        set("AGENTTALK_PRIVATE_TTS_MODEL", &mut self.tts.private_piper_model);
        set("AGENTTALK_EDGE_TTS_BIN", &mut self.tts.edge_tts_bin);
        set("AGENTTALK_FFMPEG_BIN", &mut self.tts.ffmpeg_bin);

        set("AGENTTALK_PYTHON", &mut self.adapter.python_bin);
        set("AGENTTALK_ADAPTER", &mut self.adapter.script_path);
    }

    pub fn validate(&self) -> Result<(), String> {
        match self.events.as_str() {
            "text" | "jsonl" => {}
            other => return Err(format!("unsupported events mode {other:?} (want text or jsonl)")),
        }

        match self.gateway.protocol.as_str() {
            "http" | "mcp" => validate_endpoint_url(&self.gateway.url, self.gateway.allow_insecure_loopback)
                .map_err(|e| format!("gateway.url: {e}"))?,
            "mock" => {}
            other => {
                return Err(format!(
                    "unsupported gateway.protocol {other:?} (want http, mcp, or mock)"
                ));
            }
        }

        match self.gateway.auth.mode.as_str() {
            "none" | "bearer" | "oauth" => {}
            other => {
                return Err(format!(
                    "unsupported gateway.auth.mode {other:?} (want none, bearer, or oauth)"
                ));
            }
        }

        if !self.gateway.auth.token_endpoint.is_empty() {
            validate_endpoint_url(&self.gateway.auth.token_endpoint, self.gateway.allow_insecure_loopback)
                .map_err(|e| format!("gateway.auth.token_endpoint: {e}"))?;
        }
        if !self.gateway.auth.authorize_url.is_empty() {
            validate_https_only(&self.gateway.auth.authorize_url)
                .map_err(|e| format!("gateway.auth.authorize_url: {e}"))?;
        }

        match self.audio.backend.as_str() {
            "adapter" | "mock" => {}
            other => return Err(format!("unsupported audio.backend {other:?} (want adapter or mock)")),
        }
        match self.stt.provider.as_str() {
            "faster-whisper" | "mock" => {}
            other => {
                return Err(format!(
                    "unsupported stt.provider {other:?} (want faster-whisper or mock)"
                ));
            }
        }
        match self.tts.provider.as_str() {
            "edge-tts" | "piper" | "mock" => {}
            other => {
                return Err(format!(
                    "unsupported tts.provider {other:?} (want edge-tts, piper, or mock)"
                ));
            }
        }

        // Enforce local-only synthesis for personal/private content.
        match self.tts.private_provider.as_str() {
            "" | "piper" | "mock" => {}
            other => {
                return Err(format!(
                    "tts.private_provider {other:?} is not allowed: personal content must stay on local piper (or mock in tests)"
                ));
            }
        }

        Ok(())
    }
}

pub fn validate_endpoint_url(raw: &str, allow_insecure_loopback: bool) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("must be configured".into());
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return Err("must be a clean URL without query or fragment".into());
    }
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| "missing URL scheme".to_string())?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("must be a clean URL without embedded credentials".into());
    }
    let host = extract_host(authority);
    if host.is_empty() {
        return Err("missing hostname".into());
    }
    if scheme == "https" {
        return Ok(());
    }
    if scheme == "http" && allow_insecure_loopback && is_loopback_host(&host) {
        return Ok(());
    }
    Err("must use https (or http on loopback only when allow_insecure_loopback is enabled)".into())
}

pub fn validate_https_only(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .ok_or_else(|| "must be an https URL".to_string())?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || extract_host(authority).is_empty() {
        return Err("must be an https URL without embedded credentials".into());
    }
    Ok(())
}

fn extract_host(authority: &str) -> String {
    if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next().unwrap_or("").to_lowercase()
    } else {
        authority.split(':').next().unwrap_or("").to_lowercase()
    }
}

fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_rejects_cloud_private_tts() {
        let mut cfg = Config::default();
        cfg.gateway.protocol = "mock".into();
        cfg.tts.private_provider = "edge-tts".into();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn test_validate_endpoint_security() {
        let mut cfg = Config::default();
        cfg.gateway.url = "http://example.com".into();
        cfg.gateway.allow_insecure_loopback = true;
        assert!(cfg.validate().is_err());

        cfg.gateway.url = "http://127.0.0.1:8787".into();
        assert!(cfg.validate().is_ok());

        cfg.gateway.allow_insecure_loopback = false;
        assert!(cfg.validate().is_err());

        cfg.gateway.url = "https://gateway.example.com".into();
        assert!(cfg.validate().is_ok());
    }
}
