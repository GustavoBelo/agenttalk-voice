use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::net::Ipv4Addr;
use std::path::PathBuf;

/// Runtime configuration for `agenttalk-voice`.
/// Precedence: CLI flags > `AGENTTALK_*` env vars > JSON config file > defaults.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub events: String,
    pub voice: VoiceConfig,
    pub gateway: GatewayConfig,
    pub audio: AudioConfig,
    pub stt: SttConfig,
    pub tts: TtsConfig,
    pub adapter: AdapterConfig,
    pub history: HistoryConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    pub mode: String,              // "auto", "live", "local-cascade"
    pub engine_preference: String, // "auto", "gemini-live", "gpt-live-subscription", "local-cascade"
    pub live_ws_path: String,
    pub output_sample_rate: Option<u32>, // 24000 (live default) or 16000 (cascade default)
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
    pub allow_insecure_tailnet: bool,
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
    pub provider: String, // "faster-whisper", "router", "mock"
    pub location: String, // "auto", "this-device", "omarchy", "mac"
    pub fallback_on_error: bool,
    pub health_interval_secs: u64,
    pub prompt: String,
    pub model: String,
    pub language: String,
    pub device: String,
    pub compute_type: String,
    pub cpu_threads: u32,
    pub local_only: bool,
    pub workers: BTreeMap<String, SttWorkerConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SttWorkerConfig {
    pub kind: String, // "whisper-http", "faster-whisper"
    pub url: String,
    pub health_url: String,
    pub expected_latency_ms: u64,
    pub allow_insecure_loopback: bool,
    pub allow_insecure_tailnet: bool,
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
            voice: VoiceConfig::default(),
            gateway: GatewayConfig::default(),
            audio: AudioConfig::default(),
            stt: SttConfig::default(),
            tts: TtsConfig::default(),
            adapter: AdapterConfig::default(),
            history: HistoryConfig::default(),
        }
    }
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            mode: "auto".into(),
            engine_preference: "auto".into(),
            live_ws_path: "/v1/sessions/{session_id}/live".into(),
            output_sample_rate: None,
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
            allow_insecure_tailnet: false,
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
            location: "auto".into(),
            fallback_on_error: true,
            health_interval_secs: 30,
            prompt: String::new(),
            model: "large-v3".into(),
            language: "pt".into(),
            device: "cpu".into(),
            compute_type: "int8".into(),
            cpu_threads: 4,
            local_only: true,
            workers: BTreeMap::new(),
        }
    }
}

impl Default for SttWorkerConfig {
    fn default() -> Self {
        Self {
            kind: "whisper-http".into(),
            url: String::new(),
            health_url: String::new(),
            expected_latency_ms: 0,
            allow_insecure_loopback: false,
            allow_insecure_tailnet: false,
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

pub fn default_config_path() -> Option<PathBuf> {
    default_config_path_with(|k| env::var(k).ok())
}

fn default_config_path_with<F>(get_env: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(dir) = get_env("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("agenttalk").join("voice.json"));
    }
    if let Some(home) = get_env("HOME").filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(home)
                .join(".config")
                .join("agenttalk")
                .join("voice.json"),
        );
    }
    None
}

impl Config {
    pub fn load(path: Option<&str>) -> Result<Self, String> {
        Self::load_with_env(path, |k| env::var(k).ok())
    }

    fn load_with_env<F>(path: Option<&str>, get_env: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let env_path = get_env("AGENTTALK_CONFIG").filter(|v| !v.is_empty());
        let explicit = path
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| env_path.map(PathBuf::from));

        let resolved = match explicit {
            Some(p) => Some(p),
            None => default_config_path_with(&get_env).filter(|p| p.is_file()),
        };

        let mut cfg = if let Some(file_path) = resolved {
            let raw = fs::read_to_string(&file_path)
                .map_err(|e| format!("read config {}: {e}", file_path.display()))?;
            serde_json::from_str::<Config>(&raw)
                .map_err(|e| format!("parse config {}: {e}", file_path.display()))?
        } else {
            Config::default()
        };
        cfg.apply_env_with(&get_env);
        Ok(cfg)
    }

    pub fn apply_env(&mut self) {
        self.apply_env_with(|k| env::var(k).ok());
    }

    fn apply_env_with<F>(&mut self, get_env: F)
    where
        F: Fn(&str) -> Option<String>,
    {
        let set = |key: &str, target: &mut String| {
            if let Some(v) = get_env(key)
                && !v.is_empty()
            {
                *target = v;
            }
        };

        set("AGENTTALK_EVENTS", &mut self.events);
        set("AGENTTALK_VOICE_MODE", &mut self.voice.mode);
        set("AGENTTALK_VOICE_ENGINE", &mut self.voice.engine_preference);
        set("AGENTTALK_LIVE_WS_PATH", &mut self.voice.live_ws_path);
        if let Some(v) = get_env("AGENTTALK_OUTPUT_RATE")
            && let Ok(parsed) = v.parse::<u32>()
        {
            self.voice.output_sample_rate = Some(parsed);
        }
        set("AGENTTALK_GATEWAY_URL", &mut self.gateway.url);
        set("AGENTTALK_GATEWAY_PROTOCOL", &mut self.gateway.protocol);
        set(
            "AGENTTALK_GATEWAY_SESSIONS_PATH",
            &mut self.gateway.sessions_path,
        );
        set(
            "AGENTTALK_GATEWAY_REFRESH_PATH",
            &mut self.gateway.refresh_path,
        );
        set("AGENTTALK_GATEWAY_TOOL", &mut self.gateway.tool_name);
        set("AGENTTALK_CHANNEL", &mut self.gateway.channel);
        set("AGENTTALK_SESSION_ID", &mut self.gateway.session_id);
        set("AGENTTALK_AUTH_MODE", &mut self.gateway.auth.mode);
        set(
            "AGENTTALK_TOKEN_ENDPOINT",
            &mut self.gateway.auth.token_endpoint,
        );
        set(
            "AGENTTALK_AUTHORIZE_URL",
            &mut self.gateway.auth.authorize_url,
        );
        set("AGENTTALK_CLIENT_ID", &mut self.gateway.auth.client_id);

        if get_env("AGENTTALK_SESSION_RESUME").as_deref() == Some("1") {
            self.gateway.resume = true;
        }
        if get_env("AGENTTALK_ALLOW_INSECURE_LOOPBACK").as_deref() == Some("1") {
            self.gateway.allow_insecure_loopback = true;
        }
        if get_env("AGENTTALK_ALLOW_INSECURE_TAILNET").as_deref() == Some("1") {
            self.gateway.allow_insecure_tailnet = true;
        }
        if get_env("AGENTTALK_REMEMBER").as_deref() == Some("1") {
            self.gateway.auth.remember = true;
        }

        set("AGENTTALK_AUDIO_BACKEND", &mut self.audio.backend);
        set("AGENTTALK_AUDIO_DEVICE", &mut self.audio.device);
        set("AGENTTALK_INPUT_DEVICE", &mut self.audio.input_device);
        set("AGENTTALK_OUTPUT_DEVICE", &mut self.audio.output_device);
        if let Some(v) = get_env("AGENTTALK_THRESHOLD")
            && let Ok(parsed) = v.parse::<u16>()
        {
            self.audio.threshold = parsed;
        }
        if get_env("AGENTTALK_SPEAKER_GUARD").as_deref() == Some("1") {
            self.audio.speaker_guard = true;
        }

        set("AGENTTALK_STT_PROVIDER", &mut self.stt.provider);
        set("AGENTTALK_STT_LOCATION", &mut self.stt.location);
        set("AGENTTALK_STT_PROMPT", &mut self.stt.prompt);
        set("AGENTTALK_WHISPER_MODEL", &mut self.stt.model);
        set("AGENTTALK_STT_LANGUAGE", &mut self.stt.language);

        set("AGENTTALK_TTS_PROVIDER", &mut self.tts.provider);
        set("AGENTTALK_TTS_VOICE", &mut self.tts.voice);
        set("AGENTTALK_PIPER_MODEL", &mut self.tts.piper_model);
        set(
            "AGENTTALK_PRIVATE_TTS_MODEL",
            &mut self.tts.private_piper_model,
        );
        set("AGENTTALK_EDGE_TTS_BIN", &mut self.tts.edge_tts_bin);
        set("AGENTTALK_FFMPEG_BIN", &mut self.tts.ffmpeg_bin);

        set("AGENTTALK_PYTHON", &mut self.adapter.python_bin);
        set("AGENTTALK_ADAPTER", &mut self.adapter.script_path);
    }

    /// Reports whether this config will try the gateway Live WebSocket first.
    pub fn will_attempt_live(&self) -> bool {
        self.gateway.protocol == "http"
            && self.voice.mode != "local-cascade"
            && self.voice.engine_preference != "local-cascade"
    }

    /// Resolves the output playback sample rate: explicit override if set,
    /// otherwise 24 kHz for live-capable sessions and 16 kHz for local cascade.
    pub fn effective_output_sample_rate(&self) -> u32 {
        if let Some(rate) = self.voice.output_sample_rate {
            return rate;
        }
        if self.will_attempt_live() {
            24_000
        } else {
            16_000
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        match self.events.as_str() {
            "text" | "jsonl" => {}
            other => {
                return Err(format!(
                    "unsupported events mode {other:?} (want text or jsonl)"
                ));
            }
        }

        match self.voice.mode.as_str() {
            "auto" | "live" | "local-cascade" => {}
            other => {
                return Err(format!(
                    "unsupported voice.mode {other:?} (want auto, live, or local-cascade)"
                ));
            }
        }
        match self.voice.engine_preference.as_str() {
            "auto" | "gemini-live" | "gpt-live-subscription" | "local-cascade" => {}
            other => {
                return Err(format!(
                    "unsupported voice.engine_preference {other:?} (want auto, gemini-live, gpt-live-subscription, or local-cascade)"
                ));
            }
        }
        if let Some(rate) = self.voice.output_sample_rate
            && rate != 16_000
            && rate != 24_000
        {
            return Err(format!(
                "unsupported voice.output_sample_rate {rate} (want 16000 or 24000)"
            ));
        }
        if self.voice.mode != "local-cascade" && self.voice.live_ws_path.trim().is_empty() {
            return Err("voice.live_ws_path must not be empty".into());
        }

        match self.gateway.protocol.as_str() {
            "http" | "mcp" => validate_endpoint_url_with_policy(
                &self.gateway.url,
                self.gateway.allow_insecure_loopback,
                self.gateway.allow_insecure_tailnet,
            )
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
            validate_endpoint_url_with_policy(
                &self.gateway.auth.token_endpoint,
                self.gateway.allow_insecure_loopback,
                self.gateway.allow_insecure_tailnet,
            )
            .map_err(|e| format!("gateway.auth.token_endpoint: {e}"))?;
        }
        if !self.gateway.auth.authorize_url.is_empty() {
            validate_https_only(&self.gateway.auth.authorize_url)
                .map_err(|e| format!("gateway.auth.authorize_url: {e}"))?;
        }

        match self.audio.backend.as_str() {
            "adapter" | "mock" => {}
            other => {
                return Err(format!(
                    "unsupported audio.backend {other:?} (want adapter or mock)"
                ));
            }
        }
        match self.stt.provider.as_str() {
            "faster-whisper" | "router" | "mock" => {}
            other => {
                return Err(format!(
                    "unsupported stt.provider {other:?} (want faster-whisper, router, or mock)"
                ));
            }
        }
        match self.stt.location.as_str() {
            "auto" | "this-device" | "omarchy" | "mac" => {}
            other => {
                return Err(format!(
                    "unsupported stt.location {other:?} (want auto, this-device, omarchy, or mac)"
                ));
            }
        }
        for (name, worker) in &self.stt.workers {
            match worker.kind.as_str() {
                "whisper-http" => {
                    validate_endpoint_url_with_policy(
                        &worker.url,
                        worker.allow_insecure_loopback,
                        worker.allow_insecure_tailnet,
                    )
                    .map_err(|e| format!("stt.workers.{name}.url: {e}"))?;
                    if !worker.health_url.is_empty() {
                        validate_endpoint_url_with_policy(
                            &worker.health_url,
                            worker.allow_insecure_loopback,
                            worker.allow_insecure_tailnet,
                        )
                        .map_err(|e| format!("stt.workers.{name}.health_url: {e}"))?;
                    }
                }
                "faster-whisper" => {}
                other => {
                    return Err(format!(
                        "unsupported stt.workers.{name}.kind {other:?} (want whisper-http or faster-whisper)"
                    ));
                }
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
    validate_endpoint_url_with_policy(raw, allow_insecure_loopback, false)
}

pub fn validate_endpoint_url_with_policy(
    raw: &str,
    allow_insecure_loopback: bool,
    allow_insecure_tailnet: bool,
) -> Result<(), String> {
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
    if scheme == "http" && allow_insecure_tailnet && is_tailnet_cgnat(&host) {
        return Ok(());
    }
    Err(
        "must use https (or http on loopback/tailnet only when explicitly allowed by config)"
            .into(),
    )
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

fn is_tailnet_cgnat(host: &str) -> bool {
    // Tailscale uses the RFC 6598 CGNAT range 100.64.0.0/10.
    host.parse::<Ipv4Addr>()
        .map(|ip| {
            let [a, b, _, _] = ip.octets();
            a == 100 && (b & 0b1100_0000) == 64
        })
        .unwrap_or(false)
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

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            env::temp_dir().join(format!("agenttalk-voice-cfg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_load_xdg_config_fallback_and_precedence() {
        let root = temp_dir("xdg");
        let xdg_cfg = root.join("xdg_config");
        let xdg_file = xdg_cfg.join("agenttalk").join("voice.json");
        fs::create_dir_all(xdg_file.parent().unwrap()).unwrap();
        fs::write(
            &xdg_file,
            r#"{"events":"jsonl","gateway":{"protocol":"mock","channel":"xdg-chan"},"stt":{"model":"small"}}"#,
        )
        .unwrap();

        // 1. Automatically loads XDG_CONFIG_HOME/agenttalk/voice.json when no explicit config is set.
        let cfg = Config::load_with_env(None, |k| match k {
            "XDG_CONFIG_HOME" => Some(xdg_cfg.to_string_lossy().into_owned()),
            "HOME" => Some(root.to_string_lossy().into_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.events, "jsonl");
        assert_eq!(cfg.gateway.protocol, "mock");
        assert_eq!(cfg.gateway.channel, "xdg-chan");
        assert_eq!(cfg.stt.model, "small");

        // 2. Env vars override values loaded from XDG config.
        let cfg = Config::load_with_env(None, |k| match k {
            "XDG_CONFIG_HOME" => Some(xdg_cfg.to_string_lossy().into_owned()),
            "AGENTTALK_CHANNEL" => Some("env-chan".into()),
            "AGENTTALK_WHISPER_MODEL" => Some("medium".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.gateway.channel, "env-chan");
        assert_eq!(cfg.stt.model, "medium");
        assert_eq!(cfg.events, "jsonl");

        // 3. Explicit --config overrides XDG config.
        let explicit_file = root.join("explicit.json");
        fs::write(&explicit_file, r#"{"gateway":{"channel":"explicit-chan"}}"#).unwrap();
        let cfg = Config::load_with_env(Some(explicit_file.to_str().unwrap()), |k| match k {
            "XDG_CONFIG_HOME" => Some(xdg_cfg.to_string_lossy().into_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.gateway.channel, "explicit-chan");
        assert_eq!(cfg.events, "text");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_load_home_config_fallback_and_missing_defaults() {
        let root = temp_dir("home");

        // Missing XDG config falls back cleanly to defaults.
        let cfg = Config::load_with_env(None, |k| match k {
            "HOME" => Some(root.to_string_lossy().into_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.events, "text");
        assert_eq!(cfg.gateway.channel, "voice");

        // Creating $HOME/.config/agenttalk/voice.json is picked up automatically.
        let home_file = root.join(".config").join("agenttalk").join("voice.json");
        fs::create_dir_all(home_file.parent().unwrap()).unwrap();
        fs::write(&home_file, r#"{"gateway":{"channel":"home-chan"}}"#).unwrap();

        let cfg = Config::load_with_env(None, |k| match k {
            "HOME" => Some(root.to_string_lossy().into_owned()),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.gateway.channel, "home-chan");

        let _ = fs::remove_dir_all(&root);
    }
}
