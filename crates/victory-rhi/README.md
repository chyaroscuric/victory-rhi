# victory-rhi

The title-specific half of the renderer-backend replacement (`docs/rhi-replacement-plan.md`): the sites (RVAs and the
bytes expected there), the trampolines, the shadow-mode models of the title's functions, and the layer-1 descriptor
replacement (`layer_descriptors`) and the texture state tracker replacement (`tracker_model`, `layer_tracker`). Nothing generic lives here; the machinery the layer itself needs stays in `victory-gpu`.

- `install_hooks(base, size)` (lib.rs) is called by `apps/victory/src/run.rs` after the image is mapped and before any
  title code runs. Every switch (`VICTORY_HOOK_<NAME>`, `VICTORY_LAYER_DESCRIPTORS`, `VICTORY_LAYER_TRACKER`, `VICTORY_HOOK_SHADOW_ALL`) is read there.
- Modules: `tramp` (displaced-instruction trampolines), `shadow` (shadow wrapper and counters), `snap` (snapshot
  shadowing), `batch`, `batch2`, `batch3` (the modelled functions), `descriptor_flush`, `layer_descriptors` (layer 1), `tracker_model` (layer 2's ports of the title's functions over a `Host` trait, tested against the title's own instructions offline) and `layer_tracker` (layer 2's live host, replacements, check mode, installer).
- Feature `diagnostics` (forwarded from `apps/victory`): the call census (`victory_gpu::census::init`) and the summary
  lines, registered with `victory_gpu::summary::register` at install.

What `victory-gpu` exposes to this crate:

- `calllog`: the device/list call log (recording points in `list.rs`, `device.rs`-side creators, `descriptor.rs`,
  `resource.rs`; `scope`, `push`, `Call`, `compare`, `list_call`, the slot constants).
- `descriptor::notify` (`enable`, `written_at`) and `descriptor::split_main_heap`: layer 1's notification map and heap split.
- `census::init` (diagnostics) and `summary::register` (diagnostics).

The dependency runs one way: `victory-rhi` -> `victory-gpu`.
