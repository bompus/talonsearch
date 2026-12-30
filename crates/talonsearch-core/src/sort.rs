//! Shared sort helpers that eliminate `core::slice::sort` monomorphization bloat on `wasm32`.
//!
//! On native targets, each helper inlines directly to `std`'s monomorphized
//! `ipnsort`/`driftsort`/`select_nth` with zero indirect-call overhead.
//!
//! On `wasm32`, the helpers share one non-generic indexed implementation across all element types
//! `T`, avoiding ~200 KiB of duplicated sort code while keeping O(n log n) worst-case bounds and
//! zero `unsafe`.

use std::cmp::Ordering;

/// Unstable sort using `Ord`.
#[inline]
pub(crate) fn unstable<T: Ord>(slice: &mut [T]) {
    #[cfg(not(target_family = "wasm"))]
    slice.sort_unstable();
    #[cfg(target_family = "wasm")]
    unstable_by(slice, Ord::cmp);
}

/// Unstable sort using a dynamic comparator on `wasm32` and `std`'s monomorphized sort on native.
#[cfg(not(target_family = "wasm"))]
#[inline]
pub(crate) fn unstable_by<T>(slice: &mut [T], cmp: impl FnMut(&T, &T) -> Ordering) {
    slice.sort_unstable_by(cmp);
}

#[cfg(target_family = "wasm")]
pub(crate) fn unstable_by<T>(slice: &mut [T], mut cmp: impl FnMut(&T, &T) -> Ordering) {
    unstable_by_dyn(slice, &mut cmp);
}

#[cfg(target_family = "wasm")]
fn unstable_by_dyn<T>(slice: &mut [T], cmp: &mut dyn FnMut(&T, &T) -> Ordering) {
    if slice.len() <= 1 {
        return;
    }
    let mut view = SliceView { slice, cmp };
    heapsort_indexed(&mut view);
}

/// Stable sort using a dynamic comparator on `wasm32` and `std`'s monomorphized sort on native.
#[cfg(not(target_family = "wasm"))]
#[inline]
pub(crate) fn stable_by<T>(slice: &mut [T], cmp: impl FnMut(&T, &T) -> Ordering) {
    slice.sort_by(cmp);
}

#[cfg(target_family = "wasm")]
pub(crate) fn stable_by<T>(slice: &mut [T], mut cmp: impl FnMut(&T, &T) -> Ordering) {
    stable_by_dyn(slice, &mut cmp);
}

#[cfg(target_family = "wasm")]
fn stable_by_dyn<T>(slice: &mut [T], cmp: &mut dyn FnMut(&T, &T) -> Ordering) {
    if slice.len() <= 1 {
        return;
    }
    let mut view = SliceView { slice, cmp };
    stable_sort_indexed(&mut view);
}

/// Partitions `slice` so elements before `index` are `<=` `slice[index]` and elements after are `>=`.
#[cfg(not(target_family = "wasm"))]
#[inline]
pub(crate) fn select_nth_unstable_by<T>(
    slice: &mut [T],
    index: usize,
    cmp: impl FnMut(&T, &T) -> Ordering,
) {
    slice.select_nth_unstable_by(index, cmp);
}

#[cfg(target_family = "wasm")]
pub(crate) fn select_nth_unstable_by<T>(
    slice: &mut [T],
    index: usize,
    mut cmp: impl FnMut(&T, &T) -> Ordering,
) {
    select_nth_dyn(slice, index, &mut cmp);
}

#[cfg(target_family = "wasm")]
fn select_nth_dyn<T>(slice: &mut [T], index: usize, cmp: &mut dyn FnMut(&T, &T) -> Ordering) {
    assert!(index < slice.len(), "index {index} out of range for slice of length {}", slice.len());
    if slice.len() <= 1 {
        return;
    }
    let mut view = SliceView { slice, cmp };
    select_nth_indexed(&mut view, index);
}

#[cfg(any(target_family = "wasm", test))]
trait IndexedSlice {
    fn len(&self) -> usize;
    fn cmp(&mut self, i: usize, j: usize) -> Ordering;
    fn swap(&mut self, i: usize, j: usize);
}

#[cfg(any(target_family = "wasm", test))]
struct SliceView<'a, T> {
    slice: &'a mut [T],
    cmp: &'a mut dyn FnMut(&T, &T) -> Ordering,
}

#[cfg(any(target_family = "wasm", test))]
impl<T> IndexedSlice for SliceView<'_, T> {
    fn len(&self) -> usize {
        self.slice.len()
    }
    fn cmp(&mut self, i: usize, j: usize) -> Ordering {
        (self.cmp)(&self.slice[i], &self.slice[j])
    }
    fn swap(&mut self, i: usize, j: usize) {
        self.slice.swap(i, j);
    }
}

#[cfg(any(target_family = "wasm", test))]
fn sift_down(view: &mut dyn IndexedSlice, base: usize, mut root: usize, len: usize) {
    loop {
        let left = root * 2 + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let child = if right < len && view.cmp(base + left, base + right) == Ordering::Less {
            right
        } else {
            left
        };
        if view.cmp(base + root, base + child) == Ordering::Less {
            view.swap(base + root, base + child);
            root = child;
        } else {
            break;
        }
    }
}

#[cfg(any(target_family = "wasm", test))]
fn heapsort_range(view: &mut dyn IndexedSlice, base: usize, len: usize) {
    if len <= 1 {
        return;
    }
    for i in (0..len / 2).rev() {
        sift_down(view, base, i, len);
    }
    for end in (1..len).rev() {
        view.swap(base, base + end);
        sift_down(view, base, 0, end);
    }
}

#[cfg(any(target_family = "wasm", test))]
fn heapsort_indexed(view: &mut dyn IndexedSlice) {
    let len = view.len();
    heapsort_range(view, 0, len);
}

#[cfg(any(target_family = "wasm", test))]
fn stable_sort_indexed(view: &mut dyn IndexedSlice) {
    let len = view.len();
    // Tiny slices (combining marks, schema fields, query plan nodes) need zero allocation.
    if len <= 24 {
        for i in 1..len {
            let mut j = i;
            while j > 0 && view.cmp(j, j - 1) == Ordering::Less {
                view.swap(j - 1, j);
                j -= 1;
            }
        }
        return;
    }
    // Bottom-up merge sort on an index permutation keeps stability with O(n log n) comparisons
    // and O(n) swaps, without cloning `T`.
    let mut order: Vec<usize> = (0..len).collect();
    let mut scratch = vec![0usize; len];
    let mut width = 1usize;
    while width < len {
        let mut left = 0usize;
        while left < len {
            let mid = (left + width).min(len);
            let right = (left + width * 2).min(len);
            let (mut i, mut j, mut k) = (left, mid, left);
            while i < mid && j < right {
                if view.cmp(order[j], order[i]) == Ordering::Less {
                    scratch[k] = order[j];
                    j += 1;
                } else {
                    scratch[k] = order[i];
                    i += 1;
                }
                k += 1;
            }
            while i < mid {
                scratch[k] = order[i];
                i += 1;
                k += 1;
            }
            while j < right {
                scratch[k] = order[j];
                j += 1;
                k += 1;
            }
            left = right;
        }
        std::mem::swap(&mut order, &mut scratch);
        width *= 2;
    }
    // Apply permutation `order[dst] = src` in place by decomposing into cycles.
    // Reuse `scratch` as a visited marker (0 = unvisited, 1 = visited).
    scratch.fill(0);
    for start in 0..len {
        if scratch[start] != 0 || order[start] == start {
            scratch[start] = 1;
            continue;
        }
        let mut cur = start;
        scratch[cur] = 1;
        let mut next = order[cur];
        while next != start {
            view.swap(cur, next);
            scratch[next] = 1;
            cur = next;
            next = order[cur];
        }
    }
}

#[cfg(any(target_family = "wasm", test))]
fn select_nth_indexed(view: &mut dyn IndexedSlice, target: usize) {
    let len = view.len();
    let mut lo = 0usize;
    let mut hi = len;
    let mut budget = 2 * (usize::BITS - len.leading_zeros()) as usize + 4;
    while hi - lo > 16 {
        if budget == 0 {
            heapsort_range(view, lo, hi - lo);
            return;
        }
        budget -= 1;
        // Median-of-three pivot into `hi - 1`.
        let mid = lo + (hi - lo) / 2;
        let last = hi - 1;
        if view.cmp(mid, lo) == Ordering::Less {
            view.swap(lo, mid);
        }
        if view.cmp(last, lo) == Ordering::Less {
            view.swap(lo, last);
        }
        if view.cmp(mid, last) == Ordering::Less {
            view.swap(mid, last);
        }
        // Three-way Dutch national flag partition around pivot at `last` handles heavy duplicates
        // in O(n) without degenerating.
        let mut lt = lo;
        let mut i = lo;
        let mut gt = last;
        while i < gt {
            match view.cmp(i, last) {
                Ordering::Less => {
                    view.swap(lt, i);
                    lt += 1;
                    i += 1;
                }
                Ordering::Greater => {
                    gt -= 1;
                    view.swap(i, gt);
                }
                Ordering::Equal => {
                    i += 1;
                }
            }
        }
        view.swap(gt, last);
        if target < lt {
            hi = lt;
        } else if target > gt {
            lo = gt + 1;
        } else {
            return;
        }
    }
    heapsort_range(view, lo, hi - lo);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next_u32(state: &mut u64) -> u32 {
        *state =
            state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (*state >> 32) as u32
    }

    #[test]
    fn indexed_heapsort_matches_std_on_edge_and_random_inputs() {
        let mut state = 0x1234_5678_9abc_def0u64;
        for len in [0, 1, 2, 3, 7, 16, 25, 100, 513] {
            let mut a: Vec<u32> = (0..len).map(|_| next_u32(&mut state) % 37).collect();
            let mut b = a.clone();
            b.sort_unstable();
            let mut cmp = u32::cmp;
            let mut view = SliceView { slice: &mut a, cmp: &mut cmp };
            heapsort_indexed(&mut view);
            assert_eq!(a, b, "len={len}");
        }
    }

    #[test]
    fn indexed_stable_sort_preserves_order_for_small_and_large_slices() {
        let mut state = 0xdead_beef_cafe_babeu64;
        for len in [0, 1, 2, 10, 24, 25, 64, 300] {
            let mut a: Vec<(u32, usize)> =
                (0..len).map(|idx| (next_u32(&mut state) % 11, idx)).collect();
            let mut b = a.clone();
            b.sort_by_key(|&(k, _)| k);
            let mut cmp = |x: &(u32, usize), y: &(u32, usize)| x.0.cmp(&y.0);
            let mut view = SliceView { slice: &mut a, cmp: &mut cmp };
            stable_sort_indexed(&mut view);
            assert_eq!(a, b, "len={len}");
        }
    }

    #[test]
    fn indexed_select_nth_partitions_around_nth_element() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        for len in [1, 2, 5, 17, 64, 257] {
            let orig: Vec<u32> = (0..len).map(|_| next_u32(&mut state) % 19).collect();
            let mut sorted = orig.clone();
            sorted.sort_unstable();
            for target in [0, len / 2, len - 1] {
                let mut a = orig.clone();
                let mut cmp = u32::cmp;
                let mut view = SliceView { slice: &mut a, cmp: &mut cmp };
                select_nth_indexed(&mut view, target);
                assert_eq!(a[target], sorted[target], "len={len} target={target}");
                assert!(a[..target].iter().all(|&v| v <= a[target]));
                assert!(a[target + 1..].iter().all(|&v| v >= a[target]));
                a.sort_unstable();
                assert_eq!(a, sorted);
            }
        }
    }
}
