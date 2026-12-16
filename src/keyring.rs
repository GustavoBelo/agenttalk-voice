//! Linux Secret Service (`secret-tool`) token persistence, adapted from
//! `emily-home/voice/session_keyring.py`.

use crate::gateway::{Grant, TokenStore};
use std::io::Write;
use std::process::{Command, Stdio};

pub struct SecretToolStore {
    service: String,
    endpoint: String,
}

impl SecretToolStore {
    pub fn new(service: &str, endpoint: &str) -> Self {
        let svc = if service.trim().is_empty() {
            "agenttalk-voice"
        } else {
            service.trim()
        };
        Self {
            service: svc.to_owned(),
            endpoint: endpoint.to_owned(),
        }
    }

    fn attributes(&self) -> [&str; 4] {
        ["application", &self.service, "endpoint", &self.endpoint]
    }
}

impl TokenStore for SecretToolStore {
    fn load(&self) -> Result<Option<Grant>, String> {
        let output = Command::new("secret-tool")
            .arg("lookup")
            .args(self.attributes())
            .output()
            .map_err(|e| format!("secret-tool lookup: {e}"))?;

        if !output.status.success() {
            if output.status.code() == Some(1) && output.stderr.is_empty() {
                return Ok(None);
            }
            return Err(format!("secret-tool lookup failed ({})", output.status));
        }

        let grant: Grant = serde_json::from_slice(&output.stdout)
            .map_err(|e| format!("decode keyring grant: {e}"))?;
        Ok(Some(grant))
    }

    fn save(&self, grant: &Grant) -> Result<(), String> {
        let payload = serde_json::to_vec(grant).map_err(|e| e.to_string())?;
        let mut child = Command::new("secret-tool")
            .arg("store")
            .arg(format!("--label={}", self.service))
            .args(self.attributes())
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("secret-tool store: {e}"))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(&payload)
                .map_err(|e| format!("secret-tool write: {e}"))?;
        }
        let status = child
            .wait()
            .map_err(|e| format!("secret-tool wait: {e}"))?;
        if !status.success() {
            return Err(format!("secret-tool store failed ({status})"));
        }
        Ok(())
    }
}
