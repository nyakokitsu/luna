package main

import (
	"context"
	"errors"
	"io"
	"net"
	"os"
	"os/exec"
	"syscall"
	"time"
)

// Keep the lease lock alive through cleanup even when Luna kills the entire
// plugin process group. This process serves no requests and exits on pipe EOF.
func startPaletteGuard(lock net.Listener) (*exec.Cmd, io.WriteCloser, error) {
	listener, ok := lock.(*net.UnixListener)
	if !ok {
		return nil, nil, errors.New("invalid palette lease")
	}
	fd, e := listener.File()
	if e != nil {
		return nil, nil, e
	}
	defer fd.Close()
	exe, e := os.Executable()
	if e != nil {
		return nil, nil, e
	}
	cmd := exec.Command(exe, "--guard-palette")
	cmd.ExtraFiles = []*os.File{fd}
	cmd.Env = []string{"LUNA_PLUGIN_ID=" + ownerTag()}
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	input, e := cmd.StdinPipe()
	if e != nil {
		return nil, nil, e
	}
	if e = cmd.Start(); e != nil {
		input.Close()
		return nil, nil, e
	}
	return cmd, input, nil
}
func guardPalette() {
	var marker [1]byte
	_, e := io.ReadFull(os.Stdin, marker[:])
	if e == nil && marker[0] == 1 {
		return
	}
	p := discoverPalette()
	if p == nil || ownerTag() == "" {
		return
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	_ = p.update(ctx, nil)
}
