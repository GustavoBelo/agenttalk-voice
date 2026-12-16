#!/usr/bin/env bash
set -euo pipefail

DRY_RUN=0

usage() {
    cat <<'EOF'
Usage: scripts/uninstall.sh [OPTIONS]

Remove the installed agenttalk-voice binary, adapter/device.py, and managed
symlink from XDG directories. User configuration in XDG_CONFIG_HOME is kept.

Options:
  --dry-run   Print actions without removing any files
  -h, --help  Show this help message
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run) DRY_RUN=1 ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "uninstall.sh: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

DATA_HOME="${XDG_DATA_HOME:-${HOME}/.local/share}"
BIN_HOME="${XDG_BIN_HOME:-${HOME}/.local/bin}"
CONFIG_HOME="${XDG_CONFIG_HOME:-${HOME}/.config}"

INSTALL_DIR="${DATA_HOME}/agenttalk-voice"
BIN_LINK="${BIN_HOME}/agenttalk-voice"
INSTALLED_BIN="${INSTALL_DIR}/agenttalk-voice"
INSTALLED_ADAPTER="${INSTALL_DIR}/adapter/device.py"
DEFAULT_CONFIG="${CONFIG_HOME}/agenttalk/voice.json"

run() {
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '[dry-run] %s\n' "$*"
    else
        "$@"
    fi
}

if [ -L "$BIN_LINK" ]; then
    current_target="$(readlink "$BIN_LINK" || true)"
    if [ "$current_target" = "$INSTALLED_BIN" ]; then
        run rm -f "$BIN_LINK"
    else
        echo "uninstall.sh: keeping ${BIN_LINK} (points to ${current_target}, not ${INSTALLED_BIN})"
    fi
elif [ -e "$BIN_LINK" ]; then
    echo "uninstall.sh: keeping ${BIN_LINK} (not a symlink managed by this installer)"
fi

if [ -e "$INSTALLED_BIN" ] || [ -L "$INSTALLED_BIN" ]; then
    run rm -f "$INSTALLED_BIN"
fi

if [ -e "$INSTALLED_ADAPTER" ] || [ -L "$INSTALLED_ADAPTER" ]; then
    run rm -f "$INSTALLED_ADAPTER"
fi

if [ -d "${INSTALL_DIR}/adapter" ]; then
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '[dry-run] rmdir --ignore-fail-on-non-empty %s\n' "${INSTALL_DIR}/adapter"
    else
        rmdir --ignore-fail-on-non-empty "${INSTALL_DIR}/adapter"
    fi
fi

if [ -d "${INSTALL_DIR}" ]; then
    if [ "$DRY_RUN" -eq 1 ]; then
        printf '[dry-run] rmdir --ignore-fail-on-non-empty %s\n' "${INSTALL_DIR}"
    else
        rmdir --ignore-fail-on-non-empty "${INSTALL_DIR}"
    fi
fi

echo "Uninstalled agenttalk-voice from ${INSTALL_DIR}."
if [ -e "$DEFAULT_CONFIG" ]; then
    echo "User config preserved at ${DEFAULT_CONFIG}."
fi
