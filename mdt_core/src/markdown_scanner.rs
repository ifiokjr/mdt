use crate::Point;
use crate::Position;
use crate::lexer::memstr;

/// A lightweight HTML comment node extracted from markdown or source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlNode {
	/// The raw HTML comment text, including `<!--` and `-->`.
	pub value: String,
	/// Source span of the HTML comment.
	pub position: Option<Position>,
}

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
	let mut limit = bytes.len().checked_sub(3)?;
	while let Some(idx) = memchr::memrchr(b'<', &bytes[..limit]) {
		if bytes[idx + 1] == b'!' && bytes[idx + 2] == b'-' && bytes[idx + 3] == b'-' {
			return Some(idx);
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

	while pos <= last_comment_open {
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
			// it, so we can jump straight to its start.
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
				let (_, after_quotes, col) = strip_blockquote_prefix(hit_line);
				let (indent_cols, _) = count_indent(&hit_line[after_quotes..], col);
				if indent_cols == 0 {
					line_no += memchr::memchr_iter(b'\n', &bytes[pos..hit_line_start]).count();
					pos = hit_line_start;
					line_start = hit_line_start;
					list_indent = 0;
					in_paragraph = false;
				} else {
					// Indented target line may depend on preceding paragraph/list
					// state; walk line-by-line until past `hit_line_start`.
					next_special_line_blocked = hit_line_start + 1;
				}
			}
		}

		// Determine current line bounds [line_start..line_end] (excluding '\n').
		let line_end = match memchr::memchr(b'\n', &bytes[pos..]) {
			Some(rel) => pos + rel,
			None => len,
		};
		let next_line_start = if line_end < len { line_end + 1 } else { len };

		// Only apply block-level markdown syntax checks at the start of a line.
		if pos == line_start {
			let line_bytes = &bytes[line_start..line_end];

			// Strip blockquote markers (`>` with up to 3 leading spaces each).
			let (quote_depth, after_quotes, mut col) = strip_blockquote_prefix(line_bytes);
			let rest = &line_bytes[after_quotes..];

			// If a fenced code block is open, check if blockquote depth dropped
			// (which closes the fence) or if this line is the closing fence.
			if let Some(open_fence) = fence {
				if quote_depth < open_fence.quote_depth {
					fence = None;
					in_paragraph = false;
					list_indent = 0;
				} else {
					let (indent_cols, after_indent) = count_indent(rest, col);
					let trimmed = &rest[after_indent..];
					if indent_cols.saturating_sub(open_fence.container_indent) <= 3
						&& is_closing_fence(trimmed, open_fence.byte, open_fence.len)
					{
						fence = None;
						in_paragraph = false;
					}
					pos = next_line_start;
					line_start = next_line_start;
					line_no += 1;
					continue;
				}
			}

			// Blank line resets paragraph state.
			if is_blank_line(rest) {
				in_paragraph = false;
				pos = next_line_start;
				line_start = next_line_start;
				line_no += 1;
				continue;
			}

			let (indent_cols, after_indent) = count_indent(rest, col);
			col += indent_cols;
			let mut cursor_in_line = after_quotes + after_indent;

			// Reset list indentation when a non-blank line dedents below it.
			if indent_cols < list_indent {
				list_indent = 0;
			}

			// Indented code block: 4+ columns beyond active list container when
			// not continuing a paragraph.
			if !in_paragraph && indent_cols >= list_indent + 4 {
				pos = next_line_start;
				line_start = next_line_start;
				line_no += 1;
				continue;
			}

			// Check for a list item marker (e.g. `- `, `* `, `+ `, `1. `, `1) `)
			// so indented blocks/fences inside list items are recognized.
			let mut active_container_indent = list_indent;
			if let Some((marker_bytes, content_col_delta)) =
				parse_list_marker(&line_bytes[cursor_in_line..])
			{
				let new_list_indent = indent_cols + content_col_delta;
				list_indent = new_list_indent;
				active_container_indent = new_list_indent;
				cursor_in_line += marker_bytes;
				col += content_col_delta;
			}

			let trimmed_after_marker = &line_bytes[cursor_in_line..];
			let (extra_indent, extra_bytes) = count_indent(trimmed_after_marker, col);
			let candidate = &trimmed_after_marker[extra_bytes..];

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
					let slice = &content[abs_open..close_end];
					let end_point = advance_point(start_point, slice);
					on_comment(slice, Position::from_points(start_point, end_point));

					// Advance line tracking past any newlines inside the comment.
					advance_line_tracking(bytes, pos, close_end, &mut line_no, &mut line_start);
					pos = close_end;
					in_paragraph = false;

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
				let slice = &content[abs_open..len];
				let end_point = advance_point(start_point, slice);
				on_comment(slice, Position::from_points(start_point, end_point));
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

					if let Some(close_end) = find_code_span_end(bytes, run_end, tick_len) {
						if close_end > line_end {
							advance_line_tracking(
								bytes,
								line_start,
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
						let slice = &content[idx..close_end];
						let end_point = advance_point(start_point, slice);
						on_comment(slice, Position::from_points(start_point, end_point));

						if close_end > line_end {
							advance_line_tracking(
								bytes,
								line_start,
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
/// pass, tracking line/column positions incrementally without building a
/// separate line table.
pub(crate) fn scan_source_comments<'a>(
	content: &'a str,
	mut on_comment: impl FnMut(&'a str, Position),
) {
	let bytes = content.as_bytes();
	let len = bytes.len();
	let mut search_from = 0usize;
	let mut tracked_offset = 0usize;
	let mut line_no = 1usize;
	let mut line_start = 0usize;

	while search_from < len {
		let Some(open_rel) = memstr(&bytes[search_from..], b"<!--") else {
			break;
		};
		let abs_open = search_from + open_rel;
		let after_open = abs_open + 4;
		if after_open >= len {
			break;
		}

		let Some(close_rel) = memstr(&bytes[after_open..], b"-->") else {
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
		search_from = abs_close_end;
	}
}

/// Advance `point` across `slice`, matching `Point::advance_str` semantics.
#[inline]
fn advance_point(mut point: Point, slice: &str) -> Point {
	if memchr::memchr(b'\n', slice.as_bytes()).is_none() {
		point.column += slice.len();
		point.offset += slice.len();
		point
	} else {
		point.advance_str(slice);
		point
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
	let mut cursor = from;
	while let Some(rel) = memchr::memchr(b'\n', &bytes[cursor..to]) {
		*line_no += 1;
		cursor += rel + 1;
		*line_start = cursor;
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
	memstr(&bytes[after_open..], b"-->").map(|rel| after_open + rel + 3)
}

/// Search for a matching closing backtick run of exact length `tick_len`
/// starting at `start`, stopping at a blank line (`CommonMark` inline code spans
/// never cross paragraph boundaries) or EOF.
fn find_code_span_end(bytes: &[u8], start: usize, tick_len: usize) -> Option<usize> {
	let len = bytes.len();
	let mut scan = start;

	while scan < len {
		let rel = memchr::memchr2(b'`', b'\n', &bytes[scan..])?;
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
				return None;
			}
			scan = idx + 1;
		} else {
			let mut run_end = idx + 1;
			while run_end < len && bytes[run_end] == b'`' {
				run_end += 1;
			}
			if run_end - idx == tick_len {
				return Some(run_end);
			}
			scan = run_end;
		}
	}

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

#[inline]
fn is_blank_line(slice: &[u8]) -> bool {
	slice.iter().all(|&b| b == b' ' || b == b'\t' || b == b'\r')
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
