//! Station Street (mango) RGB sysfs channels.
//!
//! `/sys/class/leds/mango:{red,green,blue}:logo0..2` is present on both
//! revisions. `ring1..4` is optional as a whole. Each zone starts under
//! a firmware trigger (`ledfb-ring` / `ledfb-logo`). A direct
//! `brightness` write is ignored until the trigger is detached, so this
//! backend saves the original brightness and trigger of a zone, writes with
//! the trigger set to `none`, and puts both back when the indicator is
//! released. It never takes over a zone that another writer has changed.
//!
//! Framebuffer numbering and sizes do not identify the RGB zones.

use anyhow::{bail, Result};
use luna::LedBackend;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
};

pub(super) const LED_ROOT: &str = "/sys/class/leds";
pub(super) const RING_COUNT: usize = 4;
pub(super) const LOGO_COUNT: usize = 3;
/// Ring nodes are numbered from 1 (`ring1..ring4`), logo nodes from 0.
const RING_FIRST: usize = 1;
const LOGO_FIRST: usize = 0;

// Only a completely absent ring is optional. If even one RGB node is
// present or unreadable, validate the entire ring when opening the backend.
pub(super) fn has_ring(root: &Path) -> bool {
    (RING_FIRST..RING_FIRST + RING_COUNT).any(|i| {
        ["red", "green", "blue"].iter().any(|c| {
            let path = root.join(format!("mango:{c}:ring{i}"));
            !matches!(fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        })
    })
}

pub(super) fn create_led_backend<const WITH_RING: bool>() -> Result<Box<dyn LedBackend>> {
    Ok(Box::new(Indicators::open(Path::new(LED_ROOT), WITH_RING)?))
}

struct Saved {
    values: Vec<(PathBuf, String, String)>,
    last: Vec<u8>,
}

struct Indicators {
    root: PathBuf,
    has_ring: bool,
    ring: Mutex<Option<Saved>>,
    logo: Mutex<Option<Saved>>,
}

fn selected(text: &str) -> Result<String> {
    if let Some(name) = text
        .split_whitespace()
        .find_map(|s| s.strip_prefix('[')?.strip_suffix(']'))
    {
        return Ok(name.to_owned());
    }
    // Most kernels render the trigger as "none [ledfb-ring]"; the emulator's
    // sysfs bridge returns the active trigger as a bare word instead.
    let words: Vec<&str> = text.split_whitespace().collect();
    match words.as_slice() {
        [name] => Ok((*name).to_owned()),
        _ => bail!("LED trigger has no selected value"),
    }
}

impl Indicators {
    fn paths(&self, zone: &str, count: usize, first: usize) -> Vec<PathBuf> {
        (0..count)
            .flat_map(|i| {
                let index = first + i;
                ["red", "green", "blue"]
                    .map(move |c| self.root.join(format!("mango:{c}:{zone}{index}")))
            })
            .collect()
    }

    fn open(root: &Path, has_ring: bool) -> Result<Self> {
        let out = Self {
            root: root.into(),
            has_ring,
            ring: Mutex::new(None),
            logo: Mutex::new(None),
        };
        let ring_count = if has_ring { RING_COUNT } else { 0 };
        for p in out
            .paths("ring", ring_count, RING_FIRST)
            .into_iter()
            .chain(out.paths("logo", LOGO_COUNT, LOGO_FIRST))
        {
            if !p.join("brightness").is_file() || !p.join("trigger").is_file() {
                bail!("incomplete mango RGB interface: {}", p.display());
            }
        }
        Ok(out)
    }

    fn write(
        &self,
        zone: &str,
        count: usize,
        first: usize,
        frame: &[u8],
        state: &Mutex<Option<Saved>>,
    ) -> Result<()> {
        if frame.len() != count * 3 {
            bail!("incorrect mango {zone} frame length");
        }
        let mut saved = state.lock().unwrap();
        let paths = self.paths(zone, count, first);
        if saved.is_none() {
            let values = paths
                .iter()
                .map(|p| {
                    Ok((
                        p.clone(),
                        fs::read_to_string(p.join("brightness"))?.trim().to_owned(),
                        selected(&fs::read_to_string(p.join("trigger"))?)?,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            *saved = Some(Saved {
                values,
                last: Vec::new(),
            });
        }
        for (p, v) in paths.iter().zip(frame) {
            fs::write(p.join("trigger"), "none")?;
            fs::write(p.join("brightness"), v.to_string())?;
        }
        saved.as_mut().unwrap().last = frame.to_vec();
        Ok(())
    }

    fn restore(&self, state: &Mutex<Option<Saved>>) -> Result<()> {
        let mut guard = state.lock().unwrap();
        let Some(saved) = guard.take() else {
            return Ok(());
        };
        // Yield if a subsequent writer changed this zone. A sysfs fixture does
        // not render [none], while the kernel does; accept both spellings.
        let ours = saved.values.iter().zip(&saved.last).all(|((p, _, _), v)| {
            let current = fs::read_to_string(p.join("brightness")).unwrap_or_default();
            let trigger = fs::read_to_string(p.join("trigger")).unwrap_or_default();
            current.trim().parse::<u8>().ok() == Some(*v)
                && (trigger.trim() == "none" || selected(&trigger).ok().as_deref() == Some("none"))
        });
        if ours {
            for (p, value, trigger) in saved.values {
                fs::write(p.join("brightness"), value)?;
                fs::write(p.join("trigger"), trigger)?;
            }
        }
        Ok(())
    }
}

impl LedBackend for Indicators {
    fn show(&self, frame: &[u8]) -> Result<()> {
        if !self.has_ring {
            bail!("mango has no RGB ring");
        }
        self.write("ring", RING_COUNT, RING_FIRST, frame, &self.ring)
    }

    fn show_logo(&self, frame: &[u8]) -> Result<()> {
        self.write("logo", LOGO_COUNT, LOGO_FIRST, frame, &self.logo)
    }

    fn restore_ring_trigger(&self) -> Result<()> {
        self.restore(&self.ring)
    }

    fn restore_logo_trigger(&self) -> Result<()> {
        self.restore(&self.logo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("luna-mango-{name}-{}", std::process::id()));
        for (zone, first, count) in [
            ("ring", RING_FIRST, RING_COUNT),
            ("logo", LOGO_FIRST, LOGO_COUNT),
        ] {
            for i in 0..count {
                for c in ["red", "green", "blue"] {
                    let p = root.join(format!("mango:{c}:{zone}{}", first + i));
                    fs::create_dir_all(&p).unwrap();
                    fs::write(p.join("brightness"), "17").unwrap();
                    fs::write(p.join("trigger"), format!("none [ledfb-{zone}]")).unwrap();
                }
            }
        }
        root
    }

    #[test]
    fn zones_are_separate_and_restore_original_state() {
        let root = fixture("zones");
        assert!(has_ring(&root));
        let spec = super::super::spec_for(has_ring(&root));
        assert_eq!(spec.led_topology.ring_count, 4);
        assert!(spec.capabilities.contains(&"led.ring.rgb"));
        assert!(spec.capabilities.contains(&"led.logo.rgb"));
        let b = Indicators::open(&root, has_ring(&root)).unwrap();
        b.show(&vec![42; RING_COUNT * 3]).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("mango:red:logo0/brightness")).unwrap(),
            "17"
        );
        b.show_logo(&vec![23; LOGO_COUNT * 3]).unwrap();
        b.restore_ring_trigger().unwrap();
        b.restore_logo_trigger().unwrap();
        for p in b
            .paths("ring", RING_COUNT, RING_FIRST)
            .into_iter()
            .chain(b.paths("logo", LOGO_COUNT, LOGO_FIRST))
        {
            assert_eq!(fs::read_to_string(p.join("brightness")).unwrap(), "17");
            assert!(fs::read_to_string(p.join("trigger"))
                .unwrap()
                .starts_with("ledfb-"));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn logo_only_keeps_charge_and_white_channels_untouched() {
        let root = fixture("logo-only");
        for i in 1..=4 {
            for c in ["red", "green", "blue"] {
                fs::remove_dir_all(root.join(format!("mango:{c}:ring{i}"))).unwrap();
            }
        }
        let extra = [
            "mango:red:charge0",
            "mango:charge:sync",
            "mango:white:logo0",
        ];
        for name in extra {
            let dir = root.join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("brightness"), "45").unwrap();
            fs::write(dir.join("trigger"), "[original]").unwrap();
        }
        assert!(!has_ring(&root));
        let spec = super::super::spec_for(has_ring(&root));
        assert_eq!(spec.led_count, 3);
        assert_eq!(spec.led_topology.ring_count, 0);
        assert_eq!(spec.led_topology.logo_count, 3);
        assert!(spec.capabilities.contains(&"led.logo.rgb"));
        assert!(spec.capabilities.contains(&"led.logo.3"));
        assert!(!spec.capabilities.iter().any(|s| s.starts_with("led.ring")));
        let b = Indicators::open(&root, has_ring(&root)).unwrap();
        assert!(b.show(&[0; 12]).is_err());
        b.show_logo(&[31; 9]).unwrap();
        let red = root.join("mango:red:logo0/brightness");
        assert_eq!(fs::read_to_string(&red).unwrap(), "31");
        b.restore_logo_trigger().unwrap();
        assert_eq!(fs::read_to_string(&red).unwrap(), "17");
        for name in extra {
            assert_eq!(
                fs::read_to_string(root.join(name).join("brightness")).unwrap(),
                "45"
            );
            assert_eq!(
                fs::read_to_string(root.join(name).join("trigger")).unwrap(),
                "[original]"
            );
        }
        fs::remove_file(root.join("mango:red:logo2/trigger")).unwrap();
        assert!(Indicators::open(&root, has_ring(&root)).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn accepts_both_trigger_spellings() {
        assert_eq!(selected("[ledfb-ring] none").unwrap(), "ledfb-ring");
        assert_eq!(selected("ledfb-ring\n").unwrap(), "ledfb-ring");
        assert_eq!(selected("none").unwrap(), "none");
        assert!(selected("ledfb-ring none").is_err());
        assert!(selected("").is_err());
    }

    #[test]
    fn validates_layout_and_lengths() {
        let root = fixture("validate");
        let b = Indicators::open(&root, has_ring(&root)).unwrap();
        assert!(b.show(&[0; RING_COUNT * 3 - 1]).is_err());
        assert!(b.show_logo(&[0; LOGO_COUNT * 3 + 1]).is_err());
        fs::remove_dir_all(root.join("mango:red:ring1")).unwrap();
        assert!(has_ring(&root));
        assert!(Indicators::open(&root, has_ring(&root)).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn does_not_overwrite_a_new_owner() {
        let root = fixture("owner");
        let b = Indicators::open(&root, has_ring(&root)).unwrap();
        b.show(&[42; RING_COUNT * 3]).unwrap();
        fs::write(root.join("mango:red:ring1/brightness"), "99").unwrap();
        b.restore_ring_trigger().unwrap();
        assert_eq!(
            fs::read_to_string(root.join("mango:red:ring1/brightness")).unwrap(),
            "99"
        );
        fs::remove_dir_all(root).unwrap();
    }
}
