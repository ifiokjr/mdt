use crate::Argument;
#[cfg(test)]
use crate::MdtResult;
use crate::OrderedFloat;
use crate::Position;
use crate::Transformer;
use crate::TransformerType;
#[cfg(test)]
use crate::markdown_scanner::HtmlNode;
#[cfg(test)]
use crate::tokens::Token;
#[cfg(test)]
use crate::tokens::TokenGroup;

/// A directly parsed mdt tag from an HTML comment, produced without
/// intermediate token-vector or closure-tree allocations.
pub(crate) enum ParsedTag {
	Provider {
		name: String,
		transformers: Vec<Transformer>,
		arguments: Vec<String>,
		position: Position,
	},
	Consumer {
		name: String,
		transformers: Vec<Transformer>,
		arguments: Vec<String>,
		position: Position,
	},
	Inline {
		name: String,
		transformers: Vec<Transformer>,
		arguments: Vec<String>,
		position: Position,
	},
	Close {
		name: String,
		position: Position,
	},
}

/// Outcome of attempting to parse an HTML comment slice directly as an mdt tag.
pub(crate) enum TagParseOutcome {
	/// A valid mdt tag, together with any unknown transformer names encountered
	/// (populated only when `collect_unknown` is true).
	Recognized {
		tag: ParsedTag,
		unknown_transformers: Vec<String>,
	},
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
pub(crate) fn unescape_double_quoted(inner: &str) -> String {
	if memchr::memchr(b'\\', inner.as_bytes()).is_none() {
		return inner.to_string();
	}

	let mut out = String::with_capacity(inner.len());
	let mut chars = inner.chars();

	while let Some(c) = chars.next() {
		if c != '\\' {
			out.push(c);
			continue;
		}

		let Some(esc) = chars.next() else {
			return inner.to_string();
		};

		let decoded = match esc {
			'a' => '\u{07}',
			'b' => '\u{08}',
			'v' => '\u{0B}',
			'f' => '\u{0C}',
			'n' => '\n',
			'r' => '\r',
			't' => '\t',
			'e' | 'E' => '\u{1B}',
			'\\' => '\\',
			'\'' => '\'',
			'"' => '"',
			'$' => '$',
			'`' => '`',
			' ' => ' ',
			'u' => {
				if chars.next() != Some('{') {
					return inner.to_string();
				}
				let mut hex = String::with_capacity(6);
				let mut closed = false;
				for hc in chars.by_ref() {
					if hc == '}' {
						closed = true;
						break;
					}
					hex.push(hc);
				}
				if !closed {
					return inner.to_string();
				}
				let Ok(code) = u32::from_str_radix(&hex, 16) else {
					return inner.to_string();
				};
				let Some(ch) = char::from_u32(code) else {
					return inner.to_string();
				};
				ch
			}
			_ => return inner.to_string(),
		};

		out.push(decoded);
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
pub(crate) fn scan_block_name(s: &str, pos: usize) -> Option<(&str, usize)> {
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
/// Returns `Some((decoded_value, delimiter, next_pos))`.
fn scan_quoted_string(s: &str, pos: usize) -> Option<(String, u8, usize)> {
	let bytes = s.as_bytes();
	let delim = *bytes.get(pos)?;
	if delim != b'"' && delim != b'\'' {
		return None;
	}
	let mut i = pos + 1;
	while i < bytes.len() {
		let b = bytes[i];
		if b == delim {
			let inner = &s[pos + 1..i];
			let value = if delim == b'"' {
				unescape_double_quoted(inner)
			} else {
				inner.to_string()
			};
			return Some((value, delim, i + 1));
		}
		if b == b'\\' {
			i += 1;
			if i >= bytes.len() || bytes[i] == b'\n' {
				return None;
			}
			// Advance past the full UTF-8 char after `\`.
			let ch_len = s[i..].chars().next()?.len_utf8();
			i += ch_len;
			continue;
		}
		i += 1;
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
pub(crate) fn parse_tag_comment(
	comment: &str,
	position: Position,
	collect_unknown: bool,
) -> TagParseOutcome {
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
		return TagParseOutcome::Recognized {
			tag: ParsedTag::Close {
				name: name_slice.to_string(),
				position,
			},
			unknown_transformers: Vec::new(),
		};
	}

	// Optional positional string arguments (`:"arg1":"arg2"`).
	let mut arguments = Vec::new();
	while i < bytes.len() && bytes[i] == b':' {
		i += 1;
		while i < bytes.len() && is_hws(bytes[i]) {
			i += 1;
		}
		let Some((val, _, next_i)) = scan_quoted_string(comment, i) else {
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
	let mut unknown_transformers = Vec::new();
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
				let Some((val, _, next_i)) = scan_quoted_string(comment, i) else {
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
		} else if collect_unknown {
			unknown_transformers.push(t_name.to_string());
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

	let name = name_slice.to_string();
	let tag = match sigil {
		b'@' => {
			ParsedTag::Provider {
				name,
				transformers,
				arguments,
				position,
			}
		}
		b'=' => {
			ParsedTag::Consumer {
				name,
				transformers,
				arguments,
				position,
			}
		}
		b'~' => {
			ParsedTag::Inline {
				name,
				transformers,
				arguments,
				position,
			}
		}
		_ => return TagParseOutcome::InvalidTagLike,
	};

	TagParseOutcome::Recognized {
		tag,
		unknown_transformers,
	}
}

/// Tokenize HTML comment nodes into [`TokenGroup`]s using a hand-written byte
/// scanner (no `logos` or `snailquote`).
#[cfg(test)]
#[allow(clippy::unnecessary_wraps)]
pub fn tokenize(nodes: Vec<HtmlNode>) -> MdtResult<Vec<TokenGroup>> {
	let mut groups = Vec::new();

	for node in nodes {
		let Some(position) = node.position else {
			continue;
		};
		tokenize_str(&node.value, position, &mut groups);
	}

	Ok(groups)
}

#[cfg(test)]
fn tokenize_str(source: &str, start_position: Position, groups: &mut Vec<TokenGroup>) {
	let bytes = source.as_bytes();
	let mut i = 0usize;
	let mut cur_point = start_position.start;

	while i < bytes.len() {
		let Some(rel) = memstr(&bytes[i..], b"<!--") else {
			break;
		};
		let open_idx = i + rel;
		cur_point.advance_str(&source[i..open_idx]);
		let comment_start_point = cur_point;

		let Some(close_rel) = memstr(&bytes[open_idx + 4..], b"-->") else {
			break;
		};
		let close_end = open_idx + 4 + close_rel + 3;
		let comment_slice = &source[open_idx..close_end];

		let mut end_point = comment_start_point;
		end_point.advance_str(comment_slice);

		if let Some(tokens) = tokenize_single_comment(comment_slice) {
			let group = TokenGroup {
				tokens,
				position: Position::from_points(comment_start_point, end_point),
			};
			if group.is_valid() {
				groups.push(group);
			}
		}

		cur_point = end_point;
		i = close_end;
	}
}

/// Tokenize a single `<!-- ... -->` comment into its `Token` sequence.
/// Returns `None` if the comment does not form a valid mdt tag token stream.
#[cfg(test)]
fn tokenize_single_comment(comment: &str) -> Option<Vec<Token>> {
	let bytes = comment.as_bytes();
	if !bytes.starts_with(b"<!--") || !bytes.ends_with(b"-->") || bytes.len() < 7 {
		return None;
	}

	let mut tokens = Vec::with_capacity(12);
	tokens.push(Token::HtmlCommentOpen);
	let mut i = 4usize;

	while i < bytes.len() && is_ws(bytes[i]) {
		if bytes[i] == b'\n' {
			tokens.push(Token::Newline);
		} else {
			tokens.push(Token::Whitespace(bytes[i]));
		}
		i += 1;
	}

	if i + 1 >= bytes.len() || bytes[i] != b'{' {
		return None;
	}

	let sigil_token = match bytes[i + 1] {
		b'=' => Token::ConsumerTag,
		b'@' => Token::ProviderTag,
		b'~' => Token::InlineTag,
		b'/' => Token::CloseTag,
		_ => return None,
	};
	tokens.push(sigil_token);
	i += 2;

	let mut in_filter = false;
	while i < bytes.len() {
		let b = bytes[i];
		if b == b'}' {
			tokens.push(Token::BraceClose);
			i += 1;
			break;
		}
		if b == b'\n' {
			tokens.push(Token::Newline);
			i += 1;
		} else if is_hws(b) {
			tokens.push(Token::Whitespace(b));
			i += 1;
		} else if b == b'|' {
			in_filter = true;
			tokens.push(Token::Pipe);
			i += 1;
		} else if b == b':' {
			tokens.push(Token::ArgumentDelimiter);
			i += 1;
		} else if b == b'"' || b == b'\'' {
			let (val, delim, next_i) = scan_quoted_string(comment, i)?;
			tokens.push(Token::String(val, delim));
			i = next_i;
		} else if in_filter && b.is_ascii_digit() {
			let (num_slice, is_float, next_i) = scan_number(comment, i)?;
			if is_float {
				tokens.push(Token::Float(num_slice.parse::<f64>().ok()?));
			} else {
				tokens.push(Token::Int(num_slice.parse::<i64>().ok()?));
			}
			i = next_i;
		} else if is_ident_start(b) {
			let (ident, next_i) = if in_filter {
				scan_ident(comment, i)?
			} else {
				scan_block_name(comment, i)?
			};
			tokens.push(Token::Ident(ident.to_string()));
			i = next_i;
		} else {
			return None;
		}
	}

	while i < bytes.len() && is_ws(bytes[i]) {
		if bytes[i] == b'\n' {
			tokens.push(Token::Newline);
		} else {
			tokens.push(Token::Whitespace(bytes[i]));
		}
		i += 1;
	}

	if &bytes[i..] != b"-->" {
		return None;
	}
	tokens.push(Token::HtmlCommentClose);
	Some(tokens)
}

/// Find the first occurrence of `needle` in `haystack`.
///
/// Scans for the first byte with `memchr` (SIMD-accelerated) and verifies
/// candidates directly, instead of comparing a byte window at every offset.
pub fn memstr(haystack: &[u8], needle: &[u8]) -> Option<usize> {
	let &first = needle.first()?;
	let mut search_from = 0;

	while search_from + needle.len() <= haystack.len() {
		let offset = search_from + memchr::memchr(first, &haystack[search_from..])?;

		if haystack[offset..].starts_with(needle) {
			return Some(offset);
		}

		search_from = offset + 1;
	}

	None
}
