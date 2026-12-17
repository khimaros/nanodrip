# design

## layout

| path | role | runs on |
| --- | --- | --- |
| `crates/nanodrip-core` | sensor protocol, sans-io, `no_std` + alloc | host, ESP32 |
| `crates/nanodrip-app` | history, MQTT, HTTP, settings, on `std::net` | host, ESP32 |
| `crates/nanodrip-sim` | stdin/stdout harness around core and app | host |
| `firmware` | BLE, WiFi, NVS, on ESP-IDF | ESP32 |
| `tests/e2e` | emulated sensor and broker in Python | host |

everything but `firmware` is exercised by the end-to-end tests. keeping the
firmware down to glue is what makes that coverage meaningful: new logic
belongs in core or app.

the emulator in `tests/e2e/sensor.py` is written independently, including its
own P-256 arithmetic, so a misreading of the protocol in one implementation
shows up as a disagreement.

the page's forecasting is tested the same way: `tests/e2e/page.mjs` runs the
script of the page the simulator serves in Node, with every browser object
stubbed, and `test_forecast.py` checks it against a ridge fit written in Python.

## session flow

`Session` consumes notifications and returns `Action`s. the order follows xDrip
`libkeks`:

1. J-PAKE: `0a 00`, then three rounds of 160 byte packets on the extra
   characteristic (x, y of the public point, x, y of the proof point, proof
   scalar). our packet goes first and its `0a nn` command after.
2. challenge: `02` + token + slot, `03` + proof + challenge, `04` + response,
   `05` status. the shared key is the first 16 bytes of SHA-256 over the x
   coordinate, used with AES over the doubled input.
3. four digit codes only: certificate exchange (`0b`, `0c`, `0d`), signing the
   sensor challenge with ECDSA over P-256.
4. `06 19`, the sensor echoes it, the BLE link bonds.
5. `4e` on control returns a reading. `59` requests backfill when the gap since
   the last reading exceeds 420 s.

reconnections skip straight to step 2 with the saved key, and the firmware
encrypts the link before using control because Android does that implicitly.

## decisions

- a glucose value is only reported when the sensor state is ok or needs
  calibration and the value is above 13, which are error codes. everything else
  is published with null glucose, so consumers see the state without a number.
- the sensor proof is verified after a fresh exchange but not on reconnect,
  matching xDrip. a wrong saved key is caught by the status message and cleared.
- the key is saved only after the sensor reports authenticated, so a wrong code
  never persists.
- history is per sensor, keyed by BLE address, the only identity that is stable
  and unique; the advertised name is kept for display. each sensor has its own
  clock, so readings share a timeline through wall clock time. pairing leaves
  history alone and forgetting keeps it unless asked to delete it, while
  pairing a sensor again continues it.
- all history stays in memory: three bytes per reading, in runs on the sensor's
  five minute grid. a reading off the grid starts a new run, so no clock is ever
  rounded. state values go through a table, as xDrip names values up to `0xC3`.
  runs are capped at a week to avoid large contiguous allocations.
- the `log` partition is a ring of 4 KB sectors. each sector belongs to one
  sensor and starts with a 40 byte header naming it, followed by 9 byte records,
  so a raw copy is readable alone and sensors taking turns each keep an open
  sector instead of wasting one per switch. appending never rewrites, which
  evens out wear, and a damaged record loses only itself. NVS is not used here
  because its RAM use grows with partition size. a normal flash leaves `log`
  alone. the `nvs` partition must never move, because it holds the pairing.
- at boot the log is read back into memory, so only saving and explicit
  history deletion touch the log partition.
  the store's capacity is what PSRAM holds, capped at what the log holds.
- people own sensors, not readings: history stays per sensor and a person's
  history is that of the sensors they own, so nothing in the log changed. a
  sensor is owned by whoever paired it, and one nobody owns belongs to the first
  person, which is how history from before people came to be theirs. people,
  their ranges, pairings and owners are one NVS value, a line per fact, so they
  change together. the codes, keys and sensor addresses that one pairing used to
  keep in their own values are read until people are first saved.
- a pairing is a code and, once a sensor accepts it, that sensor and its key. a
  person keeps two, for the sensor worn and the next one warming up, and pairing
  a third forgets the oldest, so changing sensors needs no clean up. a sensor
  advertising nearby is tried with its own pairing, or with a code still waiting
  for a sensor. a code that fails on a sensor is not tried there again for 15
  minutes, as it is likely someone else's new sensor.
- the radio serves whichever paired sensor it hears first, then leaves that one
  alone for a minute, which is when it stops advertising, and goes on scanning
  for the others. once every pairing has a sensor and all of them rest, it waits
  instead, as scanning slows WiFi down.
- tags are names on moments in wall clock time, not on readings or sensors, so
  they outlast both. each belongs to a person, kept in the byte after the
  longest name, which was zero before, so older tags are the first person's. the `tags` partition is a ring of its own, holding adds and
  removals that are replayed at boot, with room for about 21,000 changes. unlike
  readings, a tag has no other copy, so it is written to flash by the web thread
  before the request succeeds rather than after the next session. suggestions are
  worked out in the browser from the tags themselves. times are whole minutes, so
  tags in one minute are at the same time and share a table row.
- a tag has a kind: a note, a stretch marked unreliable, or a meter reading with
  its mg/dL, and any tag may have an end. each sector header names its record
  layout: version 1 records are 40 bytes and read as notes without an end, and
  new changes go to version 2 sectors of 48 bytes, laid out as op, name size,
  start, end (zero for none), name, person, kind and a 16 bit value. so the
  first change after the upgrade starts a new sector rather than mixing layouts.
  a tag is found by every field, so changing a stretch's start or a meter value
  removes the tag and adds another, and changing a name or an end adds the new
  one before removing the old, so a restart between them cannot lose it. the
  kinds are fixed because the page acts on them: an unreliable stretch must
  have an end and leaves its readings out, and only notes count as meals. free
  text such as "blood=106" would need parsing and could not be checked.
- what is left out is decided in the browser, per browser, so a choice never
  changes the device's history or MQTT. a reading is left out when it falls in a
  stretch marked unreliable, or when its sensor's own clock is under a day, as
  two of the three sensors on record jumped 20 to 30 mg/dL every 5 minutes on
  their first day, and the third did not. `/api/summary` counts everything.
- compression lows are offered, never marked by themselves: on those 17 days,
  15 night drops of 25 to 67 mg/dL came back within 10 to 45 minutes with no tag
  around them, and sensor error readings sat beside several, but a real low
  treated without a tag looks the same. the first rule, any drop of 25 within
  half an hour that one reading later came back near its start, offered 11 on
  2026-11-16 and 3 were real lows: a slow fall at 1.4 mg/dL per minute, and lows
  that stayed down or crept back over two hours. so a drop must now fall and
  come back at 2 mg/dL per minute or faster (a return across missing readings
  counts), get back half of the drop and stay there for 10 minutes, and its
  start is measured over the 15 minutes before the fall, even before 22:00. on
  that history it offers 9, all fast falls with fast returns.
- state 18, "sensor errors" in xDrip+, carries no value and comes and goes:
  13 of the first 15 runs across 37 sensor-days sat at the bottom or recovery
  of compression lows, snapping back 20 to 44 mg/dL. so a sensor error inside
  a dip lets its fall be slower (down to 1 mg/dL per minute) and shallower
  (18 mg/dL, measured against either pre-dip or recovery), and a recovery across
  sensor errors counts without dividing by the outage. non-meal notes (such as
  walk, nursing, shower or train) do not hide a compression low or count as
  meals, and already-marked readings are skipped so an earlier stretch cannot
  swallow an unmarked continuation. single-reading suggestions add one minute to
  their end so the API's `end > time` check accepts them. the failed states end
  a sensor as expiry does, as xDrip+ counts them.
- the chart draws left out readings as dots and bridges each break, whether
  from left out or missing readings, with a dotted line from one counted
  reading to the next, so the line reads as the level the page counts.
- `tools/restore_history.py` turns a saved `/api/readings` into a log image. it is
  written from this description, independently of the Rust code.
- backfill resumes from the oldest gap within the last 24 hours, not from the
  newest reading, so an interrupted backfill is retried by itself.
- once that is done, the session walks back from the oldest reading, one day per
  `59` request, until a day comes back empty or history is full. Dexcom documents
  24 hours, but a real Stelo returned all of its first 52 hours, so the sensor's
  answer sets the limit. the result is kept in memory only: a reboot costs one
  empty request.
- `/api/readings` is streamed a page at a time: long history as JSON does not fit
  in memory, and building it in one piece crashed the device.
- the server keeps a fixed pool of 4 worker threads and at most 2 history
  downloads; more downloads get a 503, and connections past the pool size are
  dropped. reusing workers avoids spawning a thread per request, which leaked
  160 bytes of internal RAM per thread on ESP-IDF because its pthread TLS
  cleanup discards Rust's thread handle before `std`'s deferred destructor can
  free it. a slow or sleeping client holds a download for as long as each write
  makes progress, and 4 of them used to lock everyone out. the page fetches the
  whole history once, then only the newest readings plus the last one it holds,
  and falls back to the whole history when that one does not line up (a
  backfill). refreshes never overlap, so a slow link cannot pile up downloads.
- readings never change once stored, so the browser keeps them in IndexedDB and a
  visit fetches only what is new. the cache is trusted only while the device's
  count and newest reading match it; a backfill, a wiped or restored log, or
  another device at the same address fetches the whole history again. tags are
  not cached: they are small, and renaming or adding them later must show at once.
  a first visit asks for two days, draws them, then fetches the rest. while the
  board scans for the sensor, WiFi gets little of the shared radio: about 20
  KB/s instead of 200, and the whole history takes over 10 s.
- each read and write has a timeout, but a client trickling bytes would beat
  those, so a request has 5 s in all and a download 5 minutes.
- the watchdog restarts the board when the radio loop stops for 10 minutes, or
  when a paired board has had no reading for 30. the second covers scans that
  stopped seeing a sensor a reboot found at once; a sensor that is really away
  costs a reboot every 30 minutes, which loses nothing. scans do not filter
  duplicates, so a stale controller list cannot hide the sensor.
- MQTT uses a short connection per flush at QoS 1. live and backfilled readings
  both go to the sensor's `glucose` topic and the owner's `person/<name>/glucose`
  topic, sorted oldest to newest at flush time and without a `backfill` field so
  recovered readings look the same as realtime data. only the newest stored
  reading for a sensor or person is published with `retain` set, so older
  backfilled readings never overwrite the broker's retained latest value. the
  last confirmed sensor clock per sensor is saved in NVS (`mqtt_cursor`), so
  unsent readings survive a broker outage across reboots (up to three days in
  memory); sensors with history from before MQTT was enabled are not replayed.
  topics carry the sensor so two sensors cannot overwrite each other's retained
  value, at the cost of a new topic per sensor, and the payload names the sensor
  too. the owner's topic outlives sensors but not a rename.
- the page shows one person at a time and fetches only their readings and tags,
  caching each person's readings apart. "everyone" holds the first three
  people's readings and tags side by side, drawn from the same caches and
  brought up to date one person at a time, so the device still answers one
  request at a time. it stops at three because a fourth hue does not stay
  apart for colorblind readers in both themes. it compares on a fixed 70 to
  180 mg/dL, since each person's own range would give bands that do not line up.
- the page keeps all readings in the browser and works out its statistics there,
  fetching again only when the count in `/api/status` changes, with one request
  at a time. tags work the same way through `tag_revision`. range changes need no request. each person's target group and trend score live in
  the browser's `localStorage`, and the published figures live in the page. the page itself is gzipped at build time and served with an ETag and `cache-control: no-cache`, so browsers transfer ~41 KB on first visit and get `304 Not Modified` on reloads until a new build is flashed.
- what lies ahead is never fitted as a line beyond 30 minutes: glucose follows
  meals, not trends. the rest of the day and the next 12 hours of a score are
  built from the user's own earlier days and shown as a spread. the score looks
  back only 3 days, because a week that is improving makes older days misleading,
  and only 12 hours ahead, past which the window is mostly a replayed day.
- the next 30 minutes start at the newest reading with the last half hour's
  slope, and the window around it is measured, not assumed: for each of five
  speeds and each 10 minutes ahead, the page replays that line over the history
  it holds and keeps the 10th, 50th and 90th percentile of what followed. a fixed
  cone was wrong both ways: while moving 1 mg/dL per minute the line missed by 44
  mg/dL at 30 minutes, and falls that level off pushed a symmetric cone to 0.
- with at least a day of past moments and the last 2 hours unbroken, the window's
  middle comes from a ridge regression instead: T1DMAI's AR baseline, one direct
  fit per step on the change from the newest reading, from the reading and how
  far each of the 23 before it sat from it, standardized, with alpha 1 and an
  unpenalized intercept. the window is the 10th to 90th percentile of its misses
  on the history it learned from. trained on the first 11 of 17 days of real
  readings and scored on the last 5, its RMSE at 10, 20 and 30 minutes was 6.7,
  8.7 and 10.3 mg/dL, against 7.0, 9.9 and 12.1 for the corrected line and 6.7,
  9.2 and 11.2 for the last reading carried forward, and both windows held the
  truth 85 to 90% of the time. it runs in the page, refitted when a reading
  arrives, in about 40 ms on a desktop for 17 days. the turn below stays on the
  line, as low-error models smooth falls and T1DMAI found they miss most lows.
  the reading at 30 minutes is not the one that matters on a rise, so the page
  also gives the highest point within the 30 minutes (the lowest while falling),
  measured the same way but grouped by the sensor's own rate, which leads the
  fitted slope, and by whether a meal was tagged in the 2 hours before: fast rises
  after a meal peaked 13 mg/dL above the current value in the middle, up to 40,
  while fast rises without one were short bumps. a group with fewer than 20 past
  moments falls back to speed alone.
  nothing warns on the line crossing a target, as on this history that came true
  for 1 in 4 highs and 1 in 15 lows. the walk nudge instead uses a meal tag and
  the sensor's rate, which caught 8 of 10 highs after meals.
- the page never loads anything from outside, so it works offline. source links
  are the only external addresses, and open only when followed. the logo and tab
  icon are copied into it from `assets/`, a test keeps them equal, and the icon is
  a bolder drawing because the logo's small drips blur at 16 px.
- a watchdog restarts the board if the radio loop stops for 10 minutes, because
  some BLE calls can wait forever. readings are saved after each session.
- the BLE loop applies settings changes between connections, so the web server
  never touches radio state. a key a session saves goes into the settings, and
  reaches NVS with the next change check. bonds of sensors no pairing holds are
  dropped, so pairing one again starts clean.
- POST routes need an `x-nanodrip` header, which cross-origin pages cannot send
  without a preflight. this stops CSRF, it is not authentication.
- Nightscout v1 upload endpoints (`/api/v1/status[.json]`,
  `/api/v1/experiments/test`, `GET`/`POST /api/v1/treatments[.json]`,
  `POST /api/v1/entries[.json]`, and `POST /api/v1/devicestatus[.json]`) let
  phone collectors such as xDrip4iOS push readings directly to nanodrip.
  `GET /api/v1/entries[.json]` stays disabled (`404`) so the upload surface is
  write-only. each person may set their own API secret, stored only as its
  SHA-1 hex digest in the `people` NVS blob (or `people.tsv`) so the
  `api-secret` header uniquely identifies the owner. uploaded readings are
  sorted chronologically, given a trailing 15 minute OLS slope in mg/dL per
  minute (rounded to 0.1, clamped to +/-5.0, falling back to Nightscout
  direction arrows when fewer than two readings exist in the window), and
  stored under a synthetic per-person sensor ID (`NS000000<person>`) with a
  fixed base epoch (`1_600_000_000`) so older backfilled timestamps never
  underflow the `u32` sensor clock.
- `crates/nanodrip-analytics` holds the shared pure-Rust glucose analytics
  (15 minute OLS slope, nighttime compression-low detection, 30 minute ridge and
  line-outcome forecasts, and GRI). `crates/nanodrip-wasm` compiles it to
  `wasm32-unknown-unknown` and `crates/nanodrip-app/build.rs` embeds it into
  the gzipped single-page UI so browser and server compute identical heuristics
  from one implementation.
- `crates/nanodrip-server` runs `nanodrip-app` natively on Linux without BLE,
  using file-backed flash rings (`log.bin`, `tags.bin`) and atomic text files
  (`people.tsv`, `mqtt.tsv`, `mqtt.cursor`, `vm.cursor`, `dismissed.tsv`) in
  `--data-dir`. it supports separate UI and write-only Nightscout listeners
  (`--ui-listen`, `--nightscout-listen`), sets `ble: false` in `/api/status`
  so the UI hides hardware-only forms, runs DST-accurate compression-low
  auto-tagging via `TZ` / `localtime_r`, and pushes clean readings (excluding
  first-day BLE readings, `unreliable` stretches, and unusable states) directly
  to VictoriaMetrics and optionally VictoriaLogs, retroactively resyncing a
  person's series whenever an `unreliable` stretch is added or removed.
- certificates are not distributed with nanodrip. `tools/import_keys.py` reads
  them from xDrip's public setup QR code and sends them to the device.
- ESP-IDF with NimBLE rather than a bare metal stack: WiFi, BLE bonding and
  flash storage all have to work at once on hardware we can only test by hand.

## unverified against a real sensor

a real Stelo (`DX01` name prefix) has completed J-PAKE, the challenge, the
certificate exchange, bonding and a glucose read on an ESP32-S3. it taught us
two things the emulator now reproduces or the code now follows:

- extra and backfill are subscribed as notifications and auth and control as
  indications, whatever else a characteristic offers.
- the sensor begins its certificate on extra before its `0b` reply on auth.

these still rest on reading xDrip rather than on observation:

- glucose values against a reference such as the Stelo app.

also observed: backfill records arrive one per notification, ahead of the `59`
reply on control, and a saved key is accepted on reconnect but the sensor still
reports the link as unbonded, so certificates and bonding repeat each session.

## known limits

- people can be added and renamed but not removed, as their tags and sensors
  would need somewhere to go.
- the device has one error for all sensors, so one person's sensor being away
  can hide another's problem until the next session.
- two sensors read at the same moment, or one sensor out of reach while another
  is served, are untested on hardware: all of this runs against the emulator.
- if the ring is ever full, a walk back into older history writes last and so
  overwrites the newest saved readings before the oldest.
- a full `tags` ring overwrites the oldest changes, and until a reboot those tags
  are still shown. removing a name's last tag also drops it from suggestions.
- gaps the sensor has no data for are requested again every session until they
  leave the 24 hour window, because nothing records that a backfill finished.
- a failed WiFi join at boot stays on the setup network until reboot, by design
  simple: there is one radio, and retrying would interrupt the setup network.
