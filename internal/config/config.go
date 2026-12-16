package config

import (
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"os"
	"strconv"
	"strings"
)

// Config holds all runtime settings for agenttalk-voice.
// Precedence: CLI flags > environment variables > JSON config file > defaults.
type Config struct {
	Events  string        `json:"events"`
	Gateway GatewayConfig `json:"gateway"`
	Audio   AudioConfig   `json:"audio"`
	STT     STTConfig     `json:"stt"`
	TTS     TTSConfig     `json:"tts"`
	Adapter AdapterConfig `json:"adapter"`
	History HistoryConfig `json:"history"`
}

type GatewayConfig struct {
	URL                   string     `json:"url"`
	Protocol              string     `json:"protocol"` // "http", "mcp", "mock"
	SessionsPath          string     `json:"sessions_path"`
	RefreshPath           string     `json:"refresh_path"`
	ToolName              string     `json:"tool_name"`
	Channel               string     `json:"channel"`
	SessionID             string     `json:"session_id"`
	Resume                bool       `json:"resume"`
	TimeoutMS             int        `json:"timeout_ms"`
	AllowInsecureLoopback bool       `json:"allow_insecure_loopback"`
	Auth                  AuthConfig `json:"auth"`
}

type AuthConfig struct {
	Mode            string `json:"mode"` // "none", "bearer", "oauth"
	TokenEnv        string `json:"token_env"`
	RefreshTokenEnv string `json:"refresh_token_env"`
	TokenEndpoint   string `json:"token_endpoint"`
	AuthorizeURL    string `json:"authorize_url"`
	ClientID        string `json:"client_id"`
	KeyringService  string `json:"keyring_service"`
	Remember        bool   `json:"remember"`
}

type AudioConfig struct {
	Backend        string   `json:"backend"` // "adapter", "mock"
	Device         string   `json:"device"`
	InputDevice    string   `json:"input_device"`
	OutputDevice   string   `json:"output_device"`
	Threshold      uint16   `json:"threshold"`
	SpeakerGuard   bool     `json:"speaker_guard"`
	EchoDecayMS    int      `json:"echo_decay_ms"`
	MockUtterances []string `json:"mock_utterances,omitempty"`
}

type STTConfig struct {
	Provider    string `json:"provider"` // "faster-whisper", "mock"
	Model       string `json:"model"`
	Language    string `json:"language"`
	Device      string `json:"device"`
	ComputeType string `json:"compute_type"`
	CPUThreads  int    `json:"cpu_threads"`
	LocalOnly   bool   `json:"local_only"`
}

type TTSConfig struct {
	Provider          string `json:"provider"` // "edge-tts", "piper", "mock"
	Voice             string `json:"voice"`
	PiperModel        string `json:"piper_model"`
	PrivateProvider   string `json:"private_provider"` // "piper" (default) or "mock"
	PrivatePiperModel string `json:"private_piper_model"`
	EdgeTTSBin        string `json:"edge_tts_bin"`
	FFmpegBin         string `json:"ffmpeg_bin"`
}

type AdapterConfig struct {
	PythonBin  string `json:"python_bin"`
	ScriptPath string `json:"script_path"`
}

type HistoryConfig struct {
	MaxTurns int `json:"max_turns"`
	MaxRunes int `json:"max_runes"`
}

// Default returns a safe, generic configuration with no personal endpoints or secrets.
func Default() Config {
	return Config{
		Events: "text",
		Gateway: GatewayConfig{
			Protocol:     "http",
			SessionsPath: "/v1/sessions",
			RefreshPath:  "/v1/sessions/refresh",
			ToolName:     "ask_agent",
			Channel:      "voice",
			TimeoutMS:    40000,
			Auth: AuthConfig{
				Mode:            "none",
				TokenEnv:        "AGENTTALK_TOKEN",
				RefreshTokenEnv: "AGENTTALK_REFRESH_TOKEN",
				KeyringService:  "agenttalk-voice",
			},
		},
		Audio: AudioConfig{
			Backend:     "adapter",
			EchoDecayMS: 550,
		},
		STT: STTConfig{
			Provider:    "faster-whisper",
			Model:       "large-v3",
			Language:    "pt",
			Device:      "cpu",
			ComputeType: "int8",
			CPUThreads:  4,
			LocalOnly:   true,
		},
		TTS: TTSConfig{
			Provider:        "edge-tts",
			Voice:           "pt-BR-FranciscaNeural",
			PrivateProvider: "piper",
			EdgeTTSBin:      "edge-tts",
			FFmpegBin:       "ffmpeg",
		},
		Adapter: AdapterConfig{
			PythonBin: "python3",
		},
		History: HistoryConfig{
			MaxTurns: 1,
			MaxRunes: 1000,
		},
	}
}

// Load reads an optional JSON config file and applies AGENTTALK_* environment overrides.
func Load(path string) (Config, error) {
	cfg := Default()
	if path == "" {
		path = os.Getenv("AGENTTALK_CONFIG")
	}
	if path != "" {
		raw, err := os.ReadFile(path)
		if err != nil {
			return cfg, fmt.Errorf("read config %s: %w", path, err)
		}
		if err := json.Unmarshal(raw, &cfg); err != nil {
			return cfg, fmt.Errorf("parse config %s: %w", path, err)
		}
	}
	cfg.ApplyEnv()
	return cfg, nil
}

// ApplyEnv overlays AGENTTALK_* environment variables onto the configuration.
func (c *Config) ApplyEnv() {
	if v := os.Getenv("AGENTTALK_EVENTS"); v != "" {
		c.Events = v
	}
	if v := os.Getenv("AGENTTALK_GATEWAY_URL"); v != "" {
		c.Gateway.URL = v
	}
	if v := os.Getenv("AGENTTALK_GATEWAY_PROTOCOL"); v != "" {
		c.Gateway.Protocol = v
	}
	if v := os.Getenv("AGENTTALK_GATEWAY_SESSIONS_PATH"); v != "" {
		c.Gateway.SessionsPath = v
	}
	if v := os.Getenv("AGENTTALK_GATEWAY_REFRESH_PATH"); v != "" {
		c.Gateway.RefreshPath = v
	}
	if os.Getenv("AGENTTALK_SESSION_RESUME") == "1" {
		c.Gateway.Resume = true
	}
	if v := os.Getenv("AGENTTALK_GATEWAY_TOOL"); v != "" {
		c.Gateway.ToolName = v
	}
	if v := os.Getenv("AGENTTALK_CHANNEL"); v != "" {
		c.Gateway.Channel = v
	}
	if v := os.Getenv("AGENTTALK_SESSION_ID"); v != "" {
		c.Gateway.SessionID = v
	}
	if v := os.Getenv("AGENTTALK_AUTH_MODE"); v != "" {
		c.Gateway.Auth.Mode = v
	}
	if v := os.Getenv("AGENTTALK_TOKEN_ENDPOINT"); v != "" {
		c.Gateway.Auth.TokenEndpoint = v
	}
	if v := os.Getenv("AGENTTALK_AUTHORIZE_URL"); v != "" {
		c.Gateway.Auth.AuthorizeURL = v
	}
	if v := os.Getenv("AGENTTALK_CLIENT_ID"); v != "" {
		c.Gateway.Auth.ClientID = v
	}
	if os.Getenv("AGENTTALK_ALLOW_INSECURE_LOOPBACK") == "1" {
		c.Gateway.AllowInsecureLoopback = true
	}
	if os.Getenv("AGENTTALK_REMEMBER") == "1" {
		c.Gateway.Auth.Remember = true
	}

	if v := os.Getenv("AGENTTALK_AUDIO_BACKEND"); v != "" {
		c.Audio.Backend = v
	}
	if v := os.Getenv("AGENTTALK_AUDIO_DEVICE"); v != "" {
		c.Audio.Device = v
	}
	if v := os.Getenv("AGENTTALK_INPUT_DEVICE"); v != "" {
		c.Audio.InputDevice = v
	}
	if v := os.Getenv("AGENTTALK_OUTPUT_DEVICE"); v != "" {
		c.Audio.OutputDevice = v
	}
	if v := os.Getenv("AGENTTALK_THRESHOLD"); v != "" {
		if parsed, err := strconv.ParseUint(v, 10, 16); err == nil {
			c.Audio.Threshold = uint16(parsed)
		}
	}
	if os.Getenv("AGENTTALK_SPEAKER_GUARD") == "1" {
		c.Audio.SpeakerGuard = true
	}

	if v := os.Getenv("AGENTTALK_STT_PROVIDER"); v != "" {
		c.STT.Provider = v
	}
	if v := os.Getenv("AGENTTALK_WHISPER_MODEL"); v != "" {
		c.STT.Model = v
	}
	if v := os.Getenv("AGENTTALK_STT_LANGUAGE"); v != "" {
		c.STT.Language = v
	}

	if v := os.Getenv("AGENTTALK_TTS_PROVIDER"); v != "" {
		c.TTS.Provider = v
	}
	if v := os.Getenv("AGENTTALK_TTS_VOICE"); v != "" {
		c.TTS.Voice = v
	}
	if v := os.Getenv("AGENTTALK_PIPER_MODEL"); v != "" {
		c.TTS.PiperModel = v
	}
	if v := os.Getenv("AGENTTALK_PRIVATE_TTS_MODEL"); v != "" {
		c.TTS.PrivatePiperModel = v
	}
	if v := os.Getenv("AGENTTALK_EDGE_TTS_BIN"); v != "" {
		c.TTS.EdgeTTSBin = v
	}
	if v := os.Getenv("AGENTTALK_FFMPEG_BIN"); v != "" {
		c.TTS.FFmpegBin = v
	}
	if v := os.Getenv("AGENTTALK_PYTHON"); v != "" {
		c.Adapter.PythonBin = v
	}
	if v := os.Getenv("AGENTTALK_ADAPTER"); v != "" {
		c.Adapter.ScriptPath = v
	}
}

// Validate checks security and contract invariants before starting a session.
func (c Config) Validate() error {
	switch c.Events {
	case "text", "jsonl":
	default:
		return fmt.Errorf("unsupported events mode %q (want text or jsonl)", c.Events)
	}

	switch c.Gateway.Protocol {
	case "http", "mcp":
		if err := validateEndpointURL(c.Gateway.URL, c.Gateway.AllowInsecureLoopback); err != nil {
			return fmt.Errorf("gateway.url: %w", err)
		}
	case "mock":
	default:
		return fmt.Errorf("unsupported gateway.protocol %q (want http, mcp, or mock)", c.Gateway.Protocol)
	}

	switch c.Gateway.Auth.Mode {
	case "none", "bearer", "oauth":
	default:
		return fmt.Errorf("unsupported gateway.auth.mode %q (want none, bearer, or oauth)", c.Gateway.Auth.Mode)
	}

	if c.Gateway.Auth.TokenEndpoint != "" {
		if err := validateEndpointURL(c.Gateway.Auth.TokenEndpoint, c.Gateway.AllowInsecureLoopback); err != nil {
			return fmt.Errorf("gateway.auth.token_endpoint: %w", err)
		}
	}
	if c.Gateway.Auth.AuthorizeURL != "" {
		if err := validateHTTPSOnly(c.Gateway.Auth.AuthorizeURL); err != nil {
			return fmt.Errorf("gateway.auth.authorize_url: %w", err)
		}
	}

	switch c.Audio.Backend {
	case "adapter", "mock":
	default:
		return fmt.Errorf("unsupported audio.backend %q (want adapter or mock)", c.Audio.Backend)
	}

	switch c.STT.Provider {
	case "faster-whisper", "mock":
	default:
		return fmt.Errorf("unsupported stt.provider %q (want faster-whisper or mock)", c.STT.Provider)
	}

	switch c.TTS.Provider {
	case "edge-tts", "piper", "mock":
	default:
		return fmt.Errorf("unsupported tts.provider %q (want edge-tts, piper, or mock)", c.TTS.Provider)
	}

	// Enforce local-only synthesis for personal/private content.
	switch c.TTS.PrivateProvider {
	case "", "piper", "mock":
	default:
		return fmt.Errorf("tts.private_provider %q is not allowed: personal content must stay on local piper (or mock in tests)", c.TTS.PrivateProvider)
	}

	return nil
}

func validateEndpointURL(raw string, allowInsecureLoopback bool) error {
	if strings.TrimSpace(raw) == "" {
		return errors.New("must be configured")
	}
	u, err := url.Parse(raw)
	if err != nil {
		return err
	}
	if u.Hostname() == "" || u.User != nil || u.RawQuery != "" || u.Fragment != "" {
		return errors.New("must be a clean URL without embedded credentials, query, or fragment")
	}
	if u.Scheme == "https" {
		return nil
	}
	if u.Scheme == "http" && allowInsecureLoopback && isLoopbackHost(u.Hostname()) {
		return nil
	}
	return errors.New("must use https (or http on loopback only when allow_insecure_loopback is enabled)")
}

func validateHTTPSOnly(raw string) error {
	u, err := url.Parse(raw)
	if err != nil {
		return err
	}
	if u.Scheme != "https" || u.Hostname() == "" || u.User != nil {
		return errors.New("must be an https URL without embedded credentials")
	}
	return nil
}

func isLoopbackHost(host string) bool {
	h := strings.ToLower(strings.TrimSpace(host))
	return h == "127.0.0.1" || h == "localhost" || h == "::1"
}
