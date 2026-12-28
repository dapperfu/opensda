# opensda

A from-scratch, pure-Rust GDB server and flash client for NXP Power Architecture
MCUs (e200 cores, VLE code) over on-board OpenSDA probes. The first target is
the DEVKIT-MPC5744P.

> **Status: works on a DEVKIT-MPC5744P.** Debugging, loading to RAM and
> programming code flash are verified on the board with the example programs
> (see [`docs/parity.md`](docs/parity.md)). Start-up and reset are fast; memory
> transfers, stepping and flash loads are competitive. Flash programming is
> implemented for the MPC5744P only.

## What's here

```
crates/opensda-server/  the GDB server
crates/opensda/         a flash client: programs, verifies and erases Intel HEX and ELF images through the server
crates/opensda-gui/     a window for the same, with progress and a flash history
packaging/              the Debian package (`make deb`), udev rule and Windows driver script
tools/pe-usbshim/       a libusb-0.1 stand-in for sniffing or faking OpenSDA USB traffic
tools/rsp-probe.py      replays a scripted GDB session against any server, writes a transcript
tools/rsp-mitm.py       logs a live GDB <-> server session
tools/bench.py          times GDB operations against a running server
tools/parity/           hardware verification of the server (run.sh)
tools/gen-devices.py    regenerates the device table from vendored device files
docs/parity.md          protocol, verification checks, and design notes
docs/references.md      specs, app notes and what we've worked out about the protocol
```

### opensda-server

The GDB server. It accepts the same flags as an existing Eclipse/S32DS launch
config, so those arguments work as they are:

```bash
opensda-server -device=MPC5744P -startserver -singlesession \
    -serverport=7224 -interface=OPENSDA -speed=5000 -port=USB1
```

Then point GDB at it:

```bash
powerpc-eabivle-gdb app.elf -ex "target remote :7224"
```

### pe-usbshim

This is how we work out the protocol. Some host tools look for
`libp64-0.1.so.4` before the system libusb. If you build the shim under that name
and put it on `LD_LIBRARY_PATH`, it sees every USB transfer. You don't need root.

- `PEUSB_MODE=mitm` (the default) passes traffic through to the real libusb and logs it.
- `PEUSB_MODE=emulate` pretends to be a probe and answers from a script file.

The full list of environment variables is at the top of `tools/pe-usbshim/src/lib.rs`.

## Building

```bash
cargo build --release
```

On Linux, talking to the probe needs read/write access to the USB device
(vendor ID `1357`). The usual fix is a udev rule. On Windows, bind the WinUSB
driver once; see [Windows](#windows).

This builds both programs into `target/release/`: the server
`opensda-server` and the client `opensda`.

### Windows

Build with the MSVC Rust toolchain and the same `cargo build --release`. Then,
with the board plugged in, bind Windows' own WinUSB driver to the probe's debug
interface. This is needed once per probe and asks for administrator rights:

```powershell
powershell -ExecutionPolicy Bypass -File packaging\windows\install-driver.ps1
```

The driver is the Microsoft-signed one that ships with Windows, so nothing is
downloaded. Add `-DryRun` to see what it would change. If P&E's own driver is
already installed the script leaves it alone; `-Force` replaces it, and P&E's
tools then stop seeing the probe. A WinUSB driver bound with Zadig to
interface 2 works as well.

Check that the probe answers:

```powershell
target\release\opensda-server.exe -showhardware
```

The commands below are the same on Windows, with `target\release\opensda.exe`.
`tools/pe-usbshim` and `tools/parity/run.sh` are for Linux only.

### Windows installer

```powershell
make win
```

This builds one self-extracting file, `target\<name>.exe` (named like the
[Debian package](#debian-package)), that installs `opensda-server`, `opensda`
and `opensda-gui`. It needs MSYS2's `make` and NSIS
(`pacman -S make mingw-w64-ucrt-x86_64-nsis`).

The installer adds the programs to `C:\e200-toolchain\bin`, beside any other
tools there, and this README, the driver script and `uninstall.exe` to
`C:\e200-toolchain\share\opensda`. It needs no administrator rights, does not
change `PATH`, and adds **OpenSDA Flasher** to the Start menu. Its last page can
set up the USB driver of a connected probe. `/S` installs silently, and
`/D=C:\other\folder`, as the last argument, picks another folder. Uninstalling
removes only opensda's own files, and keeps the driver and the flash history.

The file is not signed, so Windows may warn when it was downloaded.

### Debian package

```bash
make deb
```

The file is named `target/opensda[-<tag>].<date><time>.<git id>[+.dirty].deb`, for
example `target/opensda-v0.2.0.20261208153012.fa4c65502927.deb`. Tag, date and
time are the commit's, and the tag is there only when that commit has one.
`+.dirty` means the working tree had uncommitted changes. The Windows installer
has the same name, ending in `.exe`. The package version inside is
`<crate version>~git<date>.<hash>[.dirty]`, so `dpkg -l opensda` shows which build is installed.

```bash
sudo dpkg -i target/opensda*.deb
```

The package installs both programs in `/opt/e200-toolchain/bin` and a udev rule
(`/usr/lib/udev/rules.d/60-opensda.rules`) that lets the user at the console
and members of `plugdev` open the probe. Nothing else is needed at run time:
the device tables and reset scripts are built into the server.
`/opt/e200-toolchain/bin` is not put on `PATH`. `packaging/build-deb.sh` lists
the overrides (install directory, version, maintainer).

## Flashing a HEX file

You can program an image in two ways:

- **The `opensda` client.** One command, no GDB needed. It starts the server for you.
- **GDB connected to the server.** This is what an IDE does, and it works with any image GDB can read.

Either way, the server does the actual programming. Before you flash, know this:

- **Programming erases the whole code flash**, 0x00F98000-0x011FFFFF, and then
  writes the image. Anything else in code flash is lost, not just the blocks
  your image covers. UTEST and data flash are left alone.
- **An image that already matches the flash is not rewritten.** The server
  checks first and prints `Application verified in memory. No need to reprogram.`
- **Flash programming is implemented for the MPC5744P only.**
- **Only one server can hold the probe at a time.** Stop any IDE debug session
  or other opensda-server instance first.

### With the opensda client

```bash
target/release/opensda flash app.hex
```

That one command does the whole job:

1. It reads and checks `app.hex`, before it touches the board.
2. It uses a server already listening on `127.0.0.1:7224`. If there isn't one,
   it starts `opensda-server` (from the same directory as `opensda`,
   otherwise from `PATH`) with `-startserver -singlesession -serverport=7224
   -interface=OPENSDA -device=MPC5744P`, and stops it at the end.
3. It sends the image. Flash bytes go through GDB's flash commands, and the
   server erases and programs when the transfer is done. Bytes in RAM are
   written directly.
4. It resets the target (`monitor reset`) and detaches, so your application runs.

The same client also checks, erases and resets:

```bash
target/release/opensda flash --verify app.hex   # read the flash back afterwards and compare
target/release/opensda verify app.hex           # compare only; writes nothing
target/release/opensda erase                    # erase all of code flash
target/release/opensda reset                    # reset the target and let it run
target/release/opensda reset --halt             # reset and leave it halted at the reset vector
```

Useful options (`opensda help flash` lists them all):

| Option | What it does |
|---|---|
| `-d, --device NAME` | Part passed to a server it starts (or set `OPENSDA_DEVICE`); default `MPC5744P` |
| `-s, --server HOST:PORT` | Use a server that is already running, for example one your IDE started; never start one |
| `-p, --port PORT` | Port of the local server; default 7224 |
| `--server-arg=-port=USB2` | Pass an extra flag to the server it starts (repeatable), for example to pick a probe |
| `--server-bin PATH` | Start a different server binary (or set `OPENSDA_SERVER`) |
| `--no-reset` | Leave the target halted instead of resetting it |
| `-v, --verbose` | Show the GDB packets and the server's output |

The client reads Intel HEX only. Convert other formats with `objcopy`:

```bash
powerpc-eabivle-objcopy -O ihex app.elf app.hex
```

```bash
objcopy -I srec -O ihex app.s19 app.hex
```

### With the window (opensda-gui)

`opensda-gui` does the same job from a window. Keep `opensda-server` next to it
(`cargo build --release` puts both in `target/release`), or set its path under
Advanced.

1. Choose a HEX or ELF build file with **Browse**, from **Recent**, by dropping
   it on the window, or as the program's argument. The size, address range,
   CRC-32 and build time are shown, and are read again when you rebuild.
2. Press **Flash**. The bar and the list under it show each phase: sending,
   checking what is in flash, erasing, programming and reading back.
   Percentages for the server's phases need a server started by the window.
   Erasing has none, because the chip does not report any.
3. **Verify**, **Reset** and **Erase** do what the `opensda` commands do.

**Cancel** works until the server is told to change the flash. After that,
stopping would leave the board without an application, so it is disabled, and
the window will not close until the job is done.

The **Log** tab shows the client's and server's messages. The **History** tab
keeps every flash, verify, erase and reset with its time, result, file, CRC-32
and full log. It is stored as one JSON object per line in
`%APPDATA%\opensda\flash-history.jsonl` on Windows and
`~/.local/share/opensda/flash-history.jsonl` on Linux (`OPENSDA_GUI_DATA`
overrides the directory).

It has been run on Windows only, and it is not in the Debian package.
`cargo test -p opensda-gui` tests it without a board.

ELF files are converted with `llvm-objcopy` when it is on `PATH`; otherwise
`opensda` and `opensda-gui` read the file's loadable sections themselves.

### With GDB and the server

Start the server in one terminal and leave it running. Without
`-singlesession`, it keeps serving after GDB disconnects:

```bash
target/release/opensda-server -startserver -device=MPC5744P \
    -interface=OPENSDA -port=USB1 -serverport=7224
```

Wait for `All Servers Running`. Then, in a second terminal, load the image and
reset:

```bash
powerpc-eabivle-gdb -batch -nx \
    -ex "target remote :7224" \
    -ex "load app.hex" \
    -ex "monitor reset" \
    -ex "detach"
```

- GDB reads Intel HEX and S-records itself (`load app.hex`, `load app.s19`).
  You don't need an ELF file.
- The flash is erased and programmed at the end of `load`. The server console
  shows the `CMD>` erase, program and verify lines, then resets the target and
  runs the device's reset script.
- `load` leaves the PC at the image's start address. `monitor reset` restarts
  the chip the normal way, through its boot header. `detach` then lets the
  application run.
- To debug instead of just flashing, start GDB with the ELF (`powerpc-eabivle-gdb
  app.elf`) and use `load` with no file name. `compare-sections` then checks the
  flash against the ELF. With only a HEX file, use `opensda verify app.hex`.

`powerpc-eabivle-gdb` comes with S32 Design Studio for Power
(`powerpc-eabivle-4_9/bin/`). It is a 32-bit program that wants
`libncurses.so.5` and `libtinfo.so.5`. On current distributions you can
symlink those names to the i386 `.so.6` libraries and add that directory to
`LD_LIBRARY_PATH`.

A small application takes about 11 s to erase and program.

## How it works (the short version)

The OpenSDA chip on the board runs debug firmware. We talk to it over USB bulk
endpoints using a packet format we worked out by recording traffic, because none
of it is publicly documented. For Power targets the firmware is a raw JTAG
bit-pump: the host sends TMS/TDI and gets TDO back. Over that we drive the
e200z4 OnCE debug port: halt and reset through OCR, and read and write registers
and memory by executing one instruction at a time through CPUSCR. Steps and
breakpoints use the core's own debug registers. `docs/parity.md` describes the
protocol and how it was checked; `docs/references.md` has the background sources.

### Checking verification

With a board on the probe:

```bash
cargo build --release
tools/parity/run.sh          # or a subset: cli handshake core monitor edge gdb
```

To benchmark a running server on port 7224:

```bash
tools/bench.py 7224
```

## License

MIT.

This project isn't affiliated with NXP. It is an independent open-source
implementation and contains no proprietary vendor code. The protocol work comes
from watching USB traffic and studying how the original tools behave.
