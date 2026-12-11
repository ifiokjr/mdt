//! Lean Myers O(ND) line diff replacing the `similar` crate in `mdt_cli`.

/// Classification of a diff line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChangeTag {
	Equal,
	Delete,
	Insert,
}

/// A single diffed line slice with its edit classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DiffLine<'a> {
	pub tag: ChangeTag,
	pub value: &'a str,
}

/// Compute a minimal line-level edit script from `old` to `new` using Myers'
/// O(ND) shortest-edit-script algorithm with common prefix/suffix trimming.
pub(crate) fn diff_lines<'a>(old: &'a str, new: &'a str) -> Vec<DiffLine<'a>> {
	let old_lines: Vec<&'a str> = if old.is_empty() {
		Vec::new()
	} else {
		old.split_inclusive('\n').collect()
	};
	let new_lines: Vec<&'a str> = if new.is_empty() {
		Vec::new()
	} else {
		new.split_inclusive('\n').collect()
	};

	let n_total = old_lines.len();
	let m_total = new_lines.len();

	// Fast-path common prefix; leave the suffix to Myers so earlier equal lines
	// (such as blank padding lines) match first, matching `similar`.
	let mut prefix = 0;
	while prefix < n_total && prefix < m_total && old_lines[prefix] == new_lines[prefix] {
		prefix += 1;
	}

	let old_rest = &old_lines[prefix..];
	let new_rest = &new_lines[prefix..];

	let mut out = Vec::with_capacity(n_total.max(m_total) + 8);
	for &line in &old_lines[..prefix] {
		out.push(DiffLine {
			tag: ChangeTag::Equal,
			value: line,
		});
	}

	if old_rest.is_empty() {
		for &line in new_rest {
			out.push(DiffLine {
				tag: ChangeTag::Insert,
				value: line,
			});
		}
	} else if new_rest.is_empty() {
		for &line in old_rest {
			out.push(DiffLine {
				tag: ChangeTag::Delete,
				value: line,
			});
		}
	} else if old_rest.len() == 1 {
		let target = old_rest[0];
		if let Some(pos) = new_rest.iter().position(|&line| line == target) {
			for &line in &new_rest[..pos] {
				out.push(DiffLine {
					tag: ChangeTag::Insert,
					value: line,
				});
			}
			out.push(DiffLine {
				tag: ChangeTag::Equal,
				value: target,
			});
			for &line in &new_rest[pos + 1..] {
				out.push(DiffLine {
					tag: ChangeTag::Insert,
					value: line,
				});
			}
		} else {
			out.push(DiffLine {
				tag: ChangeTag::Delete,
				value: target,
			});
			for &line in new_rest {
				out.push(DiffLine {
					tag: ChangeTag::Insert,
					value: line,
				});
			}
		}
	} else if new_rest.len() == 1 {
		let target = new_rest[0];
		if let Some(pos) = old_rest.iter().position(|&line| line == target) {
			for &line in &old_rest[..pos] {
				out.push(DiffLine {
					tag: ChangeTag::Delete,
					value: line,
				});
			}
			out.push(DiffLine {
				tag: ChangeTag::Equal,
				value: target,
			});
			for &line in &old_rest[pos + 1..] {
				out.push(DiffLine {
					tag: ChangeTag::Delete,
					value: line,
				});
			}
		} else {
			for &line in old_rest {
				out.push(DiffLine {
					tag: ChangeTag::Delete,
					value: line,
				});
			}
			out.push(DiffLine {
				tag: ChangeTag::Insert,
				value: target,
			});
		}
	} else {
		myers_diff(old_rest, new_rest, &mut out);
	}

	out
}

/// Standard Myers O(ND) forward diff with bounded edit-distance fallback.
fn myers_diff<'a>(old: &[&'a str], new: &[&'a str], out: &mut Vec<DiffLine<'a>>) {
	const MAX_EDIT_DISTANCE: usize = 2048;

	let old_len = old.len();
	let new_len = new.len();
	let max_dist = (old_len + new_len).min(MAX_EDIT_DISTANCE);
	let offset = max_dist as isize;
	let v_len = 2 * max_dist + 1;

	let mut furthest = vec![0isize; v_len];
	let mut trace_flat: Vec<isize> = Vec::with_capacity(v_len * (max_dist.min(16) + 1));
	let mut found_dist: Option<usize> = None;

	'search: for dist in 0..=max_dist {
		trace_flat.extend_from_slice(&furthest);
		let dist_i = dist as isize;
		let mut diag = -dist_i;
		while diag <= dist_i {
			let idx = (diag + offset) as usize;
			let mut old_pos =
				if diag == -dist_i || (diag != dist_i && furthest[idx - 1] < furthest[idx + 1]) {
					furthest[idx + 1]
				} else {
					furthest[idx - 1] + 1
				};
			let mut new_pos = old_pos - diag;

			while (old_pos as usize) < old_len
				&& (new_pos as usize) < new_len
				&& old[old_pos as usize] == new[new_pos as usize]
			{
				old_pos += 1;
				new_pos += 1;
			}

			furthest[idx] = old_pos;

			if (old_pos as usize) >= old_len && (new_pos as usize) >= new_len {
				found_dist = Some(dist);
				break 'search;
			}
			diag += 2;
		}
	}

	let Some(final_dist) = found_dist else {
		// Fallback for huge completely unrelated blocks: delete all then insert all.
		for &line in old {
			out.push(DiffLine {
				tag: ChangeTag::Delete,
				value: line,
			});
		}
		for &line in new {
			out.push(DiffLine {
				tag: ChangeTag::Insert,
				value: line,
			});
		}
		return;
	};

	// Backtrack from (old_len, new_len) to (0, 0).
	let mut old_pos = old_len as isize;
	let mut new_pos = new_len as isize;
	let start_out_len = out.len();

	for dist in (1..=final_dist).rev() {
		let prev_v = &trace_flat[dist * v_len..(dist + 1) * v_len];
		let diag = old_pos - new_pos;
		let dist_i = dist as isize;
		let idx = (diag + offset) as usize;

		let prev_diag = if diag == -dist_i || (diag != dist_i && prev_v[idx - 1] < prev_v[idx + 1])
		{
			diag + 1
		} else {
			diag - 1
		};
		let prev_old = prev_v[(prev_diag + offset) as usize];
		let prev_new = prev_old - prev_diag;

		while old_pos > prev_old && new_pos > prev_new {
			old_pos -= 1;
			new_pos -= 1;
			out.push(DiffLine {
				tag: ChangeTag::Equal,
				value: old[old_pos as usize],
			});
		}

		if old_pos == prev_old {
			new_pos -= 1;
			out.push(DiffLine {
				tag: ChangeTag::Insert,
				value: new[new_pos as usize],
			});
		} else {
			old_pos -= 1;
			out.push(DiffLine {
				tag: ChangeTag::Delete,
				value: old[old_pos as usize],
			});
		}
	}

	while old_pos > 0 && new_pos > 0 {
		old_pos -= 1;
		new_pos -= 1;
		out.push(DiffLine {
			tag: ChangeTag::Equal,
			value: old[old_pos as usize],
		});
	}

	let added = &mut out[start_out_len..];
	added.reverse();
	normalize_delete_before_insert(added);
}

/// Within each contiguous run of edits (no `Equal` lines), keep `Delete` lines
/// ordered before `Insert` lines to match standard unified diff presentation.
fn normalize_delete_before_insert(ops: &mut [DiffLine<'_>]) {
	let mut i = 0;
	while i < ops.len() {
		if ops[i].tag == ChangeTag::Equal {
			i += 1;
			continue;
		}
		let start = i;
		let mut seen_insert = false;
		let mut needs_partition = false;
		while i < ops.len() && ops[i].tag != ChangeTag::Equal {
			if ops[i].tag == ChangeTag::Insert {
				seen_insert = true;
			} else if seen_insert {
				needs_partition = true;
			}
			i += 1;
		}
		if !needs_partition {
			continue;
		}
		let run = &mut ops[start..i];
		// Stable in-place partition: Deletes first, then Inserts, preserving relative order.
		let mut write = 0;
		for read in 0..run.len() {
			if run[read].tag == ChangeTag::Delete {
				if read != write {
					run[write..=read].rotate_right(1);
				}
				write += 1;
			}
		}
	}
}
