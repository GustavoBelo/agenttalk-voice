package voice

import (
	"context"
	"sync"
)

// Reply processes one captured utterance, streams response audio via play, and
// must return promptly when ctx is cancelled (e.g. on barge-in or shutdown).
type Reply func(ctx context.Context, input []Frame, play func(Frame) error)

// Playback pairs a response audio frame with its turn cancellation context.
type Playback struct {
	Turn  context.Context
	Audio Frame
}

// Run consumes one voice session until capture closes or ctx is cancelled.
// Set threshold to zero for DefaultThreshold. The caller owns both channels.
func Run(ctx context.Context, threshold uint16, mic <-chan Frame, reply Reply, speaker chan<- Playback) {
	s := Stream{Threshold: threshold}
	var workers sync.WaitGroup
	defer workers.Wait()
	defer s.Reset()
	for {
		select {
		case <-ctx.Done():
			return
		case f, ok := <-mic:
			if !ok || ctx.Err() != nil {
				return
			}
			audio, turn := s.Push(f)
			if turn == nil {
				continue
			}
			workers.Add(1)
			go func() {
				defer workers.Done()
				reply(turn, audio, func(f Frame) error {
					if err := turn.Err(); err != nil {
						return err
					}
					select {
					case <-ctx.Done():
						return ctx.Err()
					case <-turn.Done():
						return turn.Err()
					case speaker <- Playback{Turn: turn, Audio: f}:
						return nil
					}
				})
			}()
		}
	}
}
