//! Mono 16 kHz PCM segmentation and full-duplex turn loop with barge-in
//! interruption for hands-free voice clients.
//!
//! Ported from the shared voice engine in TECHO5 Dot / emily-home (MIT License).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::thread;
use std::time::Duration;

/// Mono PCM sample rate expected by the voice engine.
pub const SAMPLE_RATE: u32 = 16_000;
/// 20 ms of audio at 16 kHz.
pub const FRAME_SAMPLES: usize = 320;
/// Byte length of one mono PCM16LE frame.
pub const FRAME_BYTES: usize = FRAME_SAMPLES * 2;
/// Default minimum RMS amplitude in signed PCM units.
pub const DEFAULT_THRESHOLD: u16 = 600;

/// 20 ms of mono PCM16LE audio at 16 kHz.
pub type Frame = [i16; FRAME_SAMPLES];

/// Cancellation token scoped to a single spoken turn.
#[derive(Clone, Debug)]
pub struct TurnToken {
    cancelled: Arc<AtomicBool>,
}

impl TurnToken {
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// Stable identity for detecting turn transitions during playback.
    pub fn id(&self) -> usize {
        Arc::as_ptr(&self.cancelled) as usize
    }
}

impl Default for TurnToken {
    fn default() -> Self {
        Self::new()
    }
}

/// Segments continuous 20 ms frames into bounded utterances with barge-in.
/// Call `push` and `reset` serially on one authorized session.
pub struct Stream {
    pub threshold: u16,
    frames: Vec<Frame>,
    loud: usize,
    quiet: usize,
    active_turn: Option<TurnToken>,
}

impl Stream {
    pub fn new(threshold: u16) -> Self {
        Self {
            threshold,
            frames: Vec::new(),
            loud: 0,
            quiet: 0,
            active_turn: None,
        }
    }

    /// Feeds one 20 ms frame and returns a complete utterance with its turn
    /// cancellation token once 500 ms of trailing silence (or the 30 s cap)
    /// is reached. Speaking for 60 ms (3 active frames) cancels the previous
    /// turn so playback stops and flushes immediately (barge-in).
    pub fn push(&mut self, frame: Frame) -> Option<(Vec<Frame>, TurnToken)> {
        let power: i64 = frame.iter().map(|&v| (v as i64) * (v as i64)).sum();
        let level = if self.threshold == 0 {
            DEFAULT_THRESHOLD
        } else {
            self.threshold
        };
        let active = power >= (level as i64) * (level as i64) * (FRAME_SAMPLES as i64);

        if self.loud < 3 {
            if !active {
                self.loud = 0;
                self.frames.clear();
                return None;
            }
            self.loud += 1;
            if self.loud == 3
                && let Some(prev) = self.active_turn.take()
            {
                prev.cancel();
            }
        }

        self.frames.push(frame);
        if active {
            self.quiet = 0;
        } else {
            self.quiet += 1;
        }

        // End on 500 ms of silence; bound capture to 30 s even with sustained noise.
        if self.quiet < 25 && self.frames.len() < 1500 {
            return None;
        }

        let keep = self.frames.len().saturating_sub(self.quiet);
        let mut out = std::mem::take(&mut self.frames);
        out.truncate(keep);
        self.loud = 0;
        self.quiet = 0;

        let turn = TurnToken::new();
        self.active_turn = Some(turn.clone());
        Some((out, turn))
    }

    /// Cancels any active turn and clears buffered capture state.
    pub fn reset(&mut self) {
        if let Some(prev) = self.active_turn.take() {
            prev.cancel();
        }
        self.frames.clear();
        self.loud = 0;
        self.quiet = 0;
    }
}

/// Pairs one playback audio frame with its turn cancellation token.
pub struct Playback {
    pub turn: TurnToken,
    pub audio: Frame,
}

/// Consumes one voice session until capture closes or `stop` is signalled.
pub fn run<F>(
    stop: Arc<AtomicBool>,
    threshold: u16,
    mic: Receiver<Frame>,
    reply: Arc<F>,
    speaker: SyncSender<Playback>,
) where
    F: Fn(TurnToken, Vec<Frame>, &dyn Fn(Frame) -> Result<(), ()>) + Send + Sync + 'static,
{
    let mut stream = Stream::new(threshold);
    let mut workers = Vec::new();

    while !stop.load(Ordering::Acquire) {
        let frame = match mic.recv_timeout(Duration::from_millis(50)) {
            Ok(f) => f,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        let Some((audio, turn)) = stream.push(frame) else {
            continue;
        };

        let reply_fn = Arc::clone(&reply);
        let speaker_tx = speaker.clone();
        let stop_flag = Arc::clone(&stop);
        workers.push(thread::spawn(move || {
            let turn_for_play = turn.clone();
            let play = |frame: Frame| -> Result<(), ()> {
                if turn_for_play.is_cancelled() || stop_flag.load(Ordering::Acquire) {
                    return Err(());
                }
                let mut packet = Playback {
                    turn: turn_for_play.clone(),
                    audio: frame,
                };
                loop {
                    if turn_for_play.is_cancelled() || stop_flag.load(Ordering::Acquire) {
                        return Err(());
                    }
                    match speaker_tx.try_send(packet) {
                        Ok(()) => return Ok(()),
                        Err(TrySendError::Full(returned)) => {
                            packet = returned;
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(TrySendError::Disconnected(_)) => return Err(()),
                    }
                }
            };
            reply_fn(turn, audio, &play);
        }));
    }

    stream.reset();
    for handle in workers {
        let _ = handle.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn test_interrupt_and_reset() {
        let mut s = Stream::new(0);
        let tone: Frame = [i16::MIN; FRAME_SAMPLES];
        let silence: Frame = [0; FRAME_SAMPLES];

        for i in 0..35 {
            let f = if i < 10 { tone } else { silence };
            let res = s.push(f);
            if i < 34 {
                assert!(res.is_none(), "premature turn at frame {i}");
                continue;
            }
            let (audio, turn) = res.expect("expected utterance");
            assert_eq!(audio.len(), 10, "lost onset or retained silence");
            assert_eq!(audio[0], tone);

            s.push(tone);
            s.push(silence);
            s.push(tone);
            s.push(tone);
            assert!(!turn.is_cancelled(), "short noise cancelled playback");

            s.push(tone);
            assert!(turn.is_cancelled(), "playback still active after barge-in");

            s.reset();
            for _ in 0..25 {
                assert!(s.push(silence).is_none(), "audio survived reset");
            }
        }
    }

    #[test]
    fn test_bounded_capture() {
        let mut s = Stream::new(1);
        let mut f: Frame = [0; FRAME_SAMPLES];
        f[0] = 100;
        for _ in 0..1499 {
            assert!(s.push(f).is_none());
        }
        let (data, turn) = s.push(f).expect("expected bounded capture");
        assert_eq!(data.len(), 1500);
        s.reset();
        assert!(turn.is_cancelled());
        assert_eq!(s.threshold, 1);
    }

    #[test]
    fn test_duplex() {
        let stop = Arc::new(AtomicBool::new(false));
        let (mic_tx, mic_rx) = mpsc::channel();
        let (spk_tx, spk_rx) = mpsc::sync_channel(8);

        let reply = Arc::new(
            |turn: TurnToken, audio: Vec<Frame>, play: &dyn Fn(Frame) -> Result<(), ()>| {
                let _ = play(audio[0]);
                while !turn.is_cancelled() {
                    thread::sleep(Duration::from_millis(2));
                }
                assert!(play(audio[0]).is_err(), "late playback accepted");
            },
        );

        let stop_bg = Arc::clone(&stop);
        let engine = thread::spawn(move || run(stop_bg, 0, mic_rx, reply, spk_tx));

        let mut previous: Option<TurnToken> = None;
        for amplitude in [900i16, 1200i16] {
            let tone: Frame = [amplitude; FRAME_SAMPLES];
            let silence: Frame = [0; FRAME_SAMPLES];
            for _ in 0..3 {
                mic_tx.send(tone).unwrap();
            }
            for _ in 0..25 {
                mic_tx.send(silence).unwrap();
            }
            let p = spk_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("stalled playback");
            assert_eq!(p.audio, tone);
            assert!(!p.turn.is_cancelled());
            if let Some(prev) = previous {
                assert!(prev.is_cancelled(), "previous turn was not cancelled");
            }
            previous = Some(p.turn);
        }

        drop(mic_tx);
        engine.join().unwrap();
        assert!(
            previous.unwrap().is_cancelled(),
            "playback survived shutdown"
        );
    }
}
