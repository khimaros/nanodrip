-include nanodrip.env
export NANODRIP_DEVICE NANODRIP_WIFI_SSID NANODRIP_WIFI_PASS NANODRIP_AP_PASS
export NANODRIP_MQTT NANODRIP_MQTT_USER NANODRIP_MQTT_PASS NANODRIP_NIGHTSCOUT_SECRET

ESP_EXPORT := .espup-export.sh
PORT ?= /dev/ttyACM0
FIRMWARE := firmware/target/xtensa-esp32s3-espidf/release/nanodrip-firmware
# mise pins RUSTUP_TOOLCHAIN for the host crates, which would hide the esp one.
# esp-idf also refuses to run from a venv, so it gets the bare mise python, and
# its esp-clang links an older libxml2 than current distributions ship.
ESP_PYTHON := $(shell mise where python)/bin
ESP_LIBS := $(shell mise where conda:libxml2)/lib
ESP_ENV := . ./$(ESP_EXPORT) && cd firmware && env -u VIRTUAL_ENV PATH="$(ESP_PYTHON):$$PATH" LD_LIBRARY_PATH="$(ESP_LIBS)" RUSTUP_TOOLCHAIN=esp

# `make clean-build`: cargo's output for the host and the firmware, and the
# test and lint caches, all made again offline
CLEAN_BUILD := target firmware/target .pytest_cache .ruff_cache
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

toolchain:
	mise install
	espup install --targets esp32s3 --export-file $(ESP_EXPORT)
.PHONY: toolchain

firmware:
	$(ESP_ENV) cargo build --release
.PHONY: firmware

flash: firmware
	cd firmware && espflash flash --non-interactive --port $(PORT) --partition-table partitions.csv ../$(FIRMWARE)
.PHONY: flash

monitor:
	espflash monitor --non-interactive --port $(PORT)
.PHONY: monitor

import-keys:
	uv run --with opencv-python-headless tools/import_keys.py --host $(HOST)
.PHONY: import-keys

test-e2e:
	cargo build --bin nanodrip-sim --bin nanodrip-server
	uv run pytest
.PHONY: test-e2e

precommit:
	cargo fmt --all --check
	cargo clippy --all-targets -- -D warnings
	uv run --with ruff ruff check tests tools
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
.PHONY: clean-intermediates

clean-deps:
	rm -rf $(CLEAN_DEPS)
.PHONY: clean-deps

clean: clean-build clean-deps
.PHONY: clean
