# The title's renderer backend (RHI): a map

Static analysis of the Xbox Series retail build `game_scarlett_master.exe` (build hash `b99f876b…`), made to
find engine functions where a hook of the layer could replace a unified-memory (UMA) habit with what a PC backend
does. All addresses are RVAs (relative to the preferred base `0x140000000`). This file holds addresses and
descriptions only, no code or data of the title.

Status: first pass (2026-11-28). A second pass adds signatures, structures, call paths and threading (section 6).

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
- At init: 11 command lists at `0x75E7300[11]`, their allocators at `0x75E72A0[11]`; the submit wrapper
  `0x2482660` calls the queue's slot `0x118`.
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
  size when the byte `[device + 0x18]` is 0, and calls device slot `0x88` otherwise.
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
  query heap `0x2481AA0` (one caller, `0x19F48E0`); the string "BatchReadback" is used in `0x4F43AA0` (from
  `0x4F43A30`).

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

(pending)
