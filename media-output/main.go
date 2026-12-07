// Local media output for trusted binary plugins. All file input is inherited;
// the helper never opens a caller-supplied path or connects to a supplied URL.
package main

import (
	"bufio"
	"context"
	"debug/elf"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"regexp"
	"strconv"
	"syscall"
	"time"
)

type event struct {
	State    string `json:"state"`
	Position int64  `json:"position_ms"`
	Final    bool   `json:"final,omitempty"`
}

var numeric = regexp.MustCompile(`^[0-9]{1,20}$`)

func pcmPath() (string, error) {
	path, e := exec.LookPath("aplay")
	if e != nil {
		return "", e
	}
	return firmwareHelper(path)
}

func firmwareHelper(path string) (string, error) {
	f, e := elf.Open(path)
	if e != nil {
		return "", e
	}
	defer f.Close()
	var abi string
	switch f.Machine {
	case elf.EM_ARM:
		abi = "armhf"
	case elf.EM_AARCH64:
		abi = "arm64"
	default:
		return "", errors.New("unsupported firmware ABI")
	}
	self, e := os.Executable()
	if e != nil {
		return "", e
	}
	return exec.LookPath(filepath.Join(filepath.Dir(self), "luna-pcm-"+abi))
}

// The model is set by the YAM package build. Mini 1's aplay uses unversioned
// ALSA parameters with a library that exports both generations of that API.
var mediaTarget string

func immediatePCM() (string, []string, error) {
	if mediaTarget == "yandexmini" {
		path, err := firmwareHelper(quasarDir + "/libs/libasound.so.2")
		return path, []string{path, "now"}, err
	}
	path, err := exec.LookPath("aplay")
	return path, []string{path, "-q", "-D", "default", "-t", "raw", "-f", "S16_LE", "-c", "2", "-r", "48000"}, err
}

func stateLock() (*os.File, error) {
	dir := os.Getenv("LUNA_PLUGIN_STATE")
	if !filepath.IsAbs(dir) {
		return nil, errors.New("missing plugin state directory")
	}
	f, e := os.OpenFile(filepath.Join(dir, "luna-media.lock"), os.O_CREATE|os.O_RDWR|syscall.O_NOFOLLOW, 0600)
	if e != nil {
		return nil, e
	}
	if e = syscall.Flock(int(f.Fd()), syscall.LOCK_EX|syscall.LOCK_NB); e != nil {
		f.Close()
		return nil, e
	}
	return f, nil
}
func track(parent context.Context, args []string) error {
	if len(args) != 3 || !numeric.MatchString(args[0]) {
		return errors.New("track ID offset_ms duration_ms required")
	}
	offset, e := strconv.ParseInt(args[1], 10, 64)
	duration, de := strconv.ParseInt(args[2], 10, 64)
	if e != nil || de != nil || offset < 0 || duration <= offset || duration > 1200000 {
		return errors.New("invalid track position")
	}
	lock, e := stateLock()
	if e != nil {
		return e
	}
	defer lock.Close()
	recoverNative()
	file := os.NewFile(3, "recording")
	if file == nil {
		return errors.New("missing recording fd")
	}
	defer file.Close()
	ctx, cancel := context.WithTimeout(parent, time.Duration(duration-offset)*time.Millisecond+30*time.Second)
	defer cancel()
	type start struct {
		At      int64 `json:"at_unix_ns"`
		Clocked bool  `json:"clocked"`
	}
	launch := make(chan start, 1)
	go func() {
		defer cancel()
		reader := bufio.NewScanner(os.Stdin)
		reader.Buffer(make([]byte, 256), 1024)
		if reader.Scan() {
			var v start
			if json.Unmarshal(reader.Bytes(), &v) != nil {
				return
			}
			launch <- v
			reader.Scan()
		}
	}()
	pos, length := time.Duration(offset)*time.Millisecond, time.Duration(duration)*time.Millisecond
	s, e := prepareNative(ctx, args[0], file, pos, length)
	if e != nil {
		return e
	}
	enc := json.NewEncoder(os.Stdout)
	if e = enc.Encode(event{State: "ready", Position: offset}); e != nil {
		s.close()
		return e
	}
	s.started = func(p time.Duration) {
		if enc.Encode(event{State: "playing", Position: p.Milliseconds()}) != nil {
			cancel()
		}
	}
	select {
	case <-ctx.Done():
		e = ctx.Err()
	case req := <-launch:
		at := time.Now()
		if req.At != 0 {
			at = time.Unix(0, req.At)
		}
		if time.Until(at) > 3*time.Second {
			e = errors.New("invalid launch time")
			break
		}
		if req.Clocked {
			params, _ := os.ReadFile("/proc/asound/card0/pcm0p/sub0/hw_params")
			at = at.Add(-musicBufferTime(string(params)))
		}
		e = s.play(ctx, at, pos, length)
	}
	s.close()
	state := "failed"
	switch {
	case e == nil:
		state = "ended"
	case ctx.Err() != nil || errors.Is(e, errMusicSuperseded):
		state = "stopped"
	}
	return enc.Encode(event{state, s.last.Milliseconds(), s.final})
}
func paletteSession(ctx context.Context) error {
	if ownerTag() == "" {
		return errors.New("missing plugin identity")
	}
	p := discoverPalette()
	if p == nil {
		return errors.New("music palette unavailable")
	}
	var lock net.Listener
	var guard *exec.Cmd
	var guardInput io.WriteCloser
	release := func() {
		if lock != nil {
			p.nextCheck = time.Time{}
			e := p.update(context.Background(), nil)
			if guard != nil {
				if e == nil {
					_, _ = guardInput.Write([]byte{1})
				}
				guardInput.Close()
				_ = guard.Wait()
				guard = nil
			}
			lock.Close()
			lock = nil
		}
	}
	defer release()
	go func() { <-ctx.Done(); os.Stdin.Close() }()
	sc := bufio.NewScanner(os.Stdin)
	sc.Buffer(make([]byte, 256), 1024)
	out := json.NewEncoder(os.Stdout)
	for sc.Scan() {
		var values []float64
		if e := json.Unmarshal(sc.Bytes(), &values); e != nil {
			return e
		}
		var rgb *[3]float64
		if values != nil {
			if len(values) != 3 {
				return errors.New("expected three RGB components")
			}
			rgb = (*[3]float64)(values)
		}
		if rgb != nil {
			for _, v := range rgb {
				if v < 0 || v > 1 {
					return errors.New("RGB outside 0..1")
				}
			}
		}
		if lock == nil {
			lock, _ = net.Listen("unix", "@luna-native-music-palette")
			if lock != nil {
				var e error
				guard, guardInput, e = startPaletteGuard(lock)
				if e != nil {
					lock.Close()
					lock = nil
					return e
				}
			}
		}
		ok := false
		if lock != nil {
			e := p.update(ctx, rgb)
			ok = e == nil && p.active
			if !ok {
				release()
			}
		}
		if e := out.Encode(ok); e != nil {
			return e
		}
	}
	return sc.Err()
}
func run(ctx context.Context, a []string) error {
	if len(a) == 0 {
		return errors.New("media operation required")
	}
	switch a[0] {
	case "--guard-palette":
		guardPalette()
		return nil
	case "--guard-native-music":
		if len(a) != 2 {
			return errors.New("invalid guard")
		}
		guardNative(a[1])
		return nil
	case "decode":
		f := os.NewFile(3, "recording")
		if f == nil {
			return errors.New("missing recording fd")
		}
		defer f.Close()
		return decode(ctx, f, os.Stdout)
	case "pcm-now":
		path, args, e := immediatePCM()
		if e != nil {
			return e
		}
		return syscall.Exec(path, args, audioEnv())
	case "capabilities":
		_, _, immediate := immediatePCM()
		_, maind := exec.LookPath(quasarDir + "/maind")
		_, mpg := exec.LookPath("mpg123")
		_, library := firmwareHelper(firmwareGST)
		_, n := musicAddress()
		_, p := pcmPath()
		return json.NewEncoder(os.Stdout).Encode(map[string]any{"api": 1, "decode": maind == nil || mpg == nil || library == nil, "pcm_now": immediate == nil, "native_configured": n == nil, "clocked_pcm": p == nil, "music_palette_configured": discoverPalette() != nil})
	case "track":
		return track(ctx, a[1:])
	case "recover":
		l, e := stateLock()
		if e != nil {
			return e
		}
		defer l.Close()
		recoverNative()
		// Clear an acknowledged palette left by an earlier ABI or reboot,
		// only if there is no living holder and the firmware marker is ours.
		if p := discoverPalette(); p != nil && ownerTag() != "" {
			lock, err := net.Listen("unix", "@luna-native-music-palette")
			if err == nil {
				defer lock.Close()
				return p.update(ctx, nil)
			}
		}
		return nil
	case "palette":
		return paletteSession(ctx)
	case "pcm":
		if len(a) != 2 {
			return errors.New("monotonic deadline required")
		}
		if a[1] != "prepare" {
			if _, e := strconv.ParseInt(a[1], 10, 64); e != nil {
				return e
			}
		}
		p, e := pcmPath()
		if e != nil {
			return e
		}
		args := []string{p, a[1]}
		if a[1] == "prepare" {
			// Some firmware ALSA libraries print banners to stdout even when
			// loaded. Reserve the client's reply pipe before exec loads them.
			fd, err := syscall.Dup(syscall.Stdout)
			if err != nil {
				return err
			}
			defer syscall.Close(fd)
			if err = syscall.Dup3(syscall.Stderr, syscall.Stdout, 0); err != nil {
				return err
			}
			args = append(args, strconv.Itoa(fd))
		}
		return syscall.Exec(p, args, audioEnv())
	}
	return fmt.Errorf("unknown media operation %q", a[0])
}
func main() {
	ctx, cancel := signal.NotifyContext(context.Background(), syscall.SIGTERM, os.Interrupt)
	defer cancel()
	if e := run(ctx, os.Args[1:]); e != nil {
		fmt.Fprintln(os.Stderr, e)
		os.Exit(1)
	}
}

func audioEnv() []string {
	return []string{"PATH=" + os.Getenv("PATH"), "LD_LIBRARY_PATH=" + quasarDir + "/libs", "LANG=C"}
}
