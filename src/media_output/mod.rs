use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{fs::OpenOptionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
mod native;
mod panel;
const Q: &str = "/system/vendor/quasar";
fn port(service: &str) -> Result<u16> {
    let cfg: Value = serde_json::from_slice(&fs::read(format!("{Q}/quasar.cfg"))?)?;
    let port = u16::try_from(cfg[service]["port"].as_u64().unwrap_or(0))?;
    ensure!(port != 0, "missing service {service}");
    Ok(port)
}
fn connect(service: &str, ms: u64) -> Result<TcpStream> {
    let timeout = Duration::from_millis(ms);
    let socket = TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, port(service)?)),
        timeout,
    )?;
    socket.set_read_timeout(Some(timeout))?;
    socket.set_write_timeout(Some(timeout))?;
    Ok(socket)
}
fn find(name: &str) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}
fn client(elf: &Path) -> Result<PathBuf> {
    // The plugin and the firmware shared library can have different ABIs.
    let mut hdr = [0; 20];
    File::open(elf)?.read_exact(&mut hdr)?;
    ensure!(
        &hdr[..4] == b"\x7fELF" && hdr[5] == 1,
        "invalid firmware ELF"
    );
    let abi = match u16::from_le_bytes([hdr[18], hdr[19]]) {
        40 => "armhf",
        183 => "arm64",
        _ => bail!("unsupported firmware ABI"),
    };
    // A YAM package keeps the native clients in share/luna/: the registry
    // checks every bin/ ELF against the target architecture, and one package
    // ships both ABI clients. Manual installs put them next to the executable.
    let exe = env::current_exe()?;
    let name = format!("luna-pcm-{abi}");
    let beside = exe.with_file_name(&name);
    let path = if beside.is_file() {
        beside
    } else {
        exe.parent()
            .and_then(Path::parent)
            .map(|root| root.join("share/luna").join(&name))
            .unwrap_or(beside)
    };
    ensure!(path.is_file(), "missing firmware client");
    Ok(path)
}
fn audio_command(path: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut c = Command::new(path);
    c.env_clear()
        .env("PATH", env::var_os("PATH").unwrap_or_default())
        .env("LD_LIBRARY_PATH", format!("{Q}/libs"))
        .env("LANG", "C");
    c
}
fn owned_fd(fd: i32) -> Result<File> {
    ensure!(
        unsafe { libc::fcntl(fd, libc::F_GETFD) } >= 0,
        "missing fd {fd}"
    );
    Ok(unsafe { File::from_raw_fd(fd) })
}
fn checked(rc: i32) -> io::Result<i32> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}
fn immediate_pcm(model: Option<&str>) -> Result<Command> {
    if model == Some("yandexmini") {
        let mut cmd = audio_command(client(Path::new(&format!("{Q}/libs/libasound.so.2")))?);
        cmd.arg("now");
        Ok(cmd)
    } else {
        let mut cmd = audio_command(find("aplay").context("missing aplay")?);
        cmd.args([
            "-q", "-D", "default", "-t", "raw", "-f", "S16_LE", "-c", "2", "-r", "48000",
        ]);
        Ok(cmd)
    }
}
fn pcm(args: &[String], now: bool, model: Option<&str>) -> Result<()> {
    let mut c = if now {
        immediate_pcm(model)?
    } else {
        ensure!(args.len() == 1, "expected PCM deadline");
        let mut c = audio_command(client(&find("aplay").context("missing aplay")?)?);
        c.arg(&args[0]);
        if args[0] == "prepare" {
            let fd = checked(unsafe { libc::dup(1) })?;
            checked(unsafe { libc::dup2(2, 1) })?;
            c.arg(fd.to_string());
        } else {
            args[0].parse::<i64>()?;
        }
        c
    };
    Err(c.exec().into())
}
// A downloaded ADTS file can be decoded by the small firmware client.
// Check two complete, consistent AAC-LC frames without moving the shared FD.
// Unknown containers and MP3 retain the original decoder order.
fn adts_lc(input: &File, len: u64) -> bool {
    use std::os::unix::fs::FileExt;
    let mut pos = 0;
    let mut config = None;
    for _ in 0..2 {
        let mut h = [0; 7];
        if input.read_exact_at(&mut h, pos).is_err()
            || h[0] != 0xff
            || h[1] & 0xf6 != 0xf0
            || h[2] >> 6 != 1
            || (h[2] >> 2) & 15 > 12
            || h[6] & 3 != 0
        {
            return false;
        }
        let channels = (h[2] & 1) << 2 | h[3] >> 6;
        let current = (h[2], channels);
        if !(1..=2).contains(&channels) || config.is_some_and(|c| c != current) {
            return false;
        }
        config = Some(current);
        let size = (u64::from(h[3] & 3) << 11) | (u64::from(h[4]) << 3) | u64::from(h[5] >> 5);
        let header = if h[1] & 1 == 0 { 9 } else { 7 };
        if size <= header || pos + size > len {
            return false;
        }
        pos += size;
    }
    true
}

fn decode() -> Result<()> {
    use std::os::unix::net::UnixStream;
    let input = owned_fd(3)?;
    let m = input.metadata()?;
    ensure!(
        m.is_file() && (1..=32 << 20).contains(&m.len()),
        "invalid recording"
    );
    let backends = if adts_lc(&input, m.len()) {
        ["firmware", "maind", "mpg123"]
    } else {
        ["maind", "mpg123", "firmware"]
    };
    for backend in backends {
        let (mut reader, writer) = UnixStream::pair()?;
        let mut c = match backend {
            "mpg123" => {
                let mut cmd = audio_command("mpg123");
                cmd.args([
                    "-q",
                    "--stereo",
                    "-r",
                    "48000",
                    "-e",
                    "s16",
                    "-s",
                    "/proc/self/fd/3",
                ]);
                cmd
            }
            "maind" => {
                let mut cmd = audio_command(format!("{Q}/maind"));
                cmd.args(["--gst-launch","filesrc location=/proc/self/fd/3 ! decodebin ! audioconvert ! audioresample ! audio/x-raw,format=S16LE,layout=interleaved,channels=2,rate=48000 ! fdsink fd=4 sync=false"]);
                cmd
            }
            _ => {
                let Ok(path) = client(Path::new(&format!("{Q}/libs/libquasar_gstreamer.so")))
                else {
                    continue;
                };
                let mut cmd = audio_command(path);
                cmd.arg("decode-firmware");
                cmd
            }
        };
        if backend != "mpg123" {
            c.current_dir(Q)
                .env("LD_LIBRARY_PATH", format!("{Q}:{Q}/libs"));
        }
        let fd = writer.as_raw_fd();
        let output = if backend == "mpg123" { 1 } else { 4 };
        c.stdout(Stdio::piped()).stderr(Stdio::inherit());
        unsafe {
            c.pre_exec(move || {
                checked(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL))?;
                checked(libc::fcntl(3, libc::F_SETFD, 0))?;
                if output == 4 {
                    checked(libc::dup2(1, 2))?;
                }
                checked(libc::dup2(fd, output))?;
                Ok(())
            });
        }
        let Ok(mut child) = c.spawn() else { continue };
        drop(writer);
        let logs = child.stdout.take().unwrap();
        let observer = std::thread::spawn(move || {
            let mut found = false;
            let mut tail = Vec::new();
            let mut b = [0; 4096];
            let mut r = logs;
            while let Ok(n) = r.read(&mut b) {
                if n == 0 {
                    break;
                }
                tail.extend_from_slice(&b[..n]);
                found |= tail.windows(18).any(|s| s == b"EOS: end of stream");
                let start = tail.len().saturating_sub(17);
                tail.drain(..start);
            }
            found
        });
        reader.set_read_timeout(Some(Duration::from_secs(60)))?;
        let mut prefix = Vec::new();
        let ready = Read::by_ref(&mut reader)
            .take(48000)
            .read_to_end(&mut prefix)
            .is_ok()
            && !prefix.is_empty();
        let result = if ready {
            reader.set_read_timeout(None)?;
            let mut out = io::stdout().lock();
            out.write_all(&prefix)
                .and_then(|_| io::copy(&mut reader, &mut out).map(|_| ()))
        } else {
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "empty decoder",
            ))
        };
        drop(reader);
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        let eos = observer.join().unwrap_or(false);
        if ready {
            result?;
            ensure!(
                status.success() && (backend != "maind" || eos),
                "decoder did not finish"
            );
            return Ok(());
        }
    }
    bail!("no decoder produced PCM")
}
fn state() -> Result<PathBuf> {
    let p = PathBuf::from(env::var("LUNA_PLUGIN_STATE")?);
    ensure!(p.is_absolute(), "invalid state directory");
    Ok(p)
}
fn state_lock() -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(state()?.join("luna-media.lock"))?;
    checked(unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) })?;
    Ok(f)
}
fn owner() -> String {
    env::var("LUNA_PLUGIN_ID").unwrap_or_default()
}
fn main_mode(op: &str, args: &[String], model: Option<&str>) -> Result<()> {
    match op {
        "capabilities" => println!(
            "{}",
            json!({
                "api": 1,
                "decode": Path::new(&format!("{Q}/maind")).is_file() || find("mpg123").is_some() ||
                    client(Path::new(&format!("{Q}/libs/libquasar_gstreamer.so"))).is_ok(),
                "pcm_now": immediate_pcm(model).is_ok(),
                "native_configured": port("audioclient").is_ok(),
                "clocked_pcm": find("aplay").is_some_and(|p| client(&p).is_ok()),
                "music_palette_configured": port("spectrogram_animation").is_ok(),
            })
        ),
        "decode" => return decode(),
        "pcm" | "pcm-now" => return pcm(args, op == "pcm-now", model),
        "track" => return native::track(args),
        "palette" => return panel::session(),
        "recover" => {
            let _lock = state_lock()?;
            native::recover();
            panel::recover();
        }
        "--guard-palette" | "--guard-native-music" => {
            let mut done = [0];
            if io::stdin().read_exact(&mut done).is_err() || done[0] != 1 {
                if op == "--guard-palette" {
                    let _ = panel::set(None);
                } else if let Some(id) = args.first() {
                    let _ = native::pause(native::OWNER, id);
                }
            }
        }
        _ => bail!("unknown media command"),
    }
    Ok(())
}
pub(super) fn dispatch(model: Option<&str>) -> Option<Result<()>> {
    let mut args = env::args().skip(1);
    let op = args.next()?;
    match op.as_str() {
        "capabilities"
        | "decode"
        | "pcm"
        | "pcm-now"
        | "track"
        | "palette"
        | "recover"
        | "--guard-palette"
        | "--guard-native-music" => Some(main_mode(&op, &args.collect::<Vec<_>>(), model)),
        _ => None,
    }
}

// Only the two services' bounded, local protobuf envelopes are needed.
fn var(mut n: u64, b: &mut Vec<u8>) {
    while n >= 128 {
        b.push(n as u8 | 128);
        n >>= 7;
    }
    b.push(n as u8)
}
fn int(b: &mut Vec<u8>, k: u64, v: u64) {
    var(k << 3, b);
    var(v, b)
}
fn bytes(b: &mut Vec<u8>, k: u64, v: &[u8]) {
    var(k << 3 | 2, b);
    var(v.len() as u64, b);
    b.extend_from_slice(v)
}
fn pop(input: &mut &[u8]) -> Option<u64> {
    let mut v = 0;
    for shift in (0..64).step_by(7) {
        let (c, rest) = input.split_first()?;
        *input = rest;
        if shift == 63 && *c > 1 {
            return None;
        }
        v |= ((*c & 127) as u64) << shift;
        if c & 128 == 0 {
            return Some(v);
        }
    }
    None
}
fn fields(mut b: &[u8]) -> Result<Vec<(u64, u64, &[u8])>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let tag = pop(&mut b).context("wire tag")?;
        ensure!(tag >> 3 > 0, "empty tag");
        let t = tag & 7;
        let n = if t == 0 || t == 2 {
            pop(&mut b).context("wire value")?
        } else {
            0
        };
        let size = match t {
            0 => 0,
            2 => usize::try_from(n)?,
            1 => 8,
            5 => 4,
            _ => bail!("wire type"),
        };
        ensure!(b.len() >= size, "short field");
        let (v, r) = b.split_at(size);
        out.push((tag >> 3, n, v));
        b = r;
    }
    Ok(out)
}
fn nested(b: &[u8], k: u64) -> Result<&[u8]> {
    Ok(fields(b)?
        .into_iter()
        .find(|f| f.0 == k)
        .map(|f| f.2)
        .unwrap_or_default())
}
fn number(b: &[u8], k: u64) -> Result<u64> {
    Ok(fields(b)?
        .into_iter()
        .find(|f| f.0 == k)
        .map(|f| f.1)
        .unwrap_or(0))
}
fn frame(s: &mut TcpStream, max: usize) -> Result<Vec<u8>> {
    let mut len = [0; 4];
    s.read_exact(&mut len)?;
    let n = u32::from_le_bytes(len) as usize;
    ensure!(n > 0 && n <= max, "frame size");
    let mut b = vec![0; n];
    s.read_exact(&mut b)?;
    Ok(b)
}
fn send(s: &mut TcpStream, kind: u64, payload: &[u8]) -> Result<()> {
    let mut b = Vec::new();
    bytes(&mut b, 252, payload);
    int(&mut b, 253, kind);
    s.write_all(&(b.len() as u32).to_le_bytes())?;
    s.write_all(&b)?;
    Ok(())
}
fn guard(op: &str, id: Option<&str>, fd: Option<i32>) -> Result<std::process::Child> {
    let mut c = Command::new(env::current_exe()?);
    c.arg(op)
        .args(id)
        .env_clear()
        .env("LUNA_PLUGIN_ID", owner())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .process_group(0);
    if let Some(fd) = fd {
        unsafe {
            c.pre_exec(move || {
                checked(libc::dup2(fd, 3))?;
                checked(libc::fcntl(3, libc::F_SETFD, 0))?;
                Ok(())
            });
        }
    }
    Ok(c.spawn()?)
}

#[cfg(test)]
mod aac_tests {
    use super::*;
    use std::io::{Seek, SeekFrom};

    #[test]
    fn adts_probe_is_bounded_and_preserves_input_position() {
        let name = std::ffi::CString::new("adts-test").unwrap();
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let mut f = unsafe { File::from_raw_fd(fd) };
        let frame = [0xff, 0xf1, 0x50, 0x80, 1, 0x9f, 0xfc, 0, 1, 2, 3, 4];
        let mut data = frame.repeat(2);
        f.write_all(&data).unwrap();
        assert!(adts_lc(&f, 24));
        assert!(!adts_lc(&f, 23));
        assert_eq!(f.stream_position().unwrap(), 24);
        for (index, bad) in [
            (0, 0),
            (1, 0xfb),
            (2, 0x7c),
            (4, 0),
            (6, 0xfd),
            (14, 0x4c),
            (15, 0),
        ] {
            let old = data[index];
            data[index] = bad;
            f.seek(SeekFrom::Start(0)).unwrap();
            f.write_all(&data).unwrap();
            assert!(!adts_lc(&f, 24), "index {index}");
            data[index] = old;
        }
    }
}
