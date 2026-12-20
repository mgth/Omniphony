//! The SOFA browser reads a set's licence line without allocating what the
//! file's datasets declare (#1035).
//!
//! A dataset's elements are allocated at the size its dataspace declares, not
//! at the size the file holds, so a file of a hundred kilobytes can declare
//! gigabytes. The fixture here is the renderer's chunked room set with two
//! dataspaces rewritten in memory: `Data.IR` and `Data.Delay` each declare
//! about 2 GiB. Reading the attributes must not allocate what those variables
//! declare, which this test binary measures with its own allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::Path;

use omniphony_studio_core::host::commands::sofa::file_meta;

/// The system allocator, counting on the calling thread the largest single
/// request and the sum of all of them, while [`measure`] runs.
struct Counting;

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static LARGEST: Cell<usize> = const { Cell::new(0) };
    static TOTAL: Cell<usize> = const { Cell::new(0) };
}

fn record(size: usize) {
    // `try_with`: an allocation made while the thread's locals are torn down
    // is not counted rather than a panic inside the allocator.
    if ARMED.try_with(Cell::get).unwrap_or(false) {
        let _ = LARGEST.try_with(|l| l.set(l.get().max(size)));
        let _ = TOTAL.try_with(|t| t.set(t.get().saturating_add(size)));
    }
}

// SAFETY: every call is forwarded to `System` unchanged; `record` only
// touches const-initialised thread locals, which never allocate.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        record(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Run `f` on this thread; its result, and the largest single allocation and
/// the total allocated meanwhile, in bytes.
fn measure<T>(f: impl FnOnce() -> T) -> (T, usize, usize) {
    LARGEST.with(|l| l.set(0));
    TOTAL.with(|t| t.set(0));
    ARMED.with(|a| a.set(true));
    let out = f();
    ARMED.with(|a| a.set(false));
    (out, LARGEST.with(Cell::get), TOTAL.with(Cell::get))
}

fn fixture() -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../omniphony-renderer/renderer/tests/sofa/chunked_multispeaker_brir.sofa");
    std::fs::read(path).unwrap()
}

/// A dataspace message's current extent followed by its maximum one, as the
/// 64-bit values of this fixture.
fn extents(dims: &[u64]) -> Vec<u8> {
    let one: Vec<u8> = dims.iter().flat_map(|d| d.to_le_bytes()).collect();
    [one.clone(), one].concat()
}

/// Rewrite the one dataspace of `bytes` whose extents are `from` to `to`.
fn redeclare(bytes: &mut [u8], from: &[u64], to: &[u64]) {
    let (from, to) = (extents(from), extents(to));
    let at: Vec<_> = bytes
        .windows(from.len())
        .enumerate()
        .filter(|(_, w)| *w == from.as_slice())
        .map(|(i, _)| i)
        .collect();
    assert_eq!(at.len(), 1, "one dataspace of extents {from:?}");
    bytes[at[0]..at[0] + to.len()].copy_from_slice(&to);
}

/// What each crafted dataset declares: 2 GiB of 8-byte elements, under the
/// reader's 4 GiB per dataset and 1,000,000 per dimension, so that it is the
/// size a reader would allocate rather than one it refuses.
const DECLARED: u64 = 2 << 30;
/// `Data.IR`, `[M][R][E][N]`: 1024 × 2 × 3 × 43,690 elements, 2 GiB less 32 KiB.
const IR: [u64; 4] = [1024, 2, 3, 43_690];
/// `Data.Delay`, `[M][R][E]`: 524,288 × 4 × 128 elements, 2 GiB.
const DELAY: [u64; 3] = [524_288, 4, 128];

#[test]
fn a_set_declaring_gigabytes_gets_its_attributes_without_allocating_them() {
    let original = fixture();
    let mut crafted = original.clone();
    // `Data.IR`: 6 × 2 × 3 × 1000 doubles, chunked; `Data.Delay`: 1 × 2 × 3,
    // chunked. The chunks stay as they are: only the declarations grow.
    for dims in [&IR[..], &DELAY[..]] {
        let bytes = dims.iter().product::<u64>() * 8;
        assert!(
            bytes > DECLARED - (1 << 16) && bytes <= DECLARED,
            "{dims:?}"
        );
    }
    redeclare(&mut crafted, &[6, 2, 3, 1000], &IR);
    redeclare(&mut crafted, &[1, 2, 3], &DELAY);

    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    };
    let plain = write("plain.sofa", &original);
    let path = write("crafted.sofa", &crafted);

    let expected = file_meta(&plain);
    assert!(!expected.license.is_empty(), "{expected:?}");

    let started = std::time::Instant::now();
    let (meta, largest, total) = measure(|| file_meta(&path));
    let elapsed = started.elapsed();
    eprintln!(
        "crafted set: largest allocation {largest} B, {total} B in all, {elapsed:?} \
         (file {} B, declared about {DECLARED} B twice)",
        crafted.len()
    );

    // Its attributes, as the untouched file's.
    assert_eq!(meta.license, expected.license);
    assert_eq!(meta.author, expected.author);
    assert_eq!(meta.organization, expected.organization);
    // The file is read whole, into a buffer of its length; nothing else comes
    // near it, and nothing near what the variables declare. The bounds leave
    // room for a reader that has to grow its buffer to the end of the file.
    let file = crafted.len();
    assert!(
        largest <= 2 * file + 64 * 1024,
        "largest allocation {largest} B"
    );
    assert!(total <= 8 * file + (1 << 20), "{total} B allocated in all");
}
