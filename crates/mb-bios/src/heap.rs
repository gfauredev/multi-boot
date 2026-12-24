//! Global allocator over a fixed RAM range (above 1 MiB).
use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::NonNull;

use linked_list_allocator::Heap;

struct Global(UnsafeCell<Heap>);
// SAFETY: single-threaded loader without interrupts in protected mode.
unsafe impl Sync for Global {}

#[global_allocator]
static HEAP: Global = Global(UnsafeCell::new(Heap::empty()));

/// # Safety
/// `[start, start+size)` must be unused RAM, and this called once.
pub unsafe fn init(start: usize, size: usize) {
    // SAFETY: per the function contract.
    unsafe { (*HEAP.0.get()).init(start as *mut u8, size) }
}

unsafe impl GlobalAlloc for Global {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: see `Global`.
        let heap = unsafe { &mut *self.0.get() };
        heap.allocate_first_fit(layout)
            .map_or(core::ptr::null_mut(), NonNull::as_ptr)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: see `Global`; `ptr` came from `alloc` with `layout`.
        unsafe { (*self.0.get()).deallocate(NonNull::new_unchecked(ptr), layout) }
    }
}
