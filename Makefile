.PHONY: help all build install install-all test lint format clean uninstall install-service uninstall-service enable-service disable-service

# Determine PREFIX based on whether we're using sudo or not
DESTDIR :=
ifeq ($(SUDO_USER),)
    PREFIX := $(HOME)/.local
else
    PREFIX := /usr/local
endif

# Build in release mode by default, unless RELEASE=false
ifeq ($(RELEASE), false)
	CARGO_FLAGS :=
	TARGET_DIR := debug
else
	CARGO_FLAGS := --release
	TARGET_DIR := release
endif

help:
	@echo "Available targets:"
	@echo "  build             - Build the project (release mode by default)"
	@echo "  install           - Install binary to PREFIX (default: ~/.local/bin)"
	@echo "  install-all       - Complete setup (install + enable service)"
	@echo "  test              - Run tests"
	@echo "  lint              - Run clippy linting"
	@echo "  format            - Format code with rustfmt"
	@echo "  clean             - Remove build artifacts"
	@echo "  install-service   - Install systemd user service"
	@echo "  uninstall-service - Uninstall systemd user service"
	@echo "  enable-service    - Install and enable the service"
	@echo "  disable-service   - Disable and stop the service"
	@echo "  uninstall         - Uninstall binary and service"
	@echo ""
	@echo "Options:"
	@echo "  RELEASE=false     - Build in debug mode"
	@echo "  sudo make install - Install system-wide to /usr/local"

all: build

build:
	cargo build $(CARGO_FLAGS)

install: build
	mkdir -p $(DESTDIR)$(PREFIX)/bin/
	install -m 755 target/$(TARGET_DIR)/aw-watcher-network-rs $(DESTDIR)$(PREFIX)/bin/aw-watcher-network-rs
	@echo ""
	@echo "Binary installed to $(DESTDIR)$(PREFIX)/bin/aw-watcher-network-rs"
	@echo ""
	@echo "Next steps:"
	@echo "  1. Recommended: Add to aw-qt (ActivityWatch GUI) config"
	@echo "  2. Alternative: Run as systemd service with 'make enable-service'"
	@echo "  3. Test manually: aw-watcher-network-rs"

install-all: install enable-service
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
	@echo "Installing systemd user service..."
	mkdir -p $(HOME)/.config/systemd/user
	install -m 644 aw-watcher-network.service $(HOME)/.config/systemd/user/aw-watcher-network.service
	systemctl --user daemon-reload
	@echo "Service installed. Use 'make enable-service' to enable and start it."

uninstall-service:
	@echo "Uninstalling systemd user service..."
	systemctl --user stop aw-watcher-network 2>/dev/null || true
	systemctl --user disable aw-watcher-network 2>/dev/null || true
	rm -f $(HOME)/.config/systemd/user/aw-watcher-network.service
	systemctl --user daemon-reload
	@echo "Service uninstalled."

enable-service: install-service
	@echo "Enabling and starting service..."
	systemctl --user enable aw-watcher-network
	systemctl --user start aw-watcher-network
	@echo "Service status:"
	@systemctl --user status aw-watcher-network --no-pager

disable-service:
	@echo "Disabling and stopping service..."
	systemctl --user stop aw-watcher-network
	systemctl --user disable aw-watcher-network
	@echo "Service disabled."

uninstall: disable-service uninstall-service
	rm -f $(DESTDIR)$(PREFIX)/bin/aw-watcher-network-rs
	@echo "Binary and service uninstalled."

clean:
	cargo clean
