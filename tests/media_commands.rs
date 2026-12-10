//! The media entry points share Luna's executable but do not start its daemon.
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

fn luna() -> Command {
    Command::new(env!("CARGO_BIN_EXE_luna"))
}

#[test]
fn discovers_the_abi_without_station_services() {
    let output = luna().arg("capabilities").env("PATH", "").output().unwrap();
    assert!(output.status.success());
    let caps: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(caps["api"], 1);
    for key in [
        "pcm_now",
        "clocked_pcm",
        "decode",
        "native_configured",
        "music_palette_configured",
    ] {
        assert!(caps[key].is_boolean(), "missing capability: {key}");
    }
}

#[test]
fn ordinary_pcm_uses_the_firmware_player_with_raw_stereo_input() {
    let dir = std::env::temp_dir().join(format!("luna-pcm-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let player = dir.join("aplay");
    std::fs::write(&player, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n/bin/cat\n").unwrap();
    std::fs::set_permissions(&player, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut child = luna()
        .arg("pcm-now")
        .env("PATH", &dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"samples").unwrap();
    let result = child.wait_with_output().unwrap();
    std::fs::remove_file(player).unwrap();
    std::fs::remove_dir(dir).unwrap();
    assert!(result.status.success());
    assert_eq!(
        result.stdout,
        b"-q\n-D\ndefault\n-t\nraw\n-f\nS16_LE\n-c\n2\n-r\n48000\nsamples"
    );
}

#[test]
fn rejects_invalid_transport_before_contacting_the_firmware() {
    for args in [
        ["track", "abc", "0", "3000"],
        ["track", "100", "3000", "3000"],
        ["track", "100", "0", "1200001"],
    ] {
        let output = luna().args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
}
