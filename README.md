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

## Build & Local Installation

```sh
# Build only
cargo build --release

# Preview or run reversible XDG installation
./scripts/install.sh --dry-run
./scripts/install.sh

# Preview or run clean uninstallation (preserves user config and optional venv)
./scripts/uninstall.sh --dry-run
./scripts/uninstall.sh
```

`install.sh` builds the release binary, installs `agenttalk-voice` and
`adapter/device.py` under `${XDG_DATA_HOME:-$HOME/.local/share}/agenttalk-voice/`,
and symlinks `${XDG_BIN_HOME:-$HOME/.local/bin}/agenttalk-voice` so overlays
such as `agenttalk-omarchy` can run `agenttalk-voice --events jsonl` directly
from `$PATH`.

### Optional Python venv for local STT/TTS & audio adapter

For real audio capture, `faster-whisper`, local `piper` (required for personal
replies), and `edge-tts`, create an isolated virtual environment inside the
installed data directory:

```sh
python3 -m venv "${XDG_DATA_HOME:-$HOME/.local/share}/agenttalk-voice/.venv"
"${XDG_DATA_HOME:-$HOME/.local/share}/agenttalk-voice/.venv/bin/pip" install \
  faster-whisper piper-tts edge-tts sounddevice numpy
```

Then point `adapter.python_bin` in your XDG config (`voice.json`) to that venv's
Python binary (or set `AGENTTALK_PYTHON` / `--python`).

## Quick validation (same binary, config-only switch)

```sh
# 1. Offline simulated backend
./target/release/agenttalk-voice --config examples/simulated.json --events jsonl

# 2. Authorized agenttalk-gateway
export AGENTTALK_TOKEN="<bearer-token>"
export AGENTTALK_REFRESH_TOKEN="<refresh-token>"
./target/release/agenttalk-voice --config examples/gateway-authorized.json --events jsonl
```

## Configuration

Settings can be provided via `--config <file.json>`, `AGENTTALK_CONFIG`,
`AGENTTALK_*` environment variables, or CLI flags (precedence:
**CLI flags > env vars > config file > defaults**).

When neither `--config` nor `AGENTTALK_CONFIG` is set, `agenttalk-voice`
automatically loads `${XDG_CONFIG_HOME:-$HOME/.config}/agenttalk/voice.json` if
that file exists.

When `--adapter` / `AGENTTALK_ADAPTER` is not set, `adapter/device.py` is
resolved in order from:

1. Relative to the running `agenttalk-voice` executable (including installed
   `../share/agenttalk-voice/adapter/device.py` and repo `target/*/`)
2. `${XDG_DATA_HOME:-$HOME/.local/share}/agenttalk-voice/adapter/device.py`
3. `./adapter/device.py`

Key options:

- **Voice engines & live WS**: `--voice-mode` (`auto` | `live` | `local-cascade`), `--engine` (`auto` | `gemini-live` | `gpt-live-subscription` | `local-cascade`), `--output-rate` (`16000` | `24000`)
- **Devices**: `--device`, `--input-device`, `--output-device`, `--threshold`, `--speaker-guard`
- **STT & routing**: `--stt-provider` (`faster-whisper` | `router` | `mock`), `--stt-location` (`auto` | `this-device` | `omarchy` | `mac`), `--stt-prompt`, `--whisper-model` (default `large-v3`), `--language` (default `pt`)
- **TTS & local Piper privacy**:
  - `--tts-provider` (`edge-tts` | `piper` | `mock`), `--tts-voice` (default `pt-BR-FranciscaNeural`)
  - `--piper-model` (optional local Piper `.onnx` for general replies)
  - `--private-piper-model` (required local Piper `.onnx` for personal/private replies)
  - Replies marked `sensitivity: "personal"` (or `private: true`) are strictly restricted to local Piper and never sent to cloud TTS.
- **Gateway**: `--gateway-url`, `--gateway-protocol` (`http` | `mcp` | `mock`), `--auth-mode` (`none` | `bearer` | `oauth`), `--channel`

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
