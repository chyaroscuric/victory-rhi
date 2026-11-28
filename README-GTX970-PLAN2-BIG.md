# foxhound on a 4 GB card and 16 GB of RAM: plan 2, the larger changes

Branch `gtx970`. [Plan 1](README-GTX970-PLAN1-SMALL.md) has the machine, the measurements and the small fixes; this
plan is what remains once those are in. Each item here changes how the layer moves memory or records work, so each
goes behind a switch first, is measured, and becomes a default only when the picture and the frame time say so.

## Why plan 1 is not enough

- **RAM:** the title's own memory (about 3 GB of heaps plus its page pool, about 6 to 7 GB in all) cannot shrink.
  On 16 GB the layer must fit in what is left with Windows; today it holds 6 to 7 GB of its own, most of it copies
  of title memory.
- **Video memory:** after plan 1 the card should hold textures at a quarter size and no idle reserve, but the
  layer's copies of title buffers and the windows the card reads still compete with the title's own targets.
- **Card time:** about 190 ms a frame that neither the render scale, the visual settings, nor taking every full
  barrier out (`VICTORY_BARRIER_TEST=both`, measurement only) changed. Per-command timing gives the title's own
  commands about 116 ms; the rest is the layer's own passes and the card waiting. Part of it is very likely the
  card reading title memory over PCIe (the windows below).

## Change 1: the card reads title memory in place (no windows)

**Now.** Title memory the card reads (vertex, index and constant data in the title's own allocator; 1.6 to 1.9 GB
in 4 MiB "windows outside buffers") is copied into memory of ours that the card can read: a host copy per window,
kept up to date by write watching and refreshes before each submission. The copy costs RAM (about 1.65 GB private),
CPU time (watching, refreshing) and, when the card reads it over the bus, card time.

**Change.** D3D12 can make a heap over memory the process already has: `ID3D12Device3::OpenExistingHeapFromAddress`
(Windows 10 1709 and later, every D3D12 driver). A placed buffer in such a heap is the title's own pages: no copy,
nothing to refresh, writes of the title's CPU are seen by the card as they are (the memory is the same).

- **Where:** `crates/victory-gpu/src/shadow.rs` (windows), the place a window's host copy is made and the refresh
  path that keeps it; the buffer views that point into windows (descriptors in `descriptor.rs`).
- **Rules to respect:**
  - The address and size must be aligned to the allocation granularity (64 KiB); a window is 1 or 4 MiB on a 1 MiB or
    4 MiB grid, so the grid already fits.
  - The memory must stay committed while the heap lives: the title's page pool is a reserved section committed on
    demand (`xmem.rs`); a heap over it holds pages the title may decommit. The heap is made only over committed
    ranges and let go (after the card is done with it) when the title frees them; the layer already tracks the
    title's frees for its windows.
  - The heap is CPU memory read over PCIe (write-back, cached for the CPU); on a card with no room that is the case
    today anyway, but a window kept on the card (`VICTORY_CARD_WINDOWS_MB`) stays faster for reads the card makes
    often. Both stay possible: in place by default on small cards, copies on the card for the hottest windows when
    there is room.
  - What shaders write into a window would land in title memory at once, which is what the console does; today the
    layer compares and copies back. Windows shaders write are rare (the log's "0.0 MB compared in 0 ranges of
    windows"); a window a shader writes keeps the copy path.
- **Gain:** about 1.6 GB of RAM, the write watching and refreshes of those ranges (CPU per frame), and no copies
  through the bus before submissions.
- **Risk:** driver support for the heap type on Maxwell under Windows 10 (to test first in a small program, as the
  pipeline replay was: `OpenExistingHeapFromAddress`, a placed buffer, a shader read); title memory freed while the
  card still reads it (the fence that guards windows today guards the heaps).

### Result of the test program (2026-11-28): not usable for the windows

A standalone test on this machine (GTX 970, driver as installed, Agility SDK 1.606, Windows 10 22H2):

| Case | Result |
|---|---|
| `VirtualAlloc`-ed region (64 KiB to 256 MiB), heap at its base, placed buffer, shader read, CPU write then read again with no copy | works |
| Placed buffer needs `D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER` (else `E_INVALIDARG`); UAV flag accepted too; offsets of views as usual | works |
| A committed range inside a larger reservation; an address inside a committed region; a partly committed region | `E_INVALIDARG` |
| A view of a `SEC_RESERVE` section, committed in part, heap over the committed part | `E_INVALIDARG` |
| The base of a whole view (`SEC_COMMIT`, or `SEC_RESERVE` committed whole) | works |
| Decommit or `PAGE_NOACCESS` while the heap lives | refused (pages pinned) |

Heap properties: `CUSTOM`, write-back, pool L0, flags `SHARED | SHARED_CROSS_ADAPTER | CREATE_NOT_ZEROED`, the size
of the whole region. Streaming reads from a shader, 256 MiB: video memory about 102 GB/s, an upload heap 12.4 GB/s,
the existing-memory heap **3.1 GB/s**.

Two things end change 1 as planned:

- The title's memory is a reserved section committed on demand and viewed more than once (`xmem.rs`); a heap can
  only cover a whole committed region from its base, so a window cannot be wrapped where it lies.
- The card reads such a heap four times slower than the upload-type memory the window copies are in now. The RAM
  would be saved at the cost of card time, which is the limit already.

What could still use it: memory the layer itself allocates whole (its own buffers, not title memory), where pinning
and the slower reads do not matter. Not a priority.

## Change 2: the write-combined pools and the process heap

- **Write-combined buffers shared with the card:** 4.7 GB committed, about 1 GB resident. Commit charge counts
  against the page file even when not resident, and on 16 GB (a commit limit of 30 GB) the title, the layer and
  Windows already commit most of it. Pools made ahead (`ahead.rs`, title buffer copies' CPU sides, 101 blocks of
  32 MB) are sized by the budget instead of by count, and given back when idle.
- **Process heap:** 1.9 GB in 1.1 million blocks. A census by size and caller (diagnostics: a counting allocator
  behind `VICTORY_HEAP_CENSUS`) finds the holders; the likely ones are descriptor records and the views kept per
  heap page. Small records go into slabs; big ones (blocks of 32 MiB and more, 79 of them) are found and sized.

## Change 3: emulated mesh draws recorded in groups

**Now.** Maxwell has no mesh shaders. Each mesh execution is clamped by a pass of ours (a dispatch between two full
UAV barriers), then for each record a compute dispatch writes the vertices into a scratch buffer, a full UAV barrier,
and a draw reads them (`execute_mesh_emulated`, `crates/victory-gpu/src/draw.rs`). Every record writes the scratch
from its start, so records cannot overlap: at least 544 executions a frame, about four drains each.

**Change.**

- The scratch is split into slices; consecutive records (and executions) take the next slice, so a dispatch does
  not wait for the previous draw (two slices alternate: by the time record `i + 1` is dispatched, the barrier of
  record `i` has drained record `i - 1`).
- Consecutive emulated executions of the same pipeline are held back (as `indirect/merge.rs` holds indirect runs)
  and recorded as all dispatches, one barrier, all draws.
- Their clamps join the indirect batch (`indirect/batch.rs`, a job kind for 28-byte mesh records) instead of a pass
  each.
- **Caveat measured first:** taking every full barrier out did not change the card's time in the opening, so this is
  done after change 1 and a new measurement, and only if the card's time is then still bound by these drains.

## Change 4: the CPU and the card in step instead of in turn

Once a frame the submitting thread waits about 130 ms for the card ("title memory read" settles): the title reads
something the card wrote, so the CPU waits for all submissions before it. The card and the CPU then work in turn, not
side by side. The settle is found (which range, which reader: the log names it with `VICTORY_SETTLE_TRACE`-style
diagnostics) and, if it is a range the title reads only to check a result (occlusion, GPU culling counts), answered
from the previous frame's copy, as the console's latency would allow. Expected: the frame time becomes the larger of
CPU and card time instead of nearly their sum.

## Change 5: textures streamed by distance, not only by room

With plan 1's quarter-size textures the card has room for most of the title's textures, but the queue still uploads
in the order slots are seen. The title's own streaming priorities (the distance and screen size it asks levels for)
are visible in which levels it maps; the queue follows them so near models get their detail first and far ones
stay at their small levels.

## Order

1. ~~Change 1~~: the test program showed it cannot wrap the title's memory and reads 4x slower (above).
2. Change 2: the census, then the pools.
3. A new card-time measurement; change 3 if the drains matter then.
4. Change 4.
5. Change 5.

What decides each step: the benchmark from the save past the opening, with the measures plan 1 lists (frame time
median and 10th percentile, frames over 1 s, card memory and texture room, title textures without a host copy,
private and resident RAM, page faults), and captures for the picture.

## Tried and dropped (2026-11-28)

- **The title's memory pool budgets** (table at RVA `0x6186250`: two rows, Series S then X, a total and nine pool
  sizes; Series S 1,162 / 0 / 1,277 / 0 / 194 / 258 / 568 / 4,722 / 391 MiB). Pools 0 to 5 that are not empty are
  committed up front (2 MiB pages: commit charge at once, RAM only as the title touches them); 6 to 8 are only
  recorded. A byte-checked patch scaled them (`VICTORY_POOL_BUDGET_MB`): at 4,096 MiB the title stopped after 31 s,
  at 6,144 MiB after 10 s, both on its own break (`int3` at `0x22106E0`, called from its out-of-memory path at
  `0x2219650`). The pools hold what the title loads with no room to spare; and since they take RAM only where
  touched, they were not the RAM it was after. The patch is kept outside the branch.
- **Ray-tracing heaps:** none found that only ray tracing uses. The BVH builder object is made unconditionally;
  the Series S/X sizes found near it (1.08 GiB, 3.88 GiB and others) are streaming-pressure limits compared with
  use, not allocations.
- **Change 5 (textures by distance):** the title already streams by distance and maps the levels it wants, and
  the texture queue uploads what draws use, with levels on demand following the title's mapping. Dropped.
- **Half-size textures** (plan 1, fix 4): more textures fit, but no gain; see plan 1.
