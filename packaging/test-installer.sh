#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
pinned_key=$(sed -n "s/^readonly release_public_key='\([^']*\)'$/\1/p" install.sh)
if [[ $pinned_key != "$(tail -n 1 packaging/release.pub)" ]]; then
    echo 'The public installer key does not match packaging/release.pub.' >&2
    exit 1
fi

scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
export HOME="$scratch/desktop user"
export XDG_DATA_HOME="$scratch/user data"
mkdir -p -- "$HOME"
theme_dir="$XDG_DATA_HOME/icons/hicolor"
mkdir -p -- "$theme_dir/256x256/apps"
: > "$theme_dir/icon-theme.cache"
touch -t 200001010000 -- "$theme_dir" "$theme_dir/icon-theme.cache"
arch=$(uname -m)
minisign -GW -p "$scratch/release.pub" -s "$scratch/release.key" >/dev/null
minisign -GW -p "$scratch/other.pub" -s "$scratch/other.key" >/dev/null
key=$(tail -n 1 "$scratch/release.pub")
other_key=$(tail -n 1 "$scratch/other.pub")

fixture() {
    local version=$1 release="$scratch/$1"
    local app_id=io.github.melashri.Hntfy
    mkdir -p -- "$release/input"
    cp -- packaging/install.sh "$release/install.sh"
    printf '#!/bin/sh\nprintf "%%s\\n" "Hntfy %s"\n' "$version" > "$release/input/hntfy"
    cp -- "data/$app_id.desktop.in" "$release/input/hntfy.desktop.in"
    cp -- "data/$app_id.service.in" "$release/input/hntfy.service.in"
    cp -- "data/$app_id.png" "$release/input/hntfy.png"
    tar -C "$release/input" -czf "$release/hntfy-$version-linux-$arch.tar.gz" hntfy hntfy.desktop.in hntfy.service.in hntfy.png
    for package_arch in x86_64 aarch64; do
        for format in deb rpm pkg.tar.zst tar.gz; do
            package="$release/hntfy-$version-linux-$package_arch.$format"
            if [[ ! -e $package ]]; then printf 'fixture' > "$package"; fi
        done
    done
    printf 'source fixture' > "$release/hntfy-$version.tar.gz"
    bash packaging/sign-release.sh "$version" "$release" "$scratch/release.key" "$scratch/release.pub" >/dev/null
}

reject() {
    local expected=$1
    shift
    if "$@" > "$scratch/installer.log" 2>&1 || ! grep -Fq -- "$expected" "$scratch/installer.log"; then
        cat -- "$scratch/installer.log" >&2
        echo "Expected failure containing: $expected" >&2
        exit 1
    fi
}

fixture 0.1.0
fixture 0.2.0
minisign -Vqm "$scratch/0.1.0/install.sh" -P "$key"
cp -- "$scratch/0.1.0/install.sh" "$scratch/changed-installer"
printf '\n# changed\n' >> "$scratch/changed-installer"
if minisign -Vqm "$scratch/changed-installer" -P "$key" -x "$scratch/0.1.0/install.sh.minisig" 2>/dev/null; then
    echo "An altered installer passed verification." >&2
    exit 1
fi
reject 'Release signature verification failed' \
    bash packaging/install.sh --user --public-key "$other_key" --version 0.1.0 --offline "$scratch/0.1.0"
cp -- "$scratch/0.1.0/SHA256SUMS" "$scratch/good-manifest"
printf '\n# changed\n' >> "$scratch/0.1.0/SHA256SUMS"
reject 'Release signature verification failed' \
    bash packaging/install.sh --user --public-key "$key" --version 0.1.0 --offline "$scratch/0.1.0"
mv -- "$scratch/good-manifest" "$scratch/0.1.0/SHA256SUMS"
reject 'differs from the requested version' \
    bash packaging/install.sh --user --public-key "$key" --version 1.0.0 --offline "$scratch/0.1.0"
bash packaging/install.sh --user --public-key "$key" --version 0.1.0 --offline "$scratch/0.1.0"
test -f "$theme_dir/256x256/apps/io.github.melashri.Hntfy.png"
if [[ ! $theme_dir -nt $theme_dir/icon-theme.cache ]] &&
    ! grep -aFq 'io.github.melashri.Hntfy' "$theme_dir/icon-theme.cache"; then
    echo 'The user installer did not refresh the hicolor icon cache.' >&2
    exit 1
fi
bash packaging/install.sh --user --public-key "$key" --version 0.1.0 --offline "$scratch/0.1.0"
[[ $("$HOME/.local/bin/hntfy" --version) == 'Hntfy 0.1.0' ]]
rm -- "$HOME/.local/lib/hntfy/current/hntfy"
bash packaging/install.sh --user --public-key "$key" --version 0.1.0 --offline "$scratch/0.1.0"
[[ $("$HOME/.local/bin/hntfy" --version) == 'Hntfy 0.1.0' ]]
desktop-file-validate "$XDG_DATA_HOME/applications/io.github.melashri.Hntfy.desktop"
grep -Fq "$HOME/.local/lib/hntfy/current/hntfy" "$XDG_DATA_HOME/dbus-1/services/io.github.melashri.Hntfy.service"

asset="$scratch/0.2.0/hntfy-0.2.0-linux-$arch.tar.gz"
cp -- "$asset" "$scratch/good-asset"
printf 'tampered' >> "$asset"
reject 'Checksum verification failed' bash packaging/install.sh --user --public-key "$key" --version 0.2.0 --offline "$scratch/0.2.0"
[[ $("$HOME/.local/bin/hntfy" --version) == 'Hntfy 0.1.0' ]]
mv -- "$scratch/good-asset" "$asset"

bash packaging/install.sh --user --public-key "$key" --version 0.2.0 --offline "$scratch/0.2.0"
reject 'older version' bash packaging/install.sh --user --public-key "$key" --version 0.1.0 --offline "$scratch/0.1.0"
[[ $("$HOME/.local/bin/hntfy" --version) == 'Hntfy 0.2.0' ]]

reject 'Offline installs require' \
    bash packaging/install.sh --user --public-key "$key" --offline "$scratch/0.2.0"

export HNTFY_TEST_RELEASES="$scratch"
mkdir -p "$scratch/bin"
cat > "$scratch/bin/curl" <<'CURL'
#!/usr/bin/env bash
set -euo pipefail
output=''
url=${!#}
while (($#)); do
    if [[ $1 == --output ]]; then output=$2; shift; fi
    shift
done
case $url in
    https://raw.githubusercontent.com/MohamedElashri/hntfy/updates/stable.meta*)
        cp -- "$HNTFY_TEST_RELEASES/channel/${url##*/}" "$output" ;;
    https://github.com/MohamedElashri/hntfy/releases/latest/download/install.sh*)
        cp -- "$HNTFY_TEST_RELEASES/0.2.0/${url##*/}" "$output" ;;
    https://github.com/MohamedElashri/hntfy/releases/download/v*/*)
        asset=${url##*/}
        version=${url%/*}
        cp -- "$HNTFY_TEST_RELEASES/${version##*/v}/$asset" "$output" ;;
    *) exit 1 ;;
esac
CURL
chmod 755 "$scratch/bin/curl"
export PATH="$scratch/bin:$PATH"
mkdir -p "$scratch/online user"
export HOME="$scratch/online user" XDG_DATA_HOME="$scratch/online user/share"
channel="$scratch/channel"
bash packaging/sign-channel.sh "$scratch/0.2.0" "$scratch/release.key" "$scratch/release.pub" "$channel" >/dev/null
cp -- "$channel/stable.meta" "$scratch/good-channel"
cp -- "$channel/stable.meta.minisig" "$scratch/good-channel.minisig"

bash packaging/install.sh --user --public-key "$key" --version 0.1.0 --offline "$scratch/0.1.0"
[[ $(bash packaging/install.sh --check --public-key "$key") == '0.2.0' ]]
[[ $("$HOME/.local/bin/hntfy" --version) == 'Hntfy 0.1.0' ]]
reject 'available update changed' \
    bash packaging/install.sh --user --public-key "$key" --expect-version 0.1.0
[[ $("$HOME/.local/bin/hntfy" --version) == 'Hntfy 0.1.0' ]]
bash packaging/install.sh --user --public-key "$key" --expect-version 0.2.0
[[ $("$HOME/.local/bin/hntfy" --version) == 'Hntfy 0.2.0' ]]

# The official key is the default. The fixtures use a separate signing key.
reject 'Installer signature verification failed' env -u HNTFY_PUBLIC_KEY bash install.sh
# Exercise the installer as it is invoked by the README command.
HNTFY_PUBLIC_KEY="$key" bash < install.sh
reject 'Installer signature verification failed' env HNTFY_PUBLIC_KEY="$other_key" bash install.sh
cp -- "$scratch/0.2.0/install.sh" "$scratch/good-installer"
printf '\n# changed\n' >> "$scratch/0.2.0/install.sh"
reject 'Installer signature verification failed' env HNTFY_PUBLIC_KEY="$key" bash install.sh
mv -- "$scratch/good-installer" "$scratch/0.2.0/install.sh"
[[ $("$HOME/.local/bin/hntfy" --version) == 'Hntfy 0.2.0' ]]

# A valid signature is insufficient if the channel has expired or names other bytes.
now=$(date -u +%s)
sed -e "5c$((now - 8))" -e "6c$((now - 1))" "$scratch/good-channel" > "$channel/stable.meta"
minisign -Sm "$channel/stable.meta" -s "$scratch/release.key"
reject 'record has expired' bash packaging/install.sh --check --public-key "$key"
sed '7s/./0/g' "$scratch/good-channel" > "$channel/stable.meta"
minisign -Sm "$channel/stable.meta" -s "$scratch/release.key"
reject 'differs from the signed stable-channel record' bash packaging/install.sh --user --public-key "$key"
cp -- "$scratch/good-channel" "$channel/stable.meta"
cp -- "$scratch/good-channel.minisig" "$channel/stable.meta.minisig"
printf '\n# changed\n' >> "$channel/stable.meta"
reject 'Stable-channel signature verification failed' bash packaging/install.sh --check --public-key "$key"
printf 'Verified signed installs, repairs, updates, downgrade refusal, and stable-channel freshness.\n'
