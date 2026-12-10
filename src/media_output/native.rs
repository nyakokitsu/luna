use super::*;
use std::{
    io::{BufReader, Seek, SeekFrom},
    net::TcpListener,
    os::unix::fs::FileExt,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{SystemTime, UNIX_EPOCH},
};
pub(super) const OWNER: &str = "luna-local-media";
fn send_cmd(s: &mut TcpStream, owner: &str, id: &str, mut payload: Vec<u8>) -> Result<()> {
    let mut desc = Vec::new();
    int(&mut desc, 1, 1);
    bytes(&mut desc, 2, owner.as_bytes());
    bytes(&mut desc, 3, id.as_bytes());
    bytes(&mut payload, 22, &desc);
    send(s, 8, &payload)
}
fn event(s: &mut TcpStream, owner: &str, id: &str) -> Result<(u64, u64)> {
    loop {
        let b = frame(s, 512 << 10)?;
        if number(&b, 253)? != 127 {
            continue;
        }
        let body = nested(&b, 252)?;
        if !matches!(number(body, 1)?, 1 | 2) {
            continue;
        }
        let d = nested(body, 4)?;
        if nested(d, 2)? != owner.as_bytes() || nested(d, 3)? != id.as_bytes() {
            continue;
        }
        let pos = number(nested(body, 3)?, 28)?;
        let state = number(body, 2)?;
        if pos <= 1_200_000 && state != 0 {
            return Ok((state, pos));
        }
    }
}
fn valid(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit())
}
pub(super) fn pause(owner: &str, id: &str) -> Result<u64> {
    ensure!(valid(id), "invalid stream id");
    let mut s = connect("audioclient", 1500)?;
    let mut b = Vec::new();
    bytes(&mut b, 4, &[]);
    send_cmd(&mut s, owner, id, b)?;
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        let (kind, pos) = event(&mut s, owner, id)?;
        if matches!(kind, 4..=6) {
            return Ok(pos);
        }
    }
    bail!("pause timeout")
}
pub(super) fn recover() {
    let Ok(dir) = state() else { return };
    for (n, owner_id) in [
        ("native-music-owner", "full-music-local"),
        ("luna-media-owner", OWNER),
    ] {
        if owner_id != OWNER && owner() != "airplay.music-light" {
            continue;
        }
        let path = dir.join(n);
        if let Ok(id) = fs::read_to_string(&path) {
            if pause(owner_id, id.trim()).is_ok() {
                let _ = fs::remove_file(path);
            }
        }
    }
}
fn random_id() -> Result<String> {
    let mut b = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    use std::fmt::Write;
    let mut id = String::new();
    for v in b {
        write!(id, "{v:02x}")?;
    }
    Ok(id)
}
fn remember(id: &str) -> Result<()> {
    let dir = state()?;
    let tmp = dir.join(format!(".media-{id}"));
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = writeln!(f, "{id}").and_then(|_| fs::rename(&tmp, dir.join("luna-media-owner")));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    Ok(result?)
}
// mediad appends its session identifier as a query parameter to our loopback URL.
// Compare the entire path, so a different recording never matches this session.
fn is_recording_request(method: &str, target: &str, path: &str) -> bool {
    let requested_path = target.split_once('?').map_or(target, |(path, _)| path);
    matches!(method, "GET" | "HEAD") && requested_path == path
}

fn serve_file(
    s: &mut TcpStream,
    path: &str,
    file: &File,
    size: u64,
    fetched: &mpsc::SyncSender<()>,
) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut r = BufReader::new(s.try_clone()?).take(16384);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    if !is_recording_request(&method, parts.next().unwrap_or(""), path) {
        s.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")?;
        return Ok(());
    }
    let mut range = None;
    loop {
        line.clear();
        let n = r.read_line(&mut line)?;
        ensure!(n != 0, "incomplete request");
        if line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("range") {
                range = Some(v.trim().to_owned());
            }
        }
    }
    let (a, b, partial) = if let Some(range) = range {
        let (start, end) = range
            .strip_prefix("bytes=")
            .and_then(|v| v.split_once('-'))
            .context("invalid range")?;
        let (a, b) = if start.is_empty() {
            (size.saturating_sub(end.parse()?), size - 1)
        } else {
            (
                start.parse()?,
                if end.is_empty() {
                    size - 1
                } else {
                    end.parse::<u64>()?.min(size - 1)
                },
            )
        };
        if a > b || a >= size {
            write!(s,"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
            return Ok(());
        }
        (a, b, true)
    } else {
        (0, size - 1, false)
    };
    if partial {
        write!(
            s,
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {a}-{b}/{size}\r\n"
        )?
    } else {
        s.write_all(b"HTTP/1.1 200 OK\r\n")?
    }
    write!(s,"Content-Length: {}\r\nContent-Type: audio/mpeg\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",b+1-a)?;
    if method == "GET" {
        let _ = fetched.try_send(());
        let mut buf = [0; 16384];
        let mut at = a;
        while at <= b {
            let nbuf = (b + 1 - at).min(buf.len() as u64) as usize;
            let n = file.read_at(&mut buf[..nbuf], at)?;
            ensure!(n != 0, "short media file");
            s.write_all(&buf[..n])?;
            at += n as u64;
        }
    }
    Ok(())
}
fn log_ended(id: &str, earliest: SystemTime) -> bool {
    let stamp = |line: &str| -> Option<SystemTime> {
        let s = line.split_once("] [")?.1;
        let time = s.get(..19)?;
        let millis: u64 = s.get(20..23)?.parse().ok()?;
        let c = std::ffi::CString::new(time).ok()?;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_isdst = -1;
        if unsafe { libc::strptime(c.as_ptr(), c"%Y-%m-%d %H:%M:%S".as_ptr(), &mut tm) }.is_null() {
            return None;
        }
        let sec = unsafe { libc::mktime(&mut tm) };
        Some(
            UNIX_EPOCH
                + Duration::from_secs(u64::try_from(sec).ok()?)
                + Duration::from_millis(millis),
        )
    };
    let needle = format!("[audio stream={id} mark=");
    let until = Instant::now() + Duration::from_millis(650);
    while Instant::now() < until {
        for path in [
            "/data/quasar/daemons_logs/mediad.log.1",
            "/data/quasar/daemons_logs/mediad.log",
        ] {
            let Ok(mut f) = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(path)
            else {
                continue;
            };
            let Ok(meta) = f.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let start = meta.len().saturating_sub(65536);
            if f.seek(SeekFrom::Start(start)).is_err() {
                continue;
            }
            let mut b = Vec::new();
            if f.take(65536).read_to_end(&mut b).is_err() {
                continue;
            }
            let s = String::from_utf8_lossy(&b);
            for line in s.split_inclusive('\n') {
                if line.ends_with("] Notification: End\n")
                    && line.contains(&needle)
                    && stamp(line).is_some_and(|t| {
                        t + Duration::from_millis(1) >= earliest
                            && t <= SystemTime::now() + Duration::from_millis(200)
                    })
                {
                    return true;
                }
            }
        }
        thread::sleep(Duration::from_millis(40));
    }
    false
}
fn buffer_lead() -> Duration {
    let params = fs::read_to_string("/proc/asound/card0/pcm0p/sub0/hw_params").unwrap_or_default();
    let get = |key: &str| {
        params
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.split_whitespace().next()?.parse::<u32>().ok())
            .unwrap_or(0) as u64
    };
    let (rate, buf, period) = (get("rate"), get("buffer_size"), get("period_size"));
    if !(22050..=192000).contains(&rate) {
        return Duration::ZERO;
    }
    let frames = if period * 2 < buf {
        buf - 2 * period
    } else {
        buf
    };
    let d = Duration::from_nanos(frames * 1_000_000_000 / rate);
    if d > Duration::from_millis(300) {
        Duration::ZERO
    } else {
        d
    }
}
struct Session {
    id: String,
    child: std::process::Child,
    done: bool,
    last: u64,
}
impl Session {
    fn finish(&mut self) {
        if !self.done {
            if let Ok(p) = pause(OWNER, &self.id) {
                self.done = true;
                self.last = self.last.max(p);
            }
        }
        if self.done {
            if let Some(p) = &mut self.child.stdin {
                let _ = p.write_all(&[1]);
            }
            if let Ok(dir) = state() {
                let path = dir.join("luna-media-owner");
                if fs::read_to_string(&path).is_ok_and(|s| s.trim() == self.id) {
                    let _ = fs::remove_file(path);
                }
            }
        }
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        if self.child.stdin.is_some() {
            self.finish();
        }
    }
}
fn emit(state: &str, pos: u64, finalized: bool) -> Result<()> {
    writeln!(
        io::stdout().lock(),
        "{}",
        json!({"state":state,"position_ms":pos,"final":finalized})
    )?;
    Ok(())
}
pub(super) fn track(args: &[String]) -> Result<()> {
    ensure!(
        args.len() == 3
            && !args[0].is_empty()
            && args[0].len() <= 20
            && args[0].bytes().all(|c| c.is_ascii_digit()),
        "invalid track ID/arguments"
    );
    let offset = args[1].parse::<u64>()?;
    let dur = args[2].parse::<u64>()?;
    ensure!(offset < dur && dur <= 1_200_000, "invalid position");
    let _lock = state_lock()?;
    recover();
    let file = owned_fd(3)?;
    let m = file.metadata()?;
    ensure!(
        m.is_file() && (1024..=32 << 20).contains(&m.len()),
        "invalid file"
    );
    let size = m.len();
    let id = random_id()?;
    let mut s = connect("audioclient", 1000)?;
    let guard = guard("--guard-native-music", Some(&id), None)?;
    let mut session = Session {
        id: id.clone(),
        child: guard,
        done: false,
        last: offset,
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let path = format!("/{id}.mp3");
    let url = format!("http://{}{path}", listener.local_addr()?);
    let (tx, rx) = mpsc::sync_channel(1);
    thread::spawn(move || {
        for s in listener.incoming() {
            let Ok(mut s) = s else { break };
            let _ = serve_file(&mut s, &path, &file, size, &tx);
        }
    });
    let (tx, start) = mpsc::sync_channel(1);
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = cancel.clone();
    let cancel_read = s.try_clone()?;
    thread::spawn(move || {
        let mut b = Vec::new();
        let mut input = io::stdin().lock();
        if input.by_ref().take(1025).read_until(b'\n', &mut b).is_ok() && b.len() <= 1024 {
            if let Ok(v) = serde_json::from_slice::<Value>(&b) {
                let _ = tx.send(v);
                b.clear();
                let _ = input.take(1025).read_until(b'\n', &mut b);
            }
        }
        stop.store(true, Ordering::Release);
        let _ = cancel_read.shutdown(std::net::Shutdown::Both);
    });
    remember(&id)?;
    let mut track = Vec::new();
    bytes(&mut track, 1, args[0].as_bytes());
    bytes(&mut track, 2, url.as_bytes());
    for (k, v) in [
        (3, offset),
        (4, 1),
        (6, dur.div_ceil(1000)),
        (11, 1),
        (19, 1),
    ] {
        int(&mut track, k, v)
    }
    bytes(&mut track, 20, b"Track");
    let mut payload = Vec::new();
    bytes(&mut payload, 1, &track);
    send_cmd(&mut s, OWNER, &id, payload)?;
    rx.recv_timeout(Duration::from_secs(5))?;
    emit("ready", offset, false)?;
    let remaining = Duration::from_millis(dur - offset);
    let deadline = Instant::now() + remaining + Duration::from_secs(30);
    let outcome = (|| -> Result<&str> {
        let v = start.recv_timeout(remaining + Duration::from_secs(30))?;
        let at = v["at_unix_ns"].as_u64().unwrap_or(0);
        let mut wait = (UNIX_EPOCH + Duration::from_nanos(at))
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        ensure!(wait <= Duration::from_secs(3), "invalid launch time");
        if v["clocked"].as_bool() == Some(true) {
            wait = wait.saturating_sub(buffer_lead());
        }
        thread::sleep(wait);
        if cancel.load(Ordering::Acquire) {
            return Ok("stopped");
        }
        let mut play = Vec::new();
        int(&mut play, 5, 1);
        send_cmd(&mut s, OWNER, &id, play)?;
        s.set_read_timeout(Some(Duration::from_secs(7)))?;
        let mut started = None;
        while Instant::now() < deadline && !cancel.load(Ordering::Acquire) {
            let (k, pos) = event(&mut s, OWNER, &id)?;
            session.last = session.last.max(pos);
            match k {
                3 => {
                    if started.is_none() {
                        ensure!(pos.abs_diff(offset) <= 2000, "seek mismatch");
                        started = Some((Instant::now(), SystemTime::now()));
                        emit("playing", pos, false)?;
                    }
                }
                4..=6 => {
                    session.done = true;
                    let Some((t, wall)) = started else {
                        return Ok("stopped");
                    };
                    if k == 6 {
                        ensure!(
                            t.elapsed() + Duration::from_secs(2) >= remaining,
                            "early end"
                        );
                        return Ok("ended");
                    }
                    if k == 5 {
                        let gate = remaining.saturating_sub(Duration::from_secs(1));
                        if t.elapsed() >= gate && log_ended(&id, wall + gate) {
                            return Ok("ended");
                        }
                    }
                    return Ok("stopped");
                }
                7 => bail!("playback failed"),
                _ => {}
            }
        }
        Ok("stopped")
    })();
    session.finish();
    emit(
        if cancel.load(Ordering::Acquire) {
            "stopped"
        } else {
            outcome.unwrap_or("failed")
        },
        session.last,
        session.done,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_query_does_not_change_the_recording_path() {
        let path = "/owned.mp3";
        assert!(is_recording_request("GET", path, path));
        assert!(is_recording_request("HEAD", "/owned.mp3?vsid=active", path));
        assert!(is_recording_request("GET", "/owned.mp3?vsid=active", path));
        assert!(!is_recording_request(
            "GET",
            "/other.mp3?path=/owned.mp3",
            path
        ));
        assert!(!is_recording_request("GET", "/owned.mp3/extra", path));
        assert!(!is_recording_request("POST", path, path));
    }
}
