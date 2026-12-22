# nanodrip reference

detailed configuration, HTTP API, MQTT schema, Nightscout upload, and Linux
server reference.

## build-time configuration

build-time firmware defaults come from `nanodrip.env` (ignored by Git; start
from `nanodrip.env.example`) or from the environment. all variables are
optional:

| variable | meaning |
| --- | --- |
| `NANODRIP_WIFI_SSID`, `NANODRIP_WIFI_PASS` | network to join until one is set in the web UI |
| `NANODRIP_AP_PASS` | password of the setup network (default `nanodrip-setup`) |
| `NANODRIP_DEVICE` | name shown in the web UI and used in MQTT topics (default `esp32`) |
| `NANODRIP_MQTT` | broker as `host:port` |
| `NANODRIP_MQTT_USER`, `NANODRIP_MQTT_PASS` | broker login |
| `NANODRIP_NIGHTSCOUT_SECRET` | Nightscout API secret for the first person until changed in the web UI |

the "wifi network" section of the web UI changes the network later, survives a
reboot, and takes priority over build-time values. with no network configured,
or if the configured one cannot be joined at boot, the board hosts a WiFi
network called `nanodrip-setup`. join it and open the board's setup gateway
address in a browser. a dropped network is only retried while the device is
running; after a reboot during an outage it stays on the setup network until
the next reboot or until a network is saved.

## pairing and people

Stelo and G7 sensors with a four-digit code need pairing certificates, which
are not distributed with nanodrip. this one-time step reads them from xDrip's
public setup QR code and stores them on the device:

```sh
HOST=<device-host> make import-keys
```

then open the web UI, expand "people and sensors", and enter the code printed
on the sensor applicator under the person who wears it. remove the Dexcom app
(or any other collector) from the sensor first.

one board reads several people's sensors. "people and sensors" adds and renames
people, and each person has their own sensors, tags, and target range. a board
starts with one person ("me"), who keeps any history from before there were
people. names are up to 24 bytes and cannot use `/`, `+`, or `#`.

each person keeps up to two sensors paired: the one worn and the next one while
it warms up. pairing a third forgets the oldest. a sensor's history stays with
the person who paired it; forgetting a paired sensor asks whether to keep or
delete its history on the device.

"everyone" draws the first three people on one chart with a shared 70 to 180
mg/dL band and side-by-side window comparison (mean, GMI, lowest/highest, time
in 70 to 180, time in own range, below 70 and 54, above 180, SD, CV, GRI, and
counts). when a sensor reports `expired`, `ended`, `stopped`, or `failed`, its
person button is highlighted and the page shows a replacement banner.

## MQTT

published at QoS 1 as JSON in chronological order. backfilled readings publish
on the same `glucose` topics as realtime readings; only the newest reading for
a sensor or person is retained so older recovered readings never overwrite the
broker's last value. the last confirmed reading per sensor is saved in NVS so
readings collected during a broker outage go out after a reboot.

| topic | retained | content |
| --- | --- | --- |
| `nanodrip/<device>/<sensor>/glucose` | latest only | each live or backfilled reading |
| `nanodrip/<device>/person/<name>/glucose` | latest only | each live or backfilled reading, by who wears the sensor |

example payload:

```json
{"sensor":"db5e369f16c2","clock":863970,"time":1799999970,"glucose":143,"state":6,"trend":1.1}
```

`sensor` is the BLE address of the sensor. `glucose` is null unless the sensor
reports a trustworthy value (for example during warmup). `clock` is seconds
since sensor start, `time` is Unix seconds (null until the wall clock is
known), and `trend` is mg/dL per minute.

## Nightscout upload and Linux server

phone collectors that speak the Nightscout v1 upload API (such as xDrip4iOS)
can push readings to nanodrip instead of pairing the sensor with the ESP32. the
`api-secret` SHA-1 header routes incoming readings to that person's history and
MQTT feed, computing a continuous 15-minute OLS trend from recent readings
(falling back to Nightscout's direction arrow when fewer than two readings
exist in the window). iOS apps require HTTPS for Nightscout URLs, so place an
HTTPS reverse proxy in front of nanodrip when uploading from an iPhone.

`nanodrip-server` runs natively on Linux without BLE or an ESP32:

```sh
nanodrip-server set-secret --data-dir ./data --person 0 --secret <secret>
nanodrip-server serve \
  --data-dir ./data \
  --device demo \
  --site home \
  --tz America/Los_Angeles \
  --ui-listen 127.0.0.1:8160 \
  --nightscout-listen 127.0.0.1:8162 \
  --vm-import-url http://127.0.0.1:8428/api/v1/import/prometheus \
  --vm-delete-url http://127.0.0.1:8428/api/v1/admin/tsdb/delete_series
```

subcommands:

- `serve`: runs `--ui-listen` (full UI + `/api/*`) and `--nightscout-listen`
  (write-only `/api/v1/*`), persists state in `--data-dir` (`log.bin`,
  `tags.bin`, `people.tsv`, `mqtt.tsv`, `mqtt.cursor`, `vm.cursor`,
  `dismissed.tsv`), auto-tags nighttime compression lows using `--tz` / `TZ`,
  and pushes clean `nanodrip_person_glucose` and `nanodrip_person_trend` series
  to VictoriaMetrics with retroactive resync when `unreliable` stretches
  change. all flags also accept `NANODRIP_*` env vars.
- `import --data-dir <dir> [--status <file>] [--readings <file>]... [--tags <file>]`:
  imports exported `/api/status`, `/api/readings`, and `/api/tags` JSON files
  while preserving sensor IDs, clocks, and trends.
- `resync-vm --data-dir <dir> --site <site> --vm-import-url <url> --vm-delete-url <url> [--person <id|name>]`:
  deletes and re-imports each person's clean VictoriaMetrics series in
  5000-line chunks.
- `set-secret --data-dir <dir> --person <id|name> --secret <secret>`: sets or
  clears a person's Nightscout API secret from the command line.

## HTTP API

| path | content |
| --- | --- |
| `/` | latest value, chart, statistics, targets, readings table, settings |
| `/api/status` | device state, people, and known sensors, without any secrets |
| `/api/summary?hours=N` | mean, and seconds above, below, and within target range |
| `/api/summary?since=T&until=T` | summary between two Unix times |
| `/api/summary?from=C&to=C` | summary between two clock values of the latest sensor |
| `/api/readings?limit=N` | history, oldest first |
| `/api/tags` | tags, oldest first, with `kind`, `end`, and `value` |
| `POST /api/tag` | add or change a tag (`time`, `name`, `kind`, `end`, `value`, `old`, `old_end`) |
| `POST /api/tag/remove` | remove a matching tag |
| `POST /api/person` | add `name`, or rename with `id` |
| `POST /api/pair` | pair `code` for `person` |
| `POST /api/forget` | forget pairing or person; `history=delete` drops readings |
| `POST /api/assign` | assign history of `sensor` to `person` |
| `POST /api/target` | set `low` and `high` for `person` |
| `POST /api/nightscout` | set or clear Nightscout API `secret` for `person` |
| `GET /api/v1/status[.json]` | Nightscout status probe |
| `GET /api/v1/experiments/test` | Nightscout `api-secret` check |
| `GET`/`POST /api/v1/treatments[.json]` | Nightscout treatments sync ack (`[]`) with valid `api-secret` |
| `POST /api/v1/entries[.json]` | upload Nightscout `sgv` entries (write-only; `GET` returns 404) |
| `POST /api/v1/devicestatus[.json]` | accept uploader status pings with valid `api-secret` |

`/api/summary` and `/api/readings` take `sensor=<id>` or `person=<id>`.
`/api/tags` takes `person=<id>`. POST routes under `/api/` require an
`x-nanodrip` header, `time` is in Unix seconds, and `person` defaults to the
first person. at most two `/api/readings` downloads run at once; additional
concurrent requests receive `503`.

## tags, forecasting, and history

- **tags**: three kinds -- `note` (meal or activity, optional end time),
  `meter` (fingerstick mg/dL, 20 to 600), and `unreliable` (bad sensor stretch
  excluded from stats, targets, "today", trend, and forecast). readings from a
  sensor's first 24 hours are excluded by default; both switches live under
  "people and sensors".
- **compression lows**: overnight drops of 25 mg/dL or more within 30 minutes
  (falling 2 mg/dL/min or faster) that rebound within 2 hours without nearby
  meal notes (or 18 mg/dL across a `sensor error` reading) are offered as
  unreliable stretches in the UI and auto-tagged in `nanodrip-server`.
- **30-minute forecast and "today"**: with a reading from the last 15 minutes,
  projects the next 30 minutes using a ridge model learned from your own
  history (or slope fallback) with an 80% empirical error window. "today"
  overlays the day so far against the interquartile band of recent full days.
- **trend and targets**: "trend" plots rolling 24-hour GRI or time-in-range.
  "targets" compares the selected window against published figures (no
  diabetes, type 1 or 2, older or high risk, pregnancy, or your own range).
- **flash log and recovery**: history saves to flash after every session and
  holds ~12 years on 16 MB flash (~70 days in RAM without PSRAM). missing
  readings recover automatically from sensor backfill. a paired board that gets
  no reading for 30 minutes reboots itself to recover BLE scanning. save
  `/api/readings` for backups; `tools/restore_history.py` builds a `log`
  partition image for `0x400000`.
