# foxhound on a 4 GB card and 16 GB of RAM: plan 1, the small fixes

Branch `gtx970`. Test machine: GTX 970 (Maxwell, 4 GB, a budget of about 3.3 GB), i7-4770 (4 cores / 8
threads), 16 GB of RAM, Windows 10 22H2. foxhound was tuned on an RTX 4070 SUPER (12 GB) with 32 GB of RAM; many of
its sizes are fixed numbers that fit that machine and not this one. This plan collects the fixes that are small,
local and low in risk. [Plan 2](README-GTX970-PLAN2-BIG.md) holds the larger changes.

## Where things stand (2026-11-28)

What already runs on this machine (commits on `gtx970`):

| Commit | What |
|---|---|
| `30438d1` | D3D12 Agility SDK exports; mesh shaders emulated (compute + vertex shader); per-vertex attributes read without `attributeAtVertex` (Maxwell has no barycentrics, and D3D12 refused every pipeline whose pixel shader used it) |
| `3120ca7` | The title's FSR 4 (an INT8 network, ~200 ms a frame without DP4A) replaced by a bilinear stretch when DLSS is not serving |
| `1615746` | `VICTORY_VISUALSETTINGS` (settings override), `VICTORY_RENDER_SCALE` (Series S scene size), jitter phase count answered 1 under the stretch |

Measured in the opening (Series S, launcher switches, `VICTORY_RENDER_SCALE=0.5`): median about 250 ms a frame
(4 fps), with stalls of 1 to 12 s. The game's world advances a fixed step per frame, so at 4 fps it runs at about 13 %
of real time and looks nearly still.

Switches used for every measurement here (the launcher's set, `scripts/play-foxhound.ps1`, plus):

```
VICTORY_TEXTURE_POOL=0 VICTORY_LEVELS_ON_DEMAND=1 VICTORY_RENDER_SCALE=0.5
VICTORY_POKE=71b6330:1            # diagnostics builds: the title's hang watchdog kept off
VICTORY_WINDOW_KB=1024 VICTORY_WINDOW_TAILS=1 VICTORY_BUFFERS_AHEAD=1024   # less RAM (see below)
```

## What fills the memory

### Video memory (one run at 960x540, last world block)

| Holder | MB |
|---|---|
| Title textures with a host copy (4,777 of them) | ~790 |
| Render targets and other surfaces the host draws into (730) | ~1,200 |
| Everything else (card copies of title buffers, depth twins, mesh-emulation scratch, buffers made ahead, pipelines, swap chain) | ~1,600 |
| **In use** | **~3,580 of a 3,336 budget** |

4,362 title textures (4.1 GB of title memory) never got a host copy, and the log counts more than 5,000 passes of the
texture queue that made none "for lack of room". That is the late pop-in: models appear 10 to 15 s after a scene
starts, or without their detail.

### RAM (same run)

The process held 13.9 GB private (12.0 GB resident) on a 16 GB PC with about 0.5 GB free. Page faults ran at about
1,000 a frame and peaked at 41,000 to 63,000; in the 5 to 12 s stalls the card was idle and the title had not
submitted anything (the layer's own count): the game waits for the disk.

| Holder | Private MB | Whose |
|---|---|---|
| Title heaps at console addresses | ~3,000 | title |
| Title page pool (a lazily committed section) and its views | mapped, ~1,200 resident | title |
| Windows outside buffers (copies of title memory the card reads) | ~1,650 | layer |
| Process heap (1.1 million blocks; 79 blocks of 1 MiB or more) | ~1,900 | layer |
| Write-combined buffers shared with the card | ~4,700 committed, ~1,000 resident | layer |
| Shader containers and translations | ~270 | layer |
| Snapshots, texture staging, list scratch, kept views | ~220 | layer |

The first RAM switches (`VICTORY_WINDOW_KB=1024 VICTORY_WINDOW_TAILS=1 VICTORY_BUFFERS_AHEAD=1024`) took the process
from 13.9 to 12.6 GB private and 12.0 to 10.0 GB resident; the median page faults fell from 1,076 to 302 a frame.
Fewer DirectStorage workers (`VICTORY_DSTORAGE_WORKERS=4`) also saved memory but made the world load in 457 s instead
of 267: not used.

## Fix 1: the room kept for render targets, scaled to the card

**What it is.** The texture queue uploads a title texture only while the card has room
(`crate::resource::room`). In that test it adds a reserve for render targets the title has not made yet
(`targets_room_kept`, `crates/victory-gpu/src/resource.rs`): `VICTORY_CARD_ROOM_FOR_TARGETS_MB` (3,072) less what
the targets hold now. The reserve is given up once the targets hold half of it (1,536 MB) and have not grown by
64 MiB for 20 s (`VICTORY_CARD_ROOM_FOR_TARGETS_SETTLE_MS`).

**Why it fails here.** Those numbers come from 1440p on 12 GB, where the targets level off at 2.1 to 2.9 GB. Here
they level off at about 1,200 MB, never 1,536, so the reserve is never given up: 3,072 - 1,197 = 1,875 MB stays
"kept for render targets" for the whole session, and the queue answers "no room, new textures wait" from the first
world frame on:

```
3579 MB in use - 0 MB free in texture blocks + 0 MB kept for card copies of title buffers
  + 1873 MB kept for render targets = 5452 MB against a line of 3002 MB (90.0 % of a budget of 3336 MB): no room
```

**The change.**

- The default reserve follows the card's budget: a third of it, at most 3,072 MB (about 1,100 MB on this card;
  3,072 still on 12 GB cards). `VICTORY_CARD_ROOM_FOR_TARGETS_MB` keeps overriding it.
- The reserve is given up as before (the targets hold half of it and have not grown for the settle time); with a
  reserve sized by the budget the half is reached on small cards too. It comes back when the targets grow by 64 MiB.

**Expected.** The reserve drops from 1,875 MB to nothing after the world's first 20 s. The card is still over its
line (3,580 of 3,002 MB), so textures still wait until fix 2 and fix 3 make room: fix 1 alone mostly helps scene
starts, where the reserve is what stops the queue.

**Done (commit after `c4dc198`).** The default is a third of the budget, at most 3,072 MB; the "half of the
reserve" rule is kept, which with the smaller reserve gives it up on this card (targets 1,197 MB, half of 1,112 is
556). Measured in the opening (same switches): the reserve went from 1,873 MB to 0 MB, but the card itself stays
over the queue's line (3,543 MB in use against 2,993), so textures still wait (4,614 with no host copy) and the frame
time did not move beyond the runs' noise (median 310 ms here, 243 ms in the run before; different scenes). Fix 1 is
right but frees nothing by itself: the card's real use has to come down (fixes 2 to 4, plan 2).

**Check.** The "texture queue's room" line; "passes that made none for lack of room"; the count of title textures
with no host copy; how long models take to appear after a cut (captures every 8th frame in the world).

## Fix 2: the layer's own card allocations sized by the budget

Several pools of the layer are fixed numbers or a share of the budget with a high floor, set on 12 GB:

| What | Switch | Now | On a 3.3 GB budget |
|---|---|---|---|
| Card copies of title buffers | `VICTORY_CARD_BUFFERS_MB` | 18 % of the budget, at least 512 | 616 MB (the floor decides) |
| Buffers made ahead (64 KiB each) | `VICTORY_BUFFERS_AHEAD` | 4,096 | 1,024 already in use |
| Mesh-emulation scratch | `VICTORY_MESH_EMU_MB` | 128 | keep, measure |
| Depth twins | `VICTORY_DEPTH_TWINS` | on | 132 MB; keep unless needed |

The change: floors that scale with the budget (for example the 512 MB floor of the buffer copies becomes 12 % of
the budget below 6 GB), each measured on its own: frame time, buffer copies "turned down", texture queue room.

## Fix 3: smaller targets that do not follow the render scale

At 960x540 the render targets still hold about 1.2 GB: shadow maps, probes, reflection and fog volumes keep their
size whatever the scene's resolution. The visual-settings override reaches some of them (shadow cascades and their
resolution, cube map sizes, volumetric grid sizes). The "full low" file changed little in frame time; this time the
measure is video memory: which settings shrink the targets, read from the log's host-texture census before and after.

## Fix 4: the top mip level of large textures left out under pressure

The title's textures are block-compressed with full mip chains already in title memory, so a half-size texture needs
no recompression and no cache of our own: its host copy is made from levels 1 to n instead of 0 to n.

- **Upload:** levels 1..n of textures of 512x512 or more that the title fills (not render targets, not
  textures the host writes, not UI).
- **Views:** the host copy has one level less; a view of the title's level `m` becomes our level `m - 1`,
  `MostDetailedMip` and `ResourceMinLODClamp` shift by one, and a view of level 0 alone shows level 0 of ours (the
  title's level 1). Explicit `SampleLevel`/`Load` of level 0 read our level 0: half the detail, same texel centres
  scaled by the shader's own `GetDimensions` only if the shader asks for it (to check per program: a shader that
  computes texel addresses from constants rather than from `GetDimensions` would read the wrong place, so those
  textures keep their top level).
- **When:** only while the card is above its line, or always with `VICTORY_TEXTURE_HALF=1` for measurement.
- **foxhound already has the pieces:** "levels on demand" (`VICTORY_LEVELS_ON_DEMAND`, `crates/victory-gpu/src/tiles.rs`)
  keeps textures with only some levels resident; the switch would ask it never to bring level 0.

**Expected.** Each such texture takes a quarter of its bytes: about 790 MB to 200-250 MB for the textures resident
now, and room for the 4,362 that wait. The picture is softer up close.

### Result of fix 4 (2026-11-28): not the cause, left out

Implemented as `VICTORY_TEXTURE_HALF=1` (2D, single-layer textures the title fills, 512 or more on a side, placed
ones included; views shifted a level down) and measured in the opening against fix 1, same switches:

| | Fix 1 | + half-size textures |
|---|---|---|
| Title textures with a host copy | 5,190 in 788 MB | 7,175 in 787 MB (+38 %) |
| Card in use | 3,543 MB | 3,326 MB |
| Title textures still without a copy | 4,614 | 8,132 (the run asked for more) |
| Private RAM | 14.3 GB | 13.8 GB |
| Median frame, world | 310 ms | 289 ms |
| 5 s windows with a frame over 1 s | 2 | 6 (worst 9.8 s) |

The same card memory held more textures, but the game ran no better: by eye it was worse. The stalls follow RAM
paging, which this does not touch; the textures were not what made it lag. The code is kept out of the branch
(a patch beside the run notes) and the RAM side (plan 2, change 2) comes first.

## Fix 5: RAM switches made the default on small machines

Under 24 GB of RAM the switches measured above become the defaults: `VICTORY_WINDOW_KB=1024`,
`VICTORY_WINDOW_TAILS=1`, `VICTORY_BUFFERS_AHEAD=1024`. The DirectStorage workers stay as they are (fewer made
loading slower than the RAM they save).

## Order and measurement

1. Fix 1, then a benchmark from the save past the opening (gameplay, not the cutscene), against the same run
   without it.
2. Fix 2 and fix 5 together (defaults only), benchmark.
3. Fix 4 behind `VICTORY_TEXTURE_HALF`, benchmark with and without.
4. Fix 3 as a settings file, measured by video memory.

Each benchmark reports: median and 10th-percentile frame time in the world, frames over 1 s, card memory in use and
the texture queue's room, title textures with no host copy, private and resident RAM, page faults (median, 90th
percentile, worst), and captures to compare the picture.
