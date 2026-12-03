# opensda

A from-scratch, pure-Rust replacement for P&E's `pegdbserver_power_console`, the
GDB server you use to debug NXP Power Architecture MCUs (e200 cores, VLE code)
through a P&E OpenSDA probe. The first target is the DEVKIT-MPC5744P.

P&E's server is a closed x86 binary. It's tied to old libusb-0.1 and to the
S32 Design Studio install. We want something we can read, build and fix ourselves.

> **Status: early work, not usable yet.** The CLI parser and the GDB packet layer are
> in progress. The binary doesn't talk to hardware yet. Expect things to move around.

## What's here

```
crates/pegdbserver/   the GDB server (builds a binary named pegdbserver_power_console)
tools/pe-usbshim/     a libusb-0.1 stand-in for sniffing or faking P&E USB traffic
docs/references.md    specs, app notes and what we've worked out about the protocol
```

### pegdbserver

This is meant as a drop-in replacement, so it accepts the same flags as P&E's
server. Your existing Eclipse/S32DS launch configs should work unchanged:

```bash
pegdbserver_power_console -device=MPC5744P -startserver -singlesession \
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

## How it works (the short version)

The OpenSDA chip on the board runs P&E's debug firmware. We talk to it over USB
bulk endpoints using P&E's packet format. We worked that format out ourselves,
because none of it is publicly documented. The probe drives JTAG into the
MPC5744P. From there we use the e200z4 OnCE debug port to halt the core and
step it. We read and write registers by feeding instructions through CPUSCR, and
access memory through Nexus3. Flash is programmed through the C55 flash controller.
`docs/references.md` has the sources, and marks which facts are confirmed and
which are still guesses.

## License

MIT.

This project isn't affiliated with P&E Microcomputer Systems or NXP. It
contains no P&E code. The protocol work comes from watching USB traffic and
studying how the original tool behaves.
