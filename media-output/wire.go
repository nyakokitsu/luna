package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"io"
	"os"
	"syscall"
	"time"
)

const quasarDir = "/system/vendor/quasar"

func directiveBytes(data []byte, field uint64) []byte {
	for len(data) > 0 {
		tag, n := binary.Uvarint(data)
		if n <= 0 || tag == 0 {
			return nil
		}
		data = data[n:]
		switch tag & 7 {
		case 0:
			_, n = binary.Uvarint(data)
			if n <= 0 {
				return nil
			}
			data = data[n:]
		case 2:
			size, n := binary.Uvarint(data)
			if n <= 0 || size > uint64(len(data)-n) {
				return nil
			}
			data = data[n:]
			if tag>>3 == field {
				return data[:size]
			}
			data = data[size:]
		case 1:
			if len(data) < 8 {
				return nil
			}
			data = data[8:]
		case 5:
			if len(data) < 4 {
				return nil
			}
			data = data[4:]
		default:
			return nil
		}
	}
	return nil
}

type logCursor struct {
	info   os.FileInfo
	offset int64
}

// Read only newly completed lines; when the file rolls over or shrinks, scan
// a bounded tail. Event timestamps exclude history from previous songs.
func (c *logCursor) read(path string, visit func([]byte)) bool {
	f, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NONBLOCK|syscall.O_NOFOLLOW, 0)
	if err != nil {
		return false
	}
	defer f.Close()
	info, err := f.Stat()
	if err != nil || !info.Mode().IsRegular() {
		return false
	}
	if c.info == nil || !os.SameFile(c.info, info) || info.Size() < c.offset {
		c.offset = 0
	}
	c.info = info
	if c.offset == info.Size() {
		return true
	}
	const maxRead = 64 << 10
	start := max(c.offset, info.Size()-maxRead)
	b, err := io.ReadAll(io.NewSectionReader(f, start, info.Size()-start))
	if err != nil {
		return false
	}
	end := bytes.LastIndexByte(b, '\n') + 1
	clipped := start > c.offset
	c.offset = start + int64(end)
	b = b[:end]
	if clipped {
		_, b, _ = bytes.Cut(b, []byte{'\n'})
	}
	for len(b) > 0 {
		var line []byte
		line, b, _ = bytes.Cut(b, []byte{'\n'})
		visit(line)
	}
	return true
}

func waitFor(ctx context.Context, d time.Duration) bool {
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-t.C:
		return true
	}
}
