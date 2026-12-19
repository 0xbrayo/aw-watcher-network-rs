.PHONY: help all build install install-all test lint format clean uninstall install-service uninstall-service enable-service disable-service

.DEFAULT_GOAL := all

# Determine PREFIX based on whether we're using sudo or not
DESTDIR ?=
ifeq ($(SUDO_USER),)
    PREFIX ?= $(HOME)/.local
else
    PREFIX ?= /usr/local
endif

SERVICE_DIR := $(HOME)/.config/systemd/user
BINARY := $(PREFIX)/bin/aw-watcher-network-rs

# The service targets manage a systemd *user* service: refuse them under sudo
define require_user
	@if [ -n "$(SUDO_USER)" ]; then \
		echo "The systemd user service is per user: run 'make $@' without sudo."; \
		exit 1; \
	fi
endef

# Build in release mode by default, unless RELEASE=false
ifeq ($(RELEASE), false)
	CARGO_FLAGS :=
	TARGET_DIR := debug
else
	CARGO_FLAGS := --release
	TARGET_DIR := release
endif
BUILT := target/$(TARGET_DIR)/aw-watcher-network-rs

help:
	@echo "Available targets:"
	@echo "  all               - Same as build (the default)"
	@echo "  build             - Build the project (release mode by default)"
	@echo "  install           - Install binary to \$$PREFIX/bin (PREFIX default: ~/.local)"
	@echo "  install-all       - Complete setup (install + enable service)"
	@echo "  test              - Run tests"
	@echo "  lint              - Run clippy linting"
	@echo "  format            - Format code with rustfmt"
	@echo "  clean             - Remove build artifacts"
	@echo "  install-service   - Install systemd user service"
	@echo "  uninstall-service - Uninstall systemd user service"
	@echo "  enable-service    - Install, enable and start the service"
	@echo "  disable-service   - Disable and stop the service"
	@echo "  uninstall         - Uninstall binary and service"
	@echo ""
	@echo "Options:"
	@echo "  RELEASE=false     - Build in debug mode"
	@echo "  PREFIX=...        - Install somewhere else"
	@echo "  make && sudo make install"
	@echo "                    - Install the binary system-wide to /usr/local"
	@echo "                      (the service targets are per user, run them without sudo)"

all: build

build:
	cargo build $(CARGO_FLAGS)

# Under sudo, install what was built rather than running cargo as root
ifeq ($(SUDO_USER),)
install: build
endif
install:
	@test -f $(BUILT) || { echo "$(BUILT) is missing: run 'make' without sudo first."; exit 1; }
	mkdir -p $(DESTDIR)$(PREFIX)/bin/
	install -m 755 $(BUILT) $(DESTDIR)$(BINARY)
	@echo ""
	@echo "Binary installed to $(DESTDIR)$(BINARY)"
	@echo ""
	@echo "Next steps:"
	@echo "  1. Recommended: Add to aw-qt (ActivityWatch GUI) config"
	@echo "  2. Alternative: Run as systemd service with 'make enable-service'"
	@echo "  3. Test manually: aw-watcher-network-rs"

install-all: install
	$(MAKE) enable-service
	@echo ""
	@echo "Installation complete!"
	@echo "  The watcher is now installed and running as a systemd service."
	@echo ""
	@echo "Check status with: systemctl --user status aw-watcher-network"
	@echo "View logs with:    journalctl --user -u aw-watcher-network -f"

test:
	cargo test

lint:
	cargo clippy -- -D warnings

format:
	cargo fmt

install-service:
	$(require_user)
	@echo "Installing systemd user service..."
	mkdir -p $(SERVICE_DIR)
	sed 's|^ExecStart=.*|ExecStart=$(BINARY)|' aw-watcher-network.service > $(SERVICE_DIR)/aw-watcher-network.service
	chmod 644 $(SERVICE_DIR)/aw-watcher-network.service
	systemctl --user daemon-reload
	@echo "Service installed. Use 'make enable-service' to enable and start it."

uninstall-service:
	$(require_user)
	@echo "Uninstalling systemd user service..."
	systemctl --user disable --now aw-watcher-network 2>/dev/null || true
	rm -f $(SERVICE_DIR)/aw-watcher-network.service
	systemctl --user daemon-reload
	@echo "Service uninstalled."

enable-service: install-service
	@echo "Enabling and starting service..."
	systemctl --user enable --now --no-block aw-watcher-network
	@echo "Service status:"
	@systemctl --user status aw-watcher-network --no-pager || true

disable-service:
	$(require_user)
	@echo "Disabling and stopping service..."
	systemctl --user disable --now aw-watcher-network
	@echo "Service disabled."

# Under sudo only the system-wide binary is removed; the user service is
# removed with 'make uninstall-service', without sudo
ifeq ($(SUDO_USER),)
uninstall: uninstall-service
endif
uninstall:
	rm -f $(DESTDIR)$(BINARY)
	@echo "Uninstalled."

clean:
	cargo clean
