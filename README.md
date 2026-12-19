<img src="assets/logo.svg" alt="" width="96">

# nanodrip

ESP32 reader for Dexcom G7, One+ and Stelo sensors. it pairs with the sensor
over BLE, then publishes readings to MQTT and serves a small web UI on your
network.

**experimental. do not use for treatment decisions.** the protocol is reverse
engineered, and a sensor only talks to one reader at a time, so nanodrip takes
the place of the Dexcom app on that sensor.

## hardware

an ESP32-S3 with 16 MB of flash, ideally with octal PSRAM (an N16R8 module). less
flash needs smaller `log` and `tags` partitions in `firmware/partitions.csv`, and other chips
need a different target in `firmware/.cargo/config.toml` and matching settings in
`firmware/sdkconfig.defaults`.

## setup

the toolchain is pinned in `mise.toml`:

    make toolchain

build time configuration comes from `nanodrip.env`, which Git ignores (start
from `nanodrip.env.example`), or from the environment. all of it is optional:

| variable | meaning |
| --- | --- |
| `NANODRIP_WIFI_SSID`, `NANODRIP_WIFI_PASS` | network to join until one is set in the web UI |
| `NANODRIP_AP_PASS` | password of the setup network (default `nanodrip-setup`) |
| `NANODRIP_DEVICE` | name shown in the web UI and used in MQTT topics (default `esp32`) |
| `NANODRIP_MQTT` | broker as `host:port` |
| `NANODRIP_MQTT_USER`, `NANODRIP_MQTT_PASS` | broker login |
| `NANODRIP_NIGHTSCOUT_SECRET` | Nightscout API secret for the first person until changed in the web UI |

build and flash:

    make flash
    make monitor

the "wifi network" section of the web UI changes the network later, and that
choice survives a reboot and takes priority over the build time values.

with no network configured, or if the configured one cannot be joined at boot,
the board hosts a WiFi network called `nanodrip-setup`. join it and open
<http://192.168.71.1/>. a dropped network is only retried while the device is
running; after a reboot during an outage it stays on the setup network until
the next reboot or until a network is saved.

## pairing

Stelo and G7 sensors with a four digit code need certificates, which are not
distributed with nanodrip. this one-time step reads them from xDrip's public
setup QR code and stores them on the device:

    HOST=<device address> make import-keys

then open the web UI, expand "people and sensors" and enter the code printed on
the sensor applicator under the person who wears it.

remove the Dexcom app (or any other collector) from the sensor first.

## people

one board reads several people's sensors. "people and sensors" adds people and
renames them, and each person has their own sensors, tags and target range. a
board starts with one person, called "me", who keeps any history from before
there were people. names are up to 24 bytes and cannot use `/`, `+` or `#`.

each person keeps up to two sensors paired: the one worn and the next one while
it warms up. pairing a third forgets the oldest. a sensor's history stays with
the person who paired it; forgetting a paired sensor asks whether to keep or
delete its history on the device. a new
sensor is tried with each code that is waiting for one, so two people can pair at
the same time.

the page shows one person at a time, with a button per person and their latest
value at the top. the choice is remembered per browser.

"everyone", the first of those buttons, draws the first three people on one
chart, each in their own color and named at the end of their line, with a
shaded band from 70 to 180 mg/dL so the lines compare. hovering shows each
person's reading at that moment, and any drag zooms. under it a table compares
the window side by side: mean, GMI, lowest and highest, time from 70 to 180, in
their own range, below 70 and 54 and above 180, standard deviation, CV, GRI, and
readings counted and left out. each person's own unreliable stretches and first
days are left out as in their own view. tags, forecasts, "today", trend and
targets stay in each person's own view. when a sensor reports
`expired`, `ended`, `stopped` or `failed`, its person button is highlighted and the page
shows a banner to pair a replacement, softening once a new code is waiting.

## MQTT

set the broker under "mqtt broker" in the web UI, as `host:port` with an optional
login, or at build time with `NANODRIP_MQTT`. MQTT stays off until one is set.

published at QoS 1 as JSON in chronological order. backfilled readings are
published on the same `glucose` topics as realtime readings; only the newest
reading for a sensor or person is retained so older recovered readings never
overwrite the broker's last value. the last confirmed reading per sensor is
saved in NVS, so readings collected during a broker outage still go out after a
reboot.

| topic | retained | content |
| --- | --- | --- |
| `nanodrip/<device>/<sensor>/glucose` | latest only | each live or backfilled reading |
| `nanodrip/<device>/person/<name>/glucose` | latest only | each live or backfilled reading, by who wears the sensor |

`<sensor>` changes with each new sensor, so follow a person's topic instead, or
subscribe to `nanodrip/<device>/+/glucose`. the last value of a finished sensor
stays retained on the broker until it is cleared, and so does a person's after a
rename.

    {"sensor":"db5e369f16c2","clock":863970,"time":1799999970,"glucose":143,"state":6,"trend":1.1}

`sensor` is the BLE address of the sensor. `glucose` is null unless the sensor
reports a trustworthy value, for example during warmup. `clock` is seconds since
sensor start, `time` is Unix seconds (null until the wall clock is known), `trend`
is mg/dL per minute.

## Nightscout upload

phone collectors that speak the Nightscout v1 upload API (such as xDrip4iOS)
can push readings directly to nanodrip instead of pairing the sensor with the
ESP32. set a unique API secret for each person under "people and sensors" (or
`NANODRIP_NIGHTSCOUT_SECRET` for the first person at build time), then point the
app's Nightscout URL at nanodrip with that person's secret. the `api-secret`
SHA-1 header routes incoming readings to that person's history and MQTT feed,
computing a continuous 15 minute OLS trend from recent readings (falling back
to Nightscout's direction arrow when fewer than two readings exist in the
window). iOS apps typically require HTTPS for Nightscout URLs, so put an HTTPS
reverse proxy in front of nanodrip when uploading from an iPhone.

## Linux server (`nanodrip-server`)

nanodrip can also run natively on Linux without BLE or an ESP32, using
Nightscout uploads for ingestion while keeping the full web UI, file-backed
history and tags, compression-low auto-exclusion, and direct VictoriaMetrics /
VictoriaLogs export:

    make
    target/release/nanodrip-server set-secret --data-dir ./data --person 0 --secret <secret>
    target/release/nanodrip-server serve \
      --data-dir ./data \
      --device scout \
      --site home \
      --tz America/Los_Angeles \
      --ui-listen 0.0.0.0:8160 \
      --nightscout-listen 0.0.0.0:8162 \
      --vm-import-url http://127.0.0.1:8428/api/v1/import/prometheus \
      --vm-delete-url http://127.0.0.1:8428/api/v1/admin/tsdb/delete_series

subcommands:

- `serve`: runs the HTTP listeners (`--ui-listen` for full UI + `/api/*`,
  `--nightscout-listen` for write-only `/api/v1/*` only), persists state in
  `--data-dir` (`log.bin`, `tags.bin`, `people.tsv`, `mqtt.tsv`, `mqtt.cursor`,
  `vm.cursor`, `dismissed.tsv`), auto-tags nighttime compression lows using
  `--tz` / `TZ`, and pushes clean readings (`nanodrip_person_glucose` and
  `nanodrip_person_trend`) to VictoriaMetrics with retroactive resync when
  `unreliable` stretches change. all flags also accept `NANODRIP_*` env vars.
- `import --data-dir <dir> [--status <file>] [--readings <file>]... [--tags <file>]`:
  imports exported `/api/status`, `/api/readings`, and `/api/tags` JSON files
  while preserving real BLE sensor IDs, clocks, and trends.
- `resync-vm --data-dir <dir> --site <site> --vm-import-url <url> --vm-delete-url <url> [--person <id|name>]`:
  deletes and re-imports each person's clean VictoriaMetrics series in 5000-line
  chunks.
- `set-secret --data-dir <dir> --person <id|name> --secret <secret>`:
  sets or clears a person's Nightscout API secret from the command line.

## web UI

| path | content |
| --- | --- |
| `/` | latest value, chart, statistics, targets, readings table, settings |
| `/api/status` | device state, people and known sensors, without any secrets |
| `/api/summary?hours=N` | mean, and seconds above, below and within the target range |
| `/api/summary?since=T&until=T` | the same between two Unix times |
| `/api/summary?from=C&to=C` | the same between two clock values of the latest sensor |
| `/api/readings?limit=N` | history, oldest first |
| `/api/tags` | tags, oldest first, with `kind`, `end` and `value` |
| `POST /api/tag` | add `time` and `name`, with `kind`, `end` and `value` as the kind needs; change one with `old` and `old_end` as well |
| `POST /api/tag/remove` | remove the tag with that `time`, `name`, `kind`, `end` and `value` |
| `POST /api/person` | add `name`, or rename with `id` as well |
| `POST /api/pair` | pair `code` for `person` |
| `POST /api/forget` | forget the pairing `pairing`, or all of `person`'s; `history=delete` drops their readings |
| `POST /api/assign` | give the history of `sensor` to `person` |
| `POST /api/target` | set `low` and `high` for `person` |
| `POST /api/nightscout` | set or clear the Nightscout API `secret` for `person` |
| `GET /api/v1/status[.json]` | Nightscout status probe |
| `GET /api/v1/experiments/test` | Nightscout `api-secret` check |
| `GET`/`POST /api/v1/treatments[.json]` | Nightscout treatments sync ack (`[]`) with a valid `api-secret` |
| `POST /api/v1/entries[.json]` | upload Nightscout `sgv` entries (routed to the person matching `api-secret`; write-only, `GET` returns 404) |
| `POST /api/v1/devicestatus[.json]` | accept uploader status pings with a valid `api-secret` |

`/api/summary` and `/api/readings` take `sensor=<id>` to show one sensor, or
`person=<id>` to show one person's sensors, and `/api/summary` then uses that
person's range. `/api/tags` takes `person=<id>` too. POST routes need an
`x-nanodrip` header, `time` is in Unix seconds, and `person` is the first person
when left out. at most two `/api/readings` downloads run at once; another gets a
503 and can try again.

click or tap the chart to tag that moment, or press "+" to choose a date and time,
which starts at now. tags you have used are suggested, most used first, and typing
filters them. a tag shows as a dot on the line, named when there is room, and
hovering near one shows it beside the reading. clicking the dot renames or removes
it. the readings table follows the chart's window, newest first, 300 rows at a time
with "show more" for the rest, and gives every tag its own row, of any kind, with
"change" to open it in the "+" box and "remove", which asks first. names are lowercase, up to 32 bytes, and times are whole minutes.
tags belong to the person shown when they were added. they live on the device, so
every browser sees the same ones, and they survive reboots, flashing and changing
sensors.

the "+" box has a tab for each kind of tag:

| kind | what it holds |
| --- | --- |
| note | a name, like a meal or a walk, and an end when it lasted a while |
| meter | a fingerstick value, from 20 to 600 mg/dL, and an optional note; the box says how far off the sensor was, and the chart draws it as a diamond joined to the sensor's reading |
| unreliable | a stretch the sensor got wrong, with a reason such as heat, compression or pressure |

readings in a stretch marked unreliable, and readings from each sensor's first 24
hours, are left out of the statistics, targets, "today", the trend and the 30
minute forecast. the chart still draws them as faint dots, joins the readings on
either side with a dotted line, as it does across missing readings, and says how
many are left out. two switches under "people and sensors" count them again; both start on, and
each browser remembers its own choice. dragging across the chart with a mouse
marks a stretch, and pressing a hatched stretch changes or removes it.

at night, a drop of 25 mg/dL or more within half an hour, falling 2 mg/dL a minute
or faster, that jumps back up as fast within two hours, gets back at least half of
the drop and stays there for 10 minutes, with no meal or treatment note around it, is how lying on a
sensor looks. slow falls, and lows that stay down or creep back, are more likely
real and are not offered, unless the sensor reported "sensor error" during the
dip, which allows a slower or shallower fall (18 mg/dL) and recovery across the error. the page offers the newest such dip under the chart,
outlined on it, to mark as an unreliable stretch that covers only the readings
that fell, or to turn down; a turned down dip is not offered again in that browser.

the statistics follow the selected window, which is one of the range buttons,
including "max" for everything held, or a span picked on the chart: ctrl+drag with
a mouse or trackpad, or drag on a touch screen. with a mouse or trackpad over the
chart, shift+scroll moves through history and ctrl+scroll zooms around the pointer.
the mean
counts each reading until the next one, up to 15 minutes, so time with no data is
left out.

"today" shows the day so far against your range, beside the same time on earlier
days. a second chart draws today over the middle half of your last full days, and
says where the day ends if the rest goes like one of them: a typical day, not a
forecast. a day counts as full with 70% of its readings.

with a reading from the last 15 minutes, the next 30 minutes and no further are
shown under the value, on the main chart and in "today", as a likely window. with
a day of history and the last 2 hours unbroken, its middle comes from a model
learned from your own history on how the 2 hours before a moment played out over
the next 30 minutes, and the window holds 8 in 10 of its past misses. otherwise
it follows the last half hour's slope, corrected by where 8 in 10 readings
landed when glucose was moving at the same speed. the text under the
value and the bar on the chart give the highest point of those 30 minutes, or the
lowest while falling, with its likely range and when it tends to come; moments
after a meal tag are measured apart from others. while rising 1
mg/dL per minute or faster within 2 hours of a tag, the page suggests a short walk.
any note counts as a meal except non-meal activities such as walk, nursing, shower, bath, sauna or train.

the browser keeps readings between visits, so after the first visit the page
opens at once and fetches only what is new. a first visit shows the last two days
while the rest of the history loads.

"trend" scores the 24 hours before each moment in the window, as the glycemia risk
index (GRI) or time in range, remembered per person, per browser. when the window ends now, it
looks 12 hours ahead by replaying each of your last 3 days, and shades the middle
half. GRI uses fixed limits, its zones come from insulin-treated adults with
diabetes, and it is not defined for pregnancy.

"targets" compares the window with published figures for a chosen group: no
diabetes, type 1 or 2, older or high risk, and pregnancy. each figure links to a
summary of its source. "met" and "not met" are used only for published consensus
targets; normative ranges, trial suggestions and inferred bounds say how the
reading compares instead. the group is remembered per person, per browser. "my
own range" uses the person's range set under "target range", which defaults to
63 to 140 mg/dL. none of this is medical advice.

history is kept per sensor and saved to flash after every session, so it
survives reboots, normal flashing and pairing a new sensor. the log holds about
12 years of readings on 16 MB of flash, then overwrites the oldest; on a board
with no PSRAM, memory limits it to about 70 days. erasing the whole flash clears
it. missing readings are recovered automatically from the sensor, a day at a
time, going back as far as it will answer. Dexcom documents 24 hours, but a Stelo
has returned more than twice that.

a paired board that gets no reading from any sensor for 30 minutes restarts
itself, as a reboot has found a sensor that scanning had stopped seeing. while
every sensor is out of range, expect a short restart every 30 minutes; nothing is
lost.

to keep a copy, save `/api/readings`. `tools/restore_history.py` turns that file
into an image for the `log` partition at `0x400000`.

## security

MQTT and HTTP are unencrypted and the web UI has no login, so anyone on the
network can read glucose data and change the pairing. keep it on a network you
trust. WiFi credentials, the pairing key and the certificates sit unencrypted
in flash.

## releases

bump the manifest versions before tagging (file-only, no git mutations; defaults
to a minor bump, or pass `LEVEL=patch|minor|major` or `VERSION=X.Y.Z`):

    make bump

pushing a `vX.Y.Z` tag matching `Cargo.toml` and `firmware/Cargo.toml` builds
and publishes ESP32-S3 firmware images
(`nanodrip-firmware-<tag>-esp32s3-merged.bin` for a fresh flash at `0x0`, and
`nanodrip-firmware-<tag>-esp32s3-app.bin` for an in-place upgrade at `0x20000`
that keeps NVS, `log` and `tags`), static Linux musl `nanodrip-server` archives
(`x86_64` and `aarch64`), and `SHA256SUMS`. the same targets run locally:

    make release-firmware TAG=v0.1.0
    make release-server TAG=v0.1.0 SERVER_TARGET=x86_64-unknown-linux-musl
    make release-checksums

## development

    make test-e2e    # Python tests against an emulated sensor and broker
    make precommit   # formatting, lints, and release workflow checks
    make clean-build # remove build outputs and test caches
    make clean-intermediates # remove cargo output but the release binaries and firmware
    make clean-deps  # remove the esp-idf checkout (slow to fetch again) and the venv
    make clean       # both

## license

GPL-3.0-only. the sensor protocol is derived from
[xDrip+](https://github.com/NightscoutFoundation/xDrip) (GPL-3.0), with G5/G6
background from
[Dexcom-ESP32-Reader](https://github.com/TheEpicBigBoss/Dexcom-ESP32-Reader)
(Apache-2.0).
