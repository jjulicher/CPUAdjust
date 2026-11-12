# CPUAdjust — Top-level Build Configuration
# Builds the zero-crate Rust binary (daemon, X11 GUI, TUI, CLI) and the
# vendored ryzen_smu v0.1.7 Linux kernel module.

CARGO       ?= cargo
CARGO_FLAGS ?= --locked
ZEN4        ?= 0
PREFIX      ?= /usr/local
DRIVER_DIR  := driver/ryzen_smu

ifeq ($(ZEN4),1)
    override RUSTFLAGS += -C target-cpu=znver4
    export RUSTFLAGS
endif

.PHONY: all build release debug check test driver driver-debug driver-tools \
        driver-clean dkms-install dkms-uninstall install uninstall clean distclean help

all: release

build: release

release:
	$(CARGO) build --release $(CARGO_FLAGS)

debug:
	$(CARGO) build $(CARGO_FLAGS)

check:
	RUSTFLAGS="$(RUSTFLAGS) -D warnings" $(CARGO) check --all-targets $(CARGO_FLAGS)

test:
	$(CARGO) test --all-targets $(CARGO_FLAGS)

driver:
	$(MAKE) -C $(DRIVER_DIR) modules

driver-debug:
	$(MAKE) -C $(DRIVER_DIR) debug

driver-tools:
	$(MAKE) -C $(DRIVER_DIR)/userspace all

driver-clean:
	$(MAKE) -C $(DRIVER_DIR) clean
	rm -f $(DRIVER_DIR)/userspace/monitor_cpu

dkms-install:
	$(MAKE) -C $(DRIVER_DIR) dkms-install

dkms-uninstall:
	$(MAKE) -C $(DRIVER_DIR) dkms-uninstall

install:
	./scripts/install.sh

uninstall:
	@if [ "$$(id -u)" -ne 0 ]; then \
		echo "Error: 'make uninstall' must be run as root (e.g. sudo make uninstall)" >&2; \
		exit 1; \
	fi
	systemctl stop cpu-adjust.service 2>/dev/null || true
	systemctl disable cpu-adjust.service 2>/dev/null || true
	rm -f /etc/systemd/system/cpu-adjust.service
	systemctl daemon-reload
	rm -f $(PREFIX)/bin/cpu-adjust $(PREFIX)/bin/cpu-adjust-gui
	rm -f /usr/share/applications/cpu-adjust.desktop
	rm -f /usr/share/pixmaps/cpu-adjust.png
	@echo "Uninstalled cpu-adjust binaries, desktop entry, and systemd unit."
	@echo "Note: /etc/cpu-adjust/config.toml was preserved. Remove /etc/cpu-adjust manually if no longer needed."

clean:
	$(CARGO) clean

distclean: clean driver-clean

help:
	@printf '%s\n' \
		"CPUAdjust Build Targets:" \
		"  make [release]       Build optimized release binary (target/release/cpu-adjust)" \
		"  make ZEN4=1          Build release binary tuned for AMD Zen 4 (-C target-cpu=znver4)" \
		"  make debug           Build unoptimized debug binary (target/debug/cpu-adjust)" \
		"  make check           Run warning-strict Cargo type/borrow checks across all targets" \
		"  make test            Run unit, fake-sysfs/SMU, and GUI layout verification tests" \
		"  make driver          Compile standalone driver/ryzen_smu/ryzen_smu.ko kernel module" \
		"  make driver-tools    Compile optional driver/ryzen_smu/userspace/monitor_cpu utility" \
		"  sudo make dkms-install   Register, build, and install ryzen_smu 0.1.7 via DKMS" \
		"  sudo make dkms-uninstall Remove ryzen_smu 0.1.7 from DKMS" \
		"  sudo make install    Build & install cpu-adjust, /etc/cpu-adjust/config.toml, and systemd service" \
		"  sudo make uninstall  Stop/remove service and binaries (preserves /etc/cpu-adjust/config.toml)" \
		"  make clean           Clean Rust build artifacts (target/)" \
		"  make distclean       Clean both Rust artifacts and kernel module build outputs"
