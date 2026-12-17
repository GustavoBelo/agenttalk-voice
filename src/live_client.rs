//! Synchronous WebSocket client for `/v1/sessions/{session_id}/live` using
//! `tungstenite` + `rustls` (no Tokio runtime), preserving low-jitter 20 ms
//! audio framing and seamless mid-session fallback to `LocalCascadeRuntime`.

use crate::audio::OutputEvent;
use crate::config::Config;
use crate::events::{
    ControlCommand, ENGINE_LOCAL_CASCADE, Emitter, EnginePreference, MetaEvent, STATE_LISTENING,
    STATE_SPEAKING,
};
use crate::gateway::{Client, GatewayError, encode_path_segment};
use crate::stt_router::SttRouter;
use crate::voice::{DEFAULT_THRESHOLD, FRAME_BYTES, FRAME_SAMPLES, Frame, TurnToken};
use serde::Deserialize;
use std::io::ErrorKind;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::client::IntoClientRequest;
use tungstenite::http::header::{AUTHORIZATION, HeaderValue};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Error as WsError, HandshakeError, Message, WebSocket};

const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
const IDLE_POLL_SLEEP: Duration = Duration::from_millis(5);
const MAX_MIC_DRAIN_PER_TICK: usize = 16;

/// Outcome returned when the live WebSocket runtime exits.
#[derive(Debug)]
pub enum LiveExit {
    Stopped,
    MicClosed,
    FallbackToLocal {
        reason: String,
        meta: MetaEvent,
        announce_fallback: bool,
    },
    AuthError(GatewayError),
    Fatal(String),
}

enum ConnectError {
    Unauthorized,
    Transport(String),
}

/// Builds `ws://` or `wss://` URL for `/v1/sessions/{session_id}/live?engine=...&output_rate=...`.
pub fn build_live_ws_url(
    base_url: &str,
    live_ws_path: &str,
    session_id: &str,
    engine: EnginePreference,
    output_rate: u32,
) -> Result<String, String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    let ws_base = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("wss://") || trimmed.starts_with("ws://") {
        trimmed.to_owned()
    } else {
        return Err(format!(
            "unsupported gateway URL scheme for live WS: {trimmed}"
        ));
    };

    let encoded_sid = encode_path_segment(session_id);
    let path_template = if live_ws_path.trim().is_empty() {
        "/v1/sessions/{session_id}/live"
    } else {
        live_ws_path.trim()
    };
    let resolved_path = if path_template.contains("{session_id}") {
        path_template.replace("{session_id}", &encoded_sid)
    } else {
        format!("{}/{encoded_sid}/live", path_template.trim_end_matches('/'))
    };
    let clean_path = resolved_path.trim_start_matches('/');
    Ok(format!(
        "{ws_base}/{clean_path}?engine={}&output_rate={output_rate}",
        engine.as_str()
    ))
}

fn connect_ws(
    url: &str,
    token: Option<&str>,
) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, ConnectError> {
    let mut req = url
        .into_client_request()
        .map_err(|e| ConnectError::Transport(format!("invalid live WS request URL: {e}")))?;

    if let Some(tok) = token
        && !tok.is_empty()
    {
        let value = HeaderValue::from_str(&format!("Bearer {tok}"))
            .map_err(|e| ConnectError::Transport(format!("invalid bearer token header: {e}")))?;
        req.headers_mut().insert(AUTHORIZATION, value);
    }

    let uri = req.uri();
    let host = uri
        .host()
        .ok_or_else(|| ConnectError::Transport("live WS URL missing host".into()))?;
    let default_port = match uri.scheme_str() {
        Some("wss") => 443,
        _ => 80,
    };
    let port = uri.port_u16().unwrap_or(default_port);
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| ConnectError::Transport(format!("live WS DNS lookup failed: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(ConnectError::Transport(
            "live WS DNS lookup returned no addresses".into(),
        ));
    }

    let mut last_err = None;
    let mut tcp_stream = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, WS_CONNECT_TIMEOUT) {
            Ok(s) => {
                tcp_stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let stream = match tcp_stream {
        Some(s) => s,
        None => {
            return Err(ConnectError::Transport(format!(
                "live WS TCP connect failed: {}",
                last_err
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "timed out".into())
            )));
        }
    };
    let _ = stream.set_read_timeout(Some(WS_CONNECT_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WS_CONNECT_TIMEOUT));

    match tungstenite::client_tls_with_config(req, stream, None, None) {
        Ok((mut ws, _resp)) => {
            configure_socket_nonblocking(&mut ws);
            Ok(ws)
        }
        Err(HandshakeError::Failure(WsError::Http(resp))) if resp.status().as_u16() == 401 => {
            Err(ConnectError::Unauthorized)
        }
        Err(HandshakeError::Failure(WsError::Http(resp))) => Err(ConnectError::Transport(format!(
            "live WS upgrade rejected with HTTP {}",
            resp.status().as_u16()
        ))),
        Err(e) => Err(ConnectError::Transport(format!(
            "live WS connect failed: {e}"
        ))),
    }
}

fn configure_socket_nonblocking(ws: &mut WebSocket<MaybeTlsStream<TcpStream>>) {
    let tcp: Option<&TcpStream> = match ws.get_ref() {
        MaybeTlsStream::Plain(s) => Some(s),
        MaybeTlsStream::Rustls(s) => Some(s.get_ref()),
        _ => None,
    };
    if let Some(sock) = tcp {
        let _ = sock.set_read_timeout(None);
        let _ = sock.set_write_timeout(None);
        let _ = sock.set_nodelay(true);
        let _ = sock.set_nonblocking(true);
    }
}

#[derive(Debug, Deserialize)]
struct ServerEnvelope {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    output_sample_rate: Option<u32>,
    #[serde(default)]
    gemini_credit_remaining_usd: Option<f64>,
    #[serde(default)]
    gemini_credit_cap_usd: Option<f64>,
    #[serde(default)]
    gemini_credit_status: Option<String>,
    #[serde(default)]
    fallback_reason: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(rename = "final", default)]
    is_final: Option<bool>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    to: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    code: Option<String>,
}

pub struct LiveSessionArgs<'a> {
    pub stop: Arc<AtomicBool>,
    pub cfg: &'a Config,
    pub gw: &'a Arc<dyn Client>,
    pub session_id: &'a str,
    pub engine_preference: EnginePreference,
    pub audio_output_rate: u32,
    pub mic_rx: &'a Receiver<Frame>,
    pub spk_tx: &'a SyncSender<OutputEvent>,
    pub busy: &'a Arc<AtomicBool>,
    pub control_rx: Option<&'a Receiver<ControlCommand>>,
    pub stt_router: Option<&'a Arc<SttRouter>>,
    pub emitter: &'a Emitter,
}

/// Runs the synchronous full-duplex Live WebSocket loop until stopped,
/// mic closes, or the gateway/user triggers fallback to `local-cascade`.
pub fn run_live_session(args: LiveSessionArgs<'_>) -> LiveExit {
    let Some(base_url) = args.gw.live_base_url() else {
        return LiveExit::FallbackToLocal {
            reason: "gateway_has_no_live_ws".into(),
            meta: base_meta(
                ENGINE_LOCAL_CASCADE,
                args.stt_router,
                Some("gateway_has_no_live_ws"),
            ),
            announce_fallback: false,
        };
    };

    let ws_url = match build_live_ws_url(
        &base_url,
        &args.cfg.voice.live_ws_path,
        args.session_id,
        args.engine_preference,
        args.audio_output_rate,
    ) {
        Ok(u) => u,
        Err(e) => {
            if args.cfg.voice.mode == "live" {
                return LiveExit::Fatal(e);
            }
            return LiveExit::FallbackToLocal {
                reason: e.clone(),
                meta: base_meta(ENGINE_LOCAL_CASCADE, args.stt_router, Some(&e)),
                announce_fallback: false,
            };
        }
    };

    let initial_token = match args.gw.auth_token() {
        Ok(tok) => tok,
        Err(err @ GatewayError::Auth { .. }) => return LiveExit::AuthError(err),
        Err(err) => {
            if args.cfg.voice.mode == "live" {
                return LiveExit::Fatal(err.to_string());
            }
            let reason = err.to_string();
            return LiveExit::FallbackToLocal {
                reason: reason.clone(),
                meta: base_meta(ENGINE_LOCAL_CASCADE, args.stt_router, Some(&reason)),
                announce_fallback: false,
            };
        }
    };

    let mut ws = match connect_ws(&ws_url, initial_token.as_deref()) {
        Ok(ws) => ws,
        Err(ConnectError::Unauthorized) => {
            let rejected = initial_token.as_deref().unwrap_or("");
            let renewed = match args.gw.renew_auth_token(rejected) {
                Ok(tok) => tok,
                Err(err @ GatewayError::Auth { .. }) => return LiveExit::AuthError(err),
                Err(err) => return LiveExit::Fatal(err.to_string()),
            };
            match connect_ws(&ws_url, renewed.as_deref()) {
                Ok(ws) => ws,
                Err(ConnectError::Unauthorized) => {
                    return LiveExit::AuthError(GatewayError::Auth {
                        message: "gateway rejected renewed token on live WebSocket upgrade".into(),
                        authorize_url: args.cfg.gateway.auth.authorize_url.clone(),
                    });
                }
                Err(ConnectError::Transport(msg)) => {
                    if args.cfg.voice.mode == "live" {
                        return LiveExit::Fatal(msg);
                    }
                    return LiveExit::FallbackToLocal {
                        reason: msg.clone(),
                        meta: base_meta(ENGINE_LOCAL_CASCADE, args.stt_router, Some(&msg)),
                        announce_fallback: false,
                    };
                }
            }
        }
        Err(ConnectError::Transport(msg)) => {
            if args.cfg.voice.mode == "live" {
                return LiveExit::Fatal(msg);
            }
            return LiveExit::FallbackToLocal {
                reason: msg.clone(),
                meta: base_meta(ENGINE_LOCAL_CASCADE, args.stt_router, Some(&msg)),
                announce_fallback: false,
            };
        }
    };

    let mut meta = base_meta(args.engine_preference.as_str(), args.stt_router, None);
    let mut negotiated_rate = args.audio_output_rate;
    let mut playback_turn = TurnToken::new();
    let mut is_speaking = false;
    let mut barge_in_loud: usize = 0;
    let mut last_ping = Instant::now();
    let mut pending_flush = false;
    let mut received_ready = false;

    let threshold = if args.cfg.audio.threshold == 0 {
        DEFAULT_THRESHOLD
    } else {
        args.cfg.audio.threshold
    };
    let energy_threshold = (threshold as i64) * (threshold as i64) * (FRAME_SAMPLES as i64);

    loop {
        if args.stop.load(Ordering::Acquire) {
            playback_turn.cancel();
            let _ = send_playback_event(&args.stop, args.spk_tx, OutputEvent::Flush);
            clear_speaker_guard(args.cfg.audio.speaker_guard, args.busy);
            let _ = ws.close(None);
            let _ = ws.flush();
            return LiveExit::Stopped;
        }

        let mut did_work = false;

        // 1. Handle stdin control commands without blocking audio.
        if let Some(ctrl_rx) = args.control_rx {
            loop {
                match ctrl_rx.try_recv() {
                    Ok(ControlCommand::SetSttLocation(loc)) => {
                        did_work = true;
                        if let Some(router) = args.stt_router {
                            router.set_location(loc);
                            apply_stt_snapshot(&mut meta, router);
                        } else {
                            meta.stt_location = Some(loc.as_str().to_owned());
                        }
                        args.emitter.meta(meta.clone());
                    }
                    Ok(ControlCommand::SetEngine(EnginePreference::LocalCascade)) => {
                        playback_turn.cancel();
                        let _ = send_playback_event(&args.stop, args.spk_tx, OutputEvent::Flush);
                        clear_speaker_guard(args.cfg.audio.speaker_guard, args.busy);
                        let _ = ws.close(None);
                        let _ = ws.flush();
                        meta.engine = ENGINE_LOCAL_CASCADE.into();
                        meta.fallback_reason = Some("user_override".into());
                        return LiveExit::FallbackToLocal {
                            reason: "user_override".into(),
                            meta,
                            announce_fallback: false,
                        };
                    }
                    Ok(ControlCommand::SetEngine(pref)) => {
                        did_work = true;
                        let payload = serde_json::json!({
                            "type": "engine.switch",
                            "engine": pref.as_str(),
                        });
                        if queue_ws_message(
                            &mut ws,
                            Message::Text(payload.to_string().into()),
                            &mut pending_flush,
                        )
                        .is_err()
                        {
                            return fallback_on_disconnect(
                                &args,
                                &mut playback_turn,
                                meta,
                                received_ready,
                                "live_ws_write_failed",
                            );
                        }
                    }
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
                }
            }
        }

        // 2. Drain captured 16 kHz PCM frames (20 ms / 640 B) and send as binary WS frames.
        for _ in 0..MAX_MIC_DRAIN_PER_TICK {
            match args.mic_rx.try_recv() {
                Ok(frame) => {
                    did_work = true;
                    if is_speaking && !args.cfg.audio.speaker_guard {
                        let power: i64 = frame.iter().map(|&v| (v as i64) * (v as i64)).sum();
                        if power >= energy_threshold {
                            barge_in_loud += 1;
                            if barge_in_loud == 3 {
                                playback_turn.cancel();
                                playback_turn = TurnToken::new();
                                let _ = send_playback_event(
                                    &args.stop,
                                    args.spk_tx,
                                    OutputEvent::Flush,
                                );
                                is_speaking = false;
                                barge_in_loud = 0;
                                let _ = queue_ws_message(
                                    &mut ws,
                                    Message::Text(r#"{"type":"barge_in"}"#.into()),
                                    &mut pending_flush,
                                );
                            }
                        } else {
                            barge_in_loud = 0;
                        }
                    } else {
                        barge_in_loud = 0;
                    }

                    let mut bytes = Vec::with_capacity(FRAME_BYTES);
                    for sample in frame {
                        bytes.extend_from_slice(&sample.to_le_bytes());
                    }
                    if queue_ws_message(&mut ws, Message::Binary(bytes.into()), &mut pending_flush)
                        .is_err()
                    {
                        return fallback_on_disconnect(
                            &args,
                            &mut playback_turn,
                            meta,
                            received_ready,
                            "live_ws_write_failed",
                        );
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    playback_turn.cancel();
                    let _ = send_playback_event(&args.stop, args.spk_tx, OutputEvent::Flush);
                    clear_speaker_guard(args.cfg.audio.speaker_guard, args.busy);
                    let _ = ws.close(None);
                    let _ = ws.flush();
                    return LiveExit::MicClosed;
                }
            }
        }

        // 3. Periodic keepalive ping over tailnet.
        if last_ping.elapsed() >= KEEPALIVE_INTERVAL {
            last_ping = Instant::now();
            did_work = true;
            if queue_ws_message(
                &mut ws,
                Message::Text(r#"{"type":"ping"}"#.into()),
                &mut pending_flush,
            )
            .is_err()
            {
                return fallback_on_disconnect(
                    &args,
                    &mut playback_turn,
                    meta,
                    received_ready,
                    "live_ws_ping_failed",
                );
            }
        }

        // 4. Flush outgoing WebSocket buffer (non-blocking).
        if pending_flush {
            match ws.flush() {
                Ok(()) => pending_flush = false,
                Err(WsError::Io(ref e)) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => {
                    return fallback_on_disconnect(
                        &args,
                        &mut playback_turn,
                        meta,
                        received_ready,
                        "live_ws_flush_failed",
                    );
                }
            }
        }

        // 5. Drain incoming WebSocket frames (audio PCM + JSON control/events).
        loop {
            match ws.read() {
                Ok(Message::Binary(pcm)) => {
                    did_work = true;
                    if !pcm.is_empty()
                        && send_playback_event(
                            &args.stop,
                            args.spk_tx,
                            OutputEvent::Pcm {
                                turn: playback_turn.clone(),
                                sample_rate: negotiated_rate,
                                pcm: pcm.to_vec(),
                            },
                        )
                        .is_err()
                    {
                        return LiveExit::Stopped;
                    }
                }
                Ok(Message::Text(txt)) => {
                    did_work = true;
                    let Ok(env) = serde_json::from_str::<ServerEnvelope>(txt.as_str()) else {
                        continue;
                    };
                    match env.kind.as_str() {
                        "live.ready" => {
                            received_ready = true;
                            if let Some(ref eng) = env.engine
                                && !eng.is_empty()
                            {
                                meta.engine = eng.clone();
                            }
                            if let Some(rate) = env.output_sample_rate
                                && (rate == 16_000 || rate == 24_000)
                            {
                                negotiated_rate = rate;
                            }
                            merge_credit_fields(&mut meta, &env);
                            if let Some(router) = args.stt_router {
                                apply_stt_snapshot(&mut meta, router);
                            }
                            args.emitter.meta(meta.clone());
                            args.emitter.state(STATE_LISTENING);
                        }
                        "state" => {
                            if let Some(st) = env.state {
                                is_speaking = st == STATE_SPEAKING;
                                if args.cfg.audio.speaker_guard {
                                    args.busy.store(is_speaking, Ordering::Release);
                                }
                                if !is_speaking {
                                    barge_in_loud = 0;
                                    let _ = send_playback_event(
                                        &args.stop,
                                        args.spk_tx,
                                        OutputEvent::EndTurn {
                                            turn: playback_turn.clone(),
                                        },
                                    );
                                }
                                args.emitter.state(&st);
                            }
                        }
                        "transcript" => {
                            let is_final = env.is_final.unwrap_or(true);
                            if is_final
                                && let Some(text) = env.text.as_deref()
                                && !text.trim().is_empty()
                            {
                                let role = env.role.as_deref().unwrap_or("assistant");
                                args.emitter.transcript(role, text);
                            }
                        }
                        "playback.flush" => {
                            playback_turn.cancel();
                            playback_turn = TurnToken::new();
                            is_speaking = false;
                            barge_in_loud = 0;
                            clear_speaker_guard(args.cfg.audio.speaker_guard, args.busy);
                            let _ =
                                send_playback_event(&args.stop, args.spk_tx, OutputEvent::Flush);
                        }
                        "engine.fallback" => {
                            let to = env
                                .to
                                .or(env.engine)
                                .unwrap_or_else(|| ENGINE_LOCAL_CASCADE.to_string());
                            let reason = env
                                .reason
                                .or(env.fallback_reason)
                                .unwrap_or_else(|| "engine_fallback".to_string());
                            let _from = env.from;
                            meta.engine = to.clone();
                            meta.fallback_reason = Some(reason.clone());
                            if let Some(router) = args.stt_router {
                                apply_stt_snapshot(&mut meta, router);
                            }
                            args.emitter.meta(meta.clone());

                            if to == ENGINE_LOCAL_CASCADE {
                                playback_turn.cancel();
                                clear_speaker_guard(args.cfg.audio.speaker_guard, args.busy);
                                let _ = send_playback_event(
                                    &args.stop,
                                    args.spk_tx,
                                    OutputEvent::Flush,
                                );
                                let _ = ws.close(None);
                                let _ = ws.flush();
                                return LiveExit::FallbackToLocal {
                                    reason,
                                    meta,
                                    announce_fallback: received_ready,
                                };
                            }
                        }
                        "usage.update" => {
                            if let Some(eng) = env.engine.as_deref()
                                && !eng.is_empty()
                            {
                                meta.engine = eng.to_owned();
                            }
                            merge_credit_fields(&mut meta, &env);
                            args.emitter.meta(meta.clone());
                        }
                        "meta" => {
                            if let Some(eng) = env.engine.as_deref()
                                && !eng.is_empty()
                            {
                                meta.engine = eng.to_owned();
                            }
                            merge_credit_fields(&mut meta, &env);
                            if let Some(reason) = env.fallback_reason.or(env.reason) {
                                meta.fallback_reason = Some(reason);
                            }
                            if let Some(router) = args.stt_router {
                                apply_stt_snapshot(&mut meta, router);
                            }
                            args.emitter.meta(meta.clone());
                        }
                        "error" => {
                            let msg = match (env.code.as_deref(), env.message.as_deref()) {
                                (Some(c), Some(m)) if !c.is_empty() && !m.is_empty() => {
                                    format!("{c}: {m}")
                                }
                                (_, Some(m)) if !m.is_empty() => m.to_owned(),
                                (Some(c), _) if !c.is_empty() => c.to_owned(),
                                _ => "live gateway error".to_owned(),
                            };
                            args.emitter.error(&msg);
                        }
                        _ => {}
                    }
                }
                Ok(Message::Ping(payload)) => {
                    did_work = true;
                    let _ = queue_ws_message(&mut ws, Message::Pong(payload), &mut pending_flush);
                }
                Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {
                    did_work = true;
                }
                Ok(Message::Close(_)) => {
                    if args.stop.load(Ordering::Acquire) {
                        playback_turn.cancel();
                        clear_speaker_guard(args.cfg.audio.speaker_guard, args.busy);
                        return LiveExit::Stopped;
                    }
                    return fallback_on_disconnect(
                        &args,
                        &mut playback_turn,
                        meta,
                        received_ready,
                        "live_ws_closed",
                    );
                }
                Err(WsError::Io(ref e)) if e.kind() == ErrorKind::WouldBlock => break,
                Err(err) => {
                    if args.stop.load(Ordering::Acquire) {
                        playback_turn.cancel();
                        clear_speaker_guard(args.cfg.audio.speaker_guard, args.busy);
                        return LiveExit::Stopped;
                    }
                    return fallback_on_disconnect(
                        &args,
                        &mut playback_turn,
                        meta,
                        received_ready,
                        &format!("live_ws_error: {err}"),
                    );
                }
            }
        }

        if !did_work {
            thread::sleep(IDLE_POLL_SLEEP);
        }
    }
}

fn queue_ws_message(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    msg: Message,
    pending_flush: &mut bool,
) -> Result<(), ()> {
    match ws.write(msg) {
        Ok(()) => {
            *pending_flush = true;
            Ok(())
        }
        Err(WsError::Io(ref e)) if e.kind() == ErrorKind::WouldBlock => {
            *pending_flush = true;
            Ok(())
        }
        Err(_) => Err(()),
    }
}

fn fallback_on_disconnect(
    args: &LiveSessionArgs<'_>,
    playback_turn: &mut TurnToken,
    mut meta: MetaEvent,
    received_ready: bool,
    reason: &str,
) -> LiveExit {
    playback_turn.cancel();
    clear_speaker_guard(args.cfg.audio.speaker_guard, args.busy);
    let _ = send_playback_event(&args.stop, args.spk_tx, OutputEvent::Flush);

    if args.cfg.voice.mode == "live" && !received_ready {
        return LiveExit::Fatal(reason.to_owned());
    }

    meta.engine = ENGINE_LOCAL_CASCADE.into();
    meta.fallback_reason = Some(reason.to_owned());
    if let Some(router) = args.stt_router {
        apply_stt_snapshot(&mut meta, router);
    }
    args.emitter.meta(meta.clone());
    LiveExit::FallbackToLocal {
        reason: reason.to_owned(),
        meta,
        announce_fallback: received_ready,
    }
}

fn send_playback_event(
    stop: &AtomicBool,
    spk_tx: &SyncSender<OutputEvent>,
    mut ev: OutputEvent,
) -> Result<(), ()> {
    loop {
        if stop.load(Ordering::Acquire) {
            return Err(());
        }
        match spk_tx.try_send(ev) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Full(returned)) => {
                ev = returned;
                thread::sleep(Duration::from_millis(2));
            }
            Err(TrySendError::Disconnected(_)) => return Err(()),
        }
    }
}

fn clear_speaker_guard(speaker_guard: bool, busy: &AtomicBool) {
    if speaker_guard {
        busy.store(false, Ordering::Release);
    }
}

fn merge_credit_fields(meta: &mut MetaEvent, env: &ServerEnvelope) {
    if let Some(rem) = env.gemini_credit_remaining_usd {
        meta.gemini_credit_remaining_usd = Some(rem);
    }
    if let Some(cap) = env.gemini_credit_cap_usd {
        meta.gemini_credit_cap_usd = Some(cap);
    }
    if let Some(ref status) = env.gemini_credit_status
        && !status.is_empty()
    {
        meta.gemini_credit_status = Some(status.clone());
    }
}

pub(crate) fn base_meta(
    engine: &str,
    stt_router: Option<&Arc<SttRouter>>,
    fallback_reason: Option<&str>,
) -> MetaEvent {
    let mut meta = MetaEvent::new(engine);
    meta.fallback_reason = fallback_reason.map(str::to_owned);
    if let Some(router) = stt_router {
        apply_stt_snapshot(&mut meta, router);
    }
    meta
}

pub(crate) fn apply_stt_snapshot(meta: &mut MetaEvent, router: &SttRouter) {
    let snap = router.snapshot();
    meta.stt_location = Some(snap.location.as_str().to_owned());
    meta.stt_worker = snap.active_worker;
    meta.stt_latency_ms = snap.latency_ms;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_live_ws_url() {
        let u = build_live_ws_url(
            "https://gateway.example.ts.net:8787/",
            "/v1/sessions/{session_id}/live",
            "sess/42",
            EnginePreference::Auto,
            24_000,
        )
        .unwrap();
        assert_eq!(
            u,
            "wss://gateway.example.ts.net:8787/v1/sessions/sess%2F42/live?engine=auto&output_rate=24000"
        );

        let u2 = build_live_ws_url(
            "http://127.0.0.1:8787",
            "/v1/sessions/{session_id}/live",
            "sess-1",
            EnginePreference::GptLiveSubscription,
            16_000,
        )
        .unwrap();
        assert_eq!(
            u2,
            "ws://127.0.0.1:8787/v1/sessions/sess-1/live?engine=gpt-live-subscription&output_rate=16000"
        );
    }
}
