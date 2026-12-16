// Package voice segments mono 16 kHz PCM audio and coordinates full-duplex
// turns with barge-in interruption for hands-free voice clients.
//
// Adapted from the shared voice engine in TECHO5 Dot / emily-home (MIT License).
package voice

import "context"

const (
	// SampleRate is the mono PCM sample rate expected by the voice engine.
	SampleRate = 16000
	// FrameSamples is 20 ms of audio at 16 kHz.
	FrameSamples = 320
	// FrameBytes is the byte length of one PCM16LE frame.
	FrameBytes = FrameSamples * 2
	// DefaultThreshold is the default minimum RMS amplitude in signed PCM units.
	DefaultThreshold uint16 = 600
)

// Frame holds 20 ms of mono PCM16LE audio at 16 kHz.
type Frame [FrameSamples]int16

// Stream belongs to one authorized session. Call Push and Reset serially.
// Threshold is the minimum RMS amplitude, in signed PCM units.
type Stream struct {
	Threshold   uint16
	frames      []Frame
	loud, quiet int
	cancel      context.CancelFunc
}

// Push feeds one 20 ms frame and returns a complete utterance with its playback
// context once 500 ms of trailing silence (or the 30 s capture cap) is reached.
// Speaking for 60 ms (3 consecutive active frames) cancels the previous turn's
// context so callers can stop and flush playback immediately (barge-in).
func (s *Stream) Push(f Frame) ([]Frame, context.Context) {
	var power int64
	for _, v := range f {
		power += int64(v) * int64(v)
	}
	level := s.Threshold
	if level == 0 {
		level = DefaultThreshold
	}
	active := power >= int64(level)*int64(level)*int64(len(f))
	if s.loud < 3 {
		if !active {
			s.loud = 0
			s.frames = s.frames[:0]
			return nil, nil
		}
		s.loud++
		if s.loud == 3 && s.cancel != nil {
			s.cancel()
			s.cancel = nil
		}
	}
	s.frames = append(s.frames, f)
	if active {
		s.quiet = 0
	} else {
		s.quiet++
	}
	// End on 500 ms of silence; bound capture to 30 s even with sustained noise.
	if s.quiet < 25 && len(s.frames) < 1500 {
		return nil, nil
	}
	out := s.frames[:len(s.frames)-s.quiet]
	s.frames, s.loud, s.quiet = nil, 0, 0
	ctx, cancel := context.WithCancel(context.Background())
	s.cancel = cancel
	return out, ctx
}

// Reset cancels any active turn and clears buffered capture state.
// Call on mute, lock, disconnect, or audio focus loss.
func (s *Stream) Reset() {
	if s.cancel != nil {
		s.cancel()
	}
	*s = Stream{Threshold: s.Threshold}
}
