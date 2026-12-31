//! A short lease on KEY_PAUSE in Street's two stock evdev subscriptions.
//! Never read the stock queues, grab the keypad, or change global key mappings.
use super::*;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::{net::UnixStream, process::CommandExt};
use std::process::Child;

const GUARD: &str = "--street-key-guard";
const STOCK: &str = "/system/vendor/quasar/maind";
const ALLOW: [u8; 96] = [255; 96]; // KEY_CNT = 768 for this kernel
const FILTER: [u8; 96] = {
    let mut bits = ALLOW;
    bits[119 / 8] &= !(1 << (119 % 8));
    bits
};
// This is the crash watchdog, not the normal disconnect path. Allow
// one full HTTP budget (3s), the sender's 1s retry and scheduling jitter.
// Normal disconnect/revoke closes the socket independently of the timer.
pub(super) const LEASE: Duration = Duration::from_secs(5);

#[repr(C)]
struct InputMask {
    kind: u32,
    size: u32,
    codes: u64,
}

fn mask(fd: RawFd, set: Option<[u8; 96]>) -> Result<[u8; 96]> {
    let mut bits = set.unwrap_or([0; 96]);
    let mut arg = InputMask {
        kind: 1,
        size: bits.len() as u32,
        codes: bits.as_mut_ptr() as usize as u64,
    };
    // EVIOCSMASK / EVIOCGMASK. Both buffers live across the ioctl.
    let op: libc::c_ulong = if set.is_some() {
        0x40104593
    } else {
        0x80104592
    };
    if unsafe { libc::ioctl(fd, op as _, &mut arg) } < 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(bits)
}

fn validate(fd: RawFd, device: &Path) -> Result<()> {
    let path = fs::read_link(format!("/proc/self/fd/{fd}"))?;
    let mut name = [0u8; 64];
    let get_name: libc::c_ulong = 0x80404506;
    if path != device
        || unsafe { libc::ioctl(fd, get_name as _, name.as_mut_ptr()) } < 0
        || !name.starts_with(b"adc_keypad\0")
        || mask(fd, None)? != ALLOW
    {
        bail!("unexpected Street key subscription");
    }
    Ok(())
}

fn subscriptions(device: &Path) -> Result<[OwnedFd; 2]> {
    let mut files = Vec::new();
    for entry in fs::read_dir("/proc")?.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let path = entry.path();
        let stock = || fs::read_link(path.join("exe")).ok().as_deref() == Some(Path::new(STOCK));
        if !stock() {
            continue;
        }
        let proc = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as RawFd;
        if proc < 0 {
            continue;
        }
        // A pidfd pins this daemon even if a PID is subsequently recycled.
        let proc = unsafe { OwnedFd::from_raw_fd(proc) };
        if !stock() {
            continue;
        }
        for ent in fs::read_dir(path.join("fd"))?.flatten() {
            if fs::read_link(ent.path()).ok().as_deref() != Some(device) {
                continue;
            }
            let n = ent.file_name().to_string_lossy().parse::<i32>()?;
            let fd =
                unsafe { libc::syscall(libc::SYS_pidfd_getfd, proc.as_raw_fd(), n, 0) } as RawFd;
            if fd < 0 {
                return Err(io::Error::last_os_error().into());
            }
            let file = unsafe { OwnedFd::from_raw_fd(fd) };
            validate(fd, device)?;
            files.push(file);
        }
    }
    files
        .try_into()
        .map_err(|_| anyhow!("expected both Street key subscriptions"))
}

fn restore(fds: &[RawFd; 2]) {
    for &fd in fds {
        // Do not overwrite another owner's changes. Both handles can also
        // refer to the same open file description.
        if matches!(mask(fd, None), Ok(FILTER)) {
            let _ = mask(fd, Some(ALLOW));
        }
    }
}

struct Restore([RawFd; 2]);
impl Drop for Restore {
    fn drop(&mut self) {
        restore(&self.0);
    }
}

// Separate process group and pipe watchdog: EOF on gateway exit, timeout on
// a wedged gateway. The parent holds the same handles for the reverse case.
pub(super) fn guard_requested() -> bool {
    std::env::args_os().nth(1).is_some_and(|s| s == GUARD)
}

pub(super) fn guard() -> Result<()> {
    if !quasar_volume::mango_logical_volume() {
        bail!("unsupported keypad");
    }
    let parent = unsafe { libc::getppid() };
    if parent <= 1
        || fs::read_link(format!("/proc/{parent}/exe"))? != fs::read_link("/proc/self/exe")?
    {
        bail!("missing gateway");
    }
    let fds: [RawFd; 2] = std::env::args()
        .skip(2)
        .map(|s| s.parse::<i32>())
        .collect::<Result<Vec<_>, _>>()?
        .try_into()
        .map_err(|_| anyhow!("missing keypad handles"))?;
    let (_, device) = play_pause::keypad(&fs::read_to_string("/proc/bus/input/devices")?)?;
    for &fd in &fds {
        validate(fd, &device)?;
    }
    // stdin was supplied as one end of a private socketpair by Lease::start.
    let mut pipe = unsafe { UnixStream::from_raw_fd(0) };
    pipe.set_read_timeout(Some(LEASE))?;
    pipe.set_write_timeout(Some(Duration::from_millis(250)))?;
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"street-pp".as_ptr());
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
    let _reset = Restore(fds);
    let mut first = true;
    let mut msg = [0u8];
    while pipe.read_exact(&mut msg).is_ok() && msg == [1] {
        for &fd in &fds {
            if first {
                mask(fd, Some(FILTER))?;
            }
            if mask(fd, None)? != FILTER {
                bail!("Street filter changed");
            }
        }
        first = false;
        pipe.write_all(&[1])?;
    }
    Ok(())
}

pub(super) struct Lease {
    child: Child,
    pipe: UnixStream,
    files: [OwnedFd; 2],
}
impl Lease {
    pub(super) fn start(device: &Path) -> Result<Self> {
        let files = subscriptions(device)?;
        let fds = files.each_ref().map(AsRawFd::as_raw_fd);
        let (pipe, peer) = UnixStream::pair()?;
        pipe.set_read_timeout(Some(Duration::from_millis(650)))?;
        pipe.set_write_timeout(Some(Duration::from_millis(250)))?;
        let mut cmd = Command::new("/proc/self/exe");
        cmd.arg(GUARD)
            .args(fds.map(|fd| fd.to_string()))
            .stdin(Stdio::from(OwnedFd::from(peer)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        // Only these two descriptors need to survive exec; fcntl is
        // async-signal-safe and the parent retains CLOEXEC on its handles.
        unsafe {
            cmd.pre_exec(move || {
                for fd in fds {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        Ok(Self {
            child: cmd.spawn()?,
            pipe,
            files,
        })
    }
    pub(super) fn renew(&mut self) -> Result<()> {
        self.pipe.write_all(&[1])?;
        let mut ok = [0u8];
        self.pipe.read_exact(&mut ok)?;
        if ok != [1] {
            bail!("Street filter not ready");
        }
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.pipe.shutdown(std::net::Shutdown::Both);
        for _ in 0..25 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
        restore(&self.files.each_ref().map(AsRawFd::as_raw_fd));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn street_mask_changes_only_pp() {
        assert_eq!(std::mem::size_of::<InputMask>(), 16);
        for code in 0..768 {
            assert_eq!(FILTER[code / 8] & (1 << (code % 8)) == 0, code == 119);
        }
    }
    #[test]
    fn street_no_subscription_on_fixture() {
        assert!(subscriptions(Path::new("/dev/fixture-pp")).is_err());
    }
}
