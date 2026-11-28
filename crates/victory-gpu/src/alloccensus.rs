//! Diagnostics: a census of what the title allocates through the console's
//! memory calls (`VICTORY_ALLOC_CENSUS=1`, read once).
//!
//! On the console the GPU's memory and the CPU's are the same RAM; here
//! everything the title allocates is host RAM, and this layer keeps GPU copies of
//! what the GPU uses. The question this answers: how much of the title's RAM does
//! only the GPU use, and so the title's CPU never touches?
//!
//! The HLE calls in at each allocation, free and map (`victory-hle`, `xmem`):
//!
//! * [`Api::XMemAlloc`] / [`Api::XMemAllocDefault`]: `attributes` as the layer builds
//!   them for the title's allocator (`resource::resource_attributes`): page size at
//!   bits 14-15 (1: 64 KiB, 2: 2 MiB), allocator id at 16-23, alignment log2 at
//!   24-28, memory type at 29-32 (1: write-combined, GPU-only heaps; 3: cacheable),
//!   bit 33: 32-bit address;
//! * [`Api::VirtualAlloc`] (`XMemVirtualAlloc`): the XMem `flags` (bits 0-1:
//!   graphics, bit 2: 32-bit), `kind` (2 MiB / 64 KiB page bits, commit or reserve)
//!   and the console protection (0x200 uncached, 0x400 write-combined, 0x800-0x40000
//!   the GPU's access bits, kept as one mask);
//! * [`Api::AllocPhysical`] (`XMemAllocatePhysicalPages`, its flags decoded as
//!   attributes) and [`Api::View`]: the views `XMemMapPhysicalPages` and the
//!   page-mapping copies show of those pages (not allocations: their bytes are
//!   counted beside, and measured for residency).
//!
//! Records are grouped by [`Category`] (API, decoded memory type, allocator id, cache
//! mode, page size, GPU bits): live bytes and counts, peak, and totals. Every ~5 s
//! ([`log`], with the memory lines) the live ranges are asked of the system with
//! `QueryWorkingSetEx` and the pages in the working set are counted per category:
//! resident bytes are what costs RAM. A page is resident if anyone touched it: the
//! title's CPU, the kernel (DirectStorage, file reads) or this layer's own copies
//! and guards. So resident is an upper bound of what the title's CPU touched, and a
//! trimmed working set may undercount. Reservations without commit are not sampled;
//! placeholders that views fill are measured as the views.
//!
//! Each event is also a `debug` line (target `alloc_census`; views at `trace`).
//! With the switch unset every call is one load of a flag.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Mutex, MutexGuard, OnceLock};

/// What the title called.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Api {
    XMemAlloc,
    XMemAllocDefault,
    VirtualAlloc,
    AllocPhysical,
    View,
}

impl Api {
    fn name(self) -> &'static str {
        match self {
            Api::XMemAlloc => "XMemAlloc",
            Api::XMemAllocDefault => "XMemAllocDefault",
            Api::VirtualAlloc => "XMemVirtualAlloc",
            Api::AllocPhysical => "XMemAllocatePhysicalPages",
            Api::View => "MapPhysicalPages view",
        }
    }
}

/// How the CPU reaches the memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Cache {
    Cached,
    WriteCombined,
    Uncached,
    /// Memory type 0 of `XMemAlloc`: the allocator's default.
    Default,
    /// A memory type this layer has no name for.
    Other(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PageSize {
    Default,
    K64,
    M2,
    Other,
}

/// What groups records. `u16::MAX` / `u8::MAX` in a field: not given by this call.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Category {
    pub api: Api,
    pub allocator: u16,
    pub memory_type: u8,
    pub cache: Cache,
    pub page: PageSize,
    /// The console protection's GPU access bits (0x800-0x40000).
    pub gpu: u32,
    /// `XMemVirtualAlloc`'s graphics bits (flags & 3).
    pub graphics: u8,
    pub low_4g: bool,
    /// Committed (false: only reserved).
    pub commit: bool,
    /// A placeholder that views fill: measured as the views.
    pub placeholder: bool,
}

const NONE16: u16 = u16::MAX;
const NONE8: u8 = u8::MAX;

impl Category {
    fn new(api: Api) -> Category {
        Category {
            api,
            allocator: NONE16,
            memory_type: NONE8,
            cache: Cache::Cached,
            page: PageSize::Default,
            gpu: 0,
            graphics: NONE8,
            low_4g: false,
            commit: true,
            placeholder: false,
        }
    }

    /// Whether the system is asked which of its pages are resident.
    fn sampled(&self) -> bool {
        self.commit && !self.placeholder
    }

    /// Whether the bytes are title allocations (views show pages that
    /// `AllocPhysical` already counts).
    fn allocation(&self) -> bool {
        self.api != Api::View && !self.placeholder
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.api.name())?;
        if self.allocator != NONE16 {
            write!(f, " alloc={}", self.allocator)?;
        }
        if self.memory_type != NONE8 {
            write!(f, " mem={}", self.memory_type)?;
        }
        if self.graphics != NONE8 {
            write!(f, " gfx={}", self.graphics)?;
        }
        let cache = match self.cache {
            Cache::Cached => "cached".to_string(),
            Cache::WriteCombined => "wc".to_string(),
            Cache::Uncached => "uncached".to_string(),
            Cache::Default => "default".to_string(),
            Cache::Other(t) => format!("type{t}"),
        };
        let page = match self.page {
            PageSize::Default => "4K",
            PageSize::K64 => "64K",
            PageSize::M2 => "2M",
            PageSize::Other => "?",
        };
        write!(f, " cache={cache} page={page}")?;
        if self.gpu != 0 {
            write!(f, " gpu={:#x}", self.gpu)?;
        }
        if self.low_4g {
            write!(f, " 32bit")?;
        }
        if self.placeholder {
            write!(f, " placeholder")?;
        } else if !self.commit {
            write!(f, " reserved")?;
        }
        Ok(())
    }
}

const PAGES_2M: u32 = 0x2000_0000;
const PAGES_64K_BIT: u32 = 0x40_0000;
const MEM_COMMIT: u32 = 0x1000;
const MEM_DECOMMIT: u32 = 0x4000;
const MEM_RELEASE: u32 = 0x8000;
const GPU_PROTECTION: u32 = 0x7_f800;

/// The category of an `XMemAlloc`-style attribute word (also the flags of
/// `XMemAllocatePhysicalPages`, which the layer reads the same way).
pub fn decode_alloc(api: Api, attributes: u64) -> Category {
    let memory_type = (attributes >> 29 & 0xf) as u8;
    Category {
        allocator: (attributes >> 16 & 0xff) as u16,
        memory_type,
        cache: match memory_type {
            0 => Cache::Default,
            1 => Cache::WriteCombined,
            3 => Cache::Cached,
            t => Cache::Other(t),
        },
        page: match attributes >> 14 & 3 {
            0 => PageSize::Default,
            1 => PageSize::K64,
            2 => PageSize::M2,
            _ => PageSize::Other,
        },
        low_4g: attributes & (1 << 33) != 0,
        ..Category::new(api)
    }
}

/// The category of an `XMemVirtualAlloc` call: `kind` as the title gave it
/// (before the layer cleaned it), the XMem `flags`, the console `protect`.
pub fn decode_virtual(kind: u32, flags: u64, protect: u32, placeholder: bool) -> Category {
    Category {
        graphics: (flags & 3) as u8,
        low_4g: flags & 4 != 0,
        cache: if protect & 0x400 != 0 {
            Cache::WriteCombined
        } else if protect & 0x200 != 0 {
            Cache::Uncached
        } else {
            Cache::Cached
        },
        page: match (kind & PAGES_2M != 0, kind & PAGES_64K_BIT != 0) {
            (false, _) => PageSize::Default,
            (true, true) => PageSize::K64,
            (true, false) => PageSize::M2,
        },
        gpu: protect & GPU_PROTECTION,
        commit: kind & MEM_COMMIT != 0,
        placeholder,
        ..Category::new(Api::VirtualAlloc)
    }
}

static ON: OnceLock<bool> = OnceLock::new();

/// Whether `VICTORY_ALLOC_CENSUS=1` (read once).
#[inline]
pub fn on() -> bool {
    *ON.get_or_init(|| std::env::var_os("VICTORY_ALLOC_CENSUS").is_some_and(|v| v == "1"))
}

#[derive(Default, Clone, Debug)]
struct Stat {
    live_bytes: u64,
    live_n: u64,
    peak_bytes: u64,
    total_bytes: u64,
    total_n: u64,
    freed_n: u64,
    /// At the last sample.
    resident: u64,
}

#[derive(Clone, Copy, Debug)]
struct Rec {
    end: usize,
    cat: Category,
}

/// Live ranges that do not overlap.
#[derive(Default)]
struct Space {
    recs: BTreeMap<usize, Rec>,
}

struct Phys {
    pages: u64,
    live: u64,
    cat: Category,
}

const PHYS_PAGE: usize = 64 << 10;

#[derive(Default)]
struct State {
    mem: Space,
    views: Space,
    /// Whole reservations by base, so a release of size 0 knows its extent.
    reservations: BTreeMap<usize, usize>,
    /// Physical allocations by first page number.
    phys: BTreeMap<usize, Phys>,
    stats: HashMap<Category, Stat>,
    total_live: u64,
    peak_live: u64,
    /// `XMemAlloc` blocks inside ranges already live (an arena of the title's).
    inside: u64,
    /// Calls seen: alloc, default alloc, virtual, physical, views.
    events: [u64; 5],
}

impl State {
    fn adjust(&mut self, cat: Category, bytes: i64, n: i64) {
        let s = self.stats.entry(cat).or_default();
        s.live_bytes = s.live_bytes.saturating_add_signed(bytes);
        s.live_n = s.live_n.saturating_add_signed(n);
        s.peak_bytes = s.peak_bytes.max(s.live_bytes);
        if bytes > 0 {
            s.total_bytes += bytes as u64;
        }
        if n > 0 {
            s.total_n += n as u64;
        }
        if cat.allocation() {
            self.total_live = self.total_live.saturating_add_signed(bytes);
            self.peak_live = self.peak_live.max(self.total_live);
        }
    }

    fn space(&mut self, views: bool) -> &mut Space {
        if views { &mut self.views } else { &mut self.mem }
    }

    /// Takes `[start, end)` out of the live ranges of one space.
    fn carve(&mut self, views: bool, start: usize, end: usize) {
        let space = self.space(views);
        let first = space.recs.range(..start).next_back().filter(|(_, r)| r.end > start).map(|(&s, _)| s);
        let hit: Vec<usize> = first.into_iter().chain(space.recs.range(start..end).map(|(&s, _)| s)).collect();
        for at in hit {
            let Some(rec) = self.space(views).recs.remove(&at) else { continue };
            let (cut_from, cut_to) = (at.max(start), rec.end.min(end));
            let mut pieces = 0;
            if at < cut_from {
                self.space(views).recs.insert(at, Rec { end: cut_from, cat: rec.cat });
                pieces += 1;
            }
            if cut_to < rec.end {
                self.space(views).recs.insert(cut_to, Rec { end: rec.end, cat: rec.cat });
                pieces += 1;
            }
            self.adjust(rec.cat, -((cut_to - cut_from) as i64), pieces - 1);
            if pieces == 0 {
                self.stats.entry(rec.cat).or_default().freed_n += 1;
            }
        }
    }

    fn insert(&mut self, views: bool, start: usize, len: usize, cat: Category) {
        if len == 0 {
            return;
        }
        let end = start.saturating_add(len);
        self.carve(views, start, end);
        self.space(views).recs.insert(start, Rec { end, cat });
        self.adjust(cat, len as i64, 1);
    }

    fn alloc(&mut self, hook: bool, at: usize, size: usize, attributes: u64) {
        let api = if hook { Api::XMemAlloc } else { Api::XMemAllocDefault };
        self.events[usize::from(!hook)] += 1;
        // A block the title's own allocator cut out of memory this census has
        // already (an arena from `XMemVirtualAlloc`): not counted twice. (The
        // same block the default allocator made on the hook's behalf is
        // relabelled.)
        let held = self.mem.recs.range(..=at).next_back().filter(|(_, r)| r.end > at).map(|(&s, r)| (s, r.cat.api));
        if hook && let Some((s, held_by)) = held && !(s == at && held_by == Api::XMemAllocDefault) {
            self.inside += 1;
            return;
        }
        self.insert(false, at, size, decode_alloc(api, attributes));
    }

    fn free(&mut self, at: usize) {
        let own = self
            .mem
            .recs
            .get(&at)
            .filter(|r| matches!(r.cat.api, Api::XMemAlloc | Api::XMemAllocDefault))
            .map(|r| r.end);
        if let Some(end) = own {
            self.carve(false, at, end);
            // A 32-bit block is a reservation of its own.
            if let Some(len) = self.reservations.remove(&at) {
                self.carve(false, at, at + len);
            }
        }
    }

    fn virtual_alloc(&mut self, at: usize, size: usize, base_given: bool, cat: Category) {
        self.events[2] += 1;
        if !base_given {
            self.reservations.insert(at, size);
        }
        self.insert(false, at, size, cat);
    }

    fn virtual_free(&mut self, at: usize, size: usize, kind: u32) {
        self.events[2] += 1;
        if kind & MEM_RELEASE != 0 && size == 0 {
            let len = self.reservations.remove(&at).unwrap_or(0);
            let end = self.mem.recs.get(&at).map_or(at + len, |r| r.end.max(at + len));
            self.carve(false, at, end);
        } else if kind & (MEM_RELEASE | MEM_DECOMMIT) != 0 && size != 0 {
            self.carve(false, at, at + size);
        }
    }

    fn physical_alloc(&mut self, flags: u64, first: usize, n: usize) {
        self.events[3] += 1;
        let cat = decode_alloc(Api::AllocPhysical, flags);
        self.phys.insert(first, Phys { pages: n as u64, live: n as u64, cat });
        self.adjust(cat, (n * PHYS_PAGE) as i64, 1);
    }

    fn physical_free(&mut self, numbers: &[usize]) {
        self.events[3] += 1;
        for &number in numbers {
            let Some((&first, p)) = self.phys.range_mut(..=number).next_back() else { continue };
            if p.live == 0 || number >= first + p.pages as usize * (PHYS_PAGE >> 12) {
                continue;
            }
            p.live -= 1;
            let (cat, gone) = (p.cat, p.live == 0);
            if gone {
                self.phys.remove(&first);
            }
            self.adjust(cat, -(PHYS_PAGE as i64), -i64::from(gone));
            if gone {
                self.stats.entry(cat).or_default().freed_n += 1;
            }
        }
    }

    fn view(&mut self, at: usize, len: usize, flags: u64) {
        self.events[4] += 1;
        self.insert(true, at, len, decode_alloc(Api::View, flags));
    }

    fn unview(&mut self, at: usize, len: usize) {
        self.events[4] += 1;
        self.carve(true, at, at.saturating_add(len));
    }
}

static STATE: OnceLock<Mutex<State>> = OnceLock::new();

fn state() -> MutexGuard<'static, State> {
    STATE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner())
}

/// `XMemAlloc` (`hook`: through the title's own allocator) or `XMemAllocDefault`
/// returned `at` for `size` bytes.
pub fn alloc(hook: bool, at: usize, size: usize, attributes: u64) {
    if !on() || at == 0 {
        return;
    }
    tracing::debug!(target: "alloc_census", "alloc {} {at:#x}+{size:#x} attributes {attributes:#x} = {}",
        if hook { "XMemAlloc" } else { "XMemAllocDefault" }, decode_alloc(Api::XMemAlloc, attributes));
    state().alloc(hook, at, size, attributes);
}

/// `XMemFree` / `XMemFreeDefault` of `at`.
pub fn free(at: usize) {
    if !on() || at == 0 {
        return;
    }
    tracing::debug!(target: "alloc_census", "free {at:#x}");
    state().free(at);
}

/// `XMemVirtualAlloc` returned `at` (non-null) for `size` bytes; `base_given`: the
/// title named an address (committing part of a reservation). The rest are the
/// title's own arguments.
pub fn virtual_alloc(at: usize, size: usize, base_given: bool, kind: u32, flags: u64, protect: u32, placeholder: bool) {
    if !on() || at == 0 {
        return;
    }
    let cat = decode_virtual(kind, flags, protect, placeholder);
    tracing::debug!(target: "alloc_census", "virtual alloc {at:#x}+{size:#x} kind {kind:#x} flags {flags:#x} protect {protect:#x} = {cat}");
    state().virtual_alloc(at, size, base_given, cat);
}

/// The title's `VirtualFree`.
pub fn virtual_free(at: usize, size: usize, kind: u32) {
    if !on() {
        return;
    }
    tracing::debug!(target: "alloc_census", "virtual free {at:#x}+{size:#x} kind {kind:#x}");
    state().virtual_free(at, size, kind);
}

/// `XMemAllocatePhysicalPages` gave `n` pages numbered from `first`.
pub fn physical_alloc(flags: u64, first: usize, n: usize) {
    if !on() {
        return;
    }
    tracing::debug!(target: "alloc_census", "physical pages {n} from {first:#x} flags {flags:#x} = {}", decode_alloc(Api::AllocPhysical, flags));
    state().physical_alloc(flags, first, n);
}

/// `XMemFreePhysicalPages` of these page numbers.
pub fn physical_free(numbers: &[usize]) {
    if !on() {
        return;
    }
    tracing::debug!(target: "alloc_census", "free physical pages {}", numbers.len());
    state().physical_free(numbers);
}

/// A view of pages allocated with `flags` now shows at `[at, at + len)`.
pub fn view(at: usize, len: usize, flags: u64) {
    if !on() {
        return;
    }
    tracing::trace!(target: "alloc_census", "view {at:#x}+{len:#x}");
    state().view(at, len, flags);
}

/// The view at `[at, at + len)` is gone (what stays of it is shown again by `view`).
pub fn unview(at: usize, len: usize) {
    if !on() {
        return;
    }
    tracing::trace!(target: "alloc_census", "unview {at:#x}+{len:#x}");
    state().unview(at, len);
}

/// `PSAPI_WORKING_SET_EX_INFORMATION`: the address, then attribute bits whose
/// bit 0 is "valid" (in the working set).
#[repr(C)]
#[derive(Clone, Copy)]
struct WorkingSetEx {
    address: usize,
    flags: usize,
}

/// The bytes of `[start, end)` whose pages are in this process's working set.
fn resident_bytes(start: usize, end: usize, buffer: &mut Vec<WorkingSetEx>) -> u64 {
    use windows_sys::Win32::System::ProcessStatus::K32QueryWorkingSetEx;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    const CHUNK: usize = 1 << 15;
    let mut pages = 0u64;
    let mut at = start & !0xfff;
    while at < end {
        let n = (end - at).div_ceil(0x1000).min(CHUNK);
        buffer.clear();
        buffer.extend((0..n).map(|i| WorkingSetEx { address: at + i * 0x1000, flags: 0 }));
        // SAFETY: the buffer holds `n` entries of the layout the system fills in.
        let ok = unsafe {
            K32QueryWorkingSetEx(GetCurrentProcess(), buffer.as_mut_ptr().cast(), (n * size_of::<WorkingSetEx>()) as u32)
        };
        if ok != 0 {
            pages += buffer.iter().filter(|e| e.flags & 1 != 0).count() as u64;
        }
        at += n * 0x1000;
    }
    pages * 0x1000
}

/// Measures resident bytes per category, with a time budget: (ran out of time, ms).
fn sample() -> (bool, u128) {
    let started = std::time::Instant::now();
    let work: Vec<(usize, usize, Category)> = {
        let s = state();
        s.mem.recs.iter().chain(s.views.recs.iter()).filter(|(_, r)| r.cat.sampled()).map(|(&a, r)| (a, r.end, r.cat)).collect()
    };
    let mut resident: HashMap<Category, u64> = HashMap::new();
    let mut buffer = Vec::new();
    let mut partial = false;
    for (start, end, cat) in work {
        if started.elapsed() > std::time::Duration::from_millis(1500) {
            partial = true;
            break;
        }
        *resident.entry(cat).or_default() += resident_bytes(start, end, &mut buffer);
    }
    let mut s = state();
    for (cat, st) in &mut s.stats {
        st.resident = resident.get(cat).copied().unwrap_or(0);
    }
    (partial, started.elapsed().as_millis())
}

fn mb(v: u64) -> f64 {
    v as f64 / (1 << 20) as f64
}

/// Logs the census (called with the memory lines, every ~5 s).
pub(crate) fn log() {
    if !on() {
        return;
    }
    let (partial, ms) = sample();
    let s = state();
    let mut rows: Vec<(&Category, &Stat)> = s.stats.iter().collect();
    rows.sort_by_key(|(c, st)| (std::cmp::Reverse(st.live_bytes), **c));
    let (mut resident_total, mut sampled_live, mut views_live, mut views_resident) = (0, 0, 0, 0);
    // By how the CPU reaches the memory: live, resident, count.
    let mut by_cache: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    for (c, st) in &rows {
        if c.api == Api::View {
            views_live += st.live_bytes;
            views_resident += st.resident;
        } else if c.sampled() {
            resident_total += st.resident;
            sampled_live += st.live_bytes;
        }
        if c.api != Api::AllocPhysical && (c.allocation() || c.api == Api::View) {
            let cache = match c.cache {
                Cache::WriteCombined => "write-combined",
                Cache::Uncached => "uncached",
                Cache::Cached => "cached",
                Cache::Default => "default type",
                Cache::Other(_) => "other type",
            };
            let key = format!(
                "{}{cache}{}",
                if c.api == Api::View { "views of pool pages, " } else { "" },
                if c.gpu != 0 { " + GPU bits" } else { "" }
            );
            let e = by_cache.entry(key).or_default();
            e.0 += st.live_bytes;
            e.1 += st.resident;
            e.2 += st.live_n;
        }
    }
    tracing::info!(
        "alloc census: title live {:.0} MB (peak {:.0} MB); committed ranges sampled {:.0} MB, resident {:.0} MB; \
         pool views {:.0} MB live, {:.0} MB resident (aliased pages count twice); {} XMemAlloc blocks inside ranges \
         already counted; calls (alloc, default, virtual, physical, views) {:?}; sampled in {ms} ms{}",
        mb(s.total_live),
        mb(s.peak_live),
        mb(sampled_live),
        mb(resident_total),
        mb(views_live),
        mb(views_resident),
        s.inside,
        s.events,
        if partial { " (partial: out of time)" } else { "" }
    );
    for (name, (live, resident, n)) in &by_cache {
        tracing::info!("  alloc census by cache mode, {name}: live {:.0} MB in {n}, resident {:.0} MB", mb(*live), mb(*resident));
    }
    for (c, st) in rows.iter().take(24) {
        let resident = if c.sampled() {
            format!("resident {:.0} MB ({:.0}%)", mb(st.resident), 100.0 * st.resident as f64 / st.live_bytes.max(1) as f64)
        } else {
            "resident not sampled".to_string()
        };
        tracing::info!(
            "  alloc census: {c}: live {:.1} MB in {}, {resident}, peak {:.1} MB, ever {} ({:.0} MB), freed {}",
            mb(st.live_bytes),
            st.live_n,
            mb(st.peak_bytes),
            st.total_n,
            mb(st.total_bytes),
            st.freed_n
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MEM_RESERVE: u32 = 0x2000;

    #[test]
    fn decodes_allocation_attributes() {
        // What `resource_attributes` builds: allocator 128, 2 MiB pages, alignment 2^16, type 1.
        let c = decode_alloc(Api::XMemAlloc, 128 << 16 | 2 << 14 | 16 << 24 | 1 << 29);
        assert_eq!((c.allocator, c.memory_type, c.cache, c.page), (128, 1, Cache::WriteCombined, PageSize::M2));
        assert!(!c.low_4g);
        let c = decode_alloc(Api::XMemAlloc, 3u64 << 29 | 1 << 14 | 1 << 33);
        assert_eq!((c.cache, c.page, c.low_4g, c.allocator), (Cache::Cached, PageSize::K64, true, 0));
        assert_eq!(decode_alloc(Api::XMemAlloc, 0).cache, Cache::Default);
        assert_eq!(decode_alloc(Api::XMemAlloc, 6u64 << 29).cache, Cache::Other(6));
        assert!(decode_alloc(Api::XMemAlloc, 1 << 29).to_string().contains("cache=wc"));
    }

    #[test]
    fn decodes_virtual_alloc() {
        let c = decode_virtual(MEM_RESERVE | MEM_COMMIT | PAGES_2M, 3 | 4, 0x4 | 0x400 | 0x1800, false);
        assert_eq!((c.cache, c.page, c.gpu, c.graphics, c.low_4g, c.commit), (Cache::WriteCombined, PageSize::M2, 0x1800, 3, true, true));
        let c = decode_virtual(MEM_RESERVE | PAGES_2M | PAGES_64K_BIT, 0, 0x200 | 4, true);
        assert_eq!((c.cache, c.page, c.commit, c.placeholder), (Cache::Uncached, PageSize::K64, false, true));
        assert!(!c.sampled());
        // The same bits group together; a different cache mode does not.
        let a = decode_virtual(MEM_COMMIT, 3, 4, false);
        assert_eq!(a, decode_virtual(MEM_COMMIT | MEM_RESERVE, 3, 4, false));
        assert_ne!(a, decode_virtual(MEM_COMMIT, 3, 0x404, false));
    }

    #[test]
    fn counts_live_peak_and_splits() {
        let mut s = State::default();
        let wc = 1u64 << 29;
        s.virtual_alloc(0x10_0000, 0x40_0000, false, decode_virtual(MEM_COMMIT, 3, 4, false));
        assert_eq!(s.total_live, 0x40_0000);
        // Decommit the middle: two pieces, fewer bytes.
        s.virtual_free(0x20_0000, 0x10_0000, MEM_DECOMMIT);
        assert_eq!(s.total_live, 0x30_0000);
        let st = s.stats.values().next().unwrap().clone();
        assert_eq!((st.live_n, st.peak_bytes, st.live_bytes), (2, 0x40_0000, 0x30_0000));
        s.virtual_free(0x10_0000, 0, MEM_RELEASE);
        assert_eq!((s.total_live, s.mem.recs.len(), s.peak_live), (0, 0, 0x40_0000));
        // Heap blocks, and a block of an arena already counted.
        s.alloc(false, 0x1000_0000, 0x1000, wc);
        s.alloc(true, 0x1000_0000, 0x1000, wc);
        assert_eq!(s.mem.recs.len(), 1);
        s.virtual_alloc(0x2000_0000, 0x10_0000, false, decode_virtual(MEM_COMMIT, 3, 4, false));
        s.alloc(true, 0x2000_0100, 0x100, wc);
        assert_eq!((s.inside, s.total_live), (1, 0x10_1000));
        // Freeing the arena's block frees nothing; the heap block goes.
        s.free(0x2000_0100);
        s.free(0x1000_0000);
        assert_eq!(s.total_live, 0x10_0000);
    }

    #[test]
    fn counts_physical_pages_and_views() {
        let mut s = State::default();
        s.physical_alloc(1 << 29, 0x100, 4);
        assert_eq!(s.total_live, 4 * PHYS_PAGE as u64);
        // Pages 0x100 + k * 16: free two of them, then the rest.
        s.physical_free(&[0x100, 0x110]);
        assert_eq!(s.total_live, 2 * PHYS_PAGE as u64);
        s.physical_free(&[0x120, 0x130, 0x999]);
        assert_eq!((s.total_live, s.phys.len()), (0, 0));
        let st = s.stats.values().next().unwrap();
        assert_eq!((st.live_n, st.freed_n, st.peak_bytes), (0, 1, 4 * PHYS_PAGE as u64));
        // Views replace what they cover and are no title memory of their own.
        s.view(0x4000_0000, 4 * PHYS_PAGE, 1 << 29);
        s.view(0x4001_0000, PHYS_PAGE, 1 << 29);
        assert_eq!(s.total_live, 0);
        let live: u64 = s.stats.values().map(|c| c.live_bytes).sum();
        assert_eq!(live, 4 * PHYS_PAGE as u64);
        assert_eq!(s.views.recs.len(), 3);
        s.unview(0x4001_0000, PHYS_PAGE);
        assert_eq!(s.views.recs.len(), 2);
    }

    #[test]
    fn measures_resident_pages() {
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        // SAFETY: our own fresh allocation, touched inside its bounds, then released.
        unsafe {
            let at = VirtualAlloc(std::ptr::null(), 1 << 20, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE).cast::<u8>();
            assert!(!at.is_null());
            let mut buffer = Vec::new();
            let before = resident_bytes(at as usize, at as usize + (1 << 20), &mut buffer);
            for i in 0..4 {
                at.add(i * 0x1000).write(1);
            }
            let after = resident_bytes(at as usize, at as usize + (1 << 20), &mut buffer);
            assert!(after >= before + 4 * 0x1000, "{before} {after}");
            assert!(after < 1 << 20);
            VirtualFree(at.cast(), 0, MEM_RELEASE);
        }
    }
}
