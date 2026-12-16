# agenttalk-voice

Embeddable terminal voice client for AgentTalk, written in Rust for deterministic
low-jitter audio framing and memory safety. Handles full-duplex audio capture
and playback, local speech-to-text (`faster-whisper`), dual-lane text-to-speech
(local **Piper** enforced for personal/private replies), barge-in interruption,
and gateway session renewal.

The exact same `agenttalk-voice` binary runs interactively in a terminal and
under desktop overlays such as `agenttalk-omarchy` (`--events jsonl`).

## Build

```sh
cargo build --release
```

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

Settings can be provided via `--config <file.json>`, `AGENTTALK_*` environment
variables, or CLI flags (precedence: CLI flags > env vars > config file > defaults):

- **Devices**: `--device`, `--input-device`, `--output-device`, `--threshold`, `--speaker-guard`
- **STT model**: `--whisper-model` (default `large-v3`), `--language` (default `pt`)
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
- Handles `SIGTERM`, `SIGINT`, and `SIGHUP` cleanly: flushes playback, closes the gateway session, emits `{"type":"state","state":"closing"}`, and exits `0`.
- Inherits `PULSE_PROP` for desktop audio ducking.

### Remote Gateway (`agenttalk-voice` <-> `agenttalk-gateway` v1)

- `POST /v1/sessions` — create or resume a channel-isolated session.
- `POST /v1/sessions/{session_id}/turns` — send a transcribed turn; receives `{turn_id, session_id, status, text, sensitivity: "general"|"personal"}`.
- `POST /v1/sessions/{session_id}/interrupt` — notify barge-in (`501` treated as graceful no-op).
- `DELETE /v1/sessions/{session_id}` — close session on exit.
- Session renewal: on `401 Unauthorized`, rotates the bearer token once via `POST /v1/sessions/refresh` (or configured OAuth2 `token_endpoint`) and retries; on `404`, recreates the session once.

## License & Attribution

Licensed under the [MIT License](LICENSE). See [NOTICE](NOTICE) for attribution of
reusable voice engine components ported from TECHO5 Dot / `emily-home`.
