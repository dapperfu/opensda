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
Everything in this repository has been checked against that one board, running
small example programs, or not checked on hardware at all
([docs/parity.md](docs/parity.md) says exactly what was compared).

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
  reads Intel HEX, and GDB's `load` takes ELF, HEX and S-records. If your
  toolchain's output is rejected or programmed wrongly, that is exactly the
  kind of report we need. Read the flashing section of the
  [README](README.md) first: programming erases the whole code flash.
- Connecting GDB, halting, stepping, setting breakpoints, reading registers and memory.
- Using the arguments from your existing Eclipse / S32DS launch configuration.
  `opensda-server` accepts the same flags as P&E's `pegdbserver_power_console`,
  so a flag that has to be changed is a bug worth reporting.
- Images that are large, use unusual memory regions, or touch flash blocks a
  small demo never reaches.

A report that says "it worked, here is my setup" is as useful as a bug report.
At the moment the only setup known to work is GCC example programs on one board.

## Test on your own dev boards

The same goes for hardware. If you own a board with a P&E OpenSDA probe, plug
it in and try it, even if it's another DEVKIT-MPC5744P. Board revisions, probe
firmware versions, host operating systems and USB controllers all vary, and
only one combination has been seen so far.

## Test on more than the MPC5744P

This is where the project is most likely to be wrong.

Support for the debug port, the memory map and the flash controller was written
from the reference manuals and application notes listed in
[docs/references.md](docs/references.md). The device table and reset scripts
for other parts were generated from P&E's device files. On the MPC5744P all of
that can be checked against real silicon. On every other part it is an
interpretation of a document or an untested table entry, and nothing has
confirmed it is correct.

If you have another e200-based MCU (other MPC57xx or MPC56xx parts, S32R, and
so on), testing on it tells us whether the reference documentation was read and
applied correctly, or whether something only works because it happens to match
the MPC5744P. Expect failures. A clear description of the failure is the
contribution. Debugging and loading to RAM are the things to try: flash
programming is implemented for the MPC5744P only, and multi-core parts have
never been run.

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

### Comparisons and USB captures

The P&E protocol was learned by watching the original tool talk to a real
board, and only one board has been watched. If you have P&E's server installed
(it comes with S32 Design Studio), two scripts do the work for you:

- [tools/parity/run.sh](tools/parity/run.sh) runs the same GDB sessions against
  P&E's server and ours and diffs the results. It expects a DEVKIT-MPC5744P.
- [tools/capture-pe-session.sh](tools/capture-pe-session.sh) records P&E's USB
  traffic through the shim, without root and without patching P&E's binaries.
  Set `PE_DEVICE` for another part.

A capture from a part other than the MPC5744P is something this project cannot
produce on its own.

Look through a capture before you post it. It contains memory contents read
from your target.

## Code and documentation

Patches are welcome too. A few things to know first:

- The project is young and things move around. For anything larger than a small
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
