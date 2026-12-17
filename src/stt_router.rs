//! Multi-worker STT router (`auto | this-device | omarchy | mac`) with
//! `whisper.cpp` HTTP multipart recognition, periodic health checks,
//! EWMA latency ranking, and same-turn failover.

use crate::config::{Config, SttConfig, SttWorkerConfig};
use crate::recognizer::{Transcriber, WhisperRecognizer};
use crate::voice::{SAMPLE_RATE, TurnToken};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const EWMA_ALPHA: f64 = 0.3;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(1_500);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_HEALTH_TIMEOUT: Duration = Duration::from_millis(600);
const DEFAULT_COOLDOWN: Duration = Duration::from_secs(20);
const HEALTH_POLL_SLICE: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SttLocation {
    Auto,
    ThisDevice,
    Omarchy,
    Mac,
}

impl SttLocation {
    pub fn as_str(self) -> &'static str {
        match self {
            SttLocation::Auto => "auto",
            SttLocation::ThisDevice => "this-device",
            SttLocation::Omarchy => "omarchy",
            SttLocation::Mac => "mac",
        }
    }
}

impl fmt::Display for SttLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SttLocation {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(SttLocation::Auto),
            "this-device" => Ok(SttLocation::ThisDevice),
            "omarchy" => Ok(SttLocation::Omarchy),
            "mac" => Ok(SttLocation::Mac),
            other => Err(format!(
                "unsupported stt.location {other:?} (want auto, this-device, omarchy, or mac)"
            )),
        }
    }
}

/// Snapshot of current STT routing state for `meta` events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SttStatus {
    pub location: SttLocation,
    pub active_worker: Option<String>,
    pub latency_ms: Option<u64>,
}

/// Packs mono PCM16LE bytes into a 44-byte RIFF/WAVE container in memory.
pub fn encode_wav_pcm16le(pcm: &[u8], sample_rate: u32) -> Result<Vec<u8>, String> {
    if !pcm.len().is_multiple_of(2) {
        return Err("PCM16LE buffer length must be even".into());
    }
    let data_len = u32::try_from(pcm.len()).map_err(|_| "PCM buffer exceeds WAV 4 GiB limit")?;
    let riff_size = data_len
        .checked_add(36)
        .ok_or_else(|| "WAV size overflow".to_string())?;
    let byte_rate = sample_rate
        .checked_mul(2)
        .ok_or_else(|| "invalid WAV sample rate".to_string())?;

    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // AudioFormat = PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // NumChannels = 1 (mono)
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // BlockAlign = 1 * 16 / 8
    out.extend_from_slice(&16u16.to_le_bytes()); // BitsPerSample = 16
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    Ok(out)
}

/// HTTP multipart client for `whisper.cpp`'s `whisper-server` (`POST /inference`, `GET /health`).
pub struct WhisperHttpRecognizer {
    url: String,
    health_url: String,
    language: String,
    prompt: String,
    agent: ureq::Agent,
    health_agent: ureq::Agent,
}

impl WhisperHttpRecognizer {
    pub fn new(url: String, health_url: String, language: String, prompt: String) -> Self {
        Self::with_timeouts(
            url,
            health_url,
            language,
            prompt,
            DEFAULT_CONNECT_TIMEOUT,
            DEFAULT_READ_TIMEOUT,
            DEFAULT_HEALTH_TIMEOUT,
        )
    }

    pub fn with_timeouts(
        url: String,
        health_url: String,
        language: String,
        prompt: String,
        connect_timeout: Duration,
        read_timeout: Duration,
        health_timeout: Duration,
    ) -> Self {
        let resolved_health = if health_url.trim().is_empty() {
            derive_health_url(&url)
        } else {
            health_url
        };
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_connect(Some(connect_timeout))
            .timeout_recv_response(Some(read_timeout))
            .timeout_recv_body(Some(read_timeout))
            .build()
            .into();
        let health_agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(health_timeout))
            .build()
            .into();
        Self {
            url,
            health_url: resolved_health,
            language,
            prompt,
            agent,
            health_agent,
        }
    }

    pub fn health_check(&self) -> bool {
        if self.health_url.is_empty() {
            return false;
        }
        match self.health_agent.get(&self.health_url).call() {
            Ok(resp) => (200..300).contains(&resp.status().as_u16()),
            Err(_) => false,
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn health_url(&self) -> &str {
        &self.health_url
    }
}

impl Transcriber for WhisperHttpRecognizer {
    fn transcribe(&self, turn: &TurnToken, pcm: &[u8]) -> Result<String, String> {
        if turn.is_cancelled() {
            return Err("turn cancelled".into());
        }
        if pcm.is_empty() {
            return Ok(String::new());
        }
        let wav = encode_wav_pcm16le(pcm, SAMPLE_RATE)?;
        let boundary = pick_multipart_boundary(&wav);
        let body = build_multipart_body(&boundary, &wav, &self.language, &self.prompt);
        let content_type = format!("multipart/form-data; boundary={boundary}");

        let resp = self
            .agent
            .post(&self.url)
            .header("Content-Type", &content_type)
            .header("Accept", "text/plain, application/json")
            .send(&body)
            .map_err(|e| format!("whisper-http request failed: {e}"))?;

        if turn.is_cancelled() {
            return Err("turn cancelled".into());
        }

        let status = resp.status().as_u16();
        let raw = resp
            .into_body()
            .read_to_string()
            .map_err(|e| format!("whisper-http read body failed: {e}"))?;

        if !(200..300).contains(&status) {
            return Err(format!(
                "whisper-http returned status {status}: {}",
                raw.trim()
            ));
        }

        Ok(parse_whisper_response(&raw))
    }

    fn close(&self) {}
}

fn derive_health_url(inference_url: &str) -> String {
    let trimmed = inference_url.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return String::new();
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return String::new();
    }
    format!("{scheme}://{authority}/health")
}

fn pick_multipart_boundary(wav: &[u8]) -> String {
    let mut seq = 0u32;
    loop {
        let candidate = if seq == 0 {
            "----agenttalk-whisper-boundary-9f3a7c1d".to_string()
        } else {
            format!("----agenttalk-whisper-boundary-9f3a7c1d-{seq}")
        };
        let bytes = candidate.as_bytes();
        if !wav.windows(bytes.len()).any(|w| w == bytes) {
            return candidate;
        }
        seq = seq.wrapping_add(1);
    }
}

fn build_multipart_body(boundary: &str, wav: &[u8], language: &str, prompt: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(wav.len() + 512);
    out.extend_from_slice(
        format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(wav);
    out.extend_from_slice(b"\r\n");

    let mut push_field = |name: &str, val: &str| {
        out.extend_from_slice(
            format!(
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"{name}\"\r\n\r\n\
                 {val}\r\n"
            )
            .as_bytes(),
        );
    };

    push_field("response_format", "text");
    if !language.trim().is_empty() {
        push_field("language", language.trim());
    }
    if !prompt.trim().is_empty() {
        push_field("prompt", prompt.trim());
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    out
}

fn parse_whisper_response(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        #[derive(Deserialize)]
        struct JsonResp {
            #[serde(default)]
            text: String,
        }
        if let Ok(parsed) = serde_json::from_str::<JsonResp>(trimmed) {
            return parsed.text.trim().to_owned();
        }
    }
    trimmed.to_owned()
}

pub type LocalFallbackFactory = Box<dyn Fn() -> Result<Arc<dyn Transcriber>, String> + Send + Sync>;

struct LocalFallbackSlot {
    factory: LocalFallbackFactory,
    instance: Mutex<Option<Arc<dyn Transcriber>>>,
}

impl LocalFallbackSlot {
    fn new(factory: LocalFallbackFactory) -> Self {
        Self {
            factory,
            instance: Mutex::new(None),
        }
    }

    fn get_or_start(&self) -> Result<Arc<dyn Transcriber>, String> {
        let mut guard = self.instance.lock().unwrap();
        if let Some(ref existing) = *guard {
            return Ok(Arc::clone(existing));
        }
        let created = (self.factory)()?;
        *guard = Some(Arc::clone(&created));
        Ok(created)
    }

    fn close(&self) {
        if let Ok(mut guard) = self.instance.lock()
            && let Some(existing) = guard.take()
        {
            existing.close();
        }
    }
}

enum WorkerBackend {
    Http(WhisperHttpRecognizer),
    LocalAdapter(Arc<LocalFallbackSlot>),
}

impl WorkerBackend {
    fn health_check(&self) -> bool {
        match self {
            WorkerBackend::Http(h) => h.health_check(),
            WorkerBackend::LocalAdapter(_) => true,
        }
    }

    fn transcribe(&self, turn: &TurnToken, pcm: &[u8]) -> Result<String, String> {
        match self {
            WorkerBackend::Http(h) => h.transcribe(turn, pcm),
            WorkerBackend::LocalAdapter(slot) => slot.get_or_start()?.transcribe(turn, pcm),
        }
    }

    fn close(&self) {
        match self {
            WorkerBackend::Http(h) => h.close(),
            WorkerBackend::LocalAdapter(slot) => slot.close(),
        }
    }
}

#[derive(Debug, Clone)]
struct WorkerHealth {
    healthy: bool,
    ewma_ms: f64,
    last_latency_ms: Option<u64>,
    cooldown_until: Option<Instant>,
}

struct RouterState {
    location: SttLocation,
    fallback_on_error: bool,
    workers: BTreeMap<String, WorkerHealth>,
    active_worker: Option<String>,
    last_latency_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct SttRouterOptions {
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub health_timeout: Duration,
    pub cooldown_duration: Duration,
    pub run_background_health: bool,
}

impl Default for SttRouterOptions {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            read_timeout: DEFAULT_READ_TIMEOUT,
            health_timeout: DEFAULT_HEALTH_TIMEOUT,
            cooldown_duration: DEFAULT_COOLDOWN,
            run_background_health: true,
        }
    }
}

type StatusCallback = Arc<dyn Fn(SttStatus) + Send + Sync>;

/// Routes STT requests across local and tailnet `whisper-server` workers
/// with health probes, EWMA latency tracking, and same-turn failover.
pub struct SttRouter {
    backends: Arc<BTreeMap<String, WorkerBackend>>,
    state: Arc<Mutex<RouterState>>,
    local_fallback: Option<Arc<LocalFallbackSlot>>,
    cooldown_duration: Duration,
    stop_health: Arc<AtomicBool>,
    health_thread: Mutex<Option<thread::JoinHandle<()>>>,
    on_status_change: Mutex<Option<StatusCallback>>,
}

impl SttRouter {
    /// Builds a router from full runtime `Config`, wiring lazy `faster-whisper`
    /// fallback when an adapter path is available.
    pub fn from_config(cfg: &Config, adapter_path: Option<String>) -> Result<Self, String> {
        let local_factory: Option<LocalFallbackFactory> =
            adapter_path.filter(|p| !p.is_empty()).map(|path| {
                let cfg_clone = cfg.clone();
                let factory: LocalFallbackFactory = Box::new(move || {
                    let rec = WhisperRecognizer::start(&cfg_clone, &path)?;
                    Ok(Arc::new(rec) as Arc<dyn Transcriber>)
                });
                factory
            });
        Self::new(&cfg.stt, local_factory, SttRouterOptions::default())
    }

    pub fn new(
        stt_cfg: &SttConfig,
        local_fallback: Option<LocalFallbackFactory>,
        opts: SttRouterOptions,
    ) -> Result<Self, String> {
        let location = SttLocation::from_str(&stt_cfg.location)?;
        let fallback_slot = local_fallback.map(|f| Arc::new(LocalFallbackSlot::new(f)));

        let mut backends = BTreeMap::new();
        let mut health_map = BTreeMap::new();

        for (name, wcfg) in &stt_cfg.workers {
            let expected_ms = default_expected_latency_ms(name, wcfg);
            let backend = match wcfg.kind.as_str() {
                "whisper-http" => WorkerBackend::Http(WhisperHttpRecognizer::with_timeouts(
                    wcfg.url.clone(),
                    wcfg.health_url.clone(),
                    stt_cfg.language.clone(),
                    stt_cfg.prompt.clone(),
                    opts.connect_timeout,
                    opts.read_timeout,
                    opts.health_timeout,
                )),
                "faster-whisper" => {
                    let Some(ref slot) = fallback_slot else {
                        return Err(format!(
                            "stt.workers.{name} uses faster-whisper but no local adapter is configured"
                        ));
                    };
                    WorkerBackend::LocalAdapter(Arc::clone(slot))
                }
                other => {
                    return Err(format!("unsupported stt.workers.{name}.kind {other:?}"));
                }
            };
            backends.insert(name.clone(), backend);
            health_map.insert(
                name.clone(),
                WorkerHealth {
                    healthy: true,
                    ewma_ms: expected_ms as f64,
                    last_latency_ms: None,
                    cooldown_until: None,
                },
            );
        }

        let backends = Arc::new(backends);
        let state = Arc::new(Mutex::new(RouterState {
            location,
            fallback_on_error: stt_cfg.fallback_on_error,
            workers: health_map,
            active_worker: None,
            last_latency_ms: None,
        }));

        let router = Self {
            backends: Arc::clone(&backends),
            state: Arc::clone(&state),
            local_fallback: fallback_slot,
            cooldown_duration: opts.cooldown_duration,
            stop_health: Arc::new(AtomicBool::new(false)),
            health_thread: Mutex::new(None),
            on_status_change: Mutex::new(None),
        };

        router.probe_now();

        if opts.run_background_health && !backends.is_empty() {
            let interval = Duration::from_secs(if stt_cfg.health_interval_secs == 0 {
                30
            } else {
                stt_cfg.health_interval_secs
            });
            let stop_bg = Arc::clone(&router.stop_health);
            let backends_bg = Arc::clone(&backends);
            let state_bg = Arc::clone(&state);
            let handle = thread::spawn(move || {
                let mut next_probe = Instant::now() + interval;
                while !stop_bg.load(Ordering::Acquire) {
                    if Instant::now() >= next_probe {
                        probe_all(&backends_bg, &state_bg);
                        next_probe = Instant::now() + interval;
                    }
                    thread::sleep(HEALTH_POLL_SLICE);
                }
            });
            *router.health_thread.lock().unwrap() = Some(handle);
        }

        Ok(router)
    }

    pub fn set_status_callback(&self, cb: StatusCallback) {
        *self.on_status_change.lock().unwrap() = Some(cb);
    }

    pub fn probe_now(&self) {
        probe_all(&self.backends, &self.state);
    }

    pub fn location(&self) -> SttLocation {
        self.state.lock().unwrap().location
    }

    pub fn set_location(&self, location: SttLocation) {
        let snap = {
            let mut guard = self.state.lock().unwrap();
            guard.location = location;
            snapshot_from_state(&guard, self.local_fallback.is_some())
        };
        self.notify_status(snap);
    }

    pub fn snapshot(&self) -> SttStatus {
        let guard = self.state.lock().unwrap();
        snapshot_from_state(&guard, self.local_fallback.is_some())
    }

    pub fn worker_ewma_ms(&self, name: &str) -> Option<f64> {
        self.state
            .lock()
            .unwrap()
            .workers
            .get(name)
            .map(|w| w.ewma_ms)
    }

    pub fn worker_is_healthy(&self, name: &str) -> Option<bool> {
        self.state
            .lock()
            .unwrap()
            .workers
            .get(name)
            .map(|w| w.healthy)
    }

    fn notify_status(&self, status: SttStatus) {
        if let Some(cb) = self.on_status_change.lock().unwrap().clone() {
            cb(status);
        }
    }

    fn candidate_plan(&self) -> (Vec<String>, bool) {
        let now = Instant::now();
        let guard = self.state.lock().unwrap();
        let allow_local_fallback = self.local_fallback.is_some();

        let is_in_cooldown = |w: &WorkerHealth| w.cooldown_until.is_some_and(|until| until > now);

        match guard.location {
            SttLocation::ThisDevice => {
                // Strictly local: never touch any remote/tailnet worker.
                let mut list = Vec::new();
                if let Some(w) = guard.workers.get("this-device")
                    && !is_in_cooldown(w)
                    && w.healthy
                {
                    list.push("this-device".to_string());
                } else if guard.workers.contains_key("this-device") && !allow_local_fallback {
                    // Try configured local worker once even if probe failed when no adapter fallback exists.
                    list.push("this-device".to_string());
                }
                (list, allow_local_fallback)
            }
            SttLocation::Auto => {
                let mut healthy: Vec<(&String, &WorkerHealth)> = guard
                    .workers
                    .iter()
                    .filter(|(_, w)| w.healthy && !is_in_cooldown(w))
                    .collect();
                healthy.sort_by(|(na, wa), (nb, wb)| {
                    wa.ewma_ms
                        .total_cmp(&wb.ewma_ms)
                        .then_with(|| worker_tiebreak(na).cmp(&worker_tiebreak(nb)))
                        .then_with(|| na.cmp(nb))
                });

                let mut list: Vec<String> = healthy.into_iter().map(|(n, _)| n.clone()).collect();
                if list.is_empty() {
                    // If every worker failed health check or is in cooldown, attempt non-cooled-down
                    // workers by expected latency before giving up to local fallback.
                    let mut remaining: Vec<(&String, &WorkerHealth)> = guard
                        .workers
                        .iter()
                        .filter(|(_, w)| !is_in_cooldown(w))
                        .collect();
                    remaining.sort_by(|(na, wa), (nb, wb)| {
                        wa.ewma_ms
                            .total_cmp(&wb.ewma_ms)
                            .then_with(|| worker_tiebreak(na).cmp(&worker_tiebreak(nb)))
                            .then_with(|| na.cmp(nb))
                    });
                    list.extend(remaining.into_iter().map(|(n, _)| n.clone()));
                }
                (list, allow_local_fallback)
            }
            SttLocation::Omarchy => {
                let mut list = Vec::new();
                if guard.workers.contains_key("omarchy") {
                    list.push("omarchy".to_string());
                }
                if guard.fallback_on_error {
                    for fallback_name in ["mac", "this-device"] {
                        if let Some(w) = guard.workers.get(fallback_name)
                            && !is_in_cooldown(w)
                            && !list.iter().any(|n| n == fallback_name)
                        {
                            list.push(fallback_name.to_string());
                        }
                    }
                    let mut extras: Vec<(&String, &WorkerHealth)> = guard
                        .workers
                        .iter()
                        .filter(|(n, w)| {
                            !list.iter().any(|x| x == *n) && w.healthy && !is_in_cooldown(w)
                        })
                        .collect();
                    extras.sort_by(|(na, wa), (nb, wb)| {
                        wa.ewma_ms.total_cmp(&wb.ewma_ms).then_with(|| na.cmp(nb))
                    });
                    list.extend(extras.into_iter().map(|(n, _)| n.clone()));
                    (list, allow_local_fallback)
                } else {
                    (list, false)
                }
            }
            SttLocation::Mac => {
                let mut list = Vec::new();
                if guard.workers.contains_key("mac") {
                    list.push("mac".to_string());
                }
                if guard.fallback_on_error {
                    for fallback_name in ["omarchy", "this-device"] {
                        if let Some(w) = guard.workers.get(fallback_name)
                            && !is_in_cooldown(w)
                            && !list.iter().any(|n| n == fallback_name)
                        {
                            list.push(fallback_name.to_string());
                        }
                    }
                    let mut extras: Vec<(&String, &WorkerHealth)> = guard
                        .workers
                        .iter()
                        .filter(|(n, w)| {
                            !list.iter().any(|x| x == *n) && w.healthy && !is_in_cooldown(w)
                        })
                        .collect();
                    extras.sort_by(|(na, wa), (nb, wb)| {
                        wa.ewma_ms.total_cmp(&wb.ewma_ms).then_with(|| na.cmp(nb))
                    });
                    list.extend(extras.into_iter().map(|(n, _)| n.clone()));
                    (list, allow_local_fallback)
                } else {
                    (list, false)
                }
            }
        }
    }

    fn record_success(&self, worker_name: &str, elapsed_ms: u64) {
        let snap = {
            let mut guard = self.state.lock().unwrap();
            if let Some(w) = guard.workers.get_mut(worker_name) {
                w.healthy = true;
                w.cooldown_until = None;
                w.ewma_ms = EWMA_ALPHA * (elapsed_ms as f64) + (1.0 - EWMA_ALPHA) * w.ewma_ms;
                w.last_latency_ms = Some(elapsed_ms);
            }
            guard.active_worker = Some(worker_name.to_string());
            guard.last_latency_ms = Some(elapsed_ms);
            snapshot_from_state(&guard, self.local_fallback.is_some())
        };
        self.notify_status(snap);
    }

    fn record_failure(&self, worker_name: &str) {
        let mut guard = self.state.lock().unwrap();
        if let Some(w) = guard.workers.get_mut(worker_name) {
            w.healthy = false;
            w.cooldown_until = Some(Instant::now() + self.cooldown_duration);
        }
    }
}

impl Transcriber for SttRouter {
    fn transcribe(&self, turn: &TurnToken, pcm: &[u8]) -> Result<String, String> {
        if turn.is_cancelled() {
            return Err("turn cancelled".into());
        }
        if pcm.is_empty() {
            return Ok(String::new());
        }

        let (candidates, try_local_fallback) = self.candidate_plan();
        let mut last_err: Option<String> = None;

        for name in candidates {
            if turn.is_cancelled() {
                return Err("turn cancelled".into());
            }
            let Some(backend) = self.backends.get(&name) else {
                continue;
            };
            let started = Instant::now();
            match backend.transcribe(turn, pcm) {
                Ok(text) => {
                    let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    self.record_success(&name, elapsed_ms);
                    return Ok(text);
                }
                Err(e) => {
                    if turn.is_cancelled() {
                        return Err("turn cancelled".into());
                    }
                    self.record_failure(&name);
                    last_err = Some(format!("{name}: {e}"));
                }
            }
        }

        if try_local_fallback && let Some(ref slot) = self.local_fallback {
            if turn.is_cancelled() {
                return Err("turn cancelled".into());
            }
            let started = Instant::now();
            match slot.get_or_start().and_then(|t| t.transcribe(turn, pcm)) {
                Ok(text) => {
                    let elapsed_ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                    self.record_success("faster-whisper", elapsed_ms);
                    return Ok(text);
                }
                Err(e) => {
                    last_err = Some(format!("faster-whisper: {e}"));
                }
            }
        }

        Err(last_err.unwrap_or_else(|| {
            format!(
                "no healthy STT worker available for location {}",
                self.location()
            )
        }))
    }

    fn close(&self) {
        self.stop_health.store(true, Ordering::Release);
        if let Some(handle) = self.health_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
        for backend in self.backends.values() {
            backend.close();
        }
        if let Some(ref slot) = self.local_fallback {
            slot.close();
        }
    }
}

impl Drop for SttRouter {
    fn drop(&mut self) {
        self.stop_health.store(true, Ordering::Release);
        if let Ok(mut guard) = self.health_thread.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

fn default_expected_latency_ms(name: &str, cfg: &SttWorkerConfig) -> u64 {
    if cfg.expected_latency_ms > 0 {
        return cfg.expected_latency_ms;
    }
    match name {
        "omarchy" => 300,
        "mac" => 2_200,
        "this-device" => {
            if cfg.kind == "whisper-http" {
                300
            } else {
                1_500
            }
        }
        _ => 1_000,
    }
}

fn worker_tiebreak(name: &str) -> u8 {
    match name {
        "this-device" => 0,
        "omarchy" => 1,
        "mac" => 2,
        _ => 3,
    }
}

fn probe_all(backends: &Arc<BTreeMap<String, WorkerBackend>>, state: &Arc<Mutex<RouterState>>) {
    if backends.is_empty() {
        return;
    }
    let names: Vec<String> = backends.keys().cloned().collect();
    let results: Vec<(String, bool)> = thread::scope(|scope| {
        let handles: Vec<_> = names
            .iter()
            .map(|name| {
                let backend = backends.get(name).unwrap();
                let name_owned = name.clone();
                scope.spawn(move || (name_owned, backend.health_check()))
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });

    let now = Instant::now();
    let mut guard = state.lock().unwrap();
    for (name, ok) in results {
        if let Some(w) = guard.workers.get_mut(&name) {
            if !ok {
                w.healthy = false;
            } else if w.cooldown_until.is_none_or(|until| until <= now) {
                w.healthy = true;
                w.cooldown_until = None;
            }
        }
    }
}

fn snapshot_from_state(state: &RouterState, has_local_fallback: bool) -> SttStatus {
    let now = Instant::now();
    let preferred = match state.location {
        SttLocation::ThisDevice => {
            if state
                .workers
                .get("this-device")
                .is_some_and(|w| w.healthy && w.cooldown_until.is_none_or(|u| u <= now))
            {
                Some("this-device".to_string())
            } else if has_local_fallback {
                Some("faster-whisper".to_string())
            } else {
                None
            }
        }
        SttLocation::Omarchy => Some("omarchy".to_string())
            .filter(|n| state.workers.contains_key(n))
            .or_else(|| state.active_worker.clone()),
        SttLocation::Mac => Some("mac".to_string())
            .filter(|n| state.workers.contains_key(n))
            .or_else(|| state.active_worker.clone()),
        SttLocation::Auto => state
            .workers
            .iter()
            .filter(|(_, w)| w.healthy && w.cooldown_until.is_none_or(|u| u <= now))
            .min_by(|(na, wa), (nb, wb)| {
                wa.ewma_ms
                    .total_cmp(&wb.ewma_ms)
                    .then_with(|| worker_tiebreak(na).cmp(&worker_tiebreak(nb)))
                    .then_with(|| na.cmp(nb))
            })
            .map(|(n, _)| n.clone())
            .or_else(|| state.active_worker.clone())
            .or_else(|| has_local_fallback.then(|| "faster-whisper".to_string())),
    };

    let latency_ms = preferred
        .as_deref()
        .and_then(|n| state.workers.get(n))
        .map(|w| w.last_latency_ms.unwrap_or(w.ewma_ms.round() as u64))
        .or(state.last_latency_ms);

    SttStatus {
        location: state.location,
        active_worker: preferred,
        latency_ms,
    }
}
