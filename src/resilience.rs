// -----------------------------------------------------------------------------------------------------------
// resilience.rs — make SQ as resilient as phext itself (0.7.0: two-level hosting)
//
// Phext's anti-fragility is structural: segments are independent (library 1 has zero
// consequences for library 2's addresses), damage stays in its own segment, and when
// corruption happens most of the relative structure remains. The format itself carries
// NO error detection — detection lives one layer up, in hashes and seals. SQ is that
// layer. This module supplies what the format's structure makes possible:
//
//   * per-segment loading at library rank, faults isolated and named by frame
//   * chained multi-threading: chain members are independent universes — members and
//     segments load in parallel from ONE bounded pool (largest first, in flight
//     hard-capped at MAX_LOAD_POOL_FACTOR x cores), fused in chain order
//   * a load-time hash per segment (segment identity = hash + frame)
//   * verify: re-hash the file on disk and name any segment that changed or no
//     longer parses (the one deliberate re-read in the design — on demand only)
//   * last-good retention per segment (and per chain member): a segment that fails
//     on reload keeps serving its previous buffer, and the retention is REPORTED
//     as last-good, never dressed as current
//   * no silent empty map: a file that cannot be read at all is a named fatal
//     fault, and the caller keeps serving the previous good state
//
// HOSTING MODEL (Will, 2026-12-03): "keep scrolls in an indirect two-level map so
// they only move into RAM once." Level 1 is an index: coordinate -> byte range.
// Level 2 is the resident buffer (an mmap snapshot — see snapshot.rs — or an
// owned buffer for in-memory rebuilds). Scroll bytes are NEVER copied into
// per-scroll owned Strings at load; a select materializes just the requested
// scroll on the way out. Mutations since load live in an overlay
// (coordinate -> Option<String>; None = deleted). Map-shaped commands
// (query/toc/fetch/diff and friends) materialize a view on demand — one pass,
// named in the ship report's read audit; the hot paths never do.
//
// The design principle (Will, 2026-12-03): phext is designed for RAM-resident
// workloads, but we shouldn't pay extra penalties for it — the bytes' one move
// into RAM and the index over them are the inherent costs; everything beyond
// them is a defect.
// -----------------------------------------------------------------------------------------------------------

use libphext::phext;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

/// libphext LIBRARY_BREAK byte (0x01) — the highest-rank break; segments split here.
pub const LIBRARY_BREAK: u8 = 0x01;
/// libphext CHAIN_BREAK / CHAIN_CLOSE bytes — stream framing, not segment content.
pub const CHAIN_BREAK: u8 = 0x02;
pub const CHAIN_CLOSE: u8 = 0x03;

/// Threading policy for loads (Will, 2026-12-03): one host-matched pool serves
/// both parallelism axes (chain members, hierarchical segments); the pool is
/// sized to the host's core count and NEVER dispatches more than
/// MAX_LOAD_POOL_FACTOR x cores tasks in flight.
pub const MAX_LOAD_POOL_FACTOR: usize = 2;

pub fn host_cores() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1)
}

/// Workers for a load with `units` pending units: core count by default,
/// never more than MAX_LOAD_POOL_FACTOR x cores, never more than the units.
pub fn load_workers(units: usize) -> usize {
    let cores = host_cores();
    let cap = cores.saturating_mul(MAX_LOAD_POOL_FACTOR).max(1);
    cores.min(cap).min(units.max(1)).max(1)
}

/// A segment (or a whole chain member) that failed to load, named by its frame.
#[derive(Clone, Debug)]
pub struct SegmentFault {
    /// Chain position (1-based) when the file is chain-framed; 0 = not chained.
    pub member: usize,
    pub frame: phext::Coordinate,
    pub byte_start: usize,
    pub byte_end: usize,
    pub kind: String,
    pub detail: String,
    /// True when the previous good scrolls for this frame are being served in
    /// place of the failed segment. Always reported; never silent.
    pub last_good_retained: bool,
}

/// A segment that loaded: its identity is (member, frame, hash).
#[derive(Clone, Debug)]
pub struct SegmentInfo {
    pub member: usize,
    pub frame: phext::Coordinate,
    pub byte_start: usize,
    pub byte_end: usize,
    pub hash: u64,
    pub scrolls: usize,
}

/// Where a segment's bytes live. The mapped form is the load snapshot (see
/// snapshot.rs); the owned form backs in-memory rebuilds (post-save state).
#[derive(Clone, Debug)]
pub enum BufferSource {
    Mapped(Arc<crate::snapshot::ResidentBuffer>),
    Owned(Arc<Vec<u8>>),
}

impl BufferSource {
    pub fn bytes(&self) -> &[u8] {
        match self {
            BufferSource::Mapped(buffer) => buffer.bytes(),
            BufferSource::Owned(bytes) => bytes.as_slice(),
        }
    }
    /// Copy a range out — the only post-load touch of a mapped buffer,
    /// and it goes through the SIGBUS guard (snapshot.rs). None = the
    /// source changed under its mapping; the caller answers a fault.
    pub fn copy_range(&self, range: Range<usize>) -> Option<Vec<u8>> {
        match self {
            BufferSource::Mapped(buffer) => buffer.guarded_copy(range),
            BufferSource::Owned(bytes) => {
                if range.end > bytes.len() {
                    None
                } else {
                    Some(bytes[range].to_vec())
                }
            }
        }
    }
    pub fn is_poisoned(&self) -> bool {
        match self {
            BufferSource::Mapped(buffer) => buffer.is_poisoned(),
            BufferSource::Owned(_) => false,
        }
    }
}

/// One hosted library segment: its slice of the resident buffer plus its
/// level-1 index (coordinate -> range relative to the segment's content).
#[derive(Clone, Debug)]
pub struct SegmentStore {
    pub member: usize,
    pub frame: phext::Coordinate,
    /// Byte range of the segment's content in the source file.
    pub byte_start: usize,
    pub byte_end: usize,
    /// 4 KB page-aligned extent of the segment inside the mapping
    /// (bookkeeping only — snapshot.rs owns the alignment discipline).
    pub page_start: usize,
    pub page_end: usize,
    pub source: BufferSource,
    /// The segment's content range within its source buffer. For mapped
    /// loads this equals (byte_start, byte_end); for owned rebuilds the
    /// buffer IS one phext, so it is the same range in that buffer.
    pub range: Range<usize>,
    pub index: phext::FastMap<phext::Coordinate, Range<usize>>,
    pub hash: u64,
    pub scrolls: usize,
}

impl SegmentStore {
    /// Materialize one scroll: an index probe plus exactly that scroll's
    /// bytes, copied out under the mapping guard. None when the scroll is
    /// absent — or when the source changed under its mapping (a fault,
    /// surfaced by the caller via the store's poison state).
    pub fn get(&self, coord: &phext::Coordinate) -> Option<String> {
        let range = self.index.get(coord)?;
        let global = (self.range.start + range.start)..(self.range.start + range.end);
        let bytes = self.source.copy_range(global)?;
        String::from_utf8(bytes).ok()
    }
    pub fn info(&self) -> SegmentInfo {
        SegmentInfo {
            member: self.member,
            frame: self.frame,
            byte_start: self.byte_start,
            byte_end: self.byte_end,
            hash: self.hash,
            scrolls: self.scrolls,
        }
    }
}

/// A chain member's hosted segments, under its chain position.
#[derive(Clone, Debug, Default)]
pub struct MemberStore {
    /// Chain position (1-based); 1 for an unchained file's single universe.
    pub position: usize,
    pub segments: Vec<SegmentStore>,
}

/// The hosted phext: per-member segment stores (level 2 buffers + level 1
/// per-segment indexes), one fused level-1 index over all of them, and the
/// mutation overlay. Fusion is in chain order: a later member's scroll at a
/// coordinate overrides an earlier member's — succession semantics.
#[derive(Clone, Debug, Default)]
pub struct HostedStore {
    pub members: Vec<MemberStore>,
    /// coordinate -> (member slot, segment slot, range within that segment)
    fused: phext::FastMap<phext::Coordinate, (usize, usize, Range<usize>)>,
    /// Mutations since load. Some(text) = inserted/updated scroll;
    /// None = deleted scroll. The overlay always wins over the index.
    overlay: HashMap<phext::Coordinate, Option<String>>,
}

impl HostedStore {
    pub fn get(&self, coord: &phext::Coordinate) -> Option<String> {
        if let Some(entry) = self.overlay.get(coord) {
            return entry.clone();
        }
        let (mi, si, _range) = self.fused.get(coord)?;
        let segment = &self.members[*mi].segments[*si];
        segment.get(coord)
    }

    /// True when any segment's mapped source was poisoned by an external
    /// change under its mapping (snapshot.rs). Selects into this store
    /// answer with the poison fault state until a reload re-hosts.
    pub fn is_poisoned(&self) -> bool {
        self.members
            .iter()
            .flat_map(|m| m.segments.iter())
            .any(|s| s.source.is_poisoned())
    }

    pub fn contains(&self, coord: &phext::Coordinate) -> bool {
        match self.overlay.get(coord) {
            Some(entry) => entry.is_some(),
            None => self.fused.contains_key(coord),
        }
    }

    pub fn scroll_count(&self) -> usize {
        let mut count = self.fused.len();
        for (coord, entry) in &self.overlay {
            match entry {
                Some(_) if !self.fused.contains_key(coord) => count += 1,
                None if self.fused.contains_key(coord) => count -= 1,
                _ => {}
            }
        }
        count
    }

    /// Total hosted source bytes (index-level fact; no content scan).
    pub fn hosted_bytes(&self) -> usize {
        self.members
            .iter()
            .flat_map(|m| m.segments.iter())
            .map(|s| s.byte_end - s.byte_start)
            .sum()
    }

    /// Mutation: append `text` to the scroll at `coord` (SQ insert semantics).
    pub fn apply_insert(&mut self, coord: phext::Coordinate, text: &str) {
        let mut current = self.get(&coord).unwrap_or_default();
        current.push_str(text);
        self.overlay.insert(coord, Some(current));
    }

    /// Mutation: overwrite the scroll at `coord` (SQ update semantics).
    pub fn apply_update(&mut self, coord: phext::Coordinate, text: String) {
        self.overlay.insert(coord, Some(text));
    }

    /// Mutation: delete the scroll at `coord`; returns its previous length
    /// in bytes (SQ delete semantics: "Removed N bytes").
    pub fn apply_delete(&mut self, coord: &phext::Coordinate) -> usize {
        let old_len = self.get(coord).map(|s| s.len()).unwrap_or(0);
        self.overlay.insert(*coord, None);
        old_len
    }

    pub fn has_overlay(&self) -> bool {
        !self.overlay.is_empty()
    }

    /// Materialize the full map view (fused index + overlay). One pass over
    /// the hosted scrolls; used by map-shaped commands and by save. This is
    /// the deliberate materialization the read audit names — the select,
    /// status, toc-index, and fault paths never call it.
    pub fn view_map(&self) -> HashMap<phext::Coordinate, String> {
        let mut map = HashMap::with_capacity(self.scroll_count());
        let mut coords: Vec<&phext::Coordinate> = self.fused.keys().collect();
        coords.sort();
        for coord in coords {
            if let Some(text) = self.get(coord) {
                map.insert(*coord, text);
            }
        }
        for (coord, entry) in &self.overlay {
            if !self.fused.contains_key(coord) {
                if let Some(text) = entry {
                    map.insert(*coord, text.clone());
                }
            }
        }
        map
    }

    /// Rebuild the fused index from the member stores, in chain order.
    fn rebuild_fused(&mut self) {
        let mut fused = phext::FastMap::default();
        let total: usize = self.members.iter().flat_map(|m| m.segments.iter()).map(|s| s.index.len()).sum();
        fused.reserve(total);
        for (mi, member) in self.members.iter().enumerate() {
            for (si, segment) in member.segments.iter().enumerate() {
                for (coord, range) in &segment.index {
                    fused.insert(*coord, (mi, si, range.clone()));
                }
            }
        }
        self.fused = fused;
    }
}

/// FNV-1a 64-bit — deterministic across runs and processes (segment identity
/// must be comparable between load time and verify time). Change detection,
/// not cryptography.
pub fn segment_hash(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in bytes {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// The frame coordinate of library segment `index` (0-based): (index+1).1.1/1.1.1/1.1.1.
pub fn segment_frame(index: usize) -> phext::Coordinate {
    let mut coord = phext::Coordinate::new();
    coord.z.library = index + 1;
    coord
}

/// Split a phext byte stream into library segments. Returns (byte_start,
/// byte_end) content ranges — the LIBRARY_BREAK bytes themselves belong to
/// no segment's content; segment i's content begins right after the i-th break.
pub fn segment_ranges(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    for (i, b) in bytes.iter().enumerate() {
        if *b == LIBRARY_BREAK {
            ranges.push((start, i));
            start = i + 1;
        }
    }
    ranges.push((start, bytes.len()));
    ranges
}

/// True when the stream carries chain framing (0x02 / 0x03).
pub fn has_chain_framing(bytes: &[u8]) -> bool {
    bytes.iter().any(|b| *b == CHAIN_BREAK || *b == CHAIN_CLOSE)
}

/// The byte ranges of the chain members, flattened in stream order — the
/// byte-level mirror of libphext's parse_chains (split on CHAIN_CLOSE into
/// chains, each split on CHAIN_BREAK into members). Empty members keep
/// their position.
pub fn member_ranges(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0usize;
    for (i, b) in bytes.iter().enumerate() {
        if *b == CHAIN_BREAK || *b == CHAIN_CLOSE {
            ranges.push((start, i));
            start = i + 1;
        }
    }
    ranges.push((start, bytes.len()));
    // parse_chains drops the empty tail after a trailing CHAIN_CLOSE: that
    // tail is the end of the stream, not another member.
    if bytes.last() == Some(&CHAIN_CLOSE) {
        ranges.pop();
    }
    ranges
}

/// The outcome of one load pass over a resident buffer.
pub struct StoreOutcome {
    pub store: HostedStore,
    pub segments: Vec<SegmentInfo>,
    pub faults: Vec<SegmentFault>,
    /// Worker threads the load pool used (pool-policy evidence).
    pub workers_used: usize,
}

struct LoadUnit {
    member: usize,          // chain position (1-based)
    member_slot: usize,     // slot in the selected-members list
    segment_index: usize,   // library segment index within the member (0-based)
    start: usize,           // content range in the whole buffer
    end: usize,
}

/// Load a phext from a resident buffer into a HostedStore.
///
/// Members and segments are the units of one bounded pool (largest first;
/// see load_workers). Each unit is indexed with libphext's
/// explode_par_index (the two-level form — no String materialization),
/// coordinates remapped by the unit's library ordinal, faults remapped to
/// the unit's frame and tagged with the chain position. A faulted unit is
/// excluded and named; when `previous` holds a segment for the same
/// (member, library), that segment is carried over and the fault is marked
/// last-good-retained. `member_filter` (SQ_MEMBER) selects one universe,
/// 1-based; an out-of-range filter falls back to member 1, as the legacy
/// path did.
pub fn load_store(
    bytes: &[u8],
    source: BufferSource,
    previous: Option<&HostedStore>,
    member_filter: Option<usize>,
) -> StoreOutcome {
    let chained = has_chain_framing(bytes);
    let all_members = if chained { member_ranges(bytes) } else { vec![(0, bytes.len())] };
    let selected: Vec<usize> = match member_filter {
        Some(k) if chained => {
            let pos = if k >= 1 && k <= all_members.len() { k } else { 1 };
            vec![pos]
        }
        _ => (1..=all_members.len()).collect(),
    };

    // Build the unit list: (member, library segment) pairs.
    let source = Arc::new(source);
    let mut units: Vec<LoadUnit> = Vec::new();
    for (slot, &position) in selected.iter().enumerate() {
        let (mstart, mend) = all_members[position - 1];
        let member_bytes = &bytes[mstart..mend];
        for (segment_index, (s, e)) in segment_ranges(member_bytes).iter().enumerate() {
            units.push(LoadUnit {
                member: position,
                member_slot: slot,
                segment_index,
                start: mstart + s,
                end: mstart + e,
            });
        }
    }

    // One pool, largest units first, in flight bounded by the worker count.
    let workers = load_workers(units.len());
    let mut order: Vec<usize> = (0..units.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(units[i].end - units[i].start));
    let cursor = std::sync::atomic::AtomicUsize::new(0);
    let mut results: Vec<(usize, Result<SegmentStore, SegmentFault>)> = Vec::with_capacity(units.len());
    if units.len() <= 1 || workers <= 1 {
        for &ui in &order {
            results.push((ui, load_unit(bytes, &source, &units[ui])));
        }
    } else {
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel::<(usize, Result<SegmentStore, SegmentFault>)>();
            for _ in 0..workers {
                let tx = tx.clone();
                let cursor_ref = &cursor;
                let order_ref = &order;
                let units_ref = &units;
                let source_ref = &source;
                scope.spawn(move || loop {
                    let k = cursor_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    if k >= order_ref.len() {
                        return;
                    }
                    let ui = order_ref[k];
                    let result = load_unit(bytes, source_ref, &units_ref[ui]);
                    if tx.send((ui, result)).is_err() {
                        return;
                    }
                });
            }
            drop(tx);
            for r in rx {
                results.push(r);
            }
        });
    }
    results.sort_by_key(|(i, _)| *i);

    // Assemble members in chain order; apply last-good retention per segment.
    let mut members: Vec<MemberStore> = selected
        .iter()
        .map(|&position| MemberStore { position, segments: Vec::new() })
        .collect();
    let mut faults: Vec<SegmentFault> = Vec::new();
    for (ui, result) in results {
        let unit = &units[ui];
        match result {
            Ok(store) => {
                members[unit.member_slot].segments.push(store);
            }
            Err(mut fault) => {
                if let Some(prev) = previous {
                    if let Some(carried) = prev
                        .members
                        .iter()
                        .find(|m| m.position == unit.member)
                        .and_then(|m| m.segments.iter().find(|s| s.frame == fault.frame))
                        .cloned()
                    {
                        fault.last_good_retained = true;
                        fault.detail = format!(
                            "{}; serving last-good segment for this frame ({} scroll(s))",
                            fault.detail, carried.scrolls
                        );
                        members[unit.member_slot].segments.push(carried);
                    }
                }
                faults.push(fault);
            }
        }
    }
    for member in members.iter_mut() {
        member.segments.sort_by_key(|s| s.frame.z.library);
    }
    let segments: Vec<SegmentInfo> = members
        .iter()
        .flat_map(|m| m.segments.iter().map(|s| s.info()))
        .collect();
    let mut store = HostedStore { members, fused: Default::default(), overlay: HashMap::new() };
    store.rebuild_fused();
    StoreOutcome { store, segments, faults, workers_used: workers }
}

/// Index one unit (a library segment of one member) with explode_par_index.
/// The unit is faulted as a whole when the library's byte entry reports any
/// segment fault inside it — the fault register names the library frame,
/// with the inner fault's detail preserved.
fn load_unit(bytes: &[u8], source: &Arc<BufferSource>, unit: &LoadUnit) -> Result<SegmentStore, SegmentFault> {
    let content = &bytes[unit.start..unit.end];
    let frame = segment_frame(unit.segment_index);
    let opts = phext::LoadOptions { workers: 1, ..Default::default() };
    // workers == 1 keeps every parse touch on THIS thread, inside the
    // guard: if the source changes under its mapping mid-parse, the unit
    // faults by name instead of crashing the host.
    let parsed = crate::snapshot::guarded(|| phext::explode_par_index(content, &opts));
    let (index, par_faults) = match parsed {
        Ok(pair) => pair,
        Err(()) => {
            return Err(SegmentFault {
                member: unit.member,
                frame,
                byte_start: unit.start,
                byte_end: unit.end,
                kind: "ChangedUnderMapping".to_string(),
                detail: "source changed under its mapping during load (segment excluded)".to_string(),
                last_good_retained: false,
            });
        }
    };
    if let Some(inner) = par_faults.into_iter().next() {
        let detail = match &inner.kind {
            phext::FaultKind::InvalidUtf8 { valid_up_to } => format!(
                "invalid utf-8 at byte {} of segment (file byte {})",
                valid_up_to,
                unit.start + valid_up_to
            ),
        };
        return Err(SegmentFault {
            member: unit.member,
            frame,
            byte_start: unit.start,
            byte_end: unit.end,
            kind: "InvalidUtf8".to_string(),
            detail,
            last_good_retained: false,
        });
    }
    // Remap: coordinates were indexed within the segment (library = 1);
    // the segment's library ordinal within its member is segment_index + 1.
    let mut remapped = phext::FastMap::default();
    remapped.reserve(index.len());
    for (mut coord, range) in index {
        coord.z.library = unit.segment_index + 1;
        remapped.insert(coord, range);
    }
    Ok(SegmentStore {
        member: unit.member,
        frame,
        byte_start: unit.start,
        byte_end: unit.end,
        page_start: crate::snapshot::page_align_down(unit.start),
        page_end: crate::snapshot::page_align_up(unit.end),
        source: (**source).clone(),
        range: unit.start..unit.end,
        scrolls: remapped.len(),
        index: remapped,
        hash: segment_hash(content),
    })
}

/// The fault (if any) whose library frame contains `coord`. Used by the
/// select path: a coordinate absent from the store because its segment
/// faulted must answer with the fault, never with an empty body.
pub fn fault_for_coordinate<'a>(faults: &'a [SegmentFault], coord: &phext::Coordinate) -> Option<&'a SegmentFault> {
    faults.iter().find(|f| f.frame.z.library == coord.z.library)
}

/// The human-readable fault register: the surface /api/v2/faults and
/// /api/v2/status expose. `load_error` is the whole-file fatal fault, when
/// one is in effect.
pub fn fault_register_text(faults: &[SegmentFault], load_error: &Option<String>, have_good_load: bool) -> String {
    let mut out = String::new();
    out += &format!("Load state: {}\n", if have_good_load { "hosting" } else { "no successful load yet" });
    if let Some(err) = load_error {
        out += &format!("FATAL: {}\n", err);
    }
    if faults.is_empty() {
        out += "Faults: none\n";
    } else {
        out += &format!("Faults: {}\n", faults.len());
        for f in faults {
            let member = if f.member > 0 { format!(" member {}", f.member) } else { String::new() };
            out += &format!(
                "- frame {}{} bytes {}..{} {}: {}{}\n",
                f.frame, member, f.byte_start, f.byte_end, f.kind, f.detail,
                if f.last_good_retained { " [LAST-GOOD RETAINED]" } else { "" }
            );
        }
    }
    out
}

/// Verify the loaded segments against the file currently on disk:
/// re-segment (per member), re-hash, re-validate. Names every segment that
/// changed, vanished, appeared, or no longer parses. This is the detection
/// layer the format itself does not carry — and the one deliberate re-read
/// in the design: verify exists to compare disk against memory, runs only
/// on demand, and never sits on a hot path.
pub fn verify_file(path: &str, loaded: &[SegmentInfo]) -> String {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => return format!("Verify: FATAL — cannot read {}: {}\n", path, e),
    };
    let chained = has_chain_framing(&bytes);
    let members = if chained { member_ranges(&bytes) } else { vec![(0, bytes.len())] };
    // disk segments keyed by (member position, library index)
    let mut disk: HashMap<(usize, usize), (usize, usize)> = HashMap::new();
    for (mi, (mstart, mend)) in members.iter().enumerate() {
        for (si, (s, e)) in segment_ranges(&bytes[*mstart..*mend]).iter().enumerate() {
            disk.insert((mi + 1, si + 1), (mstart + s, mstart + e));
        }
    }
    let mut out = String::new();
    let mut ok = 0usize;
    let mut problems = 0usize;
    for info in loaded {
        let key = (info.member.max(1), info.frame.z.library);
        match disk.get(&key) {
            None => {
                out += &format!("- frame {} (member {}) MISSING on disk\n", info.frame, key.0);
                problems += 1;
            }
            Some((start, end)) => {
                let slice = &bytes[*start..*end];
                if std::str::from_utf8(slice).is_err() {
                    out += &format!("- frame {} (member {}) NO LONGER PARSES (invalid utf-8 in bytes {}..{})\n",
                        info.frame, key.0, start, end);
                    problems += 1;
                } else if segment_hash(slice) != info.hash {
                    out += &format!("- frame {} (member {}) CHANGED on disk (hash {:016x} -> {:016x})\n",
                        info.frame, key.0, info.hash, segment_hash(slice));
                    problems += 1;
                } else {
                    ok += 1;
                }
            }
        }
    }
    let loaded_keys: std::collections::HashSet<(usize, usize)> =
        loaded.iter().map(|i| (i.member.max(1), i.frame.z.library)).collect();
    let new_count = disk.keys().filter(|k| !loaded_keys.contains(k)).count();
    if new_count > 0 {
        out += &format!("- {} new segment(s) on disk beyond the loaded set\n", new_count);
        problems += 1;
    }
    format!("Verify: {} segment(s) OK, {} problem(s)\n{}", ok, problems, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(bytes: &[u8]) -> BufferSource {
        BufferSource::Owned(Arc::new(bytes.to_vec()))
    }

    fn sample() -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"alpha");
        v.push(0x17); // SCROLL_BREAK
        v.extend_from_slice(b"beta");
        v.push(LIBRARY_BREAK);
        v.extend_from_slice(b"gamma");
        v.push(LIBRARY_BREAK);
        v.extend_from_slice(b"delta");
        v
    }

    #[test]
    fn two_level_load_matches_explode() {
        let bytes = sample();
        let text = String::from_utf8(bytes.clone()).unwrap();
        let expected = phext::explode(&text);
        let outcome = load_store(&bytes, owned(&bytes), None, None);
        assert!(outcome.faults.is_empty());
        assert_eq!(outcome.store.view_map(), expected);
        assert_eq!(outcome.segments.len(), 3);
        // level-1 probe: select materializes only the asked scroll
        assert_eq!(outcome.store.get(&phext::to_coordinate("2.1.1/1.1.1/1.1.1")).as_deref(), Some("gamma"));
    }

    #[test]
    fn invalid_segment_isolated_by_frame() {
        let mut bytes = sample();
        let pos = bytes.iter().position(|b| *b == b'g').unwrap();
        bytes[pos] = 0xFF;
        bytes[pos + 1] = 0xFE;
        let outcome = load_store(&bytes, owned(&bytes), None, None);
        assert_eq!(outcome.faults.len(), 1);
        assert_eq!(outcome.faults[0].frame.z.library, 2);
        assert_eq!(outcome.store.get(&phext::to_coordinate("1.1.1/1.1.1/1.1.1")).as_deref(), Some("alpha"));
        assert_eq!(outcome.store.get(&phext::to_coordinate("3.1.1/1.1.1/1.1.1")).as_deref(), Some("delta"));
        assert!(outcome.store.get(&phext::to_coordinate("2.1.1/1.1.1/1.1.1")).is_none());
    }

    #[test]
    fn last_good_retained_and_reported() {
        let bytes = sample();
        let good = load_store(&bytes, owned(&bytes), None, None);
        let mut broken = sample();
        let pos = broken.iter().position(|b| *b == b'g').unwrap();
        broken[pos] = 0xFF;
        let outcome = load_store(&broken, owned(&broken), Some(&good.store), None);
        assert_eq!(outcome.faults.len(), 1);
        assert!(outcome.faults[0].last_good_retained);
        assert_eq!(outcome.store.get(&phext::to_coordinate("2.1.1/1.1.1/1.1.1")).as_deref(), Some("gamma"));
    }

    #[test]
    fn overlay_mutations() {
        let bytes = sample();
        let mut outcome = load_store(&bytes, owned(&bytes), None, None);
        let c = phext::to_coordinate("1.1.1/1.1.1/1.1.1");
        outcome.store.apply_insert(c, "+more");
        assert_eq!(outcome.store.get(&c).as_deref(), Some("alpha+more"));
        outcome.store.apply_update(c, "replaced".to_string());
        assert_eq!(outcome.store.get(&c).as_deref(), Some("replaced"));
        assert_eq!(outcome.store.apply_delete(&c), 8);
        assert!(outcome.store.get(&c).is_none());
        assert_eq!(outcome.store.scroll_count(), 3); // 4 loaded - 1 deleted
    }

    #[test]
    fn chained_members_fuse_in_order() {
        // member 1 sets scroll A and B; member 2 (delta) overrides B and adds C
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"one");
        bytes.push(0x17);
        bytes.extend_from_slice(b"two-v1");
        bytes.push(CHAIN_BREAK);
        bytes.push(0x17); // member 2 starts by advancing to scroll 2
        bytes.extend_from_slice(b"two-v2");
        bytes.push(0x17);
        bytes.extend_from_slice(b"three");
        bytes.push(CHAIN_CLOSE);
        let outcome = load_store(&bytes, owned(&bytes), None, None);
        assert!(outcome.faults.is_empty(), "faults: {:?}", outcome.faults);
        assert_eq!(outcome.store.get(&phext::to_coordinate("1.1.1/1.1.1/1.1.1")).as_deref(), Some("one"));
        assert_eq!(outcome.store.get(&phext::to_coordinate("1.1.1/1.1.1/1.1.2")).as_deref(), Some("two-v2"));
        assert_eq!(outcome.store.get(&phext::to_coordinate("1.1.1/1.1.1/1.1.3")).as_deref(), Some("three"));
        // SQ_MEMBER selection hosts one universe only
        let single = load_store(&bytes, owned(&bytes), None, Some(1));
        assert_eq!(single.store.get(&phext::to_coordinate("1.1.1/1.1.1/1.1.2")).as_deref(), Some("two-v1"));
        assert!(single.store.get(&phext::to_coordinate("1.1.1/1.1.1/1.1.3")).is_none());
    }

    #[test]
    fn chained_faulted_member_isolated() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"good-one");
        bytes.push(CHAIN_BREAK);
        bytes.extend_from_slice(b"bad-");
        bytes.push(0xFF);
        bytes.push(CHAIN_BREAK);
        bytes.extend_from_slice(b"good-three");
        bytes.push(CHAIN_CLOSE);
        let outcome = load_store(&bytes, owned(&bytes), None, None);
        assert_eq!(outcome.faults.len(), 1);
        assert_eq!(outcome.faults[0].member, 2);
        assert_eq!(outcome.store.get(&phext::to_coordinate("1.1.1/1.1.1/1.1.1")).as_deref(), Some("good-three"));
    }

    #[test]
    fn pool_cap_policy() {
        let cores = host_cores();
        assert!(load_workers(100000) <= cores * MAX_LOAD_POOL_FACTOR);
        assert!(load_workers(100000) >= 1);
        assert_eq!(load_workers(1), 1);
    }

    #[test]
    fn hash_detects_change() {
        assert_ne!(segment_hash(b"gamma"), segment_hash(b"gammb"));
        assert_eq!(segment_hash(b"gamma"), segment_hash(b"gamma"));
    }
}
