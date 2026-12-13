#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
umask 077

usage() {
    cat <<'EOF'
Usage: bash install.sh --check --public-key KEY
       bash install.sh (--user | --system) --public-key KEY [--version VERSION] [--offline DIR]
       bash install.sh (--user | --system) --public-key KEY --expect-version VERSION
Install or update Hntfy. Verify the detached installer signature before running this script.
KEY is the independently trusted Minisign public-key string.
--user installs under ~/.local without root. --system uses the distro package manager as root.
--version selects an exact stable release and is required with --offline DIR.
--check prints the version from the signed stable channel without installing.
--expect-version requires the signed channel to still point to the selected update.
Without --version, the installer requires a fresh signed stable-channel record.
EOF
}

die() { printf 'Hntfy installer: %s\n' "$*" >&2; exit 1; }
valid_version() { [[ $1 =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; }

scope=''
public_key=''
requested=''
expected_version=''
offline=''
while (($#)); do
    case $1 in
        --user|--system|--check)
            [[ -z $scope ]] || die 'Choose one install scope.'
            scope=$1
            ;;
        --public-key|--version|--offline|--expect-version)
            if (($# < 2)) || [[ -z $2 || $2 == --* ]]; then
                die "$1 requires a value."
            fi
            case $1 in
                --public-key) public_key=$2 ;;
                --version|--expect-version)
                    candidate=${2#v}
                    valid_version "$candidate" || die 'Expected a stable version such as 0.1.0.'
                    if [[ $1 == --version ]]; then requested=$candidate; else expected_version=$candidate; fi
                    ;;
                --offline) offline=$(realpath -e -- "$2") || die "Could not open $2." ;;
            esac
            shift
            ;;
        --help|-h) usage; exit 0 ;;
        *) die "Unknown option: $1" ;;
    esac
    shift
done
[[ -n $scope ]] || { usage >&2; exit 2; }
[[ $public_key =~ ^[A-Za-z0-9+/]{55}[A-Za-z0-9+/=]$ ]] || die 'Supply the trusted Minisign public key with --public-key.'
if [[ $scope == --check && ( -n $requested || -n $expected_version || -n $offline ) ]]; then
    die 'Update checks use the signed stable channel.'
fi
if [[ -n $expected_version && ( -n $requested || -n $offline ) ]]; then
    die 'An expected update version requires the signed stable channel.'
fi
[[ -z $offline || -d $offline ]] || die 'The offline asset path must be a directory.'
if [[ -n $offline && -z $requested ]]; then
    die 'Offline installs require an independently selected --version.'
fi
[[ $(uname -s) == Linux ]] || die 'Hntfy requires Linux.'
case $(uname -m) in
    x86_64) arch=x86_64 ;;
    aarch64) arch=aarch64 ;;
    *) die 'Unsupported CPU architecture.' ;;
esac
if [[ $scope == --user ]]; then
    ((EUID != 0)) || die 'Run --user as the desktop user.'
    format=tar.gz
elif [[ $scope == --system ]]; then
    ((EUID == 0)) || die 'Run the verified installer with sudo for --system.'
    if command -v apt-get >/dev/null && command -v dpkg-query >/dev/null; then
        format=deb
    elif command -v dnf >/dev/null && command -v rpm >/dev/null; then
        format=rpm
    elif command -v pacman >/dev/null && command -v vercmp >/dev/null; then
        format=pkg.tar.zst
    else
        die 'System installs require APT, DNF, or pacman.'
    fi
fi
tools=(minisign)
if [[ $scope != --check ]]; then tools+=(sha256sum flock); fi
for tool in "${tools[@]}"; do
    command -v "$tool" >/dev/null || die "Install $tool with your package manager first."
done

repository=MohamedElashri/hntfy
base_url="https://github.com/$repository/releases"
if [[ $scope == --system ]]; then
    work=$(mktemp -d -- /tmp/hntfy-install.XXXXXX)
else
    work=$(mktemp -d)
fi
staging=
pending_generation=
cleanup() {
    rm -rf -- "$work"
    if [[ -n $staging ]]; then rm -rf -- "$staging"; fi
    if [[ -n $pending_generation && $(readlink -- "$root/current" || :) != "$generation" ]]; then
        rm -rf -- "$pending_generation"
    fi
}
trap cleanup EXIT

download_wget() {
    local url=$1 file=$2 location authority
    for _ in {1..8}; do
        # GNU Wget's --https-only does not constrain redirects for a non-recursive download.
        if wget --no-config --max-redirect=0 --timeout=30 --tries=3 --server-response \
            --output-document="$file" -- "$url" 2>"$work/wget.log"; then
            return
        fi
        location=$(awk '
            $1 ~ /^HTTP\// { redirect = ($2 ~ /^30[12378]$/); location = "" }
            redirect && tolower($1) == "location:" { location = $2 }
            END { print location }
        ' "$work/wget.log")
        case $location in
            https://*) url=$location ;;
            //*) url="https:$location" ;;
            /*)
                authority=${url#https://}
                url="https://${authority%%/*}$location"
                ;;
            *) die 'Wget could not download the release over HTTPS.' ;;
        esac
    done
    die 'Too many download redirects.'
}

download() {
    local name=$1 source=$2
    if [[ -n $offline ]]; then
        cp -- "$offline/$name" "$work/$name"
    elif command -v curl >/dev/null; then
        curl --disable --proto '=https' --proto-redir '=https' --tlsv1.2 --fail --silent \
            --show-error --location --connect-timeout 15 --max-time 180 --retry 2 \
            --output "$work/$name" "$source/$name"
    elif command -v wget >/dev/null; then
        download_wget "$source/$name" "$work/$name"
    else
        die 'Install curl or wget first.'
    fi
}

selected_version=$requested
expected_manifest=''
if [[ -z $selected_version ]]; then
    channel_url="https://raw.githubusercontent.com/$repository/updates"
    download stable.meta "$channel_url"
    download stable.meta.minisig "$channel_url"
    minisign -Vqm "$work/stable.meta" -P "$public_key" || die 'Stable-channel signature verification failed.'
    mapfile -t channel < "$work/stable.meta"
    if ((${#channel[@]} != 7)) || [[ ${channel[0]} != hntfy-channel-v1 || ${channel[1]} != "$repository" || ${channel[2]} != stable ]]; then
        die 'Invalid signed stable-channel identity.'
    fi
    selected_version=${channel[3]}
    issued=${channel[4]}
    expires=${channel[5]}
    expected_manifest=${channel[6]}
    if ! valid_version "$selected_version" || [[ ! $issued =~ ^[1-9][0-9]{0,11}$ || ! $expires =~ ^[1-9][0-9]{0,11}$ || ! $expected_manifest =~ ^[0-9a-f]{64}$ ]]; then
        die 'Invalid signed stable-channel metadata.'
    fi
    now=$(date -u +%s)
    if ((issued > now + 300 || expires <= issued || expires - issued > 30 * 86400)); then
        die 'The stable-channel validity period is invalid. Check the system clock.'
    fi
    ((expires > now)) || die 'The signed stable-channel record has expired. Verify the current version with the maintainers.'
fi
if [[ $scope == --check ]]; then
    printf '%s\n' "$selected_version"
    exit 0
fi
[[ -z $expected_version || $expected_version == "$selected_version" ]] \
    || die 'The available update changed. Check for updates again.'
download_url="$base_url/download/v$selected_version"
download SHA256SUMS "$download_url"
download SHA256SUMS.minisig "$download_url"
minisign -Vqm "$work/SHA256SUMS" -P "$public_key" || die 'Release signature verification failed.'
if [[ -n $expected_manifest ]]; then
    manifest_hash=$(sha256sum -- "$work/SHA256SUMS")
    [[ ${manifest_hash%% *} == "$expected_manifest" ]] || die 'The release manifest differs from the signed stable-channel record.'
fi
{
    IFS= read -r header
    IFS= read -r origin
    IFS= read -r release
} < "$work/SHA256SUMS" || die 'Invalid signed release manifest.'
version=${release#\# version }
if [[ $header != '# hntfy-release-v1' || $origin != "# repository $repository" || $release != "# version $version" ]] \
    || ! valid_version "$version"; then
    die 'Invalid signed release identity.'
fi
[[ $selected_version == "$version" ]] || die 'The signed release differs from the requested version.'

asset="hntfy-$version-linux-$arch.$format"
expected=$(awk -v name="$asset" '$2 == name { hash = $1; matches++ } END { if (matches == 1) print hash; else exit 1 }' \
    "$work/SHA256SUMS") || die "The signed release does not list exactly one $asset."
[[ $expected =~ ^[0-9a-f]{64}$ ]] || die 'Invalid signed checksum.'
download "$asset" "$base_url/download/v$version"
actual=$(sha256sum -- "$work/$asset")
[[ ${actual%% *} == "$expected" ]] || die "Checksum verification failed for $asset."

refuse_older() {
    local installed=$1
    valid_version "$installed" || die "Cannot compare installed version $installed."
    [[ $(printf '%s\n%s\n' "$installed" "$version" | sort -V | tail -n 1) == "$version" ]] \
        || die "Refusing to replace version $installed with older version $version."
}

if [[ $scope == --system ]]; then
    exec 9>/run/hntfy-installer.lock
    flock -x 9
    case $format in
        deb)
            query_status=0
            installed=$(dpkg-query -W -f='${db:Status-Status} ${Version}' hntfy 2>/dev/null) || query_status=$?
            ((query_status <= 1)) || die 'Could not query the installed Debian package version.'
            if [[ $installed == 'installed '* ]] && dpkg --compare-versions "${installed##* }" gt "$version-1"; then
                die "Refusing to replace installed version ${installed##* } with $version-1."
            fi
            apt-get install "$work/$asset"
            ;;
        rpm)
            installed=$(rpm -q --queryformat '%{VERSION}\n' hntfy 2>/dev/null) || installed=
            if [[ -n $installed ]]; then refuse_older "$installed"; fi
            dnf install "$work/$asset"
            ;;
        pkg.tar.zst)
            installed=$(pacman -Q hntfy 2>/dev/null) || installed=
            if [[ -n $installed && $(vercmp "${installed#hntfy }" "$version-1") == 1 ]]; then
                die "Refusing to replace installed version ${installed#hntfy } with $version-1."
            fi
            pacman -U -- "$work/$asset"
            ;;
    esac
else
    app_id=io.github.melashri.Hntfy
    prefix=$HOME/.local
    root=$prefix/lib/hntfy
    data=${XDG_DATA_HOME:-$prefix/share}
    [[ $prefix == /* && $data == /* && $prefix =~ ^[a-zA-Z0-9_./\ -]+$ ]] \
        || die 'This installation requires absolute paths and a home directory usable in desktop entries.'
    mkdir -p -- "$root/versions"
    exec 9>"$root/install.lock"
    flock -x 9
    if [[ -L $root/current ]]; then
        installed=$(readlink -- "$root/current")
        [[ $installed =~ ^versions/([0-9.]+)-[0-9a-f]{64}(\.[A-Za-z0-9]+)?$ ]] || die 'The current link does not belong to this installer.'
        refuse_older "${BASH_REMATCH[1]}"
    elif [[ -e $root/current ]]; then
        die 'The current path does not belong to this installer.'
    fi

    icon_theme="$data/icons/hicolor"
    links=(
        "$prefix/bin/hntfy"
        "$data/applications/$app_id.desktop"
        "$data/dbus-1/services/$app_id.service"
        "$icon_theme/256x256/apps/$app_id.png"
    )
    targets=(hntfy hntfy.desktop hntfy.service hntfy.png)
    for i in "${!links[@]}"; do
        link=${links[i]}
        target="$root/current/${targets[i]}"
        if [[ -e $link || -L $link ]]; then
            [[ -L $link && $(readlink -- "$link") == "$target" ]] \
                || die "An existing installation owns $link. Move it before migrating to this installer."
        fi
    done
    staging=$(mktemp -d -- "$root/.staging.XXXXXX")
    tar -xOzf "$work/$asset" -- hntfy > "$staging/hntfy"
    tar -xOzf "$work/$asset" -- hntfy.png > "$staging/hntfy.png"
    tar -xOzf "$work/$asset" -- hntfy.desktop.in | sed "s|@BINDIR@|$root/current|g" > "$staging/hntfy.desktop"
    tar -xOzf "$work/$asset" -- hntfy.service.in | sed "s|@BINDIR@|$root/current|g" > "$staging/hntfy.service"
    chmod 755 -- "$staging/hntfy"
    chmod 644 -- "$staging/hntfy.png" "$staging/hntfy.desktop" "$staging/hntfy.service"
    [[ $("$staging/hntfy" --version) == "Hntfy $version" ]] \
        || die 'The executable could not run. Check the GTK, libadwaita, libsoup, libsecret and SQLite runtime dependencies.'

    generation="versions/$version-$expected"
    if [[ ${installed:-} == "$generation".* ]]; then
        generation=$installed
    fi
    reusable=false
    if [[ -d $root/$generation && ! -L $root/$generation && -x $root/$generation/hntfy ]]; then
        reusable=true
        for target in "${targets[@]}"; do
            if [[ ! -f $root/$generation/$target || -L $root/$generation/$target ]] \
                || ! cmp -s -- "$staging/$target" "$root/$generation/$target"; then
                reusable=false
                break
            fi
        done
    fi
    # Publish a separate generation if an earlier copy is damaged. The active files
    # change together when the current symlink is replaced.
    if [[ $reusable == false ]]; then
        pending_generation=$(mktemp -d -- "$root/versions/$version-$expected.XXXXXXXX")
        generation="versions/${pending_generation##*/}"
        mv -T -- "$staging" "$pending_generation"
        staging=$(mktemp -d -- "$root/.staging.XXXXXX")
    fi
    for i in "${!links[@]}"; do
        link=${links[i]}
        mkdir -p -- "$(dirname -- "$link")"
        if [[ ! -L $link ]]; then ln -sT -- "$root/current/${targets[i]}" "$link"; fi
    done
    ln -sT -- "$generation" "$staging/current"
    mv -Tf -- "$staging/current" "$root/current"
    pending_generation=
    # Icon theme caches track the modification time of the theme root.
    if ! touch -m -- "$icon_theme"; then
        printf '%s\n' 'Hntfy installer could not refresh the desktop icon.' >&2
    fi
    if [[ -f $icon_theme/icon-theme.cache ]]; then
        if command -v gtk4-update-icon-cache >/dev/null; then
            gtk4-update-icon-cache --force --ignore-theme-index --quiet "$icon_theme" || :
        elif command -v gtk-update-icon-cache >/dev/null; then
            gtk-update-icon-cache --force --ignore-theme-index --quiet "$icon_theme" || :
        fi
    fi
fi

printf 'Installed Hntfy %s. If Hntfy is running, choose Quit and reopen it to use the update.\n' "$version"
