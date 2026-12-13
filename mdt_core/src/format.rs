//! Internal markdown table normalization.
//!
//! mdt never reformats provider text, with one exception: when
//! `[format] tables` is enabled, [`normalize_markdown_tables_cow`] aligns GFM
//! table columns the same way dprint's markdown plugin does, so template
//! files and formatter-owned output files converge byte-for-byte without
//! excluding either side from a formatter.
//!
//! The rules mirror `dprint-plugin-markdown` 0.22.x, verified by probing
//! `dprint fmt --stdin` and by reading its `gen_table` implementation:
//!
//! - Column width is the maximum display width of every cell in the column
//!   (CJK characters count as two), or `colons + 1` for aligned columns so
//!   the delimiter keeps at least one dash.
//! - Cells are trimmed and padded: left and unaligned columns pad on the
//!   right, right-aligned columns pad on the left, and centered columns
//!   split the padding with the extra space on the right.
//! - The delimiter row is regenerated: alignment colons plus dashes filling
//!   the column width exactly — long delimiter rows shrink, short ones grow.
//! - Rows with fewer cells than the header are padded with empty cells.
//!
//! Deliberate deviations from dprint, all in the conservative direction:
//!
//! - Tables inside fenced code blocks are never touched. dprint formats
//!   ```` ```markdown ```` fences recursively; mdt leaves every fence alone
//!   so code samples keep their bytes.
//! - A body row with more cells than the header leaves the whole table
//!   unchanged. dprint truncates the row; mdt does not destroy content.
//! - A line without a pipe ends the table instead of becoming a row, so
//!   prose that follows a table without a blank line is never swallowed.
//! - A table glued to preceding paragraph text is left alone; mdt inserts
//!   no blank lines and does not move content between blocks.

use std::borrow::Cow;

/// Alignment of one table column, taken from its delimiter-row cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColumnAlignment {
	/// `---` — cells pad on the right.
	None,
	/// `:--` — cells pad on the right.
	Left,
	/// `:-:` — cells center, extra space on the right.
	Center,
	/// `--:` — cells pad on the left.
	Right,
}

impl ColumnAlignment {
	/// Number of colon characters the delimiter cell renders with.
	const fn colon_count(self) -> usize {
		match self {
			Self::None => 0,
			Self::Left | Self::Right => 1,
			Self::Center => 2,
		}
	}
}

/// A parsed GFM table block borrowing every cell directly from the source text.
struct TableBlock<'a> {
	/// Leading whitespace shared by every row (list indentation).
	indent: &'a str,
	/// Trimmed header cells.
	header: Vec<&'a str>,
	/// Per-column alignment from the delimiter row.
	alignments: Vec<ColumnAlignment>,
	/// Flat row-major body cells with stride `header.len()`.
	/// Short rows are padded with `""` at parse time.
	body_cells: Vec<&'a str>,
}

/// Apply the enabled `[format]` rules to block content, avoiding heap
/// allocation whenever no formatting change is needed.
///
/// Table alignment runs first so the trailing-whitespace rule sees the
/// re-rendered delimiter row. Both rules skip fenced code blocks: internal
/// formatting never rewrites code.
pub(crate) fn normalize_cow(
	content: &str,
	rules: crate::config::ResolvedFormatRules,
) -> Cow<'_, str> {
	if !rules.tables && !rules.trailing_whitespace {
		return Cow::Borrowed(content);
	}

	let after_tables = if rules.tables {
		normalize_markdown_tables_cow(content)
	} else {
		Cow::Borrowed(content)
	};

	if rules.trailing_whitespace {
		match after_tables {
			Cow::Borrowed(s) => trim_trailing_whitespace_cow(s),
			Cow::Owned(s) => {
				match trim_trailing_whitespace_cow(&s) {
					Cow::Borrowed(_) => Cow::Owned(s),
					Cow::Owned(trimmed) => Cow::Owned(trimmed),
				}
			}
		}
	} else {
		after_tables
	}
}

/// Trim trailing whitespace from every line, leaving fenced code blocks
/// untouched. Returns `Cow::Borrowed` without allocating when already clean.
pub(crate) fn trim_trailing_whitespace_cow(content: &str) -> Cow<'_, str> {
	let mut out: Option<String> = None;
	let mut fence: Option<(u8, usize)> = None;
	let mut byte_offset = 0usize;

	for (i, line) in content.split('\n').enumerate() {
		if let Some((fence_byte, fence_len)) = fence {
			if is_closing_fence(line, fence_byte, fence_len) {
				fence = None;
			}
			if let Some(buf) = out.as_mut() {
				if i > 0 {
					buf.push('\n');
				}
				buf.push_str(line);
			} else {
				byte_offset += line.len() + 1;
			}
			continue;
		}

		if let Some((fence_byte, fence_len)) = opening_fence(line) {
			fence = Some((fence_byte, fence_len));
			if let Some(buf) = out.as_mut() {
				if i > 0 {
					buf.push('\n');
				}
				buf.push_str(line);
			} else {
				byte_offset += line.len() + 1;
			}
			continue;
		}

		if let Some(buf) = out.as_mut() {
			if i > 0 {
				buf.push('\n');
			}
			buf.push_str(trim_line_end_if_needed(line).unwrap_or(line));
		} else if let Some(trimmed) = trim_line_end_if_needed(line) {
			let mut s = String::with_capacity(content.len());
			s.push_str(&content[..byte_offset]);
			s.push_str(trimmed);
			out = Some(s);
		} else {
			byte_offset += line.len() + 1;
		}
	}

	match out {
		Some(s) => Cow::Owned(s),
		None => Cow::Borrowed(content),
	}
}

/// Fast-reject lines ending in a non-whitespace ASCII byte before invoking
/// `str::trim_end`. Returns `Some(trimmed)` only when the line actually had
/// trailing whitespace.
#[inline]
fn trim_line_end_if_needed(line: &str) -> Option<&str> {
	let last = *line.as_bytes().last()?;
	if last < 0x80 && !matches!(last, b' ' | b'\t' | b'\r' | 0x0b | 0x0c) {
		return None;
	}
	let trimmed = line.trim_end();
	(trimmed.len() != line.len()).then_some(trimmed)
}

/// Trim trailing whitespace from every line, leaving fenced code blocks
/// untouched.
///
/// Idempotent, like every `[format]` rule: trimming already-trimmed content
/// returns it unchanged.
#[cfg(test)]
pub(crate) fn trim_trailing_whitespace(content: &str) -> String {
	trim_trailing_whitespace_cow(content).into_owned()
}

/// Align every GFM table in `content`, returning `Cow::Borrowed` without
/// allocating when no table exists or no table changes.
pub(crate) fn normalize_markdown_tables_cow(content: &str) -> Cow<'_, str> {
	if memchr::memchr(b'|', content.as_bytes()).is_none() {
		return Cow::Borrowed(content);
	}

	let lines: Vec<&str> = content.split('\n').collect();
	let mut out: Option<String> = None;
	// Open fence: (fence byte, run length). Lines inside a fence pass through
	// untouched.
	let mut fence: Option<(u8, usize)> = None;
	let mut table = TableBlock {
		indent: "",
		header: Vec::new(),
		alignments: Vec::new(),
		body_cells: Vec::new(),
	};
	let mut delimiter_cells: Vec<&str> = Vec::new();
	let mut widths: Vec<usize> = Vec::new();
	let mut line_buf = String::new();
	let mut index = 0usize;
	let mut byte_offset = 0usize;

	while index < lines.len() {
		let line = lines[index];

		if let Some((fence_byte, fence_len)) = fence {
			if let Some(buf) = out.as_mut() {
				if index > 0 {
					buf.push('\n');
				}
				buf.push_str(line);
			} else if index + 1 < lines.len() {
				byte_offset += line.len() + 1;
			}
			if is_closing_fence(line, fence_byte, fence_len) {
				fence = None;
			}
			index += 1;
			continue;
		}

		if let Some((fence_byte, fence_len)) = opening_fence(line) {
			if let Some(buf) = out.as_mut() {
				if index > 0 {
					buf.push('\n');
				}
				buf.push_str(line);
			} else if index + 1 < lines.len() {
				byte_offset += line.len() + 1;
			}
			fence = Some((fence_byte, fence_len));
			index += 1;
			continue;
		}

		if let Some(consumed) = try_parse_table(&lines, index, &mut table, &mut delimiter_cells) {
			compute_column_widths(&table, &mut widths);
			let mut row_offset = byte_offset;

			for row_idx in 0..consumed {
				let line_idx = index + row_idx;
				if let Some(buf) = out.as_mut() {
					if line_idx > 0 {
						buf.push('\n');
					}
					write_table_row(buf, &table, &widths, row_idx);
				} else {
					line_buf.clear();
					write_table_row(&mut line_buf, &table, &widths, row_idx);
					if line_buf.as_str() == lines[line_idx] {
						if line_idx + 1 < lines.len() {
							row_offset += lines[line_idx].len() + 1;
						}
					} else {
						let mut s = String::with_capacity(content.len() + 64);
						s.push_str(&content[..row_offset]);
						s.push_str(&line_buf);
						out = Some(s);
					}
				}
			}

			if out.is_none() {
				byte_offset = row_offset;
			}
			index += consumed;
		} else {
			if let Some(buf) = out.as_mut() {
				if index > 0 {
					buf.push('\n');
				}
				buf.push_str(line);
			} else if index + 1 < lines.len() {
				byte_offset += line.len() + 1;
			}
			index += 1;
		}
	}

	match out {
		Some(s) => Cow::Owned(s),
		None => Cow::Borrowed(content),
	}
}

/// Align every GFM table in `content`.
///
/// Idempotent: normalizing already-normalized content returns it unchanged.
/// Content is expected to use `\n` line endings; every caller normalizes
/// before splicing and restores afterwards.
#[cfg(test)]
pub(crate) fn normalize_markdown_tables(content: &str) -> String {
	normalize_markdown_tables_cow(content).into_owned()
}

/// Parse the table starting at `lines[start]`, if any, reusing `table` and
/// `delimiter_cells` buffers.
///
/// Returns the number of lines the table spans, or `None` when the lines do
/// not form a table this module normalizes.
fn try_parse_table<'a>(
	lines: &[&'a str],
	start: usize,
	table: &mut TableBlock<'a>,
	delimiter_cells: &mut Vec<&'a str>,
) -> Option<usize> {
	let header_line = lines[start];
	let trimmed_header = header_line.trim();

	if trimmed_header.is_empty() || !has_unescaped_pipe(trimmed_header) {
		return None;
	}

	// A table cannot interrupt a paragraph; only detect one after a blank
	// line, a heading, an HTML comment, a closing fence, or at the start of
	// the content.
	if let Some(previous) = start.checked_sub(1).map(|index| lines[index]) {
		let previous = previous.trim();
		let block_boundary = previous.is_empty()
			|| previous.starts_with('#')
			|| previous.starts_with("<!--")
			|| opening_fence(previous).is_some();
		if !block_boundary {
			return None;
		}
	}

	let delimiter_line = *lines.get(start + 1)?;
	let trimmed_delimiter = delimiter_line.trim();

	if trimmed_delimiter.is_empty() || !has_unescaped_pipe(trimmed_delimiter) {
		return None;
	}

	table.header.clear();
	split_row_cells_into(header_line, &mut table.header);
	delimiter_cells.clear();
	split_row_cells_into(delimiter_line, delimiter_cells);

	let col_count = table.header.len();
	if col_count == 0 || col_count != delimiter_cells.len() {
		return None;
	}

	table.alignments.clear();
	for &cell in &*delimiter_cells {
		table.alignments.push(parse_delimiter_cell(cell)?);
	}

	table.body_cells.clear();
	let mut end = start + 2;

	while let Some(&line) = lines.get(end) {
		let trimmed = line.trim();
		if trimmed.is_empty() || !has_unescaped_pipe(trimmed) {
			break;
		}
		let row_start = table.body_cells.len();
		split_row_cells_into(line, &mut table.body_cells);
		let row_len = table.body_cells.len() - row_start;
		// Never truncate a row: leave tables with overflowing rows alone.
		if row_len > col_count {
			return None;
		}
		if row_len < col_count {
			table.body_cells.resize(row_start + col_count, "");
		}
		end += 1;
	}

	let indent_len = header_line.len() - header_line.trim_start().len();
	table.indent = &header_line[..indent_len];

	Some(end - start)
}

/// Compute per-column widths into `widths`: the widest cell, the alignment's
/// colon requirement, and at least one column so the delimiter keeps a dash.
fn compute_column_widths(table: &TableBlock<'_>, widths: &mut Vec<usize>) {
	let col_count = table.header.len();
	widths.clear();
	widths.reserve(col_count);

	for (&header_cell, &alignment) in table.header.iter().zip(&table.alignments) {
		let mut width = display_width(header_cell);
		if alignment != ColumnAlignment::None {
			width = width.max(alignment.colon_count() + 1);
		}
		widths.push(width.max(1));
	}

	for row in table.body_cells.chunks_exact(col_count) {
		for (width, &cell) in widths.iter_mut().zip(row) {
			let cell_width = display_width(cell);
			if cell_width > *width {
				*width = cell_width;
			}
		}
	}
}

fn write_table_row(out: &mut String, table: &TableBlock<'_>, widths: &[usize], row_idx: usize) {
	match row_idx {
		0 => write_row(out, table.indent, &table.header, widths, &table.alignments),
		1 => write_delimiter_row(out, table.indent, widths, &table.alignments),
		_ => {
			let col_count = table.header.len();
			let start = (row_idx - 2) * col_count;
			let cells = &table.body_cells[start..start + col_count];
			write_row(out, table.indent, cells, widths, &table.alignments);
		}
	}
}

fn write_row(
	out: &mut String,
	indent: &str,
	cells: &[&str],
	widths: &[usize],
	alignments: &[ColumnAlignment],
) {
	out.push_str(indent);
	out.push_str("| ");

	for (column, &width) in widths.iter().enumerate() {
		if column > 0 {
			out.push_str(" | ");
		}

		let cell = cells.get(column).copied().unwrap_or("");
		let alignment = alignments
			.get(column)
			.copied()
			.unwrap_or(ColumnAlignment::None);
		push_padded_cell(out, cell, width, alignment);
	}

	out.push_str(" |");
}

fn write_delimiter_row(
	out: &mut String,
	indent: &str,
	widths: &[usize],
	alignments: &[ColumnAlignment],
) {
	out.push_str(indent);
	out.push_str("| ");

	for (column, &width) in widths.iter().enumerate() {
		if column > 0 {
			out.push_str(" | ");
		}

		let alignment = alignments
			.get(column)
			.copied()
			.unwrap_or(ColumnAlignment::None);
		let dashes = width.saturating_sub(alignment.colon_count());

		if matches!(alignment, ColumnAlignment::Left | ColumnAlignment::Center) {
			out.push(':');
		}
		push_dashes(out, dashes);
		if matches!(alignment, ColumnAlignment::Right | ColumnAlignment::Center) {
			out.push(':');
		}
	}

	out.push_str(" |");
}

/// Append `cell` padded to `width` according to the column alignment directly
/// into `out`.
fn push_padded_cell(out: &mut String, cell: &str, width: usize, alignment: ColumnAlignment) {
	let difference = width.saturating_sub(display_width(cell));

	match alignment {
		ColumnAlignment::None | ColumnAlignment::Left => {
			out.push_str(cell);
			push_spaces(out, difference);
		}
		ColumnAlignment::Right => {
			push_spaces(out, difference);
			out.push_str(cell);
		}
		// The extra space goes on the right, matching dprint's floor/ceil
		// split.
		ColumnAlignment::Center => {
			let leading = difference / 2;
			push_spaces(out, leading);
			out.push_str(cell);
			push_spaces(out, difference - leading);
		}
	}
}

#[inline]
fn push_spaces(out: &mut String, mut count: usize) {
	const SPACES: &str = "                                ";
	while count >= SPACES.len() {
		out.push_str(SPACES);
		count -= SPACES.len();
	}
	if count > 0 {
		out.push_str(&SPACES[..count]);
	}
}

#[inline]
fn push_dashes(out: &mut String, mut count: usize) {
	const DASHES: &str = "--------------------------------";
	while count >= DASHES.len() {
		out.push_str(DASHES);
		count -= DASHES.len();
	}
	if count > 0 {
		out.push_str(&DASHES[..count]);
	}
}

/// Display width of a single table cell in terminal columns, using a fast
/// printable-ASCII path and compact UAX #11 / Emoji width ranges for
/// non-ASCII scalar values.
#[inline]
fn display_width(cell: &str) -> usize {
	if cell.bytes().all(|b| (0x20..0x7f).contains(&b)) {
		return cell.len();
	}
	cell.chars().map(char_display_width).sum()
}

/// Display width of a single Unicode scalar value in terminal columns.
const fn char_display_width(ch: char) -> usize {
	let cp = ch as u32;
	if matches!(cp, 0x20..=0x7E) {
		return 1;
	}
	// Control characters and zero-width characters (combining marks,
	// variation selectors, joiners, BOM, soft hyphen).
	if matches!(
		cp,
		0x0000..=0x001F
			| 0x007F..=0x009F
			| 0x00AD
			| 0x0300..=0x036F
			| 0x1AB0..=0x1AFF
			| 0x1DC0..=0x1DFF
			| 0x200B..=0x200D
			| 0x20D0..=0x20FF
			| 0x3099..=0x309A
			| 0xFE00..=0xFE0F
			| 0xFE20..=0xFE2F
			| 0xFEFF
			| 0xE_0100..=0xE_01EF
	) {
		return 0;
	}
	// East Asian Wide / Fullwidth (UAX #11) and Emoji presentation ranges.
	if matches!(
		cp,
		0x1100..=0x115F
			| 0x231A..=0x231B
			| 0x2329..=0x232A
			| 0x23E9..=0x23EC
			| 0x23F0
			| 0x23F3
			| 0x25FD..=0x25FE
			| 0x2614..=0x2615
			| 0x2648..=0x2653
			| 0x267F
			| 0x2693
			| 0x26A1
			| 0x26AA..=0x26AB
			| 0x26BD..=0x26BE
			| 0x26C4..=0x26C5
			| 0x26CE
			| 0x26D4
			| 0x26EA
			| 0x26F2..=0x26F3
			| 0x26F5
			| 0x26FA
			| 0x26FD
			| 0x2705
			| 0x270A..=0x270B
			| 0x2728
			| 0x274C
			| 0x274E
			| 0x2753..=0x2755
			| 0x2757
			| 0x2795..=0x2797
			| 0x27B0
			| 0x27BF
			| 0x2B1B..=0x2B1C
			| 0x2B50
			| 0x2B55
			| 0x2E80..=0x303E
			| 0x3040..=0xA4CF
			| 0xAC00..=0xD7A3
			| 0xF900..=0xFAFF
			| 0xFE10..=0xFE19
			| 0xFE30..=0xFE6F
			| 0xFF00..=0xFF60
			| 0xFFE0..=0xFFE6
			| 0x1_F300..=0x1_FAFF
			| 0x2_0000..=0x3_FFFD
	) {
		return 2;
	}
	1
}

#[inline]
fn is_escaped_pipe(bytes: &[u8], pipe_pos: usize) -> bool {
	let mut backslashes = 0usize;
	let mut idx = pipe_pos;
	while idx > 0 && bytes[idx - 1] == b'\\' {
		backslashes += 1;
		idx -= 1;
	}
	backslashes & 1 == 1
}

/// Split a table row into zero-copy trimmed cell slices on unescaped pipes.
///
/// A single leading or trailing pipe is dropped: `| a | b |` and `a | b`
/// both split to `["a", "b"]`. `\|` is a literal pipe and `\\` a literal
/// backslash, so `\\|` still separates cells.
fn split_row_cells_into<'a>(line: &'a str, out: &mut Vec<&'a str>) {
	let trimmed = line.trim();
	let rest = trimmed.strip_prefix('|').unwrap_or(trimmed);
	let bytes = rest.as_bytes();
	let mut cell_start = 0usize;
	let mut search_from = 0usize;

	while let Some(rel) = memchr::memchr(b'|', &bytes[search_from..]) {
		let pipe_pos = search_from + rel;
		if is_escaped_pipe(bytes, pipe_pos) {
			search_from = pipe_pos + 1;
			continue;
		}
		out.push(rest[cell_start..pipe_pos].trim());
		cell_start = pipe_pos + 1;
		search_from = cell_start;
		if cell_start == bytes.len() {
			return;
		}
	}

	out.push(rest[cell_start..].trim());
}

/// Parse a delimiter-row cell such as `---`, `:--`, `--:`, or `:-:`.
///
/// Returns `None` when the cell is not delimiter-shaped, which means the
/// line is not a table delimiter row.
fn parse_delimiter_cell(cell: &str) -> Option<ColumnAlignment> {
	let bytes = cell.as_bytes();
	let left = bytes.first() == Some(&b':');
	let right = bytes.len() > usize::from(left) && bytes.last() == Some(&b':');

	let dashes = &bytes[usize::from(left)..bytes.len() - usize::from(right)];

	if dashes.is_empty() || !dashes.iter().all(|&b| b == b'-') {
		return None;
	}

	Some(match (left, right) {
		(true, true) => ColumnAlignment::Center,
		(true, false) => ColumnAlignment::Left,
		(false, true) => ColumnAlignment::Right,
		(false, false) => ColumnAlignment::None,
	})
}

/// Whether the line contains a pipe that is not backslash-escaped.
fn has_unescaped_pipe(line: &str) -> bool {
	let bytes = line.as_bytes();
	let mut search_from = 0usize;

	while let Some(rel) = memchr::memchr(b'|', &bytes[search_from..]) {
		let pipe_pos = search_from + rel;
		if !is_escaped_pipe(bytes, pipe_pos) {
			return true;
		}
		search_from = pipe_pos + 1;
	}

	false
}

/// The fence a line opens, if it starts a fenced code block.
fn opening_fence(line: &str) -> Option<(u8, usize)> {
	let bytes = line.trim_start().as_bytes();
	let &fence_byte = bytes.first()?;
	if fence_byte != b'`' && fence_byte != b'~' {
		return None;
	}

	let count = bytes.iter().take_while(|&&b| b == fence_byte).count();
	if count < 3 {
		return None;
	}

	// CommonMark forbids backticks in the info string of a backtick fence.
	if fence_byte == b'`' && memchr::memchr(b'`', &bytes[count..]).is_some() {
		return None;
	}

	Some((fence_byte, count))
}

/// Whether the line closes the given open fence.
fn is_closing_fence(line: &str, fence_byte: u8, fence_len: usize) -> bool {
	let bytes = line.trim().as_bytes();
	bytes.len() >= fence_len
		&& bytes.first() == Some(&fence_byte)
		&& bytes.iter().all(|&b| b == fence_byte)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn already_formatted_table_borrows_without_allocating() {
		let clean = "# Title\n\n| a   | bbbb |\n| --- | ---- |\n| ccc | d    |\n";
		assert!(matches!(
			normalize_markdown_tables_cow(clean),
			Cow::Borrowed(_)
		));
	}

	#[test]
	fn second_table_dirty_preserves_clean_prefix_and_formats_second() {
		let input = "| a | b |\n| - | - |\n| c | d |\n\n| ee | f |\n| --- | --- |\n| g | h |\n";
		let expected = "| a | b |\n| - | - |\n| c | d |\n\n| ee | f |\n| -- | - |\n| g  | h |\n";
		let out = normalize_markdown_tables_cow(input);
		assert!(matches!(out, Cow::Owned(_)));
		assert_eq!(out.as_ref(), expected);
	}

	#[test]
	fn trim_trailing_whitespace_borrows_when_clean_and_handles_unicode_spaces() {
		let clean = "hello\nworld\n日本語\n";
		assert!(matches!(
			trim_trailing_whitespace_cow(clean),
			Cow::Borrowed(_)
		));

		let dirty = "clean\ndirty\u{00a0}\n```txt\nkept   \n```\ntrail \t\n";
		let out = trim_trailing_whitespace_cow(dirty);
		assert_eq!(out.as_ref(), "clean\ndirty\n```txt\nkept   \n```\ntrail\n");
	}

	#[test]
	fn backtick_info_string_with_backtick_is_not_a_fence() {
		assert!(opening_fence("```rust").is_some());
		assert!(opening_fence("~~~rust~~~").is_some());
		assert!(opening_fence("```inline```").is_none());
	}

	#[test]
	fn split_row_cells_handles_escaped_pipes_and_backslashes() {
		let mut cells = Vec::new();
		split_row_cells_into("| a \\| b | c \\\\| d |", &mut cells);
		assert_eq!(cells, vec!["a \\| b", "c \\\\", "d"]);

		cells.clear();
		split_row_cells_into("| a | b \\|", &mut cells);
		assert_eq!(cells, vec!["a", "b \\|"]);
	}

	#[test]
	fn display_width_handles_ascii_control_combining_cjk_hangul_and_emoji() {
		let cases = [
			("", 0),
			("hello", 5),
			("a \\| b", 6),
			("a\tb", 2),
			("x\x7fy", 2),
			("café", 4),
			("e\u{0301}", 1),
			("a\u{200B}b", 2),
			("a\u{00AD}b", 2),
			("日本語", 6),
			("日本語の長いテキスト", 20),
			("한글", 4),
			("🚀", 2),
			("✅", 2),
		];
		for (sample, expected) in cases {
			assert_eq!(display_width(sample), expected, "sample: {sample:?}");
		}
	}
}
