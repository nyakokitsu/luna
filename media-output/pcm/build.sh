#!/bin/sh
# Build against a glibc/ALSA SDK compatible with the firmware userspace.
set -eu
out=$1
mkdir -p "$out"
for abi in armhf arm64; do
    case $abi in
        armhf) triple=arm-linux-gnueabihf; sysroot=${ARMHF_SYSROOT:-} ;;
        arm64) triple=aarch64-linux-gnu; sysroot=${ARM64_SYSROOT:-} ;;
    esac
    set --
    if test -n "$sysroot"; then
        set -- -nostdinc -isystem "$("$triple-gcc" -print-file-name=include)" -isystem "$sysroot/usr/include/$triple" -isystem "$sysroot/usr/include" --sysroot="$sysroot" -B"$sysroot/usr/lib/$triple/" -L"$sysroot/usr/lib/$triple" -L"$sysroot/lib/$triple" -Wl,-rpath-link,"$sysroot/lib/$triple"
    fi
    # Use GLib's matching ABI configuration (pointer and long sizes differ).
    gst_root=${GST_SDK_ROOT:-${sysroot:-/}}
    set -- "$@" -I"$gst_root/usr/include/gstreamer-1.0" -I"$gst_root/usr/include/glib-2.0" \
        -I"$gst_root/usr/lib/$triple/glib-2.0/include"
    "$triple-gcc" "$@" -std=gnu11 -Wall -Wextra -Werror -O2 -s -o "$out/luna-pcm-$abi" "$(dirname "$0")/group-pcm.c" "$(dirname "$0")/firmware-decode.c" -lasound -l:libdl.so.2
    # These stations have glibc 2.30; reject newer dynamic entry points.
    if "$triple-readelf" -V "$out/luna-pcm-$abi" | grep -Eq 'GLIBC_2\.(3[1-9]|[4-9][0-9])'; then
        echo "incompatible firmware ABI: $abi" >&2; exit 1
    fi
done
