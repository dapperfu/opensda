# Contributing to opensda

Thanks for looking. This page says who is behind the project, what it has been
tested on, and where help would matter most.

## Who is building this

Right now there is one developer: a controls engineer who is currently a
stay-at-home dad. The work gets done in the gaps of the day.

The entire hardware lab is one board:

- **DEVKIT-MPC5744P** (about $100), with its on-board P&E OpenSDA probe.

That's it. There is no second MCU family, no external P&E Multilink, no
commercial compiler license, and no production codebase to try things against.
Everything in this repository has been checked against that one board, or not
checked on hardware at all.

So the most valuable thing you can bring is not code. It's **the hardware and
toolchains you already have**.

## The biggest contribution: test it against your existing code

If you have a real project for an NXP Power Architecture MCU, try opensda with
it and report what happens. One developer's blinky demo doesn't exercise much.
Your application does.

Builds from different compilers are especially useful, because each one lays
out ELF files, debug info, sections and startup code a little differently:

- **GCC** (`powerpc-eabivle-gcc`, the S32 Design Studio toolchain or your own build)
- **Wind River Diab**
- **Green Hills** (MULTI / `ccppc`)

Things worth trying:

- Flashing your image and checking that the board boots it. `opensda flash`
  reads Intel HEX today, so if your toolchain's HEX output is rejected or
  programmed wrongly, that is exactly the kind of report we need.
- Connecting GDB, halting, stepping, setting breakpoints, reading registers and memory.
- Using your existing Eclipse / S32DS launch configuration unchanged. The server
  is meant to be a drop-in for `pegdbserver_power_console`, so a config that
  needs editing is a bug worth reporting.
- Images that are large, use unusual memory regions, or touch flash blocks a
  small demo never reaches.

The project is early (see the status note in the [README](README.md)), so a
lot of this will fail today. A report that says "it worked, here is my setup"
is as useful as a bug report. At the moment nobody knows which setups work.

## Test on your own dev boards

The same goes for hardware. If you own a board with a P&E OpenSDA probe, plug
it in and try it, even if it's another DEVKIT-MPC5744P. Board revisions, probe
firmware versions, host operating systems and USB controllers all vary, and
only one combination has been seen so far.

## Test on more than the MPC5744P

This is where the project is most likely to be wrong.

Support for the debug port, the memory map and the flash controller was written
from the reference manuals and application notes listed in
[docs/references.md](docs/references.md). On the MPC5744P those readings can be
checked against real silicon. On every other part they are an interpretation of
a document, and nothing has confirmed the interpretation is correct.

If you have another e200-based MCU (other MPC57xx or MPC56xx parts, S32R, and
so on), testing on it tells us whether the reference documentation was read and
applied correctly, or whether something only works because it happens to match
the MPC5744P. Expect failures. A clear description of the failure is the
contribution.

## What to put in a report

Open a GitHub issue and include as much of this as you can:

- MCU part number and the board (name and revision if printed on it).
- Probe: on-board OpenSDA or something else, and its firmware version if you know it.
- Host OS and how you built opensda (`cargo --version`, commit hash).
- Compiler and version that produced the image.
- The exact command line you ran, and the GDB commands if GDB was involved.
- What you expected and what happened, with the full output.

Please don't attach proprietary firmware. A description of the image (size,
sections, entry point, `readelf -lS` output) is usually enough.

### USB captures

Much of the P&E protocol is still unknown, and it can only be learned by
watching the original tool talk to a real board. If you have P&E's server
installed, [tools/capture-pe-session.sh](tools/capture-pe-session.sh) records a
session through the USB shim without root and without patching P&E's binaries.
A capture from a board other than the DEVKIT-MPC5744P is something this project
cannot produce on its own.

Look through a capture before you post it. It contains memory contents read
from your target.

## Code and documentation

Patches are welcome too. A few things to know first:

- The project is early and things move around. For anything larger than a small
  fix, open an issue first so the work isn't wasted.
- A change that touches target behaviour can only be verified on the
  DEVKIT-MPC5744P here. Say what hardware you tested on.
- Corrections to [docs/references.md](docs/references.md) are valuable. If a
  fact marked as a guess is right or wrong on your part, say so and cite the
  document and section.
- Do not contribute P&E code, disassembly of P&E binaries, or anything covered
  by an NDA. The protocol work here comes from observing USB traffic and tool
  behaviour, and it needs to stay that way.

Build and test with:

```bash
cargo build --release
```

```bash
cargo test
```

Contributions are accepted under the project's MIT license.
