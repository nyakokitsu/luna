package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net"
	"os"
	"strconv"
	"time"
)

// Quasar's spectrogram_animation service renders native music. Leave the voice
// presets untouched. Only take over a LOCAL top-panel palette; another external
// controller (e.g. a stereo leader) retains ownership. Empty strings hand it back
// to the current local settings, including changes made while music was playing.
const albumPresetMarker = "luna_music_palette_owner"

func ownerTag() string { return os.Getenv("LUNA_PLUGIN_ID") }

const paletteFrameLimit = 128 << 10

type stationPalette struct {
	addr      string
	active    bool
	desired   *[3]float64
	nextCheck time.Time
}

func discoverPalette() *stationPalette {
	var cfg struct {
		Service struct {
			Port uint16 `json:"port"`
		} `json:"spectrogram_animation"`
	}
	b, err := os.ReadFile("/system/vendor/quasar/quasar.cfg")
	if err != nil || json.Unmarshal(b, &cfg) != nil || cfg.Service.Port == 0 {
		return nil
	}
	return &stationPalette{addr: net.JoinHostPort("127.0.0.1", strconv.Itoa(int(cfg.Service.Port)))}
}

func paletteBytes(out []byte, field uint64, value []byte) []byte {
	out = binary.AppendUvarint(out, field<<3|2)
	out = binary.AppendUvarint(out, uint64(len(value)))
	return append(out, value...)
}
func paletteInt(out []byte, field, value uint64) []byte {
	return binary.AppendUvarint(binary.AppendUvarint(out, field<<3), value)
}

// Walk only varints and length-delimited fields used in the palette protocol.
func paletteFields(b []byte, visit func(uint64, uint64, []byte)) error {
	for len(b) > 0 {
		tag, n := binary.Uvarint(b)
		if n <= 0 || tag>>3 == 0 {
			return errors.New("invalid palette field")
		}
		b = b[n:]
		v, n := binary.Uvarint(b)
		if n <= 0 {
			return errors.New("truncated palette field")
		}
		b = b[n:]
		switch tag & 7 {
		case 0:
			visit(tag>>3, v, nil)
		case 2:
			if v > uint64(len(b)) {
				return io.ErrUnexpectedEOF
			}
			visit(tag>>3, 0, b[:v])
			b = b[v:]
		default:
			return errors.New("unknown palette wire type")
		}
	}
	return nil
}

type panelPreset struct {
	external bool
	configs  map[string]json.RawMessage
	polar    map[string]json.RawMessage
}

func (s panelPreset) ours() bool {
	if _, present := s.polar[albumPresetMarker]; !present && s.external && ownerTag() == "airplay.music-light" {
		return string(s.polar["full_music_album_palette"]) == "true"
	}
	var owner string
	return s.external && json.Unmarshal(s.polar[albumPresetMarker], &owner) == nil && owner != "" && owner == ownerTag()
}
func readPanelPreset(r io.Reader) (panelPreset, error) {
	var size uint32
	if err := binary.Read(r, binary.LittleEndian, &size); err != nil {
		return panelPreset{}, err
	}
	if size == 0 || size > paletteFrameLimit {
		return panelPreset{}, errors.New("invalid palette frame size")
	}
	buf := make([]byte, size)
	if _, err := io.ReadFull(r, buf); err != nil {
		return panelPreset{}, err
	}
	var kind uint64
	var body []byte
	err := paletteFields(buf, func(k, v uint64, b []byte) {
		switch k {
		case 253:
			kind = v
		case 252:
			body = b
		}
	})
	if err != nil || kind != 201 {
		return panelPreset{}, errors.New("unexpected palette state")
	}
	var out panelPreset
	err = paletteFields(body, func(k, _ uint64, b []byte) {
		if k != 3 && k != 1 {
			return
		}
		var source, screen uint64
		var cfg []byte
		err := paletteFields(b, func(k, v uint64, b []byte) {
			switch k {
			case 1:
				source = v
			case 2:
				cfg = b
			case 5:
				screen = v
			}
		})
		if err != nil || screen != 1 {
			return
		}
		var state panelPreset
		state.external = source != 0
		if json.Unmarshal(cfg, &state.configs) == nil && json.Unmarshal(state.configs["polar_shining"], &state.polar) == nil && state.polar != nil {
			out = state
		}
	})
	if err != nil || out.polar == nil {
		return panelPreset{}, errors.New("no top panel music preset")
	}
	return out, nil
}

func artworkHue(rgb [3]float64) (int, float64, bool) {
	r, g, b := rgb[0], rgb[1], rgb[2]
	peak := max(r, g, b)
	d := peak - min(r, g, b)
	if peak <= 0 || d < peak*.09 {
		return 0, peak, false
	}
	var h float64
	switch peak {
	case r:
		h = (g - b) / d
	case g:
		h = 2 + (b-r)/d
	default:
		h = 4 + (r-g)/d
	}
	return (int(math.Round(60*h)) + 360) % 360, peak, true
}
func paletteRequest(state panelPreset, rgb *[3]float64) ([]byte, error) {
	var cfg, name, extra []byte
	if rgb != nil {
		hue, peak, ok := artworkHue(*rgb)
		if !ok {
			return nil, errors.New("artwork has no hue")
		}
		pairs := []map[string]int{{"first": hue, "second": hue}}
		color, _ := json.Marshal(map[string]any{"type": "pairs", "color_pairs": pairs})
		state.polar["color"] = color
		floor, _ := json.Marshal(min(1., .75*peak))
		state.polar["minimal_brightness"] = floor
		state.polar["minimal_mapped_brightness"] = floor
		delete(state.polar, "full_music_album_palette")
		state.polar[albumPresetMarker], _ = json.Marshal(ownerTag())
		preset, err := json.Marshal(state.polar)
		if err != nil {
			return nil, err
		}
		state.configs["polar_shining"] = preset
		cfg, err = json.Marshal(state.configs)
		if err != nil {
			return nil, err
		}
		name = []byte("polar_shining")
		extra, err = json.Marshal(map[string]any{"type": string(name), "preset": state.polar})
		if err != nil {
			return nil, err
		}
	}
	signal := paletteBytes(nil, 1, cfg)
	signal = paletteBytes(signal, 2, name)
	signal = paletteBytes(signal, 3, extra)
	signal = paletteInt(signal, 4, 1)
	body := paletteInt(paletteBytes(nil, 252, paletteBytes(nil, 4, signal)), 253, 201)
	if len(body) > paletteFrameLimit {
		return nil, errors.New("palette request too large")
	}
	return append(binary.LittleEndian.AppendUint32(nil, uint32(len(body))), body...), nil
}

func (p *stationPalette) update(ctx context.Context, rgb *[3]float64) error {
	if p == nil {
		return nil
	}
	if rgb != nil {
		if _, _, ok := artworkHue(*rgb); !ok {
			rgb = nil
		}
	}
	changed := (rgb == nil) != (p.desired == nil) || (rgb != nil && p.desired != nil && *rgb != *p.desired)
	if !changed && time.Now().Before(p.nextCheck) {
		return nil
	}
	p.desired = rgb
	p.nextCheck = time.Now().Add(2 * time.Second)
	dialer := net.Dialer{Timeout: 250 * time.Millisecond}
	c, err := dialer.DialContext(ctx, "tcp4", p.addr)
	if err != nil {
		return err
	}
	defer c.Close()
	_ = c.SetDeadline(time.Now().Add(450 * time.Millisecond))
	s, err := readPanelPreset(c)
	if err != nil {
		return err
	}
	if s.external && !s.ours() {
		p.active = false
		return nil
	}
	if rgb == nil && !s.ours() {
		p.active = false
		p.nextCheck = time.Now().Add(30 * time.Second)
		return nil
	}
	if rgb != nil && s.ours() && !changed && p.active {
		return nil
	}
	request, err := paletteRequest(s, rgb)
	if err != nil {
		return err
	}
	if _, err = io.Copy(c, bytes.NewReader(request)); err != nil {
		return err
	}
	// The service broadcasts updated top-panel state. Do not treat a TCP write as
	// acknowledgement; retry if the firmware did not apply the requested palette.
	ack, err := readPanelPreset(c)
	if err != nil {
		return err
	}
	if (rgb != nil) != ack.ours() {
		return fmt.Errorf("top panel did not acknowledge palette")
	}
	p.active = rgb != nil
	return nil
}
