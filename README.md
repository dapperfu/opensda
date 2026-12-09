# opensda

A from-scratch, pure-Rust replacement for P&E's `pegdbserver_power_console`, the
GDB server you use to debug NXP Power Architecture MCUs (e200 cores, VLE code)
through a P&E OpenSDA probe. The first target is the DEVKIT-MPC5744P.

P&E's server is a closed x86 binary. It's tied to old libusb-0.1 and to the
S32 Design Studio install. We want something we can read, build and fix ourselves.

> **Status: works on a DEVKIT-MPC5744P.** Debugging, loading to RAM and
> programming code flash all match P&E's v6.51 server, checked side by side on
> the board with the example programs (see [`docs/parity.md`](docs/parity.md)).
> It is also much faster: start-up and reset ~20x, memory transfers ~10x,
> stepping ~2.6x, flash loads ~1.6x. Flash programming is implemented for the
> MPC5744P only.

## What's here

```
crates/opensda-server/  the GDB server
crates/opensda/         a flash client: programs, verifies and erases Intel HEX images through the server
packaging/              the Debian package: build script, udev rule (`make deb`)
tools/pe-usbshim/       a libusb-0.1 stand-in for sniffing or faking P&E USB traffic
tools/rsp-probe.py      replays a scripted GDB session against any server, writes a transcript
tools/rsp-mitm.py       logs a live GDB <-> server session
tools/bench.py          times GDB operations against any server
tools/parity/           compares our server with P&E's on real hardware (run.sh)
tools/gen-devices.py    regenerates the device table from P&E's device files
docs/parity.md          what was compared, the decoded protocol, known differences
docs/references.md      specs, app notes and what we've worked out about the protocol
```

### opensda-server

The GDB server. It accepts the same flags as P&E's server, so the arguments
from an existing Eclipse/S32DS launch config work as they are:

```bash
opensda-server -device=MPC5744P -startserver -singlesession \
    -serverport=7224 -interface=OPENSDA -speed=5000 -port=USB1
```

Then point GDB at it:

```bash
powerpc-eabivle-gdb app.elf -ex "target remote :7224"
```

### pe-usbshim

This is how we work out the protocol. P&E's libraries look for
`libp64-0.1.so.4` before the system libusb. If you build the shim under that name
and put it on `LD_LIBRARY_PATH`, it sees every USB transfer. You don't need root
and you don't need to patch the P&E binaries.

- `PEUSB_MODE=mitm` (the default) passes traffic through to the real libusb and logs it.
- `PEUSB_MODE=emulate` pretends to be a probe and answers from a script file.

The full list of environment variables is at the top of `tools/pe-usbshim/src/lib.rs`.

## Building

```bash
cargo build --release
```

On Linux, talking to the probe needs read/write access to the USB device
(vendor ID `1357`). The usual fix is a udev rule.

This builds both programs into `target/release/`: the server
`opensda-server` and the client `opensda`.

### Debian package

```bash
make deb
```

The file is named `target/opensda-git<commit date>.<12-char hash>[.dirty].deb`, for
example `target/opensda-git20261208.fa4c65502927.dirty.deb`; `.dirty` means the
working tree had uncommitted changes. The package version inside is
`<crate version>~git<date>.<hash>[.dirty]`, so `dpkg -l opensda` shows which build is installed.

```bash
sudo dpkg -i target/opensda-git*.deb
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

Either way, the server does the actual programming, in the same way P&E's
server does. Before you flash, know this:

- **Programming erases the whole code flash**, 0x00F98000-0x011FFFFF, and then
  writes the image. Anything else in code flash is lost, not just the blocks
  your image covers. UTEST and data flash are left alone.
- **An image that already matches the flash is not rewritten.** The server
  checks first and prints `Application verified in memory. No need to reprogram.`
- **Flash programming is implemented for the MPC5744P only.**
- **Only one server can hold the probe at a time.** Stop any IDE debug session
  or other server (ours or P&E's) first.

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
| `--server-bin PATH` | Start a different server (or set `OPENSDA_SERVER`), for example P&E's |
| `--no-reset` | Leave the target halted instead of resetting it |
| `-v, --verbose` | Show the GDB packets and the server's output |

The client reads Intel HEX only. Convert other formats with `objcopy`:

```bash
powerpc-eabivle-objcopy -O ihex app.elf app.hex
```

```bash
objcopy -I srec -O ihex app.s19 app.hex
```

The client works with P&E's server too: pass `--server-bin` with the path to
P&E's `pegdbserver_power_console`. S32DS installs that binary without the
execute bit. P&E's server is slower: it has no `qCRC`, so verifying reads the
memory back at about 2.5 KiB/s.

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

A small application takes about 11 s to erase and program with this server,
or about 18 s with P&E's.

## How it works (the short version)

The OpenSDA chip on the board runs P&E's debug firmware. We talk to it over USB
bulk endpoints using P&E's packet format. We worked that format out ourselves by
recording P&E's server, because none of it is publicly documented. For Power
targets the firmware is a raw JTAG bit-pump: the host sends TMS/TDI and gets TDO
back. Over that we drive the e200z4 OnCE debug port the same way P&E does: halt
and reset through OCR, and read and write registers and memory by executing one
instruction at a time through CPUSCR. Steps and breakpoints use the core's own
debug registers. `docs/parity.md` describes the protocol and how it was checked;
`docs/references.md` has the background sources.

### Checking parity

With a board on the probe and S32 Design Studio for Power installed:

```bash
cargo build --release
tools/parity/run.sh          # or a subset: cli handshake core monitor edge gdb
```

To benchmark a running server (P&E's or ours) on port 7224:

```bash
tools/bench.py 7224
```

## License

MIT.

This project isn't affiliated with P&E Microcomputer Systems or NXP. It
contains no P&E code. The protocol work comes from watching USB traffic and
studying how the original tool behaves.
