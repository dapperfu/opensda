# Parity with P&E's `pegdbserver_power_console`

Our server is checked against P&E's GDB server **v6.51** (the copy S32 Design
Studio for Power installs as `pegdbserver/pegdbserver_power_console`, P&E DLL
v651, built 2017-09-28) on a DEVKIT-MPC5744P with on-board OpenSDA (firmware
1.10, `1357:0089`, bcdDevice 0x0800).

## How it was compared

- **USB side.** `tools/pe-usbshim` replaces `libp64-0.1.so.4` and logs every
  transfer P&E's server makes to the probe (MITM, no root, binaries untouched).
- **GDB side.** `tools/rsp-probe.py` replays a scripted RSP session and writes
  a transcript. `tools/rsp-mitm.py` logs a live GDB session.
- **Console.** stdout and the exit code of both servers, with install paths and
  port numbers normalised.
- **Real GDB.** S32DS's `powerpc-eabivle-gdb` runs `tools/parity/gdb-session.gdb`
  against each server.

`tools/parity/run.sh` repeats all of this on the probe. Each check starts one
server, replays the same script, stops it, then does the same with the other
and diffs the results.

## Results

| Check | What it covers | Result |
|---|---|---|
| `cli` | 14 command lines that fail or exit before connecting (help, `-devicelist`, `-showhardware`, bad device/interface/port, missing config file, unknown flags) | identical apart from the help text's example line, exit codes included |
| `handshake` | GDB's connection handshake, target XML, memory map, `g` after reset | identical, byte for byte |
| `core` | `p`/`P`/`g`/`G` incl. SPRs and bad register numbers, `m`/`M`/`X` incl. unaligned and faulting reads, `s`, `Z0`-`Z5`, `c` + Ctrl-C, `?`, `D` | identical |
| `monitor` | every monitor command seen working or rejected | identical |
| `edge` | bad checksum, empty and unknown packets, qXfer ranges and annexes, `vFlashDone` with nothing pending, `qCRC`, `C`/`S`/`vCont` | identical |
| `gdb` | real `powerpc-eabivle-gdb`: registers, SPRs, memory, `stepi`, `monitor _reset`, `hbreak`, `detach` | identical GDB output and console |
| `ramload` | GDB loads Hello_World built with `RAM=1` into SRAM, runs to a hardware breakpoint on `main`, steps | identical RSP packets (151), GDB output and console |
| `flashload` (opt-in) | GDB loads Hello_World / Hello_World_PLL into code flash, runs to `main` from flash, steps | identical RSP packets, GDB output and console apart from the CRC figures |
| options (manual) | `-attachonly`, `-resetdelay`, `-kernel`, `-uncensorpassword`, `-gdbmiport`, `-useexternalip`, `-serverip`, `-outputdebugfile`, `-showflashstatus`, and the order of their errors | identical console and exit codes |
| sessions (manual) | servers 2-10, two connections at once, Ctrl-C while halted, `k`, `D`, reconnecting while the core runs | identical transcripts and console |
| breakpoints/watchpoints (manual) | IAC breakpoints and DAC watchpoints (`Z2`/`Z3`/`Z4`) hit and resumed on a running application | same stops and same resume behaviour |

The only differences ever seen are the PC values where a free-running
application happened to be when Ctrl-C arrived, so the scripts don't read the
PC after a free run.

## What P&E's server does (and ours now does)

### Console and exit codes

- Banner, `Loading library <dir>/gdi/unit_ngs_ppcnexus_internal.so ... Done.`, and
  `Command line arguments: ` followed by each argument plus a space.
- `-devicelist` lists the 65 devices of `pedebug_ppcnexus_*.add` and takes
  precedence over `-help`. With no `-startserver` the help text is printed.
  Unknown flags are ignored silently. Flags are case-insensitive.
- Device names must match exactly, ignoring case (`NXP_MPC5744P` is rejected). The
  selected device is echoed in lower case.
- Errors before connecting exit with 99 (`Illegal Device Type`,
  `Illegal Interface Type`, `Illegal Port Number`). Errors after
  `Connecting to target.` end with `Target Disconnected.` and exit 0. A missing
  config file prints `PE-ERROR: ERROR: Invalid config file parameter "..."` and exits 0.
- A `-port` that doesn't exist falls back to the first probe.
- On connect the device is reset and the device's reset script runs, with the
  REM lines echoed (padded to 201 columns). For MPC574xP the script clears r0-r31
  and initialises SRAM. GDB connections do **not** reset the target.
- Ten servers are opened, on `-serverport`, `+2`, ... `+18`. All of them serve
  GDB, at the same time if several connect, all driving the same core.
- Start-up checks, in order: `-serverport` (exit 99), `-device` (exit 99),
  `-kernel` (any value: `PE-ERROR: ERROR: Kernel awareness unsupported`, exit 1),
  `-uncensorpassword` that is not hex (launch failure, exit 1), `-gdbmiport`
  that is not a number (`PE-ERROR: ERROR Setting GDBMI Port`, carries on).
  Only then is the device announced.
- `-attachonly` changes nothing in v6.51: the device is still reset and the
  reset script run. `-resetdelay=n` waits n ms after RESET is released, on
  every reset. `-speed` is ignored (the probe always gets `0F 87 FF`).
  `-useexternalip` still binds 127.0.0.1. `-outputdebugfile` creates an empty
  `gdbserverdebug.out` next to the executable; `-outputdebugfiletimed` an empty
  `gdbserverdebug-D-M-YY-HH-MM-SS.out`.
- `-gdbmiport=n` adds `Server 11 running on <ip>:n`. Every command sent there
  gets `^error,msg="Invalid operation specified: <command>"` and `(gdb)`.
- Per session it prints `Connection from "<ip>" via <ip>`,
  `Interrupt command received. Halting execution.`,
  `No breakpoints currently set. ` (on `D`), `Disconnected from ...` and, with
  `-singlesession`, `Target Disconnected.`.

### GDB remote protocol

- `qSupported` → `PacketSize=480;qXfer:memory-map:read+;qXfer:features:read+;QStartNoAckMode+`.
  No `vCont`. `vCont?`, `vCont;…`, `C`, `S`, `T`, `vAttach`, `vRun`, `vKill`,
  `vMustReplyEmpty`, `qOffsets`, `qXfer:threads` all get an empty reply.
- `qTStatus` → `T0`, `qfThreadInfo`/`qsThreadInfo` → `l`, `qL…` →
  `qM0010000000000000000`, any `qC…` → `QC0` (`qCRC` too), `qAttached` → `1`,
  `qSymbol` → `OK`, `H…` → `OK`.
- `qXfer:features:read` serves the core's `target_eppc_*.xml` whatever the annex.
  An unparsable offset reads as the end (`l`). The memory map is the device's
  `memory_*.xml`. Both are byte-identical to P&E's files (`devices.rs` test).
- `?` → `S05`, or `S02` after Ctrl-C. A step → `T05`; a breakpoint or
  watchpoint → `T05` with no `watch:`/`hwbreak:` fields; Ctrl-C → `T02`. The
  address argument of `c`/`s` is ignored.
- `m` replies in **upper-case** hex with no length cap. A faulting read returns
  WBBR (zeros) rather than an error. `g`/`p` use lower case.
- Errors: `E01` bad checksum (sent after `-`), `E02` read, `E03` write and
  `vFlashDone` without a download, `E04` register read, `E05` register write
  (incl. bad number or value), `E06` set breakpoint (type > 4), `E07` remove breakpoint.
  `p` on a register not in the XML → `00000000` and
  `PE-ERROR: Reading Register <n> is not supported!`.
- Ctrl-C outside `c`/`s` is ignored: no reply, nothing printed. `k` gets no
  reply and changes nothing; the session ends when GDB closes the socket.
  `D` resumes the core. A session that finds the core running (after a `D`)
  still gets `S05` for `?`, `00000000` for `p` and all zeros for `g` (with
  `PE-ERROR: Warning. Can't read registers while part is running.`).
- Acks: `+` is sent for every good packet except `k`. GDB's `+`/`-` are never
  waited for, and P&E never retransmits.
- `monitor` replies are the upper-case hex of one line, sent as the reply itself
  (not `O` packets): `Command Executed successfully: <cmd>\r\n`,
  `Unrecognized Command: <cmd>\r\n`. An empty `monitor` → `E02`. Accepted:
  `reset`, `_reset` (reset + script), `step`, `stepall`, `_stepall`,
  `preserve0`-`preserve3` (3 prints a PE-ERROR), `selectcore n`, `delay n`
  (`Delaying for nmS ... ` / `Done. `), `showmmu`, `reg`, `md`, `status`, `hgo`,
  `go` (runs until a breakpoint, `Waiting for keystroke or breakpoint ...`).
  `halt`, `help`, `setpc` and anything else are unrecognised.

### USB protocol of the OpenSDA PPC firmware

Framing is in `usb/pemicro.rs` (`AA 55`/`BB 66` out, `99 66`/`88 A5` in). The
command that does the debugging is a raw JTAG bit-pump:

- `0F 69 nH nL` followed by n 5-byte tokens `[k d0 d1 d2 d3]`. Each token
  clocks k (1..16) TCK cycles. The first min(k,8) take TDI from `d2` and TMS
  from `d3`, MSB first; the rest take TDI from `d0` and TMS from `d1`.
- The reply has two TDO bytes per token, then status `EE`. For k ≤ 8 the second
  byte holds the bits LSB-aligned. For k > 8 the first byte holds the first 8
  MSB-first and the second the rest LSB-aligned.
- The probe keeps the TAP state between batches. P&E sends up to 239 tokens per
  batch, in 1280-byte frames.

Probe housekeeping: `01 0B` identity, `01 20` hardware info, `01 1D` firmware
version, `01 33 <addr32> <len16>` reads the probe MCU's memory, and `02 1D`
echoes the reply buffer. Target control: `0F 65 xx` drives the control lines
(`74` holds RESET, `7C` releases it), `0F 64` reads status (`90 90`), and
`0F 66 xx` and `0F 87 FF` are part of the reset sequence.

### e200 debug as P&E drives it (implemented in `target/pe.rs`)

- JTAGC IR is 5 bits. IDCODE is `0x39B4501D`. `0x1A` selects the e200 OnCE
  (10-bit OCMD; the OSR is captured on every IR scan, `0x209` = halted).
  `OCMD 0x011` + an empty DR update returns to the JTAGC. `0x10` reaches the
  Nexus port controller (4-bit IR), which P&E configures during reset.
- **Reset:** assert RESET, select OnCE, `ENABLE_ONCE`, NPC set-up, OCR ←
  `0x1807`, DBCR0 ← `0x80000000` (EDM), release RESET. The core halts at the
  application's first instruction (`0x01000000` here).
- **Halted:** every register and memory access executes one instruction through
  CPUSCR with GO (no EX), at PC `0xFFFFC000` and MSR `0x02000000`. The operand
  goes in WBBRlow with CTL[FFRA] and the result comes back in WBBRlow. Memory
  uses `e_lwz/e_lhz/e_lbz r31,0(r30)` and `e_ori r31` + `e_stw/e_sth/e_stb`;
  SPRs use `mfspr/mtspr r30`.
- **Debug entry** saves r29-r31, CR, CSRR0/1 and IVPR, then points IVPR at SRAM
  (`0x40000000`). It reads and clears the stop reason from OnCE `0x2F`
  (EDBSR0) and disarms DBCR0. The saved state is restored and MCSR cleared
  before the core runs.
- **Step** writes the core's own CPUSCR back with GO only. **Run** arms IAC1-4 /
  DAC1..DAC2 (one watchpoint, as an address range with DBCR2 = `0x00800000`),
  clears EDBSR0, sets OCR `0x1806`, writes CPUSCR with GO|EX, then OCR `0x1802`.
  CTL is written as `2`. After a data watchpoint (CTL[PCOFST] ≠ 0) the PC is
  backed up by PCOFST words and IR is a nop, keeping PCOFST. A step from that
  state takes two GOs: the first only runs the nop, the second runs the
  instruction at the PC, so the PC advances as it does with P&E's server.
- A watchpoint stop after `c` prints `Preset data breakpoint encountered.` and
  a line holding one space on the console.
- `meminit.l` stores all 32 GPRs with `e_stmw r0,0(r31)`, 128 bytes at a time.

### Flash programming (`vFlashErase` / `vFlashWrite` / `vFlashDone`)

What P&E does, and ours now does the same way (`target/pe.rs`):

- `vFlashErase` and `vFlashWrite` are only queued (both reply `OK`).
- `vFlashDone` with data:
  1. Reset (`CMD>RE`).
  2. Load the device's flash algorithm (`CMD>CM <FLASHALG>.pcp`, echoing its header lines).
  3. Verify each contiguous run of queued data against the device (`CMD>VC`).
     If everything already matches, it prints
     `Application verified in memory. No need to reprogram.` and stops: no erase, no programming.
  4. Otherwise erase the **whole code flash module** (`CMD>EM`): every block of
     `0xF98000`-`0x11FFFFF`, not just the ones written. A `load` therefore wipes
     anything in code flash that the ELF does not contain.
  5. Program (`CMD>PM`), verify again, and reset with the reset script (`CMD>RE`).
- `vFlashDone` after erases only prints `Warning: No data was programmed in FLASH` and changes nothing.

The C55 sequence was taken from NXP's C55 driver, which P&E downloads inside
`nxp_mpc5744p_1x32x616k_cflash.pcp` (MCR at `0xFFFE0000`):

| Step | Sequence |
|---|---|
| Set-up | SWT_SR (`0xFC050010`) ← `0xC520`, `0xD928`; SWT_CR (`0xFC050000`) ← `0xFF00000A`; MCR ← `0x8000`; LOCK0..3 ← `0xBFF3FFFF`, 0, 0, 0 |
| MCR bits | EHV `0x1`, **ERS `0x4`**, **PGM `0x10`**, PEG `0x200`, DONE `0x400`; bits `0xE000` are write-1-to-clear, so read-modify-writes mask them |
| Erase | SEL0..3 ← `0x000C0000`, `0x3F`, `0xFF`, 0 (two 16 KB, six 64 KB, eight 256 KB code blocks); `+0x100` \|= `0x80000000`; `+0x1B0` ← `0x80`; MCR \|= ERS; 32-bit interlock write of `0xFFFFFFFF` to `0xF98000`; MCR \|= EHV; wait for DONE; check PEG; clear EHV, then ERS |
| Program | per 128-byte aligned block: MCR \|= PGM; 32-bit stores of the data (the first is the interlock); MCR \|= EHV; wait for DONE; check PEG; clear EHV, then PGM |

The data-flash blocks (SEL0 bits 0, 1, 16, 17) and UTEST stay locked and are never selected.

Verification differs in method, not result. P&E computes its CRC on the
target, which takes about 15 s for all 2.4 MB of code flash. Ours reads the
flash back through Nexus3 block reads at about 26 KiB/s, so about 90 s for
2.4 MB.

## Performance

Same board, same probe, same GDB packets; `tools/bench.py` against each server
(64 KiB transfers in GDB-sized 0x200-byte packets):

| Operation | P&E v6.51 | ours | |
|---|---|---|---|
| start-up to `All Servers Running` (reset + script) | 5.8 s | 0.27 s | 21x |
| `monitor reset` | 5.0 s | 0.24 s | 21x |
| memory read, SRAM or flash | 2.5 KiB/s | 26.5 KiB/s | 10x |
| memory write, SRAM (`X`, as GDB `load` sends) | 2.6 KiB/s | 26.6 KiB/s | 10x |
| `stepi` as GDB does it (step + `g`) | 89 ms | 34 ms | 2.6x |
| `g` again while halted | 52 ms | 0.2 ms | cached |
| Ctrl-C to stop reply | 28 ms | 10 ms | 2.8x |
| GDB `load` of Hello_World into RAM | 2 KB/s | 25 KB/s | 12x |
| GDB `load` of Hello_World_PLL into flash (erase-bound) | 18 s | 11 s | 1.6x |

What the probe costs: a USB transfer has ~0.75 ms of fixed cost, and the
firmware clocks JTAG at ~19 µs per token plus ~1.5 µs per TCK (16 TCKs per
token at most). `0F 87` does not change the clock, and more than ~4 transfers
in flight overflow the probe. So the gains come from sending fewer clocks and
fewer transfers:

- **Nexus3 block access** for SRAM (read and write) and flash (read): OnCE
  `0x7C`, RWA, RWCS = `0x90C00000` (read) / `0xD0C00000` (write) `| count<<2`,
  then RWD per word, about 50 TCKs a word instead of ~430. RWD carries each
  word byte-reversed. Used only where it gives the same answer as P&E's CPU
  loads: on the MPC5744P, inside SRAM or a flash region, with the data cache
  off (L1CSR0[DCE] = 0); anything else, or a Nexus error, uses CPU loads, so
  faulting addresses still read back like P&E's.
- **Shorter debug-mode instructions**: the CPUSCR write is 128 bits unless an
  operand rides in WBBRlow, the read-back is the 32-bit result, and completion
  is checked on the OSR the next IR scan captures. CPU loads still pass the
  address as the operand, as P&E does, because that is what a faulting load
  returns.
- **Batching**: debug entry, resume, and step's restore + GO are each one USB
  transfer; `g` is one batch; registers are cached until the core runs.
- **`meminit.l` on the core**: the reset script's 384 KB SRAM init runs P&E's
  `e_stmw r0,0(r31)` / `e_addi r31,r31,128` loop natively (from the last
  block, stopped by IAC1), then redoes the last block, so SRAM ends up
  byte-identical to P&E's.
- **Flash program blocks** in one batch each, with the data written through
  Nexus3 (the C55 takes Nexus writes as program data and interlock).

## Deliberate differences

- Bare `monitor preserve` makes P&E's session stop answering (it logs an access
  violation). Ours replies `Error Executing Command: preserve`.
- `R` (restart) makes P&E drop the connection. Ours resets and keeps the session.
- A memory read longer than the advertised packet size (e.g. `m40000000,500`)
  is answered by both servers. In P&E it corrupts the session, so that after a
  few more packets a Ctrl-C drops the connection. Ours keeps working. GDB never
  sends such reads, and the parity scripts leave this one out.
- The example at the end of the help text names our binary and a supported
  device (`opensda-server -startserver -device=MPC5744P`). P&E's is
  `pegdbserver_console  -startserver -device=Freescale_KL2x_KL25Z128M4`.
  `run.sh` masks that line.
- `-verbose` makes ours log RSP and USB traffic on stderr. P&E prints nothing extra.
- `-interface=SIM` is ours only: an in-memory target for testing without a probe.
- During a flash load we print the same lines as P&E but the CRC-16 figures
  differ. P&E's checksum matches no standard CRC-16 (every polynomial was
  tried), and ours uses CRC-16/CCITT. P&E's
  `WARNING - Selected .PCP file has been modified` line is not printed, since
  we load no `.pcp` file.

## Not covered yet

- Multi-core devices and interfaces other than OpenSDA have not been compared
  on hardware. The GDB/MI port only reproduces P&E's error reply; no command
  that P&E accepts there has been found.
- Flash programming is implemented for the MPC5744P code flash only. Data
  flash (`0x800000`, its own P&E algorithm) and other devices reply `E03`.
