# es60w — Epson ES-60W scanning on Linux (USB + Wi-Fi)

A desktop application and command-line tool that talk to the Epson ES-60W directly over
USB or Wi-Fi, using the scanner's ESC/I-2 protocol (see [PROTOCOL.md](PROTOCOL.md)).

Generic Linux scanning doesn't handle this well: **documents of any size**. Receipts, cards,
strips and long paper up to 72" are scanned full-width until the paper ends, then
cropped to the document automatically.

## Install

Download a package from the GitHub releases (built by the release workflow):

| Package | |
|---|---|
| `es60w_<version>_amd64.deb` | Debian/Ubuntu: `sudo apt install ./es60w_*.deb` (includes the udev rule and menu entry) |
| `ES-60W_Scanner-<version>-x86_64.AppImage` | any distribution: `chmod +x` and run; `./ES-60W_Scanner-*.AppImage --cli scan …` runs the CLI |
| `es60w-<version>-x86_64-linux.tar.gz` | plain binaries plus the `.desktop` file, icons and udev rule |

Or build from source (Rust ≥ 1.95, <https://rustup.rs>):

```sh
cargo build --release                       # target/release/es60w and target/release/es60w-gui
cargo install --path .                      # into ~/.cargo/bin
cargo build --release --no-default-features # command-line tool only, no GUI dependencies
```

No C libraries are needed at build time. The desktop app uses OpenGL (X11 or Wayland), and
file dialogs go through the XDG desktop portal.

## Desktop app

Start **ES-60W Scanner** from the application menu, or run `es60w-gui`.

1. Choose **USB** or **Wi-Fi**. For Wi-Fi, **Find** searches your network for the scanner.
2. Pick resolution, colour and paper size. **Auto** handles any size and crops to the document.
3. Press **Scan** and insert a document. With **Keep scanning sheets**, insert one sheet after another.
   With **Start with the scanner's button** (Wi-Fi), press **Listen for button**. Each press of the
   scanner's button scans the inserted document, until you press **Stop**.
4. Rotate or remove pages if needed, then **Save…** as one PDF, or as PNG/JPEG/TIFF.

Settings are remembered between runs.

## Command line

```sh
es60w list                          # Epson scanners on USB
es60w discover                      # find the scanner on your Wi-Fi network (TCP port 1865)
es60w info                          # what the scanner reports (USB)
es60w --net 192.168.1.69 info       # same over Wi-Fi

es60w scan -o receipt.pdf           # USB, 300 dpi colour, auto size + crop -> PDF
es60w --net 192.168.1.69 scan -o receipt.png
es60w scan -o letter.pdf -p a4 -m gray
es60w scan -o bills.pdf --batch     # keep feeding sheets; stops 60 s after the last one
es60w scan -o card.jpg -p card -r 600
es60w --net 192.168.1.69 scan -b   # wait for the scanner's button, then scan
es60w --net 192.168.1.69 scan -b --batch -o day.pdf   # one sheet per button press
es60w clean                         # cleaning cycle: insert the cleaning sheet when asked
```

The scan waits (up to `--wait` seconds, default 60) for a document to be inserted.

| Option | Default | |
|---|---|---|
| `-o, --output` | `scan.pdf` | `.pdf` (multi-page), `.png`, `.jpg`, `.tiff` (one file per page: `name-1.png` …) |
| `-r, --resolution` | 300 | 200, 300, 400, 600 dpi. Long documents (over 14") need ≤ 300 dpi |
| `-m, --mode` | color | `color`, `gray`, `bw` |
| `-p, --paper` | auto | `auto` (any size, cropped), `a4`, `a5`, `a6`, `letter`, `legal`, `card`, or `WxH` in mm, e.g. `80x300` |
| `--no-crop` | | keep the full 8.5"-wide image in auto mode |
| `--crop-threshold` | 40 | raise it if dark backing streaks are kept, lower it for grey or dark paper |
| `-n, --pages` / `--batch` | 1 | several sheets into one PDF |
| `-b, --button` | | start each sheet with the scanner's button (Wi-Fi only, see below) |
| `-v` / `-vv` / `-vvv` | | info / debug / full protocol trace |

### Connect the scanner to your Wi-Fi

With the scanner switched on and connected by USB:

```sh
es60w wifi scan                     # networks the scanner can see (2.4 GHz only)
es60w wifi join "My Network"        # asks for the password
es60w wifi status                   # the scanner's network settings
```

Then unplug the USB cable, which takes priority over Wi-Fi, set the scanner's Wi-Fi switch to on, and
run `es60w discover`. For a network without a password, add `--open`.

In the desktop app, the same is under **Set up Wi-Fi…**. This uses the protocol of Epson's setup program
(PROTOCOL.md, section 7). Alternatively, use WPS: see "Wi-Fi" in Epson's manual.

## Server with web page (paperless-ngx)

`es60w-server` runs unattended, e.g. as a container. It keeps looking for the scanner on the network,
connects when it is switched on, and collects a sheet per button press (or per inserted sheet). On its
web page you arrange the pages into PDFs (combine, split, reorder, rotate, delete) and upload them to
[paperless-ngx](https://docs.paperless-ngx.com). Optionally, untouched scans are uploaded by themselves.

```sh
podman run -p 8080:8080 -v scans:/data -e SCANNER_SUBNETS=192.168.1 \
  -e PAPERLESS_URL=https://paperless.example.org -e PAPERLESS_TOKEN=... \
  ghcr.io/einrobin/es60w-server:latest
```

| Variable | Default | |
|---|---|---|
| `SCANNER_CONNECTION` | `wifi` | or `usb`: scans then always start on inserting paper, and a container needs `/dev/bus/usb` |
| `SCANNER_SUBNETS` | this machine's /24 | prefixes to search, e.g. `192.168.1`; needed in containers |
| `SCANNER_HOST` | | fixed address instead of searching |
| `PAPERLESS_URL`, `PAPERLESS_TOKEN` | | without them, scans are only collected |
| `DATA_DIR` | `data` | scans and their arrangement |
| `DEFAULT_SETTINGS` | | JSON with the page's settings until they are changed there: `trigger`, `resolution`, `color`, `paper`, `auto_upload_minutes`, `keep_sent_days` (0 deletes scans once paperless has them) |
| `LISTEN` | `0.0.0.0:8080` | |

**The page has no login.** Only run it in a trusted network or behind a proxy with authentication.
While the server is connected no other computer can use the scanner; press **Pause** on the page to
release it. Build the image yourself with `podman build -t es60w-server .`, or without a container: `cargo build --release --no-default-features --features server`.

## Notes

* **USB permissions:** the `.deb` installs a udev rule. Otherwise, if `es60w list` finds the scanner
  but scanning fails with "permission denied", copy `packaging/60-es60w.rules` to
  `/etc/udev/rules.d/` and replug the scanner.
* **Wi-Fi:** the scanner must be on the same network. Only one computer can use it at a time.
* **Scanner button:** the ES-60W reports its button to a computer only over Wi-Fi. Over USB it sends
  nothing, even with Epson's push-scan channel open (see PROTOCOL.md). The USB cable can stay
  plugged in for charging while you use the button over Wi-Fi.
* **Vertical lines in scans** come from dust on the scanner glass. Run the cleaning cycle
  (`es60w clean`, or **Maintenance → Clean scanner** in the app) with the dry cleaning sheet
  that came with the scanner, or one from Epson's maintenance sheet kit (B12B819481). Repeat
  if lines remain. Epson advises against opening the case and against alcohol or solvents.
* If a scan is interrupted, the next run resets the scanner session automatically.
* Scanner user authentication is not supported.

## Development

```
src/transport.rs        USB (bulk) and network ("IS" packets on TCP 1865)
src/esci2.rs            ESC/I-2 framing, token codec, command sequencing
src/scanner.rs          INFO/CAPA, parameters, scan loop, page assembly, progress events
src/crop.rs             automatic document cropping
src/output.rs           PNG/JPEG/TIFF and a minimal multi-page PDF writer
src/main.rs             command-line tool
src/bin/es60w-gui.rs    desktop application (egui)
src/bin/es60w-server/   server with web page and paperless-ngx upload
packaging/              .desktop entry, icons, udev rule, AppImage script
.github/workflows/      CI (fmt, clippy, tests, packages) and tagged releases
```

To release, bump `version` in `Cargo.toml`, then tag and push: `git tag v0.1.0 && git push --tags`.
The release workflow builds the `.deb`, AppImage and tarball and attaches them to a GitHub release,
and publishes the server image as `ghcr.io/einrobin/es60w-server`.

Tested against an ES-60W (firmware "ADF 1.21") over USB and Wi-Fi.

## License

MIT, see [LICENSE](LICENSE).
