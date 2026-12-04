#!/usr/bin/env bash
# Capture the USB traffic of P&E's original pegdbserver_power_console while GDB
# exercises every debug operation, so the OpenSDA firmware command set can be
# mapped into crates/opensda-server/src/usb/pemicro.rs.
#
# Usage: tools/capture-pe-session.sh [app.elf]
#   With an ELF, the run also programs flash, sets a breakpoint on main and runs to it.
#
# Environment overrides:
#   PE_SERVER  path to P&E's pegdbserver_power_console
#   PE_GDB     path to powerpc-eabivle-gdb
#   PE_DEVICE  device name (default MPC5744P);  PE_PORT  probe port (default USB1)
#
# Output: captures/pe-<timestamp>.log (USB log, with ### markers for each GDB step)
#         captures/pe-<timestamp>.gdb.log (GDB remote-protocol trace)
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
PE_SERVER=${PE_SERVER:-/opt/S32PA/eclipse/plugins/com.pemicro.debug.gdbjtag.ppc_2.0.2.202005132054/lin/pegdbserver_power_console}
PE_GDB=${PE_GDB:-$(command -v powerpc-eabivle-gdb || echo /projects/mpc5744p/S32DS/build_tools/powerpc-eabivle-4_9/bin/powerpc-eabivle-gdb)}
PE_DEVICE=${PE_DEVICE:-MPC5744P}
PE_PORT=${PE_PORT:-USB1}
PORT=7224
ELF=${1:-}

[ -x "$PE_SERVER" ] || { echo "P&E server not found: $PE_SERVER" >&2; exit 1; }
[ -x "$PE_GDB" ] || { echo "GDB not found: $PE_GDB (set PE_GDB)" >&2; exit 1; }

cargo build --release --manifest-path "$ROOT/Cargo.toml" -p pe-usbshim
LIBDIR=$(mktemp -d)
trap 'kill "${SERVER_PID:-}" 2>/dev/null || true; rm -rf "$LIBDIR"' EXIT
ln -s "$ROOT/target/release/libpe_usbshim.so" "$LIBDIR/libp64-0.1.so.4"

mkdir -p "$ROOT/captures"
STAMP=$(date +%Y%m%d-%H%M%S)
LOG="$ROOT/captures/pe-$STAMP.log"
GDBLOG="$ROOT/captures/pe-$STAMP.gdb.log"
SERVER_OUT="$ROOT/captures/pe-$STAMP.server.txt"

echo "### MARK server-start" >> "$LOG"
(cd "$(dirname "$PE_SERVER")" && \
  PEUSB_MODE=mitm PEUSB_LOG="$LOG" LD_LIBRARY_PATH="$LIBDIR" \
  "$PE_SERVER" -startserver -singlesession -device="$PE_DEVICE" -interface=OPENSDA \
    -port="$PE_PORT" -serverport=$PORT -speed=5000 > "$SERVER_OUT" 2>&1) &
SERVER_PID=$!

for _ in $(seq 1 60); do
  grep -q "All Servers Running" "$SERVER_OUT" 2>/dev/null && break
  if ! kill -0 "$SERVER_PID" 2>/dev/null; then cat "$SERVER_OUT" >&2; exit 1; fi
  sleep 0.5
done
grep -q "All Servers Running" "$SERVER_OUT" || { cat "$SERVER_OUT" >&2; exit 1; }

mark() { echo "shell echo '### MARK $1' >> '$LOG'"; }
SCRIPT=$(mktemp)
{
  echo "set pagination off"
  echo "set confirm off"
  echo "set remotetimeout 60"
  echo "set mem inaccessible-by-default off"
  echo "set debug remote 1"
  echo "set logging file $GDBLOG"
  echo "set logging redirect off"
  echo "set logging enabled on"
  mark connect;        echo "target remote localhost:$PORT"
  mark preserve;       echo "monitor preserve1 0"
  echo "set architecture powerpc:vle"
  mark read-gprs;      echo "info registers"
  mark read-spr;       echo "p/x \$SRR0"
  mark write-gpr;      echo "set \$r3 = 0x12345678"
  mark write-pc;       echo "set \$pc = \$pc"
  mark read-sram;      echo "x/16wx 0x40000000"
  mark write-sram;     echo "set {int}0x40000000 = 0xA5A55A5A"
  mark read-back;      echo "x/1wx 0x40000000"
  mark read-flash;     echo "x/8wx 0x00F98000"
  mark read-periph;    echo "x/1wx 0xFC050000"
  mark stepi;          echo "stepi"
  mark stepi2;         echo "stepi"
  mark reset;          echo "monitor _reset"
  if [ -n "$ELF" ]; then
    mark load-flash;   echo "load $ELF"
    mark reset2;       echo "monitor _reset"
    mark hbreak-main;  echo "hbreak main"
    mark continue;     echo "continue"
    mark step-line;    echo "next"
    mark interrupt-setup; echo "set \$x = 0"
  fi
  mark run-and-halt
  echo "continue &"
  echo "shell sleep 1"
  echo "interrupt"
  echo "shell sleep 0.5"
  mark detach;         echo "detach"
  echo "quit"
} > "$SCRIPT"

"$PE_GDB" -q -nx -batch -x "$SCRIPT" ${ELF:+"$ELF"} || true
rm -f "$SCRIPT"
wait "$SERVER_PID" 2>/dev/null || true

echo
echo "USB capture:      $LOG"
echo "GDB packet trace: $GDBLOG"
echo "Server output:    $SERVER_OUT"
