use tracing::debug;

use crate::config::CodeBlockFilter;
use crate::lexer::TagParseOutcome;
use crate::lexer::find_comment_open;
use crate::lexer::parse_tag_comment;
use crate::markdown_scanner::scan_source_comments_from;
use crate::parser::Block;
use crate::parser::DiagnosticBlockBuilder;
use crate::parser::ParseDiagnostic;

/// Parse source code content and return blocks together with diagnostics.
/// When `filter` is enabled, HTML comments inside fenced code blocks
/// (within doc comments) are excluded from scanning.
pub fn parse_source_with_diagnostics(
	content: &str,
	filter: &CodeBlockFilter,
) -> (Vec<Block>, Vec<ParseDiagnostic>) {
	let Some(first_open) = find_comment_open(content.as_bytes()) else {
		debug!(
			content_len = content.len(),
			"parsing source file with diagnostics"
		);
		return (Vec::new(), Vec::new());
	};
	parse_source_with_diagnostics_from(content, filter, first_open)
}

/// Parse source code content starting from a known first `<!--` byte offset
/// (e.g. when the caller already ran [`find_comment_open`] as a fast-path
/// check), avoiding a redundant scan from byte 0.
pub(crate) fn parse_source_with_diagnostics_from(
	content: &str,
	filter: &CodeBlockFilter,
	first_open: usize,
) -> (Vec<Block>, Vec<ParseDiagnostic>) {
	debug!(
		content_len = content.len(),
		"parsing source file with diagnostics"
	);

	let code_block_ranges = if filter.is_enabled() {
		find_fenced_code_block_ranges(content, filter)
	} else {
		Vec::new()
	};

	let mut builder = DiagnosticBlockBuilder::new();
	let mut unknown_buf = Vec::new();
	let mut range_idx = 0usize;

	scan_source_comments_from(content, first_open, |comment, position| {
		if !code_block_ranges.is_empty() {
			let offset = position.start.offset;
			while range_idx < code_block_ranges.len() && code_block_ranges[range_idx].end <= offset
			{
				range_idx += 1;
			}
			if let Some(range) = code_block_ranges.get(range_idx) {
				if offset >= range.start && offset < range.end {
					return;
				}
			}
		}

		if let TagParseOutcome::Recognized(tag) = parse_tag_comment(comment, Some(&mut unknown_buf))
		{
			for unknown_name in unknown_buf.drain(..) {
				builder.push_diagnostic(ParseDiagnostic::UnknownTransformer {
					name: unknown_name.to_string(),
					line: position.start.line,
					column: position.start.column,
				});
			}
			// Source code often mentions a closing tag in a string literal or a
			// backtick code span (`"<!-- {/x} -->"`, `'<!-- {/x} -->'`). That
			// text is not a tag, so it must not fail the check as an unmatched
			// closing tag.
			builder.push_tag(tag, position, Some(content));
		}
	});

	builder.finish()
}

/// Whether `offset` sits inside a string literal or an inline code span on
/// its line: an odd number of `'`, `"`, or backticks precede it.
pub(crate) fn is_quoted(content: &str, offset: usize) -> bool {
	if offset > content.len() || !content.is_char_boundary(offset) {
		return false;
	}
	let before_all = &content.as_bytes()[..offset];
	let line_start = memchr::memrchr(b'\n', before_all).map_or(0, |index| index + 1);
	let before = &before_all[line_start..];
	let mut single = 0usize;
	let mut double = 0usize;
	let mut tick = 0usize;
	for &b in before {
		match b {
			b'\'' => single += 1,
			b'"' => double += 1,
			b'`' => tick += 1,
			_ => {}
		}
	}
	single % 2 == 1 || double % 2 == 1 || tick % 2 == 1
}

/// A byte range representing the content region of a fenced code block.
struct CodeBlockRange {
	start: usize,
	end: usize,
}

/// Match a single known comment marker at the start of `trimmed` (with leading
/// whitespace already removed), including one optional trailing ASCII space.
/// Longer markers are checked first per leading byte to avoid partial matches.
#[inline]
fn comment_prefix_len(trimmed: &str) -> Option<usize> {
	let first = *trimmed.as_bytes().first()?;
	let candidates: &[&str] = match first {
		b'/' => &["///!", "//!", "///", "//"],
		b'#' => &["##", "#"],
		b'*' => &["* ", "**", "*"],
		b';' => &[";"],
		b'-' => &["--"],
		_ => return None,
	};

	for prefix in candidates {
		if let Some(rest) = trimmed.strip_prefix(prefix) {
			let space_len = usize::from(rest.starts_with(' '));
			return Some(prefix.len() + space_len);
		}
	}

	None
}

/// Strip leading whitespace and a single comment prefix from a line,
/// returning the remaining text after stripping.
#[inline]
fn strip_comment_prefix(line: &str) -> &str {
	let trimmed = line.trim_start();
	match comment_prefix_len(trimmed) {
		Some(prefix_len) => &trimmed[prefix_len..],
		None => trimmed,
	}
}

/// Extract the comment prefix (e.g., `/// `, `//! `, `# `) from the start of
/// a line when it begins with a known comment marker. This is the inverse of
/// [`strip_comment_prefix`]: it keeps the leading whitespace, the marker,
/// and one optional trailing space.
///
/// A line of only whitespace is its own prefix, so an indented closing tag
/// (in a markdown list item or a docstring) keeps its indentation. Any other
/// line is not a comment line and yields `""`.
pub(crate) fn extract_comment_prefix(line: &str) -> &str {
	let trimmed = line.trim_start();
	if trimmed.is_empty() {
		return line;
	}

	let leading_ws_len = line.len() - trimmed.len();
	match comment_prefix_len(trimmed) {
		Some(prefix_len) => &line[..leading_ws_len + prefix_len],
		None => "",
	}
}

/// Extract the comment prefix (e.g., `/// `, `//! `, `# `) from the line
/// containing `offset`, using the text before the offset on that line.
/// Returns `""` when the line is not a comment line (e.g., markdown).
pub(crate) fn extract_line_comment_prefix(source: &str, offset: usize) -> &str {
	let line_start = memchr::memrchr(b'\n', &source.as_bytes()[..offset]).map_or(0, |i| i + 1);
	extract_comment_prefix(&source[line_start..offset])
}

/// Find byte ranges of fenced code block content in raw source text.
///
/// This detects fenced code blocks that appear inside doc comments (for
/// example, triple-backtick fences prefixed with `///`) and returns the byte
/// ranges of their content so that HTML comments within can be filtered out.
/// Uses SIMD `memchr` jumps to skip lines without fence delimiters.
fn find_fenced_code_block_ranges(content: &str, filter: &CodeBlockFilter) -> Vec<CodeBlockRange> {
	let bytes = content.as_bytes();
	let len = bytes.len();
	let mut ranges = Vec::new();
	let mut in_code_block = false;
	let mut block_start = 0usize;
	let mut should_skip_current = false;
	let mut fence_byte = b'`';
	let mut fence_len = 0usize;
	let mut pos = 0usize;

	while pos < len {
		let rel = if in_code_block {
			memchr::memchr(fence_byte, &bytes[pos..])
		} else {
			memchr::memchr2(b'`', b'~', &bytes[pos..])
		};
		let Some(rel) = rel else {
			break;
		};
		let hit = pos + rel;
		let line_start = memchr::memrchr(b'\n', &bytes[pos..hit]).map_or(pos, |nl| pos + nl + 1);
		let line_end = memchr::memchr(b'\n', &bytes[hit..]).map_or(len, |nl| hit + nl);
		let line = &content[line_start..line_end];
		let stripped = strip_comment_prefix(line);
		let sbytes = stripped.as_bytes();

		if in_code_block {
			let mut closing_fence_len = 0usize;
			while closing_fence_len < sbytes.len() && sbytes[closing_fence_len] == fence_byte {
				closing_fence_len += 1;
			}
			let after_fence = &stripped[closing_fence_len..];

			if closing_fence_len >= fence_len && after_fence.trim().is_empty() {
				if should_skip_current {
					ranges.push(CodeBlockRange {
						start: block_start,
						end: line_end,
					});
				}
				in_code_block = false;
			}
		} else if let Some(&first) = sbytes.first() {
			if first == b'`' || first == b'~' {
				let mut fl = 1usize;
				while fl < sbytes.len() && sbytes[fl] == first {
					fl += 1;
				}
				// CommonMark §4.5: backtick fence info strings cannot contain
				// backticks, preventing JS template literals and inline code
				// spans from falsely opening a fence.
				if fl >= 3
					&& (first != b'`' || memchr::memchr(b'`', &sbytes[fl..]).is_none())
				{
					let info_string = stripped[fl..].trim();
					fence_byte = first;
					fence_len = fl;
					in_code_block = true;
					block_start = line_start;
					should_skip_current = filter.should_skip(info_string);
				}
			}
		}

		pos = if line_end < len { line_end + 1 } else { len };
	}

	ranges
}
