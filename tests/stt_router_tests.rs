use agenttalk_voice::config::{Config, SttConfig, SttWorkerConfig};
use agenttalk_voice::recognizer::Transcriber;
use agenttalk_voice::stt_router::{
    LocalFallbackFactory, SttLocation, SttRouter, SttRouterOptions, encode_wav_pcm16le,
};
use agenttalk_voice::voice::TurnToken;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

struct MockWhisperServer {
    base_url: String,
    inference_hits: Arc<AtomicUsize>,
    health_hits: Arc<AtomicUsize>,
    healthy: Arc<AtomicBool>,
    fail_inference: Arc<AtomicBool>,
    last_body: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockWhisperServer {
    fn start(reply_text: &'static str, initial_delay_ms: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();

        let inference_hits = Arc::new(AtomicUsize::new(0));
        let health_hits = Arc::new(AtomicUsize::new(0));
        let healthy = Arc::new(AtomicBool::new(true));
        let fail_inference = Arc::new(AtomicBool::new(false));
        let last_body = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let inf_ref = Arc::clone(&inference_hits);
        let h_ref = Arc::clone(&health_hits);
        let healthy_ref = Arc::clone(&healthy);
        let fail_ref = Arc::clone(&fail_inference);
        let body_ref = Arc::clone(&last_body);
        let stop_ref = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_ref.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let inf_c = Arc::clone(&inf_ref);
                        let h_c = Arc::clone(&h_ref);
                        let healthy_c = Arc::clone(&healthy_ref);
                        let fail_c = Arc::clone(&fail_ref);
                        let body_c = Arc::clone(&body_ref);

                        thread::spawn(move || {
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut request_line = String::new();
                            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                                return;
                            }
                            let mut parts = request_line.split_whitespace();
                            let method = parts.next().unwrap_or("");
                            let path = parts.next().unwrap_or("");
                            let mut content_len = 0usize;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0
                                    || line == "\r\n"
                                    || line == "\n"
                                {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                            let mut body = vec![0u8; content_len];
                            if content_len > 0 {
                                let _ = reader.read_exact(&mut body);
                            }

                            let (status, resp_body) = match (method, path) {
                                ("GET", "/health") => {
                                    h_c.fetch_add(1, Ordering::SeqCst);
                                    if healthy_c.load(Ordering::Acquire) {
                                        (200, r#"{"status":"ok"}"#.to_string())
                                    } else {
                                        (503, r#"{"status":"down"}"#.to_string())
                                    }
                                }
                                ("POST", "/inference") => {
                                    inf_c.fetch_add(1, Ordering::SeqCst);
                                    *body_c.lock().unwrap() = body;
                                    if initial_delay_ms > 0 {
                                        thread::sleep(Duration::from_millis(initial_delay_ms));
                                    }
                                    if fail_c.load(Ordering::Acquire) {
                                        (503, "worker overloaded".to_string())
                                    } else {
                                        (200, reply_text.to_string())
                                    }
                                }
                                _ => (404, "not found".to_string()),
                            };

                            let resp = format!(
                                "HTTP/1.1 {status} OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            let mut writer = stream;
                            let _ = writer.write_all(resp.as_bytes());
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            inference_hits,
            health_hits,
            healthy,
            fail_inference,
            last_body,
            stop,
            handle: Some(handle),
        }
    }

    fn worker_cfg(&self, expected_latency_ms: u64) -> SttWorkerConfig {
        SttWorkerConfig {
            kind: "whisper-http".into(),
            url: format!("{}/inference", self.base_url),
            health_url: format!("{}/health", self.base_url),
            expected_latency_ms,
            allow_insecure_loopback: true,
            allow_insecure_tailnet: false,
        }
    }
}

impl Drop for MockWhisperServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct CountingLocalFallback {
    calls: Arc<AtomicUsize>,
    reply: &'static str,
}

impl Transcriber for CountingLocalFallback {
    fn transcribe(&self, turn: &TurnToken, _pcm: &[u8]) -> Result<String, String> {
        if turn.is_cancelled() {
            return Err("turn cancelled".into());
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.reply.to_string())
    }

    fn close(&self) {}
}

fn sample_pcm() -> Vec<u8> {
    let mut pcm = Vec::with_capacity(640);
    for i in 0..320i16 {
        pcm.extend_from_slice(&(i * 10).to_le_bytes());
    }
    pcm
}

#[test]
fn test_encode_wav_pcm16le_produces_valid_44_byte_header() {
    let pcm = sample_pcm();
    let wav = encode_wav_pcm16le(&pcm, 16_000).unwrap();
    assert_eq!(wav.len(), 44 + pcm.len());
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36 + 640);
    assert_eq!(&wav[8..12], b"WAVE");
    assert_eq!(&wav[12..16], b"fmt ");
    assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
    assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1); // PCM
    assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1); // mono
    assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
    assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000);
    assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2);
    assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
    assert_eq!(&wav[36..40], b"data");
    assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 640);
    assert_eq!(&wav[44..], pcm.as_slice());

    assert!(encode_wav_pcm16le(&[1, 2, 3], 16_000).is_err());
}

#[test]
fn test_auto_picks_fastest_worker_and_fails_over_on_503_and_timeout() {
    let omarchy = MockWhisperServer::start("resposta omarchy", 25);
    let mac = MockWhisperServer::start("resposta mac", 180);

    let mut workers = BTreeMap::new();
    workers.insert("omarchy".into(), omarchy.worker_cfg(50));
    workers.insert("mac".into(), mac.worker_cfg(400));

    let stt_cfg = SttConfig {
        provider: "router".into(),
        location: "auto".into(),
        fallback_on_error: true,
        health_interval_secs: 60,
        prompt: "AgentTalk.".into(),
        language: "pt".into(),
        workers,
        ..Default::default()
    };

    let opts = SttRouterOptions {
        connect_timeout: Duration::from_millis(500),
        read_timeout: Duration::from_millis(350),
        health_timeout: Duration::from_millis(400),
        cooldown_duration: Duration::from_secs(10),
        run_background_health: false,
    };

    let router = SttRouter::new(&stt_cfg, None, opts).unwrap();
    assert_eq!(omarchy.health_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mac.health_hits.load(Ordering::SeqCst), 1);

    let pcm = sample_pcm();

    // 1. Auto selects the faster healthy worker (omarchy) and sends valid multipart WAV.
    let text = router.transcribe(&TurnToken::new(), &pcm).unwrap();
    assert_eq!(text, "resposta omarchy");
    assert_eq!(omarchy.inference_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mac.inference_hits.load(Ordering::SeqCst), 0);

    let sent = omarchy.last_body.lock().unwrap().clone();
    assert!(sent.windows(4).any(|w| w == b"RIFF"));
    assert!(sent.windows(4).any(|w| w == b"WAVE"));
    let sent_str = String::from_utf8_lossy(&sent);
    assert!(sent_str.contains("name=\"language\"\r\n\r\npt\r\n"));
    assert!(sent_str.contains("name=\"prompt\"\r\n\r\nAgentTalk.\r\n"));
    assert!(sent_str.contains("name=\"response_format\"\r\n\r\ntext\r\n"));

    // 2. When omarchy returns 503, failover switches to mac in the SAME turn.
    omarchy.fail_inference.store(true, Ordering::Release);
    let text = router.transcribe(&TurnToken::new(), &pcm).unwrap();
    assert_eq!(text, "resposta mac");
    assert_eq!(omarchy.inference_hits.load(Ordering::SeqCst), 2);
    assert_eq!(mac.inference_hits.load(Ordering::SeqCst), 1);
    assert_eq!(router.worker_is_healthy("omarchy"), Some(false));

    // 3. During cooldown, next turn goes directly to mac without retrying omarchy.
    let text = router.transcribe(&TurnToken::new(), &pcm).unwrap();
    assert_eq!(text, "resposta mac");
    assert_eq!(omarchy.inference_hits.load(Ordering::SeqCst), 2);
    assert_eq!(mac.inference_hits.load(Ordering::SeqCst), 2);

    // 3b. Health probe marks an unhealthy worker down before inference is attempted.
    mac.healthy.store(false, Ordering::Release);
    router.probe_now();
    assert_eq!(router.worker_is_healthy("mac"), Some(false));
    mac.healthy.store(true, Ordering::Release);
    router.probe_now();
    assert_eq!(router.worker_is_healthy("mac"), Some(true));

    // 4. Test timeout failover with a fresh router (omarchy stalls past read_timeout).
    let slow_omarchy = MockWhisperServer::start("too late", 600);
    let fast_mac = MockWhisperServer::start("mac timeout fallback", 20);
    let mut workers2 = BTreeMap::new();
    workers2.insert("omarchy".into(), slow_omarchy.worker_cfg(50));
    workers2.insert("mac".into(), fast_mac.worker_cfg(400));
    let stt_cfg2 = SttConfig {
        provider: "router".into(),
        location: "auto".into(),
        workers: workers2,
        ..Default::default()
    };
    let opts2 = SttRouterOptions {
        connect_timeout: Duration::from_millis(300),
        read_timeout: Duration::from_millis(150),
        health_timeout: Duration::from_millis(300),
        cooldown_duration: Duration::from_secs(10),
        run_background_health: false,
    };
    let router2 = SttRouter::new(&stt_cfg2, None, opts2).unwrap();
    let text = router2.transcribe(&TurnToken::new(), &pcm).unwrap();
    assert_eq!(text, "mac timeout fallback");
    assert_eq!(slow_omarchy.inference_hits.load(Ordering::SeqCst), 1);
    assert_eq!(fast_mac.inference_hits.load(Ordering::SeqCst), 1);

    router.close();
    router2.close();
}

#[test]
fn test_this_device_never_touches_remote_workers() {
    let remote_omarchy = MockWhisperServer::start("remote omarchy", 10);
    let remote_mac = MockWhisperServer::start("remote mac", 10);
    let local_http = MockWhisperServer::start("local http", 10);

    let mut workers = BTreeMap::new();
    workers.insert("this-device".into(), local_http.worker_cfg(200));
    workers.insert("omarchy".into(), remote_omarchy.worker_cfg(100));
    workers.insert("mac".into(), remote_mac.worker_cfg(100));

    let fallback_calls = Arc::new(AtomicUsize::new(0));
    let fb_ref = Arc::clone(&fallback_calls);
    let factory: LocalFallbackFactory = Box::new(move || {
        Ok(Arc::new(CountingLocalFallback {
            calls: Arc::clone(&fb_ref),
            reply: "local faster-whisper fallback",
        }))
    });

    let stt_cfg = SttConfig {
        provider: "router".into(),
        location: "this-device".into(),
        fallback_on_error: true,
        workers,
        ..Default::default()
    };
    let opts = SttRouterOptions {
        run_background_health: false,
        ..Default::default()
    };
    let router = SttRouter::new(&stt_cfg, Some(factory), opts).unwrap();

    let pcm = sample_pcm();
    let text = router.transcribe(&TurnToken::new(), &pcm).unwrap();
    assert_eq!(text, "local http");
    assert_eq!(remote_omarchy.inference_hits.load(Ordering::SeqCst), 0);
    assert_eq!(remote_mac.inference_hits.load(Ordering::SeqCst), 0);

    // Even when local HTTP fails, `this-device` falls back only to local faster-whisper, never remote.
    local_http.fail_inference.store(true, Ordering::Release);
    let text = router.transcribe(&TurnToken::new(), &pcm).unwrap();
    assert_eq!(text, "local faster-whisper fallback");
    assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    assert_eq!(remote_omarchy.inference_hits.load(Ordering::SeqCst), 0);
    assert_eq!(remote_mac.inference_hits.load(Ordering::SeqCst), 0);

    router.close();
}

#[test]
fn test_live_set_location_and_strict_pinning() {
    let omarchy = MockWhisperServer::start("from omarchy", 10);
    let mac = MockWhisperServer::start("from mac", 10);

    let mut workers = BTreeMap::new();
    workers.insert("omarchy".into(), omarchy.worker_cfg(100));
    workers.insert("mac".into(), mac.worker_cfg(500));

    let stt_cfg = SttConfig {
        provider: "router".into(),
        location: "omarchy".into(),
        fallback_on_error: false,
        workers,
        ..Default::default()
    };
    let opts = SttRouterOptions {
        run_background_health: false,
        ..Default::default()
    };
    let router = SttRouter::new(&stt_cfg, None, opts).unwrap();

    let events = Arc::new(Mutex::new(Vec::new()));
    let ev_ref = Arc::clone(&events);
    router.set_status_callback(Arc::new(move |status| {
        ev_ref.lock().unwrap().push(status);
    }));

    let pcm = sample_pcm();

    // Pinned to omarchy with fallback_on_error=false: failure returns Err instead of using mac.
    omarchy.fail_inference.store(true, Ordering::Release);
    assert!(router.transcribe(&TurnToken::new(), &pcm).is_err());
    assert_eq!(mac.inference_hits.load(Ordering::SeqCst), 0);

    // Live switch to mac via set_location immediately routes to mac and notifies status callback.
    router.set_location(SttLocation::Mac);
    let text = router.transcribe(&TurnToken::new(), &pcm).unwrap();
    assert_eq!(text, "from mac");
    assert_eq!(mac.inference_hits.load(Ordering::SeqCst), 1);

    let recorded = events.lock().unwrap();
    assert!(
        recorded
            .iter()
            .any(|s| s.location == SttLocation::Mac && s.active_worker.as_deref() == Some("mac")),
        "expected status callback with mac location/worker, got {recorded:?}"
    );

    router.close();
}

#[test]
fn test_config_validation_for_stt_router_and_tailnet_policy() {
    let mut cfg = Config::default();
    cfg.gateway.protocol = "mock".into();
    cfg.stt.provider = "router".into();
    cfg.stt.location = "auto".into();
    cfg.stt.workers.insert(
        "this-device".into(),
        SttWorkerConfig {
            kind: "whisper-http".into(),
            url: "http://127.0.0.1:8881/inference".into(),
            health_url: "http://127.0.0.1:8881/health".into(),
            expected_latency_ms: 270,
            allow_insecure_loopback: true,
            allow_insecure_tailnet: false,
        },
    );
    cfg.stt.workers.insert(
        "omarchy".into(),
        SttWorkerConfig {
            kind: "whisper-http".into(),
            url: "https://omarchy.example.ts.net:8881/inference".into(),
            health_url: "https://omarchy.example.ts.net:8881/health".into(),
            expected_latency_ms: 300,
            allow_insecure_loopback: false,
            allow_insecure_tailnet: false,
        },
    );
    assert!(cfg.validate().is_ok());

    // HTTP on tailnet CGNAT 100.64.0.0/10 is rejected unless allow_insecure_tailnet=true.
    cfg.stt.workers.insert(
        "mac".into(),
        SttWorkerConfig {
            kind: "whisper-http".into(),
            url: "http://100.64.0.10:8882/inference".into(),
            health_url: String::new(),
            expected_latency_ms: 2200,
            allow_insecure_loopback: false,
            allow_insecure_tailnet: false,
        },
    );
    assert!(cfg.validate().is_err());

    cfg.stt
        .workers
        .get_mut("mac")
        .unwrap()
        .allow_insecure_tailnet = true;
    assert!(cfg.validate().is_ok());

    // Public HTTP remains rejected even with allow_insecure_tailnet=true.
    cfg.stt.workers.get_mut("mac").unwrap().url = "http://203.0.113.10:8882/inference".into();
    assert!(cfg.validate().is_err());

    // Invalid location is rejected.
    cfg.stt.workers.remove("mac");
    cfg.stt.location = "invalid-loc".into();
    assert!(cfg.validate().is_err());
}
