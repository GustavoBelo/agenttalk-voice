package main

import (
	"context"
	"encoding/binary"
	"errors"
	"flag"
	"fmt"
	"io"
	"log"
	"os"
	"os/signal"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
	"unicode/utf8"

	"github.com/GustavoBelo/agenttalk-voice/internal/config"
	"github.com/GustavoBelo/agenttalk-voice/internal/events"
	"github.com/GustavoBelo/agenttalk-voice/internal/gateway"
	"github.com/GustavoBelo/agenttalk-voice/internal/keyring"
	"github.com/GustavoBelo/agenttalk-voice/voice"
)

const version = "0.1.0"

func main() {
	log.SetFlags(0)
	log.SetOutput(os.Stderr)

	cfgPath := flag.String("config", "", "Path to JSON configuration file")
	eventsMode := flag.String("events", "", "Output format: text or jsonl")
	gatewayURL := flag.String("gateway-url", "", "AgentTalk gateway base URL")
	gatewayProto := flag.String("gateway-protocol", "", "Gateway protocol: http, mcp, or mock")
	authMode := flag.String("auth-mode", "", "Gateway auth mode: none, bearer, or oauth")
	channel := flag.String("channel", "", "Gateway channel name (default: voice)")
	sessionID := flag.String("session-id", "", "Optional existing gateway session ID")
	allowLoopback := flag.Bool("allow-insecure-loopback", false, "Allow http:// on loopback addresses")
	device := flag.String("device", "", "Audio device name for both input and output")
	inputDevice := flag.String("input-device", "", "Audio input device name")
	outputDevice := flag.String("output-device", "", "Audio output device name")
	threshold := flag.Uint("threshold", 0, "Minimum speech RMS amplitude (0 uses default)")
	speakerGuard := flag.Bool("speaker-guard", false, "Suppress microphone while speaking on open speakers")
	audioBackend := flag.String("audio-backend", "", "Audio backend: adapter or mock")
	sttProvider := flag.String("stt-provider", "", "STT provider: faster-whisper or mock")
	whisperModel := flag.String("whisper-model", "", "Local faster-whisper model name")
	language := flag.String("language", "", "Transcription language code (e.g. pt)")
	ttsProvider := flag.String("tts-provider", "", "General TTS provider: edge-tts, piper, or mock")
	ttsVoice := flag.String("tts-voice", "", "General TTS voice name")
	piperModel := flag.String("piper-model", "", "Local Piper .onnx model for general TTS")
	privatePiperModel := flag.String("private-piper-model", "", "Local Piper .onnx model for personal/private TTS")
	pythonBin := flag.String("python", "", "Python executable for desktop audio/speech adapter")
	adapterPath := flag.String("adapter", "", "Path to adapter/device.py")
	showVersion := flag.Bool("version", false, "Print version and exit")
	flag.Parse()

	if *showVersion {
		fmt.Println("agenttalk-voice", version)
		return
	}

	cfg, err := config.Load(*cfgPath)
	if err != nil {
		fmt.Fprintf(os.Stderr, "agenttalk-voice: %v\n", err)
		os.Exit(2)
	}

	// CLI flags override env vars and config file.
	if *eventsMode != "" {
		cfg.Events = *eventsMode
	}
	if *gatewayURL != "" {
		cfg.Gateway.URL = *gatewayURL
	}
	if *gatewayProto != "" {
		cfg.Gateway.Protocol = *gatewayProto
	}
	if *authMode != "" {
		cfg.Gateway.Auth.Mode = *authMode
	}
	if *channel != "" {
		cfg.Gateway.Channel = *channel
	}
	if *sessionID != "" {
		cfg.Gateway.SessionID = *sessionID
	}
	if *allowLoopback {
		cfg.Gateway.AllowInsecureLoopback = true
	}
	if *device != "" {
		cfg.Audio.Device = *device
	}
	if *inputDevice != "" {
		cfg.Audio.InputDevice = *inputDevice
	}
	if *outputDevice != "" {
		cfg.Audio.OutputDevice = *outputDevice
	}
	if *threshold > 32767 {
		fmt.Fprintln(os.Stderr, "agenttalk-voice: threshold must be <= 32767")
		os.Exit(2)
	}
	if *threshold > 0 {
		cfg.Audio.Threshold = uint16(*threshold)
	}
	if *speakerGuard {
		cfg.Audio.SpeakerGuard = true
	}
	if *audioBackend != "" {
		cfg.Audio.Backend = *audioBackend
	}
	if *sttProvider != "" {
		cfg.STT.Provider = *sttProvider
	}
	if *whisperModel != "" {
		cfg.STT.Model = *whisperModel
	}
	if *language != "" {
		cfg.STT.Language = *language
	}
	if *ttsProvider != "" {
		cfg.TTS.Provider = *ttsProvider
	}
	if *ttsVoice != "" {
		cfg.TTS.Voice = *ttsVoice
	}
	if *piperModel != "" {
		cfg.TTS.PiperModel = *piperModel
	}
	if *privatePiperModel != "" {
		cfg.TTS.PrivatePiperModel = *privatePiperModel
	}
	if *pythonBin != "" {
		cfg.Adapter.PythonBin = *pythonBin
	}
	if *adapterPath != "" {
		cfg.Adapter.ScriptPath = *adapterPath
	}

	emitter := events.New(cfg.Events, os.Stdout)
	if err := cfg.Validate(); err != nil {
		emitter.Error(err.Error())
		os.Exit(2)
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM, syscall.SIGHUP)
	defer stop()

	var store gateway.TokenStore
	if cfg.Gateway.Auth.Remember && cfg.Gateway.URL != "" {
		store = keyring.New(cfg.Gateway.Auth.KeyringService, cfg.Gateway.URL)
	}
	gw, err := gateway.NewClient(cfg.Gateway, store)
	if err != nil {
		emitter.Error(err.Error())
		os.Exit(1)
	}

	if err := runSession(ctx, cfg, gw, emitter); err != nil && ctx.Err() == nil {
		var authErr *gateway.AuthError
		if errors.As(err, &authErr) && authErr.AuthorizeURL != "" {
			if emitErr := emitter.Authorize(authErr.AuthorizeURL, authErr.Message); emitErr != nil {
				emitter.Error(authErr.Message)
			}
			os.Exit(1)
		}
		emitter.Error(err.Error())
		os.Exit(1)
	}
}

func resolveAdapterPath(configured string) (string, error) {
	if configured != "" {
		if _, err := os.Stat(configured); err != nil {
			return "", fmt.Errorf("adapter script not found at %s: %w", configured, err)
		}
		return configured, nil
	}
	candidates := []string{
		filepath.Join("adapter", "device.py"),
	}
	if exe, err := os.Executable(); err == nil {
		dir := filepath.Dir(exe)
		candidates = append(candidates,
			filepath.Join(dir, "adapter", "device.py"),
			filepath.Join(dir, "..", "adapter", "device.py"),
			filepath.Join(dir, "..", "share", "agenttalk-voice", "adapter", "device.py"),
		)
	}
	for _, candidate := range candidates {
		if _, err := os.Stat(candidate); err == nil {
			return candidate, nil
		}
	}
	return "", errors.New("adapter/device.py not found; pass --adapter or set AGENTTALK_ADAPTER")
}

func runSession(ctx context.Context, cfg config.Config, gw gateway.Client, emitter *events.Emitter) error {
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()

	emitter.State(events.StateStarting)

	if _, err := gw.EnsureSession(ctx); err != nil {
		return err
	}
	defer func() {
		closeCtx, closeCancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer closeCancel()
		_ = gw.CloseSession(closeCtx)
	}()

	needsAdapter := cfg.Audio.Backend == "adapter" ||
		cfg.STT.Provider == "faster-whisper" ||
		cfg.TTS.Provider != "mock" ||
		(cfg.TTS.PrivateProvider != "mock" && cfg.TTS.PrivateProvider != "")

	var adapterPath string
	if needsAdapter {
		var err error
		adapterPath, err = resolveAdapterPath(cfg.Adapter.ScriptPath)
		if err != nil && (cfg.Audio.Backend == "adapter" || cfg.STT.Provider == "faster-whisper" || cfg.TTS.Provider != "mock") {
			return err
		}
	}

	var stt transcriber
	if cfg.STT.Provider == "mock" {
		stt = newMockRecognizer(cfg.Audio.MockUtterances)
	} else {
		var err error
		stt, err = startWhisperRecognizer(ctx, cfg, adapterPath)
		if err != nil {
			return fmt.Errorf("start whisper: %w", err)
		}
	}
	defer func() {
		cancel()
		stt.close()
	}()

	var tts synthesizer
	if cfg.TTS.Provider == "mock" && (cfg.TTS.PrivateProvider == "mock" || cfg.TTS.PrivateProvider == "") {
		tts = &mockSynthesizer{}
	} else {
		tts = adapterSynthesizer{cfg: cfg, adapterPath: adapterPath}
	}

	var dev audioDevice
	if cfg.Audio.Backend == "mock" {
		dev = startMockAudio(ctx, len(cfg.Audio.MockUtterances), 60*time.Millisecond)
	} else {
		var err error
		dev, err = startAdapterAudio(ctx, cfg, adapterPath)
		if err != nil {
			return fmt.Errorf("start audio device: %w", err)
		}
	}

	mic, speaker := make(chan voice.Frame), make(chan voice.Playback)
	captureDone := make(chan error, 1)
	engineDone := make(chan struct{})
	var busy atomic.Bool
	var fatalErr atomic.Value

	reply := buildReplyHandler(ctx, cfg, gw, stt, tts, emitter, func(err error) {
		fatalErr.CompareAndSwap(nil, err)
		cancel()
	})
	if cfg.Audio.SpeakerGuard {
		inner := reply
		reply = func(turn context.Context, audio []voice.Frame, play func(voice.Frame) error) {
			busy.Store(true)
			defer busy.Store(false)
			inner(turn, audio, play)
		}
	}

	emitter.State(events.StateListening)

	go func() {
		defer close(mic)
		captureDone <- capture(ctx, dev.input(), mic, &busy)
	}()
	go func() {
		defer close(engineDone)
		defer close(speaker)
		voice.Run(ctx, cfg.Audio.Threshold, mic, reply, speaker)
	}()

	playErr := playDevice(ctx, dev.output(), speaker)
	cancel()
	captureErr := <-captureDone
	<-engineDone
	deviceErr := dev.wait()

	if stored := fatalErr.Load(); stored != nil {
		return stored.(error)
	}
	if playErr != nil && !errors.Is(playErr, context.Canceled) {
		return fmt.Errorf("playback: %w", playErr)
	}
	if captureErr != nil && !errors.Is(captureErr, io.EOF) && !errors.Is(captureErr, context.Canceled) {
		return fmt.Errorf("capture: %w", captureErr)
	}
	if deviceErr != nil && ctx.Err() == nil {
		return fmt.Errorf("audio device: %w", deviceErr)
	}

	emitter.State(events.StateClosing)
	return nil
}

func buildReplyHandler(
	session context.Context,
	cfg config.Config,
	gw gateway.Client,
	stt transcriber,
	tts synthesizer,
	emitter *events.Emitter,
	onFatal func(error),
) voice.Reply {
	asking := make(chan struct{}, 1)
	maxRunes := cfg.History.MaxRunes
	if maxRunes <= 0 {
		maxRunes = 1000
	}
	var turnSeq atomic.Int64
	var activeTurnMu sync.Mutex
	var activeTurnID string

	return func(turn context.Context, input []voice.Frame, play func(voice.Frame) error) {
		pcm := make([]byte, len(input)*voice.FrameBytes)
		for i, frame := range input {
			for j, sample := range frame {
				binary.LittleEndian.PutUint16(pcm[i*voice.FrameBytes+2*j:], uint16(sample))
			}
		}

		emitter.State(events.StateProcessing)

		transcript, err := stt.transcribe(session, turn, pcm)
		if err != nil {
			if turn.Err() == nil {
				log.Printf("transcribe failed: %v", err)
				emitter.State(events.StateListening)
			}
			return
		}
		question := strings.TrimSpace(transcript)
		if question == "" || utf8.RuneCountInString(question) > maxRunes {
			if turn.Err() == nil {
				emitter.State(events.StateListening)
			}
			return
		}
		emitter.Transcript("user", question)

		select {
		case asking <- struct{}{}:
			defer func() { <-asking }()
		case <-turn.Done():
			return
		}
		if turn.Err() != nil {
			return
		}

		clientTurnID := fmt.Sprintf("voice-turn-%d", turnSeq.Add(1))
		activeTurnMu.Lock()
		activeTurnID = clientTurnID
		activeTurnMu.Unlock()

		stopInterruptWatch := context.AfterFunc(turn, func() {
			if session.Err() != nil {
				return
			}
			activeTurnMu.Lock()
			tid := activeTurnID
			activeTurnMu.Unlock()
			intCtx, intCancel := context.WithTimeout(session, 2*time.Second)
			defer intCancel()
			_ = gw.Interrupt(intCtx, tid, "barge_in")
		})

		resp, err := gw.SendTurn(session, gateway.TurnRequest{
			Text:         question,
			Intent:       "auto",
			Stream:       false,
			ClientTurnID: clientTurnID,
		})
		stopInterruptWatch()

		if err != nil {
			var authErr *gateway.AuthError
			if errors.As(err, &authErr) {
				onFatal(err)
				return
			}
			if turn.Err() == nil {
				emitter.Error(err.Error())
				emitter.State(events.StateListening)
			}
			return
		}
		if turn.Err() != nil || resp.Text == "" {
			return
		}

		activeTurnMu.Lock()
		if resp.TurnID != "" {
			activeTurnID = resp.TurnID
		}
		activeTurnMu.Unlock()

		emitter.Transcript("assistant", resp.Text)

		audio, err := tts.synthesize(turn, resp.Text, resp.IsPersonal())
		if err != nil {
			if turn.Err() == nil {
				emitter.Error(err.Error())
				emitter.State(events.StateListening)
			}
			return
		}
		if len(audio) == 0 || len(audio)%2 != 0 {
			if turn.Err() == nil {
				emitter.State(events.StateListening)
			}
			return
		}

		emitter.State(events.StateSpeaking)
		for offset := 0; offset < len(audio); offset += voice.FrameBytes {
			var frame voice.Frame
			samples := audio[offset:min(offset+voice.FrameBytes, len(audio))]
			for i := 0; i < len(samples)/2; i++ {
				frame[i] = int16(binary.LittleEndian.Uint16(samples[2*i:]))
			}
			if play(frame) != nil {
				return
			}
		}
		if turn.Err() == nil && session.Err() == nil {
			emitter.State(events.StateListening)
		}
	}
}
