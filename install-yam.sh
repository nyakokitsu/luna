#!/bin/sh
# Install the pinned Luna package through the station's existing YAM.
set -eu
fail() { echo "Luna: $*" >&2; exit 1; }
here=$(CDPATH='' cd -P "$(dirname "$0")" && pwd)
helper=$here/tools/install-yam-device.sh
pins=$here/tools/luna-yam.sha256
serial=${ADB_SERIAL:-}
platform=''
package=''
allow_lan=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --allow-lan) allow_lan=1 ;;
    --package) package=${2:?expected local .yampkg}; shift ;;
    --platform) platform=${2:?expected YAM target}; shift ;;
    --serial) serial=${2:?expected ADB serial}; shift ;;
    --help|-h)
      echo "Usage: sh install-yam.sh --allow-lan [--package FILE] [--platform TARGET] [--serial SERIAL]"
      echo "Luna's YAM package listens on 0.0.0.0:8099. Only install on a trusted network."
      exit 0 ;;
    *) fail "unknown option: $1" ;;
  esac
  shift
done
[ -r "$helper" ] && [ -r "$pins" ] || fail "run from the Luna source distribution (tools/ required)"
command -v adb >/dev/null || fail "adb is required"
if [ -z "$serial" ]; then
  serial=$(adb get-serialno </dev/null) || fail "select one station with --serial"
  case "$serial" in ''|unknown) fail "select one station with --serial" ;; esac
fi
device() { adb -s "$serial" "$@"; }
version=$(awk 'NR == 1 {split($2,p,"/"); print p[1]}' "$pins")
printf '%s\n' "$version" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$' || fail "invalid package version"
probe=$(device shell "sh -s probe $version" <"$helper") || fail "YAM preflight failed"
probe=$(printf '%s' "$probe" | tr -d '\r')
target=${probe#* }
case "$target" in ''|*[!a-z0-9_]*) fail "invalid YAM profile" ;; esac
[ -z "$platform" ] || [ "$platform" = "$target" ] || fail "expected $platform, YAM uses $target"
path=$version/$target.yampkg
hash=$(awk -v path="$path" '$2 == path {print $1}' "$pins")
case "$hash" in *[!0-9a-f]*) fail "invalid package digest" ;; esac
[ "${#hash}" = 64 ] || fail "no pinned yam/luna for $target"
case "$probe" in
  "installed $target") echo "yam/luna $version ($target) already installed"; exit 0 ;;
  "ready $target") ;;
  *) fail "unexpected YAM preflight response" ;;
esac
echo "Station $serial: yam/luna $version ($target)"
[ "$allow_lan" = 1 ] || fail "the package exposes Luna on 0.0.0.0:8099; confirm with --allow-lan"

tmp=$(mktemp -d "${TMPDIR:-/tmp}/luna-yam.XXXXXX")
stage=''
cleanup() {
  if [ -n "$stage" ]; then
    device shell "rm -f '$stage/luna.yampkg' && rmdir '$stage'" </dev/null ||
      echo "Check temporary directory $stage on the station" >&2
  fi
  rm -rf "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
file=$tmp/luna.yampkg
if [ -n "$package" ]; then
  [ -f "$package" ] || fail "local package not found: $package"
  cat <"$package" >"$file"
else
  curl -fsSL --proto '=https' --max-time 120 --max-filesize 16777216 \
    "https://repo.yse.wtf/v2/packages/yam/luna/$path" -o "$file" ||
    fail "download failed; retry with --package FILE ($path)"
fi
if command -v sha256sum >/dev/null; then actual=$(sha256sum <"$file")
else actual=$(shasum -a 256 <"$file"); fi
[ "${actual%% *}" = "$hash" ] || fail "SHA-256 mismatch: expected $path"
dir=$(device shell 'mktemp -d /tmp/luna-yam.XXXXXX' </dev/null) || fail "remote mktemp failed"
dir=$(printf '%s' "$dir" | tr -d '\r')
case "$dir" in /tmp/luna-yam.??????) ;; *) fail "invalid staging path" ;; esac
case "${dir#/tmp/luna-yam.}" in *[!a-zA-Z0-9]*) fail "invalid staging path" ;; esac
stage=$dir
device push "$file" "$stage/luna.yampkg" </dev/null || fail "adb push failed"
result=$(device shell "sh -s install $version $target $stage $hash" <"$helper") || fail "YAM installation failed"
# Older ADB transports combine the package's stderr with stdout.
[ "$(printf '%s' "$result" | tr -d '\r' | tail -n 1)" = "installed $target" ] ||
  fail "YAM did not confirm registration"
echo "Registered yam/luna $version ($target)"
