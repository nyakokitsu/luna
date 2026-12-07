package main

import (
	"bytes"
	"encoding/binary"
	"encoding/json"
	"testing"
)

func TestNativeCoverPaletteUsesAlbumHueAndLeavesVoicePreset(t *testing.T) {
	cfg := []byte(`{"polar_shining":{"band_count":15},"tts_bounce":{"sound_factor":100}}`)
	state := paletteInt(nil, 1, 0)
	state = paletteBytes(state, 2, cfg)
	state = paletteInt(state, 5, 1)
	body := paletteInt(paletteBytes(nil, 252, paletteBytes(nil, 3, state)), 253, 201)
	fr := append(binary.LittleEndian.AppendUint32(nil, uint32(len(body))), body...)
	s, err := readPanelPreset(bytes.NewReader(fr))
	if err != nil || s.external {
		t.Fatal(s, err)
	}
	rgb := [3]float64{.1, .4, .4}
	out, err := paletteRequest(s, &rgb)
	if err != nil {
		t.Fatal(err)
	}
	sig := directiveBytes(directiveBytes(out[4:], 252), 4)
	var configured map[string]json.RawMessage
	if err := json.Unmarshal(directiveBytes(sig, 1), &configured); err != nil {
		t.Fatal(err)
	}
	if string(configured["tts_bounce"]) != `{"sound_factor":100}` {
		t.Fatal(string(configured["tts_bounce"]))
	}
	if !bytes.Contains(configured["polar_shining"], []byte(`"first":180,"second":180`)) || !bytes.Contains(configured["polar_shining"], []byte(`"band_count":15`)) {
		t.Fatal(string(configured["polar_shining"]))
	}
	clear, err := paletteRequest(s, nil)
	if err != nil || !bytes.Equal(directiveBytes(directiveBytes(clear[4:], 252), 4), []byte{10, 0, 18, 0, 26, 0, 32, 1}) {
		t.Fatalf("release: %x %v", clear, err)
	}
	for _, rgb := range [][3]float64{{0, 0, 0}, {.5, .49, .5}} {
		if _, _, ok := artworkHue(rgb); ok {
			t.Fatalf("neutral cover %v assigned arbitrary hue", rgb)
		}
	}
	if _, err := readPanelPreset(bytes.NewReader(fr[:len(fr)-1])); err == nil {
		t.Fatal("accepted truncated state")
	}
}

func TestPaletteDoesNotReleaseAnotherPlugin(t *testing.T) {
	t.Setenv("LUNA_PLUGIN_ID", "example.music")
	s := panelPreset{external: true, polar: map[string]json.RawMessage{albumPresetMarker: json.RawMessage(`"another.plugin"`)}}
	if s.ours() {
		t.Fatal("claimed another plugin's palette")
	}
	delete(s.polar, albumPresetMarker)
	s.polar["full_music_album_palette"] = json.RawMessage("true")
	if s.ours() {
		t.Fatal("claimed pre-ABI palette")
	}
	t.Setenv("LUNA_PLUGIN_ID", "airplay.music-light")
	if !s.ours() {
		t.Fatal("lost pre-ABI palette")
	}
}
