package voice

import (
	"context"
	"testing"
	"time"
)

func TestDuplex(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	mic := make(chan Frame, 64)
	out := make(chan Playback)
	done := make(chan struct{})
	go func() {
		defer close(done)
		Run(ctx, 0, mic, func(turn context.Context, audio []Frame, play func(Frame) error) {
			_ = play(audio[0])
			<-turn.Done()
			if play(audio[0]) == nil {
				t.Error("late playback accepted")
			}
		}, out)
	}()
	var previous context.Context
	for _, amplitude := range []int16{900, 1200} {
		var tone Frame
		for i := range tone {
			tone[i] = amplitude
		}
		for range 3 {
			mic <- tone
		}
		for range 25 {
			mic <- Frame{}
		}
		select {
		case p := <-out:
			if p.Audio != tone || p.Turn.Err() != nil || previous != nil && previous.Err() == nil {
				t.Fatal("wrong playback state")
			}
			previous = p.Turn
		case <-ctx.Done():
			t.Fatal("stalled playback")
		}
	}
	close(mic)
	select {
	case <-done:
		if previous.Err() == nil {
			t.Fatal("playback survived shutdown")
		}
	case <-ctx.Done():
		t.Fatal("stalled shutdown")
	}
}
