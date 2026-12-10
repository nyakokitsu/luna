#!/bin/sh
# Run from the repository root with ALSA development headers on the build host.
set -eu
out=$(mktemp -d)
trap 'rm -f "$out/clock"; rmdir "$out"' EXIT
${CC:-cc} ${CPPFLAGS:-} -O2 -Wall -Wextra -Werror -ffunction-sections \
    -Wl,--gc-sections -Wl,--wrap=clock_gettime media-output/pcm/tests/clock.c -lm -o "$out/clock"
timeout 15 "$out/clock"
