# Replacing the title's renderer backend, one function at a time

The layer emulates the console's D3D12.X and memory at the lowest level, and pays for the title's unified-memory
habits there (see [rhi-map.md](rhi-map.md), section 1). This plan moves the boundary up step by step: functions of
the title's backend are replaced by ours, each one on its own, behind its own switch, checked against the
original before it is trusted. Nothing is rewritten in one go; at every step the game must run as before.

## Principles

1. **One function, one switch.** `VICTORY_HOOK_<NAME>=0|1|check`. `0` leaves the title's code alone, `1` runs ours,
   `check` runs both where that is possible and logs every difference. A hook becomes a default only after runs
   with `check` show no difference and runs with `1` show no picture or stability change.
2. **Byte-checked, build-locked.** Each hook names the bytes it expects at its site (as `render_scale.rs` does);
   another build, or bytes already changed, leaves the title alone and says so.
3. **Leaf functions first, then up.** Start where the title's function has a small, clear contract (inputs,
   outputs, no hidden state), and climb toward the callers only when the leaves below are ours.
4. **Measure every step.** The same opening benchmark (median and 10th-percentile frame, frames over 1 s, RAM,
   page faults), the captures compared by eye and by difference, and the frame replay (`docs/replay.md`) for a
   frame-exact comparison of what reaches the card with and without the hook.
5. **Notes, not guesses.** What each replaced function does is written in [rhi-map.md](rhi-map.md) before it is
   replaced, and the hook's doc comment says what was checked.

## Step 0: the hook framework

- **Where:** the crate `crates/victory-rhi/` (title-specific: RVAs, byte checks, models; depends on `victory-gpu`, never the
  reverse; see its README) for the replacements, installed by `victory_rhi::install_hooks` from
  `apps/victory/src/run.rs` after the image is mapped and before the title runs (where `visual::install` and
  `render_scale::install` run today).
- **Kinds of hooks:**
  - *Replace:* the function's first bytes become an absolute jump (`mov rax, imm64; jmp rax`, 12 bytes) to our
    `extern "win64"` function. Used where ours does all the function did.
  - *Wrap:* a small stub made at install time runs ours, then the title's displaced first instructions, then jumps
    back into the title's function. Needs the displaced instructions to be position-independent; the installer
    checks this with a table of known instruction bytes for each site (no general disassembler).
  - *Branch:* one branch inside a function goes to us (for functions where only one path matters).
- **Calling the layer's own objects from a hook:** the title's device and lists are the layer's objects, so a hook
  that needs the device calls the layer directly, not through the title's vtable.
- **Counters:** every hook counts its calls; the counts go into the existing summary lines (every ~5 s).
- **Check mode:** for functions with a result we can compute ourselves, `check` runs the title's function, runs ours
  into a scratch place, and compares.
- **Shadow mode (built):** the title's function always runs, through a trampoline (its first instructions, listed by
  hand per site and checked against a whitelist of position-independent forms, copied to an executable stub that
  jumps back into the rest). A wrapper with the function's signature calls it with a thread-local log of device calls
  open (the layer's device methods for views, samplers and descriptor copies append what they were called with, then
  work as always), runs our model on the same inputs into a second log, and compares; a mismatch is printed (first 8
  per function, `VICTORY_SHADOW_LOG=<n>`), then counted. `VICTORY_HOOK_<NAME>=check` per function,
  `VICTORY_HOOK_SHADOW_ALL=1` for the whole batch (`victory-rhi/src/batch.rs`); the summary has a `shadow, since the start:` line
  with calls, matches, mismatches and skipped cases per function. Functions that pop free lists or write shared state
  are shadowed by taking their result (the handle) as an input.
  Batch 2 (`victory-rhi/src/batch2.rs`) adds *snapshot shadowing* (`victory-rhi/src/snap.rs`): the regions a function writes are copied before
  the call and compared with what ours expects. Batch 3 (`victory-rhi/src/batch3.rs`) adds the *list-call log* (the layer's
  command-list methods note slot, list and arguments, with the contents of constants, views and barrier groups) next to the
  device log, and models that read the memory they write through the snapshot (`Mem`) so that a model can call another model
  (a dispatch wrapper flushes first). `VICTORY_HOOK_SHADOW_ALL=1` turns on all three batches; the summary has `shadow`,
  `shadow (batch 2)` and `shadow (batch 3)` lines. What cannot be shadowed (shared free lists, the ring and its reference
  counts, cross-thread handshakes) is written down for the replacement in rhi-map section 10.

## Step 1: the descriptor flush `0x4ECC830` (first replacement)

- **Contract** (rhi-map 6.1): `(pointer, type)`. Type 0 (CBV/SRV/UAV): write back the descriptor's cache lines
  (`clwb` over one increment). Otherwise: `CopyDescriptorsSimple(1, pointer + [0x75E7010], pointer, samplers)`
  through the device.
- **1a, pass-through:** our function does exactly this (type 0: nothing is needed on a PC, the write is coherent;
  other types: the layer's own CopyDescriptorsSimple), plus a counter. Proves the framework on a function called
  thousands of times a frame.
- **1b, notification:** type 0 also tells the layer's heap sync "the record at this index changed". In `check` mode
  the heap sync still scans as today and logs every changed record it finds that was **not** notified, which
  measures what the five table-copy paths (`0x4FD2B50`, `0x4FD2BF0`, `0x4FD2C60`, `0x555EB70`, `0x4E31BB0`) and any
  other writer still do behind our back.
- **1c, the table copies:** the same notification from those five paths (wrap hooks), until `check` finds nothing
  unnotified.
- **1d, the payoff:** the heap sync trusts the notifications and stops scanning heap pages (19-20 ms a frame of CPU
  in the opening, 240-300 changed pages and 300,000 slots looked at).

## Step 2: the constant ring

- **Now:** per-draw constants are suballocated from a ring the title carves out of physical pages it maps
  (`0x1E86440`), then copied in (`0x4D9F450` and callers); the GPU address is the ring's base plus the offset. The
  layer must copy the ring to the card and, because the ring lies in a 174 MB heap it treats as possibly written by
  shaders, it waits for the card before many fills: 120-170 ms a frame.
- **Change:** the ring is carved in host upload memory the card reads directly: the title's CPU pointers point into
  it, and the GPU base `[0x75DF138]` is the upload buffer's GPU address seen through the layer's address
  translation. Constant fills then need no copy and no wait.
- **Needs (from the third pass):** every place that uses the ring's base or its CPU-to-GPU delta, so all move
  together; the ring's size and how it is reset per frame.

## Step 3: buffer and texture creation

- **Buffers `0x6DC20`:** ours sees size and usage before the title's allocator; GPU-only buffers (no CPU writes
  after creation) are made as host resources directly, and the title gets a GPU address the layer resolves without
  a copy of title memory.
- **Textures `0x193DE10`:** the title swizzles texels on the CPU (XG, `0x16F7100`) or streams them (DirectStorage).
  First step: hook the swizzle so the layer gets linear texels and uploads them itself, skipping the copy into
  title memory; then the streamed path.
- **Release of streamed pages:** once a texture's data is on the card and the title never reads it again on the
  CPU, its title pages can be given back (`OfferVirtualMemory` / `MEM_RESET` behind a guard that reads the data
  back from the card if the title ever touches them). Up to ~1.5 GB of RAM in the opening (allocation census).

## Step 4: command recording

- **Now:** the title writes command packets inline at a put pointer; the layer sets that pointer's room to zero, so
  every inline write becomes a vtable call the layer translates (RECORDING: about 200 ms of CPU a frame over all
  threads, ~13,000 list calls).
- **Change:** give the title room again and decode the packets it writes, in batches, instead of one call at a
  time. A decoder for the inline packet formats the title uses (`0x32520`, `0x32130`, the root-argument pairs of
  `0x248C2A0`) is the work.
- Further up: the draw wrappers (`0x248CA90`, `0x248CE00`, `0x248CD20`) and the state flush (`0x248C2A0`,
  `0x248C6B0`) replaced by ours, recording host D3D12 directly with what the title meant.

## Step 5: passes and frame

With the leaves ours, whole passes can be replaced where a PC way is better than an emulated console way (the
upscale already is: FSR 4 → a stretch, or DLSS). Candidates come from the third pass's map of the frame.

## Order and what decides it

| Step | Gain | Risk | First |
|---|---|---|---|
| 0 framework + 1a pass-through | none by itself; proves the method | low | yes |
| 1b-1d descriptor notifications | ~20 ms CPU a frame, less heap watching | medium (a missed writer = stale descriptor; `check` finds them) | next |
| 2 constant ring | the 120-170 ms per-frame wait | medium-high (every user of the base must move) | after the third pass |
| 3 creation and page release | RAM (~1.5 GB) and copies | medium | in parallel with 2 |
| 4 inline packets | CPU recording time | high (packet formats) | later |

## Layer 1: descriptors

First whole-layer replacement (rhi-map 6.1, 8, 10, 11.1, 12.1). Switch `VICTORY_LAYER_DESCRIPTORS=0|1|check`
(default 0: nothing changes). Code: `victory-rhi/src/layer_descriptors.rs` (sites, free lists, writers),
`descriptor/notify.rs` (notification maps, check), `descriptor.rs` `sync_heaps` (the consumer).

### What the layer does today, and what changes

Today the heap sync (`descriptor::sync_heaps`) learns that the title changed descriptor records by write-watching
the placed shader-visible heaps (the main CBV/SRV/UAV heap, which spans A, B and the constant ring, and the visible
samplers): `Heap::written` is a `watch::Tracked`; a round takes the changed pages, reads each page's records
(in place or through the kernel), compares each 32-byte record with the one last seen (`host::Copied`), and for
the changed ones sorts them (a draw's own table: left to the draw; buffer views and placed textures: wait a few
frames; no view in a slot that shows none: nothing) and mirrors the rest (`HostHeap::mirror`). Writes through the
layer's own device methods are mirrored at once (`descriptor::mirror`) and are also seen again by the watch. RTV and
DSV heaps are not shader-visible, are not watched, and only ever change through device calls.

With the layer on, **the writers say what they wrote**: every function of the title that writes a record calls
`notify::written(addr, len)` after the write. It sets one bit per record in the map of the heap the address lies in
(one summary bit per 64 records, set after the data bit; lock-free, any thread). The sync takes the map (summary
words, then the data words they name) instead of the watch's pages, merges the records by 4 KiB page into byte
ranges, and everything after that is unchanged (read, compare with last seen, sort, mirror). The compare keeps the
sync correct for a record notified twice or for a bit set for an unchanged record. With `1` the heap is not
write-watched at all (`written` is `None`): no page protection, no faults, no page scan.

### Sites

Installed together, from `hooks::install_hooks` before the title runs. Every site's bytes are checked and every
wrapped site is planned (stub, island) first; if anything fails, nothing is patched and one line says why; if
patching fails midway the patched sites are put back.

Replaced whole (the title's code does not run), same encoding as the title: free lists, main pop `0x55AC240`
(stub `0x6DE60` jumps to it), push `0x4FB0580` (thunks `0x4FB0570`, `0x108670`); RTV `0x2474350` / `0x47C960`; DSV
`0x24743C0` / `0x56C2F20`. Head = index | tag << 32, a free slot's first dword is the next index, `0xFFFFFFFF` ends,
a pop keeps the tag (compare and swap), a push writes the old head's index into the slot and advances the tag, an
empty pop stores 0; any thread. The main push notifies the slot's first dword (the sync makes a freed slot's host
view null, as it did when the watch saw the page). Also replaced: the flush `0x4ECC830` (the earlier replacement
plus the notification), and the four creation wrappers that are one device call and a flush (`0x164EE0` slot
`0x90`, `0x4ECC800` slot `0x230`, `0x16475F0` slot `0x98` with no counter, `0x12B9800` slot `0x1E8` then flush
type 1), calling the same slot of the same device object as the title.

Wrapped (the title's function runs through its trampoline, our wrapper then notifies what it wrote; each was
shadow-checked over hundreds of millions of calls, and re-modelling their bodies would only add risk): RTV and DSV
creation `0xCC2960`, `0x14A6940` (they pop through the replaced free lists), the placed buffer SRVs `0x4D9DCE0`,
`0x4E32500` (handle `[L + idx*32 + 0x1FA20 + 0x18]`), the CBV records `0x4DA8E70`, `0x4E6D0A0` (handle `[rec +
0x38]`), the scratch SRV copy `0x4E31BB0` (destination in the owner's table), the table copies `0x4FD2B50`,
`0x4FD2BF0`, `0x4FD2C60`, `0x555EB70` (destination `table + index * increment`), and the ring-table fills
`0x4D9EFC0`, `0x4EEC8D0` (their only callers are the two flushes; the description's three counts of packed dwords
name the records, `((packed >> 16) & 0x3FF) * 32` into the ring block; they copy with ymm and call no device).

Not replaced in this step: ring allocation (`0x2484AA0`, `0x4D9F3E0` and the rest of rhi-map 11.2), the init and
shutdown blocks (`0x2478440`, `0x248B570`), heap object creation. Writers outside the list are not notified:
`0x4D9F200`, `0x4D9F510`, `0x4EECB40`, `0x4EECCB0` (ring copy plus a view, which go through device methods and are
mirrored by them), `0x2490080`, `0x2481CA0`, `0x2478440`. With `1` those records are still mirrored by the device
call; `check` counts them as "device-only".

The descriptor bytes stay in title memory as they are, `[device + 0x18]` stays non-zero, and a handle is still a
CPU pointer.

### Check mode

`check` installs the same hooks, keeps the write watch and the old sync, and takes the notification maps too. The
mirroring is the old path's alone. Each round the records the watch's compare finds changed are held for one
round, then judged against the notifications of that round and the one before (a write can be seen by the watch
before its notification arrives): notified; or written by one of the layer's own device methods (marked in a
second map by `descriptor::mirror`), which the layer mirrors itself; or neither, an escaped writer. The first 24
escaped records are printed (address, heap, offset, record index), all are counted.

### Counters (frame line, `layer 1, descriptors ...`)

Notifications per frame (and those outside the watched heaps: RTV/DSV, sampler staging), records synced from
notifications, heap pages no longer write-watched (gauge), and in check mode per frame the changes notified,
device-only and unnotified, plus totals since the start. The `hooks` summary adds pops, empty pops, pushes and
calls of wrapped writers.

### Run

`VICTORY_LAYER_DESCRIPTORS=1` (replace, no watching), `VICTORY_LAYER_DESCRIPTORS=check` (measure what escapes).
Leave `VICTORY_HOOK_DESCRIPTOR_FLUSH` and the shadow switches off with it (their sites are taken). Unchanged knobs
still apply (`VICTORY_HEAP_SYNC*`, `VICTORY_SYNC_IN_PLACE`). The step is done when `check` shows no unnotified
changes over the opening and a world run; then `1` is compared with `0` on the benchmark and the frame replay.

### First check run (opening) and what it led to

The first `check` run: 58,751 notifications a frame, 13,738 unnotified changes a frame (5.8 million since the start),
all printed samples at the lowest records because the list was sorted. Reading: the free-list build `0x555E340` and
the init `0x2478440` write thousands of records once (327,000 in the first rounds) with no hooked writer, and
something writes 5 records a frame from the start. Added: `0x2478440` is wrapped, and when it returns regions A and B
of the main heap are told written once; check samples are now spread over each round's escaped records with their 32
bytes, the frame line has the escaped records by first dword (layer view, zero, small number, other) and by 4096-record
bucket, the notifications outside the watched heaps by writer, and the first outside addresses are printed once per MiB.
