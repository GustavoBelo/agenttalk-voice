package gateway

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"sync/atomic"
	"testing"

	"github.com/GustavoBelo/agenttalk-voice/internal/config"
)

func TestHTTPClientV1SessionTurnInterruptAndRenewal(t *testing.T) {
	var refreshCalls atomic.Int32
	var interruptCalls atomic.Int32
	var closeCalls atomic.Int32

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/v1/sessions/refresh":
			refreshCalls.Add(1)
			var body map[string]string
			if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
				w.WriteHeader(http.StatusBadRequest)
				return
			}
			if body["refresh_token"] != "rt-initial" {
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{
				"access_token":  "fresh-token",
				"refresh_token": "rt-rotated",
				"expires_in":    3600,
			})
		case r.Method == http.MethodPost && r.URL.Path == "/v1/sessions":
			if r.Header.Get("Authorization") != "Bearer fresh-token" {
				w.WriteHeader(http.StatusUnauthorized)
				_ = json.NewEncoder(w).Encode(map[string]any{
					"error": map[string]any{"code": "unauthorized", "message": "expired token"},
				})
				return
			}
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusCreated)
			_ = json.NewEncoder(w).Encode(map[string]any{
				"session_id":         "sess-42",
				"channel":            "voice",
				"agent":              "hermes",
				"status":             "active",
				"supports_interrupt": true,
			})
		case r.Method == http.MethodPost && r.URL.Path == "/v1/sessions/sess-42/turns":
			if r.Header.Get("Authorization") != "Bearer fresh-token" {
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{
				"turn_id":     "turn-1",
				"session_id":  "sess-42",
				"status":      "completed",
				"text":        "Você tem duas reuniões amanhã.",
				"sensitivity": "personal",
				"interrupted": false,
				"duration_ms": 120,
			})
		case r.Method == http.MethodPost && r.URL.Path == "/v1/sessions/sess-42/interrupt":
			interruptCalls.Add(1)
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{
				"session_id":  "sess-42",
				"turn_id":     "turn-1",
				"interrupted": true,
				"supported":   true,
				"status":      "interrupted",
			})
		case r.Method == http.MethodDelete && r.URL.Path == "/v1/sessions/sess-42":
			closeCalls.Add(1)
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{
				"session_id": "sess-42",
				"status":     "closed",
			})
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer srv.Close()

	t.Setenv("TEST_AT_TOKEN", "expired-token")
	t.Setenv("TEST_AT_REFRESH", "rt-initial")

	cfg := config.Default().Gateway
	cfg.URL = srv.URL
	cfg.AllowInsecureLoopback = true
	cfg.Auth.Mode = "bearer"
	cfg.Auth.TokenEnv = "TEST_AT_TOKEN"
	cfg.Auth.RefreshTokenEnv = "TEST_AT_REFRESH"

	client, err := NewHTTPClient(cfg, nil)
	if err != nil {
		t.Fatal(err)
	}
	resp, err := client.SendTurn(context.Background(), TurnRequest{Text: "Qual minha agenda?"})
	if err != nil {
		t.Fatalf("SendTurn failed: %v", err)
	}
	if refreshCalls.Load() != 1 {
		t.Fatalf("expected 1 refresh call, got %d", refreshCalls.Load())
	}
	if !resp.IsPersonal() {
		t.Fatal("expected personal sensitivity to be preserved")
	}
	if resp.SessionID != "sess-42" || resp.TurnID != "turn-1" {
		t.Fatalf("unexpected response metadata: %+v", resp)
	}
	if err := client.Interrupt(context.Background(), resp.TurnID, "barge_in"); err != nil {
		t.Fatalf("Interrupt failed: %v", err)
	}
	if err := client.CloseSession(context.Background()); err != nil {
		t.Fatalf("CloseSession failed: %v", err)
	}
	if interruptCalls.Load() != 1 || closeCalls.Load() != 1 {
		t.Fatalf("expected 1 interrupt and 1 close, got %d and %d", interruptCalls.Load(), closeCalls.Load())
	}
}

func TestHTTPClientHandles403PermissionDenied(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/v1/sessions":
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(map[string]any{"session_id": "sess-1", "channel": "voice"})
		case "/v1/sessions/sess-1/turns":
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusForbidden)
			_ = json.NewEncoder(w).Encode(map[string]any{
				"error": map[string]any{
					"code":           "permission_denied",
					"message":        "Personal tools require personal:read scope.",
					"required_scope": "personal:read",
				},
			})
		}
	}))
	defer srv.Close()

	t.Setenv("TEST_AT_LIMITED", "limited-token")
	cfg := config.Default().Gateway
	cfg.URL = srv.URL
	cfg.AllowInsecureLoopback = true
	cfg.Auth.Mode = "bearer"
	cfg.Auth.TokenEnv = "TEST_AT_LIMITED"

	client, err := NewHTTPClient(cfg, nil)
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.SendTurn(context.Background(), TurnRequest{Text: "Minha agenda", Intent: "personal_read"})
	var apiErr *APIError
	if !errors.As(err, &apiErr) {
		t.Fatalf("expected *APIError, got %v", err)
	}
	if apiErr.Code != "permission_denied" || apiErr.RequiredScope != "personal:read" {
		t.Fatalf("unexpected APIError: %+v", apiErr)
	}
}

func TestHTTPClientReturnsAuthErrorWithoutRefreshToken(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusUnauthorized)
	}))
	defer srv.Close()

	t.Setenv("TEST_AT_TOKEN_ONLY", "bad-token")

	cfg := config.Default().Gateway
	cfg.URL = srv.URL
	cfg.AllowInsecureLoopback = true
	cfg.Auth.Mode = "bearer"
	cfg.Auth.TokenEnv = "TEST_AT_TOKEN_ONLY"
	cfg.Auth.RefreshTokenEnv = "TEST_AT_EMPTY_REFRESH"
	cfg.Auth.AuthorizeURL = "https://gateway.example.com/authorize"

	client, err := NewHTTPClient(cfg, nil)
	if err != nil {
		t.Fatal(err)
	}
	_, err = client.SendTurn(context.Background(), TurnRequest{Text: "Oi"})
	var authErr *AuthError
	if !errors.As(err, &authErr) {
		t.Fatalf("expected *AuthError, got %v", err)
	}
	if authErr.AuthorizeURL != "https://gateway.example.com/authorize" {
		t.Fatalf("unexpected authorize url: %q", authErr.AuthorizeURL)
	}
}

func TestMCPClientCompatibleTurn(t *testing.T) {
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer mcp-token" {
			w.WriteHeader(http.StatusUnauthorized)
			return
		}
		w.Header().Set("Content-Type", "application/json")
		w.Header().Set("Mcp-Session-Id", "mcp-sess-1")
		w.Header().Set("X-AgentTalk-Sensitivity", "personal")
		_ = json.NewEncoder(w).Encode(map[string]any{
			"jsonrpc": "2.0",
			"id":      1,
			"result": map[string]any{
				"content": []map[string]any{
					{"type": "text", "text": "Resumo privado via MCP."},
				},
			},
		})
	}))
	defer srv.Close()

	t.Setenv("TEST_MCP_TOKEN", "mcp-token")

	cfg := config.Default().Gateway
	cfg.URL = srv.URL
	cfg.Protocol = "mcp"
	cfg.AllowInsecureLoopback = true
	cfg.Auth.Mode = "bearer"
	cfg.Auth.TokenEnv = "TEST_MCP_TOKEN"

	client, err := NewHTTPClient(cfg, nil)
	if err != nil {
		t.Fatal(err)
	}
	resp, err := client.SendTurn(context.Background(), TurnRequest{Text: "Minhas tarefas"})
	if err != nil {
		t.Fatalf("MCP SendTurn failed: %v", err)
	}
	if !resp.IsPersonal() || resp.SessionID != "mcp-sess-1" {
		t.Fatalf("unexpected MCP response: %+v", resp)
	}
}
