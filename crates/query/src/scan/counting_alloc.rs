//! A global allocator that counts, for the tests that assert an allocation
//! did not happen.

/// Counts every allocation this thread makes; otherwise the same allocator
/// a release build uses. Test builds only.
///
/// Per thread, not per process, because tests run alongside each other and a
/// shared counter would pick up the rest of the suite. The cell is
/// `const`-initialised and has no destructor, so reading it cannot allocate
/// or recurse back into here.
#[cfg(test)]
#[global_allocator]
pub(super) static COUNTING: Counting = Counting;

#[cfg(test)]
pub(super) struct Counting;

#[cfg(test)]
thread_local! {
    static ALLOCATIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(all(test, unix))]
pub(super) const INNER: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;
#[cfg(all(test, not(unix)))]
pub(super) const INNER: std::alloc::System = std::alloc::System;

#[cfg(test)]
impl Counting {
    pub(super) fn note() {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
    }

    /// Allocations this thread has made so far.
    pub(super) fn so_far() -> u64 {
        ALLOCATIONS.with(std::cell::Cell::get)
    }
}

#[cfg(test)]
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        Counting::note();
        unsafe { std::alloc::GlobalAlloc::alloc(&INNER, layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::GlobalAlloc::dealloc(&INNER, ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
        Counting::note();
        unsafe { std::alloc::GlobalAlloc::alloc_zeroed(&INNER, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
        Counting::note();
        unsafe { std::alloc::GlobalAlloc::realloc(&INNER, ptr, layout, new_size) }
    }
}
