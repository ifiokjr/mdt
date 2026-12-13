use crate::Point;
use crate::Position;
use crate::lexer::find_comment_close;
use crate::lexer::find_comment_open;

/// Active fenced code block state while scanning markdown line-by-line.
#[derive(Clone, Copy)]
struct FenceState {
	/// Fence delimiter byte (backtick or tilde).
	byte: u8,
	/// Number of delimiter bytes in the opening fence (at least 3).
	len: usize,
	/// Number of enclosing `>` blockquote markers active when the fence opened.
	quote_depth: usize,
	/// Indentation column of the container (e.g. list item) holding the fence.
	container_indent: usize,
}

#[inline]
fn find_last_comment_open(bytes: &[u8]) -> Option<usize> {
	if bytes.len() < 4 {
		return None;
	}
	let mut limit = bytes.len() - 2;
	while let Some(rel) = memchr::memrchr(b'!', &bytes[1..limit]) {
		let idx = 1 + rel;
		if &bytes[idx - 1..idx + 3] == b"<!--" {
			return Some(idx - 1);
		}
		limit = idx;
	}
	None
}

#[inline]
fn is_backslash_escaped(bytes: &[u8], min_pos: usize, idx: usize) -> bool {
	let mut backslashes = 0usize;
	let mut j = idx;
	while j > min_pos && bytes[j - 1] == b'\\' {
		backslashes += 1;
		j -= 1;
	}
	(backslashes & 1) == 1
}

/// Scan markdown content for HTML comments (`<!-- ... -->`) outside fenced code
/// blocks, indented code blocks, inline code spans, and backslash escapes,
/// invoking `on_comment` with each borrowed comment slice and its exact source
/// [`Position`].
///
/// Uses SIMD-accelerated byte searches (`memchr`) to skip plain prose at
/// multi-GB/s without constructing a `CommonMark` AST or allocating per node.
pub(crate) fn scan_markdown_comments<'a>(
	content: &'a str,
	mut on_comment: impl FnMut(&'a str, Position),
) {
	let bytes = content.as_bytes();
	let Some(last_comment_open) = find_last_comment_open(bytes) else {
		return;
	};

	let len = bytes.len();
	let mut pos = 0usize;
	let mut line_no = 1usize;
	let mut line_start = 0usize;
	let mut fence: Option<FenceState> = None;
	let mut in_paragraph = false;
	let mut list_indent = 0usize;
	let mut next_special_line_blocked = 0usize;
	// Bitmask of backtick run lengths `1..64` already proven to have no closing
	// match before the next blank line/EOF; reset on every block boundary.
	let mut failed_backtick_mask = 0u64;

	while pos <= last_comment_open {
		let mut precomputed_line: Option<(usize, usize, usize, usize)> = None;

		// Fast SIMD jump across entire fenced code blocks at quote_depth == 0:
		// no line without `open_fence.byte` can close the fence.
		if let Some(open_fence) = fence {
			if pos == line_start && open_fence.quote_depth == 0 {
				let Some(rel) = memchr::memchr(open_fence.byte, &bytes[pos..]) else {
					return;
				};
				let hit = pos + rel;
				let target_line_start = match memchr::memrchr(b'\n', &bytes[pos..hit]) {
					Some(nl) => pos + nl + 1,
					None => pos,
				};
				if target_line_start > last_comment_open {
					return;
				}
				if target_line_start > pos {
					line_no += memchr::memchr_iter(b'\n', &bytes[pos..target_line_start]).count();
					pos = target_line_start;
					line_start = target_line_start;
				}
			}
		} else if pos == line_start && pos >= next_special_line_blocked {
			// Fast SIMD jump across runs of plain prose, blank lines, and tables:
			// no line lacking `<`, `` ` ``, and `~` can open a comment, code span,
			// or fenced code block. When the target line itself has `indent_cols == 0`,
			// neither `in_paragraph` nor `list_indent` from earlier lines can affect
			// it, so we can jump straight to its start and reuse its bounds/prefix.
			let Some(rel) = memchr::memchr3(b'<', b'`', b'~', &bytes[pos..=last_comment_open])
			else {
				return;
			};
			let hit = pos + rel;
			let hit_line_start = match memchr::memrchr(b'\n', &bytes[pos..hit]) {
				Some(nl) => pos + nl + 1,
				None => pos,
			};
			if hit_line_start > pos {
				let hit_line_end = match memchr::memchr(b'\n', &bytes[hit_line_start..]) {
					Some(r) => hit_line_start + r,
					None => len,
				};
				let hit_line = &bytes[hit_line_start..hit_line_end];
				let (quote_depth, after_quotes, col) = strip_blockquote_prefix(hit_line);
				if matches!(hit_line.get(after_quotes), Some(b' ' | b'\t')) {
					// Indented target line may depend on preceding paragraph/list
					// state; walk line-by-line until past `hit_line_start`.
					next_special_line_blocked = hit_line_start + 1;
				} else {
					line_no += memchr::memchr_iter(b'\n', &bytes[pos..hit_line_start]).count();
					pos = hit_line_start;
					line_start = hit_line_start;
					list_indent = 0;
					in_paragraph = false;
					failed_backtick_mask = 0;
					precomputed_line = Some((hit_line_end, quote_depth, after_quotes, col));
				}
			}
		}

		// Determine current line bounds [line_start..line_end] (excluding '\n').
		let line_end = match precomputed_line {
			Some((end, ..)) => end,
			None => {
				match memchr::memchr(b'\n', &bytes[pos..]) {
					Some(rel) => pos + rel,
					None => len,
				}
			}
		};
		let next_line_start = if line_end < len { line_end + 1 } else { len };

		// Only apply block-level markdown syntax checks at the start of a line.
		if pos == line_start {
			let line_bytes = &bytes[line_start..line_end];

			let (quote_depth, after_quotes, mut col, indent_cols, after_indent) =
				if let Some((_, qd, aq, c)) = precomputed_line {
					// Fast jump already verified `fence.is_none()`, zero indent,
					// and a non-blank line containing `<`, `` ` ``, or `~`.
					(qd, aq, c, 0, 0)
				} else {
					// Strip blockquote markers (`>` with up to 3 leading spaces each).
					let (qd, aq, c) = strip_blockquote_prefix(line_bytes);
					let rest = &line_bytes[aq..];

					// If a fenced code block is open, check if blockquote depth dropped
					// (which closes the fence) or if this line is the closing fence.
					if let Some(open_fence) = fence {
						if qd < open_fence.quote_depth {
							fence = None;
							in_paragraph = false;
							list_indent = 0;
							failed_backtick_mask = 0;
						} else {
							let (ic, ai) = count_indent(rest, c);
							let trimmed = &rest[ai..];
							if ic.saturating_sub(open_fence.container_indent) <= 3
								&& is_closing_fence(trimmed, open_fence.byte, open_fence.len)
							{
								fence = None;
								in_paragraph = false;
								failed_backtick_mask = 0;
							}
							pos = next_line_start;
							line_start = next_line_start;
							line_no += 1;
							continue;
						}
					}

					let (ic, ai) = count_indent(rest, c);
					// Blank line resets paragraph and backtick failure state.
					if is_blank_after_indent(&rest[ai..]) {
						in_paragraph = false;
						failed_backtick_mask = 0;
						pos = next_line_start;
						line_start = next_line_start;
						line_no += 1;
						continue;
					}
					(qd, aq, c, ic, ai)
				};

			col += indent_cols;
			let mut cursor_in_line = after_quotes + after_indent;

			// Reset list indentation when a non-blank line dedents below it.
			if indent_cols < list_indent {
				list_indent = 0;
			}

			// Indented code block: 4+ columns beyond active list container when
			// not continuing a paragraph.
			if !in_paragraph && indent_cols >= list_indent + 4 {
				failed_backtick_mask = 0;
				pos = next_line_start;
				line_start = next_line_start;
				line_no += 1;
				continue;
			}

			// Check for a list item marker (e.g. `- `, `* `, `+ `, `1. `, `1) `)
			// so indented blocks/fences inside list items are recognized.
			let mut active_container_indent = list_indent;
			let (extra_indent, extra_bytes) = if let Some((marker_bytes, content_col_delta)) =
				parse_list_marker(&line_bytes[cursor_in_line..])
			{
				let new_list_indent = indent_cols + content_col_delta;
				list_indent = new_list_indent;
				active_container_indent = new_list_indent;
				cursor_in_line += marker_bytes;
				col += content_col_delta;
				count_indent(&line_bytes[cursor_in_line..], col)
			} else {
				(0, 0)
			};

			let candidate = &line_bytes[cursor_in_line + extra_bytes..];

			// Fenced code block opener (3+ backticks without backticks in info
			// string, or 3+ tildes), indented at most 3 columns beyond container.
			if extra_indent <= 3 {
				if let Some((fence_byte, fence_len)) = parse_opening_fence(candidate) {
					fence = Some(FenceState {
						byte: fence_byte,
						len: fence_len,
						quote_depth,
						container_indent: active_container_indent,
					});
					in_paragraph = false;
					failed_backtick_mask = 0;
					pos = next_line_start;
					line_start = next_line_start;
					line_no += 1;
					continue;
				}
			}

			// If this line starts with an HTML comment (CommonMark HTML block
			// type 2), scan it directly as a block-level HTML comment.
			if extra_indent <= 3 && candidate.starts_with(b"<!--") {
				let abs_open = line_start + cursor_in_line + extra_bytes;
				let start_point = Point::new(line_no, abs_open - line_start + 1, abs_open);

				if let Some(close_end) = find_html_comment_end(bytes, abs_open) {
					advance_line_tracking(
						bytes,
						abs_open,
						close_end,
						&mut line_no,
						&mut line_start,
					);
					let end_point = Point::new(line_no, close_end - line_start + 1, close_end);
					on_comment(
						&content[abs_open..close_end],
						Position::from_points(start_point, end_point),
					);

					pos = close_end;
					in_paragraph = false;
					failed_backtick_mask = 0;

					// Continue scanning the remainder of the closing line in case
					// another comment follows on the same line (e.g.
					// `<!-- {=a} -->x<!-- {/a} -->`).
					if pos < len && bytes[pos] == b'\n' {
						pos += 1;
						line_start = pos;
						line_no += 1;
					}
					continue;
				}

				// Unclosed block HTML comment extends to EOF in CommonMark.
				advance_line_tracking(bytes, abs_open, len, &mut line_no, &mut line_start);
				let end_point = Point::new(line_no, len - line_start + 1, len);
				on_comment(
					&content[abs_open..len],
					Position::from_points(start_point, end_point),
				);
				return;
			}

			// Decide whether this line starts/continues a paragraph (used only
			// to determine whether the NEXT line can be an indented code block).
			in_paragraph = !is_non_paragraph_line(candidate);
			pos = line_start + cursor_in_line;
		}

		// Scan inline content from `pos` through `line_end` using SIMD memchr2,
		// checking preceding backslashes only when `<` or `` ` `` is hit.
		let mut scan = pos;
		let mut jumped_lines = false;
		while scan < line_end {
			let Some(rel) = memchr::memchr2(b'<', b'`', &bytes[scan..line_end]) else {
				break;
			};
			let idx = scan + rel;
			if is_backslash_escaped(bytes, scan, idx) {
				scan = idx + 1;
				continue;
			}
			match bytes[idx] {
				b'`' => {
					let mut run_end = idx + 1;
					while run_end < len && bytes[run_end] == b'`' {
						run_end += 1;
					}
					let tick_len = run_end - idx;

					if tick_len < 64 && (failed_backtick_mask & (1u64 << tick_len)) != 0 {
						scan = run_end;
					} else if let Some(close_end) =
						find_code_span_end(bytes, run_end, tick_len, &mut failed_backtick_mask)
					{
						if close_end > line_end {
							advance_line_tracking(
								bytes,
								run_end,
								close_end,
								&mut line_no,
								&mut line_start,
							);
							pos = close_end;
							jumped_lines = true;
							break;
						}
						scan = close_end;
					} else {
						// Unclosed backtick run is literal text.
						scan = run_end;
					}
				}
				b'<' if bytes[idx..].starts_with(b"<!--") => {
					if let Some(close_end) = find_html_comment_end(bytes, idx) {
						let start_point = Point::new(line_no, idx - line_start + 1, idx);
						if close_end > line_end {
							advance_line_tracking(
								bytes,
								idx,
								close_end,
								&mut line_no,
								&mut line_start,
							);
							let end_point =
								Point::new(line_no, close_end - line_start + 1, close_end);
							on_comment(
								&content[idx..close_end],
								Position::from_points(start_point, end_point),
							);
							pos = close_end;
							failed_backtick_mask = 0;
							jumped_lines = true;
							break;
						}
						let end_point = Point::new(line_no, close_end - line_start + 1, close_end);
						on_comment(
							&content[idx..close_end],
							Position::from_points(start_point, end_point),
						);
						scan = close_end;
					} else {
						scan = idx + 4;
					}
				}
				_ => {
					scan = idx + 1;
				}
			}
		}

		if jumped_lines {
			if pos < len && bytes[pos] == b'\n' {
				pos += 1;
				line_start = pos;
				line_no += 1;
			}
		} else {
			pos = next_line_start;
			line_start = next_line_start;
			line_no += 1;
		}
	}
}

/// Scan raw source text for HTML comments (`<!-- ... -->`) in a single SIMD
/// pass starting from a known first `<!--` byte offset, tracking line/column
/// positions incrementally without building a separate line table.
pub(crate) fn scan_source_comments_from<'a>(
	content: &'a str,
	first_open: usize,
	mut on_comment: impl FnMut(&'a str, Position),
) {
	let bytes = content.as_bytes();
	let len = bytes.len();
	let mut abs_open = first_open;
	let mut tracked_offset = 0usize;
	let mut line_no = 1usize;
	let mut line_start = 0usize;

	loop {
		let after_open = abs_open + 4;
		if after_open >= len {
			break;
		}

		let Some(close_rel) = find_comment_close(&bytes[after_open..]) else {
			break;
		};
		let abs_close_end = after_open + close_rel + 3;

		advance_line_tracking(
			bytes,
			tracked_offset,
			abs_open,
			&mut line_no,
			&mut line_start,
		);
		let start_point = Point::new(line_no, abs_open - line_start + 1, abs_open);

		advance_line_tracking(
			bytes,
			abs_open,
			abs_close_end,
			&mut line_no,
			&mut line_start,
		);
		let slice = &content[abs_open..abs_close_end];
		let end_point = Point::new(line_no, abs_close_end - line_start + 1, abs_close_end);
		tracked_offset = abs_close_end;

		on_comment(slice, Position::from_points(start_point, end_point));

		let Some(open_rel) = find_comment_open(&bytes[abs_close_end..]) else {
			break;
		};
		abs_open = abs_close_end + open_rel;
	}
}

/// Update `(line_no, line_start)` by counting newlines in `bytes[from..to]`.
#[inline]
fn advance_line_tracking(
	bytes: &[u8],
	from: usize,
	to: usize,
	line_no: &mut usize,
	line_start: &mut usize,
) {
	let slice = &bytes[from..to];
	if let Some(last_nl) = memchr::memrchr(b'\n', slice) {
		*line_no += 1 + memchr::memchr_iter(b'\n', &slice[..last_nl]).count();
		*line_start = from + last_nl + 1;
	}
}

/// Find the byte offset immediately after the closing `-->` of an HTML comment
/// beginning at `open_idx` (where `bytes[open_idx..]` starts with `<!--`).
///
/// Handles the `CommonMark` short comment forms `<!-->` and `<!--->` so they do
/// not swallow subsequent comments.
#[inline]
fn find_html_comment_end(bytes: &[u8], open_idx: usize) -> Option<usize> {
	let after_open = open_idx + 4;
	if after_open >= bytes.len() {
		return None;
	}
	// CommonMark §6.6 shortest comments: `<!-->` and `<!--->`
	if bytes[after_open] == b'>' {
		return Some(after_open + 1);
	}
	if bytes[after_open..].starts_with(b"->") {
		return Some(after_open + 2);
	}
	find_comment_close(&bytes[after_open..]).map(|rel| after_open + rel + 3)
}

/// Search for a matching closing backtick run of exact length `tick_len`
/// starting at `start`, stopping at a blank line (`CommonMark` inline code spans
/// never cross paragraph boundaries) or EOF.
///
/// When no closing run exists before the next blank line/EOF, marks every
/// backtick length `1..64` seen at most once in the scanned paragraph tail
/// (including `tick_len`) in `failed_mask`, preventing O(N²) rescans on
/// paragraphs with unclosed backticks.
fn find_code_span_end(
	bytes: &[u8],
	start: usize,
	tick_len: usize,
	failed_mask: &mut u64,
) -> Option<usize> {
	let len = bytes.len();
	let mut scan = start;
	let mut seen_once = 0u64;
	let mut seen_twice = 0u64;

	while scan < len {
		let Some(rel) = memchr::memchr2(b'`', b'\n', &bytes[scan..]) else {
			break;
		};
		let idx = scan + rel;

		if bytes[idx] == b'\n' {
			// Check whether the next line is blank (ends paragraph).
			let mut next = idx + 1;
			while next < len
				&& (bytes[next] == b' ' || bytes[next] == b'\t' || bytes[next] == b'\r')
			{
				next += 1;
			}
			if next < len && bytes[next] == b'\n' {
				break;
			}
			scan = idx + 1;
		} else {
			let mut run_end = idx + 1;
			while run_end < len && bytes[run_end] == b'`' {
				run_end += 1;
			}
			let run_len = run_end - idx;
			if run_len == tick_len {
				return Some(run_end);
			}
			if run_len < 64 {
				let bit = 1u64 << run_len;
				seen_twice |= seen_once & bit;
				seen_once |= bit;
			}
			scan = run_end;
		}
	}

	*failed_mask |= !seen_twice;
	None
}

/// Strip leading `CommonMark` blockquote markers (`>` with up to 3 leading spaces
/// and one optional trailing space). Returns `(quote_depth, byte_offset, col)`.
fn strip_blockquote_prefix(line: &[u8]) -> (usize, usize, usize) {
	let mut depth = 0usize;
	let mut idx = 0usize;
	let mut col = 0usize;

	loop {
		let mut probe = idx;
		let mut spaces = 0usize;
		while probe < line.len() && line[probe] == b' ' && spaces < 3 {
			probe += 1;
			spaces += 1;
		}
		if probe < line.len() && line[probe] == b'>' {
			depth += 1;
			probe += 1;
			col += spaces + 1;
			if probe < line.len() && line[probe] == b' ' {
				probe += 1;
				col += 1;
			}
			idx = probe;
		} else {
			break;
		}
	}

	(depth, idx, col)
}

/// Count leading indentation in columns (expanding tabs to 4-column stops) and
/// return `(columns_added, bytes_consumed)`.
#[inline]
fn count_indent(slice: &[u8], start_col: usize) -> (usize, usize) {
	let mut col = start_col;
	let mut idx = 0usize;
	while idx < slice.len() {
		match slice[idx] {
			b' ' => {
				col += 1;
				idx += 1;
			}
			b'\t' => {
				col += 4 - (col % 4);
				idx += 1;
			}
			_ => break,
		}
	}
	(col - start_col, idx)
}

/// Whether the slice remaining after [`count_indent`] contains only blank
/// characters (`\r` and trailing spaces/tabs).
#[inline]
fn is_blank_after_indent(after_indent: &[u8]) -> bool {
	after_indent.is_empty()
		|| (after_indent[0] == b'\r'
			&& after_indent[1..]
				.iter()
				.all(|&b| b == b' ' || b == b'\t' || b == b'\r'))
}

/// Parse a `CommonMark` fenced code block opener (` ``` ` or `~~~`).
/// Returns `(fence_byte, fence_len)`.
fn parse_opening_fence(trimmed: &[u8]) -> Option<(u8, usize)> {
	let &first = trimmed.first()?;
	if first != b'`' && first != b'~' {
		return None;
	}
	let mut count = 1usize;
	while count < trimmed.len() && trimmed[count] == first {
		count += 1;
	}
	if count < 3 {
		return None;
	}
	// Backtick fence info strings cannot contain backticks (CommonMark §4.5).
	if first == b'`' && memchr::memchr(b'`', &trimmed[count..]).is_some() {
		return None;
	}
	Some((first, count))
}

/// Whether `trimmed` closes a fenced code block opened with `(fence_byte, fence_len)`.
fn is_closing_fence(trimmed: &[u8], fence_byte: u8, fence_len: usize) -> bool {
	let mut count = 0usize;
	while count < trimmed.len() && trimmed[count] == fence_byte {
		count += 1;
	}
	if count < fence_len {
		return false;
	}
	trimmed[count..]
		.iter()
		.all(|&b| b == b' ' || b == b'\t' || b == b'\r')
}

/// Check if `trimmed` begins with a `CommonMark` unordered or ordered list marker
/// (`- `, `* `, `+ `, or `1. ` / `1) `). Returns `(bytes_consumed, col_delta)`.
fn parse_list_marker(trimmed: &[u8]) -> Option<(usize, usize)> {
	let &first = trimmed.first()?;
	if matches!(first, b'-' | b'*' | b'+') {
		if trimmed.len() == 1 {
			return Some((1, 2));
		}
		if matches!(trimmed[1], b' ' | b'\t') {
			return Some((2, 2));
		}
		return None;
	}
	if first.is_ascii_digit() {
		let mut digits = 1usize;
		while digits < trimmed.len() && digits < 9 && trimmed[digits].is_ascii_digit() {
			digits += 1;
		}
		if digits < trimmed.len() && matches!(trimmed[digits], b'.' | b')') {
			let after_delim = digits + 1;
			if after_delim == trimmed.len() {
				return Some((after_delim, after_delim + 1));
			}
			if matches!(trimmed[after_delim], b' ' | b'\t') {
				return Some((after_delim + 1, after_delim + 1));
			}
		}
	}
	None
}

/// Whether `trimmed` is a block-level construct that does not open/continue a
/// paragraph (ATX heading or thematic break).
fn is_non_paragraph_line(trimmed: &[u8]) -> bool {
	let Some(&first) = trimmed.first() else {
		return true;
	};
	if first == b'#' {
		let hashes = trimmed.iter().take_while(|&&b| b == b'#').count();
		if hashes <= 6
			&& (hashes == trimmed.len() || matches!(trimmed[hashes], b' ' | b'\t' | b'\r'))
		{
			return true;
		}
	}
	if matches!(first, b'-' | b'*' | b'_') {
		let mut count = 0usize;
		let mut all_valid = true;
		for &b in trimmed {
			if b == first {
				count += 1;
			} else if !matches!(b, b' ' | b'\t' | b'\r') {
				all_valid = false;
				break;
			}
		}
		if all_valid && count >= 3 {
			return true;
		}
	}
	false
}
