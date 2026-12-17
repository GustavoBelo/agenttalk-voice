"""Desktop audio, local Whisper STT, and Piper/Edge TTS adapter for agenttalk-voice.

Adapted from the desktop voice adapter in TECHO5 Dot / emily-home (MIT License).

Modes:
  audio       Full-duplex 16 kHz capture (stdout) and 16/24 kHz playback (stdin).
  transcribe  Persistent faster-whisper worker (uint32le len + PCM16LE -> JSON line).
  synthesize  Text on stdin -> 16/24 kHz mono PCM16LE on stdout. Personal/private replies
              are strictly restricted to local Piper TTS and never sent to cloud TTS.
"""

from __future__ import annotations

from collections import deque
from contextlib import closing
from io import BytesIO
import json
import os
from queue import Empty, Full, Queue
import select
import shutil
import subprocess
import sys
from threading import Event, Thread
import time
import wave

RATE = 16_000
SAMPLES = 320
FRAME_BYTES = SAMPLES * 2
SUPPORTED_OUTPUT_RATES = (16_000, 24_000)


def parse_output_rate(raw: str | None) -> int:
    if raw is None or not raw.strip():
        return RATE
    try:
        rate = int(raw.strip())
    except ValueError as error:
        raise ValueError(f"Invalid AGENTTALK_OUTPUT_RATE: {raw!r}") from error
    if rate not in SUPPORTED_OUTPUT_RATES:
        raise ValueError(
            f"Unsupported AGENTTALK_OUTPUT_RATE {rate} (want 16000 or 24000)"
        )
    return rate


def output_frame_geometry(output_rate: int) -> tuple[int, int]:
    """Return (samples_per_20ms, bytes_per_20ms) for a validated output rate."""
    if output_rate not in SUPPORTED_OUTPUT_RATES:
        raise ValueError(f"Unsupported output sample rate: {output_rate}")
    samples = output_rate // 50
    return samples, samples * 2


def _resolve_device(sd, name: str | None, direction: str):
    if not name:
        return None
    devices = sd.query_devices()
    return next(
        (
            i
            for i, device in enumerate(devices)
            if device["name"] == name and device[f"max_{direction}_channels"]
        ),
        None,
    )


def audio() -> None:
    import sounddevice as sd

    shared_name = os.getenv("AGENTTALK_AUDIO_DEVICE") or None
    in_name = os.getenv("AGENTTALK_INPUT_DEVICE") or shared_name
    out_name = os.getenv("AGENTTALK_OUTPUT_DEVICE") or shared_name

    default_in, default_out = sd.default.device
    in_dev = _resolve_device(sd, in_name, "input") if in_name else default_in
    out_dev = _resolve_device(sd, out_name, "output") if out_name else default_out
    if in_name and in_dev is None:
        sys.exit(f"Input audio device not found: {in_name}")
    if out_name and out_dev is None:
        sys.exit(f"Output audio device not found: {out_name}")

    output_rate = parse_output_rate(os.getenv("AGENTTALK_OUTPUT_RATE"))
    out_samples, out_frame_bytes = output_frame_geometry(output_rate)

    capture_failed = Event()
    closing_capture = Event()
    captured: Queue[bytes] = Queue(maxsize=8)
    pending: deque[bytes] = deque()
    in_silence = bytes(FRAME_BYTES)
    out_silence = bytes(out_frame_bytes)
    latency = 0.06 if (in_name == "pulse" or out_name == "pulse") else "low"
    guard_playback = os.getenv("AGENTTALK_SPEAKER_GUARD") == "1"
    echo_decay_sec = max(0.0, int(os.getenv("AGENTTALK_ECHO_DECAY_MS", "550")) / 1000.0)
    listen_after = 0.0

    def record(input_frames, _frames, _time, status):
        suppress = status.input_overflow or (
            guard_playback and (pending or time.monotonic() < listen_after)
        )
        try:
            captured.put_nowait(in_silence if suppress else bytes(input_frames))
        except Full:
            pass

    def render(output, _frames, _time, _status):
        nonlocal listen_after
        if not pending:
            output[:] = out_silence
            return
        if guard_playback:
            listen_after = time.monotonic() + echo_decay_sec
        output[:] = pending.popleft()

    with sd.RawInputStream(
        device=in_dev,
        samplerate=RATE,
        channels=1,
        dtype="int16",
        blocksize=SAMPLES,
        latency=latency,
        callback=record,
    ) as mic:
        speaker = sd.RawOutputStream(
            device=out_dev,
            samplerate=output_rate,
            channels=1,
            dtype="int16",
            blocksize=out_samples,
            latency=latency,
            callback=render,
        )
        with closing(speaker):
            def capture():
                try:
                    while not closing_capture.is_set():
                        try:
                            chunk = captured.get(timeout=0.1)
                        except Empty:
                            continue
                        sys.stdout.buffer.write(chunk)
                        sys.stdout.buffer.flush()
                except OSError:
                    capture_failed.set()

            worker = Thread(target=capture, daemon=True)
            worker.start()
            commands = sys.stdin.buffer.raw
            try:
                while not capture_failed.is_set():
                    if not select.select([commands], [], [], 0.2)[0]:
                        if not mic.active:
                            raise OSError("Audio input device disconnected")
                        continue
                    command = commands.read(1)
                    if not command:
                        return
                    if command == b"S":
                        if speaker.active:
                            speaker.abort()
                        pending.clear()
                        continue
                    if command != b"P":
                        raise ValueError("Unknown audio command")
                    frame = read_frame(commands, out_frame_bytes)
                    # Cap at 60 s (3000 frames) and drop oldest if overrun instead of crashing the adapter.
                    if len(pending) >= 3000:
                        pending.popleft()
                    pending.append(frame)
                    if not speaker.active:
                        speaker.start()
                raise OSError("Microphone capture ended")
            finally:
                closing_capture.set()
                worker.join(timeout=1)


def read_frame(source, frame_bytes: int = FRAME_BYTES) -> bytes:
    frame = bytearray()
    while len(frame) < frame_bytes:
        chunk = source.read(frame_bytes - len(frame))
        if not chunk:
            raise EOFError("Incomplete playback frame")
        frame.extend(chunk)
    return bytes(frame)


def transcribe() -> None:
    import numpy as np
    from faster_whisper import WhisperModel

    model_name = os.getenv("AGENTTALK_WHISPER_MODEL", "large-v3")
    language = os.getenv("AGENTTALK_STT_LANGUAGE", "pt") or None
    device = os.getenv("AGENTTALK_STT_DEVICE", "cpu")
    compute_type = os.getenv("AGENTTALK_STT_COMPUTE_TYPE", "int8")
    cpu_threads = int(os.getenv("AGENTTALK_STT_THREADS", "4"))
    local_only = os.getenv("AGENTTALK_STT_LOCAL_ONLY", "1") == "1"

    model = WhisperModel(
        model_name,
        device=device,
        compute_type=compute_type,
        cpu_threads=cpu_threads,
        local_files_only=local_only,
    )
    while header := sys.stdin.buffer.read(4):
        size = int.from_bytes(header, "little")
        if len(header) != 4 or size == 0 or size > 30 * RATE * 2 or size % 2:
            raise ValueError("Invalid utterance size")
        pcm = sys.stdin.buffer.read(size)
        if len(pcm) != size:
            raise EOFError("Incomplete utterance")
        samples = np.frombuffer(pcm, dtype="<i2").astype(np.float32) / 32768
        segments, _ = model.transcribe(
            samples,
            language=language,
            beam_size=1,
            condition_on_previous_text=False,
        )
        print(json.dumps(" ".join(part.text for part in segments).strip()), flush=True)


def _synthesize_piper(text: str, model_path: str) -> bytes:
    try:
        from piper_tts import PiperVoice

        output = BytesIO()
        with wave.open(output, "wb") as wav:
            PiperVoice.load(model_path).synthesize_wav(text, wav)
        return output.getvalue()
    except ImportError:
        piper_bin = shutil.which(os.getenv("AGENTTALK_PIPER_BIN", "piper"))
        if not piper_bin:
            raise RuntimeError("Neither piper_tts nor the piper CLI is installed")
        return subprocess.run(
            [piper_bin, "--model", model_path, "--output_file", "-"],
            input=text.encode("utf-8"),
            capture_output=True,
            timeout=20,
            check=True,
        ).stdout


def synthesize() -> None:
    text = sys.stdin.read().strip()
    if not text:
        return

    sensitivity = os.getenv("AGENTTALK_TTS_SENSITIVITY", "general").strip().lower()
    provider = os.getenv("AGENTTALK_TTS_PROVIDER", "edge-tts").strip().lower()
    ffmpeg_bin = os.getenv("AGENTTALK_FFMPEG_BIN", "ffmpeg")
    output_rate = parse_output_rate(os.getenv("AGENTTALK_OUTPUT_RATE"))

    if sensitivity in ("personal", "private"):
        model = os.getenv("AGENTTALK_PRIVATE_TTS_MODEL") or os.getenv("AGENTTALK_PIPER_MODEL")
        if not model:
            # Never send personal/private text to a cloud TTS provider.
            raise RuntimeError(
                "Local Piper model (AGENTTALK_PRIVATE_TTS_MODEL) is required for personal content"
            )
        media = _synthesize_piper(text, model)
    elif provider == "piper":
        model = os.getenv("AGENTTALK_PIPER_MODEL") or os.getenv("AGENTTALK_PRIVATE_TTS_MODEL")
        if not model:
            raise RuntimeError("Local Piper model (AGENTTALK_PIPER_MODEL) is not configured")
        media = _synthesize_piper(text, model)
    else:
        edge_bin = os.getenv("AGENTTALK_EDGE_TTS_BIN", "edge-tts")
        voice_name = os.getenv("AGENTTALK_TTS_VOICE", "pt-BR-FranciscaNeural")
        media = subprocess.run(
            [edge_bin, "--voice", voice_name, "--file", "-", "--write-media", "-"],
            input=text.encode("utf-8"),
            capture_output=True,
            timeout=15,
            check=True,
        ).stdout

    if not media:
        raise ValueError("Speech synthesizer returned no audio")

    subprocess.run(
        [
            ffmpeg_bin,
            "-nostdin",
            "-v",
            "error",
            "-i",
            "pipe:0",
            "-f",
            "s16le",
            "-ac",
            "1",
            "-ar",
            str(output_rate),
            "pipe:1",
        ],
        input=media,
        check=True,
        stderr=subprocess.DEVNULL,
    )


def main() -> None:
    if len(sys.argv) < 2:
        sys.exit("Usage: device.py <audio|transcribe|synthesize>")
    mode = sys.argv[1]
    if mode == "audio":
        audio()
    elif mode == "transcribe":
        transcribe()
    elif mode == "synthesize":
        synthesize()
    else:
        sys.exit(f"Unknown adapter mode: {mode}")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
    except Exception as error:
        print(f"agenttalk-voice adapter ({sys.argv[1] if len(sys.argv) > 1 else 'init'}): {error}", file=sys.stderr)
        sys.exit(1)
