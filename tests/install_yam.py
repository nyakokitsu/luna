"""Exercise the POSIX client and the shared device script without a station."""
import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
PACKAGE = b"fixture for yandexmini_2"
TARGET = "yandexmini_2"


def executable(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("#!/bin/sh\nset -eu\n" + text)
    path.chmod(0o755)


def main():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        tools = root / "tools"
        tools.mkdir()
        script = root / "install-yam.sh"
        script.write_bytes((ROOT / script.name).read_bytes())
        device = (ROOT / "tools/install-yam-device.sh").read_text()
        for prefix in ["/etc/init.d", "/data/"]:
            device = device.replace(prefix, tmp + prefix)
        (tools / "install-yam-device.sh").write_text(device)
        hashes = (ROOT / "tools/luna-yam.sha256").read_text().splitlines()
        assert all(re.fullmatch(r"[a-f0-9]{64}  0\.2\.43/[a-z_0-9]+\.yampkg", h) for h in hashes)
        targets = [h.split("/")[1].split(".")[0] for h in hashes]
        assert len(set(targets)) == len(targets) == 12
        path = f"0.2.43/{TARGET}.yampkg"
        digest = hashlib.sha256(PACKAGE).hexdigest()
        (tools / "luna-yam.sha256").write_text(f"{digest}  {path}\n")
        payload = root / "local package.yampkg"
        payload.write_bytes(PACKAGE)
        init = root / "etc/init.d/S99luna"
        init.parent.mkdir(parents=True)
        state = root / "list"
        state.touch()
        log = root / "log"
        env = dict(os.environ, PATH=tmp + os.pathsep + os.environ["PATH"], LAB=tmp,
                   TMPDIR=tmp, PAYLOAD=str(payload), ADB_SERIAL="")
        executable(root / "curl", r'''
echo download >>"$LAB/log"
[ "$8" = https://repo.yse.wtf/v2/packages/yam/luna/0.2.43/yandexmini_2.yampkg ]
[ "$9" = -o ]
if [ "$FAULT" = timeout ]; then printf partial >"${10}"; exit 28; fi
cp "$PAYLOAD" "${10}"
''')
        executable(root / "adb", r'''
if [ "$1" = get-serialno ]; then echo fixture; exit; fi
[ "$1" = -s ] && [ "$2" = fixture ] || exit 5
case "$3 $4" in
  "shell sh -s probe "*)
    sh -s probe 0.2.43 ;;
  "shell mktemp "*)
    if [ "$FAULT" = path ]; then echo '/tmp/luna-yam.abc/..'; exit; fi
    mkdir "$LAB/stage"
    echo /tmp/luna-yam.abc123 ;;
  "push "*)
    echo push >>"$LAB/log"
    [ "$5" = /tmp/luna-yam.abc123/luna.yampkg ]
    [ "$FAULT" != push ] || exit 8
    cp "$4" "$LAB/stage/luna.yampkg"
    if [ "$FAULT" = damage ]; then echo bad >>"$LAB/stage/luna.yampkg"; fi
    if [ "$FAULT" = race ]; then echo foreign >"$LAB/etc/init.d/S99luna"; fi ;;
  "shell sh -s install "*)
    set -- $4
    [ "$6" = /tmp/luna-yam.abc123 ]
    sh -s install "$4" "$5" "$LAB/stage" "$7" ;;
  "shell rm -f "*)
    echo cleanup >>"$LAB/log"
    rm -f "$LAB/stage/luna.yampkg"
    rmdir "$LAB/stage" ;;
  *) exit 9 ;;
esac
''')
        runner = root / "data/yam/bin/yam-run"

        def run(label, expected, *args, fault="", events="", success=False):
            log.write_text("")
            p = subprocess.run(["sh", str(script), *args], env=dict(env, FAULT=fault),
                               capture_output=True, text=True, timeout=10)
            assert (p.returncode == 0) == success and expected in p.stdout + p.stderr, (label, p)
            assert log.read_text().split() == events.split(), (label, log.read_text())
            assert not (root / "stage").exists() and not list(root.glob("luna-yam.*"))
            print("ok", label)

        local = ["--allow-lan", "--package", str(payload)]
        run("missing YAM", "install YAM first", *local)
        executable(runner, r'''
export YAM_PLATFORM='yandexmini_2'
case "$1" in
  list) [ "$FAULT" != list ] || exit 1; cat "$LAB/list" ;;
  install)
    [ "$2" = --yes ] && cmp "$3" "$PAYLOAD"
    echo install >>"$LAB/log"
    [ "$FAULT" != reject ] || exit 7
    [ "$FAULT" != unregistered ] || exit 0
    printf 'yam/luna\t0.2.43\tyandexmini_2\n' >"$LAB/list"
    echo '# Managed by Luna YAM package' >"$LAB/etc/init.d/S99luna"
    touch "$LAB/data/yam/bin/luna"
    chmod +x "$LAB/etc/init.d/S99luna" "$LAB/data/yam/bin/luna" ;;
  *) exit 6 ;;
esac
''')
        stub = runner.read_text()
        pins = tools / "luna-yam.sha256"
        fixture_pins = pins.read_text()
        pins.write_text("\n".join(hashes) + "\n")
        for profile in targets:
            runner.write_text(stub.replace(TARGET, profile))
            run(f"YAM profile {profile}", "confirm with --allow-lan", "--platform", profile)
        runner.write_text(stub)
        pins.write_text(fixture_pins)
        run("profile mismatch", "YAM uses yandexmini_2", *local, "--platform", "cucumber")
        run("LAN consent", "confirm with --allow-lan")
        run("YAM list failure", "yam list failed", *local, fault="list")
        init.write_text("# Managed by Luna\n")
        run("standalone", "owns", *local)
        assert init.read_text() == "# Managed by Luna\n"
        init.unlink()
        init.symlink_to(root / "missing")
        run("symlink", "refusing symlink", *local)
        init.unlink()
        standalone = root / "data/quazar/luna/bin/luna"
        standalone.parent.mkdir(parents=True)
        standalone.touch()
        run("standalone without hook", "standalone Luna found", *local)
        standalone.unlink()
        state.write_text("yam/luna\t0.2.43\tyandexmini_2\n")
        run("incomplete existing package", "incomplete yam/luna", *local)
        state.write_text("yam/luna\t0.2.44\tyandexmini_2\n")
        run("no downgrade", "already registered", *local)
        state.write_text("")
        run("interrupted download", "download failed", "--allow-lan", fault="timeout", events="download")
        payload.write_bytes(b"partial")
        run("wrong package", "SHA-256 mismatch", *local)
        payload.write_bytes(PACKAGE)
        run("unsafe temp path", "invalid staging path", *local, fault="path")
        for fault, error in [("push", "push failed"), ("damage", "mismatch after"),
                             ("race", "owns"), ("reject", "yam install failed"),
                             ("unregistered", "missing after installation")]:
            events = "push install cleanup" if fault in ("reject", "unregistered") else "push cleanup"
            run(fault, error, *local, fault=fault, events=events)
            if fault == "race":
                assert init.read_text() == "foreign\n"
                init.unlink()
        run("online", "Registered", "--allow-lan", events="download push install cleanup", success=True)
        run("repeat offline", "already installed", success=True)
        for name in ("install.sh", "install.ps1"):
            text = (ROOT / name).read_text()
            start = text.index('root="$LUNA_ROOT"; init=')
            end = text.index('echo "Luna removed"', start)
            uninstall = text[start:end].replace("/etc/init.d", str(init.parent))
            p = subprocess.run(["sh", "-es"], input=uninstall, text=True, capture_output=True,
                               env=dict(env, LUNA_ROOT=tmp))
            assert p.returncode and "refusing to remove" in p.stderr and init.exists(), name
            print("ok", name, "preserves YAM hook")
        state.write_text("")
        init.unlink()
        (runner.parent / "luna").unlink()
        run("local with spaces", "Registered", *local, "--serial", "fixture",
            events="push install cleanup", success=True)


if __name__ == "__main__":
    main()
