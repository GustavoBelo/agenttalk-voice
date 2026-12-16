#!/usr/bin/env bash
set -euo pipefail

DRY_RUN=0
FORCE=0

usage() {
    cat <<'EOF'
Usage: scripts/install.sh [OPTIONS]

Build the release binary and install agenttalk-voice + adapter/device.py
into the user's XDG directories, symlinking the binary into XDG_BIN_HOME.

Options:
  --dry-run   Print actions without building or modifying any files
  --force     Replace an existing non-managed file/symlink in XDG_BIN_HOME
  -h, --help  Show this help message
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --dry-run) DRY_RUN=1 ;;
        --force) FORCE=1 ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "install.sh: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"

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

if ! command -v cargo >/dev/null 2>&1; then
    CARGO_BIN_DIR="${CARGO_HOME:-${HOME}/.cargo}/bin"
    if [ -x "${CARGO_BIN_DIR}/cargo" ]; then
        export PATH="${CARGO_BIN_DIR}:${PATH}"
    fi
fi

if [ "$DRY_RUN" -eq 0 ] && ! command -v cargo >/dev/null 2>&1; then
    echo "install.sh: cargo not found in PATH" >&2
    exit 1
fi

if [ -e "$BIN_LINK" ] || [ -L "$BIN_LINK" ]; then
    current_target=""
    if [ -L "$BIN_LINK" ]; then
        current_target="$(readlink "$BIN_LINK" || true)"
    fi
    if [ "$current_target" != "$INSTALLED_BIN" ] && [ "$FORCE" -ne 1 ]; then
        echo "install.sh: refusing to overwrite existing ${BIN_LINK} (not managed by this installer; pass --force to replace)" >&2
        exit 1
    fi
fi

run cargo build --release --manifest-path "${REPO_ROOT}/Cargo.toml"
run install -d "${INSTALL_DIR}/adapter" "${BIN_HOME}"
run install -m 0755 "${REPO_ROOT}/target/release/agenttalk-voice" "${INSTALLED_BIN}"
run install -m 0644 "${REPO_ROOT}/adapter/device.py" "${INSTALLED_ADAPTER}"
run ln -sfn "${INSTALLED_BIN}" "${BIN_LINK}"

echo "Installed binary:  ${INSTALLED_BIN}"
echo "Installed adapter: ${INSTALLED_ADAPTER}"
echo "Symlink:           ${BIN_LINK} -> ${INSTALLED_BIN}"
echo "Default config:    ${DEFAULT_CONFIG}"

case ":${PATH}:" in
    *":${BIN_HOME}:"*) ;;
    *)
        echo "Note: ${BIN_HOME} is not currently in PATH."
        ;;
esac
