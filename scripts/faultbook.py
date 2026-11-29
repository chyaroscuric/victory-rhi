"""Reads the books of write faults a diagnostics run writes
(`VICTORY_FAULT_BOOK=<file>`, `crates/victory-gpu/src/faultbook.rs`): what the
title's faults on guarded view memory cost, per frame, and which blocks fault
again and again.

    python -I scripts/faultbook.py <file>.0.bin [<file>.1.bin ...] [--freq HZ]
        [--exe <title exe> --base <hex> [--known <file>]]

With `--exe` (the title's own executable, read here and nowhere else) and
`--base` (the "mapped at" address of the run's log), the places that wrote
into guarded memory are grouped by the title function they lie in (its
`.pdata`); a fault outside the image (a copy routine: the title's `memcpy` is
an import) is put on the caller the record's third word names. `--known`
names functions: lines `<rva> <name>`, `#` comments (docs/rhi-map.md section
13 says which ones are the renderer backend's).

Records of 40 bytes: ticks of the performance counter, three words, the
thread, what. The counter runs at 10 MHz on the Windows versions we run on;
`--freq` says otherwise. Only the standard library is used.
"""

import argparse
import bisect
import collections
import struct
import sys

RECORD = struct.Struct("<qQQQII")
WHAT = {
    0: "frame",
    1: "fault",
    2: "taken",
    3: "known",
    4: "asked",
    5: "ours",
    6: "alias",
    7: "open",
    9: "site",
    10: "stored",
    11: "unlocked",
}


def records(path):
    data = open(path, "rb").read()
    usable = len(data) - len(data) % RECORD.size
    return [RECORD.unpack_from(data, at) for at in range(0, usable, RECORD.size)]


def spread(values):
    """p50, p90, p99, max and sum of `values`."""
    if not values:
        return "none"
    v = sorted(values)

    def q(p):
        return v[min(len(v) - 1, int(p * len(v)))]

    return "n %d, p50 %.1f, p90 %.1f, p99 %.1f, max %.1f, sum %.2f ms" % (
        len(v), q(0.5), q(0.9), q(0.99), v[-1], sum(v) / 1000)


class Title:
    """The title's functions from its `.pdata` (begin RVAs, primary function of chained entries)."""

    def __init__(self, exe, base, known):
        data = open(exe, "rb").read()
        pe = struct.unpack_from("<I", data, 0x3C)[0]
        nsec = struct.unpack_from("<H", data, pe + 6)[0]
        opt = struct.unpack_from("<H", data, pe + 20)[0]
        self.size = struct.unpack_from("<I", data, pe + 24 + 56)[0]
        secs = []
        for k in range(nsec):
            o = pe + 24 + opt + 40 * k
            vsize, va, rsize, raw = struct.unpack_from("<IIII", data, o + 8)
            secs.append((va, vsize, raw, rsize))

        def at(rva, n):
            for va, vsize, raw, rsize in secs:
                if va <= rva < va + max(vsize, rsize):
                    return data[raw + rva - va: raw + rva - va + n]
            return b"\0" * n

        exc_rva, exc_size = struct.unpack_from("<II", data, pe + 24 + 112 + 3 * 8)
        table = at(exc_rva, exc_size)
        entries = []
        for o in range(0, len(table) - 11, 12):
            b, e, u = struct.unpack_from("<III", table, o)
            if b == 0:
                continue
            primary = b
            if not u & 1:
                head = at(u, 4)
                if head[0] >> 3 & 4:  # chained: the primary entry follows the unwind codes
                    n = head[2]
                    primary = struct.unpack_from("<I", at(u + 4 + ((n + 1) & ~1) * 2, 4))[0]
            entries.append((b, e, primary))
        entries.sort()
        self.begins = [b for b, _, _ in entries]
        self.entries = entries
        self.base = base
        self.known = {}
        if known:
            for line in open(known, encoding="utf-8"):
                line = line.split("#")[0].split()
                if len(line) >= 2:
                    self.known[int(line[0], 16)] = " ".join(line[1:])

    def function(self, address):
        """The primary function's RVA for an address inside the image, or None."""
        rva = address - self.base
        if not 0 <= rva < self.size:
            return None
        k = bisect.bisect_right(self.begins, rva) - 1
        if k >= 0 and self.entries[k][0] <= rva < self.entries[k][1]:
            return self.entries[k][2]
        return -rva  # in the image, in no function with unwind data (a leaf): its own address

    def name(self, rva):
        if rva < 0:
            return "%#x (leaf)" % -rva
        return "%#x%s" % (rva, (" " + self.known[rva]) if rva in self.known else "")


def writers(rs, n_frames, title):
    """Faults by the title function that wrote."""
    sites = [r for r in rs if r[5] == 9]
    if not sites:
        print("no places recorded")
        return
    by_fn = collections.Counter()
    via_copy = collections.Counter()
    outside = 0
    for r in sites:
        f = title.function(r[1])
        if f is None:
            f = title.function(r[3])
            if f is None:
                outside += 1
                continue
            via_copy[f] += 1
        by_fn[f] += 1
    total = len(sites)
    print("writers into guarded memory: %d places a frame, %d title functions; %.1f%% through a copy outside the image, %.1f%% not tied to the title" % (
        total / n_frames, len(by_fn), 100 * sum(via_copy.values()) / total, 100 * outside / total))
    named = sum(n for f, n in by_fn.items() if f in title.known)
    if title.known:
        print("  in functions --known names: %.1f%% of the faults" % (100 * named / total))
    for f, n in by_fn.most_common(60):
        print("  %-48s %8.1f a frame%s" % (title.name(f), n / n_frames,
                                          ", %d%% via a copy" % (100 * via_copy[f] // n) if via_copy[f] else ""))


def book(path, freq, title=None):
    rs = records(path)
    print("== %s: %d records" % (path, len(rs)))
    if not rs:
        return
    us = lambda ticks: ticks * 1e6 / freq
    frames = [r for r in rs if r[5] == 0]
    n_frames = max(1, len(frames) - 1)
    if len(frames) >= 2:
        span = us(frames[-1][0] - frames[0][0]) / 1000
        print("frames: %d over %.1f ms (%.1f ms a frame)" % (len(frames), span, span / n_frames))
    counts = collections.Counter(WHAT.get(r[5], str(r[5])) for r in rs)
    print("records per frame: " + ", ".join("%s %.1f" % (k, v / n_frames) for k, v in counts.most_common()))

    # Faults opened under the lock: b = blocks opened << 32 | ns waiting; c = ns holding.
    locked = [r for r in rs if r[5] == 1]
    waits = [(r[2] & 0xFFFFFFFF) / 1000 for r in locked]
    holds = [r[3] / 1000 for r in locked]
    print("faults under the guards' lock, per frame %.1f" % (len(locked) / n_frames))
    print("  waiting for it (us): " + spread(waits))
    print("  holding it (us):     " + spread(holds))
    print("  per frame: %.2f ms waiting, %.2f ms holding" % (sum(waits) / 1000 / n_frames, sum(holds) / 1000 / n_frames))
    unlocked = [r for r in rs if r[5] == 11]
    if unlocked:
        took = [r[3] / 1000 for r in unlocked]
        print("faults without the lock (VICTORY_FAULT_UNLOCKED), per frame %.1f" % (len(unlocked) / n_frames))
        print("  in it (us): " + spread(took))
        print("  per frame: %.2f ms; other views told: %.2f a fault" % (
            sum(took) / 1000 / n_frames, sum(r[2] for r in unlocked) / len(unlocked)))
    opened = [r for r in rs if r[5] == 7]
    if opened:
        print("faults on a block another thread had opened: %.1f per frame, waited (us): %s" % (
            len(opened) / n_frames, spread([r[2] / 1000 for r in opened])))

    # By thread.
    by_thread = collections.defaultdict(lambda: [0, 0.0])
    for r in locked:
        by_thread[r[4]][0] += 1
        by_thread[r[4]][1] += ((r[2] & 0xFFFFFFFF) + r[3]) / 1e6
    for r in unlocked:
        by_thread[r[4]][0] += 1
        by_thread[r[4]][1] += r[3] / 1e6
    print("by thread (faults, ms in the lock or the unlocked open, per frame):")
    for thread, (n, ms) in sorted(by_thread.items(), key=lambda t: -t[1][1])[:12]:
        print("  %6d: %6.1f faults, %6.2f ms" % (thread, n / n_frames, ms / n_frames))

    # Blocks that fault again and again: in how many frames each faulted.
    marks = [r[0] for r in frames]
    faulted_in = collections.defaultdict(set)
    for r in locked + unlocked:
        faulted_in[r[1]].add(bisect.bisect_right(marks, r[0]))
    hist = collections.Counter(len(f) for f in faulted_in.values())
    faults_of = collections.Counter(r[1] for r in locked + unlocked)
    print("blocks that faulted: %d; by the frames they faulted in (frames: blocks, faults):" % len(faulted_in))
    for k in sorted(hist):
        blocks = [b for b, f in faulted_in.items() if len(f) == k]
        print("  %3d: %6d blocks, %7d faults" % (k, len(blocks), sum(faults_of[b] for b in blocks)))
    hot = [b for b, f in faulted_in.items() if len(f) >= n_frames * 3 // 4]
    print("blocks faulting in three frames of four or more: %d, %.1f faults a frame of %.1f" % (
        len(hot), sum(faults_of[b] for b in hot) / n_frames, (len(locked) + len(unlocked)) / n_frames))

    # From a block's taking (made read-only) to its next fault: what a longer
    # rest (VICTORY_GUARD_REST) would leave out.
    taken_at = {}
    after = []
    for r in rs:
        if r[5] == 2:
            for b in range(r[1], max(r[2], r[1] + 1)):
                taken_at[b] = r[0]
        elif r[5] in (1, 11) and r[1] in taken_at:
            after.append(us(r[0] - taken_at.pop(r[1])))
    if after:
        edges = [1000, 3000, 10000, 30000, 100000]
        cum = [sum(1 for a in after if a < e) for e in edges]
        print("from a block's taking to its next fault (us): " + spread(after))
        print("  " + ", ".join("under %d ms: %.0f%%" % (e // 1000, 100 * c / len(after)) for e, c in zip(edges, cum)))

    sites = collections.Counter(r[1] for r in rs if r[5] == 9)
    if sites:
        print("busiest places in the code (address: faults per frame): " + ", ".join(
            "%#x: %.1f" % (a, n / n_frames) for a, n in sites.most_common(10)))
    if title:
        writers(rs, n_frames, title)
    taken = sum(max(1, r[2] - r[1]) for r in rs if r[5] == 2)
    print("blocks made read-only per frame %.1f, other views made read-only %.1f, opened by ourselves %.1f" % (
        taken / n_frames, counts["alias"] / n_frames, counts["ours"] / n_frames))


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("books", nargs="+")
    parser.add_argument("--freq", type=float, default=1e7, help="ticks a second (10 MHz unless given)")
    parser.add_argument("--exe", help="the title's executable: group the places by its functions")
    parser.add_argument("--base", type=lambda v: int(v, 16), help="where the run mapped it (the log's \"mapped at\")")
    parser.add_argument("--known", help="lines <rva> <name>: functions to name")
    args = parser.parse_args()
    title = None
    if args.exe:
        if args.base is None:
            parser.error("--exe needs --base")
        title = Title(args.exe, args.base, args.known)
    for path in args.books:
        book(path, args.freq, title)
    return 0


if __name__ == "__main__":
    sys.exit(main())
