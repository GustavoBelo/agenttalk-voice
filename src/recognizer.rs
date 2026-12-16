use crate::config::Config;
use crate::voice::TurnToken;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

pub trait Transcriber: Send + Sync {
    fn transcribe(&self, turn: &TurnToken, pcm: &[u8]) -> Result<String, String>;
    fn close(&self);
}

struct WhisperInner {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

pub struct WhisperRecognizer {
    inner: Mutex<WhisperInner>,
}

impl WhisperRecognizer {
    pub fn start(cfg: &Config, adapter_path: &str) -> Result<Self, String> {
        let mut child = Command::new(&cfg.adapter.python_bin)
            .args(["-B", adapter_path, "transcribe"])
            .env("AGENTTALK_WHISPER_MODEL", &cfg.stt.model)
            .env("AGENTTALK_STT_LANGUAGE", &cfg.stt.language)
            .env("AGENTTALK_STT_DEVICE", &cfg.stt.device)
            .env("AGENTTALK_STT_COMPUTE_TYPE", &cfg.stt.compute_type)
            .env("AGENTTALK_STT_THREADS", cfg.stt.cpu_threads.to_string())
            .env(
                "AGENTTALK_STT_LOCAL_ONLY",
                if cfg.stt.local_only { "1" } else { "0" },
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("spawn whisper recognizer: {e}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "missing whisper stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "missing whisper stdout".to_string())?;

        Ok(Self {
            inner: Mutex::new(WhisperInner {
                child,
                stdin: Some(stdin),
                stdout: BufReader::new(stdout),
            }),
        })
    }
}

impl Transcriber for WhisperRecognizer {
    fn transcribe(&self, turn: &TurnToken, pcm: &[u8]) -> Result<String, String> {
        let mut guard = self.inner.lock().unwrap();
        if turn.is_cancelled() {
            return Err("turn cancelled".into());
        }
        let stdin = guard
            .stdin
            .as_mut()
            .ok_or_else(|| "whisper recognizer closed".to_string())?;
        let len = u32::try_from(pcm.len()).map_err(|_| "utterance too large".to_string())?;
        stdin
            .write_all(&len.to_le_bytes())
            .and_then(|_| stdin.write_all(pcm))
            .and_then(|_| stdin.flush())
            .map_err(|e| format!("whisper write: {e}"))?;

        let mut line = String::new();
        let n = guard
            .stdout
            .read_line(&mut line)
            .map_err(|e| format!("whisper read: {e}"))?;
        if n == 0 {
            return Err("whisper recognizer exited unexpectedly".into());
        }
        serde_json::from_str::<String>(line.trim()).map_err(|e| format!("whisper json: {e}"))
    }

    fn close(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.stdin.take();
            let _ = guard.child.kill();
            let _ = guard.child.wait();
        }
    }
}

pub struct MockRecognizer {
    utterances: Vec<String>,
    index: Mutex<usize>,
}

impl MockRecognizer {
    pub fn new(utterances: Vec<String>) -> Self {
        let utterances = if utterances.is_empty() {
            vec![
                "Olá AgentTalk".into(),
                "Qual é a minha agenda hoje?".into(),
            ]
        } else {
            utterances
        };
        Self {
            utterances,
            index: Mutex::new(0),
        }
    }
}

impl Transcriber for MockRecognizer {
    fn transcribe(&self, turn: &TurnToken, _pcm: &[u8]) -> Result<String, String> {
        if turn.is_cancelled() {
            return Err("turn cancelled".into());
        }
        let mut idx = self.index.lock().unwrap();
        let i = *idx;
        *idx += 1;
        if i < self.utterances.len() {
            Ok(self.utterances[i].clone())
        } else {
            Ok(format!("Simulated utterance {}", i + 1))
        }
    }

    fn close(&self) {}
}
