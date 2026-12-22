-include nanodrip.env
export NANODRIP_DEVICE NANODRIP_WIFI_SSID NANODRIP_WIFI_PASS NANODRIP_AP_PASS
export NANODRIP_MQTT NANODRIP_MQTT_USER NANODRIP_MQTT_PASS NANODRIP_NIGHTSCOUT_SECRET

ESP_EXPORT := .espup-export.sh
PORT ?= /dev/ttyACM0
DIST ?= dist
TAG ?= $(shell git describe --tags --exact-match 2>/dev/null || python3 -c 'import tomllib; print("v" + tomllib.load(open("Cargo.toml","rb"))["workspace"]["package"]["version"])')
SERVER_TARGET ?= x86_64-unknown-linux-musl
LEVEL ?= minor
VERSION ?=
FIRMWARE := firmware/target/xtensa-esp32s3-espidf/release/nanodrip-firmware
REMAP := --remap-path-prefix=$(CURDIR)=/src --remap-path-prefix=$(HOME)=/build
ESP_RELEASE_UNSET := -u NANODRIP_DEVICE -u NANODRIP_WIFI_SSID -u NANODRIP_WIFI_PASS -u NANODRIP_AP_PASS -u NANODRIP_MQTT -u NANODRIP_MQTT_USER -u NANODRIP_MQTT_PASS -u NANODRIP_NIGHTSCOUT_SECRET
# mise pins RUSTUP_TOOLCHAIN for the host crates, which would hide the esp one.
# esp-idf also refuses to run from a venv, so it gets the bare mise python, and
# its esp-clang links an older libxml2 than current distributions ship.
ESP_PYTHON = $(shell mise where python)/bin
ESP_LIBS = $(shell mise where conda:libxml2)/lib
ESP_ENV = . ./$(ESP_EXPORT) && cd firmware && env -u VIRTUAL_ENV HOST_RUSTUP_TOOLCHAIN="$$RUSTUP_TOOLCHAIN" PATH="$(ESP_PYTHON):$$PATH" LD_LIBRARY_PATH="$(ESP_LIBS)" RUSTUP_TOOLCHAIN=esp

# `make clean-build`: cargo's output for the host and the firmware, and the
# test and lint caches, all made again offline
CLEAN_BUILD := target firmware/target $(DIST) .pytest_cache .ruff_cache
# `make clean-intermediates`: these cargo targets less the files at the top of
# each release/ dir, where $(FIRMWARE) is for `make flash`. the next build
# compiles every crate again
CLEAN_INTERMEDIATES := target firmware/target
# `make clean-deps`: the esp-idf checkout and its compilers, about 3.5 GB that
# the next firmware build takes a long while to fetch again, and the venv uv
# makes again from uv.lock. backups/ and dexcom.key are never removed.
CLEAN_DEPS := firmware/.embuild .venv

build:
	cargo build --release
.PHONY: build

$(ESP_EXPORT):
	espup install --targets esp32s3 --export-file $(ESP_EXPORT)

toolchain:
	mise install
	rustup target add wasm32-unknown-unknown
	espup install --targets esp32s3 --export-file $(ESP_EXPORT)
.PHONY: toolchain

firmware: $(ESP_EXPORT)
	$(ESP_ENV) cargo build --release
.PHONY: firmware

release-firmware: $(ESP_EXPORT)
	rustup target list --installed | grep -qx wasm32-unknown-unknown || rustup target add wasm32-unknown-unknown
	$(ESP_ENV) env $(ESP_RELEASE_UNSET) \
		RUSTFLAGS="$(REMAP)" \
		CARGO_TARGET_XTENSA_ESP32S3_ESPIDF_RUSTFLAGS="--cfg espidf_time64 $(REMAP)" \
		cargo build --release --locked
	mkdir -p "$(DIST)"
	espflash save-image --chip esp32s3 --flash-size 16mb \
		--partition-table firmware/partitions.csv \
		--merge --skip-padding --skip-update-check \
		"$(FIRMWARE)" "$(DIST)/nanodrip-firmware-$(TAG)-esp32s3-merged.bin"
	espflash save-image --chip esp32s3 --flash-size 16mb \
		--partition-table firmware/partitions.csv \
		--skip-update-check \
		"$(FIRMWARE)" "$(DIST)/nanodrip-firmware-$(TAG)-esp32s3-app.bin"
.PHONY: release-firmware

define BUILD_RELEASE_SERVER
	rustup target list --installed | grep -qx wasm32-unknown-unknown || rustup target add wasm32-unknown-unknown
	rustup target list --installed | grep -qx "$(1)" || rustup target add "$(1)"
	env RUSTFLAGS="$(REMAP)" \
		CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="rust-lld" \
		CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C link-self-contained=yes $(REMAP)" \
		CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="rust-lld" \
		CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C link-self-contained=yes $(REMAP)" \
		cargo build --release --locked -p nanodrip-server --target "$(1)"
	name="nanodrip-server-$(TAG)-$(1)"; \
		mkdir -p "$(DIST)/$$name" && \
		cp "target/$(1)/release/nanodrip-server" "$(DIST)/$$name/" && \
		for f in LICENSE README.md; do [ -f "$$f" ] && cp "$$f" "$(DIST)/$$name/"; done && \
		tar -C "$(DIST)" -czf "$(DIST)/$$name.tar.gz" "$$name" && \
		rm -rf "$(DIST)/$$name"
endef

release-server:
	$(call BUILD_RELEASE_SERVER,$(SERVER_TARGET))
.PHONY: release-server

release-server-x86_64:
	$(call BUILD_RELEASE_SERVER,x86_64-unknown-linux-musl)
.PHONY: release-server-x86_64

release-server-aarch64:
	$(call BUILD_RELEASE_SERVER,aarch64-unknown-linux-musl)
.PHONY: release-server-aarch64

release-checksums: release-firmware release-server-x86_64 release-server-aarch64
	cd "$(DIST)" && LC_ALL=C sha256sum nanodrip-* > SHA256SUMS
.PHONY: release-checksums

release: release-checksums
.PHONY: release

bump:
	python3 tools/bump.py --level "$(LEVEL)" $(if $(VERSION),--version "$(VERSION)",)
.PHONY: bump

flash: firmware
	cd firmware && espflash flash --non-interactive --port $(PORT) --partition-table partitions.csv ../$(FIRMWARE)
.PHONY: flash

monitor:
	espflash monitor --non-interactive --port $(PORT)
.PHONY: monitor

import-keys:
	uv run --with opencv-python-headless tools/import_keys.py --host $(HOST)
.PHONY: import-keys

media: build
	python3 tools/capture_media.py
.PHONY: media

lint:
	cargo fmt --all --check
	cargo clippy --all-targets -- -D warnings
	ruff check tests tools
.PHONY: lint

test:
	cargo test --workspace
	python3 -m unittest tests/test_release.py tests/test_media.py
.PHONY: test

test-e2e:
	cargo build --bin nanodrip-sim --bin nanodrip-server
	uv run pytest
.PHONY: test-e2e

precommit: lint build test
.PHONY: precommit

clean-build:
	rm -rf $(CLEAN_BUILD)
	find tests tools -name __pycache__ -type d -prune -exec rm -rf {} +
.PHONY: clean-build

clean-intermediates:
	for t in $(CLEAN_INTERMEDIATES); do [ ! -d $$t ] || { \
		find $$t -regextype posix-extended ! -type d ! -name CACHEDIR.TAG \
			\( -name '*.d' -o ! -regex "$$t/([^/]+/)?release/[^/]+" \) -delete && \
		find $$t -mindepth 1 -type d -empty -delete; } || exit 1; done
	find tests tools -name __pycache__ -type d -prune -exec rm -rf {} +
.PHONY: clean-intermediates

clean-deps:
	rm -rf $(CLEAN_DEPS)
.PHONY: clean-deps

clean: clean-build clean-deps
.PHONY: clean
