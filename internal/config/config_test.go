package config

import (
	"os"
	"path/filepath"
	"testing"
)

func TestValidateRejectsCloudPrivateTTS(t *testing.T) {
	cfg := Default()
	cfg.Gateway.Protocol = "mock"
	cfg.TTS.PrivateProvider = "edge-tts"
	if err := cfg.Validate(); err == nil {
		t.Fatal("expected cloud private_provider to be rejected")
	}
}

func TestValidateEndpointSecurity(t *testing.T) {
	cfg := Default()
	cfg.Gateway.URL = "http://example.com"
	cfg.Gateway.AllowInsecureLoopback = true
	if err := cfg.Validate(); err == nil {
		t.Fatal("expected non-loopback http URL to be rejected")
	}

	cfg.Gateway.URL = "http://127.0.0.1:8787"
	if err := cfg.Validate(); err != nil {
		t.Fatalf("expected loopback http URL to be allowed when opted in: %v", err)
	}

	cfg.Gateway.AllowInsecureLoopback = false
	if err := cfg.Validate(); err == nil {
		t.Fatal("expected loopback http URL to be rejected without opt-in")
	}

	cfg.Gateway.URL = "https://gateway.example.com"
	if err := cfg.Validate(); err != nil {
		t.Fatalf("expected https URL to pass: %v", err)
	}
}

func TestLoadFileAndEnvPrecedence(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "config.json")
	content := `{
		"events": "jsonl",
		"gateway": {"url": "https://gateway.example.com", "protocol": "http"},
		"tts": {"voice": "pt-BR-AntonioNeural", "private_piper_model": "/models/local.onnx"}
	}`
	if err := os.WriteFile(path, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("AGENTTALK_TTS_VOICE", "pt-BR-FranciscaNeural")

	cfg, err := Load(path)
	if err != nil {
		t.Fatal(err)
	}
	if cfg.Events != "jsonl" {
		t.Fatalf("got events %q, want jsonl", cfg.Events)
	}
	if cfg.TTS.Voice != "pt-BR-FranciscaNeural" {
		t.Fatalf("env override failed: got %q", cfg.TTS.Voice)
	}
	if cfg.TTS.PrivatePiperModel != "/models/local.onnx" {
		t.Fatalf("got private_piper_model %q", cfg.TTS.PrivatePiperModel)
	}
}
