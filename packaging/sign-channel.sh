#!/usr/bin/env bash
set -euo pipefail

if (($# != 4)); then
    echo "Usage: bash packaging/sign-channel.sh RELEASE_DIR SECRET_KEY PUBLIC_KEY CHANNEL_DIR" >&2
    exit 2
fi

manifest=$1/SHA256SUMS
minisign -Vm "$manifest" -p "$3"
repository=MohamedElashri/hntfy
{
    IFS= read -r header
    IFS= read -r origin
    IFS= read -r release
} < "$manifest"
if [[ $header != '# hntfy-release-v1' || $origin != "# repository $repository" \
    || ! $release =~ ^'# version '(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
    echo "Invalid Hntfy release manifest." >&2
    exit 1
fi

version=${release#\# version }
digest=$(sha256sum -- "$manifest")
issued=$(date -u +%s)
mkdir -p -- "$4"
work=$(mktemp -d -- "$4/.sign.XXXXXX")
trap 'rm -rf -- "$work"' EXIT
printf 'hntfy-channel-v1\n%s\nstable\n%s\n%s\n%s\n%s\n' \
    "$repository" "$version" "$issued" "$((issued + 30 * 86400))" "${digest%% *}" > "$work/stable.meta"
minisign -Sm "$work/stable.meta" -s "$2" -t "Hntfy stable channel v$version"
minisign -Vm "$work/stable.meta" -p "$3"
mv -T -- "$work/stable.meta" "$4/stable.meta"
mv -T -- "$work/stable.meta.minisig" "$4/stable.meta.minisig"
