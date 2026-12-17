use crate::audio::{
    AdapterSynthesizer, AudioIO, MockSynthesizer, Synthesizer, capture, play_device,
};
use crate::config::Config;
use crate::events::{
    Emitter, STATE_CLOSING, STATE_LISTENING, STATE_PROCESSING, STATE_SPEAKING, STATE_STARTING,
};
use crate::gateway::{Client, GatewayError, TurnRequest};
use crate::recognizer::{MockRecognizer, Transcriber, WhisperRecognizer};
use crate::stt_router::SttRouter;
use crate::voice::{self, FRAME_BYTES, FRAME_SAMPLES, Frame, TurnToken};
use std::env;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

#[derive(Debug)]
pub enum SessionError {
    Auth {
        message: String,
        authorize_url: String,
    },
    Message(String),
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
    emitter.state(STATE_STARTING);

    if let Err(err) = gw.ensure_session() {
        return Err(map_gateway_error(err));
    }

    let needs_adapter = cfg.audio.backend == "adapter"
        || cfg.stt.provider == "faster-whisper"
        || cfg.stt.provider == "router"
        || cfg.tts.provider != "mock"
        || (!cfg.tts.private_provider.is_empty() && cfg.tts.private_provider != "mock");

    let adapter_path = if needs_adapter {
        match resolve_adapter_path(&cfg.adapter.script_path) {
            Ok(p) => p,
            Err(e)
                if cfg.audio.backend == "adapter"
                    || cfg.stt.provider == "faster-whisper"
                    || cfg.tts.provider != "mock" =>
            {
                let _ = gw.close_session();
                return Err(SessionError::Message(e));
            }
            Err(_) => String::new(),
        }
    } else {
        String::new()
    };

    let stt: Arc<dyn Transcriber> = match cfg.stt.provider.as_str() {
        "mock" => Arc::new(MockRecognizer::new(cfg.audio.mock_utterances.clone())),
        "router" => match SttRouter::from_config(
            &cfg,
            (!adapter_path.is_empty()).then(|| adapter_path.clone()),
        ) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                let _ = gw.close_session();
                return Err(SessionError::Message(format!("start stt router: {e}")));
            }
        },
        _ => match WhisperRecognizer::start(&cfg, &adapter_path) {
            Ok(r) => Arc::new(r),
            Err(e) => {
                let _ = gw.close_session();
                return Err(SessionError::Message(format!("start whisper: {e}")));
            }
        },
    };

    let tts: Arc<dyn Synthesizer> = if cfg.tts.provider == "mock"
        && (cfg.tts.private_provider.is_empty() || cfg.tts.private_provider == "mock")
    {
        Arc::new(MockSynthesizer::new())
    } else {
        Arc::new(AdapterSynthesizer::new(cfg.clone(), adapter_path.clone()))
    };

    let mut audio_io = if cfg.audio.backend == "mock" {
        AudioIO::start_mock(
            Arc::clone(&stop),
            cfg.audio.mock_utterances.len(),
            Duration::from_millis(60),
        )
    } else {
        match AudioIO::start_adapter(&cfg, &adapter_path) {
            Ok(io) => io,
            Err(e) => {
                stt.close();
                let _ = gw.close_session();
                return Err(SessionError::Message(format!("start audio device: {e}")));
            }
        }
    };

    let (mic_tx, mic_rx) = mpsc::channel::<Frame>();
    let (spk_tx, spk_rx) = mpsc::sync_channel::<voice::Playback>(32);

    let busy = Arc::new(AtomicBool::new(false));
    let fatal: Arc<Mutex<Option<SessionError>>> = Arc::new(Mutex::new(None));
    let asking_lock = Arc::new(Mutex::new(()));
    let turn_seq = Arc::new(AtomicU64::new(0));
    let max_runes = if cfg.history.max_runes == 0 {
        1000
    } else {
        cfg.history.max_runes
    };
    let speaker_guard = cfg.audio.speaker_guard;

    let reply = {
        let stop_ref = Arc::clone(&stop);
        let gw_ref = Arc::clone(&gw);
        let stt_ref = Arc::clone(&stt);
        let tts_ref = Arc::clone(&tts);
        let emitter_ref = emitter.clone();
        let busy_ref = Arc::clone(&busy);
        let fatal_ref = Arc::clone(&fatal);
        let asking_ref = Arc::clone(&asking_lock);
        let seq_ref = Arc::clone(&turn_seq);

        Arc::new(
            move |turn: TurnToken, input: Vec<Frame>, play: &dyn Fn(Frame) -> Result<(), ()>| {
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
                    Ok(t) => t,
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
                        let mut f = fatal_ref.lock().unwrap();
                        if f.is_none() {
                            *f = Some(map_gateway_error(err));
                        }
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
                if audio.is_empty() || audio.len() % 2 != 0 {
                    if !turn.is_cancelled() {
                        emitter_ref.state(STATE_LISTENING);
                    }
                    return;
                }

                emitter_ref.state(STATE_SPEAKING);
                for chunk in audio.chunks(FRAME_BYTES) {
                    let mut frame = [0i16; FRAME_SAMPLES];
                    for (dst, src) in frame.iter_mut().zip(chunk.as_chunks::<2>().0) {
                        *dst = i16::from_le_bytes(*src);
                    }
                    if play(frame).is_err() {
                        return;
                    }
                }
                if !turn.is_cancelled() && !stop_ref.load(Ordering::Acquire) {
                    emitter_ref.state(STATE_LISTENING);
                }
            },
        )
    };

    emitter.state(STATE_LISTENING);

    let input = audio_io.input;
    let output = audio_io.output;

    let stop_cap = Arc::clone(&stop);
    let busy_cap = Arc::clone(&busy);
    let cap_handle = thread::spawn(move || capture(&stop_cap, input, mic_tx, &busy_cap));

    let stop_eng = Arc::clone(&stop);
    let threshold = cfg.audio.threshold;
    let eng_handle = thread::spawn(move || voice::run(stop_eng, threshold, mic_rx, reply, spk_tx));

    let play_res = play_device(&stop, output, spk_rx);
    stop.store(true, Ordering::Release);

    let cap_res = cap_handle.join().unwrap_or(Ok(()));
    let _ = eng_handle.join();
    if let Some(worker) = audio_io.worker.take() {
        let _ = worker.join();
    }
    if let Some(mut child) = audio_io.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
    stt.close();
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
        let states: Vec<String> = raw
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<Event>(l).unwrap().state)
            .collect();

        let expected = ["starting", "listening", "processing", "speaking", "closing"];
        let mut idx = 0;
        for s in &states {
            if idx < expected.len() && s == expected[idx] {
                idx += 1;
            }
        }
        assert_eq!(idx, expected.len(), "missing expected states in {states:?}");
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
