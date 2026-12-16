// Package gateway implements the remote HTTP v1 contract with agenttalk-gateway,
// including session lifecycle, turns, barge-in interruption, Bearer/OAuth token
// renewal on 401/expiry, MCP Streamable HTTP compatibility, and an in-process
// mock backend.
package gateway

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"strings"
	"sync"
	"time"

	"github.com/GustavoBelo/agenttalk-voice/internal/config"
)

// SessionInfo describes an active gateway session returned by POST /v1/sessions.
type SessionInfo struct {
	SessionID         string   `json:"session_id"`
	Channel           string   `json:"channel"`
	Agent             string   `json:"agent,omitempty"`
	Status            string   `json:"status,omitempty"`
	Resumed           bool     `json:"resumed,omitempty"`
	SupportsInterrupt bool     `json:"supports_interrupt,omitempty"`
	Scopes            []string `json:"scopes,omitempty"`
}

// TurnRequest is sent to POST /v1/sessions/{session_id}/turns.
type TurnRequest struct {
	SessionID    string `json:"-"`
	Text         string `json:"text"`
	Intent       string `json:"intent,omitempty"` // "auto" | "general" | "personal_read"
	Stream       bool   `json:"stream"`
	ClientTurnID string `json:"client_turn_id,omitempty"`
}

// TurnResponse is returned by POST /v1/sessions/{session_id}/turns.
type TurnResponse struct {
	TurnID      string `json:"turn_id,omitempty"`
	SessionID   string `json:"session_id,omitempty"`
	Status      string `json:"status,omitempty"`
	Text        string `json:"text"`
	Sensitivity string `json:"sensitivity,omitempty"` // "general" | "personal"
	Interrupted bool   `json:"interrupted,omitempty"`
	DurationMS  int64  `json:"duration_ms,omitempty"`
	Private     bool   `json:"private,omitempty"`
}

// IsPersonal reports whether the reply must stay on local Piper TTS.
func (r TurnResponse) IsPersonal() bool {
	if r.Private {
		return true
	}
	switch strings.ToLower(strings.TrimSpace(r.Sensitivity)) {
	case "personal", "private":
		return true
	default:
		return false
	}
}

// APIError is the structured error envelope returned by agenttalk-gateway.
type APIError struct {
	StatusCode    int    `json:"-"`
	Code          string `json:"code"`
	Message       string `json:"message"`
	RequiredScope string `json:"required_scope,omitempty"`
}

func (e *APIError) Error() string {
	if e.RequiredScope != "" {
		return fmt.Sprintf("gateway %s (%d): %s (required scope: %s)", e.Code, e.StatusCode, e.Message, e.RequiredScope)
	}
	if e.Message != "" {
		return fmt.Sprintf("gateway %s (%d): %s", e.Code, e.StatusCode, e.Message)
	}
	return fmt.Sprintf("gateway error (%d)", e.StatusCode)
}

// AuthError indicates that the gateway rejected credentials and session renewal
// could not recover an authorized session.
type AuthError struct {
	Message      string
	AuthorizeURL string
}

func (e *AuthError) Error() string {
	if e.Message != "" {
		return e.Message
	}
	return "gateway authorization required"
}

// Client interacts with an agenttalk-gateway backend (or in-process mock).
type Client interface {
	EnsureSession(ctx context.Context) (SessionInfo, error)
	SendTurn(ctx context.Context, req TurnRequest) (TurnResponse, error)
	Interrupt(ctx context.Context, turnID, reason string) error
	CloseSession(ctx context.Context) error
}

// TokenStore persists rotated session grants (e.g. Secret Service keyring).
type TokenStore interface {
	Load() (Grant, bool, error)
	Save(Grant) error
}

// Grant holds a renewable bearer session.
type Grant struct {
	AccessToken  string    `json:"access_token"`
	RefreshToken string    `json:"refresh_token,omitempty"`
	ExpiresAt    time.Time `json:"expires_at,omitempty"`
	SessionID    string    `json:"session_id,omitempty"`
}

// NewClient constructs a gateway client from configuration.
func NewClient(cfg config.GatewayConfig, store TokenStore) (Client, error) {
	if cfg.Protocol == "mock" {
		return NewMockClient(), nil
	}
	return NewHTTPClient(cfg, store)
}

// HTTPClient communicates with agenttalk-gateway over HTTP v1 JSON or MCP Streamable HTTP.
type HTTPClient struct {
	cfg        config.GatewayConfig
	httpClient *http.Client
	store      TokenStore

	mu                sync.Mutex
	accessToken       string
	refreshToken      string
	expiresAt         time.Time
	sessionID         string
	sessionActive     bool
	supportsInterrupt bool
}

// NewHTTPClient creates an HTTP gateway client without following redirects.
func NewHTTPClient(cfg config.GatewayConfig, store TokenStore) (*HTTPClient, error) {
	timeout := time.Duration(cfg.TimeoutMS) * time.Millisecond
	if timeout <= 0 {
		timeout = 40 * time.Second
	}
	if cfg.SessionsPath == "" {
		cfg.SessionsPath = "/v1/sessions"
	}
	c := &HTTPClient{
		cfg: cfg,
		httpClient: &http.Client{
			Timeout: timeout,
			CheckRedirect: func(*http.Request, []*http.Request) error {
				return http.ErrUseLastResponse
			},
		},
		store:     store,
		sessionID: cfg.SessionID,
	}

	if store != nil {
		if grant, ok, err := store.Load(); err == nil && ok {
			c.accessToken = grant.AccessToken
			c.refreshToken = grant.RefreshToken
			c.expiresAt = grant.ExpiresAt
			if c.sessionID == "" {
				c.sessionID = grant.SessionID
			}
		}
	}
	if cfg.Auth.TokenEnv != "" {
		if token := strings.TrimSpace(os.Getenv(cfg.Auth.TokenEnv)); token != "" {
			c.accessToken = token
		}
	}
	if cfg.Auth.RefreshTokenEnv != "" {
		if rt := strings.TrimSpace(os.Getenv(cfg.Auth.RefreshTokenEnv)); rt != "" {
			c.refreshToken = rt
		}
	}
	return c, nil
}

// EnsureSession creates or resumes a gateway session via POST /v1/sessions.
func (c *HTTPClient) EnsureSession(ctx context.Context) (SessionInfo, error) {
	if c.cfg.Protocol == "mcp" {
		c.mu.Lock()
		sid := c.sessionID
		c.sessionActive = true
		c.mu.Unlock()
		return SessionInfo{SessionID: sid, Channel: c.cfg.Channel, Status: "active"}, nil
	}

	c.mu.Lock()
	if c.sessionActive && c.sessionID != "" {
		info := SessionInfo{
			SessionID:         c.sessionID,
			Channel:           c.cfg.Channel,
			Status:            "active",
			SupportsInterrupt: c.supportsInterrupt,
		}
		c.mu.Unlock()
		return info, nil
	}
	desiredID := c.sessionID
	c.mu.Unlock()

	token, err := c.currentToken(ctx)
	if err != nil {
		return SessionInfo{}, err
	}
	info, status, err := c.createSession(ctx, desiredID, token)
	if err != nil && status == http.StatusUnauthorized && c.cfg.Auth.Mode != "none" {
		renewed, refreshErr := c.renew(ctx, token)
		if refreshErr != nil {
			return SessionInfo{}, refreshErr
		}
		info, status, err = c.createSession(ctx, desiredID, renewed)
		if err != nil && status == http.StatusUnauthorized {
			return SessionInfo{}, &AuthError{
				Message:      "gateway rejected renewed token while creating session",
				AuthorizeURL: c.cfg.Auth.AuthorizeURL,
			}
		}
	}
	if err != nil {
		return SessionInfo{}, err
	}

	c.mu.Lock()
	c.sessionID = info.SessionID
	c.sessionActive = true
	c.supportsInterrupt = info.SupportsInterrupt
	c.mu.Unlock()
	return info, nil
}

// SendTurn dispatches a turn, renewing the token on 401 and recreating the
// session once if the gateway reports 404 not_found.
func (c *HTTPClient) SendTurn(ctx context.Context, req TurnRequest) (TurnResponse, error) {
	if req.Intent == "" {
		req.Intent = "auto"
	}
	if c.cfg.Protocol == "http" {
		info, err := c.EnsureSession(ctx)
		if err != nil {
			return TurnResponse{}, err
		}
		req.SessionID = info.SessionID
	}

	token, err := c.currentToken(ctx)
	if err != nil {
		return TurnResponse{}, err
	}

	resp, status, err := c.doTurn(ctx, req, token)
	if err == nil {
		c.rememberSession(resp.SessionID)
		return resp, nil
	}

	// Token expired/rejected: renew once and retry.
	if status == http.StatusUnauthorized && c.cfg.Auth.Mode != "none" {
		renewed, refreshErr := c.renew(ctx, token)
		if refreshErr != nil {
			return TurnResponse{}, refreshErr
		}
		resp, status, err = c.doTurn(ctx, req, renewed)
		if err == nil {
			c.rememberSession(resp.SessionID)
			return resp, nil
		}
		if status == http.StatusUnauthorized {
			return TurnResponse{}, &AuthError{
				Message:      "gateway rejected renewed session token",
				AuthorizeURL: c.cfg.Auth.AuthorizeURL,
			}
		}
		token = renewed
	}

	// Session disappeared on gateway: re-create session once and retry.
	if status == http.StatusNotFound && c.cfg.Protocol == "http" {
		c.invalidateSession()
		info, sessErr := c.EnsureSession(ctx)
		if sessErr != nil {
			return TurnResponse{}, sessErr
		}
		req.SessionID = info.SessionID
		resp, _, err = c.doTurn(ctx, req, token)
		if err == nil {
			c.rememberSession(resp.SessionID)
			return resp, nil
		}
	}

	return TurnResponse{}, err
}

// Interrupt notifies agenttalk-gateway that the user interrupted an active turn (barge-in).
// A 501 interrupt_not_supported response is treated as a graceful no-op.
func (c *HTTPClient) Interrupt(ctx context.Context, turnID, reason string) error {
	if c.cfg.Protocol != "http" {
		return nil
	}
	c.mu.Lock()
	sid := c.sessionID
	active := c.sessionActive
	c.mu.Unlock()
	if !active || sid == "" {
		return nil
	}

	token, err := c.currentToken(ctx)
	if err != nil {
		return err
	}
	endpoint, err := joinEndpoint(c.cfg.URL, fmt.Sprintf("%s/%s/interrupt", strings.TrimRight(c.cfg.SessionsPath, "/"), url.PathEscape(sid)))
	if err != nil {
		return err
	}
	payload, err := json.Marshal(map[string]string{
		"turn_id": turnID,
		"reason":  reason,
	})
	if err != nil {
		return err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return err
	}
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	if token != "" {
		httpReq.Header.Set("Authorization", "Bearer "+token)
	}

	httpResp, err := c.httpClient.Do(httpReq)
	if err != nil {
		return err
	}
	defer httpResp.Body.Close()
	_, _ = io.Copy(io.Discard, io.LimitReader(httpResp.Body, 16*1024))

	if httpResp.StatusCode == http.StatusNotImplemented || (httpResp.StatusCode >= 200 && httpResp.StatusCode < 300) {
		return nil
	}
	return fmt.Errorf("gateway interrupt returned status %d", httpResp.StatusCode)
}

// CloseSession closes the active gateway session via DELETE /v1/sessions/{session_id}.
func (c *HTTPClient) CloseSession(ctx context.Context) error {
	if c.cfg.Protocol != "http" {
		return nil
	}
	c.mu.Lock()
	sid := c.sessionID
	active := c.sessionActive
	c.sessionActive = false
	c.mu.Unlock()
	if !active || sid == "" {
		return nil
	}

	token, err := c.currentToken(ctx)
	if err != nil {
		return err
	}
	endpoint, err := joinEndpoint(c.cfg.URL, fmt.Sprintf("%s/%s", strings.TrimRight(c.cfg.SessionsPath, "/"), url.PathEscape(sid)))
	if err != nil {
		return err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodDelete, endpoint, nil)
	if err != nil {
		return err
	}
	if token != "" {
		httpReq.Header.Set("Authorization", "Bearer "+token)
	}
	httpResp, err := c.httpClient.Do(httpReq)
	if err != nil {
		return err
	}
	defer httpResp.Body.Close()
	_, _ = io.Copy(io.Discard, io.LimitReader(httpResp.Body, 16*1024))
	return nil
}

func (c *HTTPClient) createSession(ctx context.Context, desiredID, token string) (SessionInfo, int, error) {
	endpoint, err := joinEndpoint(c.cfg.URL, c.cfg.SessionsPath)
	if err != nil {
		return SessionInfo{}, 0, err
	}
	bodyMap := map[string]any{
		"channel": c.cfg.Channel,
	}
	if desiredID != "" {
		bodyMap["session_id"] = desiredID
	}
	if c.cfg.Resume {
		bodyMap["resume"] = true
	}
	payload, err := json.Marshal(bodyMap)
	if err != nil {
		return SessionInfo{}, 0, err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return SessionInfo{}, 0, err
	}
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	if token != "" {
		httpReq.Header.Set("Authorization", "Bearer "+token)
	}
	httpResp, err := c.httpClient.Do(httpReq)
	if err != nil {
		return SessionInfo{}, 0, fmt.Errorf("create session request failed: %w", err)
	}
	defer httpResp.Body.Close()

	raw, err := io.ReadAll(io.LimitReader(httpResp.Body, 64*1024))
	if err != nil {
		return SessionInfo{}, httpResp.StatusCode, err
	}
	if httpResp.StatusCode < 200 || httpResp.StatusCode >= 300 {
		return SessionInfo{}, httpResp.StatusCode, parseAPIError(httpResp.StatusCode, raw, c.cfg.Auth.AuthorizeURL)
	}
	var info SessionInfo
	if err := json.Unmarshal(raw, &info); err != nil {
		return SessionInfo{}, httpResp.StatusCode, fmt.Errorf("parse session response: %w", err)
	}
	if strings.TrimSpace(info.SessionID) == "" {
		return SessionInfo{}, httpResp.StatusCode, errors.New("gateway session response missing session_id")
	}
	return info, httpResp.StatusCode, nil
}

func (c *HTTPClient) currentToken(ctx context.Context) (string, error) {
	if c.cfg.Auth.Mode == "none" {
		return "", nil
	}
	c.mu.Lock()
	token := c.accessToken
	expiresAt := c.expiresAt
	c.mu.Unlock()

	if token != "" && (expiresAt.IsZero() || time.Now().Before(expiresAt)) {
		return token, nil
	}
	return c.renew(ctx, token)
}

func (c *HTTPClient) renew(ctx context.Context, rejectedToken string) (string, error) {
	c.mu.Lock()
	defer c.mu.Unlock()

	// Another goroutine may have already refreshed the token while we waited.
	if c.accessToken != "" && c.accessToken != rejectedToken &&
		(c.expiresAt.IsZero() || time.Now().Before(c.expiresAt)) {
		return c.accessToken, nil
	}

	if c.refreshToken == "" {
		return "", &AuthError{
			Message:      "session expired or unauthorized and no refresh token is available",
			AuthorizeURL: c.cfg.Auth.AuthorizeURL,
		}
	}

	oldRefresh := c.refreshToken
	// Discard the refresh token before sending so an ambiguous network error
	// cannot replay a single-use refresh token on the next attempt.
	c.refreshToken = ""
	if c.store != nil {
		_ = c.store.Save(Grant{
			AccessToken: c.accessToken,
			ExpiresAt:   c.expiresAt,
			SessionID:   c.sessionID,
		})
	}

	refreshURL, err := c.resolveRefreshURL()
	if err != nil {
		return "", err
	}

	var httpReq *http.Request
	if c.cfg.Auth.Mode == "oauth" {
		form := url.Values{
			"grant_type":    {"refresh_token"},
			"refresh_token": {oldRefresh},
		}
		if c.cfg.Auth.ClientID != "" {
			form.Set("client_id", c.cfg.Auth.ClientID)
		}
		httpReq, err = http.NewRequestWithContext(ctx, http.MethodPost, refreshURL, strings.NewReader(form.Encode()))
		if err == nil {
			httpReq.Header.Set("Content-Type", "application/x-www-form-urlencoded")
		}
	} else {
		payload, marshalErr := json.Marshal(map[string]string{
			"refresh_token": oldRefresh,
			"session_id":    c.sessionID,
			"client_id":     c.cfg.Auth.ClientID,
		})
		if marshalErr != nil {
			return "", marshalErr
		}
		httpReq, err = http.NewRequestWithContext(ctx, http.MethodPost, refreshURL, bytes.NewReader(payload))
		if err == nil {
			httpReq.Header.Set("Content-Type", "application/json")
		}
	}
	if err != nil {
		return "", err
	}
	httpReq.Header.Set("Accept", "application/json")

	httpResp, err := c.httpClient.Do(httpReq)
	if err != nil {
		return "", fmt.Errorf("session refresh request failed: %w", err)
	}
	defer httpResp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(httpResp.Body, 64*1024))
	if err != nil {
		return "", fmt.Errorf("read session refresh response: %w", err)
	}
	if httpResp.StatusCode == http.StatusUnauthorized || httpResp.StatusCode == http.StatusBadRequest {
		return "", &AuthError{
			Message:      fmt.Sprintf("session refresh rejected (%d)", httpResp.StatusCode),
			AuthorizeURL: c.cfg.Auth.AuthorizeURL,
		}
	}
	if httpResp.StatusCode < 200 || httpResp.StatusCode >= 300 {
		return "", fmt.Errorf("session refresh failed with status %d", httpResp.StatusCode)
	}

	var renewed struct {
		AccessToken  string `json:"access_token"`
		RefreshToken string `json:"refresh_token"`
		ExpiresIn    int    `json:"expires_in"`
		SessionID    string `json:"session_id"`
	}
	if err := json.Unmarshal(body, &renewed); err != nil {
		return "", fmt.Errorf("parse session refresh response: %w", err)
	}
	if strings.TrimSpace(renewed.AccessToken) == "" {
		return "", errors.New("session refresh response missing access_token")
	}

	c.accessToken = renewed.AccessToken
	c.refreshToken = renewed.RefreshToken
	if renewed.ExpiresIn > 0 {
		c.expiresAt = time.Now().Add(time.Duration(renewed.ExpiresIn) * time.Second)
	} else {
		c.expiresAt = time.Time{}
	}
	if renewed.SessionID != "" {
		c.sessionID = renewed.SessionID
	}
	if c.store != nil {
		_ = c.store.Save(Grant{
			AccessToken:  c.accessToken,
			RefreshToken: c.refreshToken,
			ExpiresAt:    c.expiresAt,
			SessionID:    c.sessionID,
		})
	}
	return c.accessToken, nil
}

func (c *HTTPClient) doTurn(ctx context.Context, req TurnRequest, token string) (TurnResponse, int, error) {
	if c.cfg.Protocol == "mcp" {
		return c.doMCPTurn(ctx, req, token)
	}
	return c.doHTTPTurn(ctx, req, token)
}

func (c *HTTPClient) doHTTPTurn(ctx context.Context, req TurnRequest, token string) (TurnResponse, int, error) {
	turnPath := fmt.Sprintf("%s/%s/turns", strings.TrimRight(c.cfg.SessionsPath, "/"), url.PathEscape(req.SessionID))
	endpoint, err := joinEndpoint(c.cfg.URL, turnPath)
	if err != nil {
		return TurnResponse{}, 0, err
	}
	payload, err := json.Marshal(req)
	if err != nil {
		return TurnResponse{}, 0, err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return TurnResponse{}, 0, err
	}
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	if token != "" {
		httpReq.Header.Set("Authorization", "Bearer "+token)
	}

	httpResp, err := c.httpClient.Do(httpReq)
	if err != nil {
		return TurnResponse{}, 0, fmt.Errorf("gateway request failed: %w", err)
	}
	defer httpResp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(httpResp.Body, 256*1024))
	if err != nil {
		return TurnResponse{}, httpResp.StatusCode, fmt.Errorf("read gateway response: %w", err)
	}
	if httpResp.StatusCode < 200 || httpResp.StatusCode >= 300 {
		return TurnResponse{}, httpResp.StatusCode, parseAPIError(httpResp.StatusCode, body, c.cfg.Auth.AuthorizeURL)
	}

	var parsed TurnResponse
	if err := json.Unmarshal(body, &parsed); err != nil {
		return TurnResponse{}, httpResp.StatusCode, fmt.Errorf("parse gateway response: %w", err)
	}
	if hdr := strings.ToLower(strings.TrimSpace(httpResp.Header.Get("X-AgentTalk-Sensitivity"))); hdr == "personal" || hdr == "private" {
		parsed.Private = true
		parsed.Sensitivity = "personal"
	}
	parsed.Text = strings.TrimSpace(parsed.Text)
	if parsed.Text == "" {
		return TurnResponse{}, httpResp.StatusCode, errors.New("gateway returned an empty reply")
	}
	return parsed, httpResp.StatusCode, nil
}

func (c *HTTPClient) doMCPTurn(ctx context.Context, req TurnRequest, token string) (TurnResponse, int, error) {
	tool := c.cfg.ToolName
	if tool == "" {
		tool = "ask_agent"
	}
	rpcReq := map[string]any{
		"jsonrpc": "2.0",
		"id":      1,
		"method":  "tools/call",
		"params": map[string]any{
			"name": tool,
			"arguments": map[string]any{
				"question":   req.Text,
				"channel":    c.cfg.Channel,
				"session_id": req.SessionID,
			},
		},
	}
	payload, err := json.Marshal(rpcReq)
	if err != nil {
		return TurnResponse{}, 0, err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, c.cfg.URL, bytes.NewReader(payload))
	if err != nil {
		return TurnResponse{}, 0, err
	}
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	if token != "" {
		httpReq.Header.Set("Authorization", "Bearer "+token)
	}
	if req.SessionID != "" {
		httpReq.Header.Set("Mcp-Session-Id", req.SessionID)
	}

	httpResp, err := c.httpClient.Do(httpReq)
	if err != nil {
		return TurnResponse{}, 0, fmt.Errorf("mcp gateway request failed: %w", err)
	}
	defer httpResp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(httpResp.Body, 256*1024))
	if err != nil {
		return TurnResponse{}, httpResp.StatusCode, err
	}
	if httpResp.StatusCode < 200 || httpResp.StatusCode >= 300 {
		return TurnResponse{}, httpResp.StatusCode, parseAPIError(httpResp.StatusCode, body, c.cfg.Auth.AuthorizeURL)
	}

	var rpcResp struct {
		Result struct {
			IsError bool `json:"isError"`
			Content []struct {
				Type string `json:"type"`
				Text string `json:"text"`
			} `json:"content"`
			Meta struct {
				Private     bool   `json:"private"`
				Sensitivity string `json:"sensitivity"`
			} `json:"_meta"`
		} `json:"result"`
		Error *struct {
			Message string `json:"message"`
		} `json:"error"`
	}
	if err := json.Unmarshal(body, &rpcResp); err != nil {
		return TurnResponse{}, httpResp.StatusCode, fmt.Errorf("parse mcp response: %w", err)
	}
	if rpcResp.Error != nil {
		return TurnResponse{}, httpResp.StatusCode, fmt.Errorf("mcp error: %s", rpcResp.Error.Message)
	}
	if rpcResp.Result.IsError {
		return TurnResponse{}, httpResp.StatusCode, errors.New("mcp tool declined the voice request")
	}
	var parts []string
	for _, item := range rpcResp.Result.Content {
		if item.Type == "text" && strings.TrimSpace(item.Text) != "" {
			parts = append(parts, strings.TrimSpace(item.Text))
		}
	}
	reply := strings.Join(parts, "\n")
	if reply == "" {
		return TurnResponse{}, httpResp.StatusCode, errors.New("mcp gateway returned an empty reply")
	}
	out := TurnResponse{
		SessionID:   httpResp.Header.Get("Mcp-Session-Id"),
		Text:        reply,
		Private:     rpcResp.Result.Meta.Private,
		Sensitivity: rpcResp.Result.Meta.Sensitivity,
	}
	if hdr := strings.ToLower(strings.TrimSpace(httpResp.Header.Get("X-AgentTalk-Sensitivity"))); hdr == "personal" || hdr == "private" {
		out.Private = true
		out.Sensitivity = "personal"
	}
	return out, httpResp.StatusCode, nil
}

func (c *HTTPClient) rememberSession(id string) {
	if id == "" {
		return
	}
	c.mu.Lock()
	c.sessionID = id
	c.sessionActive = true
	c.mu.Unlock()
}

func (c *HTTPClient) invalidateSession() {
	c.mu.Lock()
	c.sessionActive = false
	c.sessionID = ""
	c.mu.Unlock()
}

func (c *HTTPClient) resolveRefreshURL() (string, error) {
	if c.cfg.Auth.TokenEndpoint != "" {
		return c.cfg.Auth.TokenEndpoint, nil
	}
	return joinEndpoint(c.cfg.URL, c.cfg.RefreshPath)
}

func parseAPIError(status int, body []byte, authorizeURL string) error {
	var envelope struct {
		Error *APIError `json:"error"`
	}
	if json.Unmarshal(body, &envelope) == nil && envelope.Error != nil {
		envelope.Error.StatusCode = status
		if status == http.StatusUnauthorized {
			return &AuthError{
				Message:      envelope.Error.Message,
				AuthorizeURL: authorizeURL,
			}
		}
		return envelope.Error
	}
	if status == http.StatusUnauthorized {
		return &AuthError{
			Message:      fmt.Sprintf("gateway unauthorized (%d)", status),
			AuthorizeURL: authorizeURL,
		}
	}
	return &APIError{
		StatusCode: status,
		Code:       http.StatusText(status),
		Message:    fmt.Sprintf("gateway returned status %d", status),
	}
}

func joinEndpoint(baseURL, path string) (string, error) {
	if path == "" {
		return baseURL, nil
	}
	base, err := url.Parse(baseURL)
	if err != nil {
		return "", err
	}
	if !strings.HasPrefix(path, "/") {
		path = "/" + path
	}
	base.Path = strings.TrimRight(base.Path, "/") + path
	return base.String(), nil
}

// MockClient is a deterministic in-process backend for offline validation.
type MockClient struct {
	mu      sync.Mutex
	counter int
}

// NewMockClient returns a simulated gateway client.
func NewMockClient() *MockClient {
	return &MockClient{}
}

func (m *MockClient) EnsureSession(_ context.Context) (SessionInfo, error) {
	return SessionInfo{
		SessionID:         "mock-session-1",
		Channel:           "voice",
		Agent:             "mock",
		Status:            "active",
		SupportsInterrupt: true,
	}, nil
}

// SendTurn returns a deterministic reply, marking personal-keyword queries as
// sensitivity="personal" so callers can exercise local Piper TTS offline.
func (m *MockClient) SendTurn(_ context.Context, req TurnRequest) (TurnResponse, error) {
	m.mu.Lock()
	m.counter++
	turnNum := m.counter
	m.mu.Unlock()

	sid := req.SessionID
	if sid == "" {
		sid = "mock-session-1"
	}
	lower := strings.ToLower(req.Text)
	personal := req.Intent == "personal_read" ||
		strings.Contains(lower, "agenda") ||
		strings.Contains(lower, "tarefas") ||
		strings.Contains(lower, "private") ||
		strings.Contains(lower, "privado")

	if personal {
		return TurnResponse{
			TurnID:      fmt.Sprintf("mock-turn-%d", turnNum),
			SessionID:   sid,
			Status:      "completed",
			Text:        fmt.Sprintf("Simulated personal summary for turn %d.", turnNum),
			Sensitivity: "personal",
			Private:     true,
		}, nil
	}
	return TurnResponse{
		TurnID:      fmt.Sprintf("mock-turn-%d", turnNum),
		SessionID:   sid,
		Status:      "completed",
		Text:        fmt.Sprintf("Simulated response %d: %s", turnNum, strings.TrimSpace(req.Text)),
		Sensitivity: "general",
	}, nil
}

func (m *MockClient) Interrupt(_ context.Context, _, _ string) error { return nil }
func (m *MockClient) CloseSession(_ context.Context) error           { return nil }
