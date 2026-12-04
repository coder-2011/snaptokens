use std::{
    alloc::{self, Layout},
    ops::{Deref, DerefMut},
    ptr::NonNull,
};

/// Marks slot types that are valid, and empty, as all-zero bytes.
///
/// # Safety
///
/// The all-zero bit pattern must be a valid `Self`.
pub(super) unsafe trait Zeroable: Copy {}

// Fixed-length slot table that starts all-zero without being written. On Linux with
// `huge-pages`, tables of at least 2 MiB are mapped 2 MiB-aligned and advised
// MADV_HUGEPAGE before their first touch, so the kernel can fault whole huge pages on
// demand; everything else comes zeroed from the global allocator.
pub(super) struct HugePageBuf<T: Zeroable> {
    ptr: NonNull<T>,
    len: usize,
}

// SAFETY: the buffer exclusively owns its `T`s, like `Box<[T]>`.
unsafe impl<T: Zeroable + Send> Send for HugePageBuf<T> {}
// SAFETY: shared access only hands out `&T`, like `Box<[T]>`.
unsafe impl<T: Zeroable + Sync> Sync for HugePageBuf<T> {}

impl<T: Zeroable> HugePageBuf<T> {
    pub(super) fn zeroed(len: usize) -> Self {
        let layout = Self::layout(len);
        if layout.size() == 0 {
            return Self {
                ptr: NonNull::dangling(),
                len,
            };
        }
        // SAFETY: the layout has a nonzero size.
        let ptr = unsafe { os::alloc_zeroed(layout) };
        let Some(ptr) = NonNull::new(ptr.cast::<T>()) else {
            alloc::handle_alloc_error(layout)
        };
        // Zeroed bytes are `len` valid `T`s by the `Zeroable` contract.
        Self { ptr, len }
    }

    // Allocation and `Drop` derive the same layout from `len`.
    fn layout(len: usize) -> Layout {
        Layout::array::<T>(len).expect("slot table size overflows")
    }

    // Like `Vec::as_ptr`, borrows no slice on the way, so slot pointers handed out here
    // stay valid across later writes through the table.
    #[inline(always)]
    pub(super) fn as_ptr(&self) -> *const T {
        self.ptr.as_ptr()
    }

    // SAFETY: callers must prove the index is within the table.
    #[inline(always)]
    pub(super) unsafe fn get_unchecked(&self, index: usize) -> &T {
        debug_assert!(index < self.len, "HugePageBuf index out of bounds");
        unsafe { &*self.ptr.as_ptr().add(index) }
    }

    // SAFETY: callers must prove the index is within the table.
    #[inline(always)]
    pub(super) unsafe fn get_unchecked_mut(&mut self, index: usize) -> &mut T {
        debug_assert!(index < self.len, "HugePageBuf index out of bounds");
        unsafe { &mut *self.ptr.as_ptr().add(index) }
    }
}

impl<T: Zeroable> Drop for HugePageBuf<T> {
    fn drop(&mut self) {
        let layout = Self::layout(self.len);
        if layout.size() != 0 {
            // SAFETY: `zeroed` allocated this pointer with this exact layout; `T: Copy` needs no drop.
            unsafe { os::dealloc(self.ptr.as_ptr().cast(), layout) };
        }
    }
}

impl<T: Zeroable> Deref for HugePageBuf<T> {
    type Target = [T];

    #[inline(always)]
    fn deref(&self) -> &[T] {
        // SAFETY: `ptr` owns `len` initialized `T`s (dangling and aligned when the table is zero-sized).
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl<T: Zeroable> DerefMut for HugePageBuf<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut [T] {
        // SAFETY: as in `deref`, with exclusive access through `&mut self`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

// Miri cannot unmap part of a mapping, so it takes the portable path.
#[cfg(all(target_os = "linux", feature = "huge-pages", not(miri)))]
mod os {
    use std::{alloc::Layout, ptr};

    pub(super) const HUGE_PAGE_SIZE: usize = 1 << 21;

    // Length of the private mapping backing `layout`, or `None` when the global allocator
    // backs it. Both `alloc_zeroed` and `dealloc` decide through this one function.
    pub(super) fn mapped_len(layout: Layout) -> Option<usize> {
        // `Layout` caps sizes at `isize::MAX`, so rounding up by 2 MiB cannot overflow.
        (layout.size() >= HUGE_PAGE_SIZE && layout.align() <= HUGE_PAGE_SIZE)
            .then(|| layout.size().next_multiple_of(HUGE_PAGE_SIZE))
    }

    // SAFETY: `layout` must have a nonzero size.
    pub(super) unsafe fn alloc_zeroed(layout: Layout) -> *mut u8 {
        let Some(len) = mapped_len(layout) else {
            return unsafe { std::alloc::alloc_zeroed(layout) };
        };
        // The global allocator cannot do this: an over-aligned `alloc_zeroed` writes the
        // zeros itself, faulting every page before the advice below could apply.
        // Over-map by one huge page so a 2 MiB-aligned span of `len` bytes always fits.
        let raw = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len + HUGE_PAGE_SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return ptr::null_mut();
        }
        let lead = (raw as usize).wrapping_neg() & (HUGE_PAGE_SIZE - 1);
        // SAFETY: `lead < HUGE_PAGE_SIZE`, so `start..start + len` lies inside the mapping.
        // Base pages divide 2 MiB, so both trims cover whole unused pages of this mapping;
        // a failed trim only leaks address space.
        unsafe {
            let start = raw.cast::<u8>().add(lead);
            if lead != 0 {
                libc::munmap(raw, lead);
            }
            libc::munmap(start.add(len).cast(), HUGE_PAGE_SIZE - lead);
            // Best effort and before any touch: anonymous pages read as zero either way.
            libc::madvise(start.cast(), len, libc::MADV_HUGEPAGE);
            start
        }
    }

    // SAFETY: `ptr` must come from `alloc_zeroed(layout)` and must not be used afterwards.
    pub(super) unsafe fn dealloc(ptr: *mut u8, layout: Layout) {
        match mapped_len(layout) {
            // SAFETY: `alloc_zeroed` trimmed the mapping to exactly `ptr..ptr + len`.
            Some(len) => unsafe {
                libc::munmap(ptr.cast(), len);
            },
            None => unsafe { std::alloc::dealloc(ptr, layout) },
        }
    }
}

#[cfg(not(all(target_os = "linux", feature = "huge-pages", not(miri))))]
mod os {
    pub(super) use std::alloc::{alloc_zeroed, dealloc};
}

#[cfg(test)]
mod tests {
    use super::*;

    type Slot = [u64; 3];

    unsafe impl Zeroable for u8 {}
    unsafe impl Zeroable for Slot {}

    const MIB: usize = 1 << 20;

    #[cfg(target_os = "linux")]
    fn virtual_memory_bytes() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find(|line| line.starts_with("VmSize:"));
        let kib = line.unwrap().split_whitespace().nth(1).unwrap();
        kib.parse::<usize>().unwrap() * 1024
    }

    #[test]
    fn tables_start_zeroed_and_keep_writes() {
        // Below, at, and above one huge page; the last is not a whole number of huge pages.
        for len in [1, 4096, 2 * MIB / 24, 2 * MIB / 24 + 1, 5 * MIB / 24 + 7] {
            let mut table = HugePageBuf::<Slot>::zeroed(len);
            assert_eq!(table.len(), len);
            assert_eq!(table.as_ptr() as usize % std::mem::align_of::<Slot>(), 0);
            assert!(table.iter().all(|slot| *slot == [0; 3]));

            let last = len - 1;
            table[0] = [1, 2, 3];
            unsafe { *table.get_unchecked_mut(last) = [4, 5, 6] };
            assert_eq!(unsafe { *table.get_unchecked(last) }, [4, 5, 6]);
            assert_eq!(table[0], if last == 0 { [4, 5, 6] } else { [1, 2, 3] });
            table.fill([0; 3]);
            assert!(table.iter().all(|slot| *slot == [0; 3]));
        }
    }

    #[test]
    fn empty_table_does_not_allocate() {
        let empty = HugePageBuf::<Slot>::zeroed(0);
        assert!(empty.is_empty());
    }

    #[cfg(all(target_os = "linux", feature = "huge-pages", not(miri)))]
    #[test]
    fn large_tables_are_huge_page_aligned() {
        for bytes in [2 * MIB, 4 * MIB, 6 * MIB, 16 * MIB, 3 * MIB + 5] {
            let table = HugePageBuf::<u8>::zeroed(bytes);
            assert_eq!(table.as_ptr() as usize % os::HUGE_PAGE_SIZE, 0);
        }
        let layout = |bytes| Layout::from_size_align(bytes, 8).unwrap();
        assert_eq!(os::mapped_len(layout(2 * MIB - 8)), None);
        assert_eq!(os::mapped_len(layout(2 * MIB)), Some(2 * MIB));
        assert_eq!(os::mapped_len(layout(2 * MIB + 8)), Some(4 * MIB));
        assert_eq!(os::mapped_len(layout(6 * MIB)), Some(6 * MIB));
    }

    #[test]
    fn drop_releases_the_table() {
        const TABLE_BYTES: usize = 64 * MIB;
        const ROUNDS: usize = 256;
        #[cfg(target_os = "linux")]
        let before = virtual_memory_bytes();
        for round in 0..ROUNDS {
            let mut table = HugePageBuf::<u8>::zeroed(TABLE_BYTES);
            table[round] = 1;
            assert_eq!(table[TABLE_BYTES - 1], 0);
        }
        // Leaking every round would hold 16 GiB of address space; other test threads hold far less.
        #[cfg(target_os = "linux")]
        assert!(virtual_memory_bytes().saturating_sub(before) < ROUNDS * TABLE_BYTES / 2);
    }

    // Transparent huge pages are a best-effort kernel service: run this where THP is in
    // `madvise` or `always` mode and memory is not too fragmented to supply 2 MiB pages.
    #[cfg(all(target_os = "linux", feature = "huge-pages", not(miri)))]
    #[test]
    #[ignore = "needs transparent huge pages from the host kernel"]
    fn first_touch_faults_transparent_huge_pages() {
        const TABLE_BYTES: usize = 4 * MIB;
        let mut table = HugePageBuf::<u8>::zeroed(TABLE_BYTES);
        let start = table.as_ptr() as usize;
        table[0] = 1;
        table[os::HUGE_PAGE_SIZE] = 1;

        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut in_table = false;
        let mut huge_kib = 0;
        for line in smaps.lines() {
            let mut fields = line.split_whitespace();
            let first = fields.next().unwrap_or_default();
            if let Some((low, high)) = first.split_once('-')
                && let (Ok(low), Ok(high)) = (
                    usize::from_str_radix(low, 16),
                    usize::from_str_radix(high, 16),
                )
            {
                in_table = low < start + TABLE_BYTES && start < high;
            } else if in_table && first == "AnonHugePages:" {
                huge_kib += fields.next().unwrap().parse::<usize>().unwrap();
            }
        }
        assert!(
            huge_kib >= TABLE_BYTES / 1024,
            "two touched bytes should fault two 2 MiB pages, got {huge_kib} KiB"
        );
    }
}
