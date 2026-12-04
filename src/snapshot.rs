//-------------------------------------------------------------------------------------------------------------
// snapshot.rs — disk inflow for SQ 0.7.0: memory-mapped, page-aligned, snapshot semantics.
//
// Will's directives (2026-12-03):
//   * "for data flowing in from disk, use memory-mapped I/O aligned to a 4 KB physical
//     page size — not related to scroll parsing at all — just to efficiently move bytes
//     off disk."
//   * "mmap for parsing — once we've loaded we can release the read lock."
//   * "eliminate every unnecessary disk and RAM read."
//
// The design that answers them:
//   * The file is mapped ONCE (memmap2 — an existing, audited SQ dependency; the
//     mapping is 4 KB page-aligned by construction). The mapping IS the resident
//     buffer (level 2 of the two-level map); segment bookkeeping records
//     page-aligned extents over it. There is no second read for validation,
//     counting, or framing — all of that derives from the scan of the mapped bytes.
//   * An advisory shared flock is held ONLY for the map+parse window — long enough
//     to guarantee the parsed bytes are one consistent state of the file. The
//     caller releases it the moment load completes; the hosted state (mapping +
//     index) is self-contained and owes the file nothing until an explicit reload
//     or verify. Replacing or editing a hosted file is a NORMAL event thereafter:
//     a rename-swap leaves the loaded state untouched; an in-place edit is caught
//     by the verify/hash layer, not by corrupting the host. (This retires the
//     historical shut-SQ-down-before-replacing-its-file wedge.)
//   * SIGBUS discipline: a file truncated under a live mapping faults (SIGBUS) on
//     the first touch of a page beyond the new EOF. The load window therefore
//     (a) pre-touches every page of the mapping exactly once, on the loading
//     thread, under a SIGBUS guard that converts a fault into a named load fault
//     (ChangedUnderMapping) instead of a crash, and (b) re-checks the file length
//     after the pre-touch. Once every page is resident, later truncation cannot
//     fault the host: serving touches only resident pages, and the snapshot keeps
//     serving the bytes it loaded — detection of the change belongs to verify.
//-------------------------------------------------------------------------------------------------------------

use std::sync::Arc;

/// Physical page size the inflow is aligned to (Will, 2026-12-03).
pub const PAGE_SIZE: usize = 4096;

pub fn page_align_down(value: usize) -> usize {
    value & !(PAGE_SIZE - 1)
}

pub fn page_align_up(value: usize) -> usize {
    page_align_down(value + PAGE_SIZE - 1)
}

/// Why a snapshot could not be taken. Every variant is a named fault at the
/// load surface — never a silent empty map, never a crash.
#[derive(Debug)]
pub enum SnapshotError {
    /// The file could not be opened/read at all (missing, permissions, ...).
    Open(String),
    /// The file exists but is empty — there is nothing to map. The caller
    /// hosts an empty store for it (an empty phext is a valid phext).
    Empty,
    /// mmap itself failed.
    Map(String),
    /// The file changed size while it was being mapped / pre-touched — the
    /// bytes under the mapping are not one consistent state. Named fault;
    /// the caller keeps serving last-good.
    ChangedUnderMapping,
}

/// The resident buffer: an ANONYMOUS mapping holding the snapshot's one
/// copy of the bytes (copied in from the file mapping during the load
/// window — see take_snapshot for why a file-backed mapping cannot be
/// trusted to keep them). The snapshot owes the file nothing, and no
/// later truncation, rewrite, or edit of the source file can fault or
/// alter the hosted bytes. Shared references only ever read, which is
/// what makes the Sync impl sound.
pub struct ResidentBuffer {
    mapping: memmap2::MmapMut,
    /// Set when a guarded access caught a SIGBUS: the source file changed
    /// under the mapping (e.g. truncated in place) and pages beyond its
    /// new end are gone. A poisoned buffer answers faults, never crashes,
    /// and never serves from a dead page again.
    poisoned: std::sync::atomic::AtomicBool,
}

impl ResidentBuffer {
    /// Raw bytes. LOAD-TIME USE ONLY, under the caller's SIGBUS guard:
    /// after load, every touch of the mapping goes through guarded_copy.
    pub fn bytes(&self) -> &[u8] {
        &self.mapping[..]
    }
    pub fn len(&self) -> usize {
        self.mapping.len()
    }
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.load(std::sync::atomic::Ordering::SeqCst)
    }
    /// Copy `range` out of the mapping under the SIGBUS guard. Returns
    /// None when the buffer is poisoned or the copy faults — the caller
    /// answers with a named fault state, not a crash. This is the ONLY
    /// post-load touch point of the mapping.
    pub fn guarded_copy(&self, range: std::ops::Range<usize>) -> Option<Vec<u8>> {
        if self.is_poisoned() || range.end > self.mapping.len() {
            return None;
        }
        let base = self.mapping.as_ptr();
        let copied = sigbus::guarded(|| unsafe {
            std::slice::from_raw_parts(base.add(range.start), range.end - range.start).to_vec()
        });
        match copied {
            Ok(bytes) => Some(bytes),
            Err(()) => {
                self.poisoned.store(true, std::sync::atomic::Ordering::SeqCst);
                None
            }
        }
    }
}

/// Run `f` under this thread's SIGBUS guard (see the sigbus module).
/// Load paths wrap their whole parse in this; Err(()) means a page
/// faulted — the source changed under its mapping mid-load.
pub fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, ()> {
    sigbus::guarded(f)
}

unsafe impl Send for ResidentBuffer {}
unsafe impl Sync for ResidentBuffer {}

impl std::fmt::Debug for ResidentBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ResidentBuffer({} bytes)", self.mapping.len())
    }
}

/// A live snapshot: the resident buffer plus the file handle that carries
/// the read lock. The lock is released by `release()` (or by dropping the
/// guard); the buffer itself is reference-counted and outlives the guard
/// inside the hosted segment stores.
pub struct Snapshot {
    pub buffer: Arc<ResidentBuffer>,
    pub len: usize,
    file: Option<std::fs::File>,
}

impl Snapshot {
    /// The snapshot's bytes (the resident buffer).
    pub fn bytes(&self) -> &[u8] {
        self.buffer.bytes()
    }

    /// Release the read lock. Called the moment load completes: from here
    /// the hosted state is self-contained and the file is free for writers.
    pub fn release(&mut self) {
        if let Some(file) = self.file.take() {
            unlock_shared(&file);
            drop(file);
        }
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        self.release();
    }
}

fn lock_shared(file: &std::fs::File) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_SH);
    }
}

fn unlock_shared(file: &std::fs::File) {
    use std::os::unix::io::AsRawFd;
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
}

// -------------------------------------------------------------------------------------------------------------
// SIGBUS guard: a thread-local STACK of setjmp environments, one per live
// guarded region. If a page faults (file truncated under the mapping), the
// handler longjmps to the innermost live environment and that region fails
// as a named fault (ChangedUnderMapping at snapshot time; a poisoned buffer
// or a faulted unit after load).
//
// Two rules make this sound, and the first cut violated both (B-SQ-SEGV —
// the test-suite segfault in truncate_under_mapping_no_crash):
//   1. setjmp is called in guarded()s OWN frame, which stays live for the
//      whole region. (The first cut called it inside a with() closure;
//      longjmp then landed in a frame that had already returned.)
//   2. Guarded regions NEST (host load -> per-unit parse -> guarded copy),
//      so environments form a stack: a nested region pushes its own env
//      and pops it on exit, never clobbering or disarming the outer one.
//      (The first cut kept one env and one armed flag; a nested region
//      overwrote the outer env and disarmed the outer guard on exit.)
// Longjmp skips Rust destructors on the guarded path — guarded regions are
// kept free of values that own resources (raw pointer reads and index
// builds over resident bytes) and must not panic, so the skip is a leak
// of nothing.
// -------------------------------------------------------------------------------------------------------------
mod sigbus {
    use std::cell::UnsafeCell;

    // The libc crate does not export setjmp/longjmp for this target, so the
    // FFI is declared here directly. glibc's x86_64 jmp_buf is 156 bytes;
    // the buffer is oversized (256 bytes) and only ever handed to
    // setjmp/longjmp as an opaque pointer.
    #[repr(C)]
    pub struct JmpBuf {
        _opaque: [u64; 32],
    }

    extern "C" {
        fn setjmp(env: *mut JmpBuf) -> libc::c_int;
        fn longjmp(env: *mut JmpBuf, val: libc::c_int) -> !;
    }

    /// Maximum guard nesting depth per thread. The real call graph nests
    /// at most 3 deep (host load guard -> per-unit guard -> guarded copy).
    const MAX_DEPTH: usize = 16;

    struct EnvStack {
        bufs: [std::mem::MaybeUninit<JmpBuf>; MAX_DEPTH],
        depth: usize,
    }

    thread_local! {
        static STACK: UnsafeCell<EnvStack> = UnsafeCell::new(EnvStack {
            bufs: std::array::from_fn(|_| std::mem::MaybeUninit::uninit()),
            depth: 0,
        });
    }

    /// Pop the innermost env (guarded() calls this on both of its exits).
    fn pop_env() {
        STACK.with(|s| unsafe {
            let stack = &mut *s.get();
            stack.depth = stack.depth.saturating_sub(1);
        });
    }

    extern "C" fn handler(sig: libc::c_int) {
        // Fault on a thread with a live guarded region: longjmp to the
        // INNERMOST env. guarded() pops it when it resumes; outer regions
        // stay armed below it. The handler does not pop — it never returns
        // to the faulting instruction.
        let top: *mut JmpBuf = STACK.with(|s| unsafe {
            let stack = &mut *s.get();
            if stack.depth == 0 {
                std::ptr::null_mut()
            } else {
                stack.bufs[stack.depth - 1].as_mut_ptr()
            }
        });
        if !top.is_null() {
            unsafe { longjmp(top, 1) };
        }
        // Not armed on this thread: restore the default disposition and
        // re-raise, so a genuine unrelated SIGBUS behaves as it always has.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }

    pub fn install_handler() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as usize;
            action.sa_flags = libc::SA_NODEFER;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGBUS, &action, std::ptr::null_mut());
        });
    }

    /// Run `f` with the guard armed on this thread. Err(()) means a SIGBUS
    /// was caught (the guarded region faulted).
    pub fn guarded<T>(f: impl FnOnce() -> T) -> Result<T, ()> {
        install_handler();
        // Push this region's env and take its raw pointer BEFORE setjmp.
        // `env` is assigned once, before setjmp, and never modified after,
        // so its value is well-defined on the longjmp path.
        let env: *mut JmpBuf = STACK.with(|s| unsafe {
            let stack = &mut *s.get();
            if stack.depth >= MAX_DEPTH {
                return std::ptr::null_mut();
            }
            let idx = stack.depth;
            stack.depth += 1;
            stack.bufs[idx].write(std::mem::zeroed());
            stack.bufs[idx].as_mut_ptr()
        });
        if env.is_null() {
            // Nesting beyond MAX_DEPTH (unreachable in the current call
            // graph): run unguarded rather than corrupt the stack.
            return Ok(f());
        }
        // setjmp is called HERE, in guarded()'s own frame — the frame that
        // runs f() and is therefore still live if longjmp lands here.
        let jumped = unsafe { setjmp(env) };
        if jumped != 0 {
            pop_env();
            return Err(());
        }
        let out = f();
        pop_env();
        Ok(out)
    }
}

/// Take a snapshot of `path`: open, shared-lock, map the file, copy its
/// bytes into an anonymous mapping under the SIGBUS guard, re-check the
/// length. The returned guard holds the read lock; the caller releases it
/// when load completes.
pub fn take_snapshot(path: &str) -> Result<Snapshot, SnapshotError> {
    let file = std::fs::File::open(path)
        .map_err(|e| SnapshotError::Open(format!("Failed to read {}: {}", path, e)))?;
    lock_shared(&file);
    let len = file
        .metadata()
        .map_err(|e| SnapshotError::Open(format!("Failed to stat {}: {}", path, e)))?
        .len() as usize;
    if len == 0 {
        unlock_shared(&file);
        return Err(SnapshotError::Empty);
    }
    // Disk inflow is memory-mapped (Addendum 5): the file is mapped
    // read-only and its bytes are copied ONCE into an ANONYMOUS mapping,
    // which becomes the resident buffer. The copy — not a file-backed
    // mapping — is what makes the snapshot self-contained. A file-backed
    // MAP_PRIVATE mapping was tried first (pre-touch write-back to force
    // COW per page) and does NOT survive the source file being truncated:
    // truncate zaps the mapping's page tables (unmap_mapping_range), so
    // later touches re-fault onto the NEW file content — hosted bytes
    // silently change, or fault past the new EOF (measured on the hub,
    // 2026-12-04; the root cause of retained segments serving empty).
    // Anonymous pages owe the file nothing: no later truncation, rewrite,
    // or edit of the source can fault or alter them.
    let source_map = unsafe { memmap2::MmapOptions::new().map(&file) }
        .map_err(|e| SnapshotError::Map(format!("Failed to map {}: {}", path, e)))?;
    let mut mapping = memmap2::MmapOptions::new()
        .len(len)
        .map_anon()
        .map_err(|e| SnapshotError::Map(format!("Failed to allocate snapshot for {}: {}", path, e)))?;
    // The bytes' one move into RAM, under the SIGBUS guard: if the source
    // is truncated mid-copy, the faulting read is caught and the snapshot
    // attempt fails as ChangedUnderMapping — a named fault, never a
    // crash. The file mapping is dropped at the end of this function; the
    // read lock is released by the caller's release().
    let copied = sigbus::guarded(|| unsafe {
        std::ptr::copy_nonoverlapping(source_map.as_ptr(), mapping.as_mut_ptr(), len);
    });
    if copied.is_err() {
        unlock_shared(&file);
        return Err(SnapshotError::ChangedUnderMapping);
    }
    drop(source_map);
    let buffer = Arc::new(ResidentBuffer {
        mapping,
        poisoned: std::sync::atomic::AtomicBool::new(false),
    });
    let len_after = file.metadata().map(|m| m.len() as usize).unwrap_or(usize::MAX);
    if len_after != len {
        unlock_shared(&file);
        return Err(SnapshotError::ChangedUnderMapping);
    }
    Ok(Snapshot { buffer, len, file: Some(file) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_alignment() {
        assert_eq!(page_align_down(0), 0);
        assert_eq!(page_align_down(4097), 4096);
        assert_eq!(page_align_up(1), 4096);
        assert_eq!(page_align_up(4096), 4096);
        assert_eq!(page_align_up(4097), 8192);
    }

    #[test]
    fn snapshot_round_trip_and_lock_released() {
        let dir = std::env::temp_dir().join(format!("sq-snap-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("sample.phext");
        let _ = std::fs::write(&path, b"alpha\x17beta");
        let path_str = path.to_string_lossy().to_string();
        let mut snap = take_snapshot(&path_str).expect("snapshot");
        assert_eq!(snap.bytes(), b"alpha\x17beta");
        snap.release();
        // After release, an exclusive lock is immediately available even
        // though the mapping (the hosted snapshot) is still alive.
        let file = std::fs::File::open(&path).unwrap();
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(rc, 0, "exclusive lock must be free after release");
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        // The snapshot still serves its bytes after a rename-swap.
        let _ = std::fs::write(dir.join("new.phext"), b"gamma");
        let _ = std::fs::rename(dir.join("new.phext"), &path);
        assert_eq!(snap.bytes(), b"alpha\x17beta");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_missing_and_empty() {
        match take_snapshot("/nonexistent/definitely-missing.phext") {
            Err(SnapshotError::Open(_)) => {}
            other => panic!("expected Open fault, got {:?}", other.map(|_| "ok")),
        }
        let dir = std::env::temp_dir().join(format!("sq-snap-empty-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("empty.phext");
        let _ = std::fs::write(&path, b"");
        match take_snapshot(path.to_str().unwrap()) {
            Err(SnapshotError::Empty) => {}
            other => panic!("expected Empty, got {:?}", other.map(|_| "ok")),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn snapshot_survives_inplace_rewrite() {
        let dir = std::env::temp_dir().join(format!("sq-snap-probe-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("rw.phext");
        let data = vec![b'x'; 3 * PAGE_SIZE + 100];
        let _ = std::fs::write(&path, &data);
        let path_str = path.to_string_lossy().to_string();
        let mut snap = take_snapshot(&path_str).expect("snapshot");
        snap.release();
        // in-place rewrite, same length (what the fault-injection harness does)
        let data2 = vec![b'y'; 3 * PAGE_SIZE + 100];
        let _ = std::fs::write(&path, &data2);
        let raw_ok = snap.bytes()[3 * PAGE_SIZE] == b'x';
        let copy = snap.buffer.guarded_copy(3 * PAGE_SIZE..3 * PAGE_SIZE + 50);
        eprintln!("PROBE raw_old_byte={} copy_is_some={} poisoned={}",
            raw_ok, copy.is_some(), snap.buffer.is_poisoned());
        assert!(copy.is_some(), "guarded_copy after in-place rewrite returned None");
        assert!(copy.unwrap().iter().all(|&b| b == b'x'), "snapshot bytes changed by rewrite");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncate_under_mapping_no_crash() {
        // Map a multi-page file, truncate it in place, then touch the tail
        // through the guarded access path: the snapshot is anonymous, so
        // it keeps serving the ORIGINAL bytes — the truncation is a disk
        // event, visible to /verify and to the NEXT load, never to the
        // hosted snapshot. (The first cut kept a file-backed mapping and
        // this test expected the tail touch to fault + poison; truncate
        // zapping the mapping's pages is exactly the mechanism that made
        // retained segments serve empty, so the expectation inverted with
        // the fix.) A fresh snapshot of the truncated file sees the new
        // length.
        let dir = std::env::temp_dir().join(format!("sq-snap-trunc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("big.phext");
        let data = vec![b'x'; 3 * PAGE_SIZE + 100];
        let _ = std::fs::write(&path, &data);
        let path_str = path.to_string_lossy().to_string();
        let mut snap = take_snapshot(&path_str).expect("snapshot");
        snap.release();
        // pre-truncate, guarded access serves the tail fine
        let tail = snap.buffer.guarded_copy(3 * PAGE_SIZE..3 * PAGE_SIZE + 50).expect("tail before truncate");
        assert!(tail.iter().all(|&b| b == b'x'));
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(10).unwrap();
        drop(file);
        // touch the tail again: the original bytes, not a fault
        let after = snap.buffer.guarded_copy(3 * PAGE_SIZE..3 * PAGE_SIZE + 50)
            .expect("tail after truncate: snapshot must be self-contained");
        assert!(after.iter().all(|&b| b == b'x'));
        assert!(!snap.buffer.is_poisoned());
        // a fresh snapshot observes the truncated file
        let snap2 = take_snapshot(&path_str).expect("snapshot of truncated file");
        assert_eq!(snap2.len, 10);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
