#!/usr/bin/env bash
set -euo pipefail

# CPUAdjust installer script
# Builds the release binary, sets up /etc/cpu-adjust (root:root 0755) with a
# regular root:cpu-adjust 0660 config.toml file, migrates any legacy config
# referenced by an existing installed systemd unit, and installs/restarts the
# systemd unit and desktop launcher.

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CONFIG_DIR="/etc/cpu-adjust"
CONFIG_FILE="${CONFIG_DIR}/config.toml"

if [[ "${EUID}" -ne 0 ]]; then
    echo "Error: scripts/install.sh must be run as root (e.g. sudo ./scripts/install.sh)" >&2
    exit 1
fi

# Detect any legacy --config <path> from an existing installed systemd unit
LEGACY_CONFIG=""
for UNIT_CANDIDATE in /etc/systemd/system/cpu-adjust.service /lib/systemd/system/cpu-adjust.service /usr/lib/systemd/system/cpu-adjust.service; do
    if [[ -f "${UNIT_CANDIDATE}" && ! -L "${UNIT_CANDIDATE}" ]]; then
        EXTRACTED="$(sed -n -E 's/^[[:space:]]*ExecStart=.*--config(=|[[:space:]]+)([^[:space:]"]+).*/\2/p' "${UNIT_CANDIDATE}" | head -n 1)"
        if [[ -n "${EXTRACTED}" && "${EXTRACTED}" != "${CONFIG_FILE}" ]]; then
            LEGACY_CONFIG="${EXTRACTED}"
            break
        fi
    fi
done

echo "[1/6] Building release binary..."
if [[ -n "${SUDO_USER:-}" && "${SUDO_USER}" != "root" ]]; then
    sudo -u "${SUDO_USER}" cargo build --release --manifest-path "${REPO_DIR}/Cargo.toml"
else
    cargo build --release --manifest-path "${REPO_DIR}/Cargo.toml"
fi

echo "[2/6] Installing /usr/local/bin/cpu-adjust..."
install -o root -g root -m 0755 "${REPO_DIR}/target/release/cpu-adjust" /usr/local/bin/cpu-adjust
ln -sf /usr/local/bin/cpu-adjust /usr/local/bin/cpu-adjust-gui

echo "[3/6] Creating 'cpu-adjust' system group and ${CONFIG_DIR} directory (root:root 0755)..."
if ! getent group cpu-adjust >/dev/null; then
    groupadd --system cpu-adjust
fi

if [[ -L "${CONFIG_DIR}" ]] || [[ -e "${CONFIG_DIR}" && ! -d "${CONFIG_DIR}" ]]; then
    DIR_BACKUP="${CONFIG_DIR}.bak.$(date +%s)"
    echo "      Moving non-directory ${CONFIG_DIR} aside to ${DIR_BACKUP}..."
    mv -f "${CONFIG_DIR}" "${DIR_BACKUP}"
fi
install -d -o root -g root -m 0755 "${CONFIG_DIR}"
chown -h root:root "${CONFIG_DIR}"
chmod 0755 "${CONFIG_DIR}"

if [[ -L "${CONFIG_FILE}" ]] || [[ -e "${CONFIG_FILE}" && ( ! -f "${CONFIG_FILE}" || "$(stat -c '%u' "${CONFIG_FILE}")" != "0" ) ]]; then
    BACKUP_PATH="${CONFIG_FILE}.bak.$(date +%s)"
    echo "[4/6] Moving non-regular or non-root-owned ${CONFIG_FILE} aside to ${BACKUP_PATH}..."
    mv -f "${CONFIG_FILE}" "${BACKUP_PATH}"
fi

if [[ ! -e "${CONFIG_FILE}" ]]; then
    MIGRATED=0
    if [[ -n "${LEGACY_CONFIG}" && -f "${LEGACY_CONFIG}" && ! -L "${LEGACY_CONFIG}" ]]; then
        TMP_MIGRATE="$(mktemp "${CONFIG_DIR}/.migrate.XXXXXX")"
        chmod 0600 "${TMP_MIGRATE}"
        if cp --no-dereference --no-preserve=all "${LEGACY_CONFIG}" "${TMP_MIGRATE}" && [[ -f "${TMP_MIGRATE}" && ! -L "${TMP_MIGRATE}" ]]; then
            echo "[4/6] Migrating legacy config from installed unit (${LEGACY_CONFIG}) to ${CONFIG_FILE} (root:cpu-adjust 0660)..."
            install -o root -g cpu-adjust -m 0660 "${TMP_MIGRATE}" "${CONFIG_FILE}"
            rm -f "${TMP_MIGRATE}"
            echo "      Migrated settings from ${LEGACY_CONFIG}:"
            grep -E '^[[:space:]]*[^#[:space:]]' "${CONFIG_FILE}" | sed 's/^/        /' || true
            MIGRATED=1
        else
            rm -f "${TMP_MIGRATE}"
            echo "[4/6] WARNING: could not copy legacy config ${LEGACY_CONFIG}; installing the no-op example instead." >&2
            echo "      Re-apply your settings by copying them into ${CONFIG_FILE} manually." >&2
        fi
    fi
    if [[ "${MIGRATED}" -eq 0 ]]; then
        echo "[4/6] Installing default no-op ${CONFIG_FILE} from config.example.toml (root:cpu-adjust 0660)..."
        install -o root -g cpu-adjust -m 0660 "${REPO_DIR}/config.example.toml" "${CONFIG_FILE}"
    fi
else
    echo "[4/6] Preserving existing regular root-owned ${CONFIG_FILE} (ensuring root:cpu-adjust 0660)..."
    chown -h root:cpu-adjust "${CONFIG_FILE}"
    chmod 0660 "${CONFIG_FILE}"
fi

echo "[5/6] Installing systemd unit and desktop launcher..."
UNIT_WAS_ACTIVE=0
if systemctl is-active --quiet cpu-adjust 2>/dev/null || systemctl is-active --quiet cpu-adjust.service 2>/dev/null; then
    UNIT_WAS_ACTIVE=1
    if [[ ! -f /run/cpu-adjust/boot_baseline ]]; then
        install -d -o root -g root -m 0700 /run/cpu-adjust
        install -o root -g root -m 0600 /dev/null /run/cpu-adjust/hw_touched
        printf 'touched=1\n' > /run/cpu-adjust/hw_touched
        chmod 0600 /run/cpu-adjust/hw_touched
    fi
fi
if [[ "${UNIT_WAS_ACTIVE}" -eq 1 ]] || systemctl is-enabled --quiet cpu-adjust.service 2>/dev/null; then
    echo "      Stopping and disabling old cpu-adjust.service unit before upgrade..."
    systemctl stop cpu-adjust.service 2>/dev/null || true
    systemctl disable cpu-adjust.service 2>/dev/null || true
fi
if [[ "${UNIT_WAS_ACTIVE}" -eq 1 && ! -f /run/cpu-adjust/boot_baseline ]]; then
    install -d -o root -g root -m 0700 /run/cpu-adjust
    install -o root -g root -m 0600 /dev/null /run/cpu-adjust/hw_touched
    printf 'touched=1\n' > /run/cpu-adjust/hw_touched
    chmod 0600 /run/cpu-adjust/hw_touched
    echo "      Note: cpu-adjust was already active before upgrade; marked /run/cpu-adjust/hw_touched."
    echo "      Reboot once before relying on 'reset to BIOS'."
fi
install -o root -g root -m 0644 "${REPO_DIR}/systemd/cpu-adjust.service" /etc/systemd/system/cpu-adjust.service
if [[ -f "${REPO_DIR}/assets/cpu-adjust.png" ]]; then
    install -d -m 0755 /usr/share/pixmaps
    install -m 0644 "${REPO_DIR}/assets/cpu-adjust.png" /usr/share/pixmaps/cpu-adjust.png
fi
if [[ -d /usr/share/applications ]]; then
    install -m 0644 "${REPO_DIR}/systemd/cpu-adjust.desktop" /usr/share/applications/cpu-adjust.desktop
fi

echo "[6/6] Reloading systemd daemon and enabling/restarting cpu-adjust.service..."
systemctl daemon-reload
systemctl enable cpu-adjust.service
systemctl restart cpu-adjust.service

TARGET_USER="${SUDO_USER:-$USER}"
cat <<EOF

Installation complete!

Summary of actions & next steps:
  1. Ensure the ryzen_smu kernel module is installed via DKMS and loaded:
       sudo modprobe ryzen_smu

  2. Add your desktop user to the 'cpu-adjust' group so the native GUI, TUI, and CLI
     can edit ${CONFIG_FILE} (mode 0660 in root:root 0755 ${CONFIG_DIR}) without running as root:
       sudo usermod -aG cpu-adjust ${TARGET_USER}
     (Log out and back in, or run 'newgrp cpu-adjust', for group membership to take effect.)

  3. Verify the root daemon status:
       systemctl status cpu-adjust.service
       cpu-adjust status
EOF
