use tracing::debug;
use tracing::instrument;

use crate::MdtResult;
use crate::config::CodeBlockFilter;
use crate::lexer::TagParseOutcome;
use crate::lexer::memstr;
use crate::lexer::parse_tag_comment;
use crate::markdown_scanner::HtmlNode;
use crate::markdown_scanner::scan_source_comments;
use crate::parser::Block;
use crate::parser::BlockBuilder;
use crate::parser::DiagnosticBlockBuilder;
use crate::parser::ParseDiagnostic;

/// Parse source code content (non-markdown) for mdt blocks by extracting HTML
/// comments directly from the raw text.
#[allow(clippy::unnecessary_wraps)]
#[instrument(skip(content), fields(content_len = content.len()))]
pub fn parse_source(content: &str) -> MdtResult<Vec<Block>> {
	debug!("parsing source file");
	let mut builder = BlockBuilder::new();
	scan_source_comments(content, |comment, position| {
		if let TagParseOutcome::Recognized { tag, .. } = parse_tag_comment(comment, position, false)
		{
			builder.push_tag(tag);
		}
	});
	Ok(builder.finish_lenient())
}

/// Parse source code content and return blocks together with diagnostics.
/// When `filter` is enabled, HTML comments inside fenced code blocks
/// (within doc comments) are excluded from scanning.
#[allow(clippy::unnecessary_wraps)]
#[instrument(skip(content), fields(content_len = content.len()))]
pub fn parse_source_with_diagnostics(
	content: &str,
	filter: &CodeBlockFilter,
) -> MdtResult<(Vec<Block>, Vec<ParseDiagnostic>)> {
	debug!("parsing source file with diagnostics");
	let bytes = content.as_bytes();
	if memstr(bytes, b"<!--").is_none() {
		return Ok((Vec::new(), Vec::new()));
	}

	let code_block_ranges = if filter.is_enabled()
		&& memchr::memchr2(b'`', b'~', bytes).is_some()
	{
		find_fenced_code_block_ranges(content, filter)
	} else {
		Vec::new()
	};

	let mut builder = DiagnosticBlockBuilder::new();
	let is_quoted_at = |offset: usize| is_quoted(content, offset);
	let mut range_idx = 0usize;

	scan_source_comments(content, |comment, position| {
		if !code_block_ranges.is_empty() {
			let offset = position.start.offset;
			while range_idx < code_block_ranges.len()
				&& code_block_ranges[range_idx].end <= offset
			{
				range_idx += 1;
			}
			if let Some(range) = code_block_ranges.get(range_idx) {
				if offset >= range.start && offset < range.end {
					return;
				}
			}
		}

		if let TagParseOutcome::Recognized {
			tag,
			unknown_transformers,
		} = parse_tag_comment(comment, position, true)
		{
			for unknown_name in unknown_transformers {
				builder.push_diagnostic(ParseDiagnostic::UnknownTransformer {
					name: unknown_name,
					line: position.start.line,
					column: position.start.column,
				});
			}
			// Source code often mentions a closing tag in a string literal or a
			// backtick code span (`"<!-- {/x} -->"`, `'<!-- {/x} -->'`). That
			// text is not a tag, so it must not fail the check as an unmatched
			// closing tag.
			builder.push_tag(tag, Some(&is_quoted_at));
		}
	});

	Ok(builder.finish())
}

/// Whether `offset` sits inside a string literal or an inline code span on
/// its line: an odd number of `'`, `"`, or backticks precede it.
fn is_quoted(content: &str, offset: usize) -> bool {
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

/// Extract HTML comments (`<!-- ... -->`) from raw text content, returning
/// [`HtmlNode`]s with exact byte positions.
pub fn extract_html_comments(content: &str) -> Vec<HtmlNode> {
	let mut nodes = Vec::new();
	scan_source_comments(content, |slice, position| {
		nodes.push(HtmlNode {
			value: slice.to_string(),
			position: Some(position),
		});
	});
	nodes
}

/// A byte range representing the content region of a fenced code block.
struct CodeBlockRange {
	start: usize,
	end: usize,
}

/// Common comment prefixes stripped when detecting fenced code blocks in source
/// files. Order matters — longer prefixes are checked first to avoid partial
/// matches.
const COMMENT_PREFIXES: &[&str] = &[
	"///!", "//!", "///", "//", "##", "#", "* ", "**", "*", ";", "--",
];

/// Strip leading whitespace and a single comment prefix from a line,
/// returning the remaining text after stripping.
fn strip_comment_prefix(line: &str) -> &str {
	let trimmed = line.trim_start();

	for prefix in COMMENT_PREFIXES {
		if let Some(rest) = trimmed.strip_prefix(prefix) {
			// Strip one optional space after the prefix.
			return rest.strip_prefix(' ').unwrap_or(rest);
		}
	}

	trimmed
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
	let leading_ws_len = line.len() - trimmed.len();

	if trimmed.is_empty() {
		return line;
	}

	for prefix in COMMENT_PREFIXES {
		if let Some(rest) = trimmed.strip_prefix(prefix) {
			// Include one optional space after the prefix.
			let space_len = usize::from(rest.starts_with(' '));

			return &line[..leading_ws_len + prefix.len() + space_len];
		}
	}
	""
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
fn find_fenced_code_block_ranges(content: &str, filter: &CodeBlockFilter) -> Vec<CodeBlockRange> {
	let mut ranges = Vec::new();
	let mut in_code_block = false;
	let mut block_start = 0;
	let mut should_skip_current = false;
	let mut fence_byte = b'`';
	let mut fence_len = 0;

	let mut offset = 0;

	for line in content.split('\n') {
		let line_end = offset + line.len();
		let stripped = strip_comment_prefix(line);
		let sbytes = stripped.as_bytes();

		if in_code_block {
			let mut closing_fence_len = 0;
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
				let mut fl = 1;
				while fl < sbytes.len() && sbytes[fl] == first {
					fl += 1;
				}
				if fl >= 3 {
					let info_string = stripped[fl..].trim();
					fence_byte = first;
					fence_len = fl;
					in_code_block = true;
					block_start = offset;
					should_skip_current = filter.should_skip(info_string);
				}
			}
		}

		offset = line_end + 1; // +1 for the \n
	}

	ranges
}
