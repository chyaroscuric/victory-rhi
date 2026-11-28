# The title's renderer backend (RHI): a map

Static analysis of the Xbox Series retail build `game_scarlett_master.exe` (build hash `b99f876b…`), made to
find engine functions where a hook of the layer could replace a unified-memory (UMA) habit with what a PC backend
does. All addresses are RVAs (relative to the preferred base `0x140000000`). This file holds addresses and
descriptions only, no code or data of the title.

Status: first and second pass (2026-11-28). Section 6 holds the second pass and corrects the first where they differ.

## 1. Why: the layer's costs come from UMA habits

| UMA habit of the title | What the layer pays for it today |
|---|---|
| Persistent CPU pointers into GPU memory | windows / copies of title memory, write watching, refreshes before each submission (1.6-1.9 GB of RAM, CPU per frame) |
| Descriptors written by the CPU straight into heap memory | descriptor-heap sync: watching and diffing heap pages (tens of ms a frame) |
| The CPU reading what the GPU wrote | settles: waits for the card and copies back |
| Textures laid out by the engine itself (XG) | detiling into host textures, host copies |
| A fixed memory with no budgets | budgets invented by the layer |

## 2. Imports and the device

- Every import is reached through a table of `jmp [rip]` thunks at `0x5F3FCC0`–`0x5F3FFC0` (70 thunks); no direct
  `call [IAT]` sites.
- Graphics: `D3D12XboxCreateDevice` `0x5F3FD80`, `D3D12ConfigureVirtualMemoryX` `0x5F3FD60`,
  `SerializeVersionedRootSignature` `0x5F3FDB0`, `XGCreateTextureComputer` `0x5F3FF40`, `XGSuggestSwizzleMode`
  `0x5F3FF50`.
- Memory: `XMemVirtualAlloc` `0x5F3FCC0`, `XMemAllocatePhysicalPages` `0x5F3FCD0`, `XMemMapPhysicalPages`
  `0x5F3FCE0`, `XMemMapPhysicalPagesScatter` `0x5F3FD20`, `XMemTransferMemory` `0x5F3FD70`,
  `XMemGetWorkingSetStatistics` `0x5F3FCF0`, `XMemAlloc` / `XMemFree` `0x5F3FD90` / `0x5F3FDA0`.
- BVH builder (ray tracing): constructed in `0x2478440`; other calls from `0x2490110`, `0xFE4E50`, `0x56AC100`.
- **The device** is created once, in the renderer's init `0x2478440` (a very large function): the call at
  `0x24785B7` writes `ppDevice` to the global `0x75DF048`, which is copied to ten adjacent globals
  `0x75DEFF8`–`0x75DF040` and to `0x8759D00`. `0x8759D00` has 86 references in 48 functions; `0x75DF048` about
  10, and only those use the Xbox-only device slots.
- Device vtable slots seen (byte offsets): `0x40` CreateCommandQueue, `0x48` CreateCommandAllocator, `0x70`
  CreateDescriptorHeap, `0x78` GetDescriptorHandleIncrementSize, `0x88`–`0xA8` Create CBV / SRV / UAV / RTV / DSV,
  `0xC0` CopyDescriptorsSimple, `0xD8` CreateCommittedResource, `0x120` CreateFence, `0x138` CreateQueryHeap;
  Xbox-only: `0x248` a command list, `0x250` a heap from an address, `0x230` a texture SRV, `0x428` a resource at a
  given GPU virtual address (call at `0x6DD85`).
- At init: 5 command lists at `0x75E7300[0..4]` (11 was a loop bound; see section 6), allocators at `0x75E72A0[]`;
  the submit wrapper `0x2482660` calls the queue's slot `0x118`.
- No engine wrapper classes with vtables were found for the device or lists: the engine calls the D3D12.X
  vtables directly.

## 3. Subsystems

### Descriptors

- **Slot allocator:** `0x6DE60` (a stub jumping to `0x55AC240`): a lock-free pop from a free list at
  `0x75E74E0`–`0x75E74F0`; 28 call sites in 12 functions.
- **Creation wrappers**, each followed by a flush: SRV `0x164EE0` (8 callers, 12 sites), texture SRV `0x4ECC800`
  (device slot `0x230`; 6 callers), UAV `0x16475F0` (5), RTV `0xCC2960` (3), DSV `0x14A6940` (3); samplers through
  CopyDescriptorsSimple inside `0x4ECC830`.
- **The choke point `0x4ECC830`** `(descriptor pointer, type)`: for CBV/SRV/UAV it only writes the descriptor's
  cache line back (`clwb`); 6 call sites. A descriptor handle is a CPU pointer into heap memory.
- **Raw CBVs:** the buffer creation `0x6DC20` writes a 16-byte CBV descriptor itself from the GPU address and
  size when the byte `[device + 0x18]` is 0, and calls device slot `0x88` otherwise. That byte belongs to the
  runtime's device object, and the layer already sets it: the title takes the slot paths (section 6).
- Many callers build the view description on the stack (format constant `0x1688`): `0x15E6C70`, `0x4EC5A70`,
  `0x4EC5BB0`, `0x501F530`, `0x5BDB950`.

### GPU memory and resources

- **GPU memory allocator** `0x2474690` `(flags, kind, size, alignment)`, 3 call sites; forwards to `0x221AD20` or
  `0x4FAC3C0`.
- **Buffers:** `0x6DC20` (one caller, `0x4EC54F0`).
- **Textures:** `0x193DE10` (callers `0x131A270`, `0x325090`, `0x34BEB0`): `XGSuggestSwizzleMode` (through
  `0x4ECC940`, `0xC4B030`), `XGCreateTextureComputer` (through `0x16F7100`), the allocator `0x2474690`, then device
  slot `0x428` on `0x75DF048` (a resource at that GPU address). Other XG sites: `XGCreateTextureComputer` at
  `0x3441F0`, `0x979C40`, `0x16F7100`, `0x5121980`; `XGSuggestSwizzleMode` at `0xC4B030`, `0x4ECC940`.
- **CPU address to GPU address:** a range remap on the globals `0x9E1DAC0` (CPU base), `0x9E1DAC8` (size),
  `0x9E1DAD0` (GPU base); seen at `0x6DD27`, `0x6DD9C`.
- **Pools:** `0x1E6C110` (from `0x5C4CEB0` ← `0x19F4DF0`): `XMemVirtualAlloc`, `XMemAllocatePhysicalPages`,
  `XMemMapPhysicalPages`, then device slot `0x250` (a heap over that memory). A second pool `0x1E86440` (from
  `0x5C5FF00` ← `0x2478440`). `0x1E1CF60` sets up the budgeted pools (table `0x6186250`, see plan 2) and calls
  `D3D12ConfigureVirtualMemoryX`. `XMemVirtualAlloc`: 23 sites in 9 functions. Other memory users: `0x2473090`,
  `0x2474660` (map physical pages), `0x2215FD0` (working set, transfer), `0x2474500` (`XMemAlloc`, from
  `0x4E9B660`), `0xB18DC0`, `0xF2C470` (scatter maps).

### Not found in the first pass

- No central draw or dispatch wrapper: recording looks inline, with hundreds of vtable call sites.
- No upload/constant ring and no fence-wait readback function. Fence creation `0x1D0B2B0` (from `0x5A86180`, init);
  query heap `0x2481AA0` (one caller, `0x19F48E0`). ("BatchReadback" in `0x4F43AA0` is a render-batch name lookup,
  not a GPU readback: section 6.)

## 4. Hook candidates (first pass)

| # | Where | What the layer would gain | Effort |
|---|---|---|---|
| 1 | Descriptor choke point `0x4ECC830` (6 callers) and the creation wrappers | knows exactly which 32-byte descriptor was written: syncs one record instead of re-reading heap pages; making `[device + 0x18]` non-zero routes CBVs through device slot `0x88` too | low: a small function, clean signature; the `clwb` becomes a notification |
| 2 | GPU allocation `0x2474690`, buffers `0x6DC20`, textures `0x193DE10` | GPU-only buffers and textures placed in host GPU memory (no RAM copy), the CPU→GPU remap a table lookup | medium: XG layouts in `0x193DE10` must be honoured or the texture upload replaced |
| 3 | Pool setup `0x1E6C110`, `0x1E86440`, `0x5C4CEB0` | the title's pools host-backed, no persistent CPU pointers | few entry points, but the pools have no slack (plan 2) |

A constant/upload-ring hook is not possible at a few entry points: the code is spread through the recording.

## 5. Method

Python with `pefile` and `capstone` over the mapped image: the import thunk table, raw `E8`/`E9` call scans for
direct calls (calls through vtables and `jmp` stubs are not in the call graph), cross-references of RIP-relative
addresses, and vtable slot offsets on calls through the device globals. Scripts stay outside the repository.

## 6. Second pass

### Corrections to the first pass

- **Inline command lists.** The title uses the D3D12.X inline fast path: it writes command packets itself at a
  put pointer in the list object (`+0x18` put, `+0x20`..`+0x38` limits) and calls the vtable only when there is
  no room. The layer's `list.rs` zeroes the put and limits, so every inline write falls back to a vtable call the
  layer translates.
- **`[device + 0x18]`** is a flag of the runtime's device object; the title never writes it. The layer sets it,
  so the raw-descriptor stores below are not taken: descriptors go through device slots `0x88` / `0xC0`.
- **"BatchReadback"** (`0x4F43AA0`, calling `0x4FC21D0` then `0x4F28CD0`) looks up a render batch by name hash;
  not a GPU readback.
- **5 command lists**, indices 0-4, made in `0x2478440`.

### 6.1 Descriptors

- **Heap object**, made by `0x1CF3280` `(obj, type, memory or 0, count, flags)` over device slot `0x70`:
  `+0x18` the heap, `+0x20` CPU start, `+0x28` end, `+0x30` stride, `+0x38` GPU minus CPU address (or
  `0xBADADD0000000000` when not shader-visible). The CBV/SRV/UAV heap object is `0x75E7378`, built in `0x2478440`
  through `0x5CABB00` over memory the title reserved itself (`[0x75DF188]`, size `[0x75DF190]` + `[0x75DF168]`):
  descriptors live in title-owned memory.
- **Handles** are CPU pointers into the heap; shader index = (pointer - `[0x75E7398]`) / `[0x75E73A8]`. Other heap
  objects: samplers `0x75E73C0` (visible) and `0x75E7408` (staging), RTV `0x75E7450` (4,096 entries), DSV
  `0x75E7498` (2,048). `[0x75E7000]` is the CBV/SRV/UAV increment (the layer answers 32), `[0x75E7010]` the
  distance from staging to visible samplers.
- **Free list** `0x6DE60` -> `0x55AC240` `(void** out)`, a lock-free pop: `0x75E74E0` heap object, `0x75E74E8` base,
  `0x75E74F0` head (low dword the index, high dword a tag that is not advanced); a free slot's first dword holds the
  next index; built by `0x555E340` (indices 1..N); 0 means empty. RTV slots `0x2474350` (globals `0x75E7510`..`20`),
  DSV slots `0x24743C0` (`0x75E7528`..`38`). The give-back (push) path was not found.
- **Creation wrappers:** SRV `0x164EE0` `(resource, SRV desc, handle)` -> device `0x90`, then `0x4ECC830` type 0;
  texture SRV `0x4ECC800` `(resource desc, SRV desc, handle)` -> device `0x230`, then the flush; UAV `0x16475F0`
  `(resource, UAV desc, handle)` -> device `0x98` (no counter), then the flush; RTV `0xCC2960` (device `0xA0`) and
  DSV `0x14A6940` (device `0xA8`) are methods of a texture-view object (`+8` texture, `+0x20` handle from `0xCC2A60` /
  `0x14A6A30`), no flush. RTV desc `{format, dimension 4/5/6/8, mip}`; DSV desc `{format, dimension 3/4/5, flags =
  [+0x10] + 2 x read-only stencil}`. Samplers `0x12B9800` `(desc, pointer)` -> device `0x1E8`, then the flush type 1.
  The SRV desc built on the stack has the component mapping `0x1688` at `+8`. Null SRVs are made at init in
  `0x2478440` (format `0x2A`, dimensions 2/4/9/8/1) and kept at `0x75E7540`..`60`, null UAVs at `0x75E7570`..`90`.
- **`0x4ECC830` `(pointer, type)`:** type 0 writes back the descriptor's bytes (`clwb` over `[pointer, pointer +
  [0x75E7000])`); other types call CopyDescriptorsSimple (device `0xC0`): one descriptor from `pointer` to
  `pointer + [0x75E7010]`, type 1 (samplers).
- **Writers that bypass the wrappers:**
  - Raw 16-byte CBVs (`qword0 = address + (1 << 52)`, `qword1 = 0x2403C00000000 | (size + 15) >> 4`), only when
    `[device + 0x18]` is 0 (not with this layer): `0x6DC20`, `0x4D9F510`, `0x4DA8E70`, `0x4E6D0A0`, `0x4EECCB0`
    (these four also suballocate the constant ring), `0xFA09F0`, and in `0x2478440`.
  - 32-byte copies into per-context descriptor tables (`[ctx + 0x10]` + index x `[0x75E7000]`): `0x4FD2B50`,
    `0x4FD2BF0`, `0x4FD2C60` (from a view object's `+0x18`), `0x555EB70` (null descriptors from `0x75E7540[dim]`),
    `0x4E31BB0` (a temporary SRV through device `0x230` into scratch slots `0x75E75A0[]`, then copied). These are
    plain memory copies the layer only sees by watching the heap.
- Texture SRVs come from `0x4ECC510` `(texture, mip, mode)`, which picks `0x164EE0` or `0x4ECC800` by
  `word[tex + 0x12] - 1 < [0xA943AB8]`.

### 6.2 GPU memory, buffers and textures

- **`0x2474690` `(a = (flags >> 3) & 3, b = flags & 3, size, alignment)`** (callers `0x6DC20`, `0x193DE10` x2): bit
  0 of `a` rounds size and alignment up to 128; `b <= 1` goes to `0x221AD20` -> `0x4FAC3C0(heap 0x4FC99C0(0, 2), size,
  alignment)`, otherwise to `0x24746D0` -> the same allocator with heap `0x4FC99C0(0, 0)`. `0x4FAC3C0` is the title's
  general allocator (hundreds of callers).
- **CPU to GPU address:** `0x9E1DAC0` CPU base, `0x9E1DAC8` size, `0x9E1DAD0` GPU base, written once in `0x1E6C110`
  (two `XMemVirtualAlloc`, or the preset `0x71BF970`/`978`); `gpu = cpu - base + gpu base` inside the range, the same
  address outside; applied before device slot `0x428` (`0x6DD27`, `0x193E27F`).
- **Buffers, `0x6DC20` `(buffer, init)`:** the buffer holds the size (`+8`, word `+0xC` & `0xFFF`), allocation bits
  (byte `+0x10`), usage (word `+0xE`: bit 2 a CBV, bits 0-1 round up to 16), CPU address `+0x18`, the resource
  `+0x20`, the GPU address or CBV handle `+0x38`. It allocates through `0x2474690` unless `init + 0x10` gives memory,
  copies the initial data, and calls device `0x428` `(GPU address, desc, layout 0xFFFFFFFF, no clear value,
  interface 0x63FA690, out = buffer + 0x20)` with a buffer description (dimension 1, width = size, flags
  `(f << 13 | f >> 5) & 0x20004`). A CBV gets a slot from `0x6DE60` and device `0x88`.
- **Textures, `0x193DE10` `(texture, init)`:** `0x4ECC940` picks the XG layout (`XGSuggestSwizzleMode`),
  `0x51FBDD0` gives size and alignment, `0x2474690` the memory; `0x16F7100` `(memory, source, desc, layout)` calls
  `XGCreateTextureComputer` and **swizzles the texels on the CPU**, mip by mip and slice by slice; a second path at
  `0x193E1B4` uses device `0x3F8` (committed) or `XMemVirtualAlloc`; then device `0x428`. `[tex + 0x44] & 0x10` takes
  a pre-tiled path (`0xC4B010` / `0xC4B030`).
- **Texel data** comes from the CPU swizzle above (and the XG sites `0x3441F0`, `0x979C40`, `0x5121980`) and from
  DirectStorage (`DStorageGetFactory` in `0x1D8E4D0`, factory at `[0x78F5E78]`, users `0x28C8BE0`, `0x28C9460`,
  `0x28C9CD0`, `0x28CB1E0`): streamed texels never pass through a D3D call.

### 6.3 Command recording and submission

- **Per-context object** (the wrappers' first argument): `+0x10` draw state, `+0x20` dirty bits, `+0x127C8` the
  command list (through `0x188430` on `ctx + 0x12780`), `+0x12520`/`28` dirty masks, `+0x122C0`/`C8` a pre-draw
  callback and its argument, `+0x32148`/`50` the pipeline and root signature last set.
- **State flush** `0x248C2A0` (graphics) and `0x248C6B0` (compute): copy the pipeline's 32 bytes to `list +
  0x544`..`0x564`, call list slot `0xC8` (set pipeline) and `0x108` when it changed, and write root arguments
  inline as (index, 32-bit address) pairs at the put pointer; the root CBV address is `ring CPU address +
  [0x75E73B0]`.
- **Draws and dispatches:** `0x248CA90` (111 callers) and `0x248CBE0` (4): ExecuteIndirect (list slot `0x1E8`)
  with the signature `[0x75E75F0]`; `0x248CD20` with `[0x75E75E8]` (dispatch flush); `0x248D000`/`0x248D1B0` with
  `[0x75E75D8]`, `0x248D350`/`0x248D500` with `[0x75E75E0]` (roles not checked); `0x248CE00` (17 callers) direct draws
  through the inline packet writers `0x32520` / `0x32130`, list slot `0x68` as the fallback. Other inline sites:
  `0xBFA70`, `0x274750`, `0x4E33E10`, `0x555E640`, `0x555E800`.
- **Submission:** `0x2482660` `(queue, list index)` calls queue `0x118` with `(1, &0x75E7300[i], token
  [0x75E0E88], 0)`, from the submit thread `0x2481E90`, which also uses device `0x280` (frame wait), `0x100`, `0x80`,
  and `0x24826A0` (a 4-deep ring at `0x75DF270`, device `0x288`, frame statistics). Frame begin and end not isolated.

### 6.4 Readback

- `0x2481AA0` makes a query heap (device `0x138`) and a committed resource (device `0xD8`, likely read-back), called
  8 times from `0x19F48E0` in `0x247AF60`: GPU timestamps.
- Fences: `0x1D0B2B0` (device `0x120`), wrapped by `0x5A86180`, made 5 times in `0x2478440`. The wait-and-read path
  was not traced.

### 6.5 Constants

- Per-draw constants are suballocated from a per-context ring by `0x4D9F3E0` / `0x4E32420` -> `0x4D9F450` and copied
  in (`0x5F40560`); in `0x4D9F510` the GPU address is `[0x75DF138] + (CPU address - [0x75DF1B8])` (`0x75DF1B8` set
  by `0x247AC20`).
- The ring is carved in `0x1E86440` (from `0x5C5FF00`) as consecutive `XMemMapPhysicalPages` regions:
  `0x75DF188` descriptor memory, `0x75DF138`/`140` the constant ring (frames x 0x40000 by default, up to 0x20), then
  `0x75DF148` and `0x75DF150`.
- The root CBV reaches the list through the inline pair write in `0x248C2A0`, or list slot `0x150` on fallback.
  This is the ring behind the layer's per-frame wait ("a fill of upload memory" in the title's 174 MB heap).

### 6.6 Threads

- Threads are made through `0x1AD0EF0` (22 sites); entry points include the submit thread (`0x5CABA60` ->
  `0x2481E90`, handle at `0x75DF298`), job workers (`0x577F500`) and `0x28C6F40` (near DirectStorage). Which threads
  record was not determined; the descriptor writers use the thread's TLS slot (`gs:[0x58]`, index `[0x6E08B2C]`).

### 6.7 Hook designs, refined

| # | Hook | What our replacement receives and does | Risk |
|---|---|---|---|
| 1 | `0x4ECC830` and the table copies (`0x4FD2B50`, `0x4FD2BF0`, `0x4FD2C60`, `0x555EB70`, `0x4E31BB0`) | `(pointer, type)`: index from the heap object; the layer marks that one record changed instead of watching and diffing heap pages | the table copies are separate code paths; missing one leaves a stale descriptor |
| 2 | Buffer and texture creation `0x6DC20`, `0x193DE10` | sees size, usage and flags before `0x2474690`: GPU-only data placed in host memory, no title-memory copy | the CPU swizzle (`0x16F7100`) and DirectStorage still write texels into title memory |
| 3 | The constant ring (`0x1E86440`, `0x4D9F450`) | carve the ring in host upload memory the card reads directly, so constant fills need no copy and no wait | the title computes GPU addresses from the ring's base (`[0x75DF138]`); both must move together |
| 4 | Draw wrappers `0x248CA90`, `0x248CE00`, state flush `0x248C2A0`, `0x248C6B0` | per-draw state and addresses at the source | inline code paths; layouts fragile |

### 6.8 Left open

The free (push) path of the descriptor free list; the fence wait-and-read path; which threads record; the roles of
the ExecuteIndirect signatures `0x75E75D8` / `0x75E75E0`; frame begin and end.
