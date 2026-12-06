#!/usr/bin/env python3
"""analyze_timing.py - timing report for one run of led_blink_sil.

  ./led_sil > run.csv
  ./analyze_timing.py run.csv

Columns of run.csv: t_ms (wall clock, ms), tick (FreeRTOS tick), signal, value.
  signal = red | green | blue   value = 1 (on) or 0 (off)   an LED edge
  signal = sample               value = pin bits (red 1, green 2, blue 4)
  signal = red_rate             value = new rate (a parameter change)

Two time bases are checked:
  tick domain  - the half-period the program produced, counted in ticks
  wall domain  - the same half-period in milliseconds of the host clock
"""
import csv
import statistics
import sys

LEDS = ("red", "green", "blue")
START_RATE = {"red": 250, "green": 500, "blue": 1000}   # ticks, as in main.c
PIN_BIT = {"red": 1, "green": 2, "blue": 4}


def main(path):
    rate = {c: [(-1, START_RATE[c])] for c in LEDS}     # (tick, rate) history
    edges = {c: [] for c in LEDS}                       # (tick, t_ms)
    samples = []                                        # (tick, t_ms, bits)
    changes = []                                        # ticks of parameter changes

    with open(path, newline="") as f:
        for row in csv.DictReader(f):
            tick = int(row["tick"])
            t_ms = float(row["t_ms"])
            sig = row["signal"]
            if sig in LEDS:
                edges[sig].append((tick, t_ms))
            elif sig == "sample":
                samples.append((tick, t_ms, int(row["value"])))
            elif sig.endswith("_rate"):
                rate[sig[:-5]].append((tick, int(row["value"])))
                changes.append(tick)

    # Effective length of one tick on the host clock, from the samples
    tick_ms = (samples[-1][1] - samples[0][1]) / (samples[-1][0] - samples[0][0])
    print("Effective tick length on this host: %.4f ms (nominal 1.0000 ms)" % tick_ms)
    print("Run length: %.1f ms wall clock for %d ticks"
          % (samples[-1][1], samples[-1][0]))
    print()

    def rate_at(c, tick):
        value = None
        for t, r in rate[c]:
            if t <= tick:
                value = r
        return value

    print("%-6s %8s %6s %12s %12s %14s %16s" %
          ("LED", "rate", "n", "tick mean", "tick max|e|", "wall mean ms", "cal. max|e| ms"))
    for c in LEDS:
        ev = edges[c]
        groups = {}
        for (k0, w0), (k1, w1) in zip(ev, ev[1:]):
            # skip the interval that contains a parameter change
            if any(k0 < ch <= k1 for ch in changes):
                continue
            expect = rate_at(c, k0)
            groups.setdefault(expect, []).append((k1 - k0, w1 - w0))
        for expect in sorted(groups):
            ticks = [d[0] for d in groups[expect]]
            walls = [d[1] for d in groups[expect]]
            tick_err = [abs(x - expect) for x in ticks]
            # calibrated: the expectation is the rate times the measured tick
            wall_err = [abs(w - expect * tick_ms) for w in walls]
            print("%-6s %8d %6d %12.2f %12d %14.2f %14.2f" % (
                c, expect, len(ticks), statistics.mean(ticks), max(tick_err),
                statistics.mean(walls), max(wall_err)))
    print()

    # Probe check: the sampled pin state, as the 10 ms XCP loop sees it
    print("Probe duty cycle (fraction of samples with the LED on, 1 s to end):")
    late = [s for s in samples if s[0] >= 1000]
    for c in LEDS:
        on = sum(1 for s in late if s[2] & PIN_BIT[c])
        print("  %-6s %.3f" % (c, on / len(late)))


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: analyze_timing.py run.csv")
    main(sys.argv[1])
