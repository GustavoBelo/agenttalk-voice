use crate::audio::{
    AdapterSynthesizer, AudioIO, MockSynthesizer, OutputEvent, Synthesizer, capture,
    play_pcm_device,
};
use crate::config::Config;
use crate::events::{
    ControlCommand, ENGINE_LOCAL_CASCADE, Emitter, EnginePreference, MetaEvent, STATE_CLOSING,
    STATE_LISTENING, STATE_PROCESSING, STATE_SPEAKING, STATE_STARTING,
};
use crate::gateway::{Client, GatewayError, TurnRequest};
use crate::live_client::{self, LiveExit, LiveSessionArgs, apply_stt_snapshot, base_meta};
use crate::recognizer::{MockRecognizer, Transcriber, WhisperRecognizer};
use crate::stt_router::SttRouter;
use crate::voice::{FRAME_BYTES, Frame, Stream, TurnToken};
use std::env;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const LOCAL_FALLBACK_NOTICE: &str = "Conexão ao vivo indisponível, continuando no modo local.";

#[derive(Debug)]
pub enum SessionError {
    Auth {
        message: String,
        authorize_url: String,
    },
    Message(String),
}

enum RuntimeMode {
    Live(EnginePreference),
    LocalCascade {
        fallback_reason: Option<String>,
        announce_fallback: bool,
        base_meta: Option<Box<MetaEvent>>,
    },
}

enum CascadeExit {
    Stopped,
    MicClosed,
    SwitchToLive(EnginePreference),
}

pub fn resolve_adapter_path(configured: &str) -> Result<String, String> {
    resolve_adapter_path_with(
        configured,
        env::current_exe().ok(),
        env::var("XDG_DATA_HOME").ok(),
        env::var("HOME").ok(),
        PathBuf::from("."),
    )
}

fn resolve_adapter_path_with(
    configured: &str,
    exe: Option<PathBuf>,
    xdg_data_home: Option<String>,
    home: Option<String>,
    cwd: PathBuf,
) -> Result<String, String> {
    if !configured.is_empty() {
        let p = PathBuf::from(configured);
        if p.is_file() {
            return Ok(configured.to_owned());
        }
        return Err(format!("adapter script not found at {configured}"));
    }

    let mut candidates = Vec::new();

    if let Some(exe_path) = exe {
        let mut exe_dirs = Vec::new();
        if let Some(dir) = exe_path.parent() {
            exe_dirs.push(dir.to_path_buf());
        }
        if let Ok(canon) = exe_path.canonicalize()
            && let Some(dir) = canon.parent()
        {
            let dir_buf = dir.to_path_buf();
            if !exe_dirs.contains(&dir_buf) {
                exe_dirs.push(dir_buf);
            }
        }
        for dir in exe_dirs {
            candidates.push(dir.join("adapter").join("device.py"));
            candidates.push(
                dir.join("..")
                    .join("share")
                    .join("agenttalk-voice")
                    .join("adapter")
                    .join("device.py"),
            );
            candidates.push(dir.join("..").join("adapter").join("device.py"));
            candidates.push(dir.join("..").join("..").join("adapter").join("device.py"));
        }
    }

    if let Some(data_home) = xdg_data_home.filter(|v| !v.is_empty()) {
        candidates.push(
            PathBuf::from(data_home)
                .join("agenttalk-voice")
                .join("adapter")
                .join("device.py"),
        );
    } else if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        candidates.push(
            PathBuf::from(home_dir)
                .join(".local")
                .join("share")
                .join("agenttalk-voice")
                .join("adapter")
                .join("device.py"),
        );
    }

    candidates.push(cwd.join("adapter").join("device.py"));

    for candidate in candidates {
        if candidate.is_file() {
            return Ok(candidate.to_string_lossy().into_owned());
        }
    }
    Err("adapter/device.py not found; pass --adapter or set AGENTTALK_ADAPTER".into())
}

pub fn run_session(
    stop: Arc<AtomicBool>,
    cfg: Config,
    gw: Arc<dyn Client>,
    emitter: Emitter,
) -> Result<(), SessionError> {
    run_session_with_audio(stop, cfg, gw, emitter, None, None)
}

pub fn run_session_with_control(
    stop: Arc<AtomicBool>,
    cfg: Config,
    gw: Arc<dyn Client>,
    emitter: Emitter,
    control_rx: Option<Receiver<ControlCommand>>,
) -> Result<(), SessionError> {
    run_session_with_audio(stop, cfg, gw, emitter, control_rx, None)
}

pub fn run_session_with_audio(
    stop: Arc<AtomicBool>,
    cfg: Config,
    gw: Arc<dyn Client>,
    emitter: Emitter,
    control_rx: Option<Receiver<ControlCommand>>,
    audio_override: Option<AudioIO>,
) -> Result<(), SessionError> {
    emitter.state(STATE_STARTING);

    let session_info = match gw.ensure_session() {
        Ok(info) => info,
        Err(err) => return Err(map_gateway_error(err)),
    };

    let needs_adapter = (audio_override.is_none() && cfg.audio.backend == "adapter")
        || cfg.stt.provider == "faster-whisper"
        || cfg.stt.provider == "router"
        || cfg.tts.provider != "mock"
        || (!cfg.tts.private_provider.is_empty() && cfg.tts.private_provider != "mock");

    let adapter_path = if needs_adapter {
        match resolve_adapter_path(&cfg.adapter.script_path) {
            Ok(p) => p,
            Err(e)
                if (audio_override.is_none() && cfg.audio.backend == "adapter")
                    || (!cfg.will_attempt_live()
                        && (cfg.stt.provider == "faster-whisper"
                            || cfg.tts.provider != "mock")) =>
            {
                let _ = gw.close_session();
                return Err(SessionError::Message(e));
            }
            Err(_) => String::new(),
        }
    } else {
        String::new()
    };

    let audio_output_rate = audio_override
        .as_ref()
        .map(|a| a.output_sample_rate)
        .unwrap_or_else(|| cfg.effective_output_sample_rate());

    let stt_router: Option<Arc<SttRouter>> = if cfg.stt.provider == "router" {
        match SttRouter::from_config(
            &cfg,
            (!adapter_path.is_empty()).then(|| adapter_path.clone()),
        ) {
            Ok(r) => Some(Arc::new(r)),
            Err(e) => {
                let _ = gw.close_session();
                return Err(SessionError::Message(format!("start stt router: {e}")));
            }
        }
    } else {
        None
    };

    let tts: Arc<dyn Synthesizer> = if cfg.tts.provider == "mock"
        && (cfg.tts.private_provider.is_empty() || cfg.tts.private_provider == "mock")
    {
        Arc::new(MockSynthesizer::new())
    } else {
        Arc::new(AdapterSynthesizer::new_with_rate(
            cfg.clone(),
            adapter_path.clone(),
            audio_output_rate,
        ))
    };

    let mut audio_io = if let Some(custom) = audio_override {
        custom
    } else if cfg.audio.backend == "mock" {
        AudioIO::start_mock_with_rate(
            Arc::clone(&stop),
            cfg.audio.mock_utterances.len(),
            Duration::from_millis(60),
            audio_output_rate,
        )
    } else {
        match AudioIO::start_adapter_with_rate(&cfg, &adapter_path, audio_output_rate) {
            Ok(io) => io,
            Err(e) => {
                if let Some(ref r) = stt_router {
                    r.close();
                }
                let _ = gw.close_session();
                return Err(SessionError::Message(format!("start audio device: {e}")));
            }
        }
    };

    let (mic_tx, mic_rx) = mpsc::channel::<Frame>();
    let (spk_tx, spk_rx) = mpsc::sync_channel::<OutputEvent>(64);

    let busy = Arc::new(AtomicBool::new(false));
    let fatal: Arc<Mutex<Option<SessionError>>> = Arc::new(Mutex::new(None));
    let turn_seq = Arc::new(AtomicU64::new(0));

    let input = audio_io.input;
    let output = audio_io.output;
    let play_rate = audio_io.output_sample_rate;

    let stop_cap = Arc::clone(&stop);
    let busy_cap = Arc::clone(&busy);
    let cap_handle = thread::spawn(move || capture(&stop_cap, input, mic_tx, &busy_cap));

    let stop_play = Arc::clone(&stop);
    let play_handle = thread::spawn(move || play_pcm_device(&stop_play, output, spk_rx, play_rate));

    let mut local_stt: Option<Arc<dyn Transcriber>> = stt_router
        .as_ref()
        .map(|r| Arc::clone(r) as Arc<dyn Transcriber>);

    let mut active_mode = if cfg.will_attempt_live() {
        let pref = EnginePreference::from_str(&cfg.voice.engine_preference)
            .unwrap_or(EnginePreference::Auto);
        RuntimeMode::Live(pref)
    } else {
        RuntimeMode::LocalCascade {
            fallback_reason: None,
            announce_fallback: false,
            base_meta: None,
        }
    };

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        match active_mode {
            RuntimeMode::Live(engine_pref) => {
                let exit = live_client::run_live_session(LiveSessionArgs {
                    stop: Arc::clone(&stop),
                    cfg: &cfg,
                    gw: &gw,
                    session_id: &session_info.session_id,
                    engine_preference: engine_pref,
                    audio_output_rate: play_rate,
                    mic_rx: &mic_rx,
                    spk_tx: &spk_tx,
                    busy: &busy,
                    control_rx: control_rx.as_ref(),
                    stt_router: stt_router.as_ref(),
                    emitter: &emitter,
                });
                match exit {
                    LiveExit::Stopped | LiveExit::MicClosed => break,
                    LiveExit::AuthError(err) => {
                        set_fatal(&fatal, map_gateway_error(err));
                        break;
                    }
                    LiveExit::Fatal(msg) => {
                        set_fatal(&fatal, SessionError::Message(msg));
                        break;
                    }
                    LiveExit::FallbackToLocal {
                        reason,
                        meta,
                        announce_fallback,
                    } => {
                        active_mode = RuntimeMode::LocalCascade {
                            fallback_reason: Some(reason),
                            announce_fallback,
                            base_meta: Some(Box::new(meta)),
                        };
                    }
                }
            }
            RuntimeMode::LocalCascade {
                fallback_reason,
                announce_fallback,
                base_meta: carried_meta,
            } => {
                let stt = match ensure_local_stt(&mut local_stt, &cfg, &adapter_path) {
                    Ok(s) => s,
                    Err(e) => {
                        set_fatal(&fatal, SessionError::Message(e));
                        break;
                    }
                };

                let mut meta = carried_meta.map(|b| *b).unwrap_or_else(|| {
                    base_meta(
                        ENGINE_LOCAL_CASCADE,
                        stt_router.as_ref(),
                        fallback_reason.as_deref(),
                    )
                });
                meta.engine = ENGINE_LOCAL_CASCADE.into();
                if fallback_reason.is_some() {
                    meta.fallback_reason = fallback_reason.clone();
                }
                if let Some(ref router) = stt_router {
                    apply_stt_snapshot(&mut meta, router);
                } else {
                    meta.stt_location = Some(cfg.stt.location.clone());
                    meta.stt_worker = Some(cfg.stt.provider.clone());
                }
                emitter.meta(meta.clone());

                if announce_fallback {
                    announce_local_fallback(&stop, &tts, &spk_tx, &emitter);
                }

                match run_local_cascade(LocalCascadeArgs {
                    stop: Arc::clone(&stop),
                    cfg: &cfg,
                    gw: &gw,
                    stt: &stt,
                    stt_router: stt_router.as_ref(),
                    tts: &tts,
                    mic_rx: &mic_rx,
                    spk_tx: &spk_tx,
                    busy: &busy,
                    fatal: &fatal,
                    turn_seq: &turn_seq,
                    control_rx: control_rx.as_ref(),
                    emitter: &emitter,
                    base_meta: meta,
                }) {
                    CascadeExit::Stopped | CascadeExit::MicClosed => break,
                    CascadeExit::SwitchToLive(pref) => {
                        active_mode = RuntimeMode::Live(pref);
                    }
                }
            }
        }
    }

    stop.store(true, Ordering::Release);
    drop(spk_tx);

    let play_res = play_handle.join().unwrap_or(Ok(()));
    let cap_res = cap_handle.join().unwrap_or(Ok(()));
    if let Some(worker) = audio_io.worker.take() {
        let _ = worker.join();
    }
    if let Some(mut child) = audio_io.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    if let Some(stt) = local_stt.take() {
        stt.close();
    } else if let Some(ref router) = stt_router {
        router.close();
    }
    let _ = gw.close_session();

    if let Some(err) = fatal.lock().unwrap().take() {
        return Err(err);
    }
    if let Err(e) = play_res {
        return Err(SessionError::Message(format!("playback: {e}")));
    }
    if let Err(e) = cap_res {
        return Err(SessionError::Message(format!("capture: {e}")));
    }

    emitter.state(STATE_CLOSING);
    Ok(())
}

fn ensure_local_stt(
    slot: &mut Option<Arc<dyn Transcriber>>,
    cfg: &Config,
    adapter_path: &str,
) -> Result<Arc<dyn Transcriber>, String> {
    if let Some(ref existing) = *slot {
        return Ok(Arc::clone(existing));
    }
    let created: Arc<dyn Transcriber> = match cfg.stt.provider.as_str() {
        "mock" => Arc::new(MockRecognizer::new(cfg.audio.mock_utterances.clone())),
        _ => {
            if adapter_path.is_empty() {
                return Err(
                    "adapter/device.py not found; pass --adapter or set AGENTTALK_ADAPTER".into(),
                );
            }
            let r = WhisperRecognizer::start(cfg, adapter_path)
                .map_err(|e| format!("start whisper: {e}"))?;
            Arc::new(r)
        }
    };
    *slot = Some(Arc::clone(&created));
    Ok(created)
}

fn announce_local_fallback(
    stop: &AtomicBool,
    tts: &Arc<dyn Synthesizer>,
    spk_tx: &SyncSender<OutputEvent>,
    emitter: &Emitter,
) {
    let turn = TurnToken::new();
    // Strictly synthesize the fallback notice via local Piper (`personal = true`) so it never
    // calls a cloud TTS endpoint; if Piper is not configured, silently proceed into cascade mode.
    let Ok(pcm) = tts.synthesize(&turn, LOCAL_FALLBACK_NOTICE, true) else {
        return;
    };
    if pcm.is_empty() || !pcm.len().is_multiple_of(2) {
        return;
    }
    emitter.state(STATE_SPEAKING);
    let _ = send_output_event(
        stop,
        &turn,
        spk_tx,
        OutputEvent::Pcm {
            turn: turn.clone(),
            sample_rate: tts.output_sample_rate(),
            pcm,
        },
    );
    let _ = send_output_event(
        stop,
        &turn,
        spk_tx,
        OutputEvent::EndTurn { turn: turn.clone() },
    );
}

struct LocalCascadeArgs<'a> {
    stop: Arc<AtomicBool>,
    cfg: &'a Config,
    gw: &'a Arc<dyn Client>,
    stt: &'a Arc<dyn Transcriber>,
    stt_router: Option<&'a Arc<SttRouter>>,
    tts: &'a Arc<dyn Synthesizer>,
    mic_rx: &'a Receiver<Frame>,
    spk_tx: &'a SyncSender<OutputEvent>,
    busy: &'a Arc<AtomicBool>,
    fatal: &'a Arc<Mutex<Option<SessionError>>>,
    turn_seq: &'a Arc<AtomicU64>,
    control_rx: Option<&'a Receiver<ControlCommand>>,
    emitter: &'a Emitter,
    base_meta: MetaEvent,
}

fn run_local_cascade(args: LocalCascadeArgs<'_>) -> CascadeExit {
    let asking_lock = Arc::new(Mutex::new(()));
    let max_runes = if args.cfg.history.max_runes == 0 {
        1000
    } else {
        args.cfg.history.max_runes
    };
    let speaker_guard = args.cfg.audio.speaker_guard;
    let shared_meta = Arc::new(Mutex::new(args.base_meta));

    args.emitter.state(STATE_LISTENING);

    let mut stream = Stream::new(args.cfg.audio.threshold);
    let mut workers = Vec::new();
    let mut exit_reason = CascadeExit::Stopped;

    while !args.stop.load(Ordering::Acquire) {
        if let Some(ctrl_rx) = args.control_rx {
            let mut switch_to_live = None;
            loop {
                match ctrl_rx.try_recv() {
                    Ok(ControlCommand::SetSttLocation(loc)) => {
                        let updated = {
                            let mut m = shared_meta.lock().unwrap();
                            if let Some(router) = args.stt_router {
                                router.set_location(loc);
                                apply_stt_snapshot(&mut m, router);
                            } else {
                                m.stt_location = Some(loc.as_str().to_owned());
                            }
                            m.clone()
                        };
                        args.emitter.meta(updated);
                    }
                    Ok(ControlCommand::SetEngine(EnginePreference::LocalCascade)) => {
                        let current = shared_meta.lock().unwrap().clone();
                        args.emitter.meta(current);
                    }
                    Ok(ControlCommand::SetEngine(pref)) => {
                        if args.gw.live_base_url().is_some() {
                            switch_to_live = Some(pref);
                            break;
                        }
                    }
                    Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
                }
            }
            if let Some(pref) = switch_to_live {
                exit_reason = CascadeExit::SwitchToLive(pref);
                break;
            }
        }

        let frame = match args.mic_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(f) => f,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                exit_reason = CascadeExit::MicClosed;
                break;
            }
        };
        if args.stop.load(Ordering::Acquire) {
            break;
        }
        let Some((input, turn)) = stream.push(frame) else {
            continue;
        };

        let stop_ref = Arc::clone(&args.stop);
        let gw_ref = Arc::clone(args.gw);
        let stt_ref = Arc::clone(args.stt);
        let stt_router_ref = args.stt_router.cloned();
        let tts_ref = Arc::clone(args.tts);
        let spk_tx_ref = args.spk_tx.clone();
        let emitter_ref = args.emitter.clone();
        let busy_ref = Arc::clone(args.busy);
        let fatal_ref = Arc::clone(args.fatal);
        let asking_ref = Arc::clone(&asking_lock);
        let seq_ref = Arc::clone(args.turn_seq);
        let meta_ref = Arc::clone(&shared_meta);

        workers.push(thread::spawn(move || {
            if speaker_guard {
                busy_ref.store(true, Ordering::Release);
            }
            let _busy_guard = BusyReset(speaker_guard.then(|| Arc::clone(&busy_ref)));

            let mut pcm = vec![0u8; input.len() * FRAME_BYTES];
            for (i, frame) in input.iter().enumerate() {
                for (j, sample) in frame.iter().enumerate() {
                    let b = sample.to_le_bytes();
                    pcm[i * FRAME_BYTES + 2 * j] = b[0];
                    pcm[i * FRAME_BYTES + 2 * j + 1] = b[1];
                }
            }

            emitter_ref.state(STATE_PROCESSING);

            let transcript = match stt_ref.transcribe(&turn, &pcm) {
                Ok(t) => {
                    if let Some(ref router) = stt_router_ref {
                        let updated = {
                            let mut m = meta_ref.lock().unwrap();
                            apply_stt_snapshot(&mut m, router);
                            m.clone()
                        };
                        emitter_ref.meta(updated);
                    }
                    t
                }
                Err(e) => {
                    if !turn.is_cancelled() {
                        eprintln!("transcribe failed: {e}");
                        emitter_ref.state(STATE_LISTENING);
                    }
                    return;
                }
            };
            let question = transcript.trim();
            if question.is_empty() || question.chars().count() > max_runes {
                if !turn.is_cancelled() {
                    emitter_ref.state(STATE_LISTENING);
                }
                return;
            }
            emitter_ref.transcript("user", question);

            let _ask_guard = asking_ref.lock().unwrap();
            if turn.is_cancelled() || stop_ref.load(Ordering::Acquire) {
                return;
            }

            let client_turn_id =
                format!("voice-turn-{}", seq_ref.fetch_add(1, Ordering::Relaxed) + 1);
            let gw_for_interrupt = Arc::clone(&gw_ref);
            let turn_for_watch = turn.clone();
            let stop_for_watch = Arc::clone(&stop_ref);
            let request_done = Arc::new(AtomicBool::new(false));
            let request_done_bg = Arc::clone(&request_done);
            let tid_for_watch = client_turn_id.clone();

            // Notify gateway of barge-in while a turn is in flight.
            let watcher = thread::spawn(move || {
                while !request_done_bg.load(Ordering::Acquire) {
                    if turn_for_watch.is_cancelled() {
                        if !stop_for_watch.load(Ordering::Acquire) {
                            let _ = gw_for_interrupt.interrupt(&tid_for_watch, "barge_in");
                        }
                        return;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
            });

            let resp = gw_ref.send_turn(TurnRequest {
                session_id: String::new(),
                text: question.to_owned(),
                intent: "auto".into(),
                stream: false,
                client_turn_id,
            });
            request_done.store(true, Ordering::Release);
            let _ = watcher.join();

            let resp = match resp {
                Ok(r) => r,
                Err(err @ GatewayError::Auth { .. }) => {
                    set_fatal(&fatal_ref, map_gateway_error(err));
                    stop_ref.store(true, Ordering::Release);
                    return;
                }
                Err(err) => {
                    if !turn.is_cancelled() {
                        emitter_ref.error(&err.to_string());
                        emitter_ref.state(STATE_LISTENING);
                    }
                    return;
                }
            };

            if turn.is_cancelled() || resp.text.is_empty() {
                return;
            }
            emitter_ref.transcript("assistant", &resp.text);

            let audio = match tts_ref.synthesize(&turn, &resp.text, resp.is_personal()) {
                Ok(a) => a,
                Err(e) => {
                    if !turn.is_cancelled() {
                        emitter_ref.error(&e);
                        emitter_ref.state(STATE_LISTENING);
                    }
                    return;
                }
            };
            if audio.is_empty() || !audio.len().is_multiple_of(2) {
                if !turn.is_cancelled() {
                    emitter_ref.state(STATE_LISTENING);
                }
                return;
            }

            emitter_ref.state(STATE_SPEAKING);
            let synth_rate = tts_ref.output_sample_rate();
            if send_output_event(
                &stop_ref,
                &turn,
                &spk_tx_ref,
                OutputEvent::Pcm {
                    turn: turn.clone(),
                    sample_rate: synth_rate,
                    pcm: audio,
                },
            )
            .is_err()
            {
                return;
            }
            let _ = send_output_event(
                &stop_ref,
                &turn,
                &spk_tx_ref,
                OutputEvent::EndTurn { turn: turn.clone() },
            );
            if !turn.is_cancelled() && !stop_ref.load(Ordering::Acquire) {
                emitter_ref.state(STATE_LISTENING);
            }
        }));
    }

    stream.reset();
    for handle in workers {
        let _ = handle.join();
    }
    exit_reason
}

fn send_output_event(
    stop: &AtomicBool,
    turn: &TurnToken,
    spk_tx: &SyncSender<OutputEvent>,
    mut ev: OutputEvent,
) -> Result<(), ()> {
    loop {
        if turn.is_cancelled() || stop.load(Ordering::Acquire) {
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

fn set_fatal(slot: &Arc<Mutex<Option<SessionError>>>, err: SessionError) {
    let mut f = slot.lock().unwrap();
    if f.is_none() {
        *f = Some(err);
    }
}

struct BusyReset(Option<Arc<AtomicBool>>);
impl Drop for BusyReset {
    fn drop(&mut self) {
        if let Some(ref flag) = self.0 {
            flag.store(false, Ordering::Release);
        }
    }
}

fn map_gateway_error(err: GatewayError) -> SessionError {
    match err {
        GatewayError::Auth {
            message,
            authorize_url,
        } => SessionError::Auth {
            message,
            authorize_url,
        },
        other => SessionError::Message(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Event;
    use std::io::Write;

    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_run_session_mock_emits_canonical_jsonl_states() {
        let mut cfg = Config {
            events: "jsonl".into(),
            ..Default::default()
        };
        cfg.gateway.protocol = "mock".into();
        cfg.audio.backend = "mock".into();
        cfg.audio.mock_utterances = vec!["Olá".into(), "Qual minha agenda?".into()];
        cfg.stt.provider = "mock".into();
        cfg.tts.provider = "mock".into();
        cfg.tts.private_provider = "mock".into();

        let out = Arc::new(Mutex::new(Vec::new()));
        let emitter = Emitter::new("jsonl", Box::new(SharedBuf(Arc::clone(&out))));
        let gw = crate::gateway::new_client(cfg.gateway.clone(), None).unwrap();
        let stop = Arc::new(AtomicBool::new(false));

        run_session(stop, cfg, gw, emitter).expect("mock session failed");

        let raw = String::from_utf8(out.lock().unwrap().clone()).unwrap();
        let mut states = Vec::new();
        let mut metas = Vec::new();
        for line in raw.lines().filter(|l| !l.trim().is_empty()) {
            let val: serde_json::Value = serde_json::from_str(line).unwrap();
            match val["type"].as_str() {
                Some("state") => states.push(serde_json::from_value::<Event>(val).unwrap().state),
                Some("meta") => metas.push(serde_json::from_value::<MetaEvent>(val).unwrap()),
                other => panic!("unexpected event type: {other:?}"),
            }
        }

        let expected = ["starting", "listening", "processing", "speaking", "closing"];
        let mut idx = 0;
        for s in &states {
            if idx < expected.len() && s == expected[idx] {
                idx += 1;
            }
        }
        assert_eq!(idx, expected.len(), "missing expected states in {states:?}");
        assert!(
            metas.iter().any(|m| m.engine == ENGINE_LOCAL_CASCADE),
            "expected local-cascade meta event, got {metas:?}"
        );
    }

    #[test]
    fn test_resolve_adapter_path_precedence() {
        let root = env::temp_dir().join(format!("agenttalk-voice-adapter-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let exe_dir = root.join("install");
        let exe_adapter = exe_dir.join("adapter").join("device.py");
        let xdg_data = root.join("xdg_data");
        let xdg_adapter = xdg_data
            .join("agenttalk-voice")
            .join("adapter")
            .join("device.py");
        let cwd_dir = root.join("cwd");
        let cwd_adapter = cwd_dir.join("adapter").join("device.py");

        for p in [&exe_adapter, &xdg_adapter, &cwd_adapter] {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "# stub\n").unwrap();
        }

        // 1. Relative to current_exe wins over XDG data and ./adapter/device.py.
        let found = resolve_adapter_path_with(
            "",
            Some(exe_dir.join("agenttalk-voice")),
            Some(xdg_data.to_string_lossy().into_owned()),
            None,
            cwd_dir.clone(),
        )
        .unwrap();
        assert_eq!(PathBuf::from(found), exe_adapter);

        // 2. XDG data home wins over ./adapter/device.py when exe-relative is absent.
        let found = resolve_adapter_path_with(
            "",
            Some(root.join("other_bin").join("agenttalk-voice")),
            Some(xdg_data.to_string_lossy().into_owned()),
            None,
            cwd_dir.clone(),
        )
        .unwrap();
        assert_eq!(PathBuf::from(found), xdg_adapter);

        // 3. ./adapter/device.py is used as fallback when installed paths are absent.
        let found = resolve_adapter_path_with(
            "",
            Some(root.join("other_bin").join("agenttalk-voice")),
            Some(root.join("empty_xdg").to_string_lossy().into_owned()),
            None,
            cwd_dir.clone(),
        )
        .unwrap();
        assert_eq!(PathBuf::from(found), cwd_adapter);

        // 4. Explicit configured path wins over everything and errors if missing.
        let found = resolve_adapter_path_with(
            cwd_adapter.to_str().unwrap(),
            Some(exe_dir.join("agenttalk-voice")),
            Some(xdg_data.to_string_lossy().into_owned()),
            None,
            cwd_dir,
        )
        .unwrap();
        assert_eq!(PathBuf::from(found), cwd_adapter);
        assert!(
            resolve_adapter_path_with("/nonexistent/device.py", None, None, None, root.clone())
                .is_err()
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
