## install

### linux server (reap)

```sh
reap install -a 'nanodrip-server-*linux-musl*.tar.gz' github.com/khimaros/nanodrip
```

### esp32-s3 firmware

download the firmware `.bin` and `SHA256SUMS` from the assets below, verify checksums, and flash with `espflash`:

```sh
sha256sum -c SHA256SUMS --ignore-missing
# fresh flash at 0x0 (bootloader, partition table, and app):
espflash write-bin 0x0 nanodrip-firmware-<tag>-esp32s3-merged.bin
# in-place upgrade at 0x20000 (keeps NVS, log, and tags):
espflash write-bin 0x20000 nanodrip-firmware-<tag>-esp32s3-app.bin
```

### manual linux archive

```sh
sha256sum -c SHA256SUMS --ignore-missing
tar -xzf nanodrip-server-<tag>-<target>.tar.gz
```

## quick start

```sh
nanodrip-server --version
nanodrip-server set-secret --data-dir ./data --person 0 --secret <secret>
nanodrip-server serve --data-dir ./data --ui-listen 127.0.0.1:8160 --nightscout-listen 127.0.0.1:8162
```
