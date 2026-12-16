// Package keyring persists renewable gateway grants in the user's Linux
// Secret Service (secret-tool), adapted from emily-home/voice/session_keyring.py.
package keyring

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os/exec"
	"strings"
	"time"

	"github.com/GustavoBelo/agenttalk-voice/internal/gateway"
)

// SecretToolStore implements gateway.TokenStore using `secret-tool`.
type SecretToolStore struct {
	Service  string
	Endpoint string
}

// New creates a SecretToolStore scoped to a service name and gateway endpoint.
func New(service, endpoint string) *SecretToolStore {
	if strings.TrimSpace(service) == "" {
		service = "agenttalk-voice"
	}
	return &SecretToolStore{
		Service:  service,
		Endpoint: endpoint,
	}
}

func (s *SecretToolStore) attributes() []string {
	return []string{"application", s.Service, "endpoint", s.Endpoint}
}

// Load retrieves a previously stored grant, returning (zero, false, nil) if absent.
func (s *SecretToolStore) Load() (gateway.Grant, bool, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	args := append([]string{"lookup"}, s.attributes()...)
	cmd := exec.CommandContext(ctx, "secret-tool", args...)
	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	err := cmd.Run()
	if err != nil {
		var exitErr *exec.ExitError
		if errors.As(err, &exitErr) && exitErr.ExitCode() == 1 && stderr.Len() == 0 {
			return gateway.Grant{}, false, nil
		}
		return gateway.Grant{}, false, fmt.Errorf("secret-tool lookup: %w", err)
	}
	var grant gateway.Grant
	if err := json.Unmarshal(stdout.Bytes(), &grant); err != nil {
		return gateway.Grant{}, false, fmt.Errorf("decode keyring grant: %w", err)
	}
	return grant, true, nil
}

// Save stores a rotated grant in the user's Secret Service.
func (s *SecretToolStore) Save(grant gateway.Grant) error {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	data, err := json.Marshal(grant)
	if err != nil {
		return err
	}
	args := append([]string{"store", "--label=" + s.Service}, s.attributes()...)
	cmd := exec.CommandContext(ctx, "secret-tool", args...)
	cmd.Stdin = bytes.NewReader(data)
	if err := cmd.Run(); err != nil {
		return fmt.Errorf("secret-tool store: %w", err)
	}
	return nil
}
