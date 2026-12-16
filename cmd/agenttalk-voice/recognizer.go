package main

import (
	"context"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"os/exec"
	"strconv"
	"sync"
	"time"

	"github.com/GustavoBelo/agenttalk-voice/internal/config"
)

type transcriber interface {
	transcribe(session, turn context.Context, pcm []byte) (string, error)
	close()
}

type whisperRecognizer struct {
	mu     sync.Mutex
	cmd    *exec.Cmd
	input  io.WriteCloser
	output *json.Decoder
}

func startWhisperRecognizer(ctx context.Context, cfg config.Config, adapterPath string) (*whisperRecognizer, error) {
	cmd := exec.CommandContext(ctx, cfg.Adapter.PythonBin, "-B", adapterPath, "transcribe")
	cmd.Stderr = os.Stderr
	localOnly := "0"
	if cfg.STT.LocalOnly {
		localOnly = "1"
	}
	cmd.Env = append(os.Environ(),
		"AGENTTALK_WHISPER_MODEL="+cfg.STT.Model,
		"AGENTTALK_STT_LANGUAGE="+cfg.STT.Language,
		"AGENTTALK_STT_DEVICE="+cfg.STT.Device,
		"AGENTTALK_STT_COMPUTE_TYPE="+cfg.STT.ComputeType,
		"AGENTTALK_STT_THREADS="+strconv.Itoa(cfg.STT.CPUThreads),
		"AGENTTALK_STT_LOCAL_ONLY="+localOnly,
	)
	input, err := cmd.StdinPipe()
	if err != nil {
		return nil, err
	}
	output, err := cmd.StdoutPipe()
	if err != nil {
		_ = input.Close()
		return nil, err
	}
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	return &whisperRecognizer{cmd: cmd, input: input, output: json.NewDecoder(output)}, nil
}

func (r *whisperRecognizer) transcribe(session, turn context.Context, pcm []byte) (string, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	if err := turn.Err(); err != nil {
		return "", err
	}
	// Complete the exchange even after barge-in so the next turn can reuse Whisper.
	ctx, cancel := context.WithTimeout(session, 25*time.Second)
	defer cancel()
	disarm := context.AfterFunc(ctx, func() {
		if r.cmd.Process != nil {
			_ = r.cmd.Process.Kill()
		}
	})
	defer disarm()
	if err := binary.Write(r.input, binary.LittleEndian, uint32(len(pcm))); err != nil {
		return "", err
	}
	if _, err := r.input.Write(pcm); err != nil {
		return "", err
	}
	var transcript string
	err := r.output.Decode(&transcript)
	return transcript, err
}

func (r *whisperRecognizer) close() {
	_ = r.input.Close()
	_ = r.cmd.Wait()
}

type mockRecognizer struct {
	mu         sync.Mutex
	utterances []string
	index      int
}

func newMockRecognizer(utterances []string) *mockRecognizer {
	if len(utterances) == 0 {
		utterances = []string{"Olá AgentTalk", "Qual é a minha agenda hoje?"}
	}
	return &mockRecognizer{utterances: utterances}
}

func (m *mockRecognizer) transcribe(_ context.Context, turn context.Context, _ []byte) (string, error) {
	if err := turn.Err(); err != nil {
		return "", err
	}
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.index >= len(m.utterances) {
		return fmt.Sprintf("Simulated utterance %d", m.index+1), nil
	}
	text := m.utterances[m.index]
	m.index++
	return text, nil
}

func (m *mockRecognizer) close() {}
