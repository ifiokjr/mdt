//! Compact, non-generic stable sorting primitives shared across the workspace.
//!
//! Rust's standard `slice::sort*` monomorphizes ~2.5–5 KiB of `driftsort` /
//! `ipnsort` / `smallsort` code for every distinct `(T, F)` pair. Routing
//! workspace sorts through a single non-generic bottom-up merge sort over
//! `usize` indices eliminates ~60+ KiB of duplicate `.text` + `.eh_frame`
//! while preserving guaranteed `O(N log N)` worst-case stable ordering.

use std::cmp::Ordering;

/// Return the indices `0..len` sorted stably according to `cmp`.
///
/// Uses insertion sort on small runs (`<= 16`) followed by bottom-up merge
/// sort. Guarantees `O(N log N)` worst-case comparisons and stability.
#[inline(never)]
pub fn sort_indices(len: usize, cmp: &mut dyn FnMut(usize, usize) -> Ordering) -> Vec<usize> {
	let mut indices: Vec<usize> = (0..len).collect();
	if len <= 1 {
		return indices;
	}

	const RUN: usize = 16;

	// Insertion-sort small runs of length RUN.
	let mut start = 0;
	while start < len {
		let end = (start + RUN).min(len);
		let mut i = start + 1;
		while i < end {
			let key = indices[i];
			let mut j = i;
			while j > start && cmp(indices[j - 1], key) == Ordering::Greater {
				indices[j] = indices[j - 1];
				j -= 1;
			}
			indices[j] = key;
			i += 1;
		}
		start = end;
	}

	if len <= RUN {
		return indices;
	}

	// Bottom-up merge pass with a single scratch buffer.
	let mut scratch = vec![0usize; len];
	let mut width = RUN;
	let mut src_is_indices = true;

	while width < len {
		let (src, dst) = if src_is_indices {
			(indices.as_slice(), scratch.as_mut_slice())
		} else {
			(scratch.as_slice(), indices.as_mut_slice())
		};

		let mut left = 0;
		while left < len {
			let mid = (left + width).min(len);
			let right = (mid + width).min(len);
			if mid == right {
				dst[left..right].copy_from_slice(&src[left..right]);
			} else if cmp(src[mid - 1], src[mid]) != Ordering::Greater {
				// Already ordered across the boundary.
				dst[left..right].copy_from_slice(&src[left..right]);
			} else {
				let mut i = left;
				let mut j = mid;
				let mut k = left;
				while i < mid && j < right {
					if cmp(src[i], src[j]) == Ordering::Greater {
						dst[k] = src[j];
						j += 1;
					} else {
						dst[k] = src[i];
						i += 1;
					}
					k += 1;
				}
				if i < mid {
					let rem = mid - i;
					dst[k..k + rem].copy_from_slice(&src[i..mid]);
				} else if j < right {
					let rem = right - j;
					dst[k..k + rem].copy_from_slice(&src[j..right]);
				}
			}
			left = right;
		}

		src_is_indices = !src_is_indices;
		width = width.saturating_mul(2);
	}

	if src_is_indices { indices } else { scratch }
}

/// Apply a target-to-source permutation `perm` (`out[i] = orig[perm[i]]`)
/// in-place on `slice` in `O(N)` swaps with zero extra allocations.
pub fn apply_permutation<T>(slice: &mut [T], mut perm: Vec<usize>) {
	debug_assert_eq!(slice.len(), perm.len());
	for i in 0..perm.len() {
		if perm[i] == i {
			continue;
		}
		let mut cur = i;
		while perm[cur] != i {
			let next = perm[cur];
			slice.swap(cur, next);
			perm[cur] = cur;
			cur = next;
		}
		perm[cur] = cur;
	}
}

/// Stably sort `slice` in-place using the shared non-generic index merge sort.
///
/// Performs an `O(N)` already-sorted check first so already-ordered slices
/// incur zero allocations.
pub fn sort_slice_by<T>(slice: &mut [T], mut cmp: impl FnMut(&T, &T) -> Ordering) {
	let len = slice.len();
	if len <= 1 {
		return;
	}
	let mut sorted = true;
	for i in 1..len {
		if cmp(&slice[i - 1], &slice[i]) == Ordering::Greater {
			sorted = false;
			break;
		}
	}
	if sorted {
		return;
	}
	let perm = sort_indices(len, &mut |a, b| cmp(&slice[a], &slice[b]));
	apply_permutation(slice, perm);
}

/// Non-generic sort for `&mut [String]`, shared across all workspace crates.
#[inline(never)]
pub fn sort_strings(slice: &mut [String]) {
	sort_slice_by(slice, |a, b| a.as_str().cmp(b.as_str()));
}

/// Non-generic sort for `&mut [&str]`, shared across all workspace crates.
#[inline(never)]
pub fn sort_strs(slice: &mut [&str]) {
	sort_slice_by(slice, |a, b| (*a).cmp(*b));
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn sort_slice_by_preserves_stability_and_handles_all_sizes() {
		for n in [0usize, 1, 2, 3, 15, 16, 17, 31, 32, 33, 100, 257] {
			let mut items: Vec<(u32, usize)> = (0..n)
				.map(|idx| (((idx.wrapping_mul(37).wrapping_add(13)) % 19) as u32, idx))
				.collect();
			let mut expected = items.clone();
			expected.sort_by_key(|&(key, _)| key);

			sort_slice_by(&mut items, |a, b| a.0.cmp(&b.0));
			assert_eq!(items, expected, "mismatch for len={n}");
		}
	}

	#[test]
	fn sort_strings_and_strs_match_std() {
		let mut strings: Vec<String> = ["zeta", "alpha", "mu", "alpha", "beta", "gamma"]
			.into_iter()
			.map(String::from)
			.collect();
		sort_strings(&mut strings);
		assert_eq!(strings, ["alpha", "alpha", "beta", "gamma", "mu", "zeta"]);

		let mut strs = ["c", "a", "b", "a"];
		sort_strs(&mut strs);
		assert_eq!(strs, ["a", "a", "b", "c"]);
	}
}
