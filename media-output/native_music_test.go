package main

import (
	"testing"
	"time"
)

func TestNativeEventsBelongToTheirStream(t *testing.T) {
	message := func(player, stream string, kind, state uint64) []byte {
		desc := paletteBytes(paletteBytes(nil, 2, []byte(player)), 3, []byte(stream))
		audio := paletteInt(nil, 28, 18684)
		payload := paletteInt(paletteInt(nil, 1, kind), 2, state)
		payload = paletteBytes(paletteBytes(payload, 3, audio), 4, desc)
		return paletteInt(paletteBytes(nil, 252, payload), 253, 127)
	}
	if got := nativeEvent(message(nativeOwner, "own", 2, 3), nativeOwner, "own"); got != (mediaEvent{3, 18684 * time.Millisecond}) {
		t.Fatal(got)
	}
	for _, b := range [][]byte{message("stock", "own", 1, 3), message(nativeOwner, "old", 1, 5), message(nativeOwner, "own", 5, 4), {0xff}, {0x12, 255}} {
		if v := nativeEvent(b, nativeOwner, "own"); v.state != 0 {
			t.Fatal(v)
		}
	}
}
func TestNativeMixerBufferTime(t *testing.T) {
	for _, tc := range []struct {
		params string
		want   time.Duration
	}{{"rate: 48000 (48000/1)\nbuffer_size: 7680\n", 160 * time.Millisecond}, {"rate: 48000 (48000/1)\nperiod_size: 960\nbuffer_size: 7680\n", 120 * time.Millisecond}, {"closed", 0}, {"rate: 0\nbuffer_size: 7680", 0}, {"rate: 48000\nbuffer_size: 2000000", 0}} {
		if got := musicBufferTime(tc.params); got != tc.want {
			t.Fatal(got)
		}
	}
}
