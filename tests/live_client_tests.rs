use agenttalk_voice::audio::{AudioIO, OUTPUT_RATE_24K};
use agenttalk_voice::config::Config;
use agenttalk_voice::events::{
    ControlCommand, ENGINE_GEMINI_LIVE, ENGINE_LOCAL_CASCADE, Emitter, EnginePreference, MetaEvent,
    spawn_control_reader,
};
use agenttalk_voice::gateway::{self, Grant, TokenStore};
use agenttalk_voice::session::run_session_with_audio;
use agenttalk_voice::stt_router::SttLocation;
use agenttalk_voice::voice::FRAME_BYTES;
use std::io::{self, BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::Message;
use tungstenite::handshake::server::{Request, Response};

struct SharedBuf(Arc<Mutex<Vec<u8>>>);
impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ChannelInput {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChannelInput {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos >= self.buf.len() {
            match self.rx.recv() {
                Ok(next) => {
                    self.buf = next;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let avail = &self.buf[self.pos..];
        let n = avail.len().min(out.len());
        out[..n].copy_from_slice(&avail[..n]);
        self.pos += n;
        Ok(n)
    }
}

struct StaticTokenStore(Grant);
impl TokenStore for StaticTokenStore {
    fn load(&self) -> Result<Option<Grant>, String> {
        Ok(Some(self.0.clone()))
    }
    fn save(&self, _grant: &Grant) -> Result<(), String> {
        Ok(())
    }
}

fn handle_http_request(
    stream: TcpStream,
    sessions_created: &AtomicUsize,
    turns_received: &Mutex<Vec<String>>,
    ws_enabled: bool,
) {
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
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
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
    let body_str = String::from_utf8_lossy(&body).into_owned();

    let (status, resp_body) = match (method, path) {
        ("POST", "/v1/sessions") => {
            sessions_created.fetch_add(1, Ordering::SeqCst);
            (
                201,
                r#"{"session_id":"sess-live-1","channel":"voice","agent":"mock","status":"active","supports_interrupt":true}"#.to_string(),
            )
        }
        ("POST", "/v1/sessions/sess-live-1/turns") => {
            turns_received.lock().unwrap().push(body_str);
            (
                200,
                r#"{"turn_id":"turn-1","session_id":"sess-live-1","status":"completed","text":"Cascade reply after fallback","sensitivity":"general"}"#.to_string(),
            )
        }
        ("DELETE", "/v1/sessions/sess-live-1") => (
            200,
            r#"{"session_id":"sess-live-1","status":"closed"}"#.to_string(),
        ),
        ("GET", p) if p.contains("/live") && !ws_enabled => (
            404,
            r#"{"error":{"code":"not_found","message":"live endpoint unavailable"}}"#.to_string(),
        ),
        _ => (
            404,
            r#"{"error":{"code":"not_found","message":"unknown"}}"#.to_string(),
        ),
    };

    let resp = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
        resp_body.len()
    );
    let mut writer = stream;
    let _ = writer.write_all(resp.as_bytes());
}

#[test]
fn test_live_ws_24khz_flush_control_and_fallback_to_local_cascade() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();

    let srv_stop = Arc::new(AtomicBool::new(false));
    let sessions_created = Arc::new(AtomicUsize::new(0));
    let turns_received = Arc::new(Mutex::new(Vec::<String>::new()));
    let ws_uri_seen = Arc::new(Mutex::new(String::new()));
    let ws_auth_seen = Arc::new(Mutex::new(String::new()));
    let ws_binary_frames = Arc::new(AtomicUsize::new(0));
    let ws_switch_seen = Arc::new(AtomicBool::new(false));
    let fallback_sent = Arc::new(AtomicBool::new(false));

    let srv_stop_bg = Arc::clone(&srv_stop);
    let sess_bg = Arc::clone(&sessions_created);
    let turns_bg = Arc::clone(&turns_received);
    let uri_bg = Arc::clone(&ws_uri_seen);
    let auth_bg = Arc::clone(&ws_auth_seen);
    let bin_bg = Arc::clone(&ws_binary_frames);
    let sw_bg = Arc::clone(&ws_switch_seen);
    let fb_bg = Arc::clone(&fallback_sent);

    let srv_handle = thread::spawn(move || {
        while !srv_stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut peek_buf = [0u8; 64];
                    let n = stream.peek(&mut peek_buf).unwrap_or(0);
                    let head = String::from_utf8_lossy(&peek_buf[..n]);
                    if head.starts_with("GET /v1/sessions/") && head.contains("/live") {
                        let uri_c = Arc::clone(&uri_bg);
                        let auth_c = Arc::clone(&auth_bg);
                        let bin_c = Arc::clone(&bin_bg);
                        let sw_c = Arc::clone(&sw_bg);
                        let fb_c = Arc::clone(&fb_bg);

                        thread::spawn(move || {
                            let mut ws =
                                tungstenite::accept_hdr(stream, |req: &Request, resp: Response| {
                                    *uri_c.lock().unwrap() = req.uri().to_string();
                                    if let Some(a) = req.headers().get("authorization") {
                                        *auth_c.lock().unwrap() =
                                            a.to_str().unwrap_or("").to_string();
                                    }
                                    Ok(resp)
                                })
                                .expect("ws accept failed");

                            // 1. Send live.ready with 24 kHz output rate and Gemini credit.
                            ws.send(Message::Text(
                                r#"{"type":"live.ready","engine":"gemini-live","output_sample_rate":24000,"gemini_credit_remaining_usd":8.42,"gemini_credit_cap_usd":9.00,"gemini_credit_status":"ok"}"#.into(),
                            ))
                            .unwrap();

                            // 2. Send speaking state + one exact 24 kHz frame (960 bytes) with sample 2222.
                            ws.send(Message::Text(
                                r#"{"type":"state","state":"speaking"}"#.into(),
                            ))
                            .unwrap();
                            let mut pcm24 = vec![0u8; 960];
                            let s = 2222i16.to_le_bytes();
                            for pair in pcm24.as_chunks_mut::<2>().0 {
                                *pair = s;
                            }
                            ws.send(Message::Binary(pcm24.into())).unwrap();
                            // Let the playback thread emit the 24 kHz frame before interrupting it.
                            thread::sleep(Duration::from_millis(40));

                            // 3. Send playback.flush to simulate server-side barge-in interruption.
                            ws.send(Message::Text(r#"{"type":"playback.flush"}"#.into()))
                                .unwrap();

                            // 4. Wait until we receive at least 2 16 kHz PCM binary frames (640B)
                            //    and the engine.switch JSON frame from stdin control.
                            let deadline = Instant::now() + Duration::from_secs(5);
                            while Instant::now() < deadline {
                                match ws.read() {
                                    Ok(Message::Binary(data)) => {
                                        if data.len() == FRAME_BYTES {
                                            bin_c.fetch_add(1, Ordering::SeqCst);
                                        }
                                    }
                                    Ok(Message::Text(txt)) => {
                                        if txt.contains("engine.switch")
                                            && txt.contains("gpt-live-subscription")
                                        {
                                            sw_c.store(true, Ordering::Release);
                                        }
                                    }
                                    Ok(Message::Close(_)) | Err(_) => break,
                                    _ => {}
                                }
                                if bin_c.load(Ordering::SeqCst) >= 2 && sw_c.load(Ordering::Acquire)
                                {
                                    break;
                                }
                            }

                            // 5. Emit usage.update then engine.fallback -> local-cascade.
                            let _ = ws.send(Message::Text(
                                r#"{"type":"usage.update","engine":"gemini-live","gemini_credit_remaining_usd":0.00,"gemini_credit_cap_usd":9.00,"gemini_credit_status":"exhausted"}"#.into(),
                            ));
                            let _ = ws.send(Message::Text(
                                r#"{"type":"engine.fallback","from":"gpt-live-subscription","to":"local-cascade","reason":"codex_quota_limit"}"#.into(),
                            ));
                            let _ = ws.close(None);
                            let _ = ws.flush();
                            fb_c.store(true, Ordering::Release);
                        });
                    } else {
                        let sess_c = Arc::clone(&sess_bg);
                        let turns_c = Arc::clone(&turns_bg);
                        thread::spawn(move || {
                            handle_http_request(stream, &sess_c, &turns_c, true);
                        });
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    // Wire mock AudioIO capturing output bytes at 24 kHz.
    let (mic_feed_tx, mic_feed_rx) = mpsc::sync_channel::<Vec<u8>>(128);
    let audio_out_buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let audio_io = AudioIO {
        input: Box::new(ChannelInput {
            rx: mic_feed_rx,
            buf: Vec::new(),
            pos: 0,
        }),
        output: Box::new(SharedBuf(Arc::clone(&audio_out_buf))),
        output_sample_rate: OUTPUT_RATE_24K,
        child: None,
        worker: None,
    };

    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ControlCommand>();

    let fb_watch = Arc::clone(&fallback_sent);
    let turns_watch = Arc::clone(&turns_received);
    let feeder = thread::spawn(move || {
        // Phase A (Live WS): send 3 silent 16 kHz frames and an engine switch command.
        let silence = vec![0u8; FRAME_BYTES];
        for _ in 0..3 {
            let _ = mic_feed_tx.send(silence.clone());
        }
        let _ = ctrl_tx.send(ControlCommand::SetEngine(
            EnginePreference::GptLiveSubscription,
        ));
        let _ = ctrl_tx.send(ControlCommand::SetSttLocation(SttLocation::Mac));

        // Wait for server to issue engine.fallback -> local-cascade.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !fb_watch.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(120));

        // Phase B (LocalCascadeRuntime on same AudioIO & session_id): feed 1 spoken utterance.
        let mut tone = vec![0u8; FRAME_BYTES];
        let sample = 1500i16.to_le_bytes();
        for pair in tone.as_chunks_mut::<2>().0 {
            *pair = sample;
        }
        for _ in 0..5 {
            let _ = mic_feed_tx.send(tone.clone());
        }
        for _ in 0..26 {
            let _ = mic_feed_tx.send(silence.clone());
        }

        // Wait until the cascade HTTP turn completes, then close mic to end session cleanly.
        let turn_deadline = Instant::now() + Duration::from_secs(5);
        while turns_watch.lock().unwrap().is_empty() && Instant::now() < turn_deadline {
            thread::sleep(Duration::from_millis(20));
        }
        thread::sleep(Duration::from_millis(120));
        drop(mic_feed_tx);
    });

    let mut cfg = Config {
        events: "jsonl".into(),
        ..Default::default()
    };
    cfg.voice.mode = "auto".into();
    cfg.voice.engine_preference = "auto".into();
    cfg.voice.output_sample_rate = Some(OUTPUT_RATE_24K);
    cfg.gateway.url = format!("http://127.0.0.1:{port}");
    cfg.gateway.protocol = "http".into();
    cfg.gateway.allow_insecure_loopback = true;
    cfg.gateway.auth.mode = "bearer".into();
    cfg.gateway.auth.token_env.clear();
    cfg.gateway.auth.refresh_token_env.clear();
    cfg.audio.backend = "mock".into();
    cfg.audio.mock_utterances = vec!["Olá no modo local".into()];
    cfg.stt.provider = "mock".into();
    cfg.tts.provider = "mock".into();
    cfg.tts.private_provider = "mock".into();

    let store = Arc::new(StaticTokenStore(Grant {
        access_token: "secret-test-token".into(),
        ..Default::default()
    }));
    let gw = gateway::new_client(cfg.gateway.clone(), Some(store)).unwrap();

    let jsonl_buf = Arc::new(Mutex::new(Vec::new()));
    let emitter = Emitter::new("jsonl", Box::new(SharedBuf(Arc::clone(&jsonl_buf))));
    let stop = Arc::new(AtomicBool::new(false));

    run_session_with_audio(stop, cfg, gw, emitter, Some(ctrl_rx), Some(audio_io))
        .expect("live -> fallback -> cascade session failed");

    feeder.join().unwrap();
    srv_stop.store(true, Ordering::Release);
    srv_handle.join().unwrap();

    // Verify WS handshake contract.
    assert_eq!(
        *ws_uri_seen.lock().unwrap(),
        "/v1/sessions/sess-live-1/live?engine=auto&output_rate=24000"
    );
    assert_eq!(*ws_auth_seen.lock().unwrap(), "Bearer secret-test-token");
    assert!(
        ws_binary_frames.load(Ordering::SeqCst) >= 2,
        "expected 16 kHz PCM binary frames streamed to gateway"
    );
    assert!(
        ws_switch_seen.load(Ordering::Acquire),
        "expected engine.switch command forwarded over WS"
    );

    // Verify session reuse: only 1 POST /v1/sessions, and cascade turn ran on sess-live-1.
    assert_eq!(sessions_created.load(Ordering::SeqCst), 1);
    let turns = turns_received.lock().unwrap();
    assert_eq!(
        turns.len(),
        1,
        "expected 1 local-cascade turn after fallback"
    );
    assert!(turns[0].contains("Olá no modo local"));

    // Verify 24 kHz playback frame ('P' + 960B with sample 2222) and immediate 'S' flush.
    let out_bytes = audio_out_buf.lock().unwrap();
    assert!(
        out_bytes.len() >= 962,
        "expected at least one 24 kHz frame (961B) + flush ('S'), got {} bytes",
        out_bytes.len()
    );
    assert_eq!(out_bytes[0], b'P');
    assert_eq!(i16::from_le_bytes([out_bytes[1], out_bytes[2]]), 2222);
    assert_eq!(out_bytes[961], b'S');

    // Verify canonical JSONL meta & state events.
    let raw = String::from_utf8(jsonl_buf.lock().unwrap().clone()).unwrap();
    let mut metas = Vec::new();
    let mut states = Vec::new();
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        match v["type"].as_str() {
            Some("meta") => metas.push(serde_json::from_value::<MetaEvent>(v).unwrap()),
            Some("state") => states.push(v["state"].as_str().unwrap().to_owned()),
            other => panic!("unexpected JSONL type: {other:?}"),
        }
    }

    assert!(
        metas.iter().any(|m| {
            m.engine == ENGINE_GEMINI_LIVE
                && m.gemini_credit_remaining_usd == Some(8.42)
                && m.gemini_credit_cap_usd == Some(9.00)
                && m.gemini_credit_status.as_deref() == Some("ok")
        }),
        "missing gemini-live ready meta in {metas:?}"
    );
    assert!(
        metas
            .iter()
            .any(|m| m.gemini_credit_status.as_deref() == Some("exhausted")),
        "missing usage.update meta in {metas:?}"
    );
    assert!(
        metas.iter().any(|m| {
            m.engine == ENGINE_LOCAL_CASCADE
                && m.fallback_reason.as_deref() == Some("codex_quota_limit")
        }),
        "missing local-cascade fallback meta in {metas:?}"
    );
    assert!(
        metas
            .iter()
            .any(|m| m.stt_location.as_deref() == Some("mac")),
        "missing live set_stt_location=mac meta in {metas:?}"
    );
    assert_eq!(states.first().map(String::as_str), Some("starting"));
    assert_eq!(states.last().map(String::as_str), Some("closing"));
}

#[test]
fn test_auto_mode_falls_back_cleanly_when_gateway_returns_404_on_live_ws() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();

    let srv_stop = Arc::new(AtomicBool::new(false));
    let sessions_created = Arc::new(AtomicUsize::new(0));
    let turns_received = Arc::new(Mutex::new(Vec::<String>::new()));

    let srv_stop_bg = Arc::clone(&srv_stop);
    let sess_bg = Arc::clone(&sessions_created);
    let turns_bg = Arc::clone(&turns_received);

    let srv_handle = thread::spawn(move || {
        while !srv_stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let sess_c = Arc::clone(&sess_bg);
                    let turns_c = Arc::clone(&turns_bg);
                    thread::spawn(move || {
                        handle_http_request(stream, &sess_c, &turns_c, false);
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let mut cfg = Config {
        events: "jsonl".into(),
        ..Default::default()
    };
    cfg.voice.mode = "auto".into();
    cfg.gateway.url = format!("http://127.0.0.1:{port}");
    cfg.gateway.protocol = "http".into();
    cfg.gateway.allow_insecure_loopback = true;
    cfg.gateway.auth.mode = "none".into();
    cfg.audio.backend = "mock".into();
    cfg.audio.mock_utterances = vec!["Teste fallback 404".into()];
    cfg.stt.provider = "mock".into();
    cfg.tts.provider = "mock".into();
    cfg.tts.private_provider = "mock".into();

    let gw = gateway::new_client(cfg.gateway.clone(), None).unwrap();
    let out = Arc::new(Mutex::new(Vec::new()));
    let emitter = Emitter::new("jsonl", Box::new(SharedBuf(Arc::clone(&out))));
    let stop = Arc::new(AtomicBool::new(false));

    run_session_with_audio(stop, cfg, gw, emitter, None, None)
        .expect("auto fallback on 404 failed");

    srv_stop.store(true, Ordering::Release);
    srv_handle.join().unwrap();

    assert_eq!(sessions_created.load(Ordering::SeqCst), 1);
    assert_eq!(turns_received.lock().unwrap().len(), 1);
}

#[test]
fn test_spawn_control_reader_parses_jsonl_and_ignores_eof() {
    let input = concat!(
        "\n",
        "{\"type\":\"cmd\",\"action\":\"set_stt_location\",\"value\":\"mac\"}\n",
        "{\"type\":\"state\",\"state\":\"listening\"}\n",
        "{\"type\":\"cmd\",\"action\":\"set_engine\",\"value\":\"local-cascade\"}\n"
    );
    let rx = spawn_control_reader(BufReader::new(Cursor::new(input.as_bytes())));
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        ControlCommand::SetSttLocation(SttLocation::Mac)
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(1)).unwrap(),
        ControlCommand::SetEngine(EnginePreference::LocalCascade)
    );
    // EOF disconnects the channel cleanly without panicking.
    assert!(rx.recv_timeout(Duration::from_secs(1)).is_err());
}

#[test]
fn test_voice_engines_example_config_validates() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/voice-engines.json");
    let cfg = Config::load(Some(path)).expect("load examples/voice-engines.json");
    cfg.validate()
        .expect("validate examples/voice-engines.json");
    assert_eq!(cfg.voice.mode, "auto");
    assert_eq!(cfg.voice.engine_preference, "auto");
    assert_eq!(cfg.effective_output_sample_rate(), OUTPUT_RATE_24K);
    assert_eq!(cfg.stt.provider, "router");
    assert_eq!(cfg.stt.location, "auto");
    assert!(cfg.stt.workers.contains_key("this-device"));
    assert!(cfg.stt.workers.contains_key("omarchy"));
    assert!(cfg.stt.workers.contains_key("mac"));
}
