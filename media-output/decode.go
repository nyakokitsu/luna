package main

import (
	"bytes"
	"context"
	"errors"
	"io"
	"os"
	"os/exec"
	"syscall"
	"time"
)

// This Quasar utility may exit successfully without decoding the stream.
// Keep only the EOS flag and enough bytes to match a marker split across writes.
type decoderEvents struct {
	tail []byte
	eos  bool
}

func (e *decoderEvents) Write(p []byte) (int, error) {
	const marker = "EOS: end of stream"
	if !e.eos {
		b := append(e.tail, p...)
		e.eos = bytes.Contains(b, []byte(marker))
		e.tail = append(e.tail[:0], b[max(0, len(b)-len(marker)+1):]...)
	}
	return len(p), nil
}

// Probe the first quarter second before committing to a decoder. Never replay a
// prefix through the fallback after the consumer has received PCM.
func decode(ctx context.Context, file *os.File, out io.Writer) error {
	info, err := file.Stat()
	if err != nil || !info.Mode().IsRegular() || info.Size() < 1 || info.Size() > 32<<20 {
		return errors.New("invalid recording fd")
	}
	var failures []error
	for _, backend := range []string{"maind", "mpg123", "firmware"} {
		sent, err := decodeAttempt(ctx, file, out, backend)
		if sent || err == nil || ctx.Err() != nil {
			return err
		}
		failures = append(failures, err)
	}
	return errors.Join(failures...)
}

const firmwareGST = quasarDir + "/libs/libquasar_gstreamer.so"

func decodeAttempt(parent context.Context, file *os.File, out io.Writer, backend string) (bool, error) {
	ctx, cancel := context.WithCancel(parent)
	defer cancel()
	r, w, err := os.Pipe()
	if err != nil {
		return false, err
	}
	defer r.Close()
	var cmd *exec.Cmd
	var events decoderEvents
	switch backend {
	case "mpg123":
		cmd = exec.CommandContext(ctx, "mpg123", "-q", "--stereo", "-r", "48000", "-e", "s16", "-s", "/proc/self/fd/3")
		cmd.Stdout = w
		cmd.Env = audioEnv()
		cmd.ExtraFiles = []*os.File{file}
	case "firmware":
		path, err := firmwareHelper(firmwareGST)
		if err != nil {
			w.Close()
			return false, err
		}
		cmd = exec.CommandContext(ctx, path, "decode-firmware")
	default:
		const pipeline = "filesrc location=/proc/self/fd/3 ! decodebin ! audioconvert ! audioresample ! audio/x-raw,format=S16LE,layout=interleaved,channels=2,rate=48000 ! fdsink fd=4 sync=false"
		cmd = exec.CommandContext(ctx, quasarDir+"/maind", "--gst-launch", pipeline)
	}
	if backend != "mpg123" {
		cmd.Dir = quasarDir
		cmd.Env = []string{"PATH=/usr/bin:/bin", "LD_LIBRARY_PATH=" + quasarDir + ":" + quasarDir + "/libs"}
		cmd.Stdout = &events
		cmd.ExtraFiles = []*os.File{file, w}
	}
	cmd.Stderr = &events
	cmd.SysProcAttr = &syscall.SysProcAttr{Pdeathsig: syscall.SIGKILL}
	err = cmd.Start()
	w.Close()
	if err != nil {
		return false, err
	}
	prefix := make([]byte, 48000)
	// Some firmware accepts --gst-launch but never produces a frame. Bound
	// preparation, then let the consumer control backpressure after the prefix.
	_ = r.SetReadDeadline(time.Now().Add(time.Minute))
	n, readErr := io.ReadFull(r, prefix)
	_ = r.SetReadDeadline(time.Time{})
	sent := false
	if n > 0 && (readErr == nil || readErr == io.ErrUnexpectedEOF) {
		sent = true
		_, err = io.Copy(out, io.MultiReader(bytes.NewReader(prefix[:n]), r))
	} else {
		err = readErr
	}
	if err != nil {
		cancel()
	}
	r.Close()
	exit := cmd.Wait()
	if err != nil {
		return sent, err
	}
	if exit != nil {
		return sent, exit
	}
	if backend == "maind" && !events.eos {
		return sent, errors.New("missing decoder EOS")
	}
	return sent, nil
}
