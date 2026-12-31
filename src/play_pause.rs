//! Short presses of Street's dedicated play/pause key, scoped to a live sender.
//! Never grab the shared keypad or expose any other key to a plugin.
use super::*;
use std::os::unix::io::AsRawFd;

const KEY_PAUSE: u16 = 119;
const PERMISSION: &str = "input.play_pause";
type Handle = Arc<std::sync::Mutex<Reader>>;
pub(super) type Readers = Arc<Mutex<HashMap<String, Slot>>>;
pub(super) struct Slot {
    token: String,
    epoch: u64,
    cancel: Arc<AtomicBool>,
    reader: Handle,
}
impl Drop for Slot {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub(super) fn keypad(listing: &str) -> Result<(String, PathBuf)> {
    let mut found = list_input_devices(listing)
        .into_iter()
        .filter(|(name, _)| name == "adc_keypad");
    let device = found.next().context("missing Street keypad")?;
    if found.next().is_some() {
        bail!("ambiguous Street keypad")
    }
    Ok(device)
}

fn open() -> Result<InputReader> {
    let device = keypad(&fs::read_to_string("/proc/bus/input/devices")?)?;
    let input = InputReader::open(&[device])?;
    let file = &input.sources[0].file;
    let mut bits = [0u8; 96];
    let request: libc::c_ulong = (2 << 30) | (96 << 16) | ((b'E' as libc::c_ulong) << 8) | 0x21;
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), request as _, bits.as_mut_ptr()) };
    if rc < 0 || bits[KEY_PAUSE as usize / 8] & (1 << (KEY_PAUSE % 8)) == 0 {
        bail!("missing Street play/pause key")
    }
    Ok(input)
}

fn supported(id: &str, model: &str) -> bool {
    id == "airplay.airplay-luna" && model == "mango"
}

pub(super) fn available(id: &str, model: &str) -> bool {
    supported(id, model) && quasar_volume::mango_logical_volume() && open().is_ok()
}

#[derive(Default)]
struct ShortPress {
    down: Option<i64>,
    last: Option<i64>,
}

impl ShortPress {
    fn consume(&mut self, e: InputEvent) -> bool {
        if e.kind != 1 || e.code != KEY_PAUSE || e.device != "adc_keypad" {
            return false;
        }
        match e.value {
            1 => {
                self.down.get_or_insert(e.time_ms);
                false
            }
            0 => {
                let Some(start) = self.down.take() else {
                    return false;
                };
                // The shortest observed press on this board was 16 ms.
                if !(8..=600).contains(&e.time_ms.saturating_sub(start))
                    || self
                        .last
                        .is_some_and(|t| (0..100).contains(&e.time_ms.saturating_sub(t)))
                {
                    return false;
                }
                self.last = Some(e.time_ms);
                true
            }
            _ => {
                self.down = None;
                false
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Reader {
    input: Option<InputReader>,
    lease: Option<street_mask::Lease>,
    key: ShortPress,
    epoch: u64,
    touched: Option<Instant>,
}
impl Reader {
    fn next(&mut self, epoch: u64, cancel: &AtomicBool) -> Result<Option<i64>> {
        // A slow poll is not a new sender. Reopening the input fd here
        // drops its queue and can split one physical press across readers.
        // An expired guard refuses renewal, causing a clean reset instead.
        if self.epoch != epoch || self.touched.is_none() {
            *self = Self::default();
        }
        if self.input.is_none() {
            self.input = Some(open()?);
            let fd = self.input.as_ref().unwrap().sources[0].file.as_raw_fd();
            let device = fs::read_link(format!("/proc/self/fd/{fd}"))?;
            self.lease = Some(street_mask::Lease::start(&device)?);
            self.epoch = epoch;
        }
        if let Some(lease) = self.lease.as_mut() {
            lease.renew()?;
        }
        let deadline = Instant::now() + Duration::from_millis(850);
        self.touched = Some(Instant::now());
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let Some(event) = self
                .input
                .as_mut()
                .unwrap()
                .next(left.as_millis() as u64, cancel)?
            else {
                return Ok(None);
            };
            let time = event.time_ms;
            if self.key.consume(event) {
                return Ok(Some(time));
            }
        }
        Ok(None)
    }
}

#[derive(Deserialize)]
pub(super) struct Poll {
    #[serde(default)]
    release: bool,
    epoch: u64,
}

pub(super) async fn next(
    State(a): State<App>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(poll): Json<Poll>,
) -> Result<Json<Option<i64>>, ApiError> {
    runtime_permission(&a, &id, &headers, PERMISSION).await?;
    if poll.epoch == 0
        || !supported(&id, &a.device.lock().await.model)
        || !quasar_volume::mango_logical_volume()
    {
        return Err(ApiError(anyhow!("Street keypad unavailable")));
    }
    let token = runtime_token(&headers)?;
    let (reader, cancel) = {
        let mut readers = a.play_pause_readers.lock().await;
        let same = readers
            .get(&id)
            .is_some_and(|r| r.token == token && r.epoch == poll.epoch);
        if poll.release {
            if same {
                readers.remove(&id);
            }
            return Ok(Json(None));
        }
        if !same {
            readers.insert(
                id.clone(),
                Slot {
                    token: token.to_owned(),
                    epoch: poll.epoch,
                    reader: Handle::default(),
                    cancel: Arc::default(),
                },
            );
        }
        let slot = &readers[&id];
        (slot.reader.clone(), slot.cancel.clone())
    };
    // Drop idle input fds and reap an expired guard even on a lost HTTP
    // connection. Its own shorter watchdog is independent of this task.
    let weak = Arc::downgrade(&reader);
    tokio::spawn(async move {
        tokio::time::sleep(street_mask::LEASE + Duration::from_millis(400)).await;
        if let Some(handle) = weak.upgrade() {
            if let Ok(mut r) = handle.try_lock() {
                if r.touched.is_some_and(|t| t.elapsed() > street_mask::LEASE) {
                    *r = Reader::default();
                }
            }
        }
    });
    let click = task::spawn_blocking(move || {
        let mut guard = reader
            .try_lock()
            .map_err(|_| anyhow!("play/pause poll busy"))?;
        if cancel.load(Ordering::Acquire) {
            return Ok::<_, anyhow::Error>(None);
        }
        let result = guard.next(poll.epoch, &cancel);
        if cancel.load(Ordering::Acquire) {
            *guard = Reader::default();
            return Ok(None);
        }
        if result.is_err() {
            *guard = Reader::default();
        }
        result
    })
    .await??;
    runtime_permission(&a, &id, &headers, PERMISSION).await?;
    Ok(Json(click))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: u16, value: i32, time_ms: i64) -> InputEvent {
        InputEvent {
            device: "adc_keypad".into(),
            kind: 1,
            code,
            value,
            time_ms,
        }
    }

    #[test]
    fn street_capability_and_poll_share_the_same_scope() {
        assert!(supported("airplay.airplay-luna", "mango"));
        assert!(!supported("airplay.airplay-luna", "yandexstation_2"));
        assert!(!supported("airplay.music-light", "mango"));
        assert!(!supported("airplay.airplay-luna.test", "mango"));
    }

    #[test]
    fn street_keypad_by_name_not_event_number() {
        let source = "N: Name=\"adc_keypad\"\nH: Handlers=kbd event7\n\n";
        assert_eq!(
            keypad(source).unwrap().1,
            PathBuf::from("/dev/input/event7")
        );
        assert!(keypad(&source.repeat(2)).is_err());
        assert!(keypad(&source.replace("adc_keypad", "input_btrcu")).is_err());
    }
    #[test]
    fn street_short_press_filters_shared_keypad() {
        let mut p = ShortPress::default();
        for code in [114, 115, 152, 237, 582] {
            assert!(!p.consume(key(code, 1, 1)));
            assert!(!p.consume(key(code, 0, 110)));
        }
        for (start, held, accept) in [
            (0, 5, false),
            (100, 16, true),
            (125, 15, false),
            (500, 129, true),
            (800, 700, false),
            (2000, 145, true),
        ] {
            assert!(!p.consume(key(119, 1, start)));
            assert_eq!(p.consume(key(119, 0, start + held)), accept);
            assert!(!p.consume(key(119, 0, start + held)));
        }
        assert!(!p.consume(key(119, 1, 3000)));
        assert!(!p.consume(key(119, 2, 3150)));
        assert!(!p.consume(key(119, 0, 3250)));
        assert!(!p.consume(key(119, 1, 3500)));
        assert!(!p.consume(key(119, 0, 3400)));
    }

    #[test]
    fn street_reader_decodes_syn_and_ignores_volume_keys() {
        use std::os::fd::OwnedFd;
        use std::os::unix::net::UnixStream;
        let (rx, mut tx) = UnixStream::pair().unwrap();
        let mut reader = Reader {
            epoch: 5,
            // Deliberately exceed both former first-poll deadlines.
            touched: Some(Instant::now() - Duration::from_millis(2600)),
            input: Some(InputReader {
                sources: vec![InputSource {
                    name: "adc_keypad".into(),
                    file: fs::File::from(OwnedFd::from(rx)),
                }],
                pending: Default::default(),
            }),
            ..Default::default()
        };
        for (ms, kind, code, value) in [
            (0, 1, 115, 1),
            (50, 1, 115, 0),
            (100, 1, 119, 1),
            (100, 0, 0, 0),
            (116, 1, 119, 0),
            (116, 0, 0, 0),
            (420, 1, 119, 1),
            (565, 1, 119, 0),
        ] {
            let mut record = Vec::new();
            record.extend_from_slice(&(1 as libc::c_long).to_ne_bytes());
            record.extend_from_slice(&((ms * 1000) as libc::c_long).to_ne_bytes());
            record.extend_from_slice(&(kind as u16).to_ne_bytes());
            record.extend_from_slice(&(code as u16).to_ne_bytes());
            record.extend_from_slice(&(value as i32).to_ne_bytes());
            tx.write_all(&record).unwrap();
        }
        assert_eq!(reader.next(5, &AtomicBool::new(false)).unwrap(), Some(1116));
        assert_eq!(reader.next(5, &AtomicBool::new(false)).unwrap(), Some(1565));
    }

    #[test]
    fn street_release_cancels_pending_key_read() {
        let cancel = Arc::new(AtomicBool::new(false));
        let slot = Slot {
            token: "test".into(),
            epoch: 5,
            cancel: cancel.clone(),
            reader: Handle::default(),
        };
        drop(slot);
        assert!(cancel.load(Ordering::Acquire));
    }
}
