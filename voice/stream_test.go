package voice

import "testing"

func TestInterruptAndReset(t *testing.T) {
	var s Stream
	var tone Frame
	for i := range tone {
		tone[i] = -32768
	}
	for i := range 35 {
		f := tone
		if i >= 10 {
			f = Frame{}
		}
		audio, ctx := s.Push(f)
		if i < 34 {
			if audio != nil || ctx != nil {
				t.Fatal("premature turn")
			}
			continue
		}
		if len(audio) != 10 || audio[0] != tone {
			t.Fatal("lost onset or retained silence")
		}
		s.Push(tone)
		s.Push(Frame{})
		s.Push(tone)
		s.Push(tone)
		if ctx.Err() != nil {
			t.Fatal("short noise cancelled playback")
		}
		s.Push(tone)
		if ctx.Err() == nil {
			t.Fatal("playback still active")
		}
		s.Reset()
		for range 25 {
			if data, _ := s.Push(Frame{}); data != nil {
				t.Fatal("audio survived reset")
			}
		}
	}
}

func TestBoundedCapture(t *testing.T) {
	s := Stream{Threshold: 1}
	var f Frame
	f[0] = 100
	for range 1499 {
		s.Push(f)
	}
	data, ctx := s.Push(f)
	if len(data) != 1500 || ctx == nil {
		t.Fatal("unbounded capture")
	}
	s.Reset()
	if ctx.Err() == nil || s.Threshold != 1 {
		t.Fatal("invalid reset")
	}
}
