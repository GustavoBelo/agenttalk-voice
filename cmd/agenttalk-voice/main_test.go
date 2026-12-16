package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/GustavoBelo/agenttalk-voice/internal/config"
	"github.com/GustavoBelo/agenttalk-voice/internal/events"
	"github.com/GustavoBelo/agenttalk-voice/internal/gateway"
	"github.com/GustavoBelo/agenttalk-voice/voice"
)

func TestCaptureSuppressesAudioDuringSpeakerReply(t *testing.T) {
	var busy atomic.Bool
	busy.Store(true)
	var pcm bytes.Buffer
	if err := binary.Write(&pcm, binary.LittleEndian, voice.Frame{2000}); err != nil {
		t.Fatal(err)
	}
	mic := make(chan voice.Frame, 1)
	if err := capture(context.Background(), &pcm, mic, &busy); !errors.Is(err, io.EOF) {
		t.Fatal(err)
	}
	if frame := <-mic; frame != (voice.Frame{}) {
		t.Fatal("microphone audio reached the engine during a speaker reply")
	}
}

func TestPlaybackStopsAndDiscardsOldTurn(t *testing.T) {
	session, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	old, interrupt := context.WithCancel(session)
	defer interrupt()
	next, finish := context.WithCancel(session)
	defer finish()
	speaker := make(chan voice.Playback, 3)
	reader, writer := io.Pipe()
	defer reader.Close()
	done := make(chan error, 1)
	go func() { done <- playDevice(session, writer, speaker) }()
	go func() {
		<-session.Done()
		reader.CloseWithError(session.Err())
	}()
	read := func(command byte, sample byte) {
		t.Helper()
		var header [1]byte
		if _, err := io.ReadFull(reader, header[:]); err != nil || header[0] != command {
			t.Fatalf("received command %q, wanted %q: %v", header[0], command, err)
		}
		if command == 'P' {
			var pcm [voice.FrameBytes]byte
			if _, err := io.ReadFull(reader, pcm[:]); err != nil || pcm[0] != sample {
				t.Fatalf("received sample %d, wanted %d: %v", pcm[0], sample, err)
			}
		}
	}
	speaker <- voice.Playback{Turn: old, Audio: voice.Frame{1}}
	read('P', 1)
	interrupt()
	speaker <- voice.Playback{Turn: old, Audio: voice.Frame{2}}
	speaker <- voice.Playback{Turn: next, Audio: voice.Frame{3}}
	read('S', 0)
	read('P', 3)
	close(speaker)
	read('S', 0)
	if err := <-done; err != nil {
		t.Fatal(err)
	}
}

func TestRunSessionMockAndAuthorizedGateway(t *testing.T) {
	// 1. Validate against in-process simulated backend.
	simCfg := config.Default()
	simCfg.Events = "jsonl"
	simCfg.Gateway.Protocol = "mock"
	simCfg.Audio.Backend = "mock"
	simCfg.Audio.MockUtterances = []string{"Olá", "Qual minha agenda?"}
	simCfg.STT.Provider = "mock"
	simCfg.TTS.Provider = "mock"
	simCfg.TTS.PrivateProvider = "mock"

	var simOut bytes.Buffer
	gwSim, err := gateway.NewClient(simCfg.Gateway, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := runSession(context.Background(), simCfg, gwSim, events.New("jsonl", &simOut)); err != nil {
		t.Fatalf("simulated runSession failed: %v", err)
	}
	states := parseJSONLStates(t, simOut.String())
	assertHasStates(t, states, []string{"starting", "listening", "processing", "speaking", "closing"})

	// 2. Validate against authorized HTTP v1 gateway with 401 token renewal.
	var renewed atomic.Int32
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/v1/sessions/refresh":
			renewed.Add(1)
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{
				"access_token":  "valid-token",
				"refresh_token": "rt-2",
				"expires_in":    3600,
			})
		case r.Method == http.MethodPost && r.URL.Path == "/v1/sessions":
			if r.Header.Get("Authorization") != "Bearer valid-token" {
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(map[string]any{"session_id": "s-1", "channel": "voice"})
		case r.Method == http.MethodPost && r.URL.Path == "/v1/sessions/s-1/turns":
			if r.Header.Get("Authorization") != "Bearer valid-token" {
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{
				"turn_id":     "t-1",
				"session_id":  "s-1",
				"status":      "completed",
				"text":        "Sua agenda está livre hoje.",
				"sensitivity": "personal",
			})
		case r.Method == http.MethodDelete && r.URL.Path == "/v1/sessions/s-1":
			w.WriteHeader(http.StatusOK)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	t.Setenv("TEST_E2E_TOKEN", "expired-token")
	t.Setenv("TEST_E2E_REFRESH", "rt-1")

	authCfg := simCfg
	authCfg.Gateway.Protocol = "http"
	authCfg.Gateway.URL = srv.URL
	authCfg.Gateway.AllowInsecureLoopback = true
	authCfg.Gateway.Auth.Mode = "bearer"
	authCfg.Gateway.Auth.TokenEnv = "TEST_E2E_TOKEN"
	authCfg.Gateway.Auth.RefreshTokenEnv = "TEST_E2E_REFRESH"
	authCfg.Audio.MockUtterances = []string{"Qual minha agenda?"}

	var authOut bytes.Buffer
	gwAuth, err := gateway.NewClient(authCfg.Gateway, nil)
	if err != nil {
		t.Fatal(err)
	}
	if err := runSession(context.Background(), authCfg, gwAuth, events.New("jsonl", &authOut)); err != nil {
		t.Fatalf("authorized runSession failed: %v", err)
	}
	if renewed.Load() != 1 {
		t.Fatalf("expected 1 token renewal, got %d", renewed.Load())
	}
	authStates := parseJSONLStates(t, authOut.String())
	assertHasStates(t, authStates, []string{"starting", "listening", "processing", "speaking", "closing"})
}

func parseJSONLStates(t *testing.T, raw string) []string {
	t.Helper()
	var states []string
	for _, line := range strings.Split(strings.TrimSpace(raw), "\n") {
		if line == "" {
			continue
		}
		var ev events.Event
		if err := json.Unmarshal([]byte(line), &ev); err != nil {
			t.Fatalf("invalid jsonl line %q: %v", line, err)
		}
		states = append(states, ev.State)
	}
	return states
}

func assertHasStates(t *testing.T, got, want []string) {
	t.Helper()
	idx := 0
	for _, s := range got {
		if idx < len(want) && s == want[idx] {
			idx++
		}
	}
	if idx != len(want) {
		t.Fatalf("expected states subsequence %v in %v", want, got)
	}
}
