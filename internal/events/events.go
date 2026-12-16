// Package events emits normalized session lifecycle events matching the
// local CLI contract shared with agenttalk-omarchy.
package events

import (
	"encoding/json"
	"fmt"
	"io"
	"net/url"
	"strings"
	"sync"
)

// Canonical session states shared with agenttalk-omarchy.
const (
	StateStarting   = "starting"
	StateListening  = "listening"
	StateProcessing = "processing"
	StateSpeaking   = "speaking"
	StateAuthorize  = "authorize"
	StateError      = "error"
	StateClosing    = "closing"
)

// Event is one JSONL state line emitted on stdout when --events jsonl is active.
type Event struct {
	Type    string `json:"type"`
	State   string `json:"state"`
	Message string `json:"message,omitempty"`
	URL     string `json:"url,omitempty"`
}

// Emitter serializes state transitions to stdout in either text or jsonl format.
type Emitter struct {
	mu   sync.Mutex
	mode string
	out  io.Writer
}

// New creates an Emitter for mode ("text" or "jsonl").
func New(mode string, out io.Writer) *Emitter {
	if mode != "jsonl" {
		mode = "text"
	}
	return &Emitter{mode: mode, out: out}
}

// State emits a canonical state transition.
func (e *Emitter) State(state string) {
	e.Emit(Event{Type: "state", State: state})
}

// Error emits an error state with a human-readable message.
func (e *Emitter) Error(message string) {
	e.Emit(Event{Type: "state", State: StateError, Message: strings.TrimSpace(message)})
}

// Authorize emits an authorize state when the URL is a valid HTTPS URL.
func (e *Emitter) Authorize(authURL, message string) error {
	parsed, err := url.Parse(strings.TrimSpace(authURL))
	if err != nil || parsed.Scheme != "https" || parsed.Host == "" {
		return fmt.Errorf("authorize url must be a valid https url")
	}
	e.Emit(Event{
		Type:    "state",
		State:   StateAuthorize,
		Message: strings.TrimSpace(message),
		URL:     parsed.String(),
	})
	return nil
}

// Transcript logs a user/assistant exchange in text mode only, keeping stdout
// strictly valid JSONL when running under an overlay controller.
func (e *Emitter) Transcript(role, text string) {
	e.mu.Lock()
	defer e.mu.Unlock()
	if e.mode == "jsonl" || e.out == nil {
		return
	}
	_, _ = fmt.Fprintf(e.out, "[agenttalk-voice] %s: %s\n", role, strings.TrimSpace(text))
}

// Emit writes a normalized Event to the underlying writer.
func (e *Emitter) Emit(ev Event) {
	e.mu.Lock()
	defer e.mu.Unlock()
	if e.out == nil {
		return
	}
	if ev.Type == "" {
		ev.Type = "state"
	}
	if e.mode == "jsonl" {
		data, err := json.Marshal(ev)
		if err != nil {
			return
		}
		_, _ = e.out.Write(append(data, '\n'))
		return
	}
	var b strings.Builder
	fmt.Fprintf(&b, "[agenttalk-voice] state=%s", ev.State)
	if ev.Message != "" {
		fmt.Fprintf(&b, " message=%q", ev.Message)
	}
	if ev.URL != "" {
		fmt.Fprintf(&b, " url=%s", ev.URL)
	}
	b.WriteByte('\n')
	_, _ = io.WriteString(e.out, b.String())
}
