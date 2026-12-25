# ectool

English | [简体中文](README.zh-CN.md)

`ectool` is a generic command-line flasher and UniLog decoder for modules based
on EigenComm chips. It validates fcelf firmware packages by content, including
supported `.binpkg` and `.hbinpkg` files. Outer vendor archives such as `.soc`
are not firmware packages for this tool.

## Build

```sh
cargo build --release
```

The executable is written to `target/release/ectool`. See
[Upgrading from earlier versions](#upgrading-from-earlier-versions) for command
and selection changes.

## Device selection and addresses

Download-port auto-detection accepts only the EigenComm `17D1:0001` device.
AT and UniLog serial ports are explicit caller choices. Every operation loading
AgentBoot requires caller-supplied `--agentboot` bytes matching the chip,
revision, and transport; no AgentBoot binaries are included.

Addresses are passed through unchanged; the agent validates them against its
memory map and flash capacity. Erase and dump use memory-mapped addresses
(main flash at `0x00800000`), the address alone selects the flash, and erase
ranges must be 4 KiB aligned.

Each command loads AgentBoot and reboots the device when it is done. To run
several commands in one AgentBoot session, use `ectool shell` (see
[Shell](#shell)).

`--timeout` polls OS port enumeration only, every 100 ms. An already-enumerated
USB-to-UART adapter returns immediately even if the module is off. It does not
control BootROM synchronization or total operation time. For an externally
controlled USB-to-UART workflow, enter download mode, wait the configured delay,
then invoke ectool. Port discovery does not implement a readiness policy.

## Inspect and flash a package

Inspect all entries, including metadata, before choosing firmware:

```sh
ectool inspect firmware.hbinpkg
```

The listing includes stable zero-based indices, exact names, class,
flashability, storage, package address, resolved target, payload size, and
**declared allocation**. It reports physical capacity as UNKNOWN. A resolved
target describes the current software convention, not a hardware guarantee.

Save entry payloads to files, selected by exact names, indices, or both:

```sh
ectool extract firmware.hbinpkg --entry ap_application --output app.bin
ectool extract firmware.hbinpkg --entry ap_application,ap_updater --entry-index 0
ectool extract firmware.hbinpkg --all-entries
```

Any entry can be extracted, including metadata and unsupported classes. The whole
package is validated first, and duplicate names require `--entry-index` or
`--all-entries` (`-a`). No device is needed.

`--output` works with a single entry only. Without it, files are named after their
entries in the current directory: BL/AP/CP/PKGFLX firmware ends in `.bin`, other
entries get no added suffix. Characters that are invalid in file names become `_`,
a blank name becomes the entry index, and extracted entries whose file names would
clash, ignoring case, all get `_INDEX` appended. If any output file exists, the
command fails without writing anything; pass `--overwrite` to replace existing
files. The package itself is never overwritten.

`--entry` and `--entry-index` can be shortened to `-e` and `-x` here and in `flash`,
`flash --interactive` to `-i`, and `--agentboot` to `-g` in every command that takes it.

```sh
# Default: all supported BL/AP/CP/PKGFLX firmware, in original package order
ectool flash firmware.hbinpkg --agentboot /path/to/agentboot_usb.bin

# Exact, case-sensitive names; repeat options or use comma lists
ectool flash firmware.hbinpkg --entry ap_application,ap_updater \
  --agentboot /path/to/agentboot_usb.bin

# Stable indices can disambiguate duplicate names; union with named entries
ectool flash firmware.hbinpkg --entry-index 3,4 \
  --agentboot /path/to/agentboot_usb.bin

# Class selection is mutually exclusive with name/index selection
ectool flash firmware.hbinpkg --class bl,ap,cp \
  --agentboot /path/to/agentboot_usb.bin

# Terminal checkbox selector: all supported firmware checked initially
ectool flash firmware.hbinpkg --interactive \
  --agentboot /path/to/agentboot_usb.bin
```

PKGFLX is a generic EigenComm FlexFile image class. Embedded JSON/INI and known
configuration entries are metadata and cannot be selected for flashing.
Unsupported loadable entries are reported; default selection refuses them.
Select supported entries explicitly to exclude unsupported firmware. Duplicate
names require `--entry-index`. Selection unions keep original package order.
The complete selected plan is validated before device I/O, including payload
sizes, declared allocations, target overflow, and overlapping write ranges.
This does not validate physical capacity or board compatibility.

`--interactive` cannot be combined with name/index/class filters. It requires a
terminal for input and display, leaves metadata unselectable, and asks for
confirmation after showing the selected plan. Declining, cancelling, or choosing
nothing stops before opening the port. Noninteractive package flashing shows
the plan and proceeds without an additional prompt.

To enter download mode from running firmware, pass an explicit `--at-port`.
The existing narrow control sends `AT+ECRST=delay,599` for USB or
`AT+ECRST=delay,650` for UART; there is no general `at` convenience command.
When multiple download devices exist, pass `--port`.
UART always requires an explicit `--port` and a matching UART AgentBoot:

```sh
ectool flash firmware.binpkg --port /dev/cu.usbserial \
  --agentboot /path/to/agentboot_uart.bin
```

Without `--transport`, a `17D1:0001` port uses USB and any other port uses UART.
The choice is logged. `--transport` always overrides it: pass `--transport usb`
if the OS does not report the VID/PID of a native USB port. Choosing `uart` on a
`17D1:0001` port only warns, but a USB AgentBoot can then write corrupted data
when the package enables dribble download.

AgentBoot baud resolves as `--agent-baud`, bundled transport-specific
`_usb.baseini`/`_uart.baseini` `agbaud`, then `921600`. Optional controls retain
`pullup_qspi=1` and disabled dribble download when absent. No external board
profile is read. Runtime-device selection and port preparation belong to the
caller.

UART outer-block lengths follow the dribble bit encoded in the image header.
With dribble disabled, unaligned addresses still use full 64 KiB blocks; with
dribble enabled, the first block of an image at least 64 KiB ends at the next
boundary. Smaller images use one block. A failed image write can leave flash
erased or partially written, even after an inner transfer was acknowledged;
image-write errors do not automatically reset the device.

## Low-level operations

`flash-image` and `erase` require explicit `--unsafe` acknowledgment. This flag
is not an overwrite policy for host files. Raw operations print the address and
storage reminder. Addresses below are examples on the memory map.

```sh
ectool flash-image image.bin --unsafe --image-type flex-file \
  --storage ap-flash --address 0x00A58000 \
  --agentboot /path/to/agentboot_usb.bin

ectool erase --unsafe --address 0x00800000 --size 0x1000 \
  --agentboot /path/to/agentboot_usb.bin

ectool dump --address 0x00800000 --size 0x1000 --output dump.bin \
  --agentboot /path/to/agentboot_usb.bin
```

Image types are `bootloader`, `ap`, `cp`, and `flex-file`. Standalone image
storage values `ap-flash` and `cp-flash` retain the existing on-wire image
identifier and CP storage-marker behavior. Dump reads the memory map through
AgentBoot (flash, RAM) and refuses to overwrite an existing output file. Erase
ranges must be 4 KiB aligned; ectool sends at most one 64 KiB block per command.
There is no `unsafe` namespace, `--yes`, or `--dry-run` option.

A successful command resets the device. After AgentBoot starts, failed
diagnostic operations attempt a recovery reset while retaining the original
error.

## Shell

`ectool shell` loads AgentBoot once and runs commands at a prompt. Each line
uses the same syntax as the one-shot command, without the port and AgentBoot
options. This lets you erase, rewrite and check firmware even when the
firmware being replaced is the one that would enter download mode.

```sh
ectool shell --agentboot /path/to/agentboot_usb.bin
ectool> dump --address 0x00A58000 --size 0xC8000 -o app.bin
ectool> erase --unsafe --address 0x00A58000 --size 0xC8000
ectool> flash-image app.bin --unsafe --image-type ap --storage ap-flash --address 0x00A58000
ectool> exit
```

Lines accept `flash`, `flash-image`, `erase`, `dump`, `inspect`, `extract`,
`help` and `exit`. Raw writes and erases still need `--unsafe`. A failed command reports
its error and returns to the prompt with AgentBoot still running; if AgentBoot
stops answering, the shell says so and exits. `exit`, Ctrl-D or Ctrl-C at the
prompt leaves AgentBoot and boots the normal firmware.

Commands can also come from `--script FILE` or piped standard input, one per
line (`#` starts a comment). The shell then stops at the first failure, boots
the normal firmware and exits with an error.

## UniLog

UniLog stays one command. Rendered records go to stdout; `--out-file` saves the
binary stream to a new file. Use `--append` only to append explicitly.

```sh
ectool unilog --port /dev/cu.module-unilog --comdb /path/to/comdb.txt \
  --out-file capture.bin

ectool unilog --decode capture.bin --comdb /path/to/comdb.txt
```

Live capture requires an explicit serial `--port`. Offline `--decode FILE`
conflicts with explicit live
port/baud, binary output, append, and live version-check options. Use `--raw`
instead of `--comdb` for undecoded records. Live decoded capture retains the
`--comdb-version-check default|strict|off` policy: default probes and
warns on unavailable/mismatched versions, strict stops, and off skips probing.
Live lines are stamped with the host clock (`[HH:MM:SS.mmm]`). Replayed
`--decode` lines are stamped with the device time recovered from the capture,
in EPAT's `UE Time` form (`[00:0059:00:16032]`); a record without one shows
`[--:----:--:-----]`. Replay never prints the host clock.
Live baud defaults to `3000000`;
physical UART must match firmware, while USB CDC ignores the host line rate.
Override it with `--baud` when needed.

## Package validation and Rust library

The parser recognizes supported fcelf `111`/`bpkg` SHA256 headers, both the
52-byte base layout and known `pkgmode=1` attributes. It checks counts, record
positions, bounds, string fields, and every payload hash, including unselected
metadata and parses without retained data. Unknown headers/extensions and all
trailing bytes/padding are rejected. These strict policies may reject formats
not yet validated; no unknown-header fallback is used. Payload hashes detect
corruption and do not authenticate the package or prove compatibility.

The crate-root API owns DLBOOT/AgentBoot synchronization, transfer, memory read,
erase, explicit reset, and diagnostic recovery reset over a caller-provided
`FlashTransport`. It extends bounded byte I/O (`Transport`) with input clearing
and UART baud control; native USB backends do not need to emulate serial ports.
`FlashSession::start` remains the existing serial wrapper, retaining its timeout,
control-line state and platform write pacing. Use `start_with_transport` for a
caller-opened backend:

```rust,no_run
use ectool::{AgentBootConfig, FlashSession, FlashTransport, ImageTarget, TransferConfig};

fn flash(
    transport: Box<dyn FlashTransport>,
    agent: AgentBootConfig<'_>,
    transfer: TransferConfig,
    target: ImageTarget<'_>,
    data: &[u8],
) -> anyhow::Result<()> {
    let mut session = FlashSession::start_with_transport(transport, agent, transfer)?;
    session.flash_image(target, data, None)?;
    session.finish_reset()
}
```

Configure finite read/write timeouts before handing over the transport. USB
sessions never request a baud change; UART sessions require working baud control.
Input clearing must discard backend-buffered stale bytes within the timeout.
The default frame writer supports short writes and flushes buffered output;
backend pacing is configurable by implementing `write_frame`. The serial adapter
retains the existing serial-only 64-byte write pacing on non-Windows hosts.
Device discovery, DTR/RTS, opening, and device-specific setup belong to the caller.
Sessions do not reconnect or restart an interrupted flash. Dropping a session
performs no I/O; failed image writes do not automatically reset. Failed diagnostic
reads/erases retain their existing recovery-reset behavior.

Command-line tools can reuse the `inspect`, `extract`, `flash`, `flash-image`,
`erase`, `dump` and `shell` commands from `ectool::commands` (feature `cli`): arguments, checks and
output are the same as ectool's, and the caller supplies a function that opens its
transport and starts the `FlashSession`.

Tools with their own package formats use `extract_with`, `Job::flash_with` and
`shell_with`, which take a loader (`Fn(&Path) -> Result<BinpkgResult>`, with entry data
retained) in place of the strict `load_package`. In the shell it reads the package of
every `inspect`, `extract` and `flash` line:

```rust,ignore
shell_with("tool>", script, |path| my_format::load(path), || start_session())?;
```

Selection, planning and size/overlap checks run on what the loader returns, and the
file named by the user is still never overwritten. Payload hashes are only checked by
`load_package`, so a loader must validate its own format.

Use `default-features = false` for flashing without CLI/UniLog. Package APIs expose
classification, exact/index selection, and planning; `PackageSelection` includes
`pkgflx`. Device-specific descriptors, port adapters, and product profiles belong
to companion applications.

## Caller-provided runtime transports

The library exposes `Transport` (`Read + Write + Send` with bounded I/O timeouts),
`Connector` (connection and reconnection policy), and `CancellationToken`.
They contain no USB descriptors, device profiles, discovery rules or native USB
backend. A caller can implement them for any suitable byte transport without
implementing the `SerialPort` interface.

- `serial::at::enter_download_mode_with_transport(&mut dyn Transport)` sends the
  existing download-entry command over an already connected stream.
- `serial::at::transact(...)` sends one validated command line and receives through
  a complete terminal response, with a deadline, cancellation and a 64 KiB bound.
  Device `ERROR` responses are returned as response bytes. All bytes consumed in
  the final read are returned, including any following unsolicited response.
- `unilog::run_with_connector(CaptureOptions, &mut dyn Connector, &CancellationToken)`
  captures and decodes using caller-owned connection policy. It applies filters,
  preserves binary capture bytes and repeats COMDB checks after reconnection.
  `CaptureOptions` has no serial-port, baud-rate or replay-file fields.

Existing `enter_download_mode(port, baud)` and `unilog::run(UnilogArgs)` remain
serial wrappers. The serial wrapper reconnects only to the same supplied port.
Offline replay remains available through `run` and never opens a transport.
No new CLI commands or port auto-detection are introduced.

Cancellation is cooperative: capture returns normally when cancelled; an AT
transaction returns an error. The core checks cancellation between bounded I/O
calls. Implementations must honor timeouts for read/write/flush, and custom
connectors must observe cancellation in their own retry loops. Zero-length reads
mean EOF; temporary lack of data must return `TimedOut` or `WouldBlock`. EOF or a
hard capture read error drops the old stream before calling `reconnect`.
Connector failures propagate, so callers choose whether and how long to retry.
Rendered log records still go to stdout; `CaptureOptions::out` saves binary input.

For example, a caller that implements `Connector` can start live raw-record
capture without COMDB or serial configuration:

```rust,ignore
let cancel = ectool::CancellationToken::new();
let options = ectool::unilog::CaptureOptions {
    raw: true,
    ..Default::default()
};
ectool::unilog::run_with_connector(options, &mut connector, &cancel)?;
```

A cloned cancellation token can be signalled by another thread. Tests use fake
streams and connectors; no device-specific transport or hardware is required.

## Upgrading from earlier versions

| Previous CLI | Current CLI |
| --- | --- |
| `flash PACKAGE --only bl,ap,cp` | `flash PACKAGE --class bl,ap,cp` |
| Only BL/AP/CP flashed by default | All supported BL/AP/CP/PKGFLX firmware, in package order |
| No exact/index selector | `--entry NAME` and/or zero-based `--entry-index INDEX` |
| `read --address ... --output FILE` | `dump --address ... --output FILE` |
| `erase --address ...` | `erase --unsafe --address ...` (4 KiB aligned) |
| Library-only standalone image transfer | `flash-image FILE --unsafe --image-type TYPE --storage STORAGE --address ADDRESS` |
| `--wait SECONDS` | `--timeout SECONDS` |
| `unilog --file FILE` / `-f FILE` | `unilog --decode FILE` |
| `unilog --out FILE` | `unilog --out-file FILE` / `-o FILE` |
| `unilog --version-check` | `--comdb-version-check default`, `strict`, or `off` |

`--only` is removed, not aliased. Default flashing now includes PKGFLX, which
may add writes; use `--class bl,ap,cp` for the previous selection. Addresses
are no longer converted: ectool used to subtract `0x800000` from package
addresses, add it to erase addresses, and force some BL/CP addresses to zero.
Every address is now used as given. `parse_binpkg` rejects malformed or
unsupported packages instead of returning a partial result, and
`PackageSelection` has a required `pkgflx` field.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets
cargo test --doc
cargo check --lib --no-default-features
cargo check --lib --no-default-features --features unilog
```

Tests run against protocol mocks and fake transports; no hardware is required.
