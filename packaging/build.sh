#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
if (($# != 2)); then
    echo "Usage: bash packaging/build.sh VERSION OUTPUT_DIR" >&2
    exit 2
fi

version=$1
if [[ ! $version =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
    echo "Expected a stable version such as 0.1.0." >&2
    exit 2
fi
case $(uname -m) in
    x86_64) arch=x86_64; nfpm_arch=amd64 ;;
    aarch64) arch=aarch64; nfpm_arch=arm64 ;;
    *) echo "Unsupported build architecture." >&2; exit 1 ;;
esac
if [[ $(awk -F '"' '/^version = "/ { print $2; exit }' Cargo.toml) != "$version" ]]; then
    echo "The release version must match Cargo.toml." >&2
    exit 1
fi

mkdir -p -- "$2"
output=$(realpath -- "$2")
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

make install PREFIX=/usr DESTDIR="$stage"
app_id=$(awk '/^APP_ID := / { print $3 }' Makefile)
desktop-file-validate "$stage/usr/share/applications/$app_id.desktop"
"$stage/usr/bin/hntfy" --version | grep -Fx "Hntfy $version"

export HNTFY_ARCH=$nfpm_arch HNTFY_VERSION=$version HNTFY_APP_ID=$app_id HNTFY_STAGE=$stage
base="hntfy-$version-linux-$arch"
nfpm package --config packaging/nfpm.yaml --packager deb --target "$output/$base.deb"
nfpm package --config packaging/nfpm.yaml --packager rpm --target "$output/$base.rpm"
nfpm package --config packaging/nfpm.yaml --packager archlinux --target "$output/$base.pkg.tar.zst"

# The installer reads its required members individually.
mkdir -- "$stage/portable"
install -m 755 "$stage/usr/bin/hntfy" "$stage/portable/hntfy"
install -m 644 "data/$app_id.desktop.in" "$stage/portable/hntfy.desktop.in"
install -m 644 "data/$app_id.service.in" "$stage/portable/hntfy.service.in"
install -m 644 "data/$app_id.png" "$stage/portable/hntfy.png"
install -m 644 LICENSE "$stage/portable/LICENSE"
tar -C "$stage/portable" -czf "$output/$base.tar.gz" hntfy hntfy.desktop.in hntfy.service.in hntfy.png LICENSE
