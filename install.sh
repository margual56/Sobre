#!/bin/sh
# Installs the latest Sobre release for the current user. No root needed.
#
#   curl -fsSL https://raw.githubusercontent.com/margual56/Sobre/main/install.sh | sh
#
# Run the same command again to update. To remove it (your mail and settings are kept):
#
#   curl -fsSL https://raw.githubusercontent.com/margual56/Sobre/main/install.sh | sh -s -- --uninstall
#
# It writes the same files as Settings -> Installation in the app (see
# src-tauri/src/install.rs), so the app can update or uninstall this copy.

set -eu

REPO="margual56/Sobre"

say() { printf '%s\n' "$*"; }
die() { printf 'sobre: %s\n' "$*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "this script needs '$1'. Install it and try again."; }
fetch() { curl -fL --proto '=https' --proto-redir '=https' --retry 2 "$@"; }

sha256_of() { sha256sum <"$1" | awk '{ print $1 }'; }

# Print "<sha256> <url>" for the AppImage in a GitHub release document.
# Within an asset, GitHub lists the digest before the download address.
pick_appimage() {
    tr ',' '\n' | awk -v prefix="https://github.com/$REPO/releases/download/" '
        function value(line) { sub(/^[^:]*:[ \t]*"/, "", line); sub(/".*$/, "", line); return line }
        /"digest"[ \t]*:[ \t]*"sha256:/ { sum = value($0); sub(/^sha256:/, "", sum) }
        /"browser_download_url"[ \t]*:/ {
            url = value($0)
            if (index(url, prefix) == 1 && url ~ /\.AppImage$/) {
                print sum, url
                exit
            }
            sum = ""
        }'
}

# Quote a path for the Exec line of a desktop entry. The format unescapes the
# value once before the shell-style quoting, hence the doubled backslashes.
exec_quote() {
    printf '"%s"' "$(printf '%s' "$1" | sed -e 's/[\\"`$]/\\&/g' -e 's/\\/\\\\/g' -e 's/%/%%/g')"
}

refresh_menus() {
    update-desktop-database "$data_home/applications" >/dev/null 2>&1 || true
    gtk-update-icon-cache -q -t "$data_home/icons/hicolor" >/dev/null 2>&1 || true
    kbuildsycoca6 --noincremental >/dev/null 2>&1 || true
}

uninstall() {
    rm -f "$entry" "$icon" "$program"
    refresh_menus
    say "Sobre was removed. Your mail and settings were left alone."
}

install_sobre() {
    [ "$(uname -s)" = Linux ] || die "Sobre only runs on Linux."
    case "$(uname -m)" in
        x86_64 | amd64) ;;
        *) die "Sobre is only built for x86-64, and this computer is $(uname -m)." ;;
    esac
    for tool in curl awk sed tr sha256sum mktemp; do need "$tool"; done

    say "Looking for the latest version..."
    release=$(fetch -sS -H 'Accept: application/vnd.github+json' \
        "https://api.github.com/repos/$REPO/releases/latest") ||
        die "could not reach GitHub. Try again in a while."
    asset=$(printf '%s\n' "$release" | pick_appimage)
    [ -n "$asset" ] || die "the latest release has no AppImage."
    expected=${asset%% *}
    url=${asset#* }
    [ -n "$expected" ] || die "the release has no published checksum, so the download cannot be checked."
    tag=${url%/*}
    tag=${tag##*/}

    if [ -f "$program" ] && [ -f "$entry" ] && [ "$(sha256_of "$program")" = "$expected" ]; then
        say "Sobre ${tag#v} is already installed and up to date."
        return
    fi

    # Download next to the final path so that replacing it is a single rename.
    mkdir -p "$(dirname "$program")" "$(dirname "$entry")" "$(dirname "$icon")"
    staged=$(mktemp "$(dirname "$program")/.Sobre.AppImage.XXXXXX")
    staged_icon=$(mktemp "$(dirname "$icon")/.sobre.XXXXXX")
    trap 'rm -f "$staged" "$staged_icon"' EXIT
    trap 'exit 1' HUP INT TERM

    say "Downloading Sobre ${tag#v}..."
    if [ -t 2 ]; then progress=--progress-bar; else progress=-sS; fi
    fetch "$progress" -o "$staged" "$url" || die "the download failed. Nothing was changed."
    [ "$(sha256_of "$staged")" = "$expected" ] ||
        die "the download does not match the published checksum. Nothing was changed."

    chmod 755 "$staged"
    mv -f "$staged" "$program"

    # The app works without its icon, so do not stop if this fails.
    if fetch -sS -o "$staged_icon" \
        "https://raw.githubusercontent.com/$REPO/$tag/src-tauri/icons/128x128%402x.png"; then
        chmod 644 "$staged_icon"
        mv -f "$staged_icon" "$icon"
    else
        say "The icon could not be downloaded; the menu entry will have none."
    fi

    cat >"$entry" <<ENTRY
[Desktop Entry]
Type=Application
Name=Sobre
GenericName=Email Client
Comment=A small local email client
Exec=$(exec_quote "$program")
TryExec=$program
Icon=sobre
Terminal=false
Categories=Network;Email;
Keywords=mail;email;inbox;
StartupWMClass=sobre
StartupNotify=true
ENTRY
    refresh_menus

    say "Sobre ${tag#v} is installed. Open it from your application menu, or run:"
    say "  $program"
    say "If Sobre was already running, quit it from the tray and open it again."
    if ! command -v fusermount3 >/dev/null 2>&1 && ! command -v fusermount >/dev/null 2>&1; then
        say ""
        say "Note: AppImages need FUSE, which seems to be missing. If Sobre does not"
        say "start, install the 'fuse3' package of your distribution."
    fi
}

# Called on the last line, so a partly downloaded script does nothing.
main() {
    [ -n "${HOME:-}" ] || die "HOME is not set."
    data_home=${XDG_DATA_HOME:-"$HOME/.local/share"}
    program="$HOME/.local/bin/Sobre.AppImage"
    entry="$data_home/applications/sobre.desktop"
    icon="$data_home/icons/hicolor/256x256/apps/sobre.png"

    case "${1:-}" in
        "") install_sobre ;;
        --uninstall) uninstall ;;
        *) die "unknown option '$1'. The only option is --uninstall." ;;
    esac
}

main "$@"
