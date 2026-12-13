use crate::Argument;
use crate::BlockType;
use crate::OrderedFloat;
use crate::Transformer;
use crate::TransformerType;

/// A directly parsed mdt tag from an HTML comment, produced without
/// intermediate token-vector or closure-tree allocations.
pub(crate) enum ParsedTag<'a> {
	Open {
		r#type: BlockType,
		name: &'a str,
		transformers: Vec<Transformer>,
		arguments: Vec<String>,
	},
	Close {
		name: &'a str,
	},
}

/// Outcome of attempting to parse an HTML comment slice directly as an mdt tag.
pub(crate) enum TagParseOutcome<'a> {
	/// A valid mdt tag.
	Recognized(ParsedTag<'a>),
	/// An HTML comment that starts like an mdt tag (`<!--` ws* `{` ws* `[@=~/]`)
	/// but fails to parse as a valid tag.
	InvalidTagLike,
	/// An ordinary HTML comment unrelated to mdt.
	NotATag,
}

/// Unescape a double-quoted string body matching `snailquote` semantics.
///
/// Unrecognized escape sequences fall back to returning `inner` verbatim so
/// tags like `replace:"a\qb":"c"` keep their backslashes instead of failing.
fn unescape_double_quoted(inner: &str) -> String {
	let bytes = inner.as_bytes();
	let Some(first_bs) = memchr::memchr(b'\\', bytes) else {
		return inner.to_string();
	};

	let mut out = String::with_capacity(inner.len());
	let mut pos = 0usize;
	let mut bs_idx = first_bs;

	loop {
		out.push_str(&inner[pos..bs_idx]);
		let esc_idx = bs_idx + 1;
		let Some(&esc) = bytes.get(esc_idx) else {
			return inner.to_string();
		};

		let (decoded, next_pos) = match esc {
			b'a' => ('\u{07}', esc_idx + 1),
			b'b' => ('\u{08}', esc_idx + 1),
			b'v' => ('\u{0B}', esc_idx + 1),
			b'f' => ('\u{0C}', esc_idx + 1),
			b'n' => ('\n', esc_idx + 1),
			b'r' => ('\r', esc_idx + 1),
			b't' => ('\t', esc_idx + 1),
			b'e' | b'E' => ('\u{1B}', esc_idx + 1),
			b'\\' => ('\\', esc_idx + 1),
			b'\'' => ('\'', esc_idx + 1),
			b'"' => ('"', esc_idx + 1),
			b'$' => ('$', esc_idx + 1),
			b'`' => ('`', esc_idx + 1),
			b' ' => (' ', esc_idx + 1),
			b'u' => {
				if bytes.get(esc_idx + 1) != Some(&b'{') {
					return inner.to_string();
				}
				let hex_start = esc_idx + 2;
				let Some(rel_end) = memchr::memchr(b'}', &bytes[hex_start..]) else {
					return inner.to_string();
				};
				let hex_end = hex_start + rel_end;
				let Ok(code) = u32::from_str_radix(&inner[hex_start..hex_end], 16) else {
					return inner.to_string();
				};
				let Some(ch) = char::from_u32(code) else {
					return inner.to_string();
				};
				(ch, hex_end + 1)
			}
			_ => return inner.to_string(),
		};

		out.push(decoded);
		pos = next_pos;
		let Some(rel) = memchr::memchr(b'\\', &bytes[pos..]) else {
			out.push_str(&inner[pos..]);
			break;
		};
		bs_idx = pos + rel;
	}

	out
}

#[inline]
fn is_hws(b: u8) -> bool {
	matches!(b, b' ' | b'\t' | b'\r')
}

#[inline]
fn is_ws(b: u8) -> bool {
	matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

#[inline]
fn is_ident_start(b: u8) -> bool {
	b.is_ascii_alphabetic() || b == b'_'
}

#[inline]
fn is_ident_continue(b: u8) -> bool {
	b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Scan an identifier starting at `pos`. Returns `Some((slice, next_pos))`.
#[inline]
fn scan_ident(s: &str, pos: usize) -> Option<(&str, usize)> {
	let bytes = s.as_bytes();
	if pos >= bytes.len() || !is_ident_start(bytes[pos]) {
		return None;
	}
	let mut end = pos + 1;
	while end < bytes.len() && is_ident_continue(bytes[end]) {
		end += 1;
	}
	Some((&s[pos..end], end))
}

/// Scan a block name (`ident ('.' ident)*`) starting at `pos`.
///
/// Each `.`-separated segment must be a valid identifier (`[A-Za-z_][A-Za-z0-9_-]*`).
/// Trailing dots (`foo.`), empty segments (`foo..bar`), and digit-led segments
/// (`foo.1bar`) are rejected by returning `None`.
#[inline]
fn scan_block_name(s: &str, pos: usize) -> Option<(&str, usize)> {
	let bytes = s.as_bytes();
	let (_, mut end) = scan_ident(s, pos)?;
	while end < bytes.len() && bytes[end] == b'.' {
		let (_, seg_end) = scan_ident(s, end + 1)?;
		end = seg_end;
	}
	Some((&s[pos..end], end))
}

/// Return `true` if `name` is a valid block name or namespace prefix
/// (`ident ('.' ident)*`).
#[must_use]
pub fn is_valid_block_name(name: &str) -> bool {
	matches!(scan_block_name(name, 0), Some((_, end)) if end == name.len())
}

/// Scan a quoted string literal (`"..."` or `'...'`) starting at `pos`,
/// matching `r#""([^"\\]|\\.)*""#` and `r"'([^'\\]|\\.)*'"`.
/// Returns `Some((decoded_value, next_pos))`.
fn scan_quoted_string(s: &str, pos: usize) -> Option<(String, usize)> {
	let bytes = s.as_bytes();
	let delim = *bytes.get(pos)?;
	if delim != b'"' && delim != b'\'' {
		return None;
	}
	let mut i = pos + 1;
	let mut has_escape = false;
	while let Some(rel) = memchr::memchr2(delim, b'\\', &bytes[i..]) {
		i += rel;
		if bytes[i] == delim {
			let inner = &s[pos + 1..i];
			let value = if delim == b'"' && has_escape {
				unescape_double_quoted(inner)
			} else {
				inner.to_string()
			};
			return Some((value, i + 1));
		}
		has_escape = true;
		i += 1;
		if i >= bytes.len() || bytes[i] == b'\n' {
			return None;
		}
		// Advance past the full UTF-8 char after `\`.
		let ch_len = s[i..].chars().next()?.len_utf8();
		i += ch_len;
	}
	None
}

/// Scan a numeric literal matching `[0-9]+(\.[0-9]+)?([eE][+-]?[0-9]+)?`.
/// Returns `Some((slice, is_float, next_pos))`.
fn scan_number(s: &str, pos: usize) -> Option<(&str, bool, usize)> {
	let bytes = s.as_bytes();
	if pos >= bytes.len() || !bytes[pos].is_ascii_digit() {
		return None;
	}
	let mut i = pos + 1;
	while i < bytes.len() && bytes[i].is_ascii_digit() {
		i += 1;
	}
	let mut is_float = false;
	if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
		is_float = true;
		i += 2;
		while i < bytes.len() && bytes[i].is_ascii_digit() {
			i += 1;
		}
	}
	if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
		let mut exp = i + 1;
		if exp < bytes.len() && (bytes[exp] == b'+' || bytes[exp] == b'-') {
			exp += 1;
		}
		if exp < bytes.len() && bytes[exp].is_ascii_digit() {
			is_float = true;
			exp += 1;
			while exp < bytes.len() && bytes[exp].is_ascii_digit() {
				exp += 1;
			}
			i = exp;
		}
	}
	Some((&s[pos..i], is_float, i))
}

#[inline]
fn parse_transformer_type(name: &str) -> Option<TransformerType> {
	match name {
		"trim" => Some(TransformerType::Trim),
		"trimStart" | "trim_start" => Some(TransformerType::TrimStart),
		"trimEnd" | "trim_end" => Some(TransformerType::TrimEnd),
		"wrap" => Some(TransformerType::Wrap),
		"indent" => Some(TransformerType::Indent),
		"codeblock" | "codeBlock" | "code_block" => Some(TransformerType::CodeBlock),
		"code" => Some(TransformerType::Code),
		"replace" => Some(TransformerType::Replace),
		"prefix" => Some(TransformerType::Prefix),
		"suffix" => Some(TransformerType::Suffix),
		"linePrefix" | "line_prefix" => Some(TransformerType::LinePrefix),
		"lineSuffix" | "line_suffix" => Some(TransformerType::LineSuffix),
		"if" => Some(TransformerType::If),
		_ => None,
	}
}

/// Directly parse an HTML comment slice (`<!-- ... -->`) as an mdt tag in a
/// single pass with zero intermediate token allocations.
///
/// When `unknown_out` is `Some(buf)` and the comment parses as a valid tag, any
/// unrecognized transformer names are appended to `buf` (borrowed from
/// `comment`). If the comment fails to parse, `buf` is restored to its prior
/// length so invalid tag-like comments never leak unknown-transformer entries.
pub(crate) fn parse_tag_comment<'a>(
	comment: &'a str,
	mut unknown_out: Option<&mut Vec<&'a str>>,
) -> TagParseOutcome<'a> {
	let saved_len = unknown_out.as_deref().map_or(0, Vec::len);
	let outcome = parse_tag_comment_inner(comment, unknown_out.as_deref_mut());
	if !matches!(outcome, TagParseOutcome::Recognized(_)) {
		if let Some(buf) = unknown_out {
			buf.truncate(saved_len);
		}
	}
	outcome
}

fn parse_tag_comment_inner<'a>(
	comment: &'a str,
	mut unknown_out: Option<&mut Vec<&'a str>>,
) -> TagParseOutcome<'a> {
	let bytes = comment.as_bytes();
	if !bytes.starts_with(b"<!--") {
		return TagParseOutcome::NotATag;
	}

	let mut i = 4usize;
	while i < bytes.len() && is_ws(bytes[i]) {
		i += 1;
	}
	if i >= bytes.len() || bytes[i] != b'{' {
		return TagParseOutcome::NotATag;
	}

	// Check whether this looks like an mdt tag (`{` + optional ws + sigil).
	let mut probe = i + 1;
	while probe < bytes.len() && is_ws(bytes[probe]) {
		probe += 1;
	}
	if probe >= bytes.len() || !matches!(bytes[probe], b'@' | b'=' | b'~' | b'/') {
		return TagParseOutcome::NotATag;
	}

	// Valid syntax forbids whitespace between `{` and the sigil.
	if probe != i + 1 {
		return TagParseOutcome::InvalidTagLike;
	}

	let sigil = bytes[i + 1];
	i += 2;

	while i < bytes.len() && is_hws(bytes[i]) {
		i += 1;
	}

	let Some((name_slice, next_i)) = scan_block_name(comment, i) else {
		return TagParseOutcome::InvalidTagLike;
	};
	i = next_i;

	while i < bytes.len() && is_hws(bytes[i]) {
		i += 1;
	}

	if sigil == b'/' {
		if i >= bytes.len() || bytes[i] != b'}' {
			return TagParseOutcome::InvalidTagLike;
		}
		i += 1;
		while i < bytes.len() && is_ws(bytes[i]) {
			i += 1;
		}
		if &bytes[i..] != b"-->" {
			return TagParseOutcome::InvalidTagLike;
		}
		return TagParseOutcome::Recognized(ParsedTag::Close { name: name_slice });
	}

	// Optional positional string arguments (`:"arg1":"arg2"`).
	let mut arguments = Vec::new();
	while i < bytes.len() && bytes[i] == b':' {
		i += 1;
		while i < bytes.len() && is_hws(bytes[i]) {
			i += 1;
		}
		let Some((val, next_i)) = scan_quoted_string(comment, i) else {
			return TagParseOutcome::InvalidTagLike;
		};
		arguments.push(val);
		i = next_i;
		while i < bytes.len() && is_hws(bytes[i]) {
			i += 1;
		}
	}

	// Optional transformer chain (`|name:arg1:arg2|...`).
	let mut transformers = Vec::new();
	while i < bytes.len() && bytes[i] == b'|' {
		i += 1;
		while i < bytes.len() && is_hws(bytes[i]) {
			i += 1;
		}
		let Some((t_name, next_i)) = scan_ident(comment, i) else {
			return TagParseOutcome::InvalidTagLike;
		};
		i = next_i;
		while i < bytes.len() && is_hws(bytes[i]) {
			i += 1;
		}

		let mut args = Vec::new();
		while i < bytes.len() && bytes[i] == b':' {
			i += 1;
			while i < bytes.len() && is_hws(bytes[i]) {
				i += 1;
			}
			let Some(&b) = bytes.get(i) else {
				return TagParseOutcome::InvalidTagLike;
			};
			if b == b'"' || b == b'\'' {
				let Some((val, next_i)) = scan_quoted_string(comment, i) else {
					return TagParseOutcome::InvalidTagLike;
				};
				args.push(Argument::String(val));
				i = next_i;
			} else if b.is_ascii_digit() {
				let Some((num_slice, is_float, next_i)) = scan_number(comment, i) else {
					return TagParseOutcome::InvalidTagLike;
				};
				if is_float {
					let Ok(v) = num_slice.parse::<f64>() else {
						return TagParseOutcome::InvalidTagLike;
					};
					args.push(Argument::Number(OrderedFloat(v)));
				} else {
					let Ok(v) = num_slice.parse::<i64>() else {
						return TagParseOutcome::InvalidTagLike;
					};
					args.push(Argument::Number(OrderedFloat(v as f64)));
				}
				i = next_i;
			} else if is_ident_start(b) {
				let Some((ident, next_i)) = scan_ident(comment, i) else {
					return TagParseOutcome::InvalidTagLike;
				};
				match ident {
					"true" => args.push(Argument::Boolean(true)),
					"false" => args.push(Argument::Boolean(false)),
					_ => return TagParseOutcome::InvalidTagLike,
				}
				i = next_i;
			} else {
				return TagParseOutcome::InvalidTagLike;
			}
			while i < bytes.len() && is_hws(bytes[i]) {
				i += 1;
			}
		}

		if let Some(t_type) = parse_transformer_type(t_name) {
			transformers.push(Transformer {
				r#type: t_type,
				args,
			});
		} else if let Some(unknown) = unknown_out.as_deref_mut() {
			unknown.push(t_name);
		}
	}

	if i >= bytes.len() || bytes[i] != b'}' {
		return TagParseOutcome::InvalidTagLike;
	}
	i += 1;

	while i < bytes.len() && is_ws(bytes[i]) {
		i += 1;
	}
	if &bytes[i..] != b"-->" {
		return TagParseOutcome::InvalidTagLike;
	}

	let r#type = match sigil {
		b'@' => BlockType::Provider,
		b'=' => BlockType::Consumer,
		b'~' => BlockType::Inline,
		_ => return TagParseOutcome::InvalidTagLike,
	};

	TagParseOutcome::Recognized(ParsedTag::Open {
		r#type,
		name: name_slice,
		transformers,
		arguments,
	})
}

/// Find the first occurrence of `<!--` in `haystack`, returning the byte
/// offset of `<`.
///
/// Searches for the rarer `b'!'` byte with SIMD `memchr` and verifies all
/// four bytes with a single 4-byte slice comparison.
#[inline]
pub(crate) fn find_comment_open(haystack: &[u8]) -> Option<usize> {
	if haystack.len() < 4 {
		return None;
	}
	let end = haystack.len() - 2;
	let mut search_from = 1usize;
	while search_from < end {
		let idx = search_from + memchr::memchr(b'!', &haystack[search_from..end])?;
		if &haystack[idx - 1..idx + 3] == b"<!--" {
			return Some(idx - 1);
		}
		search_from = idx + 1;
	}
	None
}

/// Find the first occurrence of `-->` in `haystack`, returning the byte
/// offset of the first `-`.
///
/// Searches for the trailing `>` with SIMD `memchr` instead of `-` so hyphens
/// in prose, identifiers, and markdown horizontal rules do not trigger false
/// hits.
#[inline]
pub(crate) fn find_comment_close(haystack: &[u8]) -> Option<usize> {
	if haystack.len() < 3 {
		return None;
	}
	let mut search_from = 2usize;
	while search_from < haystack.len() {
		let idx = search_from + memchr::memchr(b'>', &haystack[search_from..])?;
		if &haystack[idx - 2..idx] == b"--" {
			return Some(idx - 2);
		}
		search_from = idx + 1;
	}
	None
}
