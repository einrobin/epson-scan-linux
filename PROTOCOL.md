# ES-60W protocol

The Epson ES-60W speaks **ESC/I-2**, a text-framed command protocol, over two transports:
USB bulk transfers and TCP. This document describes the protocol as implemented by
`es60w` and as observed on an ES-60W with firmware "ADF 1.21".

```
  ┌────────────── application ──────────────┐
  │  INFO / CAPA / STAT / PARA / TRDT / IMG │   ESC/I-2 commands
  ├─────────────────────────────────────────┤
  │  USB bulk  │  "IS" packets on TCP 1865  │   transport
  └─────────────────────────────────────────┘
```

## 1. Device facts

| | |
|---|---|
| USB ID | `04b8:016e`, vendor-specific interface 0, bulk OUT `0x01`, bulk IN `0x82` |
| Network | TCP port 1865 |
| Feeder | single-sheet feeder (`#ADF TYPE FEED`), documents aligned to the **left** edge |
| Width | max 8.5", min 2" |
| Length | max 14" normally, **72" (long paper) at ≤ 300 dpi**, min 2" |
| Resolutions | 200, 300, 400, 600 dpi (optical 600) |
| Image format | JPEG only |
| Colour modes | 24-bit colour, 8-bit grey, 1-bit, single-channel R/G/B drop-out |

The scanner does **not** report the width of the document it feeds. To scan receipts,
cards or any non-standard size, the host requests the full width at maximum length.
The feeder stops at the trailing edge of the paper and reports the real length. The host
then crops the left/right margins against the dark backing plate.

## 2. USB transport

ESC/I-2 bytes are written to the bulk OUT endpoint and read from bulk IN as-is.
Replies can be split across several transfers, or several messages can arrive in one
transfer, so the reader should buffer. If a previous session was interrupted, stale bytes
may still be waiting in the IN pipe. Drain it (short-timeout reads) before starting a new session.

## 3. Network transport: "IS" packets

Every message in both directions is wrapped in a 12-byte header:

```
offset  size  value
0       2     "IS"
2       2     packet type (big endian)
4       1     flags (from scanner; 0 from host)
5       1     0x0C  header length
6       4     payload length (big endian)
10      2     0
```

| Type | Direction | Payload / meaning |
|---|---|---|
| `0x80xx` | scanner → host | greeting, sent right after the TCP connect. Payload byte 2 is the status: `0x00` free, `0x80`/`0x81` in use by another host, `0x82` busy, `0xFF` refused. Header byte 4 carries flags. |
| `0x2100` | host → scanner | open (lock) the session. If greeting flag `0x10` is set, payload = `01 A0 04` + 4-byte big-endian timeout in seconds (e.g. 300). Otherwise empty. |
| `0xA1xx` | scanner → host | session reply; payload byte 0 = `0x06` (ACK) on success |
| `0x2101` | host → scanner | close the session (scanner answers `0xA1xx`) |
| `0x2000` | host → scanner | data: `[4-byte BE length of data][4-byte BE number of reply bytes wanted]` + ESC/I-2 data |
| `0xA0xx` | scanner → host | ESC/I-2 reply bytes |
| `0x1000` | host → scanner | keep-alive (empty), every few minutes on idle sessions |

Flow control: when the host sends an ESC/I-2 command it announces how many reply bytes it
will read next (64 for a reply header, 1 for an ACK). To read more afterwards (a reply's
data block), the host sends an empty `0x2000` packet whose second field is the number of
bytes wanted; the scanner then sends them in one or more `0xA0` packets.

```
host                                   scanner
 │ ── TCP connect ─────────────────────▶ │
 │ ◀── IS 0x8000 greeting (status 0) ─── │
 │ ── IS 0x2100 open ──────────────────▶ │
 │ ◀── IS 0xA100 [06] ───────────────── │
 │ ── IS 0x2000 [len][64] "INFOx0000000" ▶│
 │ ◀── IS 0xA000 64-byte reply header ── │
 │ ── IS 0x2000 [0][284] ──────────────▶ │
 │ ◀── IS 0xA000 284 bytes data ──────── │
 │  ...                                  │
 │ ── IS 0x2101 close ─────────────────▶ │
```

## 4. ESC/I-2

### 4.1 Modes

| Bytes | Name | Reply |
|---|---|---|
| `1C 58` | FS X: enter control mode (needed for scanning) | `06` ACK |
| `1C 59` | FS Y: enter inquiry mode (status only) | `06` ACK |
| `FIN ` command | leave the current mode | `FIN ` reply |

### 4.2 Requests

```
"CODE" "x" + 7 hex digits payload length       (12 bytes)
[payload]
```

e.g. `INFOx0000000`, or `PARAx0000064` followed by 100 bytes of parameters.

### 4.3 Replies

A reply always starts with a 64-byte header:

```
"CODE" "x" + 7 hex digits data length   header tokens ...   "#---"   padding
```

followed by the data block of the given length. Header tokens:

| Token | Meaning |
|---|---|
| `#nrd` | not-ready state: `NONE`, `BUSY` / `WUP ` (warming up: wait ~100 ms and resend), `RSVD` (reserved by another host), `AFEN` (authentication required) |
| `#err` | error: location + reason, e.g. `ADF PE  ` (no paper), `ADF PJ  ` (jam) |
| `#par` | result of `PARA`: `OK  ` or `FAIL` |
| `#pst` | page start: width, padding bytes per line, height (pixels) |
| `#pen` | page end: width, **actual** height |
| `#typ` | image side: `IMGA` front, `IMGB` back |
| `#lft` | images left in this job |
| `#atn` | attention: `CAN ` means the cancel button was pressed |
| `#dfi` | `DFED`: double feed detected |
| `#sus` | transfer suspended |

### 4.4 Token encoding

Data blocks and parameters are sequences of 4-byte-aligned tokens:

| Form | Example | Meaning |
|---|---|---|
| `dNNN` | `d300` | 3-digit decimal |
| `iNNNNNNN` | `i0000850` | 7-digit decimal (may start with `-`) |
| `xHHHHHHH` | `x00000FF` | 7-digit hex |
| `hHHH` + bytes | `h00AES-60W\0\0` | binary/string of HHH (hex) bytes, padded to a multiple of 4 |
| anything else | `#ADF`, `C024`, `JPG ` | 4-character code. Codes starting with `#` are keys. |

A key is followed by its values until the next key. A key may repeat. The ES-60W sends
one `#ADF` per item, so repeated keys should be merged.

### 4.5 Commands

| Command | Payload | Reply data |
|---|---|---|
| `INFO` | — | device info (§4.6) |
| `CAPA` | — | capabilities (§4.6) |
| `STAT` | — | status: `#ERR` + location + reason (`ADF PE  ` = feeder empty). Empty when ready with a document inserted. |
| `PARA` | parameters (§4.7) | header `#par OK  ` |
| `TRDT` | — | starts the scan job (paper is fed) |
| `IMG ` | — | next chunk of image data + page tokens |
| `CAN ` | — | cancels the job |
| `FIN ` | — | ends the job and leaves control mode |
| `MECH` | `#ADFCLEN` / `#ADFCALB` | mechanical functions: cleaning cycle / calibration (§5.1) |
| `EXI `, `JOB `, `AFM `, `RESA` | | extended info, job modes, auto-feed mode, maintenance results (not needed for scanning) |

### 4.6 INFO and CAPA on the ES-60W

```
INFO  #ADF TYPE FEED  #ADF FORD PF1N  #ADF ALGN LEFT  #ADF GDLS  #ADF ASCN
      #ADF AREA i0000850 i0001400       (max area, 1/100 inch)
      #ADF AMIN i0000200 i0000200       (min area)
      #ADF AMAX i0000850 i0007200       (max area, long paper)
      #ADF RESO i0000600                (optical resolution)
      #PRD h006"ES-60W"  #S/N h00A"…"  #VER h008"ADF 1.21"
      #JOB LIST STD  AFM  CONT END

CAPA  #COL LIST C024 M001 M008 R001 R008 G001 G008 B001 B008
      #FMT LIST JPG
      #JPG RANG i0000001 i0000100
      #THR RANG i0000000 i0000255
      #GMM LIST UG10 UG18
      #RSM LIST i0000200 i0000300 i0000400 i0000600
      #RSS LIST i0000200 i0000300 i0000400 i0000600
```

### 4.7 Scan parameters (`PARA`)

Concatenated tokens, keys in this order when present:

| Key | Values | Meaning |
|---|---|---|
| `#ADF` | optional sub-codes, e.g. `DPLX` (duplex), `PEDT` (paper end detection, if listed in CAPA) | use the document feeder |
| `#RSM` / `#RSS` | `i` dpi | main / sub resolution |
| `#COL` | `C024` colour, `M008` grey, `M001` 1-bit | colour mode |
| `#FMT` | `JPG ` (`RAW ` on models that list it) | transfer format |
| `#JPG` | `i` 1–100 | JPEG quality |
| `#GMM` | `UG10`, `UG18` | gamma |
| `#ACQ` | `i` x, `i` y, `i` width, `i` height | scan area in pixels at the chosen resolution |
| `#BSZ` | `i` bytes | transfer block size (262144) |

Example: colour, 300 dpi, full width, long paper:

```
#ADF#RSMi0000300#RSSi0000300#COLC024#FMTJPG #JPGi0000090#GMMUG18#ACQi0000000i0000000i0002550i0021600
```

## 5. Scan sequence

```
FS X                       → 06
INFO, CAPA                 → geometry and capabilities
STAT                       → "#ERR ADF PE" = no paper: poll until empty (document inserted)
PARA <parameters>          → #par OK
TRDT                       → paper is pulled in
IMG  (repeat)              → header #pst (page start)
                           → data blocks (JPEG stream), sometimes empty while the feeder runs
                           → header #pen width height (page end: real length)
FIN                        → job closed
```

For the next sheet, start again at `FS X` / `STAT`.

Notes:

* **Ending a job.** After `#pen` the scanner keeps the job open. The next command is
  answered once with an empty `IMG ` reply (`IMG x0000000#---`), and commands other than
  `FIN `/`CAN ` then get `INVD` with `#nrd BUSY`. End each sheet with `FIN `, and resend a
  command that was answered by the stray `IMG ` reply.
* **JPEG height.** The JPEG stream's frame header (SOF) contains the *requested* height
  from `#ACQ`, because the scanner writes it before it knows where the paper ends. Replace it
  with the `#pen` height before decoding, or decode and cut the image to that height.
* **Recovering a broken session.** If `FS X` is answered with something other than `06`, a
  previous session is still active. Drain the input, send `CAN ` and `FIN `, then `FS X` again.
* **Authentication.** If user authentication is enabled on the scanner, `#nrd AFEN` is
  reported and `TRDT` must carry credentials. This is not covered here.

### 5.1 Cleaning cycle

Offered when `CAPA` lists `#ADF CLEN` (the ES-60W does). The user inserts a cleaning sheet,
and the scanner feeds it through the paper path, which takes about 30 seconds.

```
FS X                       → 06
STAT                       → wait until "#ERR ADF PE" is gone (sheet inserted)
MECH x0000008 "#ADFCLEN"   → MECH reply; "#err ADF PE" if no sheet is loaded
STAT                       → may report busy while the sheet runs; afterwards "ADF PE" (sheet ejected)
FIN                        → 06
```

Calibration (`#ADF CALB` in CAPA) uses the same exchange with the payload `#ADFCALB`.
The scanner refuses to start either function when its battery is low.

### 5.2 Scanner button (push scan)

The panel is armed with `SRDY` in control mode. `INFO` lists `#SRD` when this is supported.

```
FS X                       → 06
SRDY x0000004 "#ON "       → SRDY reply            (disarm with "#OFF")
… idle; keep-alive (IS 0x1000) every few minutes …
◀── IS 0x9000 [01]         button pressed: start scan
STAT, PARA, TRDT, IMG …    scan as usual; re-arm with SRDY afterwards
```

Asynchronous IS event codes (payload byte 0 of a type `0x90` packet): `01` start scan
(button), `02` disconnect, `03` cancel, `04` stop, `80` timeout, `A0` server error.

**Over USB** the ES-60W did not report its button in any configuration tried, with Wi-Fi on or off:

* Interrupt endpoint `0x83`: 8-byte event packets are defined (byte 0: `01` pull-scan request,
  `02` stop, `03` disconnect, `04` push-scan request; byte 1: event ID), but none arrived,
  armed or not, with a transfer kept permanently outstanding.
* Vendor control requests `0x05` (set event reporting, wValue 1/0) and `0x06` (read it):
  the ES-60W stalls both.
* Interface 1 (vendor class, subclass `0xAA`) is an IEEE 1284.4 ("D4") packet channel. The
  handshake works: the mode switch `00 00 00 1B 01 "@EJL 1284.4\n@EJL\n@EJL\n"` gets reply `C5 00`,
  Init `00 10` gets `80 00 10`, OpenChannel (17-byte form) for socket `0x21` gets `81 00`, and Credit
  gets `83 00`. Socket `0x21` carries push-scan SOAP messages (`PushScan`, `JobList`, `ScanEnd`).
  It stayed silent on button presses. The same channel carries the Wi-Fi setup (section 7).

## 6. Cropping

The backing plate is dark (luma ≈ 30–40) and documents are aligned to the left edge.
A simple, robust crop:

1. Sample the backing brightness from the right border (fallback: the darker side).
2. Mark columns where ≥ 25 % of the pixels are more than 40 luma brighter than the backing.
3. Take the widest run of marked columns. Isolated columns are sensor streaks from dust.
4. Within those columns, mark rows the same way and take the first and last.
5. Add a few pixels of margin.

## 7. Wi-Fi setup over USB

### 7.1 Channel

USB interface with class `FF`, subclass `AA`, protocol `01`: IEEE 1284.4 packets,
`[socket][socket][BE16 length incl. header][credit][control]` + payload. Control bit 0 marks the
end of a message. Socket 0 takes commands; replies have bit 7 set and a result byte (0 = OK).

```
00 00 00 1B 01 "@EJL 1284.4\n@EJL\n@EJL\n"   → C5 00             enter packet mode
00 10                                        → 80 00 10          Init
09 "EPSON-XCTRL"                             → 89 00 <socket> …  GetSocketID
01 s s FF FF 40 00 00 00 00 00               → 81 00 s s <BE16 max packet host→scanner> …  OpenChannel
04 s s FF FF FF FF                           → 84 00 s s <BE16 credit>    ask for credit to send
03 s s 00 01                                 → 83 00 s s                  let the scanner send a packet
02 s s 00                                    → 82 …              CloseChannel
08                                           → 88 00             Exit
```

Each packet on the service's socket uses up one credit. Epson's software opens and closes the
channel for every request.

### 7.2 Messages

Request: `WSDConfigReq:Operation` ESC CR LF, then a SOAP 1.2 envelope. Reply: `WSDRes:000` ESC CR LF,
then an envelope; another code means that it holds a SOAP fault. Namespaces: `wec` =
`http://schemas.epson.net/ws/2008/07/config`, `ijcp` = `…/config-data/ijcp`; `Data` is in `…/config-data`.

```xml
<wec:GetDataRequest><wec:RequestedDataSet><wec:Name>ijcp:SSIDList</wec:Name></wec:RequestedDataSet></wec:GetDataRequest>
<wec:SetDataRequest><Data><Group id="ijcp:SSIDScan"><d id="ijcp:SSIDScan">1</d></Group></Data></wec:SetDataRequest>
```

Replies carry the same `Data` element. `return="false"` on a `Group` or `List` means it was refused.

| Group | Items |
|---|---|
| `NWDataInfo` | `LanMode` (1 = Wi-Fi), `IPAddressMode` (0 = DHCP, 1 = fixed), `IPAddress`, `SubnetMask`, `DefGateway`, `MACAddress`, … |
| `WLANDataInfo` | `WlanType` (0 = access point, 1 = ad hoc), `SSIDEdit` (configured), `SSIDCurrent` (connected), `AssociationMode`, `SecurityType`, `SecurityKey` (write only), `Channel`, `SignalLevel`, … |
| `SSIDScan` | `SSIDScan`: write 1 to search; reads 1 while searching, 2 when done |
| `SSIDList` | list of `SSIDInfo` groups with `index` 1…: `WlanType`, `SSID`, `Channel`, `SecurityType`, `SignalLevel` (0–3) |
| `AUTHENTICATIONDataInfo` | `AdminLock` (1 = settings need the administrator password) |

`SecurityType`: 0 open, 1/2 WEP, 3/4 WPA variants, 9 = determine automatically.

To join an access point, Epson's program writes `LanMode` 1 and `WlanType` 0, `SSIDEdit`,
`AssociationMode` 0, `SecurityType` 9, `SecurityKey` (the password as plain text), `Channel` 11.
For an open network: `SecurityType` 0 and no key.
