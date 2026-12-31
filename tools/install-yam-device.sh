#!/bin/sh
# Sent over adb by both host installers. Only the standard YAM v2 layout.
set -eu
fail() { echo "Luna: $*" >&2; exit 1; }
yam=/data/yam/bin/yam-run
init=/etc/init.d/S99luna
[ -x "$yam" ] || fail "install YAM first: $yam is missing"
# Use the profile selected by the YAM installer. Never source the wrapper
# or override its target with a guess based on a hostname.
target=$(sed -n "s/^export YAM_PLATFORM='\([a-z0-9_]*\)'$/\1/p" "$yam")
case "$target" in ''|*[!a-z0-9_]*) fail "cannot identify the YAM profile" ;; esac
check_state() {
  [ ! -L "$init" ] || fail "refusing symlink: $init"
  if [ -e "$init" ]; then
    [ -f "$init" ] && grep -Fqx '# Managed by Luna YAM package' "$init" ||
      fail "standalone Luna or another service owns $init; see README"
  fi
  rows=$("$yam" list </dev/null) || fail "yam list failed"
  installed=$(printf '%s\n' "$rows" | awk '$1 == "yam/luna" {print $2, $3}') ||
    fail "cannot read yam list"
  if [ -n "$installed" ]; then
    [ "$installed" = "$version $target" ] ||
      fail "yam/luna $installed is already registered; use YAM to manage it"
    [ -x /data/yam/bin/luna ] && [ -x "$init" ] ||
      fail "incomplete yam/luna installation; check yam doctor"
    return 0
  fi
  [ ! -e "$init" ] || fail "$init exists without a registered yam/luna; check yam doctor"
  [ ! -e /data/quazar/luna/bin/luna ] || fail "standalone Luna found; see README"
  [ ! -e /data/yam/bin/luna ] && [ ! -L /data/yam/bin/luna ] ||
    fail "unregistered YAM binary; check yam doctor"
  return 1
}

version=$2
case "$1" in
  probe)
    if check_state; then echo "installed $target"; else echo "ready $target"; fi
    ;;
  install)
    [ "$target" = "$3" ] || fail "YAM profile changed"
    package=$4/luna.yampkg
    [ -f "$package" ] && [ ! -L "$package" ] || fail "missing package"
    digest=$(sha256sum "$package") || fail "sha256sum failed"
    [ "${digest%% *}" = "$5" ] || fail "SHA-256 mismatch after adb push"
    if ! check_state; then
      [ -d /etc/init.d ] || fail "/etc/init.d is missing"
      "$yam" install --yes "$package" </dev/null >&2 || fail "yam install failed"
      check_state || fail "yam/luna missing after installation"
    fi
    echo "installed $target"
    ;;
  *) fail "invalid installer phase" ;;
esac
exit 0
