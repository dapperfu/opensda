# References: OpenSDA / P&E protocol, e200z4 OnCE, MPC5744P flash, GDB

Legend: **[S]** sourced (URL given), **[I]** inferred / recalled from memory of NXP
documents and not yet checked against the primary PDF — verify before relying on it,
**[RE]** our own reverse-engineering of `eclipse_icdppcnexus_dll.so`.

Primary documents to obtain (NXP login may be required):

| Doc | What it covers |
|---|---|
| MPC5744P Reference Manual (MPC5744PRM) — https://www.nxp.com/products/MPC574xP | JTAGC, OnCE integration, Nexus, C55FMC, memory map |
| e200z4 Power Architecture Core Reference Manual (e200z4RM) | OnCE OCMD/OSR/OCR/CPUSCR, debug registers |
| OpenSDA User's Guide (OPENSDAUG) — https://www.nxp.com/docs/en/user-guide/OPENSDAUG.pdf | OpenSDA v1 bootloader and apps |
| AN3283 — https://www.nxp.com/docs/en/application-note/AN3283.pdf | Nexus/JTAG debug + flash programming via OnCE (e200z6, same method) |
| AN4365 — https://www.nxp.com/docs/en/application-note/AN4365.pdf | MPC56xx/57xx JTAG/OnCE access |
| ST AN4035 — https://www.st.com/resource/en/application_note/an4035-flash-programming-through--nexusjtag-stmicroelectronics.pdf | Flash programming through Nexus/JTAG on e200 (SPC56, same IP) |
| MPC5744P errata — https://www.nxp.com.cn/docs/en/errata/MPC5744P_1N65H.pdf | Silicon errata (e.g. ERR008891 MCR[AEE]) |
| MPC5744P datasheet — https://mm.digikey.com/Volume0/opasdata/d220001/medias/docus/7131/MPC5744P_Datasheet.pdf | Electrical, pinout |
| GDB Remote Protocol — https://sourceware.org/gdb/current/onlinedocs/gdb.html/Remote-Protocol.html | RSP packets |
| GDB PowerPC features — https://sourceware.org/gdb/current/onlinedocs/gdb.html/PowerPC-Features.html | target XML |

## 1. OpenSDA and the P&E USB protocol

- **[S]** VID 0x1357 = P&E Microcomputer Systems (seen in Linux usb.ids/lsusb, e.g.
  https://gist.github.com/cengiz-io/913ca358432cafd3f07faf53582c151e, `1357:0503` USB-ML-12).
- **[I]** OpenSDA v1 = Kinetis K20 (MK20DX128) running the P&E bootloader; holding reset
  at power-up enumerates as a MSD "BOOTLOADER" drive; `.SDA` app files are dropped on it.
  The P&E debug app enumerates as a composite device (CDC serial + vendor debug interface).
  Documented in OPENSDAUG.
- **[I]** Common P&E PIDs: 0x0707 (OpenSDA on FRDM boards), 0x0089 range used by newer
  OpenSDA debug apps; vendor interface uses bulk EP 0x02 OUT / 0x81 IN. **[RE]** we observe
  PID 0x0089 and debug interface 2 on the DEVKIT-MPC5744P.
- **[S/negative]** No public reverse-engineering of the P&E Multilink/OpenSDA wire protocol was
  found (GitHub search, OpenOCD has no pemicro driver). P&E publishes only hardware docs:
  https://www.nxp.com/docs/en/fact-sheet/UMULTILINKFS.pdf,
  https://www.nxp.com/docs/en/supporting-information/USBMLUNIVERSALFX.pdf.
- **[I]** Related open sources worth consulting for method (not the same protocol): USBDM
  (pgo, https://github.com/podonoghue/usbdm-eclipse-makefiles-build — supports OSBDM/OSJTAG,
  has MPC/JTAG + OnCE routines), Freescale OSBDM/OSJTAG GPL firmware (bundled in old CodeWarrior),
  pyOCD/CMSIS-DAP OpenSDA v2 (different protocol, not P&E).
- **[RE]** Framing: OUT 256-byte packets `AA 55 lenHi lenLo payload…` (1280-byte variant
  `BB 66`); IN replies `99 66 lenHi lenLo` (`88 A5` for 1280). First command `01 0B` returns a
  comma-separated ID string; PPC commands = group byte `0x07` + sub-opcode. Not confirmable
  from any public source.

## 2. e200z4 OnCE / JTAG (MPC5744P)

### JTAGC
- **[S]** On MPC56xx the JTAGC IR is 5 bits and ACCESS_AUX_TAP_ONCE = 0b10001 (AN3283).
- **[S, community]** On MPC57xx (MPC5748G, MPC5744P) the JTAGC IR is **6 bits**; users report
  the 5-bit AN4365 opcodes do not work on MPC5744P
  (https://community.nxp.com/thread/476122, https://community.nxp.com/t5/MPC5xxx/I-don-nt-know-how-to-enter-debugging-mode-on-MPC5748G/td-p/652322).
  MPC5748G uses ACCESS_AUX_TAP_Z4 = 0b10_1000 (0x28).
- **[I]** MPC5744P JTAGC 6-bit opcodes: IDCODE 0x01, ACCESS_AUX_TAP_NPC 0x10,
  ACCESS_AUX_TAP_ONCE 0x11 (0b010001)… **verify in MPC5744PRM JTAGC chapter**; BYPASS = all ones.
- **[I]** JTAG IDCODE: read via IDCODE; NXP mfr ID 0x00E, part field from RM. Do not hard-code
  without the RM table.

### OCMD (10-bit, shifted during IR scan of the OnCE TAP)
- **[S]** OCMD is a 10-bit register acting as the OnCE TAP IR (AN3283).
- **[I]** Layout (MSB→LSB): `R/W(9) GO(8) EX(7) RS[6:0]`. R/W=1 read. GO=1 executes the
  instruction in CPUSCR after the DR scan; EX=1 leaves debug mode on GO.
- **[I]** OSR is shifted out on TDO during the OCMD IR scan (10 bits):
  `MCLK, ERR, CHKSTOP, RESET, HALT, STOP, DEBUG, WAIT, …` — DEBUG must be 1 before CPUSCR access.
- **[I]** Register-select (RS) codes (e200z4RM "OnCE Register Addressing"):

| RS | Register |
|---|---|
| 0x02 | JTAG ID (core) |
| 0x10 | CPUSCR (192 bits) |
| 0x11 | No register selected (bypass) |
| 0x12 | OCR |
| 0x20–0x23 | IAC1–IAC4 |
| 0x24–0x25 | DAC1–DAC2 |
| 0x26–0x27 | DVC1–DVC2 |
| 0x28–0x2B | IAC5–IAC8 |
| 0x30 | DBSR |
| 0x31–0x33 | DBCR0–DBCR2 |
| 0x34–0x36 | DBCR3, DBCR4, DBCR5/6 (check RM) |
| 0x6F | Shared Nexus control |
| 0x7C | Nexus3 access |
| 0x7E | Enable_OnCE |
| 0x7F | Bypass |

### OCR (32-bit)
- **[I]** Bits: DR (debug request, halts core), FDB (force-debug: treat `bkpt`/`se_illegal`?
  as debug entry), DMDIS (MMU disabled in debug), WKUP, I_DE. AN3283 shows writing OCR with
  DR|FDB (`0x05`) to halt.

### CPUSCR (192 bits = 6×32)
- **[I]** Order shifted (first in = LSB-first stream): **CTL, IR, PC, MSR, WBBR(high), WBBR(low)**
  per AN3283 (WBBRlow is closest to TDO). Each word LSB first.
- **[I]** CTL fields: FFRA (bit 10, use WBBRlow as rA instead of GPR), IRSTAT0-9, PCOFST
  (bits 15:12, PC offset to correct on exit), PCINV (bit 11, PC invalid), WAITING.
- **[S/I] Procedure (AN3283, AN4035):**
  1. JTAGC IR ← ACCESS_AUX_TAP_ONCE; OCMD ← Enable_OnCE if needed.
  2. Write OCR DR|FDB; poll OSR until DEBUG=1.
  3. Read CPUSCR (OCMD R/W=1, RS=0x10) and save it.
  4. Execute instruction: write CPUSCR with IR=opcode, PC=saved, CTL with FFRA=1, WBBRlow=data,
     OCMD with GO=1 EX=0. Result appears in WBBRlow on next CPUSCR read. Use `ori rX,rX,0`/
     `mtspr`/`stw`/`lwz` to move GPRs/SPRs/memory. Note: with VLE, use 32-bit VLE encodings
     (`e_ori` etc.) or set MSR appropriately.
  5. Single step: restore CPUSCR, set DBCR0[IDM,ICMP], GO=1 EX=1 → core re-enters debug.
  6. Resume: restore CPUSCR (fix PC via PCOFST/PCINV), clear OCR[DR], GO=1 EX=1.

### Nexus3 memory access (RWCS/RWA/RWD)
- **[I]** OnCE RS=0x7C selects Nexus3; then a 8-bit Nexus command `(reg_index<<1)|RW` followed
  by 32-bit data. Register indices: RWCS 0x07, RWA 0x09, RWD 0x0A.
- **[I]** RWCS fields: AC (start), RW, SZ (0=8,1=16,2=32,3=64), MAP, PR, CNT; DV/ERR status bits.
  Read: write RWA, write RWCS(AC=1,RW=0,SZ,CNT), poll RWCS DV, read RWD.
  Write: RWA, RWCS(AC=1,RW=1), RWD.
- **[I]** Nexus access works while core runs; preferred over CPUSCR for bulk memory.

### MPC5744P lockstep
- **[I]** MPC5744P has one e200z4 in delayed lockstep (checker core invisible to debugger).
  Debugger accesses only the main core; FCCU may flag lockstep faults after reset if registers/SRAM
  are uninitialised — SRAM must be ECC-initialised (64-bit writes) before reads.

## 3. MPC5744P memory map and C55 flash

- **[I]** Memory map: UTEST 0x0040_0000; data flash (EEPROM emulation) 0x0080_0000–0x0080_FFFF;
  code flash 0x0100_0000–0x0123_FFFF (2.5 MB total incl. small/medium/large blocks starting
  0x00F9_8000); SRAM 384 KB at 0x4000_0000; C55FMC registers at 0xFFFE_0000. **Verify in RM.**
- **[I]** C55FMC registers (offset): MCR 0x00, MCRA 0x04?, MCRE 0x08, LOCK0 0x10, LOCK1 0x14,
  LOCK2 0x18, LOCK3 0x1C, SEL0 0x38, SEL1 0x3C, SEL2 0x40, SEL3 0x44, ADR 0x50.
- **[I]** MCR masks (from NXP SSD driver headers): EHV 0x0001, ERS 0x0010, ESUS 0x0020,
  PGM 0x0100, PSUS 0x0200, DONE 0x0400, PEAS 0x0800, PEG 0x4000.
- **[S, community]** Sequence (https://community.nxp.com/t5/MPC5xxx/Flash-programe-in-MPC5744/m-p/690309,
  https://community.nxp.com/thread/396056):
  - Blocks are locked out of reset: clear LOCKn bits first.
  - Erase: MCR.ERS=1; set SELn bits; interlock write (any value, e.g. 0xFFFFFFFF) to an address
    in the block; MCR.EHV=1; poll DONE; check PEG; EHV=0; ERS=0.
  - Program: MCR.PGM=1; write up to 32 bytes (one page, 64-bit aligned) — first write is the
    interlock; EHV=1; poll DONE; check PEG; EHV=0; PGM=0.
- **[S]** ERR008891: false address-encode errors via MCR[AEE] (errata link above).

## 4. GDB remote protocol for powerpc:vle

- **[S]** Feature `org.gnu.gdb.power.core` required: r0–r31 (32-bit), pc, msr, cr, lr, ctr, xer.
  Optional `org.gnu.gdb.power.fpu`, `org.gnu.gdb.power.spe` (ev0h–ev31h, acc, spefscr — e200z4
  has SPE/LSP) (PowerPC-Features page above).
- **[I]** Target XML `<architecture>powerpc:vle</architecture>` makes GDB disassemble VLE;
  big-endian. Set via `qXfer:features:read`. Use `Z0`/`Z1` (IAC hardware bp; VLE software
  bp = `se_illegal` 0x0000 or `bkpt`), `Z2-4` via DAC.
- **[I]** Minimal packets: `qSupported`, `?`, `g/G`, `p/P`, `m/M`, `X`, `c`, `s`, `vCont`,
  `qXfer:memory-map:read` (to declare flash so GDB uses `vFlashErase/Write/Done`), `D`, `k`.
