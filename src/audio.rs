use crate::config::Config;
use crate::voice::{FRAME_BYTES, FRAME_SAMPLES, Frame, Playback, TurnToken};
use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

pub const OUTPUT_RATE_16K: u32 = 16_000;
pub const OUTPUT_RATE_24K: u32 = 24_000;

/// Returns samples per 20 ms output frame (320 at 16 kHz, 480 at 24 kHz).
pub fn output_frame_samples(sample_rate: u32) -> usize {
    (sample_rate as usize) / 50
}

/// Returns byte length of one mono PCM16LE 20 ms output frame (640 B at 16 kHz, 960 B at 24 kHz).
pub fn output_frame_bytes(sample_rate: u32) -> usize {
    output_frame_samples(sample_rate) * 2
}

/// Linear-interpolation PCM16LE mono resampler for matching output rates (e.g. 16 kHz <-> 24 kHz).
pub fn resample_pcm16le(pcm: &[u8], from_rate: u32, to_rate: u32) -> Vec<u8> {
    if from_rate == to_rate || from_rate == 0 || to_rate == 0 || pcm.len() < 2 {
        return pcm.to_vec();
    }
    let in_samples = pcm.len() / 2;
    let out_samples = ((in_samples as u64) * (to_rate as u64) / (from_rate as u64)) as usize;
    if out_samples == 0 {
        return Vec::new();
    }
    let read_sample = |idx: usize| -> f64 {
        let clamped = idx.min(in_samples - 1);
        i16::from_le_bytes([pcm[2 * clamped], pcm[2 * clamped + 1]]) as f64
    };

    let mut out = Vec::with_capacity(out_samples * 2);
    let ratio = (from_rate as f64) / (to_rate as f64);
    for i in 0..out_samples {
        let pos = (i as f64) * ratio;
        let idx0 = pos.floor() as usize;
        let frac = pos - (idx0 as f64);
        let s0 = read_sample(idx0);
        let s1 = read_sample(idx0 + 1);
        let val = (s0 + (s1 - s0) * frac)
            .round()
            .clamp(i16::MIN as f64, i16::MAX as f64) as i16;
        out.extend_from_slice(&val.to_le_bytes());
    }
    out
}

/// Playback events sent to the rate-aware PCM output worker.
pub enum OutputEvent {
    Pcm {
        turn: TurnToken,
        sample_rate: u32,
        pcm: Vec<u8>,
    },
    EndTurn {
        turn: TurnToken,
    },
    Flush,
}

pub trait Synthesizer: Send + Sync {
    fn synthesize(&self, turn: &TurnToken, text: &str, personal: bool) -> Result<Vec<u8>, String>;

    fn output_sample_rate(&self) -> u32 {
        OUTPUT_RATE_16K
    }
}

pub struct AdapterSynthesizer {
    cfg: Config,
    adapter_path: String,
    output_sample_rate: u32,
}

impl AdapterSynthesizer {
    pub fn new(cfg: Config, adapter_path: String) -> Self {
        let rate = cfg.effective_output_sample_rate();
        Self::new_with_rate(cfg, adapter_path, rate)
    }

    pub fn new_with_rate(cfg: Config, adapter_path: String, output_sample_rate: u32) -> Self {
        Self {
            cfg,
            adapter_path,
            output_sample_rate,
        }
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
            .env("AGENTTALK_OUTPUT_RATE", self.output_sample_rate.to_string())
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

    fn output_sample_rate(&self) -> u32 {
        self.output_sample_rate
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
    pub output_sample_rate: u32,
    pub child: Option<Child>,
    pub worker: Option<thread::JoinHandle<()>>,
}

impl AudioIO {
    pub fn start_adapter(cfg: &Config, adapter_path: &str) -> Result<Self, String> {
        Self::start_adapter_with_rate(cfg, adapter_path, cfg.effective_output_sample_rate())
    }

    pub fn start_adapter_with_rate(
        cfg: &Config,
        adapter_path: &str,
        output_sample_rate: u32,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(&cfg.adapter.python_bin);
        cmd.args(["-B", adapter_path, "audio"])
            .env("AGENTTALK_OUTPUT_RATE", output_sample_rate.to_string())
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
            output_sample_rate,
            child: Some(child),
            worker: None,
        })
    }

    /// Streams synthetic 20 ms utterances (loud tone + 500 ms trailing silence)
    /// through the real `voice::Stream` VAD and consumes `'P'`/`'S'` playback packets.
    pub fn start_mock(stop: Arc<AtomicBool>, count: usize, pause: Duration) -> Self {
        Self::start_mock_with_rate(stop, count, pause, OUTPUT_RATE_16K)
    }

    pub fn start_mock_with_rate(
        stop: Arc<AtomicBool>,
        count: usize,
        pause: Duration,
        output_sample_rate: u32,
    ) -> Self {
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
            output_sample_rate,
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

/// Rate-aware playback writer for 16 kHz or 24 kHz `'P'`/`'S'` framing.
/// Buffers arbitrary-sized incoming PCM chunks into exact 20 ms frames and
/// flushes immediately on `OutputEvent::Flush` or turn cancellation.
pub fn play_pcm_device<W: Write>(
    stop: &AtomicBool,
    mut output: W,
    speaker: Receiver<OutputEvent>,
    output_sample_rate: u32,
) -> io::Result<()> {
    let frame_bytes = output_frame_bytes(output_sample_rate);
    let mut active_turn: Option<TurnToken> = None;
    let mut pending: Vec<u8> = Vec::with_capacity(frame_bytes * 2);
    let mut packet = vec![0u8; 1 + frame_bytes];
    packet[0] = b'P';

    let send_stop =
        |out: &mut W, active: &mut Option<TurnToken>, buf: &mut Vec<u8>| -> io::Result<()> {
            *active = None;
            buf.clear();
            out.write_all(b"S")?;
            out.flush()
        };

    loop {
        if stop.load(Ordering::Acquire) {
            let _ = send_stop(&mut output, &mut active_turn, &mut pending);
            return Ok(());
        }
        if let Some(ref turn) = active_turn
            && turn.is_cancelled()
        {
            send_stop(&mut output, &mut active_turn, &mut pending)?;
        }

        match speaker.recv_timeout(Duration::from_millis(20)) {
            Ok(OutputEvent::Flush) => {
                send_stop(&mut output, &mut active_turn, &mut pending)?;
            }
            Ok(OutputEvent::EndTurn { turn }) => {
                if active_turn.as_ref().is_some_and(|t| t.id() == turn.id())
                    && !turn.is_cancelled()
                    && !pending.is_empty()
                {
                    packet[1..1 + pending.len()].copy_from_slice(&pending);
                    packet[1 + pending.len()..].fill(0);
                    pending.clear();
                    output.write_all(&packet)?;
                    output.flush()?;
                }
            }
            Ok(OutputEvent::Pcm {
                turn,
                sample_rate,
                pcm,
            }) => {
                if let Some(ref current) = active_turn
                    && current.id() != turn.id()
                {
                    send_stop(&mut output, &mut active_turn, &mut pending)?;
                }
                if turn.is_cancelled() {
                    continue;
                }
                active_turn = Some(turn.clone());
                let converted = if sample_rate == output_sample_rate {
                    pcm
                } else {
                    resample_pcm16le(&pcm, sample_rate, output_sample_rate)
                };
                pending.extend_from_slice(&converted);

                let mut offset = 0;
                while pending.len() - offset >= frame_bytes {
                    if stop.load(Ordering::Acquire) || turn.is_cancelled() {
                        send_stop(&mut output, &mut active_turn, &mut pending)?;
                        offset = 0;
                        break;
                    }
                    packet[1..].copy_from_slice(&pending[offset..offset + frame_bytes]);
                    output.write_all(&packet)?;
                    output.flush()?;
                    offset += frame_bytes;
                }
                if offset > 0 {
                    pending.drain(..offset);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return send_stop(&mut output, &mut active_turn, &mut pending);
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

    #[test]
    fn test_play_pcm_device_24khz_framing_and_flush() {
        let stop = AtomicBool::new(false);
        let (tx, rx) = mpsc::channel();
        let turn = TurnToken::new();

        // Send 1.5 frames of 24 kHz PCM (1440 bytes) across two chunks, then flush.
        let mut chunk1 = vec![0u8; 600];
        chunk1[0..2].copy_from_slice(&1234i16.to_le_bytes());
        let chunk2 = vec![0u8; 840];

        tx.send(OutputEvent::Pcm {
            turn: turn.clone(),
            sample_rate: OUTPUT_RATE_24K,
            pcm: chunk1,
        })
        .unwrap();
        tx.send(OutputEvent::Pcm {
            turn: turn.clone(),
            sample_rate: OUTPUT_RATE_24K,
            pcm: chunk2,
        })
        .unwrap();
        tx.send(OutputEvent::Flush).unwrap();
        drop(tx);

        let mut buf = Vec::new();
        play_pcm_device(&stop, &mut buf, rx, OUTPUT_RATE_24K).unwrap();

        // Expect 1 full 24 kHz frame ('P' + 960B = 961B) + Flush ('S') + Disconnect ('S').
        assert_eq!(buf.len(), 961 + 2);
        assert_eq!(buf[0], b'P');
        assert_eq!(i16::from_le_bytes([buf[1], buf[2]]), 1234);
        assert_eq!(buf[961], b'S');
        assert_eq!(buf[962], b'S');
    }

    #[test]
    fn test_resample_16k_to_24k_and_back() {
        // 320 samples at 16 kHz -> 480 samples at 24 kHz.
        let mut pcm16 = Vec::with_capacity(640);
        for _ in 0..320 {
            pcm16.extend_from_slice(&1000i16.to_le_bytes());
        }
        let pcm24 = resample_pcm16le(&pcm16, OUTPUT_RATE_16K, OUTPUT_RATE_24K);
        assert_eq!(pcm24.len(), 960);
        for pair in pcm24.as_chunks::<2>().0 {
            assert_eq!(i16::from_le_bytes(*pair), 1000);
        }

        let back16 = resample_pcm16le(&pcm24, OUTPUT_RATE_24K, OUTPUT_RATE_16K);
        assert_eq!(back16.len(), 640);
        for pair in back16.as_chunks::<2>().0 {
            assert_eq!(i16::from_le_bytes(*pair), 1000);
        }
    }
}
