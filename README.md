# agenttalk-voice

Full-duplex Rust voice client for [AgentTalk](https://github.com/GustavoBelo/agenttalk-gateway),
built for low-jitter audio framing and memory safety. Connects to
`agenttalk-gateway` over a 24 kHz live WebSocket (Gemini Live / GPT-Live) and
falls back cleanly to a local STT + TTS cascade with distributed Whisper routing
(`auto`, `this-device`, `omarchy`, `mac`), local **Piper** privacy for personal
replies, and instant barge-in interruption.

The exact same `agenttalk-voice` binary runs interactively in a terminal and
under desktop overlays such as [agenttalk-omarchy](https://github.com/GustavoBelo/agenttalk-omarchy) (`--events jsonl`),
accepting live `stdin` control commands (`set_engine`, `set_stt_location`)
without restarting the session.

## AgentTalk Ecosystem

- [agenttalk-gateway](https://github.com/GustavoBelo/agenttalk-gateway): authenticated multi-engine voice/text gateway with Vertex/AI Studio/Codex spend and quota guards.
- **agenttalk-voice** (this repo): full-duplex Rust audio client, live WS runtime, distributed `SttRouter`, and local Piper privacy lane.
- [agenttalk-omarchy](https://github.com/GustavoBelo/agenttalk-omarchy): Wayland/Hyprland floating orb overlay for Omarchy.

## Prerequisites

Before installing `agenttalk-voice`, make sure you have:

1. **Rust toolchain (1.85+ / Edition 2024)** with `cargo` to compile the binary.
2. **Python 3.10+** with `venv` support for `adapter/device.py` (audio capture/playback, local Whisper STT, and Piper/Edge TTS).
3. **System audio and media dependencies**:
   - **PortAudio** (`portaudio` on Arch/Omarchy, `libportaudio2` on Debian/Ubuntu) — required by Python `sounddevice` for full-duplex microphone input and speaker output.
   - **FFmpeg** (`ffmpeg`) — required by `adapter/device.py` to transcode Piper WAV and Edge TTS audio to mono 16 kHz / 24 kHz PCM16LE.
   - **Optional:** `libsecret` (`secret-tool`) if you enable `gateway.auth.remember: true` to persist tokens in the system keyring.
4. **A running [agenttalk-gateway](https://github.com/GustavoBelo/agenttalk-gateway) instance**:
   - Reachable over **HTTPS** (recommended), or over local loopback (`http://127.0.0.1:<port>`) with `"allow_insecure_loopback": true`, or Tailscale CGNAT (`http://100.x.y.z:<port>`) with `"allow_insecure_tailnet": true`.
   - A valid bearer token for the voice channel (plus an optional refresh token if token rotation is enabled on your gateway).
5. **Optional local Piper voice model** (`.onnx` + `.onnx.json` sidecar):
   - Required if you use `tts.provider: "piper"` or whenever the gateway returns a reply marked `sensitivity: "personal"` while running in `local-cascade` mode (personal replies are never sent to cloud TTS).

## Step-by-Step Installation

### 1. Clone, build, and install the binary

```sh
git clone https://github.com/GustavoBelo/agenttalk-voice.git
cd agenttalk-voice

# Preview the XDG installation without modifying any files
./scripts/install.sh --dry-run

# Build the release binary and install to XDG directories
./scripts/install.sh
```

`install.sh` builds the release binary, installs `agenttalk-voice` and
`adapter/device.py` under `${XDG_DATA_HOME:-$HOME/.local/share}/agenttalk-voice/`,
and symlinks `${XDG_BIN_HOME:-$HOME/.local/bin}/agenttalk-voice` so you (and
overlays such as `agenttalk-omarchy`) can run `agenttalk-voice` directly from
`$PATH`.

If `~/.local/bin` is not yet in your `PATH`, add `export PATH="$HOME/.local/bin:$PATH"` to your shell profile and verify:

```sh
agenttalk-voice --version
```

To build without installing, run `cargo build --release`. To cleanly uninstall
later (preserving your config and Python venv), run:

```sh
./scripts/uninstall.sh --dry-run
./scripts/uninstall.sh
```

### 2. Create the Python virtual environment for audio & local STT/TTS

Create an isolated virtual environment inside the installed data directory:

```sh
DATA_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/agenttalk-voice"
python3 -m venv "$DATA_DIR/.venv"
"$DATA_DIR/.venv/bin/pip" install --upgrade pip
"$DATA_DIR/.venv/bin/pip" install faster-whisper piper-tts edge-tts sounddevice numpy
```

### 3. Verify audio devices (optional)

Confirm that PortAudio sees your microphone and speakers before your first run:

```sh
"${XDG_DATA_HOME:-$HOME/.local/share}/agenttalk-voice/.venv/bin/python" -c \
  "import sounddevice as sd; print(sd.query_devices())"
```

If you want to pin a specific headset or microphone, note its exact device name
from the output for `audio.input_device` and `audio.output_device` (or pass
`--input-device` / `--output-device`).

## Step-by-Step Configuration

When neither `--config` nor `AGENTTALK_CONFIG` is set, `agenttalk-voice`
automatically loads `${XDG_CONFIG_HOME:-$HOME/.config}/agenttalk/voice.json` if
that file exists. Precedence is **CLI flags > `AGENTTALK_*` env vars > config file > defaults**.

Create the config directory and file:

```sh
mkdir -p "${XDG_CONFIG_HOME:-$HOME/.config}/agenttalk"
```

### Complete configuration example

Save the following to `~/.config/agenttalk/voice.json`, replacing the gateway URL
and `/home/you` paths with your own:

```json
{
  "events": "text",
  "voice": {
    "mode": "auto",
    "engine_preference": "auto",
    "live_ws_path": "/v1/sessions/{session_id}/live",
    "output_sample_rate": 24000
  },
  "gateway": {
    "url": "https://gateway.example.com",
    "protocol": "http",
    "sessions_path": "/v1/sessions",
    "refresh_path": "/v1/sessions/refresh",
    "channel": "voice",
    "timeout_ms": 40000,
    "allow_insecure_loopback": false,
    "allow_insecure_tailnet": false,
    "auth": {
      "mode": "bearer",
      "token_env": "AGENTTALK_TOKEN",
      "refresh_token_env": "AGENTTALK_REFRESH_TOKEN",
      "authorize_url": "https://gateway.example.com/authorize",
      "remember": false
    }
  },
  "audio": {
    "backend": "adapter",
    "device": "",
    "input_device": "",
    "output_device": "",
    "threshold": 600,
    "speaker_guard": false,
    "echo_decay_ms": 550
  },
  "stt": {
    "provider": "faster-whisper",
    "location": "auto",
    "fallback_on_error": true,
    "model": "large-v3",
    "language": "pt",
    "device": "cpu",
    "compute_type": "int8",
    "cpu_threads": 4,
    "local_only": true
  },
  "tts": {
    "provider": "edge-tts",
    "voice": "pt-BR-FranciscaNeural",
    "edge_tts_bin": "/home/you/.local/share/agenttalk-voice/.venv/bin/edge-tts",
    "ffmpeg_bin": "ffmpeg",
    "private_provider": "piper",
    "private_piper_model": "/home/you/.local/share/agenttalk-voice/models/pt_BR-faber-medium.onnx"
  },
  "adapter": {
    "python_bin": "/home/you/.local/share/agenttalk-voice/.venv/bin/python"
  },
  "history": {
    "max_turns": 1,
    "max_runes": 1000
  }
}
```

Key notes for your first setup:

- **Local gateway on `localhost`**: if your `agenttalk-gateway` runs locally over plain HTTP (for example `http://127.0.0.1:8787`), set `"allow_insecure_loopback": true` (or pass `--allow-insecure-loopback`). If it runs over Tailscale CGNAT (`100.64.0.0/10`), set `"allow_insecure_tailnet": true`.
- **Auth modes**: use `"mode": "bearer"` with `AGENTTALK_TOKEN` (standard for `agenttalk-gateway`), `"mode": "oauth"` with `token_endpoint` / `client_id`, or `"mode": "none"` only for unauthenticated local development gateways.
- **Using speakers instead of headphones**: set `"speaker_guard": true` (or `--speaker-guard`) to suppress microphone capture while the assistant is speaking and prevent self-triggering.
- **More example configs**: see [examples/simulated.json](examples/simulated.json) (offline mock), [examples/gateway-authorized.json](examples/gateway-authorized.json) (standard authorized gateway), and [examples/voice-engines.json](examples/voice-engines.json) (live engines + distributed `whisper-http` `SttRouter`).

## Integration with `agenttalk-gateway`

`agenttalk-voice` is designed as the desktop voice client for
[agenttalk-gateway](https://github.com/GustavoBelo/agenttalk-gateway), which
handles authentication, channel isolation, model routing, and spend/quota guards:

1. **Session lifecycle**: on startup, the client opens or resumes a channel-isolated session via `POST /v1/sessions` and closes it cleanly on exit via `DELETE /v1/sessions/{session_id}`. On `401 Unauthorized`, it rotates the bearer token once via `POST /v1/sessions/refresh` (or OAuth2 `token_endpoint`) and retries; on `404`, it recreates the session once.
2. **Live WebSocket with automatic fallback**: with `voice.mode: "auto"` (the default), `agenttalk-voice` first connects to `GET /v1/sessions/{session_id}/live?engine=<pref>&output_rate=<16000|24000>` for full-duplex 16 kHz uplink / 24 kHz downlink audio (Gemini Live or GPT-Live). If the gateway emits `engine.fallback` (for example, spend/quota guard triggered) or the WebSocket disconnects, the client falls back seamlessly to `local-cascade` (`faster-whisper` / `SttRouter` -> `POST /v1/sessions/{session_id}/turns` -> local TTS).
3. **Privacy lane**: when a turn response carries `sensitivity: "personal"` (or `private: true`), `agenttalk-voice` enforces local synthesis through `tts.private_piper_model` and refuses to send the text to cloud TTS.
4. **Barge-in**: speaking while the assistant is talking immediately flushes local playback and notifies the gateway via `POST /v1/sessions/{session_id}/interrupt` (in `local-cascade`) or interrupts the live WebSocket stream.

## Running Your First Real Conversation

### 1. Optional: offline smoke test

Before connecting to the gateway or microphone, verify that the installed binary
runs cleanly using the simulated config:

```sh
agenttalk-voice --config examples/simulated.json --events jsonl
```

### 2. Start `agenttalk-gateway` and export your token

Ensure your `agenttalk-gateway` instance is running and reachable at `gateway.url`, then export the credentials referenced by `gateway.auth.token_env` (and optionally `refresh_token_env`):

```sh
export AGENTTALK_TOKEN="<your-gateway-bearer-token>"
# Optional, if your gateway issues refresh tokens:
export AGENTTALK_REFRESH_TOKEN="<your-gateway-refresh-token>"
```

### 3. Launch `agenttalk-voice`

Since your config lives at `~/.config/agenttalk/voice.json`, simply run:

```sh
agenttalk-voice
```

Or specify a config file and structured JSONL events explicitly (as used by `agenttalk-omarchy`):

```sh
agenttalk-voice --config ~/.config/agenttalk/voice.json --events jsonl
```

### 4. Have your first conversation

1. Wait for the `listening` state (`starting` -> `listening`).
2. Speak naturally into your microphone and pause briefly at the end of your sentence.
3. The client transitions to `processing` (transcribing / waiting on the gateway) and then `speaking` as audio streams back through your speakers or headphones.
4. To interrupt mid-reply (barge-in), simply start speaking while the assistant is talking (with headphones, or tuned `audio.threshold`).
5. Press `Ctrl+C` (or send `SIGTERM`) to end the session cleanly: playback flushes, `DELETE /v1/sessions/{session_id}` closes the gateway session, and the process exits `0`.

### Quick troubleshooting

- **Gateway URL rejected (`http://`)**: HTTPS is enforced by default. For a local gateway on `127.0.0.1`/`localhost`, set `"allow_insecure_loopback": true` or pass `--allow-insecure-loopback`.
- **No audio or wrong microphone**: run the `sounddevice.query_devices()` check above and pass `--input-device "<name>" --output-device "<name>"` (or set them in `voice.json`).
- **Voice never triggers or triggers on background noise**: adjust `audio.threshold` (default `600` in examples; lower for quieter mics, higher in noisy rooms).
- **`edge-tts` not found**: set `tts.edge_tts_bin` to the full path inside your venv (`~/.local/share/agenttalk-voice/.venv/bin/edge-tts`).
- **Personal reply fails with missing Piper model**: configure `tts.private_piper_model` with a local `.onnx` Piper model path.

## Configuration Reference

When `--adapter` / `AGENTTALK_ADAPTER` is not set, `adapter/device.py` is
resolved in order from:

1. Relative to the running `agenttalk-voice` executable (including installed
   `../share/agenttalk-voice/adapter/device.py` and repo `target/*/`)
2. `${XDG_DATA_HOME:-$HOME/.local/share}/agenttalk-voice/adapter/device.py`
3. `./adapter/device.py`

Key CLI options (run `agenttalk-voice --help` for the full list):

- **Voice engines & live WS**: `--voice-mode` (`auto` | `live` | `local-cascade`), `--engine` (`auto` | `gemini-live` | `gpt-live-subscription` | `local-cascade`), `--output-rate` (`16000` | `24000`)
- **Devices**: `--device`, `--input-device`, `--output-device`, `--threshold`, `--speaker-guard`
- **STT & routing**: `--stt-provider` (`faster-whisper` | `router` | `mock`), `--stt-location` (`auto` | `this-device` | `omarchy` | `mac`), `--stt-prompt`, `--whisper-model` (default `large-v3`), `--language` (default `pt`)
- **TTS & local Piper privacy**:
  - `--tts-provider` (`edge-tts` | `piper` | `mock`), `--tts-voice` (default `pt-BR-FranciscaNeural`)
  - `--piper-model` (optional local Piper `.onnx` for general replies)
  - `--private-piper-model` (required local Piper `.onnx` for personal/private replies)
  - Replies marked `sensitivity: "personal"` (or `private: true`) are strictly restricted to local Piper and never sent to cloud TTS.
- **Gateway**: `--gateway-url`, `--gateway-protocol` (`http` | `mcp` | `mock`), `--auth-mode` (`none` | `bearer` | `oauth`), `--channel`, `--allow-insecure-loopback`, `--allow-insecure-tailnet`

## Contracts

### Local CLI (`agenttalk-omarchy` <-> `agenttalk-voice`)

- Launched as `agenttalk-voice --events jsonl` (human-readable `text` by default).
- Emits canonical JSONL state events on `stdout`:
  `starting`, `listening`, `processing`, `speaking`, `authorize` (with HTTPS `url`), `error` (with `message`), `closing`.
- Emits backward-compatible `{"type":"meta", ...}` events with active `engine`, Gemini credit fields, `fallback_reason`, and STT routing (`stt_location`, `stt_worker`, `stt_latency_ms`).
- Accepts optional JSONL control commands on `stdin`:
  `{"type":"cmd","action":"set_stt_location","value":"auto|this-device|omarchy|mac"}` and
  `{"type":"cmd","action":"set_engine","value":"auto|gemini-live|gpt-live-subscription|local-cascade"}`.
- Handles `SIGTERM`, `SIGINT`, and `SIGHUP` cleanly: flushes playback, closes the gateway session, emits `{"type":"state","state":"closing"}`, and exits `0`.
- Inherits `PULSE_PROP` for desktop audio ducking.

### Remote Gateway (`agenttalk-voice` <-> `agenttalk-gateway` v1)

- `POST /v1/sessions`: create or resume a channel-isolated session.
- `GET /v1/sessions/{session_id}/live?engine=<pref>&output_rate=<16000|24000>`: full-duplex WebSocket streaming 16 kHz PCM16LE uplink and 24 kHz/16 kHz PCM16LE downlink with automatic fallback to `local-cascade` on `engine.fallback` or disconnect.
- `POST /v1/sessions/{session_id}/turns`: send a transcribed turn; receives `{turn_id, session_id, status, text, sensitivity: "general"|"personal"}`.
- `POST /v1/sessions/{session_id}/interrupt`: notify barge-in (`501` treated as graceful no-op).
- `DELETE /v1/sessions/{session_id}`: close session on exit.
- Session renewal: on `401 Unauthorized`, rotates the bearer token once via `POST /v1/sessions/refresh` (or configured OAuth2 `token_endpoint`) and retries; on `404`, recreates the session once.

## License & Attribution

Licensed under the [MIT License](LICENSE). See [NOTICE](NOTICE) for attribution of
reusable voice engine components ported from TECHO5 Dot / `emily-home`.
