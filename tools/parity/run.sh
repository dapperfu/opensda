#!/usr/bin/env bash
# Hardware verification for opensda-server (and optional dual-server diffs).
#
# Usage: tools/parity/run.sh [check...]      (default: cli handshake core monitor edge gdb)
#   checks: cli handshake core monitor edge gdb ramload flashload
#
#   ramload    RAM_ELF=<program linked for SRAM>: GDB `load`, run to `main`, step
#   flashload  FLASH_ELF=<program linked for flash>: the same into code flash.
#              Opt-in only: a flash load erases the whole code flash.
#              For a real erase/program cycle the board must not already hold
#              FLASH_ELF when the first server under test programs it.
#
# Each RSP check starts one server on the probe, replays tools/parity/<check>.rsp
# with tools/rsp-probe.py, stops it, does the same with the other server, then
# diffs the GDB transcripts and the console output (install paths, port
# numbers and the example line of the help text normalised). `cli` compares the non-connecting command lines; `gdb`
# drives a real powerpc-eabivle-gdb through gdb-session.gdb.
#
# Environment:
#   PE_DIR    S32DS pegdbserver directory (default /usr/local/s32ds-power-linux/pegdbserver)
#   PE_GDB    powerpc-eabivle-gdb (default: next to PE_DIR)
#   OURS      opensda-server binary (default target/release/opensda-server)
#   OUT       output directory (default captures/parity-<timestamp>)
#   PEUSB=1   also record USB traffic with tools/pe-usbshim (MITM)
#   RAM_ELF, FLASH_ELF  programs for ramload / flashload (need a `main` symbol)
#
# Needs a DEVKIT-MPC5744P on the probe. The S32DS server binary is copied to a
# temporary directory because that install ships it without the execute bit.
set -uo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
HERE="$ROOT/tools/parity"
PE_DIR=${PE_DIR:-/usr/local/s32ds-power-linux/pegdbserver}
PE_GDB=${PE_GDB:-$(dirname "$PE_DIR")/powerpc-eabivle-4_9/bin/powerpc-eabivle-gdb}
OURS=${OURS:-$ROOT/target/release/opensda-server}
OUT=${OUT:-$ROOT/captures/parity-$(date +%Y%m%d-%H%M%S)}
PORT=7300
# Process names (truncated to 15 characters by the kernel) of both servers under test.
PROCS='pegdbserver_pow|opensda-server'
CHECKS=("$@")
[ ${#CHECKS[@]} -eq 0 ] && CHECKS=(cli handshake core monitor edge gdb)

mkdir -p "$OUT"
WORK=$(mktemp -d)
trap 'pkill -9 -x "$PROCS" 2>/dev/null; rm -rf "$WORK"' EXIT
cp -a "$PE_DIR" "$WORK/pe"
chmod +x "$WORK/pe/pegdbserver_power_console"
PE="$WORK/pe/pegdbserver_power_console"
[ -x "$OURS" ] || cargo build --release --manifest-path "$ROOT/Cargo.toml" -p opensda-server
if [ "${PEUSB:-0}" = 1 ]; then
    cargo build --release --manifest-path "$ROOT/Cargo.toml" -p pe-usbshim
    mkdir -p "$WORK/shim"
    ln -s "$ROOT/target/release/libpe_usbshim.so" "$WORK/shim/libp64-0.1.so.4"
fi

norm() {
    sed -E 's#/[^ ()]*/gdi/#<DIR>/gdi/#g; s/127\.0\.0\.1:[0-9]+/127.0.0.1:PORT/g; s/-serverport=[0-9]+/-serverport=PORT/; s/^(pegdbserver_console|opensda-server) +-startserver -device=[A-Za-z0-9_]+$/<example>/' "$1" |
        grep -v 'Terminating via SIGTERM'
}

# start WHO NAME -> runs the server in the background, waits for "All Servers Running"
start() {
    local who=$1 name=$2 bin env=()
    if pgrep -x "$PROCS" >/dev/null; then
        echo "another server is using the probe" >&2
        exit 1
    fi
    if [ "$who" = pe ]; then
        bin=$PE
        [ "${PEUSB:-0}" = 1 ] && env=(PEUSB_MODE=mitm PEUSB_LOG="$OUT/$name.usb.log" LD_LIBRARY_PATH="$WORK/shim")
    else
        bin=$OURS
    fi
    (cd "$(dirname "$bin")" && exec env "${env[@]}" "$bin" -startserver -singlesession -device=MPC5744P \
        -interface=OPENSDA -port=USB1 -serverport=$PORT >"$OUT/$name.$who.console" 2>&1) &
    SERVER=$!
    for _ in $(seq 1 120); do
        grep -q "All Servers Running" "$OUT/$name.$who.console" 2>/dev/null && return 0
        kill -0 $SERVER 2>/dev/null || break
        sleep 0.5
    done
    echo "$who server did not start; see $OUT/$name.$who.console" >&2
    return 1
}

# stop: the other server needs a moment to print "Target Disconnected." and ignores SIGTERM.
stop() {
    for _ in $(seq 1 10); do kill -0 $SERVER 2>/dev/null || break; sleep 0.5; done
    kill -9 $SERVER 2>/dev/null
    wait $SERVER 2>/dev/null
    sleep 1
}

FAIL=0
report() {
    if diff -q "$2" "$3" >/dev/null; then
        echo "SAME  $1"
    else
        echo "DIFF  $1"
        diff "$2" "$3" | head -20
        FAIL=1
    fi
}

check_rsp() {
    local name=$1 mark=()
    [ "${PEUSB:-0}" = 1 ] && mark=(--mark "$OUT/$name.usb.log")
    for who in pe ours; do
        start $who "$name" || { FAIL=1; return; }
        [ $who = ours ] && mark=()
        python3 "$ROOT/tools/rsp-probe.py" --timeout 15 "${mark[@]}" $PORT "$HERE/$name.rsp" "$OUT/$name.$who.rsp"
        stop
    done
    report "$name (GDB transcript)" "$OUT/$name.pe.rsp" "$OUT/$name.ours.rsp"
    report "$name (console)" <(norm "$OUT/$name.pe.console") <(norm "$OUT/$name.ours.console")
}

check_cli() {
    local cases=(
        "" "-help" "-devicelist" "-DEVICELIST" "-showhardware" "-frob -devicelist" "-help -devicelist"
        "-device=MPC5744P" "-startserver" "-startserver -device=FOO" "-startserver -device=NXP_MPC5744P"
        "-startserver -device=MPC5744P -interface=FOO" "-startserver -device=MPC5744P -serverport=abc"
        "-configfile=/nonexistent.ini -devicelist"
    )
    local i=0
    for c in "${cases[@]}"; do
        i=$((i + 1))
        for who in pe ours; do
            local bin=$PE
            [ $who = ours ] && bin=$OURS
            # shellcheck disable=SC2086
            (cd "$(dirname "$bin")" && timeout 30 "$bin" $c >"$OUT/cli$i.$who" 2>&1; echo "exit $?" >>"$OUT/cli$i.$who")
        done
        report "cli: '$c'" <(norm "$OUT/cli$i.pe") <(norm "$OUT/cli$i.ours")
    done
}

setup_gdb() {
    if ! "$PE_GDB" --version >/dev/null 2>&1; then
        # The bundled GDB is 32-bit and wants ncurses 5; ncurses 6 works.
        mkdir -p "$WORK/compat"
        ln -sf /usr/lib/i386-linux-gnu/libncurses.so.6 "$WORK/compat/libncurses.so.5"
        ln -sf /usr/lib/i386-linux-gnu/libtinfo.so.6 "$WORK/compat/libtinfo.so.5"
        export LD_LIBRARY_PATH="$WORK/compat${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    fi
}

check_gdb() {
    setup_gdb
    sed "s/@PORT@/$PORT/" "$HERE/gdb-session.gdb" >"$WORK/session.gdb"
    for who in pe ours; do
        start $who gdb || { FAIL=1; return; }
        "$PE_GDB" -q -nx -batch -x "$WORK/session.gdb" >"$OUT/gdb.$who.out" 2>&1
        stop
    done
    report "gdb (GDB output)" "$OUT/gdb.pe.out" "$OUT/gdb.ours.out"
    report "gdb (console)" <(norm "$OUT/gdb.pe.console") <(norm "$OUT/gdb.ours.console")
}

# GDB `load` of ELF, run to main, two steps; compares output after the load,
# the RSP packets (via tools/rsp-mitm.py) and the console.
check_load() {
    local name=$1 elf=$2
    if [ -z "$elf" ]; then
        echo "SKIP  $name (set $(echo "${name%load}" | tr a-z A-Z)_ELF; see the header of this script)"
        return
    fi
    setup_gdb
    cat >"$WORK/$name.gdb" <<G
set pagination off
set confirm off
set height 0
set remotetimeout 120
target remote localhost:$((PORT - 1))
load
info registers pc
hbreak main
continue
info registers pc
x/2i \$pc
stepi
stepi
info registers pc r1 lr
delete
detach
quit
G
    for who in pe ours; do
        start $who "$name" || { FAIL=1; return; }
        python3 "$ROOT/tools/rsp-mitm.py" $((PORT - 1)) $PORT "$OUT/$name.$who.rsplog" --once >/dev/null &
        local px=$!
        sleep 0.5
        "$PE_GDB" -q -nx -batch -x "$WORK/$name.gdb" "$elf" >"$OUT/$name.$who.gdb" 2>&1
        stop
        kill $px 2>/dev/null
        wait $px 2>/dev/null
        sed -n '/Transfer rate/,$p' "$OUT/$name.$who.gdb" | grep -v 'Transfer rate' >"$OUT/$name.$who.after"
        sed -E 's/^ *[0-9.]+ //' "$OUT/$name.$who.rsplog" >"$OUT/$name.$who.packets"
    done
    report "$name (GDB output after load)" "$OUT/$name.pe.after" "$OUT/$name.ours.after"
    report "$name (RSP packets)" "$OUT/$name.pe.packets" "$OUT/$name.ours.packets"
    # CRC-16 figures and the .pcp integrity warning are not bit-identical across servers.
    local mask='s/CRC-16=\$[0-9A-F]+/CRC-16=$CRC/; s/File = \$[0-9A-F]+, Device = \$[0-9A-F]+/File = $CRC, Device = $CRC/; s#^Command Line :.*#Command Line :<cmd>#; /^WARNING - Selected .PCP file has been modified/d'
    report "$name (console)" <(norm "$OUT/$name.pe.console" | sed -E "$mask") <(norm "$OUT/$name.ours.console" | sed -E "$mask")
}

for c in "${CHECKS[@]}"; do
    case $c in
        cli) check_cli ;;
        gdb) check_gdb ;;
        ramload) check_load ramload "${RAM_ELF:-}" ;;
        flashload) check_load flashload "${FLASH_ELF:-}" ;;
        *) check_rsp "$c" ;;
    esac
done
echo "results in $OUT"
exit $FAIL
