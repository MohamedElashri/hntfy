#!/usr/bin/env bash
set -euo pipefail

if (($# != 4)); then
    echo "Usage: bash packaging/sign-release.sh VERSION ASSET_DIR SECRET_KEY PUBLIC_KEY" >&2
    exit 2
fi
version=$1
if [[ ! $version =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
    echo "Expected a stable version such as 0.1.0." >&2
    exit 2
fi
secret_key=$(realpath -e -- "$3")
public_key=$(realpath -e -- "$4")
cd -- "$2"

assets=(install.sh "hntfy-$version.tar.gz")
for arch in x86_64 aarch64; do
    for extension in deb rpm pkg.tar.zst tar.gz; do
        assets+=("hntfy-$version-linux-$arch.$extension")
    done
done
for asset in "${assets[@]}"; do
    if [[ ! -s $asset || -L $asset || ! -f $asset ]]; then
        echo "Missing or invalid release asset: $asset" >&2
        exit 1
    fi
done

shopt -s nullglob
release_files=(hntfy-*)
if ((${#release_files[@]} != ${#assets[@]} - 1)); then
    echo "Unexpected release files. Sign from a directory containing only the expected release assets." >&2
    exit 1
fi

work=$(mktemp -d -- .hn-sign.XXXXXX)
trap 'rm -rf -- "$work"' EXIT
{
    printf '# hntfy-release-v1\n# repository MohamedElashri/hntfy\n# version %s\n' "$version"
    sha256sum -- "${assets[@]}"
} > "$work/SHA256SUMS"

# Only the installer and the manifest need separate signatures. The manifest authenticates
# the exact bytes and filenames of all packages and the source archive.
minisign -S -s "$secret_key" -m install.sh -x "$work/install.sh.minisig" -t "Hntfy installer v$version"
minisign -S -s "$secret_key" -m "$work/SHA256SUMS" -x "$work/SHA256SUMS.minisig" -t "Hntfy release v$version"
minisign -Vm install.sh -p "$public_key" -x "$work/install.sh.minisig"
minisign -Vm "$work/SHA256SUMS" -p "$public_key" -x "$work/SHA256SUMS.minisig"
sha256sum --check --strict "$work/SHA256SUMS"
mv -T -- "$work/install.sh.minisig" install.sh.minisig
mv -T -- "$work/SHA256SUMS" SHA256SUMS
mv -T -- "$work/SHA256SUMS.minisig" SHA256SUMS.minisig
