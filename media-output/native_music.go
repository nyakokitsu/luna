package main

import (
	"bufio"
	"context"
	"crypto/rand"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"

	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"
)

const nativeOwner = "luna-local-media"

var errMusicSuperseded = errors.New("native replacement superseded")

type mediaEvent struct {
	state uint64
	pos   time.Duration
}
type nativeSong struct {
	net.Conn
	reader     *bufio.Reader
	id         string
	owner      string
	server     *http.Server
	fetched    chan struct{}
	last       time.Duration
	start      time.Time
	final      bool
	guard      *exec.Cmd
	guardInput io.WriteCloser
	started    func(time.Duration)
}

func musicAddress() (string, error) {
	var cfg struct {
		Client struct {
			Port uint16 `json:"port"`
		} `json:"audioclient"`
	}
	b, e := os.ReadFile(quasarDir + "/quasar.cfg")
	if e != nil {
		return "", e
	}
	if json.Unmarshal(b, &cfg) != nil || cfg.Client.Port == 0 {
		return "", errors.New("native music service not configured")
	}
	return net.JoinHostPort("127.0.0.1", strconv.Itoa(int(cfg.Client.Port))), nil
}
func mediaConnect(ctx context.Context, id string) (*nativeSong, error) {
	addr, e := musicAddress()
	if e != nil {
		return nil, e
	}
	dial := net.Dialer{Timeout: time.Second}
	c, e := dial.DialContext(ctx, "tcp4", addr)
	if e != nil {
		return nil, e
	}
	return &nativeSong{Conn: c, reader: bufio.NewReader(c), id: id, owner: nativeOwner}, nil
}
func (s *nativeSong) send(payload []byte) error {
	desc := paletteInt(nil, 1, 1)
	desc = paletteBytes(desc, 2, []byte(s.owner))
	desc = paletteBytes(desc, 3, []byte(s.id))
	body := paletteInt(paletteBytes(nil, 252, paletteBytes(payload, 22, desc)), 253, 8)
	s.SetWriteDeadline(time.Now().Add(time.Second))
	_, e := s.Write(append(binary.LittleEndian.AppendUint32(nil, uint32(len(body))), body...))
	return e
}

// Quasar's descriptors also carry fixed32/64 fields not used for transport.
func musicUint(b []byte, field uint64) uint64 {
	for len(b) > 0 {
		tag, n := binary.Uvarint(b)
		if n <= 0 || tag == 0 {
			break
		}
		b = b[n:]
		switch tag & 7 {
		case 0:
			v, n := binary.Uvarint(b)
			if n <= 0 {
				return 0
			}
			if tag>>3 == field {
				return v
			}
			b = b[n:]
		case 2:
			v, n := binary.Uvarint(b)
			if n <= 0 || v > uint64(len(b)-n) {
				return 0
			}
			b = b[n+int(v):]
		case 1:
			if len(b) < 8 {
				return 0
			}
			b = b[8:]
		case 5:
			if len(b) < 4 {
				return 0
			}
			b = b[4:]
		default:
			return 0
		}
	}
	return 0
}
func nativeEvent(frame []byte, owner, id string) mediaEvent {
	if musicUint(frame, 253) != 127 {
		return mediaEvent{}
	}
	body := directiveBytes(frame, 252)
	kind := musicUint(body, 1)
	if kind != 1 && kind != 2 {
		return mediaEvent{}
	}
	desc := directiveBytes(body, 4)
	if string(directiveBytes(desc, 2)) != owner || string(directiveBytes(desc, 3)) != id {
		return mediaEvent{}
	}
	pos := musicUint(directiveBytes(body, 3), 28)
	if pos > 20*60*1000 {
		return mediaEvent{}
	}
	return mediaEvent{musicUint(body, 2), time.Duration(pos) * time.Millisecond}
}
func (s *nativeSong) event() (mediaEvent, error) {
	for {
		var head [4]byte
		if _, e := io.ReadFull(s.reader, head[:]); e != nil {
			return mediaEvent{}, e
		}
		n := binary.LittleEndian.Uint32(head[:])
		if n == 0 || n > 512<<10 {
			return mediaEvent{}, errors.New("invalid music event size")
		}
		b := make([]byte, n)
		if _, e := io.ReadFull(s.reader, b); e != nil {
			return mediaEvent{}, e
		}
		v := nativeEvent(b, s.owner, s.id)
		if v.state != 0 {
			return v, nil
		}
	}
}
func pauseOwned(owner, id string) (mediaEvent, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	s, e := mediaConnect(ctx, id)
	if e != nil {
		return mediaEvent{}, e
	}
	defer s.Conn.Close()
	s.owner = owner
	s.SetReadDeadline(time.Now().Add(1500 * time.Millisecond))
	if e = s.send(paletteBytes(nil, 4, nil)); e != nil {
		return mediaEvent{}, e
	}
	for {
		v, e := s.event()
		if e != nil {
			return mediaEvent{}, e
		}
		if v.state == 4 || v.state == 5 || v.state == 6 {
			return v, nil
		}
	}
}
func guardNative(id string) {
	if len(id) != 32 {
		return
	}
	if _, e := hex.DecodeString(id); e != nil {
		return
	}
	var done [1]byte
	if _, e := io.ReadFull(os.Stdin, done[:]); e != nil || done[0] != 1 {
		_, _ = pauseOwned(nativeOwner, id)
	}
}
func (s *nativeSong) close() {
	if s.server != nil {
		_ = s.server.Close()
	}
	s.Conn.Close()
	if s.guard != nil {
		if !s.final {
			if v, e := pauseOwned(s.owner, s.id); e == nil {
				s.last = max(s.last, v.pos)
				s.final = true
			}
		}
		if s.final {
			_, _ = s.guardInput.Write([]byte{1})
			if path := nativeOwnerFile(); path != "" {
				if b, e := os.ReadFile(path); e == nil && strings.TrimSpace(string(b)) == s.id {
					_ = os.Remove(path)
				}
			}
		}
		s.guardInput.Close()
		_ = s.guard.Wait()
	}
}

func prepareNative(ctx context.Context, trackID string, file *os.File, offset, duration time.Duration) (*nativeSong, error) {
	info, e := file.Stat()
	if e != nil {
		return nil, e
	}
	if !info.Mode().IsRegular() || info.Size() < 1024 || info.Size() > 32<<20 {
		return nil, errors.New("native media size out of range")
	}
	var random [16]byte
	if _, e = rand.Read(random[:]); e != nil {
		return nil, e
	}
	id := hex.EncodeToString(random[:])
	s, e := mediaConnect(ctx, id)
	if e != nil {
		return nil, e
	}
	ok := false
	defer func() {
		if !ok {
			s.close()
		}
	}()
	exe, e := os.Executable()
	if e != nil {
		return nil, e
	}
	guard := exec.Command(exe, "--guard-native-music", id)
	guard.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	guard.Env = []string{"PATH=/usr/bin:/bin"}
	in, e := guard.StdinPipe()
	if e != nil {
		return nil, e
	}
	if e = guard.Start(); e != nil {
		in.Close()
		return nil, e
	}
	s.guard, s.guardInput = guard, in
	l, e := net.Listen("tcp4", "127.0.0.1:0")
	if e != nil {
		return nil, e
	}
	path := "/" + id + ".mp3"
	s.fetched = make(chan struct{}, 1)
	s.server = &http.Server{ReadHeaderTimeout: 2 * time.Second, IdleTimeout: 10 * time.Second, Handler: http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != path || (r.Method != "GET" && r.Method != "HEAD") {
			http.NotFound(w, r)
			return
		}
		if r.Method == "GET" {
			select {
			case s.fetched <- struct{}{}:
			default:
			}
		}
		w.Header().Set("Content-Type", "audio/mpeg")
		http.ServeContent(w, r, "track.mp3", time.Time{}, io.NewSectionReader(file, 0, info.Size()))
	})}
	go s.server.Serve(l)
	audio := paletteBytes(nil, 1, []byte(trackID))
	audio = paletteBytes(audio, 2, []byte("http://"+l.Addr().String()+path))
	audio = paletteInt(audio, 3, uint64(offset.Milliseconds()))
	audio = paletteInt(audio, 4, 1)
	audio = paletteInt(audio, 6, uint64((duration+time.Second-1)/time.Second))
	audio = paletteInt(audio, 11, 1)
	audio = paletteInt(audio, 19, 1)
	audio = paletteBytes(audio, 20, []byte("Track"))
	if e = rememberNative(id); e != nil {
		return nil, e
	}
	if e = s.send(paletteBytes(nil, 1, audio)); e != nil {
		return nil, e
	}
	select {
	case <-s.fetched:
	case <-time.After(5 * time.Second):
		return nil, errors.New("native player did not request recording")
	case <-ctx.Done():
		return nil, ctx.Err()
	}
	s.last = offset
	ok = true
	return s, nil
}
func (s *nativeSong) play(ctx context.Context, when time.Time, offset, duration time.Duration) error {
	if d := time.Until(when); d > 0 && !waitFor(ctx, d) {
		return ctx.Err()
	}
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if e := s.send(paletteInt(nil, 5, 1)); e != nil {
		return e
	}
	for ctx.Err() == nil {
		s.SetReadDeadline(time.Now().Add(7 * time.Second))
		done := make(chan struct{})
		undo := context.AfterFunc(ctx, func() { s.SetReadDeadline(time.Now()); close(done) })
		v, e := s.event()
		if !undo() {
			<-done
		}
		if e != nil {
			return e
		}
		switch v.state {
		case 3:
			if s.start.IsZero() {
				s.start = time.Now()
				if s.started != nil {
					s.started(v.pos)
				}
				if (v.pos - offset).Abs() > 2*time.Second {
					return errors.New("native seek mismatch")
				}
			}
			s.last = max(s.last, v.pos)
		case 4, 5:
			s.last = max(s.last, v.pos)
			s.final = true
			if v.state == 5 && s.endedAfterStop(ctx, "/data/quasar/daemons_logs/mediad.log", duration-offset) {
				return nil
			}
			return errMusicSuperseded
		case 6:
			s.last = max(s.last, v.pos)
			s.final = true
			if s.start.IsZero() || time.Since(s.start)+2*time.Second < duration-offset {
				return errors.New("premature native end")
			}
			return nil
		case 7:
			return errors.New("native player failed")
		}
	}
	return ctx.Err()
}

// Close a possible orphan after a simultaneous stop of the service and its helper.
func nativeOwnerFile() string {
	state := os.Getenv("LUNA_PLUGIN_STATE")
	if state == "" {
		return ""
	}
	return filepath.Join(state, "luna-media-owner")
}
func rememberNative(id string) error {
	path := nativeOwnerFile()
	if path == "" {
		return nil
	}
	tmp, e := os.CreateTemp(filepath.Dir(path), ".native-music-")
	if e != nil {
		return e
	}
	defer os.Remove(tmp.Name())
	_, e = fmt.Fprintln(tmp, id)
	if ec := tmp.Close(); e == nil {
		e = ec
	}
	if e == nil {
		e = os.Rename(tmp.Name(), path)
	}
	return e
}

// The common deadline is the output time, not the time to enqueue a track.
// Two periods of the negotiated buffer are not part of the measured lead
// on Station 2 (verified against the other members' decoded PCM).
func musicBufferTime(params string) time.Duration {
	var rate, frames, period int64
	for _, line := range strings.Split(params, "\n") {
		k, v, ok := strings.Cut(line, ":")
		if !ok {
			continue
		}
		parts := strings.Fields(v)
		if len(parts) == 0 {
			continue
		}
		switch k {
		case "rate":
			rate, _ = strconv.ParseInt(parts[0], 10, 32)
		case "buffer_size":
			frames, _ = strconv.ParseInt(parts[0], 10, 32)
		case "period_size":
			period, _ = strconv.ParseInt(parts[0], 10, 32)
		}
	}
	if rate < 22050 || rate > 192000 || frames <= 0 {
		return 0
	}
	if period > 0 && 2*period < frames {
		frames -= 2 * period
	}
	d := time.Duration(frames) * time.Second / time.Duration(rate)
	if d > 300*time.Millisecond {
		return 0
	}
	return d
}

func recoverNative() {
	p := nativeOwnerFile()
	if p == "" {
		return
	}
	// Before the output ABI, Full Music kept its own scoped marker in the
	// same plugin state directory. Consume only that owner's previous schema.
	if ownerTag() == "airplay.music-light" {
		recoverMarker(filepath.Join(filepath.Dir(p), "native-music-owner"), "full-music-local")
	}
	recoverMarker(p, nativeOwner)
}
func recoverMarker(p, owner string) {
	b, e := os.ReadFile(p)
	id := strings.TrimSpace(string(b))
	if e == nil && len(id) == 32 {
		if _, e = hex.DecodeString(id); e == nil {
			if _, e = pauseOwned(owner, id); e == nil {
				_ = os.Remove(p)
			}
		}
	}
}
