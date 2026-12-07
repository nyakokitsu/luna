package main

import "testing"

func TestDecoderEOS(t *testing.T) {
	var e decoderEvents
	e.Write([]byte("...EOS: end"))
	e.Write([]byte(" of stream, role=Single"))
	if !e.eos {
		t.Fatal("missed split EOS")
	}
}
