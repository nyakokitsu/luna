#!/bin/sh
# Build one model-specific experimental YAM package, using the same gateway as
# the standalone installation. Cross toolchains are required only on the host.
set -eu
cd "$(dirname "$0")/.."
platform=${1:?usage: build-media-package.sh YAM_TARGET}
: "${YAM_PROFILES:?set YAM_PROFILES to the YAM platform directory}"
entry=$(python3 - "$platform" <<'PY'
import json, sys
platform = sys.argv[1]
with open('luna-manifest.json') as f:
    for model in json.load(f)['devices']:
        if platform == model['yam_target'] or (platform in ('yandexmidi','yandexplum') and platform == model['device']):
            print(model['target'], model['manifest_path'], model['binary'])
            break
    else:
        raise SystemExit('unsupported YAM platform: ' + platform)
PY
)
set -- $entry
triple=$1 manifest=$2 binary=$3
case "$triple" in aarch64-*) arch=arm64;; armv7-*) arch=arm;; *) exit 2;; esac
cargo build --release --locked --target "$triple" --manifest-path "$manifest" --bin "$binary"
output="$PWD/target/yam/$platform"
helpers="$PWD/target/media/$platform"
media-output/build.sh "$arch" "$helpers" "$platform"
mkdir -p "$output"
# Cross linkers may leave holes in an ELF. The station YAM accepts regular
# tar members, not GNU sparse members. Materialize the exact bytes for packing.
copy_executable() {
    cat "$1" > "$2"
    chmod 0755 "$2"
}
copy_executable "${CARGO_TARGET_DIR:-target}/$triple/release/$binary" "$output/luna"
for name in luna-media-io luna-pcm-armhf luna-pcm-arm64; do
    copy_executable "$helpers/$name" "$output/$name"
done
version=$(sed -n 's/^version: //p' yam.yaml)
mkdir -p "dist/$version"
yam-publish check --source . --platform "$platform" --profiles "$YAM_PROFILES"
yam-publish pack --source . --platform "$platform" --profiles "$YAM_PROFILES" --output "dist/$version/luna-$version-$platform.yampkg"
