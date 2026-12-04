// -----------------------------------------------------------------------------------------------------------
// resilience.rs — make SQ as resilient as phext itself
//
// Phext's anti-fragility is structural: segments are independent (library 1 has zero
// consequences for library 2's addresses), damage stays in its own segment, and when
// corruption happens most of the relative structure remains. The format itself carries
// NO error detection — detection lives one layer up, in hashes and seals. SQ is that
// layer. This module supplies what the format's structure makes possible:
//
//   * per-segment loading at library rank, with faults isolated and named by frame
//   * a load-time hash per segment (segment identity = hash + frame)
//   * verify: re-hash the file on disk and name any segment that changed or no
//     longer parses
//   * last-good retention: a segment that fails on reload keeps serving its previous
//     scrolls, and the retention is REPORTED as last-good, never dressed as current
//   * no silent empty map: a file that cannot be read at all is a named fatal fault,
//     and the caller keeps serving the previous good map
//
// SEAM (libphext 0.6.7): this module is the SQ-side vendored loader the parallel-load
// evaluation (LIBPHEXT-EVALUATION.md) anticipated. It segments on LIBRARY_BREAK and
// parses each segment with phext::explode, remapping the library component. When
// libphext 0.6.7 ships explode_par / the byte-level entry with SegmentFault results,
// this module's load_bytes() is the swap point: SQ keeps the fault register, the
// retention policy, and the verify surface; the walk moves into the library.
// -----------------------------------------------------------------------------------------------------------

use libphext::phext;
use std::collections::HashMap;

/// libphext LIBRARY_BREAK byte (0x01) — the highest-rank break; segments split here.
pub const LIBRARY_BREAK: u8 = 0x01;
/// libphext CHAIN_BREAK / CHAIN_CLOSE bytes — stream framing, not segment content.
pub const CHAIN_BREAK: u8 = 0x02;
pub const CHAIN_CLOSE: u8 = 0x03;

/// A segment that failed to load, named by its frame (the coordinate of its first
/// scroll — for a library segment, L.1.1/1.1.1/1.1.1) and its byte range in the file.
#[derive(Clone, Debug)]
pub struct SegmentFault {
    pub frame: phext::Coordinate,
    pub byte_start: usize,
    pub byte_end: usize,
    pub kind: String,
    pub detail: String,
    /// True when the previous good scrolls for this frame are being served in place
    /// of the failed segment. Always reported; never silent.
    pub last_good_retained: bool,
}

/// A segment that loaded: its identity is (frame, hash).
#[derive(Clone, Debug)]
pub struct SegmentInfo {
    pub frame: phext::Coordinate,
    pub byte_start: usize,
    pub byte_end: usize,
    pub hash: u64,
    pub scrolls: usize,
}

/// The outcome of one load pass. `fatal` is set when the file could not be read at
/// all; in that case `map` is whatever the caller supplied as last-good (or empty,
/// with the fatal fault registered — never a fake success).
#[derive(Clone, Debug)]
pub struct LoadOutcome {
    pub map: HashMap<phext::Coordinate, String>,
    pub segments: Vec<SegmentInfo>,
    pub faults: Vec<SegmentFault>,
    pub fatal: Option<String>,
}

/// FNV-1a 64-bit — deterministic across runs and processes (segment identity must be
/// comparable between load time and verify time). Change detection, not cryptography.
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

/// Split a phext byte stream into library segments. Returns (byte_start, byte_end)
/// content ranges — the LIBRARY_BREAK bytes themselves belong to no segment's
/// content; segment i's content begins right after the i-th break.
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

/// True when the stream carries chain framing (0x02 / 0x03). Chain-framed files keep
/// the legacy fetch_source path in main.rs; the seam is documented in REPORT.md.
pub fn has_chain_framing(bytes: &[u8]) -> bool {
    bytes.iter().any(|b| *b == CHAIN_BREAK || *b == CHAIN_CLOSE)
}

/// Load a phext from bytes, one library segment at a time.
///
/// Each segment is UTF-8 validated and exploded independently; its coordinates are
/// remapped by the segment's library index. A segment that fails validation becomes
/// a SegmentFault named by frame — its siblings load normally. When `previous`
/// (the last good map) is supplied, scrolls belonging to a faulted segment's library
/// are retained from it and the fault is marked last_good_retained.
pub fn load_bytes(bytes: &[u8], previous: Option<&HashMap<phext::Coordinate, String>>) -> LoadOutcome {
    let mut outcome = LoadOutcome {
        map: HashMap::new(),
        segments: Vec::new(),
        faults: Vec::new(),
        fatal: None,
    };
    let ranges = segment_ranges(bytes);
    for (index, (start, end)) in ranges.iter().enumerate() {
        let frame = segment_frame(index);
        let slice = &bytes[*start..*end];
        match String::from_utf8(slice.to_vec()) {
            Ok(text) => {
                let sub = phext::explode(&text);
                let mut count = 0usize;
                for (mut coord, scroll) in sub {
                    coord.z.library = index + 1;
                    outcome.map.insert(coord, scroll);
                    count += 1;
                }
                outcome.segments.push(SegmentInfo {
                    frame,
                    byte_start: *start,
                    byte_end: *end,
                    hash: segment_hash(slice),
                    scrolls: count,
                });
            }
            Err(e) => {
                outcome.faults.push(SegmentFault {
                    frame,
                    byte_start: *start,
                    byte_end: *end,
                    kind: "InvalidUtf8".to_string(),
                    detail: format!(
                        "invalid utf-8 at byte {} of segment (file byte {})",
                        e.utf8_error().valid_up_to(),
                        start + e.utf8_error().valid_up_to()
                    ),
                    last_good_retained: false,
                });
            }
        }
    }
    // Last-good retention for faulted segments: previous scrolls in the faulted
    // library are served, and the retention is flagged on the fault itself.
    if let Some(prev) = previous {
        for fault in outcome.faults.iter_mut() {
            let library = fault.frame.z.library;
            let mut retained = 0usize;
            for (coord, scroll) in prev.iter() {
                if coord.z.library == library {
                    outcome.map.insert(*coord, scroll.clone());
                    retained += 1;
                }
            }
            fault.last_good_retained = retained > 0;
            if retained > 0 {
                fault.detail = format!(
                    "{}; serving {} last-good scroll(s) for this frame",
                    fault.detail, retained
                );
            }
        }
    }
    outcome
}

/// The fault (if any) whose library frame contains `coord`. Used by the select path:
/// a coordinate absent from the map because its segment faulted must answer with the
/// fault, never with an empty body.
pub fn fault_for_coordinate<'a>(faults: &'a [SegmentFault], coord: &phext::Coordinate) -> Option<&'a SegmentFault> {
    faults.iter().find(|f| f.frame.z.library == coord.z.library)
}

/// The human-readable fault register: the surface /api/v2/faults and /api/v2/status
/// expose. `load_error` is the whole-file fatal fault, when one is in effect.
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
            out += &format!(
                "- frame {} bytes {}..{} {}: {}{}\n",
                f.frame, f.byte_start, f.byte_end, f.kind, f.detail,
                if f.last_good_retained { " [LAST-GOOD RETAINED]" } else { "" }
            );
        }
    }
    out
}

/// Verify the loaded segments against the file currently on disk: re-segment,
/// re-hash, re-validate. Names every segment that changed, vanished, appeared, or
/// no longer parses. This is the detection layer the format itself does not carry.
pub fn verify_file(path: &str, loaded: &[SegmentInfo]) -> String {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => return format!("Verify: FATAL — cannot read {}: {}\n", path, e),
    };
    if has_chain_framing(&bytes) {
        return "Verify: chain-framed file — segment verify not applicable (legacy load path)\n".to_string();
    }
    let ranges = segment_ranges(&bytes);
    let mut out = String::new();
    let mut ok = 0usize;
    let mut problems = 0usize;
    for (index, info) in loaded.iter().enumerate() {
        match ranges.get(index) {
            None => {
                out += &format!("- frame {} MISSING on disk (file now has {} segment(s))\n", info.frame, ranges.len());
                problems += 1;
            }
            Some((start, end)) => {
                let slice = &bytes[*start..*end];
                if String::from_utf8(slice.to_vec()).is_err() {
                    out += &format!("- frame {} NO LONGER PARSES (invalid utf-8 in bytes {}..{})\n", info.frame, start, end);
                    problems += 1;
                } else if segment_hash(slice) != info.hash {
                    out += &format!("- frame {} CHANGED on disk (hash {:016x} -> {:016x})\n",
                        info.frame, info.hash, segment_hash(slice));
                    problems += 1;
                } else {
                    ok += 1;
                }
            }
        }
    }
    if ranges.len() > loaded.len() {
        out += &format!("- {} new segment(s) on disk beyond the loaded {}\n", ranges.len() - loaded.len(), loaded.len());
        problems += 1;
    }
    format!("Verify: {} segment(s) OK, {} problem(s)\n{}", ok, problems, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        // library 1: two scrolls; library 2: one scroll; library 3: one scroll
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
    fn segmented_load_matches_explode() {
        let bytes = sample();
        let text = String::from_utf8(bytes.clone()).unwrap();
        let expected = phext::explode(&text);
        let outcome = load_bytes(&bytes, None);
        assert!(outcome.faults.is_empty());
        assert_eq!(outcome.map, expected);
        assert_eq!(outcome.segments.len(), 3);
    }

    #[test]
    fn invalid_segment_isolated_by_frame() {
        let mut bytes = sample();
        // poison library 2's content with invalid utf-8
        let pos = bytes.iter().position(|b| *b == b'g').unwrap();
        bytes[pos] = 0xFF;
        bytes[pos + 1] = 0xFE;
        let outcome = load_bytes(&bytes, None);
        assert_eq!(outcome.faults.len(), 1);
        assert_eq!(outcome.faults[0].frame.z.library, 2);
        // libraries 1 and 3 stand
        assert!(outcome.map.values().any(|s| s == "alpha"));
        assert!(outcome.map.values().any(|s| s == "delta"));
        assert!(!outcome.map.values().any(|s| s.contains("gamma")));
    }

    #[test]
    fn last_good_retained_and_reported() {
        let good = load_bytes(&sample(), None);
        let mut bytes = sample();
        let pos = bytes.iter().position(|b| *b == b'g').unwrap();
        bytes[pos] = 0xFF;
        let outcome = load_bytes(&bytes, Some(&good.map));
        assert_eq!(outcome.faults.len(), 1);
        assert!(outcome.faults[0].last_good_retained);
        assert!(outcome.map.values().any(|s| s == "gamma"));
    }

    #[test]
    fn hash_detects_change() {
        let a = segment_hash(b"gamma");
        let b = segment_hash(b"gammb");
        assert_ne!(a, b);
        assert_eq!(a, segment_hash(b"gamma"));
    }
}
