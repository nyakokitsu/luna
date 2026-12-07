#!/bin/sh
# Build the media command and both firmware ALSA clients for the YAM package payload.
set -eu
cd "$(dirname "$0")"
goarch=${1:?expected arm or arm64}
case "$goarch" in arm|arm64);; *) exit 2;; esac
out=${2:?absolute output directory required}
case "$out" in /*);; *) exit 2;; esac
target=${3:-generic}
case "$target" in *[!a-zA-Z0-9_-]*) echo "invalid YAM target" >&2; exit 2;; esac
mkdir -p "$out"
CGO_ENABLED=0 GOOS=linux GOARCH="$goarch" GOARM=7 go build -trimpath -ldflags="-s -w -X main.mediaTarget=$target" -o "$out/luna-media-io" .
sh pcm/build.sh "$out"
