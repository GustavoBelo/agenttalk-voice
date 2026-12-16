package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"fmt"
	"io"
	"os"
	"os/exec"
	"strconv"
	"sync/atomic"
	"time"

	"github.com/GustavoBelo/agenttalk-voice/internal/config"
	"github.com/GustavoBelo/agenttalk-voice/voice"
)

type audioDevice interface {
	input() io.Reader
	output() io.Writer
	wait() error
}

type adapterAudio struct {
	cmd *exec.Cmd
	in  io.ReadCloser
	out io.WriteCloser
}

func startAdapterAudio(ctx context.Context, cfg config.Config, adapterPath string) (*adapterAudio, error) {
	cmd := exec.CommandContext(ctx, cfg.Adapter.PythonBin, "-B", adapterPath, "audio")
	cmd.Stderr = os.Stderr
	env := os.Environ()
	if cfg.Audio.Device != "" {
		env = append(env, "AGENTTALK_AUDIO_DEVICE="+cfg.Audio.Device)
	}
	if cfg.Audio.InputDevice != "" {
		env = append(env, "AGENTTALK_INPUT_DEVICE="+cfg.Audio.InputDevice)
	}
	if cfg.Audio.OutputDevice != "" {
		env = append(env, "AGENTTALK_OUTPUT_DEVICE="+cfg.Audio.OutputDevice)
	}
	if cfg.Audio.SpeakerGuard {
		env = append(env, "AGENTTALK_SPEAKER_GUARD=1")
	}
	if cfg.Audio.EchoDecayMS > 0 {
		env = append(env, "AGENTTALK_ECHO_DECAY_MS="+strconv.Itoa(cfg.Audio.EchoDecayMS))
	}
	cmd.Env = env

	in, err := cmd.StdoutPipe()
	if err != nil {
		return nil, err
	}
	out, err := cmd.StdinPipe()
	if err != nil {
		return nil, err
	}
	if err := cmd.Start(); err != nil {
		return nil, err
	}
	return &adapterAudio{cmd: cmd, in: in, out: out}, nil
}

func (a *adapterAudio) input() io.Reader { return a.in }
func (a *adapterAudio) output() io.Writer { return a.out }
func (a *adapterAudio) wait() error {
	_ = a.out.Close()
	return a.cmd.Wait()
}

// mockAudio streams synthetic 20 ms PCM utterances (loud tone + trailing silence)
// through the real voice.Stream VAD and consumes playback commands ('P'/'S').
type mockAudio struct {
	reader *io.PipeReader
	writer *io.PipeWriter
	sink   *bytes.Buffer
	done   chan struct{}
}

func startMockAudio(ctx context.Context, count int, pause time.Duration) *mockAudio {
	if count <= 0 {
		count = 2
	}
	if pause <= 0 {
		pause = 80 * time.Millisecond
	}
	pr, pw := io.Pipe()
	m := &mockAudio{
		reader: pr,
		writer: pw,
		sink:   &bytes.Buffer{},
		done:   make(chan struct{}),
	}
	go func() {
		defer close(m.done)
		defer pw.Close()

		var tone voice.Frame
		for i := range tone {
			tone[i] = 1500
		}
		var silence voice.Frame
		var raw [voice.FrameBytes]byte

		writeFrame := func(f voice.Frame) bool {
			for i, s := range f {
				binary.LittleEndian.PutUint16(raw[2*i:], uint16(s))
			}
			_, err := pw.Write(raw[:])
			return err == nil
		}

		for turn := 0; turn < count; turn++ {
			select {
			case <-ctx.Done():
				return
			case <-time.After(pause):
			}
			for range 5 {
				if !writeFrame(tone) {
					return
				}
			}
			for range 26 {
				if !writeFrame(silence) {
					return
				}
			}
			select {
			case <-ctx.Done():
				return
			case <-time.After(pause):
			}
		}
	}()
	return m
}

func (m *mockAudio) input() io.Reader  { return m.reader }
func (m *mockAudio) output() io.Writer { return m.sink }
func (m *mockAudio) wait() error {
	_ = m.reader.Close()
	<-m.done
	return nil
}

func capture(ctx context.Context, input io.Reader, mic chan<- voice.Frame, busy *atomic.Bool) error {
	for {
		var frame voice.Frame
		if err := binary.Read(input, binary.LittleEndian, &frame); err != nil {
			return err
		}
		if busy.Load() {
			frame = voice.Frame{}
		}
		select {
		case mic <- frame:
		case <-ctx.Done():
			return ctx.Err()
		}
	}
}

func playDevice(ctx context.Context, output io.Writer, speaker <-chan voice.Playback) error {
	var interrupted <-chan struct{}
	var packet [1 + voice.FrameBytes]byte
	stop := func() error {
		interrupted = nil
		packet[0] = 'S'
		_, err := output.Write(packet[:1])
		return err
	}
	for {
		select {
		case <-ctx.Done():
			return ctx.Err()
		case <-interrupted:
			if err := stop(); err != nil {
				return err
			}
		case next, ok := <-speaker:
			if !ok {
				return stop()
			}
			if interrupted != nil && next.Turn.Done() != interrupted {
				if err := stop(); err != nil {
					return err
				}
			}
			if next.Turn.Err() != nil {
				continue
			}
			interrupted = next.Turn.Done()
			packet[0] = 'P'
			for index, sample := range next.Audio {
				binary.LittleEndian.PutUint16(packet[1+2*index:], uint16(sample))
			}
			if _, err := output.Write(packet[:]); err != nil {
				return err
			}
		}
	}
}

type synthesizer interface {
	synthesize(ctx context.Context, text string, personal bool) ([]byte, error)
}

type adapterSynthesizer struct {
	cfg         config.Config
	adapterPath string
}

func (s adapterSynthesizer) synthesize(ctx context.Context, text string, personal bool) ([]byte, error) {
	sensitivity := "general"
	if personal {
		sensitivity = "personal"
		// Enforce local Piper privacy boundary even before launching the adapter.
		if s.cfg.TTS.PrivateProvider != "" && s.cfg.TTS.PrivateProvider != "piper" {
			return nil, fmt.Errorf("refusing to synthesize personal content with provider %q", s.cfg.TTS.PrivateProvider)
		}
		if s.cfg.TTS.PrivatePiperModel == "" && s.cfg.TTS.PiperModel == "" {
			return nil, fmt.Errorf("local Piper model (tts.private_piper_model) is required for personal content")
		}
	}
	ctx, cancel := context.WithTimeout(ctx, 20*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, s.cfg.Adapter.PythonBin, "-B", s.adapterPath, "synthesize")
	cmd.Stdin = bytes.NewBufferString(text)
	cmd.Stderr = os.Stderr
	cmd.Env = append(os.Environ(),
		"AGENTTALK_TTS_SENSITIVITY="+sensitivity,
		"AGENTTALK_TTS_PROVIDER="+s.cfg.TTS.Provider,
		"AGENTTALK_TTS_VOICE="+s.cfg.TTS.Voice,
		"AGENTTALK_PIPER_MODEL="+s.cfg.TTS.PiperModel,
		"AGENTTALK_PRIVATE_TTS_MODEL="+s.cfg.TTS.PrivatePiperModel,
		"AGENTTALK_EDGE_TTS_BIN="+s.cfg.TTS.EdgeTTSBin,
		"AGENTTALK_FFMPEG_BIN="+s.cfg.TTS.FFmpegBin,
	)
	return cmd.Output()
}

type mockSynthesizer struct {
	privateCalls atomic.Int32
	publicCalls  atomic.Int32
}

func (m *mockSynthesizer) synthesize(ctx context.Context, text string, personal bool) ([]byte, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if personal {
		m.privateCalls.Add(1)
	} else {
		m.publicCalls.Add(1)
	}
	if text == "" {
		return nil, nil
	}
	// Emit 3 frames (60 ms) of valid mono 16 kHz PCM16LE.
	pcm := make([]byte, 3*voice.FrameBytes)
	var sample int16 = 400
	if personal {
		sample = 700
	}
	for i := 0; i < len(pcm); i += 2 {
		binary.LittleEndian.PutUint16(pcm[i:], uint16(sample))
	}
	return pcm, nil
}
