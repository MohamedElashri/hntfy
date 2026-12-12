#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
umask 077

die() { printf 'Hntfy: %s\n' "$*" >&2; exit 1; }

download() {
    local url=$1 file=$2 location authority
    if command -v curl >/dev/null; then
        curl --disable --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL \
            --connect-timeout 15 --max-time 120 --max-redirs 8 --output "$file" "$url"
        return
    fi

    command -v wget >/dev/null || die 'Install curl or wget first.'
    # Follow only explicit HTTPS redirects, including GitHub's release asset URLs.
    for _ in {1..8}; do
        if wget --no-config --max-redirect=0 --timeout=30 --tries=2 --server-response \
            --output-document="$file" -- "$url" 2>"$work/response"; then
            return
        fi
        location=$(awk '
            $1 ~ /^HTTP\// { redirect = ($2 ~ /^30[12378]$/); location = "" }
            redirect && tolower($1) == "location:" { location = $2 }
            END { print location }
        ' "$work/response")
        case $location in
            https://*) url=$location ;;
            //*) url="https:$location" ;;
            /*)
                authority=${url#https://}
                url="https://${authority%%/*}$location"
                ;;
            *) die 'Could not download the installer over HTTPS.' ;;
        esac
    done
    die 'Too many download redirects.'
}

main() {
    local scope=${1:---user} key=${HNTFY_PUBLIC_KEY:-}
    local releases=https://github.com/MohamedElashri/hntfy/releases/latest/download
    if (($# > 1)) || [[ $scope != --user && $scope != --system ]]; then
        die 'Usage: bootstrap.sh [--user | --system]'
    fi
    ((EUID != 0)) || die 'Run the bootstrap as your desktop user. It requests sudo for --system.'
    command -v minisign >/dev/null || die 'Install Minisign with your package manager first.'
    if [[ -z $key && -t 2 ]]; then
        printf 'Trusted Hntfy Minisign public key: ' >&2
        IFS= read -r key </dev/tty || die 'Set HNTFY_PUBLIC_KEY to the trusted release key.'
    fi
    [[ $key =~ ^[A-Za-z0-9+/]{55}[A-Za-z0-9+/=]$ ]] ||
        die 'Set HNTFY_PUBLIC_KEY to the trusted Minisign public-key string.'
    work=$(mktemp -d)
    trap 'rm -rf -- "$work"' EXIT
    download "$releases/install.sh" "$work/install.sh" || die 'Could not download install.sh.'
    download "$releases/install.sh.minisig" "$work/install.sh.minisig" ||
        die 'Could not download the installer signature.'
    minisign -Vqm "$work/install.sh" -P "$key" || die 'Installer signature verification failed.'
    if [[ $scope == --system ]]; then
        if [[ -t 2 ]]; then exec </dev/tty; fi
        sudo bash "$work/install.sh" --system --public-key "$key"
    else
        bash "$work/install.sh" --user --public-key "$key"
    fi
}

main "$@"
