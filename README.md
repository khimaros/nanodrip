# <img src="docs/media/icon.svg" alt="" width="40"> nanodrip

local ESP32-S3 reader and Linux server for Dexcom G7, One+, and Stelo CGM
sensors with MQTT publishing and a dark OLED web UI.

![nanodrip dark OLED CGM dashboard](docs/media/hero.webp)

status: active | tags: hardware, embedded

Dexcom sensors lock readings behind a phone app and cloud account, and can only
talk to one BLE collector at a time. nanodrip replaces that collector with a
dedicated ESP32-S3 board (or a headless Linux server accepting Nightscout
uploads), keeping years of history locally with an offline web dashboard and
MQTT feed. experimental -- do not use for treatment decisions.

## features

- **direct BLE sensor reading**: pairs with Dexcom G7, One+, and Stelo sensors
  on ESP32-S3, recovers gaps from sensor backfill, and tracks multiple people
  on one board.
- **local dark OLED web UI**: live glucose readout, 30-minute learned forecast,
  time-in-range bar, multi-person comparison, meal/meter/unreliable tagging,
  and nighttime compression-low detection.
- **MQTT and Nightscout integration**: publishes live and backfilled readings
  in chronological order to per-sensor and per-person MQTT topics, and accepts
  Nightscout v1 uploads on firmware and Linux.
- **long-term offline history**: stores roughly 12 years of readings in a
  wear-leveled 16 MB flash ring on ESP32-S3, or file-backed storage with
  VictoriaMetrics and VictoriaLogs export on Linux.

## quick start

download prebuilt firmware and server binaries from
[GitHub Releases](https://github.com/khimaros/nanodrip/releases).

flash an ESP32-S3 board with `espflash`:

```sh
sha256sum -c SHA256SUMS --ignore-missing
espflash write-bin 0x0 nanodrip-firmware-<tag>-esp32s3-merged.bin
```

for in-place firmware upgrades that preserve NVS, `log`, and `tags`, flash
`nanodrip-firmware-<tag>-esp32s3-app.bin` at `0x20000`. on first boot, join the
`nanodrip-setup` WiFi network and open the setup gateway address to set WiFi
and pair a sensor.

or install the static Linux server (`nanodrip-server`) via
[reap](https://github.com/khimaros/reap):

```sh
reap install -a 'nanodrip-server-*linux-musl*.tar.gz' github.com/khimaros/nanodrip
nanodrip-server set-secret --data-dir ./data --person 0 --secret <secret>
nanodrip-server serve --data-dir ./data --ui-listen 127.0.0.1:8160 --nightscout-listen 127.0.0.1:8162
```

## usage

- **pair a 4-digit sensor**: G7 and Stelo sensors need public pairing
  certificates imported once (`HOST=<device-host> make import-keys`), then
  enter the applicator code under "people and sensors" in the web UI. remove
  the Dexcom app from the sensor first.
- **inspect and tag history**: open `/` on the board (or
  `http://127.0.0.1:8160/` on `nanodrip-server`) to view curves and targets,
  ctrl+drag to zoom, click the chart or `+` to add `note`, `meter`, or
  `unreliable` tags, and switch to "everyone" to compare people side by side.
- **consume MQTT**: set a broker under "mqtt broker" in the web UI; readings
  publish at QoS 1 to `nanodrip/<device>/<sensor>/glucose` and
  `nanodrip/<device>/person/<name>/glucose` with only the newest reading
  retained.
- **upload from iOS**: configure a per-person Nightscout API secret and point a
  Nightscout v1 uploader (such as xDrip4iOS behind an HTTPS reverse proxy) at
  `/api/v1/entries`.

see [docs/reference.md](docs/reference.md) for the complete HTTP API table,
MQTT payload schema, `nanodrip-server` subcommands, and flash backup tools.

## architecture

```text
Dexcom G7/One+/Stelo (BLE) -> ESP32-S3 (nanodrip-core + nanodrip-app) -> MQTT / local web UI
Nightscout v1 uploader     -> nanodrip-server (Linux, optional)       -> VictoriaMetrics / web UI
```

| target | requirements | notes |
| --- | --- | --- |
| ESP32-S3 (N16R8) | 16 MB flash, octal PSRAM | primary target; ~12 years flash log |
| ESP32-S3 (no PSRAM) | 16 MB flash | in-memory store limited to ~70 days |
| Linux (`x86_64`, `aarch64`) | static musl binary | headless Nightscout ingest, no BLE |

protocol logic (`crates/nanodrip-core`), storage/HTTP/MQTT (`crates/nanodrip-app`),
and analytics (`crates/nanodrip-analytics`) run on both ESP32-S3 and Linux,
keeping `firmware` thin so the full stack is tested against an independent
emulated sensor.

caveats:

- **experimental**: the BLE protocol is reverse-engineered; do not use nanodrip
  for treatment decisions, and expect one BLE collector per sensor.
- **trusted network required**: HTTP and MQTT are unencrypted with no login,
  and WiFi/pairing secrets sit unencrypted in flash. put an HTTPS reverse proxy
  in front of Nightscout endpoints when exposing them beyond a trusted LAN.
- **certificates fetched locally**: 4-digit pairing certificates are imported
  on-device via `make import-keys` and are not redistributed in the repository.

## development

toolchains are pinned in [mise.toml](mise.toml):

```sh
mise install
make toolchain   # install wasm32 target and ESP32-S3 toolchain
make build       # build release host binaries (nanodrip-server, nanodrip-sim)
make firmware    # build ESP32-S3 firmware (make flash && make monitor to deploy)
make test-e2e    # Python end-to-end tests against emulated sensor and broker
make media       # regenerate deterministic docs/media/hero.webp
make precommit   # fmt, clippy, ruff, build, and unit/release/media checks
make release     # package firmware images, musl archives, and SHA256SUMS into dist/
```

see [DESIGN.md](DESIGN.md), [CONTRIBUTING.md](CONTRIBUTING.md), and
[docs/reference.md](docs/reference.md).

---

license: GPL-3.0-only. sensor protocol derived from
[xDrip+](https://github.com/NightscoutFoundation/xDrip) (GPL-3.0), with G5/G6
background from
[Dexcom-ESP32-Reader](https://github.com/TheEpicBigBoss/Dexcom-ESP32-Reader)
(Apache-2.0).
