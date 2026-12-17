//! Remote HTTP v1 contract with `agenttalk-gateway`, including session
//! lifecycle, turns, barge-in interruption, Bearer/OAuth token renewal on 401,
//! session re-creation on 404, MCP Streamable HTTP compatibility, and an
//! in-process mock backend.

use crate::config::GatewayConfig;
use serde::{Deserialize, Serialize};
use std::env;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    #[serde(default)]
    pub channel: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub resumed: bool,
    #[serde(default)]
    pub supports_interrupt: bool,
    #[serde(default)]
    pub scopes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRequest {
    #[serde(skip)]
    pub session_id: String,
    pub text: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub intent: String,
    pub stream: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub client_turn_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnResponse {
    #[serde(default)]
    pub turn_id: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub sensitivity: String, // "general" | "personal"
    #[serde(default)]
    pub interrupted: bool,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub private: bool,
}

impl TurnResponse {
    /// Reports whether this reply must stay on local Piper TTS.
    pub fn is_personal(&self) -> bool {
        self.private
            || matches!(
                self.sensitivity.trim().to_ascii_lowercase().as_str(),
                "personal" | "private"
            )
    }
}

#[derive(Debug, Clone)]
pub enum GatewayError {
    Auth {
        message: String,
        authorize_url: String,
    },
    Api {
        status: u16,
        code: String,
        message: String,
        required_scope: String,
    },
    Transport(String),
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GatewayError::Auth { message, .. } => {
                if message.is_empty() {
                    write!(f, "gateway authorization required")
                } else {
                    write!(f, "{message}")
                }
            }
            GatewayError::Api {
                status,
                code,
                message,
                required_scope,
            } => {
                if !required_scope.is_empty() {
                    write!(
                        f,
                        "gateway {code} ({status}): {message} (required scope: {required_scope})"
                    )
                } else if !message.is_empty() {
                    write!(f, "gateway {code} ({status}): {message}")
                } else {
                    write!(f, "gateway error ({status})")
                }
            }
            GatewayError::Transport(msg) => write!(f, "{msg}"),
        }
    }
}

impl std::error::Error for GatewayError {}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Grant {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_at_unix: u64,
    #[serde(default)]
    pub session_id: String,
}

pub trait TokenStore: Send + Sync {
    fn load(&self) -> Result<Option<Grant>, String>;
    fn save(&self, grant: &Grant) -> Result<(), String>;
}

pub trait Client: Send + Sync {
    fn ensure_session(&self) -> Result<SessionInfo, GatewayError>;
    fn send_turn(&self, req: TurnRequest) -> Result<TurnResponse, GatewayError>;
    fn interrupt(&self, turn_id: &str, reason: &str) -> Result<(), GatewayError>;
    fn close_session(&self) -> Result<(), GatewayError>;

    /// Returns the active bearer token for authenticated WebSocket handshakes, if any.
    fn auth_token(&self) -> Result<Option<String>, GatewayError> {
        Ok(None)
    }

    /// Rotates a rejected bearer token once (used on HTTP 401 during WS upgrade).
    fn renew_auth_token(&self, _rejected_token: &str) -> Result<Option<String>, GatewayError> {
        Ok(None)
    }

    /// Returns the HTTP gateway base URL when live WebSocket transport is supported.
    fn live_base_url(&self) -> Option<String> {
        None
    }
}

pub fn new_client(
    cfg: GatewayConfig,
    store: Option<Arc<dyn TokenStore>>,
) -> Result<Arc<dyn Client>, String> {
    if cfg.protocol == "mock" {
        return Ok(Arc::new(MockClient::new()));
    }
    Ok(Arc::new(HttpClient::new(cfg, store)))
}

struct SessionState {
    access_token: String,
    refresh_token: String,
    expires_at_unix: u64,
    session_id: String,
    session_active: bool,
    supports_interrupt: bool,
}

pub struct HttpClient {
    cfg: GatewayConfig,
    agent: ureq::Agent,
    store: Option<Arc<dyn TokenStore>>,
    state: Mutex<SessionState>,
}

impl HttpClient {
    pub fn new(mut cfg: GatewayConfig, store: Option<Arc<dyn TokenStore>>) -> Self {
        if cfg.sessions_path.is_empty() {
            cfg.sessions_path = "/v1/sessions".into();
        }
        let timeout = Duration::from_millis(if cfg.timeout_ms == 0 {
            40_000
        } else {
            cfg.timeout_ms
        });
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(timeout))
            .build()
            .into();

        let mut state = SessionState {
            access_token: String::new(),
            refresh_token: String::new(),
            expires_at_unix: 0,
            session_id: cfg.session_id.clone(),
            session_active: false,
            supports_interrupt: false,
        };

        if let Some(ref store) = store
            && let Ok(Some(grant)) = store.load()
        {
            state.access_token = grant.access_token;
            state.refresh_token = grant.refresh_token;
            state.expires_at_unix = grant.expires_at_unix;
            if state.session_id.is_empty() {
                state.session_id = grant.session_id;
            }
        }
        if !cfg.auth.token_env.is_empty()
            && let Ok(token) = env::var(&cfg.auth.token_env)
            && !token.trim().is_empty()
        {
            state.access_token = token.trim().to_owned();
        }
        if !cfg.auth.refresh_token_env.is_empty()
            && let Ok(rt) = env::var(&cfg.auth.refresh_token_env)
            && !rt.trim().is_empty()
        {
            state.refresh_token = rt.trim().to_owned();
        }

        Self {
            cfg,
            agent,
            store,
            state: Mutex::new(state),
        }
    }

    fn now_unix() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn current_token(&self) -> Result<String, GatewayError> {
        if self.cfg.auth.mode == "none" {
            return Ok(String::new());
        }
        let (token, expires_at) = {
            let guard = self.state.lock().unwrap();
            (guard.access_token.clone(), guard.expires_at_unix)
        };
        if !token.is_empty() && (expires_at == 0 || Self::now_unix() < expires_at) {
            return Ok(token);
        }
        self.renew(&token)
    }

    fn renew(&self, rejected_token: &str) -> Result<String, GatewayError> {
        let mut guard = self.state.lock().unwrap();

        // Another thread may have already rotated the token while we waited.
        if !guard.access_token.is_empty()
            && guard.access_token != rejected_token
            && (guard.expires_at_unix == 0 || Self::now_unix() < guard.expires_at_unix)
        {
            return Ok(guard.access_token.clone());
        }

        if guard.refresh_token.is_empty() {
            return Err(GatewayError::Auth {
                message: "session expired or unauthorized and no refresh token is available".into(),
                authorize_url: self.cfg.auth.authorize_url.clone(),
            });
        }

        // Discard the old refresh token before sending so a network ambiguity
        // cannot accidentally replay a single-use refresh token.
        let old_refresh = std::mem::take(&mut guard.refresh_token);
        if let Some(ref store) = self.store {
            let _ = store.save(&Grant {
                access_token: guard.access_token.clone(),
                refresh_token: String::new(),
                expires_at_unix: guard.expires_at_unix,
                session_id: guard.session_id.clone(),
            });
        }

        let refresh_url = if !self.cfg.auth.token_endpoint.is_empty() {
            self.cfg.auth.token_endpoint.clone()
        } else {
            join_endpoint(&self.cfg.url, &self.cfg.refresh_path)
        };

        let response = if self.cfg.auth.mode == "oauth" {
            let mut params = vec![
                ("grant_type", "refresh_token"),
                ("refresh_token", old_refresh.as_str()),
            ];
            if !self.cfg.auth.client_id.is_empty() {
                params.push(("client_id", self.cfg.auth.client_id.as_str()));
            }
            self.agent
                .post(&refresh_url)
                .header("Accept", "application/json")
                .send_form(params)
        } else {
            let payload = serde_json::json!({
                "refresh_token": old_refresh,
                "session_id": guard.session_id,
                "client_id": self.cfg.auth.client_id,
            });
            self.agent
                .post(&refresh_url)
                .header("Accept", "application/json")
                .send_json(payload)
        }
        .map_err(|e| GatewayError::Transport(format!("session refresh request failed: {e}")))?;

        let status = response.status().as_u16();
        let body = response
            .into_body()
            .read_to_string()
            .map_err(|e| GatewayError::Transport(format!("read refresh response: {e}")))?;

        if status == 400 || status == 401 {
            return Err(GatewayError::Auth {
                message: format!("session refresh rejected ({status})"),
                authorize_url: self.cfg.auth.authorize_url.clone(),
            });
        }
        if !(200..300).contains(&status) {
            return Err(GatewayError::Transport(format!(
                "session refresh failed with status {status}"
            )));
        }

        #[derive(Deserialize)]
        struct Renewed {
            access_token: String,
            #[serde(default)]
            refresh_token: String,
            #[serde(default)]
            expires_in: u64,
            #[serde(default)]
            session_id: String,
        }

        let renewed: Renewed = serde_json::from_str(&body)
            .map_err(|e| GatewayError::Transport(format!("parse refresh response: {e}")))?;
        if renewed.access_token.trim().is_empty() {
            return Err(GatewayError::Transport(
                "session refresh response missing access_token".into(),
            ));
        }

        guard.access_token = renewed.access_token;
        guard.refresh_token = renewed.refresh_token;
        guard.expires_at_unix = if renewed.expires_in > 0 {
            Self::now_unix().saturating_add(renewed.expires_in)
        } else {
            0
        };
        if !renewed.session_id.is_empty() {
            guard.session_id = renewed.session_id;
        }
        if let Some(ref store) = self.store {
            let _ = store.save(&Grant {
                access_token: guard.access_token.clone(),
                refresh_token: guard.refresh_token.clone(),
                expires_at_unix: guard.expires_at_unix,
                session_id: guard.session_id.clone(),
            });
        }
        Ok(guard.access_token.clone())
    }

    fn create_session(
        &self,
        desired_id: &str,
        token: &str,
    ) -> Result<SessionInfo, (u16, GatewayError)> {
        let endpoint = join_endpoint(&self.cfg.url, &self.cfg.sessions_path);
        let mut body = serde_json::Map::new();
        body.insert(
            "channel".into(),
            serde_json::Value::String(self.cfg.channel.clone()),
        );
        if !desired_id.is_empty() {
            body.insert(
                "session_id".into(),
                serde_json::Value::String(desired_id.to_owned()),
            );
        }
        if self.cfg.resume {
            body.insert("resume".into(), serde_json::Value::Bool(true));
        }

        let mut req = self
            .agent
            .post(&endpoint)
            .header("Accept", "application/json");
        if !token.is_empty() {
            req = req.header("Authorization", &format!("Bearer {token}"));
        }
        let resp = req
            .send_json(serde_json::Value::Object(body))
            .map_err(|e| {
                (
                    0,
                    GatewayError::Transport(format!("create session failed: {e}")),
                )
            })?;

        let status = resp.status().as_u16();
        let raw = resp.into_body().read_to_string().map_err(|e| {
            (
                status,
                GatewayError::Transport(format!("read session response: {e}")),
            )
        })?;

        if !(200..300).contains(&status) {
            return Err((
                status,
                parse_api_error(status, &raw, &self.cfg.auth.authorize_url),
            ));
        }
        let info: SessionInfo = serde_json::from_str(&raw).map_err(|e| {
            (
                status,
                GatewayError::Transport(format!("parse session response: {e}")),
            )
        })?;
        if info.session_id.trim().is_empty() {
            return Err((
                status,
                GatewayError::Transport("gateway session response missing session_id".into()),
            ));
        }
        Ok(info)
    }

    fn do_turn(&self, req: &TurnRequest, token: &str) -> Result<TurnResponse, (u16, GatewayError)> {
        if self.cfg.protocol == "mcp" {
            return self.do_mcp_turn(req, token);
        }
        self.do_http_turn(req, token)
    }

    fn do_http_turn(
        &self,
        req: &TurnRequest,
        token: &str,
    ) -> Result<TurnResponse, (u16, GatewayError)> {
        let base_sessions = self.cfg.sessions_path.trim_end_matches('/');
        let path = format!(
            "{base_sessions}/{}/turns",
            encode_path_segment(&req.session_id)
        );
        let endpoint = join_endpoint(&self.cfg.url, &path);

        let mut http_req = self
            .agent
            .post(&endpoint)
            .header("Accept", "application/json");
        if !token.is_empty() {
            http_req = http_req.header("Authorization", &format!("Bearer {token}"));
        }
        let resp = http_req.send_json(req).map_err(|e| {
            (
                0,
                GatewayError::Transport(format!("gateway request failed: {e}")),
            )
        })?;

        let status = resp.status().as_u16();
        let sensitivity_hdr = resp
            .headers()
            .get("X-AgentTalk-Sensitivity")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let raw = resp.into_body().read_to_string().map_err(|e| {
            (
                status,
                GatewayError::Transport(format!("read gateway response: {e}")),
            )
        })?;

        if !(200..300).contains(&status) {
            return Err((
                status,
                parse_api_error(status, &raw, &self.cfg.auth.authorize_url),
            ));
        }

        let mut parsed: TurnResponse = serde_json::from_str(&raw).map_err(|e| {
            (
                status,
                GatewayError::Transport(format!("parse gateway response: {e}")),
            )
        })?;
        if matches!(sensitivity_hdr.as_str(), "personal" | "private") {
            parsed.private = true;
            parsed.sensitivity = "personal".into();
        }
        parsed.text = parsed.text.trim().to_owned();
        if parsed.text.is_empty() {
            return Err((
                status,
                GatewayError::Transport("gateway returned an empty reply".into()),
            ));
        }
        Ok(parsed)
    }

    fn do_mcp_turn(
        &self,
        req: &TurnRequest,
        token: &str,
    ) -> Result<TurnResponse, (u16, GatewayError)> {
        let tool = if self.cfg.tool_name.is_empty() {
            "ask_agent"
        } else {
            &self.cfg.tool_name
        };
        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": {
                    "question": req.text,
                    "channel": self.cfg.channel,
                    "session_id": req.session_id,
                }
            }
        });

        let mut http_req = self
            .agent
            .post(&self.cfg.url)
            .header("Accept", "application/json");
        if !token.is_empty() {
            http_req = http_req.header("Authorization", &format!("Bearer {token}"));
        }
        if !req.session_id.is_empty() {
            http_req = http_req.header("Mcp-Session-Id", &req.session_id);
        }
        let resp = http_req.send_json(payload).map_err(|e| {
            (
                0,
                GatewayError::Transport(format!("mcp gateway request failed: {e}")),
            )
        })?;

        let status = resp.status().as_u16();
        let mcp_session_id = resp
            .headers()
            .get("Mcp-Session-Id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let sensitivity_hdr = resp
            .headers()
            .get("X-AgentTalk-Sensitivity")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let raw = resp.into_body().read_to_string().map_err(|e| {
            (
                status,
                GatewayError::Transport(format!("read mcp response: {e}")),
            )
        })?;

        if !(200..300).contains(&status) {
            return Err((
                status,
                parse_api_error(status, &raw, &self.cfg.auth.authorize_url),
            ));
        }

        #[derive(Deserialize)]
        struct RpcContent {
            #[serde(rename = "type")]
            kind: String,
            #[serde(default)]
            text: String,
        }
        #[derive(Deserialize, Default)]
        struct RpcMeta {
            #[serde(default)]
            private: bool,
            #[serde(default)]
            sensitivity: String,
        }
        #[derive(Deserialize, Default)]
        struct RpcResult {
            #[serde(rename = "isError", default)]
            is_error: bool,
            #[serde(default)]
            content: Vec<RpcContent>,
            #[serde(rename = "_meta", default)]
            meta: RpcMeta,
        }
        #[derive(Deserialize)]
        struct RpcError {
            message: String,
        }
        #[derive(Deserialize)]
        struct RpcResp {
            #[serde(default)]
            result: RpcResult,
            error: Option<RpcError>,
        }

        let rpc: RpcResp = serde_json::from_str(&raw).map_err(|e| {
            (
                status,
                GatewayError::Transport(format!("parse mcp response: {e}")),
            )
        })?;
        if let Some(err) = rpc.error {
            return Err((
                status,
                GatewayError::Transport(format!("mcp error: {}", err.message)),
            ));
        }
        if rpc.result.is_error {
            return Err((
                status,
                GatewayError::Transport("mcp tool declined the voice request".into()),
            ));
        }

        let text = rpc
            .result
            .content
            .into_iter()
            .filter(|c| c.kind == "text")
            .map(|c| c.text.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if text.is_empty() {
            return Err((
                status,
                GatewayError::Transport("mcp gateway returned an empty reply".into()),
            ));
        }

        let mut out = TurnResponse {
            session_id: mcp_session_id,
            text,
            private: rpc.result.meta.private,
            sensitivity: rpc.result.meta.sensitivity,
            ..Default::default()
        };
        if matches!(sensitivity_hdr.as_str(), "personal" | "private") {
            out.private = true;
            out.sensitivity = "personal".into();
        }
        Ok(out)
    }

    fn remember_session(&self, sid: &str) {
        if sid.is_empty() {
            return;
        }
        let mut guard = self.state.lock().unwrap();
        guard.session_id = sid.to_owned();
        guard.session_active = true;
    }

    fn invalidate_session(&self) {
        let mut guard = self.state.lock().unwrap();
        guard.session_active = false;
        guard.session_id.clear();
    }
}

impl Client for HttpClient {
    fn ensure_session(&self) -> Result<SessionInfo, GatewayError> {
        if self.cfg.protocol == "mcp" {
            let mut guard = self.state.lock().unwrap();
            guard.session_active = true;
            return Ok(SessionInfo {
                session_id: guard.session_id.clone(),
                channel: self.cfg.channel.clone(),
                status: "active".into(),
                ..Default::default()
            });
        }

        let desired_id = {
            let guard = self.state.lock().unwrap();
            if guard.session_active && !guard.session_id.is_empty() {
                return Ok(SessionInfo {
                    session_id: guard.session_id.clone(),
                    channel: self.cfg.channel.clone(),
                    status: "active".into(),
                    supports_interrupt: guard.supports_interrupt,
                    ..Default::default()
                });
            }
            guard.session_id.clone()
        };

        let token = self.current_token()?;
        let info = match self.create_session(&desired_id, &token) {
            Ok(info) => info,
            Err((401, _)) if self.cfg.auth.mode != "none" => {
                let renewed = self.renew(&token)?;
                self.create_session(&desired_id, &renewed)
                    .map_err(|(status, err)| {
                        if status == 401 {
                            GatewayError::Auth {
                                message: "gateway rejected renewed token while creating session"
                                    .into(),
                                authorize_url: self.cfg.auth.authorize_url.clone(),
                            }
                        } else {
                            err
                        }
                    })?
            }
            Err((_, err)) => return Err(err),
        };

        let mut guard = self.state.lock().unwrap();
        guard.session_id = info.session_id.clone();
        guard.session_active = true;
        guard.supports_interrupt = info.supports_interrupt;
        Ok(info)
    }

    fn send_turn(&self, mut req: TurnRequest) -> Result<TurnResponse, GatewayError> {
        if req.intent.is_empty() {
            req.intent = "auto".into();
        }
        if self.cfg.protocol == "http" {
            let info = self.ensure_session()?;
            req.session_id = info.session_id;
        }

        let mut token = self.current_token()?;
        match self.do_turn(&req, &token) {
            Ok(resp) => {
                self.remember_session(&resp.session_id);
                Ok(resp)
            }
            Err((401, _)) if self.cfg.auth.mode != "none" => {
                token = self.renew(&token)?;
                match self.do_turn(&req, &token) {
                    Ok(resp) => {
                        self.remember_session(&resp.session_id);
                        Ok(resp)
                    }
                    Err((401, _)) => Err(GatewayError::Auth {
                        message: "gateway rejected renewed session token".into(),
                        authorize_url: self.cfg.auth.authorize_url.clone(),
                    }),
                    Err((404, _)) if self.cfg.protocol == "http" => {
                        self.invalidate_session();
                        let info = self.ensure_session()?;
                        req.session_id = info.session_id;
                        let resp = self.do_turn(&req, &token).map_err(|(_, e)| e)?;
                        self.remember_session(&resp.session_id);
                        Ok(resp)
                    }
                    Err((_, err)) => Err(err),
                }
            }
            Err((404, _)) if self.cfg.protocol == "http" => {
                self.invalidate_session();
                let info = self.ensure_session()?;
                req.session_id = info.session_id;
                let resp = self.do_turn(&req, &token).map_err(|(_, e)| e)?;
                self.remember_session(&resp.session_id);
                Ok(resp)
            }
            Err((_, err)) => Err(err),
        }
    }

    fn interrupt(&self, turn_id: &str, reason: &str) -> Result<(), GatewayError> {
        if self.cfg.protocol != "http" {
            return Ok(());
        }
        let sid = {
            let guard = self.state.lock().unwrap();
            if !guard.session_active || guard.session_id.is_empty() {
                return Ok(());
            }
            guard.session_id.clone()
        };

        let token = self.current_token()?;
        let base_sessions = self.cfg.sessions_path.trim_end_matches('/');
        let path = format!("{base_sessions}/{}/interrupt", encode_path_segment(&sid));
        let endpoint = join_endpoint(&self.cfg.url, &path);

        let mut http_req = self
            .agent
            .post(&endpoint)
            .header("Accept", "application/json");
        if !token.is_empty() {
            http_req = http_req.header("Authorization", &format!("Bearer {token}"));
        }
        let resp = http_req
            .send_json(serde_json::json!({ "turn_id": turn_id, "reason": reason }))
            .map_err(|e| GatewayError::Transport(format!("interrupt request failed: {e}")))?;

        let status = resp.status().as_u16();
        // 501 interrupt_not_supported is a graceful no-op per v1 contract.
        if status == 501 || (200..300).contains(&status) {
            return Ok(());
        }
        Err(GatewayError::Transport(format!(
            "gateway interrupt returned status {status}"
        )))
    }

    fn close_session(&self) -> Result<(), GatewayError> {
        if self.cfg.protocol != "http" {
            return Ok(());
        }
        let sid = {
            let mut guard = self.state.lock().unwrap();
            if !guard.session_active || guard.session_id.is_empty() {
                return Ok(());
            }
            guard.session_active = false;
            guard.session_id.clone()
        };

        let token = self.current_token()?;
        let base_sessions = self.cfg.sessions_path.trim_end_matches('/');
        let path = format!("{base_sessions}/{}", encode_path_segment(&sid));
        let endpoint = join_endpoint(&self.cfg.url, &path);

        let mut http_req = self.agent.delete(&endpoint);
        if !token.is_empty() {
            http_req = http_req.header("Authorization", &format!("Bearer {token}"));
        }
        let _ = http_req.call();
        Ok(())
    }

    fn auth_token(&self) -> Result<Option<String>, GatewayError> {
        if self.cfg.auth.mode == "none" {
            return Ok(None);
        }
        let tok = self.current_token()?;
        Ok((!tok.is_empty()).then_some(tok))
    }

    fn renew_auth_token(&self, rejected_token: &str) -> Result<Option<String>, GatewayError> {
        if self.cfg.auth.mode == "none" {
            return Ok(None);
        }
        let tok = self.renew(rejected_token)?;
        Ok((!tok.is_empty()).then_some(tok))
    }

    fn live_base_url(&self) -> Option<String> {
        (self.cfg.protocol == "http" && !self.cfg.url.trim().is_empty())
            .then(|| self.cfg.url.clone())
    }
}

fn parse_api_error(status: u16, body: &str, authorize_url: &str) -> GatewayError {
    #[derive(Deserialize)]
    struct Inner {
        #[serde(default)]
        code: String,
        #[serde(default)]
        message: String,
        #[serde(default)]
        required_scope: String,
    }
    #[derive(Deserialize)]
    struct Envelope {
        error: Option<Inner>,
    }

    if let Ok(env) = serde_json::from_str::<Envelope>(body)
        && let Some(inner) = env.error
    {
        if status == 401 {
            return GatewayError::Auth {
                message: inner.message,
                authorize_url: authorize_url.to_owned(),
            };
        }
        return GatewayError::Api {
            status,
            code: inner.code,
            message: inner.message,
            required_scope: inner.required_scope,
        };
    }

    if status == 401 {
        return GatewayError::Auth {
            message: format!("gateway unauthorized ({status})"),
            authorize_url: authorize_url.to_owned(),
        };
    }
    GatewayError::Api {
        status,
        code: "http_error".into(),
        message: format!("gateway returned status {status}"),
        required_scope: String::new(),
    }
}

fn join_endpoint(base: &str, path: &str) -> String {
    if path.is_empty() {
        return base.to_owned();
    }
    let clean_base = base.trim_end_matches('/');
    let clean_path = path.trim_start_matches('/');
    format!("{clean_base}/{clean_path}")
}

pub(crate) fn encode_path_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Deterministic in-process backend for offline terminal and overlay validation.
pub struct MockClient {
    counter: AtomicUsize,
}

impl MockClient {
    pub fn new() -> Self {
        Self {
            counter: AtomicUsize::new(0),
        }
    }
}

impl Default for MockClient {
    fn default() -> Self {
        Self::new()
    }
}

impl Client for MockClient {
    fn ensure_session(&self) -> Result<SessionInfo, GatewayError> {
        Ok(SessionInfo {
            session_id: "mock-session-1".into(),
            channel: "voice".into(),
            agent: "mock".into(),
            status: "active".into(),
            resumed: false,
            supports_interrupt: true,
            scopes: vec!["voice:turn".into()],
        })
    }

    fn send_turn(&self, req: TurnRequest) -> Result<TurnResponse, GatewayError> {
        let turn_num = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        let sid = if req.session_id.is_empty() {
            "mock-session-1".to_owned()
        } else {
            req.session_id
        };
        let lower = req.text.to_lowercase();
        let personal = req.intent == "personal_read"
            || lower.contains("agenda")
            || lower.contains("tarefas")
            || lower.contains("private")
            || lower.contains("privado");

        if personal {
            Ok(TurnResponse {
                turn_id: format!("mock-turn-{turn_num}"),
                session_id: sid,
                status: "completed".into(),
                text: format!("Simulated personal summary for turn {turn_num}."),
                sensitivity: "personal".into(),
                private: true,
                ..Default::default()
            })
        } else {
            Ok(TurnResponse {
                turn_id: format!("mock-turn-{turn_num}"),
                session_id: sid,
                status: "completed".into(),
                text: format!("Simulated response {turn_num}: {}", req.text.trim()),
                sensitivity: "general".into(),
                private: false,
                ..Default::default()
            })
        }
    }

    fn interrupt(&self, _turn_id: &str, _reason: &str) -> Result<(), GatewayError> {
        Ok(())
    }

    fn close_session(&self) -> Result<(), GatewayError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn spawn_http_server<F>(handler: F) -> (String, thread::JoinHandle<()>)
    where
        F: Fn(
                &str,
                &str,
                &[(String, String)],
                &str,
            ) -> (u16, Vec<(&'static str, &'static str)>, String)
            + Send
            + Sync
            + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let h = Arc::clone(&handler);
                thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or("");
                    let path = parts.next().unwrap_or("");
                    let mut headers = Vec::new();
                    let mut content_len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0
                            || line == "\r\n"
                            || line == "\n"
                        {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            let key = k.trim().to_ascii_lowercase();
                            let val = v.trim().to_owned();
                            if key == "content-length" {
                                content_len = val.parse().unwrap_or(0);
                            }
                            headers.push((key, val));
                        }
                    }
                    let mut body = vec![0u8; content_len];
                    if content_len > 0 {
                        let _ = reader.read_exact(&mut body);
                    }
                    let body_str = String::from_utf8_lossy(&body);
                    let (status, extra_headers, resp_body) = h(method, path, &headers, &body_str);
                    let mut out = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                        resp_body.len()
                    );
                    for (k, v) in extra_headers {
                        out.push_str(&format!("{k}: {v}\r\n"));
                    }
                    out.push_str("\r\n");
                    out.push_str(&resp_body);
                    let mut writer = stream;
                    let _ = writer.write_all(out.as_bytes());
                });
            }
        });
        (format!("http://127.0.0.1:{port}"), handle)
    }

    struct MemoryStore(Mutex<Option<Grant>>);
    impl TokenStore for MemoryStore {
        fn load(&self) -> Result<Option<Grant>, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn save(&self, grant: &Grant) -> Result<(), String> {
            *self.0.lock().unwrap() = Some(grant.clone());
            Ok(())
        }
    }

    #[test]
    fn test_v1_session_turn_interrupt_and_401_renewal() {
        let refreshes = Arc::new(AtomicUsize::new(0));
        let interrupts = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));

        let r_ref = Arc::clone(&refreshes);
        let i_ref = Arc::clone(&interrupts);
        let c_ref = Arc::clone(&closes);

        let (base_url, _srv) = spawn_http_server(move |method, path, headers, body| {
            let auth = headers
                .iter()
                .find(|(k, _)| k == "authorization")
                .map(|(_, v)| v.as_str())
                .unwrap_or("");
            match (method, path) {
                ("POST", "/v1/sessions/refresh") => {
                    if !body.contains("rt-initial") {
                        return (
                            401,
                            vec![],
                            r#"{"error":{"code":"unauthorized","message":"bad refresh"}}"#.into(),
                        );
                    }
                    r_ref.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        vec![],
                        r#"{"access_token":"fresh-token","refresh_token":"rt-rotated","expires_in":3600}"#.into(),
                    )
                }
                ("POST", "/v1/sessions") => {
                    if auth != "Bearer fresh-token" {
                        return (
                            401,
                            vec![],
                            r#"{"error":{"code":"unauthorized","message":"expired"}}"#.into(),
                        );
                    }
                    (
                        201,
                        vec![],
                        r#"{"session_id":"sess-42","channel":"voice","agent":"hermes","status":"active","supports_interrupt":true}"#.into(),
                    )
                }
                ("POST", "/v1/sessions/sess-42/turns") => {
                    if auth != "Bearer fresh-token" {
                        return (
                            401,
                            vec![],
                            r#"{"error":{"code":"unauthorized","message":"expired"}}"#.into(),
                        );
                    }
                    (
                        200,
                        vec![],
                        r#"{"turn_id":"turn-1","session_id":"sess-42","status":"completed","text":"Você tem duas reuniões.","sensitivity":"personal"}"#.into(),
                    )
                }
                ("POST", "/v1/sessions/sess-42/interrupt") => {
                    i_ref.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        vec![],
                        r#"{"session_id":"sess-42","turn_id":"turn-1","interrupted":true}"#.into(),
                    )
                }
                ("DELETE", "/v1/sessions/sess-42") => {
                    c_ref.fetch_add(1, Ordering::SeqCst);
                    (
                        200,
                        vec![],
                        r#"{"session_id":"sess-42","status":"closed"}"#.into(),
                    )
                }
                _ => (
                    404,
                    vec![],
                    r#"{"error":{"code":"not_found","message":"unknown"}}"#.into(),
                ),
            }
        });

        let store = Arc::new(MemoryStore(Mutex::new(Some(Grant {
            access_token: "expired-token".into(),
            refresh_token: "rt-initial".into(),
            expires_at_unix: 0,
            session_id: String::new(),
        }))));

        let mut cfg = GatewayConfig {
            url: base_url,
            allow_insecure_loopback: true,
            ..Default::default()
        };
        cfg.auth.mode = "bearer".into();
        cfg.auth.token_env.clear();
        cfg.auth.refresh_token_env.clear();

        let client = HttpClient::new(cfg, Some(store));
        let resp = client
            .send_turn(TurnRequest {
                session_id: String::new(),
                text: "Qual minha agenda?".into(),
                intent: "auto".into(),
                stream: false,
                client_turn_id: "ct-1".into(),
            })
            .expect("send_turn failed");

        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        assert!(resp.is_personal());
        assert_eq!(resp.session_id, "sess-42");
        assert_eq!(resp.turn_id, "turn-1");

        client.interrupt(&resp.turn_id, "barge_in").unwrap();
        client.close_session().unwrap();
        assert_eq!(interrupts.load(Ordering::SeqCst), 1);
        assert_eq!(closes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_403_permission_denied() {
        let (base_url, _srv) = spawn_http_server(|method, path, _, _| {
            match (method, path) {
            ("POST", "/v1/sessions") => (201, vec![], r#"{"session_id":"sess-1","channel":"voice"}"#.into()),
            ("POST", "/v1/sessions/sess-1/turns") => (
                403,
                vec![],
                r#"{"error":{"code":"permission_denied","message":"Missing scope","required_scope":"personal:read"}}"#.into(),
            ),
            _ => (404, vec![], "{}".into()),
        }
        });

        let store = Arc::new(MemoryStore(Mutex::new(Some(Grant {
            access_token: "limited-token".into(),
            ..Default::default()
        }))));
        let mut cfg = GatewayConfig {
            url: base_url,
            allow_insecure_loopback: true,
            ..Default::default()
        };
        cfg.auth.mode = "bearer".into();
        cfg.auth.token_env.clear();
        cfg.auth.refresh_token_env.clear();

        let client = HttpClient::new(cfg, Some(store));
        let err = client
            .send_turn(TurnRequest {
                session_id: String::new(),
                text: "Minha agenda".into(),
                intent: "personal_read".into(),
                stream: false,
                client_turn_id: String::new(),
            })
            .unwrap_err();

        match err {
            GatewayError::Api {
                status: 403,
                code,
                required_scope,
                ..
            } => {
                assert_eq!(code, "permission_denied");
                assert_eq!(required_scope, "personal:read");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }
}
