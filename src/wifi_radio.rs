//! Passive wlan0 identification. No commands, network requests or interface changes.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

const CATALOG: &str = include_str!("wifi_radios.json");
const DRIVERS: &[(&str, &str, &str, &str, &str)] = &[
    ("vlsicomm", "Amlogic W1", "extra", "aml_sdio", ""),
    (
        "w2l",
        "Amlogic W2L",
        "extra/fullmac",
        "w2l_comm",
        "lib/firmware/w2l/wifi_w2l_fw_sdio.bin",
    ),
    (
        "moal",
        "NXP SD8997",
        "extra",
        "mlan",
        "lib/firmware/mrvl/sd8997_uapsta.bin",
    ),
    (
        "88x2cs",
        "Realtek RTL88x2CS",
        "kernel/drivers/net/wireless/realtek/rtl8822cs",
        "",
        "",
    ),
    (
        "sprdwl_ng",
        "Unisoc Marlin",
        "kernel/uwe5621",
        "uwe5621_bsp_sdio",
        "lib/firmware/wcnmodem.bin",
    ),
    (
        "dhd",
        "Broadcom DHD",
        "kernel/broadcom/wifi",
        "",
        "etc/wifi/6212a/fw_bcm43438a1.bin",
    ),
];
fn text(p: impl AsRef<Path>) -> String {
    fs::read_to_string(p)
        .unwrap_or_default()
        .trim_matches(|c: char| c.is_whitespace() || c == '\0')
        .into()
}

fn digest(mut r: impl Read) -> Option<String> {
    let mut h = Sha256::new();
    let size = io::copy(&mut (&mut r).take(16 * 1024 * 1024 + 1), &mut h).ok()?;
    (1..=16 * 1024 * 1024)
        .contains(&size)
        .then(|| format!("{:x}", h.finalize()))
}

fn hash(p: impl AsRef<Path>) -> Option<String> {
    digest(fs::File::open(p).ok()?)
}

fn number(s: &str) -> bool {
    !s.is_empty() && s.len() <= 16 && s.bytes().all(|b| b.is_ascii_digit())
}

fn linked(p: PathBuf) -> Option<String> {
    let target = fs::canonicalize(p).ok()?;
    Some(target.file_name()?.to_str()?.into())
}

fn attr(s: &str, prefix: &str) -> Option<String> {
    s.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .map(|v| v.trim_matches('"').to_owned())
}

fn bus_ok(module: &str, id: &str) -> bool {
    match module {
        "vlsicomm" => id == "8888:8888",
        "w2l" => id == "1b8e:0840",
        "moal" => id == "02df:9141",
        "88x2cs" => matches!(id, "024c:c822" | "024c:d821"),
        "dhd" => id == "02d0:a9a6",
        // The verified Mini uses a platform device, not a direct SDIO binding.
        "sprdwl_ng" => id.is_empty() || id == "0000:0000",
        _ => false,
    }
}

fn inspect(root: &Path, arch: &str) -> Value {
    let wlan = root.join("sys/class/net/wlan0");
    let phy = wlan.join("phy80211");
    let build = attr(&text(root.join("etc/os-release")), "BUILD_ID=").filter(|s| number(s));
    let kernel = text(root.join("proc/sys/kernel/osrelease"));
    let kernel = if kernel.len() <= 64
        && kernel.starts_with(|c: char| c.is_ascii_digit())
        && kernel
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c))
    {
        kernel
    } else {
        String::new()
    };
    let mut out = json!({"schema":1,"kernel":kernel,"arch":arch,"build":build,"status":"no-phy"});
    if !number(&text(phy.join("index"))) {
        return out;
    }
    let mut bindings = Vec::new();
    let mut ids = Vec::new();
    let mut drivers = Vec::new();
    for dev in [wlan.join("device"), phy.join("device")] {
        if let Some(id) = attr(&text(dev.join("uevent")), "SDIO_ID=") {
            if id.len() != 9
                || id.as_bytes()[4] != b':'
                || !id
                    .bytes()
                    .enumerate()
                    .all(|(i, c)| i == 4 || c.is_ascii_hexdigit())
            {
                out["status"] = json!("bad-sdio");
                return out;
            }
            ids.push(id.to_ascii_lowercase());
        }
        if let Some(driver) = linked(dev.join("driver")) {
            drivers.push(driver);
        }
        if let Some(m) = linked(dev.join("driver/module")) {
            bindings.push(m);
        }
    }
    ids.dedup();
    let id = ids.first().map(String::as_str).unwrap_or("");
    out["sdio"] = json!(id);
    let active: Vec<_> = DRIVERS
        .iter()
        .filter(|(m, ..)| text(root.join("sys/module").join(m).join("initstate")) == "live")
        .collect();
    if active.len() != 1 || ids.len() > 1 {
        out["status"] = json!(if active.is_empty() {
            "unknown-driver"
        } else {
            "ambiguous"
        });
        return out;
    }
    let &(module, family, dir, aux, fw) = active[0];
    out["module"] = json!(module);
    out["family"] = json!(family);
    let bound = bindings.iter().all(|s| s == module || s == aux)
        && (!bindings.is_empty()
            || (module == "vlsicomm" && drivers.iter().any(|d| d == "aml_w1_sdio")));
    let mut fp = json!({"arch":arch,"kernel":kernel,"build":build,"module":module});
    let modules = root.join("lib/modules").join(&kernel).join(dir);
    for (name, file, note) in [(module, "ko", "note"), (aux, "support", "support_note")] {
        fp[file] = json!((!name.is_empty())
            .then(|| hash(modules.join(format!("{name}.ko"))))
            .flatten());
        fp[note] = json!((!name.is_empty())
            .then(|| hash(root.join(format!("sys/module/{name}/notes/.note.gnu.build-id"))))
            .flatten());
    }
    fp["firmware"] = json!((!fw.is_empty()).then(|| hash(root.join(fw))).flatten());
    out["fingerprint"] = fp.clone();
    let cfg = fs::File::open(root.join("proc/config.gz"))
        .ok()
        .and_then(|f| digest(flate2::read::GzDecoder::new(f)));
    out["kernel_config"] = json!(cfg);
    if !bound
        || (!aux.is_empty() && text(root.join("sys/module").join(aux).join("initstate")) != "live")
        || !bus_ok(module, id)
        || (module == "sprdwl_ng" && !drivers.iter().any(|d| d == "unisoc_wifi"))
    {
        out["status"] = json!("binding-mismatch");
        return out;
    }
    if module == "dhd"
        && json!(hash(root.join("etc/wifi/6212a/fw_bcm43438a1_apsta.bin"))) != fp["firmware"]
    {
        out["status"] = json!("firmware-mismatch");
        return out;
    }
    // Older builds omit BUILD_ID. An expected file or a live build note
    // must never match by simply being absent on both sides.
    if fp["ko"].is_null()
        || fp["note"].is_null()
        || (!aux.is_empty() && (fp["support"].is_null() || fp["support_note"].is_null()))
        || (!fw.is_empty() && fp["firmware"].is_null())
    {
        out["status"] = json!("unknown-build");
        return out;
    }
    let rows: Vec<Value> = serde_json::from_str(CATALOG).expect("compiled radio list");
    let mut matching = rows.into_iter().filter(|row| {
        let mut fields = row.clone();
        let Some(object) = fields.as_object_mut() else {
            return false;
        };
        object.remove("board");
        fields == fp
    });
    let Some(row) = matching.next() else {
        out["status"] = json!("unknown-build");
        return out;
    };
    if matching.next().is_some() {
        out["status"] = json!("ambiguous");
        return out;
    }
    out["board"] = row["board"].clone();
    out["status"] = json!("matched");
    out
}

pub fn scan() -> Value {
    inspect(Path::new("/"), std::env::consts::ARCH)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_unique_stock_modules() {
        let rows: Vec<Value> = serde_json::from_str(CATALOG).unwrap();
        let mut modules = std::collections::HashSet::new();
        for row in &rows {
            let ko = row["ko"].as_str().unwrap();
            assert_eq!(ko.len(), 64);
            assert!(modules.insert(ko));
            assert!(DRIVERS.iter().any(|(name, ..)| row["module"] == *name));
        }
        assert!(!modules.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn requires_a_live_bound_radio_and_never_reports_network_identity() {
        let root = std::env::temp_dir().join(format!("radio-{}", uuid::Uuid::new_v4()));
        let write = |path: &str, data: &str| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, data).unwrap();
        };
        let scan = || inspect(&root, "aarch64");
        write("etc/os-release", "BUILD_ID=123\nSERIAL=private-value");
        write("sys/class/net/wlan0/address", "private-value");
        write("lib/modules/4.9/extra/vlsicomm.ko", "stock file alone");
        assert_eq!(scan()["status"], "no-phy");
        write("proc/sys/kernel/osrelease", "4.9");
        write("sys/class/net/wlan0/phy80211/index", "0");
        write(
            "sys/class/net/wlan0/device/uevent",
            "SDIO_ID=8888:8888\nSSID=private-value",
        );
        assert_eq!(scan()["status"], "unknown-driver");
        write("sys/module/vlsicomm/initstate", "live");
        write("sys/module/aml_sdio/initstate", "live");
        assert_eq!(scan()["status"], "binding-mismatch");
        fs::create_dir_all(root.join("sys/class/net/wlan0/device/driver")).unwrap();
        std::os::unix::fs::symlink(
            root.join("sys/module/vlsicomm"),
            root.join("sys/class/net/wlan0/device/driver/module"),
        )
        .unwrap();
        let report = scan();
        assert_eq!(report["family"], "Amlogic W1");
        assert_eq!(report["status"], "unknown-build");
        assert!(!report.to_string().contains("private-value"));
        write("sys/module/dhd/initstate", "live");
        assert_eq!(scan()["status"], "ambiguous");
        write("sys/class/net/wlan0/device/uevent", "SDIO_ID=private-value");
        assert_eq!(scan()["status"], "bad-sdio");
        assert!(!scan().to_string().contains("private-value"));
        fs::remove_dir_all(root).unwrap();
    }
}
