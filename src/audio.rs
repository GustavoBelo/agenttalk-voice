use crate::config::Config;
use crate::voice::{FRAME_BYTES, FRAME_SAMPLES, Frame, Playback, TurnToken};
use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

pub trait Synthesizer: Send + Sync {
    fn synthesize(&self, turn: &TurnToken, text: &str, personal: bool) -> Result<Vec<u8>, String>;
}

pub struct AdapterSynthesizer {
    cfg: Config,
    adapter_path: String,
}

impl AdapterSynthesizer {
    pub fn new(cfg: Config, adapter_path: String) -> Self {
        Self { cfg, adapter_path }
    }
}

impl Synthesizer for AdapterSynthesizer {
    fn synthesize(&self, turn: &TurnToken, text: &str, personal: bool) -> Result<Vec<u8>, String> {
        if turn.is_cancelled() {
            return Err("turn cancelled".into());
        }
        let sensitivity = if personal { "personal" } else { "general" };
        if personal {
            if !self.cfg.tts.private_provider.is_empty() && self.cfg.tts.private_provider != "piper"
            {
                return Err(format!(
                    "refusing to synthesize personal content with provider {:?}",
                    self.cfg.tts.private_provider
                ));
            }
            if self.cfg.tts.private_piper_model.is_empty() && self.cfg.tts.piper_model.is_empty() {
                return Err(
                    "local Piper model (tts.private_piper_model) is required for personal content"
                        .into(),
                );
            }
        }

        let mut child = Command::new(&self.cfg.adapter.python_bin)
            .args(["-B", &self.adapter_path, "synthesize"])
            .env("AGENTTALK_TTS_SENSITIVITY", sensitivity)
            .env("AGENTTALK_TTS_PROVIDER", &self.cfg.tts.provider)
            .env("AGENTTALK_TTS_VOICE", &self.cfg.tts.voice)
            .env("AGENTTALK_PIPER_MODEL", &self.cfg.tts.piper_model)
            .env(
                "AGENTTALK_PRIVATE_TTS_MODEL",
                &self.cfg.tts.private_piper_model,
            )
            .env("AGENTTALK_EDGE_TTS_BIN", &self.cfg.tts.edge_tts_bin)
            .env("AGENTTALK_FFMPEG_BIN", &self.cfg.tts.ffmpeg_bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("spawn synthesizer: {e}"))?;

        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(text.as_bytes())
                .map_err(|e| format!("synthesizer write: {e}"))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| format!("synthesizer wait: {e}"))?;
        if !output.status.success() {
            return Err(format!("synthesizer exited with {}", output.status));
        }
        Ok(output.stdout)
    }
}

pub struct MockSynthesizer {
    pub private_calls: AtomicUsize,
    pub public_calls: AtomicUsize,
}

impl MockSynthesizer {
    pub fn new() -> Self {
        Self {
            private_calls: AtomicUsize::new(0),
            public_calls: AtomicUsize::new(0),
        }
    }
}

impl Default for MockSynthesizer {
    fn default() -> Self {
        Self::new()
    }
}

impl Synthesizer for MockSynthesizer {
    fn synthesize(&self, turn: &TurnToken, text: &str, personal: bool) -> Result<Vec<u8>, String> {
        if turn.is_cancelled() {
            return Err("turn cancelled".into());
        }
        if personal {
            self.private_calls.fetch_add(1, Ordering::Relaxed);
        } else {
            self.public_calls.fetch_add(1, Ordering::Relaxed);
        }
        if text.is_empty() {
            return Ok(Vec::new());
        }
        let sample: i16 = if personal { 700 } else { 400 };
        let bytes = sample.to_le_bytes();
        let mut pcm = vec![0u8; 3 * FRAME_BYTES];
        for chunk in pcm.as_chunks_mut::<2>().0 {
            *chunk = bytes;
        }
        Ok(pcm)
    }
}

pub struct AudioIO {
    pub input: Box<dyn Read + Send>,
    pub output: Box<dyn Write + Send>,
    pub child: Option<Child>,
    pub worker: Option<thread::JoinHandle<()>>,
}

impl AudioIO {
    pub fn start_adapter(cfg: &Config, adapter_path: &str) -> Result<Self, String> {
        let mut cmd = Command::new(&cfg.adapter.python_bin);
        cmd.args(["-B", adapter_path, "audio"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if !cfg.audio.device.is_empty() {
            cmd.env("AGENTTALK_AUDIO_DEVICE", &cfg.audio.device);
        }
        if !cfg.audio.input_device.is_empty() {
            cmd.env("AGENTTALK_INPUT_DEVICE", &cfg.audio.input_device);
        }
        if !cfg.audio.output_device.is_empty() {
            cmd.env("AGENTTALK_OUTPUT_DEVICE", &cfg.audio.output_device);
        }
        if cfg.audio.speaker_guard {
            cmd.env("AGENTTALK_SPEAKER_GUARD", "1");
        }
        if cfg.audio.echo_decay_ms > 0 {
            cmd.env(
                "AGENTTALK_ECHO_DECAY_MS",
                cfg.audio.echo_decay_ms.to_string(),
            );
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("spawn audio adapter: {e}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "missing audio adapter stdout".to_string())?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "missing audio adapter stdin".to_string())?;

        Ok(Self {
            input: Box::new(stdout),
            output: Box::new(stdin),
            child: Some(child),
            worker: None,
        })
    }

    /// Streams synthetic 20 ms utterances (loud tone + 500 ms trailing silence)
    /// through the real `voice::Stream` VAD and consumes `'P'`/`'S'` playback packets.
    pub fn start_mock(stop: Arc<AtomicBool>, count: usize, pause: Duration) -> Self {
        let count = if count == 0 { 2 } else { count };
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(64);
        let worker = thread::spawn(move || {
            let mut tone = vec![0u8; FRAME_BYTES];
            let sample = 1500i16.to_le_bytes();
            for chunk in tone.as_chunks_mut::<2>().0 {
                *chunk = sample;
            }
            let silence = vec![0u8; FRAME_BYTES];

            for _ in 0..count {
                if stop.load(Ordering::Acquire) {
                    return;
                }
                thread::sleep(pause);
                for _ in 0..5 {
                    if stop.load(Ordering::Acquire) || tx.send(tone.clone()).is_err() {
                        return;
                    }
                }
                for _ in 0..26 {
                    if stop.load(Ordering::Acquire) || tx.send(silence.clone()).is_err() {
                        return;
                    }
                }
                thread::sleep(pause);
            }
        });

        Self {
            input: Box::new(ChannelReader {
                rx,
                buf: Vec::new(),
                pos: 0,
            }),
            output: Box::new(io::sink()),
            child: None,
            worker: Some(worker),
        }
    }
}

struct ChannelReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChannelReader {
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

/// Reads mono PCM16LE 20 ms frames from `input` and forwards them to `mic`,
/// suppressing audio to silence when `busy` is set (open-speaker guard).
pub fn capture<R: Read>(
    stop: &AtomicBool,
    mut input: R,
    mic: Sender<Frame>,
    busy: &AtomicBool,
) -> io::Result<()> {
    let mut raw = [0u8; FRAME_BYTES];
    loop {
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        match input.read_exact(&mut raw) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let frame = if busy.load(Ordering::Acquire) {
            [0i16; FRAME_SAMPLES]
        } else {
            let mut f = [0i16; FRAME_SAMPLES];
            for (dst, src) in f.iter_mut().zip(raw.as_chunks::<2>().0) {
                *dst = i16::from_le_bytes(*src);
            }
            f
        };
        if mic.send(frame).is_err() {
            return Ok(());
        }
    }
}

/// Writes `'P'` (play frame) and `'S'` (stop & flush) commands to the audio
/// output stream, immediately flushing on barge-in or turn change.
pub fn play_device<W: Write>(
    stop: &AtomicBool,
    mut output: W,
    speaker: Receiver<Playback>,
) -> io::Result<()> {
    let mut active_turn: Option<TurnToken> = None;
    let mut packet = [0u8; 1 + FRAME_BYTES];

    let send_stop = |out: &mut W, active: &mut Option<TurnToken>| -> io::Result<()> {
        *active = None;
        out.write_all(b"S")?;
        out.flush()
    };

    loop {
        if stop.load(Ordering::Acquire) {
            let _ = send_stop(&mut output, &mut active_turn);
            return Ok(());
        }
        if let Some(ref turn) = active_turn
            && turn.is_cancelled()
        {
            send_stop(&mut output, &mut active_turn)?;
        }

        match speaker.recv_timeout(Duration::from_millis(20)) {
            Ok(next) => {
                if let Some(ref current) = active_turn
                    && current.id() != next.turn.id()
                {
                    send_stop(&mut output, &mut active_turn)?;
                }
                if next.turn.is_cancelled() {
                    continue;
                }
                active_turn = Some(next.turn);
                packet[0] = b'P';
                for (i, sample) in next.audio.iter().enumerate() {
                    let b = sample.to_le_bytes();
                    packet[1 + 2 * i] = b[0];
                    packet[1 + 2 * i + 1] = b[1];
                }
                output.write_all(&packet)?;
                output.flush()?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return send_stop(&mut output, &mut active_turn);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_capture_suppresses_audio_during_speaker_reply() {
        let stop = AtomicBool::new(false);
        let busy = AtomicBool::new(true);
        let mut raw = [0u8; FRAME_BYTES];
        raw[0..2].copy_from_slice(&2000i16.to_le_bytes());
        let (tx, rx) = mpsc::channel();
        capture(&stop, Cursor::new(raw), tx, &busy).unwrap();
        let frame = rx.recv().unwrap();
        assert_eq!(frame, [0i16; FRAME_SAMPLES]);
    }

    #[test]
    fn test_playback_stops_and_discards_old_turn() {
        let stop = AtomicBool::new(false);
        let old = TurnToken::new();
        let next = TurnToken::new();
        let (tx, rx) = mpsc::channel();

        let mut f1 = [0i16; FRAME_SAMPLES];
        f1[0] = 1;
        let mut f2 = [0i16; FRAME_SAMPLES];
        f2[0] = 2;
        let mut f3 = [0i16; FRAME_SAMPLES];
        f3[0] = 3;

        tx.send(Playback {
            turn: old.clone(),
            audio: f1,
        })
        .unwrap();
        old.cancel();
        tx.send(Playback {
            turn: old,
            audio: f2,
        })
        .unwrap();
        tx.send(Playback {
            turn: next,
            audio: f3,
        })
        .unwrap();
        drop(tx);

        let mut buf = Vec::new();
        play_device(&stop, &mut buf, rx).unwrap();

        // First two frames were cancelled before consumption; only f3 ('P' + 640B) + final 'S' remain.
        assert_eq!(buf[0], b'P');
        assert_eq!(i16::from_le_bytes([buf[1], buf[2]]), 3);
        assert_eq!(*buf.last().unwrap(), b'S');
    }
}
