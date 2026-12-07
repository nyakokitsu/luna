use super::*;
use std::os::{
    linux::net::SocketAddrExt,
    unix::net::{SocketAddr as UnixAddr, UnixListener},
};
const MARK: &str = "luna_music_palette_owner";
fn lock() -> Result<UnixListener> {
    Ok(UnixListener::bind_addr(&UnixAddr::from_abstract_name(
        b"luna-native-music-palette",
    )?)?)
}
fn preset(s: &mut TcpStream) -> Result<(bool, Value)> {
    let b = frame(s, 128 << 10)?;
    ensure!(number(&b, 253)? == 201, "invalid panel event");
    let mut state = None;
    for (field, _, item) in fields(nested(&b, 252)?)? {
        if !matches!(field, 1 | 3) || number(item, 5)? != 1 {
            continue;
        }
        let Ok(cfg) = serde_json::from_slice::<Value>(nested(item, 2)?) else {
            continue;
        };
        if cfg["polar_shining"].is_object() {
            state = Some((number(item, 1)? != 0, cfg));
        }
    }
    state.context("no top panel preset")
}
fn ours(ext: bool, cfg: &Value, owner: &str) -> bool {
    let p = &cfg["polar_shining"];
    ext && !owner.is_empty()
        && (p[MARK].as_str() == Some(owner)
            || (p.get(MARK).is_none()
                && owner == "airplay.music-light"
                && p["full_music_album_palette"].as_bool() == Some(true)))
}
fn hue([r, g, b]: [f64; 3]) -> Option<(i64, f64)> {
    let peak = r.max(g).max(b);
    let d = peak - r.min(g).min(b);
    if peak <= 0. || d < peak * 0.09 {
        return None;
    }
    let v = if peak == r {
        (g - b) / d
    } else if peak == g {
        2. + (b - r) / d
    } else {
        4. + (r - g) / d
    };
    Some(((60. * v).round() as i64 + 360, peak)).map(|(h, p)| (h % 360, p))
}
fn matches_palette(p: &Value, owner: &str, color: &Value, floor: f64) -> bool {
    p[MARK].as_str() == Some(owner)
        && p["color"] == *color
        && ["minimal_brightness", "minimal_mapped_brightness"]
            .iter()
            .all(|key| p[*key].as_f64().is_some_and(|v| (v - floor).abs() < 0.0001))
}
pub(super) fn set(rgb: Option<[f64; 3]>) -> Result<bool> {
    let owner = owner();
    ensure!(!owner.is_empty(), "missing owner");
    let desired = rgb.and_then(hue);
    let mut s = connect("spectrogram_animation", 450)?;
    let (external, mut cfg) = preset(&mut s)?;
    let owned = ours(external, &cfg, &owner);
    if (external && !owned) || (desired.is_none() && !owned) {
        return Ok(false);
    }
    let mut signal = Vec::new();
    if let Some((h, peak)) = desired {
        let p = &mut cfg["polar_shining"];
        let color = json!({"type":"pairs","color_pairs":[{"first":h,"second":h}]});
        let floor = (0.75 * peak).min(1.);
        // Reading back the current preset is the heartbeat. Firmware need not
        // acknowledge an identical write, and applying it restarts the renderer.
        if owned && matches_palette(p, &owner, &color, floor) {
            return Ok(true);
        }
        let obj = p.as_object_mut().context("missing polar preset")?;
        obj.remove("full_music_album_palette");
        p[MARK] = json!(owner);
        p["color"] = color;
        p["minimal_brightness"] = json!(floor);
        p["minimal_mapped_brightness"] = json!(floor);
        let extra = serde_json::to_vec(&json!({"type":"polar_shining","preset":p}))?;
        bytes(&mut signal, 1, &serde_json::to_vec(&cfg)?);
        bytes(&mut signal, 2, b"polar_shining");
        bytes(&mut signal, 3, &extra);
    } else {
        for field in 1..=3 {
            bytes(&mut signal, field, &[])
        }
    }
    int(&mut signal, 4, 1);
    let mut payload = Vec::new();
    bytes(&mut payload, 4, &signal);
    ensure!(payload.len() < 128 << 10, "panel request too large");
    send(&mut s, 201, &payload)?;
    let (external, ack) = preset(&mut s)?;
    ensure!(
        ours(external, &ack, &owner) == desired.is_some(),
        "palette not acknowledged"
    );
    Ok(desired.is_some())
}
pub(super) fn recover() {
    if let Ok(_lock) = lock() {
        let _ = set(None);
    }
}
struct Lease {
    _lock: UnixListener,
    child: std::process::Child,
}
impl Drop for Lease {
    fn drop(&mut self) {
        let mut pipe = self.child.stdin.take();
        if set(None).is_ok() {
            if let Some(p) = &mut pipe {
                let _ = p.write_all(&[1]);
            }
        }
        drop(pipe);
        let _ = self.child.wait();
    }
}
pub(super) fn session() -> Result<()> {
    ensure!(!owner().is_empty(), "missing plugin identity");
    port("spectrogram_animation")?;
    let mut lease = None;
    let mut previous = None;
    let mut confirmed = false;
    let mut check = Instant::now();
    let mut input = io::stdin().lock();
    loop {
        let mut b = Vec::new();
        if input.by_ref().take(1025).read_until(b'\n', &mut b)? == 0 {
            break;
        }
        ensure!(b.len() <= 1024, "oversized palette request");
        let rgb: Option<[f64; 3]> = serde_json::from_slice(&b)?;
        if let Some(v) = rgb {
            ensure!(
                v.iter().all(|n| (0.0..=1.0).contains(n)),
                "RGB outside range"
            );
        }
        if lease.is_none() {
            if let Ok(lock) = lock() {
                let child = guard("--guard-palette", None, Some(lock.as_raw_fd()))?;
                lease = Some(Lease { _lock: lock, child });
                check = Instant::now();
            }
        }
        if lease.is_some() && (check <= Instant::now() || rgb != previous) {
            match set(rgb) {
                Ok(active) => {
                    confirmed = active;
                    if !active {
                        lease = None;
                    }
                }
                Err(_) => {
                    // A missed status frame is not a request to restore idle.
                    // Keep the guard; a later read can confirm or relinquish it.
                    confirmed = false;
                    if rgb.is_none() {
                        lease = None;
                    }
                }
            }
            previous = rgb;
            check = Instant::now() + Duration::from_secs(2);
        }
        writeln!(io::stdout().lock(), "{}", confirmed)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_heartbeat_requires_the_owned_color_and_both_floors() {
        let owner = "test.player";
        let color = json!({"type":"pairs","color_pairs":[{"first":193,"second":193}]});
        let mut preset =
            json!({"color":color,"minimal_brightness":0.45,"minimal_mapped_brightness":0.45000002});
        preset[MARK] = json!(owner);
        assert!(matches_palette(&preset, owner, &color, 0.45));
        assert!(!matches_palette(&preset, "other", &color, 0.45));
        assert!(!matches_palette(
            &preset,
            owner,
            &json!({"type":"random"}),
            0.45
        ));
        preset["minimal_mapped_brightness"] = json!(0.0);
        assert!(!matches_palette(&preset, owner, &color, 0.45));
    }
}
