package main

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestNativeEndRequiresCurrentStream(t *testing.T) {
	start := time.Now().Add(-2 * time.Second)
	line := func(stamp time.Time, stream, event string) string {
		return fmt.Sprintf("[1:9] [%s] [info] [audio stream=%s mark=m] Notification: %s\n", stamp.Format("2006-01-02 15:04:05.000"), stream, event)
	}
	for _, tc := range []struct {
		name, previous, current string
		want                    bool
	}{
		{"matching end after rotation", line(start.Add(time.Second), "own", "End"), "", true},
		{"superseded by another stream", "", line(start, "own", "Stopped") + line(start, "other", "End"), false},
		{"ignore older end", line(start.Add(-time.Millisecond), "own", "End"), "", false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "mediad.log")
			for name, data := range map[string]string{path: tc.current, path + ".1": tc.previous} {
				if e := os.WriteFile(name, []byte(data), 0600); e != nil {
					t.Fatal(e)
				}
			}
			ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
			defer cancel()
			if got := musicEnded(ctx, path, "own", start); got != tc.want {
				t.Fatalf("musicEnded = %t, want %t", got, tc.want)
			}
		})
	}
}

func TestStoppedWithStaleProgressRequiresTimelyOwnEnd(t *testing.T) {
	// Station 2 reported STOP at 6760 ms, without another position tick
	// between the seek and the natural end of the 9064 ms recording.
	start := time.Now().Add(-2678 * time.Millisecond)
	song := nativeSong{id: "own", start: start, last: 6760 * time.Millisecond}
	remaining := 2304 * time.Millisecond
	for _, tc := range []struct {
		name, id string
		after    time.Duration
		want     bool
	}{
		{"natural end", "own", remaining, true},
		{"early end delivered late", "own", 100 * time.Millisecond, false},
		{"another stream ended", "other", remaining, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			path := filepath.Join(t.TempDir(), "mediad.log")
			line := fmt.Sprintf("[1:9] [%s] [audio stream=%s mark=m] Notification: End\n", start.Add(tc.after).Format("2006-01-02 15:04:05.000"), tc.id)
			if err := os.WriteFile(path, []byte(line), 0600); err != nil {
				t.Fatal(err)
			}
			ctx, cancel := context.WithTimeout(context.Background(), 100*time.Millisecond)
			defer cancel()
			if got := song.endedAfterStop(ctx, path, remaining); got != tc.want {
				t.Fatalf("ended=%t, want %t", got, tc.want)
			}
		})
	}
}
