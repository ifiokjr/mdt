//! Zero-dependency Jinja2-subset template engine operating directly on
//! `&HashMap<String, serde_json::Value>`.
//!
//! Simple templates consisting solely of literal text and `{{ ident(.ident)* }}`
//! interpolations take a zero-AST fast path. Templates using statements
//! (`{% if %}`, `{% for %}`, `{% set %}`, `{% raw %}`), comments (`{# ... #}`),
//! whitespace control (`{{-`/`-%}`), filters, tests, operators, or indexing fall
//! through to a compact recursive-descent parser and tree-walking evaluator.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::mem;
use std::slice;

use crate::MdtError;
use crate::MdtResult;

const MAX_DEPTH: usize = 64;
const MAX_RANGE_LEN: usize = 100_000;
const MAX_REPEAT_BYTES: usize = 10 * 1024 * 1024;

type MapEntries<'a> = Vec<(String, TVal<'a>)>;
type EvalCallArgs<'a> = (Vec<TVal<'a>>, MapEntries<'a>);

// ---------------------------------------------------------------------------
// Fast-path helpers & public entry points
// ---------------------------------------------------------------------------

/// Check whether `content` contains Jinja template delimiters (`{{`, `{%`, or `{#`).
#[inline]
pub(crate) fn has_template_syntax(content: &str) -> bool {
	let bytes = content.as_bytes();
	let mut scan = 0usize;
	while let Some(rel) = memchr::memchr(b'{', &bytes[scan..]) {
		let idx = scan + rel;
		if let Some(&next) = bytes.get(idx + 1) {
			if matches!(next, b'{' | b'%' | b'#') {
				return true;
			}
		}
		scan = idx + 1;
	}
	false
}

/// Check whether `segment` is a valid ASCII Jinja identifier segment
/// (`[A-Za-z_][A-Za-z0-9_]*`).
#[inline]
pub(crate) fn is_simple_ident_segment(segment: &str) -> bool {
	let bytes = segment.as_bytes();
	let Some((&first, rest)) = bytes.split_first() else {
		return false;
	};
	(first.is_ascii_alphabetic() || first == b'_')
		&& rest.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Find the byte index of the closing `}}` starting at `scan`, if present.
#[inline]
pub(crate) fn find_double_close_brace(bytes: &[u8], mut scan: usize) -> Option<usize> {
	while let Some(rel) = memchr::memchr(b'}', &bytes[scan..]) {
		let idx = scan + rel;
		if bytes.get(idx + 1) == Some(&b'}') {
			return Some(idx);
		}
		scan = idx + 1;
	}
	None
}

/// Check whether `ident` is a Jinja keyword or builtin that must go through
/// full template evaluation rather than the simple dotted-path fast path.
#[inline]
fn is_jinja_reserved_root(ident: &str) -> bool {
	matches!(
		ident,
		"true"
			| "True"
			| "false"
			| "False"
			| "none"
			| "None"
			| "not"
			| "and"
			| "or"
			| "in"
			| "is"
			| "loop"
			| "self"
			| "super"
			| "namespace"
			| "range"
			| "dict"
			| "debug"
	)
}

fn parse_simple_dotted_path(raw: &str) -> Option<&str> {
	let trimmed = raw.trim();
	let mut parts = trimmed.split('.');
	let first = parts.next()?;
	if !is_simple_ident_segment(first) || is_jinja_reserved_root(first) {
		return None;
	}
	for part in parts {
		if !is_simple_ident_segment(part) {
			return None;
		}
	}
	Some(trimmed)
}

fn lookup_overlay<'a>(overlay: &[(&'a str, &'a str)], name: &str) -> Option<&'a str> {
	for &(k, v) in overlay.iter().rev() {
		if k == name {
			return Some(v);
		}
	}
	None
}

fn resolve_json_path<'a>(
	data: &'a HashMap<String, serde_json::Value>,
	path: &str,
) -> Option<&'a serde_json::Value> {
	let mut parts = path.split('.');
	let root = parts.next()?;
	let mut current = data.get(root)?;
	for part in parts {
		match current {
			serde_json::Value::Object(map) => current = map.get(part)?,
			_ => return None,
		}
	}
	Some(current)
}

/// Write `f` the way `minijinja` displays floats: integral values keep a
/// trailing `.0`, everything else uses the shortest round-trip `Display`.
///
/// Integral values in `i64` range are written via integer formatting (exact,
/// and avoids linking `core::fmt`'s exact-precision float formatter); larger
/// integral values fall back to shortest `Display` plus `.0`.
#[allow(clippy::float_cmp, clippy::cast_possible_truncation)]
fn write_float(out: &mut String, f: f64) {
	if f.is_finite() && f.fract() == 0.0 {
		// 2^63: every integral `f64` strictly inside this bound fits in `i64`.
		const I64_BOUND: f64 = 9_223_372_036_854_775_808.0;
		if f.abs() < I64_BOUND {
			if f == 0.0 && f.is_sign_negative() {
				out.push('-');
			}
			let _ = write!(out, "{}.0", f as i64);
		} else {
			let _ = write!(out, "{f}.0");
		}
	} else {
		let _ = write!(out, "{f}");
	}
}

fn try_render_simple_template(
	content: &str,
	data: &HashMap<String, serde_json::Value>,
	overlay: &[(&str, &str)],
) -> Option<String> {
	let bytes = content.as_bytes();
	let mut out = String::with_capacity(content.len());
	let mut last_literal = 0usize;
	let mut scan = 0usize;

	while let Some(rel) = memchr::memchr(b'{', &bytes[scan..]) {
		let idx = scan + rel;
		match bytes.get(idx + 1) {
			Some(b'%' | b'#') => return None,
			Some(b'{') => {
				let close_idx = find_double_close_brace(bytes, idx + 2)?;
				let path = parse_simple_dotted_path(&content[idx + 2..close_idx])?;
				out.push_str(&content[last_literal..idx]);

				let mut handled_by_overlay = false;
				if !overlay.is_empty() {
					let root = path.split('.').next().unwrap_or(path);
					if let Some(arg) = lookup_overlay(overlay, root) {
						if root.len() == path.len() {
							out.push_str(arg);
						}
						handled_by_overlay = true;
					}
				}

				if !handled_by_overlay {
					match resolve_json_path(data, path) {
						None | Some(serde_json::Value::Null) => {}
						Some(serde_json::Value::String(s)) => out.push_str(s),
						Some(serde_json::Value::Number(n)) => {
							if let Some(i) = n.as_i64() {
								let _ = write!(out, "{i}");
							} else if let Some(u) = n.as_u64() {
								let _ = write!(out, "{u}");
							} else if let Some(f) = n.as_f64() {
								write_float(&mut out, f);
							}
						}
						Some(serde_json::Value::Bool(b)) => {
							out.push_str(if *b { "true" } else { "false" });
						}
						Some(serde_json::Value::Array(_) | serde_json::Value::Object(_)) => {
							return None;
						}
					}
				}

				last_literal = close_idx + 2;
				scan = close_idx + 2;
			}
			_ => scan = idx + 1,
		}
	}

	out.push_str(&content[last_literal..]);
	Some(out)
}

fn try_collect_simple_template_paths(content: &str) -> Option<Vec<String>> {
	let bytes = content.as_bytes();
	let mut paths = Vec::new();
	let mut scan = 0usize;

	while let Some(rel) = memchr::memchr(b'{', &bytes[scan..]) {
		let idx = scan + rel;
		match bytes.get(idx + 1) {
			Some(b'%' | b'#') => return None,
			Some(b'{') => {
				let close_idx = find_double_close_brace(bytes, idx + 2)?;
				let path = parse_simple_dotted_path(&content[idx + 2..close_idx])?;
				paths.push(path.to_string());
				scan = close_idx + 2;
			}
			_ => scan = idx + 1,
		}
	}

	crate::sort::sort_strings(&mut paths);
	paths.dedup();
	Some(paths)
}

/// Render `content` against `data`.
pub(crate) fn render(
	content: &str,
	data: &HashMap<String, serde_json::Value>,
) -> MdtResult<String> {
	render_with_overlay(content, data, &[])
}

/// Render `content` against `data` with a parameter `overlay` that takes
/// precedence over top-level keys in `data`.
pub(crate) fn render_with_overlay<'a>(
	content: &str,
	data: &'a HashMap<String, serde_json::Value>,
	overlay: &[(&'a str, &'a str)],
) -> MdtResult<String> {
	if !has_template_syntax(content) {
		return Ok(content.to_string());
	}
	if let Some(fast) = try_render_simple_template(content, data, overlay) {
		return Ok(fast);
	}
	render_full(content, data, overlay)
}

#[cold]
#[inline(never)]
fn render_full<'a>(
	content: &'a str,
	data: &'a HashMap<String, serde_json::Value>,
	overlay: &[(&'a str, &'a str)],
) -> MdtResult<String> {
	let chunks = scan_chunks(content)?;
	let ast = TemplateParser::new(&chunks).parse_root()?;
	let mut out = String::with_capacity(content.len());
	let mut eval = Evaluator::new(data, overlay);
	eval.eval_stmts(&ast, &mut out, 0)?;
	Ok(out)
}

/// Statically collect sorted, deduplicated undeclared variable references
/// (preserving dotted attribute chains like `"pkgg.name"`).
pub(crate) fn undeclared_variables(content: &str) -> MdtResult<Vec<String>> {
	if !has_template_syntax(content) {
		return Ok(Vec::new());
	}
	if let Some(paths) = try_collect_simple_template_paths(content) {
		return Ok(paths);
	}
	undeclared_variables_full(content)
}

#[cold]
#[inline(never)]
fn undeclared_variables_full(content: &str) -> MdtResult<Vec<String>> {
	let chunks = scan_chunks(content)?;
	let ast = TemplateParser::new(&chunks).parse_root()?;
	let mut collector = UndeclaredCollector {
		scopes: vec![Vec::new()],
		found: Vec::new(),
	};
	collector.visit_stmts(&ast);
	crate::sort::sort_strings(&mut collector.found);
	collector.found.dedup();
	Ok(collector.found)
}

// ---------------------------------------------------------------------------
// Cold, non-generic error constructors (minimizes `.text` size)
// ---------------------------------------------------------------------------

#[cold]
#[inline(never)]
fn make_err(syntax: bool, line: usize, detail: &str, name: Option<&str>) -> MdtError {
	let mut msg = String::with_capacity(detail.len() + 36);
	if syntax {
		msg.push_str("syntax error: ");
	}
	msg.push_str(detail);
	if let Some(n) = name {
		msg.push_str(" `");
		msg.push_str(n);
		msg.push('`');
	}
	if line > 0 {
		let _ = write!(msg, " (template line {line})");
	}
	MdtError::TemplateRender(msg)
}

#[cold]
#[inline(never)]
fn syntax_err(line: usize, detail: &str) -> MdtError {
	make_err(true, line, detail, None)
}

#[cold]
#[inline(never)]
fn syntax_err_named(line: usize, prefix: &str, name: &str) -> MdtError {
	make_err(true, line, prefix, Some(name))
}

#[cold]
#[inline(never)]
fn render_err(line: usize, detail: &str) -> MdtError {
	make_err(false, line, detail, None)
}

#[cold]
#[inline(never)]
fn render_err_named(line: usize, prefix: &str, name: &str) -> MdtError {
	make_err(false, line, prefix, Some(name))
}

// ---------------------------------------------------------------------------
// Stage 1 Lexer: template chunk scanner (text, {{ }}, {% %}, {# #}, raw)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Chunk<'a> {
	Text(&'a str),
	Expr { body: &'a str, line: usize },
	Stmt { body: &'a str, line: usize },
}

fn count_newlines(s: &str) -> usize {
	memchr::memchr_iter(b'\n', s.as_bytes()).count()
}

fn trim_prev_text(chunks: &mut Vec<Chunk<'_>>, can_trim_prev: &mut bool) {
	if !*can_trim_prev {
		return;
	}
	if let Some(Chunk::Text(text)) = chunks.last_mut() {
		let trimmed = text.trim_end();
		if trimmed.is_empty() {
			chunks.pop();
		} else {
			*text = trimmed;
		}
	}
	*can_trim_prev = false;
}

fn skip_leading_ws(src: &str, pos: &mut usize, line: &mut usize) {
	let rest = &src[*pos..];
	let skipped = rest.len() - rest.trim_start().len();
	if skipped > 0 {
		*line += count_newlines(&rest[..skipped]);
		*pos += skipped;
	}
}

fn find_tag_close(
	src: &str,
	start: usize,
	close_first: u8,
	open_line: usize,
) -> MdtResult<(usize, usize, bool)> {
	let bytes = src.as_bytes();
	let mut i = start;
	let mut quote: Option<u8> = None;
	let mut brace_depth = 0usize;

	while i < bytes.len() {
		let b = bytes[i];
		if close_first != b'#' {
			if let Some(q) = quote {
				if b == b'\\' {
					i = (i + 2).min(bytes.len());
					continue;
				}
				if b == q {
					quote = None;
				}
				i += 1;
				continue;
			}
			if b == b'"' || b == b'\'' {
				quote = Some(b);
				i += 1;
				continue;
			}
			if close_first == b'}' {
				if b == b'{' {
					brace_depth += 1;
					i += 1;
					continue;
				}
				if b == b'}' && brace_depth > 0 {
					brace_depth -= 1;
					i += 1;
					continue;
				}
			}
		}
		if brace_depth == 0 {
			if b == b'-'
				&& bytes.get(i + 1) == Some(&close_first)
				&& bytes.get(i + 2) == Some(&b'}')
			{
				return Ok((i, i + 3, true));
			}
			if b == close_first && bytes.get(i + 1) == Some(&b'}') {
				return Ok((i, i + 2, false));
			}
		}
		i += 1;
	}

	Err(syntax_err_named(
		open_line,
		"unexpected end of template, expected",
		match close_first {
			b'}' => "}}",
			b'%' => "%}",
			_ => "#}",
		},
	))
}

fn find_endraw(src: &str, start: usize, open_line: usize) -> MdtResult<(usize, usize, bool, bool)> {
	let bytes = src.as_bytes();
	let mut scan = start;
	while let Some(rel) = memchr::memchr(b'{', &bytes[scan..]) {
		let idx = scan + rel;
		if bytes.get(idx + 1) == Some(&b'%') {
			let mut cursor = idx + 2;
			let trim_left = bytes.get(cursor) == Some(&b'-');
			if trim_left {
				cursor += 1;
			}
			let rest = src[cursor..].trim_start();
			if let Some(after_kw) = rest.strip_prefix("endraw") {
				let tail = after_kw.trim_start();
				let close_pos = src.len() - tail.len();
				if tail.starts_with("-%}") {
					return Ok((idx, close_pos + 3, trim_left, true));
				}
				if tail.starts_with("%}") {
					return Ok((idx, close_pos + 2, trim_left, false));
				}
			}
		}
		scan = idx + 1;
	}
	Err(syntax_err(
		open_line,
		"unclosed `raw` block, expected `{% endraw %}`",
	))
}

fn scan_chunks(src: &str) -> MdtResult<Vec<Chunk<'_>>> {
	let bytes = src.as_bytes();
	let mut chunks = Vec::new();
	let mut text_start = 0usize;
	let mut scan = 0usize;
	let mut line = 1usize;
	let mut can_trim_prev = false;

	while scan < bytes.len() {
		let Some(rel) = memchr::memchr(b'{', &bytes[scan..]) else {
			break;
		};
		let open_idx = scan + rel;
		let Some(&second) = bytes.get(open_idx + 1) else {
			break;
		};
		let close_first = match second {
			b'{' => b'}',
			b'%' => b'%',
			b'#' => b'#',
			_ => {
				scan = open_idx + 1;
				continue;
			}
		};
		if open_idx > text_start {
			let text = &src[text_start..open_idx];
			line += count_newlines(text);
			chunks.push(Chunk::Text(text));
			can_trim_prev = true;
		}

		let open_line = line;
		let mut body_start = open_idx + 2;
		if bytes.get(body_start) == Some(&b'-') {
			body_start += 1;
			trim_prev_text(&mut chunks, &mut can_trim_prev);
		}
		can_trim_prev = false;

		let (body_end, after_close, trim_right) =
			find_tag_close(src, body_start, close_first, open_line)?;
		let body = &src[body_start..body_end];
		line += count_newlines(&src[open_idx..after_close]);
		let mut pos = after_close;
		if trim_right {
			skip_leading_ws(src, &mut pos, &mut line);
		}

		if second == b'{' {
			chunks.push(Chunk::Expr {
				body,
				line: open_line,
			});
		} else if second == b'%' {
			if body.trim() == "raw" {
				let (raw_end, after_endraw, end_trim_left, end_trim_right) =
					find_endraw(src, pos, open_line)?;
				let mut raw_body = &src[pos..raw_end];
				if end_trim_left {
					raw_body = raw_body.trim_end();
				}
				if !raw_body.is_empty() {
					chunks.push(Chunk::Text(raw_body));
				}
				line += count_newlines(&src[pos..after_endraw]);
				pos = after_endraw;
				if end_trim_right {
					skip_leading_ws(src, &mut pos, &mut line);
				}
			} else {
				chunks.push(Chunk::Stmt {
					body,
					line: open_line,
				});
			}
		}

		text_start = pos;
		scan = pos;
	}

	if text_start < bytes.len() {
		chunks.push(Chunk::Text(&src[text_start..]));
	}
	Ok(chunks)
}

// ---------------------------------------------------------------------------
// Stage 2 Lexer: expression/statement tokenizer
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Punct {
	Dot,
	Comma,
	Colon,
	Pipe,
	Tilde,
	LParen,
	RParen,
	LBracket,
	RBracket,
	LBrace,
	RBrace,
	Assign,
	Plus,
	Minus,
	Star,
	StarStar,
	Slash,
	SlashSlash,
	Percent,
	Eq,
	Ne,
	Lt,
	Le,
	Gt,
	Ge,
	Eof,
}

enum TokKind<'a> {
	Ident(&'a str),
	Str(String),
	Int(i64),
	Float(f64),
	Punct(Punct),
}

struct Tok<'a> {
	kind: TokKind<'a>,
	line: usize,
}

fn lex_string(src: &str, start: usize, quote: u8, line: &mut usize) -> MdtResult<(String, usize)> {
	let bytes = src.as_bytes();
	let open_line = *line;
	let mut i = start + 1;
	let mut out = String::new();

	while i < bytes.len() {
		let b = bytes[i];
		if b == quote {
			return Ok((out, i + 1));
		}
		if b == b'\\' {
			i += 1;
			let Some(&esc) = bytes.get(i) else {
				return Err(syntax_err(open_line, "unterminated string escape"));
			};
			match esc {
				b'n' => out.push('\n'),
				b'r' => out.push('\r'),
				b't' => out.push('\t'),
				b'\\' => out.push('\\'),
				b'"' => out.push('"'),
				b'\'' => out.push('\''),
				b'0' => out.push('\0'),
				b'u' => {
					let ch = src
						.get(i + 1..i + 5)
						.and_then(|hex| u32::from_str_radix(hex, 16).ok())
						.and_then(char::from_u32)
						.ok_or_else(|| syntax_err(*line, "invalid `\\u` escape"))?;
					out.push(ch);
					i += 4;
				}
				other => {
					out.push('\\');
					out.push(char::from(other));
				}
			}
			i += 1;
			continue;
		}
		if b == b'\n' {
			*line += 1;
		}
		let ch = src[i..].chars().next().unwrap_or('\0');
		out.push(ch);
		i += ch.len_utf8();
	}

	Err(syntax_err(open_line, "unterminated string literal"))
}

fn skip_num_digits(bytes: &[u8], i: &mut usize) {
	while *i < bytes.len() && (bytes[*i].is_ascii_digit() || bytes[*i] == b'_') {
		*i += 1;
	}
}

fn lex_number(src: &str, start: usize, line: usize) -> MdtResult<(TokKind<'_>, usize)> {
	let bytes = src.as_bytes();
	let mut i = start;
	let mut is_float = false;

	skip_num_digits(bytes, &mut i);
	if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
		is_float = true;
		i += 1;
		skip_num_digits(bytes, &mut i);
	}
	if matches!(bytes.get(i), Some(b'e' | b'E')) {
		let mut exp_i = i + 1;
		if matches!(bytes.get(exp_i), Some(b'+' | b'-')) {
			exp_i += 1;
		}
		if bytes.get(exp_i).is_some_and(u8::is_ascii_digit) {
			is_float = true;
			i = exp_i;
			skip_num_digits(bytes, &mut i);
		}
	}

	let raw = &src[start..i];
	let mut buf = String::new();
	let cleaned = if memchr::memchr(b'_', raw.as_bytes()).is_some() {
		for &b in raw.as_bytes() {
			if b != b'_' {
				buf.push(char::from(b));
			}
		}
		buf.as_str()
	} else {
		raw
	};
	if !is_float {
		if let Ok(val) = cleaned.parse::<i64>() {
			return Ok((TokKind::Int(val), i));
		}
	}
	let val = cleaned
		.parse::<f64>()
		.map_err(|_| syntax_err_named(line, "invalid number literal", raw))?;
	Ok((TokKind::Float(val), i))
}

fn lex_expr(src: &str, start_line: usize) -> MdtResult<Vec<Tok<'_>>> {
	let bytes = src.as_bytes();
	let mut tokens = Vec::new();
	let mut i = 0usize;
	let mut line = start_line;

	while i < bytes.len() {
		let b = bytes[i];
		if b.is_ascii_whitespace() {
			if b == b'\n' {
				line += 1;
			}
			i += 1;
			continue;
		}
		if b == b'"' || b == b'\'' {
			let tok_line = line;
			let (s, next) = lex_string(src, i, b, &mut line)?;
			tokens.push(Tok {
				kind: TokKind::Str(s),
				line: tok_line,
			});
			i = next;
			continue;
		}
		if b.is_ascii_digit() {
			let (kind, next) = lex_number(src, i, line)?;
			tokens.push(Tok { kind, line });
			i = next;
			continue;
		}
		if b.is_ascii_alphabetic() || b == b'_' {
			let start = i;
			i += 1;
			while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
				i += 1;
			}
			tokens.push(Tok {
				kind: TokKind::Ident(&src[start..i]),
				line,
			});
			continue;
		}
		let next_b = bytes.get(i + 1).copied();
		let (punct, adv) = match (b, next_b) {
			(b'=', Some(b'=')) => (Punct::Eq, 2),
			(b'!', Some(b'=')) => (Punct::Ne, 2),
			(b'<', Some(b'=')) => (Punct::Le, 2),
			(b'>', Some(b'=')) => (Punct::Ge, 2),
			(b'*', Some(b'*')) => (Punct::StarStar, 2),
			(b'/', Some(b'/')) => (Punct::SlashSlash, 2),
			(b'=', _) => (Punct::Assign, 1),
			(b'<', _) => (Punct::Lt, 1),
			(b'>', _) => (Punct::Gt, 1),
			(b'.', _) => (Punct::Dot, 1),
			(b',', _) => (Punct::Comma, 1),
			(b':', _) => (Punct::Colon, 1),
			(b'|', _) => (Punct::Pipe, 1),
			(b'~', _) => (Punct::Tilde, 1),
			(b'(', _) => (Punct::LParen, 1),
			(b')', _) => (Punct::RParen, 1),
			(b'[', _) => (Punct::LBracket, 1),
			(b']', _) => (Punct::RBracket, 1),
			(b'{', _) => (Punct::LBrace, 1),
			(b'}', _) => (Punct::RBrace, 1),
			(b'+', _) => (Punct::Plus, 1),
			(b'-', _) => (Punct::Minus, 1),
			(b'*', _) => (Punct::Star, 1),
			(b'/', _) => (Punct::Slash, 1),
			(b'%', _) => (Punct::Percent, 1),
			_ => {
				let ch = src[i..].chars().next().unwrap_or('?');
				if ch.is_whitespace() {
					i += ch.len_utf8();
					continue;
				}
				let mut buf = [0u8; 4];
				return Err(syntax_err_named(
					line,
					"unexpected character",
					ch.encode_utf8(&mut buf),
				));
			}
		};
		tokens.push(Tok {
			kind: TokKind::Punct(punct),
			line,
		});
		i += adv;
	}

	tokens.push(Tok {
		kind: TokKind::Punct(Punct::Eof),
		line,
	});
	Ok(tokens)
}

// ---------------------------------------------------------------------------
// AST (only 2 boxed node types to minimize Drop/Box monomorphizations)
// ---------------------------------------------------------------------------

enum Stmt<'a> {
	Text(&'a str),
	Expr(Expr<'a>),
	Block(Box<BlockStmt<'a>>),
}

enum SetValue<'a> {
	Expr(Expr<'a>),
	Block(Vec<Stmt<'a>>),
}

enum BlockStmt<'a> {
	If {
		branches: Vec<(Expr<'a>, Vec<Stmt<'a>>)>,
		else_body: Vec<Stmt<'a>>,
	},
	For {
		targets: Vec<&'a str>,
		iter: Expr<'a>,
		filter: Option<Expr<'a>>,
		body: Vec<Stmt<'a>>,
		else_body: Vec<Stmt<'a>>,
		line: usize,
	},
	Set {
		targets: Vec<&'a str>,
		value: SetValue<'a>,
		line: usize,
	},
}

#[derive(Clone, Copy)]
enum UnaryOp {
	Neg,
	Pos,
	Not,
}

#[derive(Clone, Copy)]
enum BinOp {
	Or,
	And,
	Eq,
	Ne,
	Lt,
	Le,
	Gt,
	Ge,
	In,
	NotIn,
	Concat,
	Add,
	Sub,
	Mul,
	Div,
	FloorDiv,
	Mod,
	Pow,
	Index,
}

#[derive(Default)]
struct CallArgs<'a> {
	pos: Vec<Expr<'a>>,
	kw_names: Vec<&'a str>,
	kw_vals: Vec<Expr<'a>>,
}

#[derive(Clone, Copy)]
enum InvokeKind {
	Call,
	Method,
	Filter,
	Test { negated: bool },
}

enum CompoundExpr<'a> {
	Unary {
		op: UnaryOp,
		expr: Expr<'a>,
		line: usize,
	},
	Binary {
		op: BinOp,
		left: Expr<'a>,
		right: Expr<'a>,
		line: usize,
	},
	Ternary {
		cond: Expr<'a>,
		then_expr: Expr<'a>,
		else_expr: Option<Expr<'a>>,
	},
	Attr {
		target: Expr<'a>,
		attr: &'a str,
	},
	Slice {
		target: Expr<'a>,
		start: Option<Expr<'a>>,
		stop: Option<Expr<'a>>,
		step: Option<Expr<'a>>,
		line: usize,
	},
	Invoke {
		kind: InvokeKind,
		target: Option<Expr<'a>>,
		name: &'a str,
		args: CallArgs<'a>,
		line: usize,
	},
}

enum Expr<'a> {
	Null,
	Bool(bool),
	Int(i64),
	Float(f64),
	Str(String),
	Var(&'a str),
	List(Vec<Expr<'a>>),
	/// Flattened `[k0, v0, k1, v1, ...]` pairs reusing `Vec<Expr>`.
	Dict(Vec<Expr<'a>>),
	Node(Box<CompoundExpr<'a>>),
}

#[inline(never)]
fn node(inner: CompoundExpr<'_>) -> Expr<'_> {
	Expr::Node(Box::new(inner))
}

#[inline(never)]
fn block_stmt(inner: BlockStmt<'_>) -> Stmt<'_> {
	Stmt::Block(Box::new(inner))
}

// ---------------------------------------------------------------------------
// Expression parser (precedence climbing)
// ---------------------------------------------------------------------------

struct ExprParser<'a> {
	tokens: Vec<Tok<'a>>,
	pos: usize,
}

impl<'a> ExprParser<'a> {
	fn new(tokens: Vec<Tok<'a>>) -> Self {
		Self { tokens, pos: 0 }
	}

	fn peek(&self) -> &Tok<'a> {
		&self.tokens[self.pos]
	}

	fn peek_at(&self, offset: usize) -> Option<&Tok<'a>> {
		self.tokens.get(self.pos + offset)
	}

	fn bump_line(&mut self) -> usize {
		let line = self.tokens[self.pos].line;
		if self.pos + 1 < self.tokens.len() {
			self.pos += 1;
		}
		line
	}

	fn take_tok(&mut self) -> Tok<'a> {
		let idx = self.pos;
		if self.pos + 1 < self.tokens.len() {
			self.pos += 1;
		}
		let line = self.tokens[idx].line;
		mem::replace(
			&mut self.tokens[idx],
			Tok {
				kind: TokKind::Punct(Punct::Eof),
				line,
			},
		)
	}

	fn is_punct(&self, p: Punct) -> bool {
		matches!(self.peek().kind, TokKind::Punct(k) if k == p)
	}

	fn eat_punct(&mut self, p: Punct) -> bool {
		if self.is_punct(p) {
			self.bump_line();
			true
		} else {
			false
		}
	}

	fn expect_punct(&mut self, p: Punct, msg: &str) -> MdtResult<()> {
		if self.eat_punct(p) {
			Ok(())
		} else {
			Err(syntax_err(self.peek().line, msg))
		}
	}

	fn is_kw(&self, kw: &str) -> bool {
		matches!(&self.peek().kind, TokKind::Ident(s) if *s == kw)
	}

	fn eat_kw(&mut self, kw: &str) -> bool {
		if self.is_kw(kw) {
			self.bump_line();
			true
		} else {
			false
		}
	}

	fn expect_ident(&mut self, msg: &str) -> MdtResult<(&'a str, usize)> {
		let tok = self.take_tok();
		if let TokKind::Ident(s) = tok.kind {
			Ok((s, tok.line))
		} else {
			Err(syntax_err(tok.line, msg))
		}
	}

	fn expect_eof(&self) -> MdtResult<()> {
		if self.is_punct(Punct::Eof) {
			Ok(())
		} else {
			Err(syntax_err(
				self.peek().line,
				"unexpected trailing token in expression",
			))
		}
	}

	fn parse_full_expr(&mut self) -> MdtResult<Expr<'a>> {
		let expr = self.parse_expr(0)?;
		self.expect_eof()?;
		Ok(expr)
	}

	fn check_depth(&self, depth: usize) -> MdtResult<()> {
		if depth > MAX_DEPTH {
			Err(syntax_err(
				self.peek().line,
				"maximum expression nesting depth exceeded",
			))
		} else {
			Ok(())
		}
	}

	fn parse_expr(&mut self, depth: usize) -> MdtResult<Expr<'a>> {
		self.check_depth(depth)?;
		let expr = self.parse_binop(1, depth)?;
		if self.eat_kw("if") {
			let cond = self.parse_binop(1, depth + 1)?;
			let else_expr = if self.eat_kw("else") {
				Some(self.parse_expr(depth + 1)?)
			} else {
				None
			};
			Ok(node(CompoundExpr::Ternary {
				cond,
				then_expr: expr,
				else_expr,
			}))
		} else {
			Ok(expr)
		}
	}

	fn peek_binop(&self) -> Option<(u8, BinOp, usize)> {
		match &self.peek().kind {
			TokKind::Ident(s) => {
				match *s {
					"or" => Some((1, BinOp::Or, 1)),
					"and" => Some((2, BinOp::And, 1)),
					"in" => Some((3, BinOp::In, 1)),
					"not"
						if matches!(
							self.peek_at(1).map(|t| &t.kind),
							Some(TokKind::Ident("in"))
						) =>
					{
						Some((3, BinOp::NotIn, 2))
					}
					_ => None,
				}
			}
			TokKind::Punct(p) => {
				match p {
					Punct::Eq => Some((3, BinOp::Eq, 1)),
					Punct::Ne => Some((3, BinOp::Ne, 1)),
					Punct::Lt => Some((3, BinOp::Lt, 1)),
					Punct::Le => Some((3, BinOp::Le, 1)),
					Punct::Gt => Some((3, BinOp::Gt, 1)),
					Punct::Ge => Some((3, BinOp::Ge, 1)),
					Punct::Tilde => Some((4, BinOp::Concat, 1)),
					Punct::Plus => Some((5, BinOp::Add, 1)),
					Punct::Minus => Some((5, BinOp::Sub, 1)),
					Punct::Star => Some((6, BinOp::Mul, 1)),
					Punct::Slash => Some((6, BinOp::Div, 1)),
					Punct::SlashSlash => Some((6, BinOp::FloorDiv, 1)),
					Punct::Percent => Some((6, BinOp::Mod, 1)),
					_ => None,
				}
			}
			_ => None,
		}
	}

	fn parse_binop(&mut self, min_prec: u8, depth: usize) -> MdtResult<Expr<'a>> {
		self.check_depth(depth)?;
		let mut left = if min_prec <= 3 && self.is_kw("not") {
			let line = self.bump_line();
			let expr = self.parse_binop(3, depth + 1)?;
			node(CompoundExpr::Unary {
				op: UnaryOp::Not,
				expr,
				line,
			})
		} else {
			self.parse_filter(depth)?
		};

		loop {
			if min_prec <= 3 && self.eat_kw("is") {
				let negated = self.eat_kw("not");
				let (name, test_line) = self.parse_test_name()?;
				let args = if self.is_punct(Punct::LParen) {
					self.parse_call_args(depth + 1)?
				} else if self.can_start_test_arg() {
					CallArgs {
						pos: vec![self.parse_binop(4, depth + 1)?],
						..CallArgs::default()
					}
				} else {
					CallArgs::default()
				};
				left = node(CompoundExpr::Invoke {
					kind: InvokeKind::Test { negated },
					target: Some(left),
					name,
					args,
					line: test_line,
				});
				continue;
			}

			let Some((prec, op, consume)) = self.peek_binop() else {
				break;
			};
			if prec < min_prec {
				break;
			}
			let line = self.peek().line;
			self.pos = (self.pos + consume).min(self.tokens.len() - 1);
			let right = self.parse_binop(prec + 1, depth)?;
			left = node(CompoundExpr::Binary {
				op,
				left,
				right,
				line,
			});
		}
		Ok(left)
	}

	fn parse_test_name(&mut self) -> MdtResult<(&'a str, usize)> {
		let tok = self.take_tok();
		let name = match tok.kind {
			TokKind::Ident(s) => s,
			TokKind::Punct(Punct::Eq) => "==",
			TokKind::Punct(Punct::Ne) => "!=",
			TokKind::Punct(Punct::Lt) => "<",
			TokKind::Punct(Punct::Le) => "<=",
			TokKind::Punct(Punct::Gt) => ">",
			TokKind::Punct(Punct::Ge) => ">=",
			_ => return Err(syntax_err(tok.line, "expected test name after `is`")),
		};
		Ok((name, tok.line))
	}

	fn can_start_test_arg(&self) -> bool {
		match &self.peek().kind {
			TokKind::Str(_) | TokKind::Int(_) | TokKind::Float(_) => true,
			TokKind::Punct(p) => {
				matches!(
					p,
					Punct::LParen | Punct::LBracket | Punct::LBrace | Punct::Minus | Punct::Plus
				)
			}
			TokKind::Ident(s) => {
				!matches!(
					*s,
					"and" | "or" | "if" | "else" | "elif" | "in" | "not" | "is"
				)
			}
		}
	}

	fn parse_filter(&mut self, depth: usize) -> MdtResult<Expr<'a>> {
		let mut expr = self.parse_unary(depth)?;
		while self.is_punct(Punct::Pipe) {
			let pipe_line = self.bump_line();
			let (name, _) = self.expect_ident("expected filter name after `|`")?;
			let args = if self.is_punct(Punct::LParen) {
				self.parse_call_args(depth + 1)?
			} else {
				CallArgs::default()
			};
			expr = node(CompoundExpr::Invoke {
				kind: InvokeKind::Filter,
				target: Some(expr),
				name,
				args,
				line: pipe_line,
			});
		}
		Ok(expr)
	}

	fn parse_unary(&mut self, depth: usize) -> MdtResult<Expr<'a>> {
		self.check_depth(depth)?;
		let op = match self.peek().kind {
			TokKind::Punct(Punct::Minus) => UnaryOp::Neg,
			TokKind::Punct(Punct::Plus) => UnaryOp::Pos,
			_ => return self.parse_pow(depth),
		};
		let line = self.bump_line();
		let expr = self.parse_unary(depth + 1)?;
		Ok(node(CompoundExpr::Unary { op, expr, line }))
	}

	fn parse_pow(&mut self, depth: usize) -> MdtResult<Expr<'a>> {
		let left = self.parse_postfix(depth)?;
		if self.is_punct(Punct::StarStar) {
			let line = self.bump_line();
			let right = self.parse_unary(depth + 1)?;
			Ok(node(CompoundExpr::Binary {
				op: BinOp::Pow,
				left,
				right,
				line,
			}))
		} else {
			Ok(left)
		}
	}

	#[allow(clippy::similar_names)]
	fn parse_postfix(&mut self, depth: usize) -> MdtResult<Expr<'a>> {
		let mut expr = self.parse_primary(depth)?;
		loop {
			if self.is_punct(Punct::Dot) {
				let dot_line = self.bump_line();
				match self.take_tok().kind {
					TokKind::Ident(attr) => {
						if self.is_punct(Punct::LParen) {
							let args = self.parse_call_args(depth + 1)?;
							expr = node(CompoundExpr::Invoke {
								kind: InvokeKind::Method,
								target: Some(expr),
								name: attr,
								args,
								line: dot_line,
							});
						} else {
							expr = node(CompoundExpr::Attr { target: expr, attr });
						}
					}
					TokKind::Int(i) if i >= 0 => {
						expr = node(CompoundExpr::Binary {
							op: BinOp::Index,
							left: expr,
							right: Expr::Int(i),
							line: dot_line,
						});
					}
					_ => return Err(syntax_err(dot_line, "expected attribute name after `.`")),
				}
			} else if self.is_punct(Punct::LBracket) {
				let line = self.bump_line();
				expr = self.parse_subscript_or_slice(expr, line, depth + 1)?;
			} else {
				break;
			}
		}
		Ok(expr)
	}

	fn parse_opt_expr(
		&mut self,
		depth: usize,
		stop1: Punct,
		stop2: Punct,
	) -> MdtResult<Option<Expr<'a>>> {
		if self.is_punct(stop1) || self.is_punct(stop2) {
			Ok(None)
		} else {
			Ok(Some(self.parse_expr(depth)?))
		}
	}

	#[allow(clippy::similar_names)]
	fn parse_subscript_or_slice(
		&mut self,
		target: Expr<'a>,
		line: usize,
		depth: usize,
	) -> MdtResult<Expr<'a>> {
		let start = self.parse_opt_expr(depth, Punct::Colon, Punct::RBracket)?;
		if self.eat_punct(Punct::Colon) {
			let stop = self.parse_opt_expr(depth, Punct::Colon, Punct::RBracket)?;
			let step = if self.eat_punct(Punct::Colon) {
				self.parse_opt_expr(depth, Punct::RBracket, Punct::RBracket)?
			} else {
				None
			};
			self.expect_punct(Punct::RBracket, "expected `]` to close slice")?;
			Ok(node(CompoundExpr::Slice {
				target,
				start,
				stop,
				step,
				line,
			}))
		} else {
			self.expect_punct(Punct::RBracket, "expected `]` to close subscript")?;
			let Some(index) = start else {
				return Err(syntax_err(line, "empty subscript `[]`"));
			};
			Ok(node(CompoundExpr::Binary {
				op: BinOp::Index,
				left: target,
				right: index,
				line,
			}))
		}
	}

	fn parse_call_args(&mut self, depth: usize) -> MdtResult<CallArgs<'a>> {
		let open_line = self.bump_line();
		let mut args = CallArgs::default();
		while !self.is_punct(Punct::RParen) {
			if self.is_punct(Punct::Eof) {
				return Err(syntax_err(open_line, "unclosed `(` in call arguments"));
			}
			let kw_key = match (&self.peek().kind, self.peek_at(1).map(|t| &t.kind)) {
				(TokKind::Ident(k), Some(TokKind::Punct(Punct::Assign))) => Some(*k),
				_ => None,
			};
			if let Some(key) = kw_key {
				self.bump_line();
				self.bump_line();
				args.kw_names.push(key);
				args.kw_vals.push(self.parse_expr(depth)?);
			} else {
				if !args.kw_names.is_empty() {
					return Err(syntax_err(
						self.peek().line,
						"positional argument cannot follow keyword argument",
					));
				}
				args.pos.push(self.parse_expr(depth)?);
			}
			if !self.eat_punct(Punct::Comma) {
				break;
			}
		}
		self.expect_punct(Punct::RParen, "expected `)` after arguments")?;
		Ok(args)
	}

	fn parse_seq(
		&mut self,
		mut items: Vec<Expr<'a>>,
		close: Punct,
		open_line: usize,
		depth: usize,
		err: &str,
	) -> MdtResult<Vec<Expr<'a>>> {
		while !self.is_punct(close) {
			if self.is_punct(Punct::Eof) {
				return Err(syntax_err(open_line, err));
			}
			items.push(self.parse_expr(depth)?);
			if !self.eat_punct(Punct::Comma) {
				break;
			}
		}
		self.expect_punct(close, err)?;
		Ok(items)
	}

	fn parse_primary(&mut self, depth: usize) -> MdtResult<Expr<'a>> {
		let tok = self.take_tok();
		match tok.kind {
			TokKind::Str(s) => Ok(Expr::Str(s)),
			TokKind::Int(i) => Ok(Expr::Int(i)),
			TokKind::Float(f) => Ok(Expr::Float(f)),
			TokKind::Ident(s) => {
				match s {
					"true" | "True" => Ok(Expr::Bool(true)),
					"false" | "False" => Ok(Expr::Bool(false)),
					"none" | "None" => Ok(Expr::Null),
					_ if self.is_punct(Punct::LParen) => {
						let args = self.parse_call_args(depth + 1)?;
						Ok(node(CompoundExpr::Invoke {
							kind: InvokeKind::Call,
							target: None,
							name: s,
							args,
							line: tok.line,
						}))
					}
					_ => Ok(Expr::Var(s)),
				}
			}
			TokKind::Punct(Punct::LParen) => {
				if self.eat_punct(Punct::RParen) {
					return Ok(Expr::List(Vec::new()));
				}
				let first = self.parse_expr(depth + 1)?;
				if self.eat_punct(Punct::Comma) {
					Ok(Expr::List(self.parse_seq(
						vec![first],
						Punct::RParen,
						tok.line,
						depth + 1,
						"expected `)` to close tuple",
					)?))
				} else {
					self.expect_punct(Punct::RParen, "expected `)`")?;
					Ok(first)
				}
			}
			TokKind::Punct(Punct::LBracket) => {
				Ok(Expr::List(self.parse_seq(
					Vec::new(),
					Punct::RBracket,
					tok.line,
					depth + 1,
					"expected `]` to close list",
				)?))
			}
			TokKind::Punct(Punct::LBrace) => {
				let mut entries = Vec::new();
				while !self.is_punct(Punct::RBrace) {
					if self.is_punct(Punct::Eof) {
						return Err(syntax_err(tok.line, "unclosed `{` in dict literal"));
					}
					entries.push(self.parse_expr(depth + 1)?);
					self.expect_punct(Punct::Colon, "expected `:` in dict literal")?;
					entries.push(self.parse_expr(depth + 1)?);
					if !self.eat_punct(Punct::Comma) {
						break;
					}
				}
				self.expect_punct(Punct::RBrace, "expected `}` to close dict")?;
				Ok(Expr::Dict(entries))
			}
			TokKind::Punct(Punct::Eof) => Err(syntax_err(tok.line, "unexpected end of expression")),
			TokKind::Punct(_) => Err(syntax_err(tok.line, "unexpected token in expression")),
		}
	}
}

// ---------------------------------------------------------------------------
// Statement / template block parser
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum StopTag {
	Eof,
	Elif,
	Else,
	EndIf,
	EndFor,
	EndSet,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockMode {
	Root,
	If,
	IfElse,
	For,
	ForElse,
	Set,
}

struct TemplateParser<'c, 'a> {
	chunks: &'c [Chunk<'a>],
	pos: usize,
}

impl<'c, 'a> TemplateParser<'c, 'a> {
	fn new(chunks: &'c [Chunk<'a>]) -> Self {
		Self { chunks, pos: 0 }
	}

	fn parse_root(&mut self) -> MdtResult<Vec<Stmt<'a>>> {
		let (stmts, ..) = self.parse_block(BlockMode::Root, 0)?;
		Ok(stmts)
	}

	fn parse_end_block(
		&mut self,
		mode: BlockMode,
		expected: StopTag,
		depth: usize,
		open_line: usize,
		err: &str,
	) -> MdtResult<Vec<Stmt<'a>>> {
		let (body, stop, _) = self.parse_block(mode, depth)?;
		if stop != expected {
			return Err(syntax_err(open_line, err));
		}
		Ok(body)
	}

	fn parse_block(
		&mut self,
		mode: BlockMode,
		depth: usize,
	) -> MdtResult<(Vec<Stmt<'a>>, StopTag, Option<Expr<'a>>)> {
		if depth > MAX_DEPTH {
			return Err(syntax_err(1, "maximum block nesting depth exceeded"));
		}
		let mut stmts = Vec::new();

		while self.pos < self.chunks.len() {
			let chunk = self.chunks[self.pos];
			self.pos += 1;
			match chunk {
				Chunk::Text(text) => stmts.push(Stmt::Text(text)),
				Chunk::Expr { body, line } => {
					let mut ep = ExprParser::new(lex_expr(body, line)?);
					stmts.push(Stmt::Expr(ep.parse_full_expr()?));
				}
				Chunk::Stmt { body, line } => {
					let mut ep = ExprParser::new(lex_expr(body, line)?);
					let (tag, _) = ep.expect_ident("expected statement tag name")?;
					match tag {
						"if" => {
							let cond = ep.parse_full_expr()?;
							stmts.push(block_stmt(self.parse_if(cond, line, depth + 1)?));
						}
						"elif" => {
							if mode != BlockMode::If {
								return Err(syntax_err_named(line, "unexpected tag", tag));
							}
							let cond = ep.parse_full_expr()?;
							return Ok((stmts, StopTag::Elif, Some(cond)));
						}
						"else" | "endif" | "endfor" | "endset" => {
							let (allowed, stop) = match tag {
								"else" => {
									(
										matches!(mode, BlockMode::If | BlockMode::For),
										StopTag::Else,
									)
								}
								"endif" => {
									(
										matches!(mode, BlockMode::If | BlockMode::IfElse),
										StopTag::EndIf,
									)
								}
								"endfor" => {
									(
										matches!(mode, BlockMode::For | BlockMode::ForElse),
										StopTag::EndFor,
									)
								}
								_ => (mode == BlockMode::Set, StopTag::EndSet),
							};
							if !allowed {
								return Err(syntax_err_named(line, "unexpected tag", tag));
							}
							ep.expect_eof()?;
							return Ok((stmts, stop, None));
						}
						"for" => {
							stmts.push(block_stmt(self.parse_for(&mut ep, line, depth + 1)?));
						}
						"set" => {
							stmts.push(block_stmt(self.parse_set(&mut ep, line, depth + 1)?));
						}
						other => return Err(syntax_err_named(line, "unknown tag", other)),
					}
				}
			}
		}

		Ok((stmts, StopTag::Eof, None))
	}

	fn parse_if(
		&mut self,
		mut cond: Expr<'a>,
		if_line: usize,
		depth: usize,
	) -> MdtResult<BlockStmt<'a>> {
		const ERR: &str = "unclosed `if` block, expected `{% endif %}`";
		let mut branches = Vec::new();
		let mut else_body = Vec::new();
		loop {
			let (body, stop, next_cond) = self.parse_block(BlockMode::If, depth)?;
			branches.push((cond, body));
			match stop {
				StopTag::Elif => {
					let Some(next) = next_cond else {
						return Err(syntax_err(if_line, ERR));
					};
					cond = next;
				}
				StopTag::Else => {
					else_body = self.parse_end_block(
						BlockMode::IfElse,
						StopTag::EndIf,
						depth,
						if_line,
						ERR,
					)?;
					break;
				}
				StopTag::EndIf => break,
				_ => return Err(syntax_err(if_line, ERR)),
			}
		}
		Ok(BlockStmt::If {
			branches,
			else_body,
		})
	}

	fn parse_targets(ep: &mut ExprParser<'a>) -> MdtResult<Vec<&'a str>> {
		let paren = ep.eat_punct(Punct::LParen);
		let mut targets = Vec::new();
		loop {
			let (name, _) = ep.expect_ident("expected variable name")?;
			targets.push(name);
			if ep.eat_punct(Punct::Comma) {
				if paren && ep.is_punct(Punct::RParen) {
					break;
				}
			} else {
				break;
			}
		}
		if paren {
			ep.expect_punct(Punct::RParen, "expected `)` after targets")?;
		}
		Ok(targets)
	}

	fn parse_for(
		&mut self,
		ep: &mut ExprParser<'a>,
		for_line: usize,
		depth: usize,
	) -> MdtResult<BlockStmt<'a>> {
		const ERR: &str = "unclosed `for` block, expected `{% endfor %}`";
		let targets = Self::parse_targets(ep)?;
		if !ep.eat_kw("in") {
			return Err(syntax_err(ep.peek().line, "expected `in` in `for` loop"));
		}
		// Parse iterable without top-level ternary so `if cond` acts as loop filter.
		let iter = ep.parse_binop(1, 0)?;
		let filter = if ep.eat_kw("if") {
			Some(ep.parse_expr(0)?)
		} else {
			None
		};
		ep.expect_eof()?;

		let (body, stop, _) = self.parse_block(BlockMode::For, depth)?;
		let else_body = match stop {
			StopTag::EndFor => Vec::new(),
			StopTag::Else => {
				self.parse_end_block(BlockMode::ForElse, StopTag::EndFor, depth, for_line, ERR)?
			}
			_ => return Err(syntax_err(for_line, ERR)),
		};
		Ok(BlockStmt::For {
			targets,
			iter,
			filter,
			body,
			else_body,
			line: for_line,
		})
	}

	fn parse_set(
		&mut self,
		ep: &mut ExprParser<'a>,
		set_line: usize,
		depth: usize,
	) -> MdtResult<BlockStmt<'a>> {
		let targets = Self::parse_targets(ep)?;
		let value = if ep.eat_punct(Punct::Assign) {
			SetValue::Expr(ep.parse_full_expr()?)
		} else if targets.len() == 1 && ep.is_punct(Punct::Eof) {
			SetValue::Block(self.parse_end_block(
				BlockMode::Set,
				StopTag::EndSet,
				depth,
				set_line,
				"unclosed `set` block, expected `{% endset %}`",
			)?)
		} else {
			return Err(syntax_err(
				ep.peek().line,
				"expected `=` or end of tag in `set` statement",
			));
		};
		Ok(BlockStmt::Set {
			targets,
			value,
			line: set_line,
		})
	}
}

// ---------------------------------------------------------------------------
// Static undeclared-variable collector
// ---------------------------------------------------------------------------

struct UndeclaredCollector<'a> {
	scopes: Vec<Vec<&'a str>>,
	found: Vec<String>,
}

impl<'a> UndeclaredCollector<'a> {
	fn is_bound(&self, name: &str) -> bool {
		if is_jinja_reserved_root(name) {
			return true;
		}
		for s in self.scopes.iter().rev() {
			if s.contains(&name) {
				return true;
			}
		}
		false
	}

	fn bind(&mut self, name: &'a str) {
		if let Some(top) = self.scopes.last_mut() {
			if !top.contains(&name) {
				top.push(name);
			}
		}
	}

	fn visit_stmts(&mut self, stmts: &[Stmt<'a>]) {
		for stmt in stmts {
			match stmt {
				Stmt::Text(_) => {}
				Stmt::Expr(expr) => self.visit_expr(expr),
				Stmt::Block(block) => {
					match block.as_ref() {
						BlockStmt::If {
							branches,
							else_body,
						} => {
							for (cond, body) in branches {
								self.visit_expr(cond);
								self.visit_stmts(body);
							}
							self.visit_stmts(else_body);
						}
						BlockStmt::For {
							targets,
							iter,
							filter,
							body,
							else_body,
							..
						} => {
							self.visit_expr(iter);
							let mut frame = vec!["loop"];
							frame.extend_from_slice(targets);
							self.scopes.push(frame);
							self.visit_opt(filter.as_ref());
							self.visit_stmts(body);
							self.scopes.pop();
							self.visit_stmts(else_body);
						}
						BlockStmt::Set { targets, value, .. } => {
							match value {
								SetValue::Expr(expr) => self.visit_expr(expr),
								SetValue::Block(body) => self.visit_stmts(body),
							}
							for &t in targets {
								self.bind(t);
							}
						}
					}
				}
			}
		}
	}

	fn visit_opt(&mut self, expr: Option<&Expr<'a>>) {
		if let Some(e) = expr {
			self.visit_expr(e);
		}
	}

	fn visit_list(&mut self, exprs: &[Expr<'a>]) {
		for e in exprs {
			self.visit_expr(e);
		}
	}

	fn collect_attr_chain(expr: &Expr<'a>, out: &mut Vec<&'a str>) -> bool {
		match expr {
			Expr::Var(name) => {
				out.push(*name);
				true
			}
			Expr::Node(node) => {
				match node.as_ref() {
					CompoundExpr::Attr { target, attr }
						if Self::collect_attr_chain(target, out) =>
					{
						out.push(*attr);
						true
					}
					_ => false,
				}
			}
			_ => false,
		}
	}

	fn visit_expr(&mut self, expr: &Expr<'a>) {
		match expr {
			Expr::Null | Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::Str(_) => {}
			Expr::Var(name) => {
				if !self.is_bound(name) {
					self.found.push((*name).to_string());
				}
			}
			Expr::List(items) | Expr::Dict(items) => self.visit_list(items),
			Expr::Node(node) => {
				match node.as_ref() {
					CompoundExpr::Attr { target, .. } => {
						let mut chain = Vec::new();
						if Self::collect_attr_chain(expr, &mut chain) {
							if let Some(&root) = chain.first() {
								if !self.is_bound(root) {
									self.found.push(chain.join("."));
								}
							}
						} else {
							self.visit_expr(target);
						}
					}
					CompoundExpr::Unary { expr: inner, .. } => self.visit_expr(inner),
					CompoundExpr::Binary { left, right, .. } => {
						self.visit_expr(left);
						self.visit_expr(right);
					}
					CompoundExpr::Ternary {
						cond,
						then_expr,
						else_expr,
					} => {
						self.visit_expr(cond);
						self.visit_expr(then_expr);
						self.visit_opt(else_expr.as_ref());
					}
					CompoundExpr::Slice {
						target,
						start,
						stop,
						step,
						..
					} => {
						self.visit_expr(target);
						self.visit_opt(start.as_ref());
						self.visit_opt(stop.as_ref());
						self.visit_opt(step.as_ref());
					}
					CompoundExpr::Invoke {
						kind,
						target,
						name,
						args,
						..
					} => {
						if matches!(kind, InvokeKind::Call) && !self.is_bound(name) {
							self.found.push((*name).to_string());
						}
						self.visit_opt(target.as_ref());
						self.visit_list(&args.pos);
						self.visit_list(&args.kw_vals);
					}
				}
			}
		}
	}
}

// ---------------------------------------------------------------------------
// Runtime value (`TVal`) — borrows `&serde_json::Value` lazily with zero cloning
// ---------------------------------------------------------------------------

fn map_get<'k, 'a>(entries: &'k [(String, TVal<'a>)], key: &str) -> Option<&'k TVal<'a>> {
	for (k, v) in entries {
		if k == key {
			return Some(v);
		}
	}
	None
}

fn map_set<'a>(entries: &mut MapEntries<'a>, key: String, val: TVal<'a>) {
	for (k, slot) in entries.iter_mut() {
		if *k == key {
			*slot = val;
			return;
		}
	}
	entries.push((key, val));
	let mut i = entries.len() - 1;
	while i > 0 && entries[i - 1].0 > entries[i].0 {
		entries.swap(i - 1, i);
		i -= 1;
	}
}

enum MapIter<'b, 'a> {
	Owned(slice::Iter<'b, (String, TVal<'a>)>),
	Json(serde_json::map::Iter<'a>),
}

impl<'b, 'a: 'b> MapIter<'b, 'a> {
	fn next_entry(&mut self) -> Option<(&'b str, TVal<'a>)> {
		match self {
			Self::Owned(it) => it.next().map(|(k, v)| (k.as_str(), v.clone())),
			Self::Json(it) => it.next().map(|(k, v)| (k.as_str(), TVal::from_json(v))),
		}
	}
}

#[derive(Clone, Copy)]
enum FmtMode {
	Display,
	Repr,
	JsonCompact,
	JsonPretty,
}

impl FmtMode {
	fn nested(self) -> Self {
		match self {
			Self::Display | Self::Repr => Self::Repr,
			Self::JsonCompact => Self::JsonCompact,
			Self::JsonPretty => Self::JsonPretty,
		}
	}

	fn is_json(self) -> bool {
		matches!(self, Self::JsonCompact | Self::JsonPretty)
	}
}

#[derive(Clone)]
enum TVal<'a> {
	Undefined,
	Null,
	Bool(bool),
	Int(i64),
	Float(f64),
	Loop(usize),
	JsonArr(&'a [serde_json::Value]),
	JsonObj(&'a serde_json::Map<String, serde_json::Value>),
	Str(Cow<'a, str>, bool),
	List(Vec<TVal<'a>>),
	Map(MapEntries<'a>),
}

impl<'a> TVal<'a> {
	fn str_owned(s: String, safe: bool) -> Self {
		Self::Str(Cow::Owned(s), safe)
	}

	fn str_borrowed(s: &'a str) -> Self {
		Self::Str(Cow::Borrowed(s), false)
	}

	fn from_json(v: &'a serde_json::Value) -> Self {
		match v {
			serde_json::Value::Null => Self::Null,
			serde_json::Value::Bool(b) => Self::Bool(*b),
			serde_json::Value::Number(n) => {
				if let Some(i) = n.as_i64() {
					Self::Int(i)
				} else if let Some(f) = n.as_f64() {
					Self::Float(f)
				} else {
					Self::Null
				}
			}
			serde_json::Value::String(s) => Self::str_borrowed(s.as_str()),
			serde_json::Value::Array(arr) => Self::JsonArr(arr.as_slice()),
			serde_json::Value::Object(map) => Self::JsonObj(map),
		}
	}

	fn is_undefined(&self) -> bool {
		matches!(self, Self::Undefined)
	}

	fn is_null(&self) -> bool {
		matches!(self, Self::Null)
	}

	fn is_safe(&self) -> bool {
		matches!(self, Self::Str(_, true))
	}

	fn is_bool(&self) -> bool {
		matches!(self, Self::Bool(_))
	}

	fn is_strict_number(&self) -> bool {
		matches!(self, Self::Int(_) | Self::Float(_))
	}

	fn is_string(&self) -> bool {
		matches!(self, Self::Str(..))
	}

	fn is_list(&self) -> bool {
		matches!(self, Self::List(_) | Self::JsonArr(_))
	}

	fn is_map(&self) -> bool {
		matches!(self, Self::Map(_) | Self::JsonObj(_))
	}

	fn is_iterable(&self) -> bool {
		matches!(
			self,
			Self::Undefined
				| Self::Null
				| Self::Str(..)
				| Self::List(_)
				| Self::JsonArr(_)
				| Self::Map(_)
				| Self::JsonObj(_)
		)
	}

	fn as_str(&self) -> Option<&str> {
		match self {
			Self::Str(s, _) => Some(s.as_ref()),
			_ => None,
		}
	}

	fn as_i64(&self) -> Option<i64> {
		match self {
			Self::Int(i) => Some(*i),
			_ => None,
		}
	}

	fn as_f64(&self) -> Option<f64> {
		match self {
			Self::Float(f) => Some(*f),
			Self::Int(i) => Some(*i as f64),
			_ => None,
		}
	}

	fn as_bool(&self) -> Option<bool> {
		match self {
			Self::Bool(b) => Some(*b),
			_ => None,
		}
	}

	fn is_truthy(&self) -> bool {
		match self {
			Self::Undefined | Self::Null => false,
			Self::Bool(b) => *b,
			Self::Int(i) => *i != 0,
			#[allow(clippy::float_cmp)]
			Self::Float(f) => *f != 0.0,
			Self::Str(s, _) => !s.is_empty(),
			Self::List(l) => !l.is_empty(),
			Self::JsonArr(l) => !l.is_empty(),
			Self::Map(m) => !m.is_empty(),
			Self::JsonObj(m) => !m.is_empty(),
			Self::Loop(_) => true,
		}
	}

	fn preserve_safety(&self, s: String) -> Self {
		Self::str_owned(s, self.is_safe())
	}

	fn seq_len(&self) -> usize {
		match self {
			Self::List(l) => l.len(),
			Self::JsonArr(l) => l.len(),
			_ => 0,
		}
	}

	fn seq_get(&self, idx: usize) -> Self {
		match self {
			Self::List(l) => l.get(idx).cloned().unwrap_or(Self::Undefined),
			Self::JsonArr(l) => l.get(idx).map_or(Self::Undefined, Self::from_json),
			_ => Self::Undefined,
		}
	}

	fn map_len(&self) -> usize {
		match self {
			Self::Map(m) => m.len(),
			Self::JsonObj(m) => m.len(),
			_ => 0,
		}
	}

	fn iter_map(&self) -> MapIter<'_, 'a> {
		match self {
			Self::Map(m) => MapIter::Owned(m.iter()),
			Self::JsonObj(m) => MapIter::Json((*m).iter()),
			_ => MapIter::Owned(slice::Iter::default()),
		}
	}

	fn get_map_opt(&self, key: &str) -> Option<Self> {
		match self {
			Self::Map(m) => map_get(m, key).cloned(),
			Self::JsonObj(m) => m.get(key).map(Self::from_json),
			_ => None,
		}
	}

	fn get_map_key(&self, key: &str) -> Self {
		self.get_map_opt(key).unwrap_or(Self::Undefined)
	}

	fn get_attr_value(&self, attr: &str) -> Self {
		match self {
			Self::Map(_) | Self::JsonObj(_) => self.get_map_key(attr),
			Self::List(_) | Self::JsonArr(_) => {
				attr.parse::<usize>()
					.ok()
					.filter(|&i| i < self.seq_len())
					.map_or(Self::Undefined, |i| self.seq_get(i))
			}
			_ => Self::Undefined,
		}
	}

	fn write_display(&self, out: &mut String) {
		self.write_fmt(out, FmtMode::Display, 0);
	}

	fn write_fmt(&self, out: &mut String, mode: FmtMode, depth: usize) {
		match self {
			Self::Undefined | Self::Null => {
				let text = match (self, mode) {
					(_, FmtMode::Display) => "",
					(Self::Undefined, FmtMode::Repr) => "undefined",
					(Self::Null, FmtMode::Repr) => "none",
					_ => "null",
				};
				out.push_str(text);
			}
			Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
			Self::Int(i) => {
				let _ = write!(out, "{i}");
			}
			Self::Float(f) => {
				if mode.is_json() && !f.is_finite() {
					out.push_str("null");
				} else {
					write_float(out, *f);
				}
			}
			Self::Str(s, _) => {
				if matches!(mode, FmtMode::Display) {
					out.push_str(s);
				} else {
					write_quoted_str(out, s);
				}
			}
			Self::Loop(_) => {
				out.push_str(if mode.is_json() {
					"\"<loop>\""
				} else {
					"<loop>"
				});
			}
			Self::List(_) | Self::JsonArr(_) => {
				let len = self.seq_len();
				let pretty = matches!(mode, FmtMode::JsonPretty);
				let sep = if mode.is_json() { "," } else { ", " };
				let elem_mode = mode.nested();
				out.push('[');
				for i in 0..len {
					if i > 0 {
						out.push_str(sep);
					}
					if pretty {
						write_json_indent(out, depth + 1);
					}
					self.seq_get(i).write_fmt(out, elem_mode, depth + 1);
				}
				if pretty && len > 0 {
					write_json_indent(out, depth);
				}
				out.push(']');
			}
			Self::Map(_) | Self::JsonObj(_) => {
				let len = self.map_len();
				let pretty = matches!(mode, FmtMode::JsonPretty);
				let sep = if mode.is_json() { "," } else { ", " };
				let kv_sep = if matches!(mode, FmtMode::JsonCompact) {
					":"
				} else {
					": "
				};
				let val_mode = mode.nested();
				out.push('{');
				let mut it = self.iter_map();
				let mut i = 0usize;
				while let Some((k, v)) = it.next_entry() {
					if i > 0 {
						out.push_str(sep);
					}
					if pretty {
						write_json_indent(out, depth + 1);
					}
					write_quoted_str(out, k);
					out.push_str(kv_sep);
					v.write_fmt(out, val_mode, depth + 1);
					i += 1;
				}
				if pretty && len > 0 {
					write_json_indent(out, depth);
				}
				out.push('}');
			}
		}
	}

	fn to_display_string(&self) -> String {
		let mut out = String::new();
		self.write_display(&mut out);
		out
	}

	fn map_items(&self) -> Vec<Self> {
		let mut out = Vec::with_capacity(self.map_len());
		let mut it = self.iter_map();
		while let Some((k, v)) = it.next_entry() {
			out.push(Self::List(vec![Self::str_owned(k.to_string(), false), v]));
		}
		out
	}

	fn into_iter_items(self, line: usize) -> MdtResult<Vec<Self>> {
		match self {
			Self::Undefined | Self::Null => Ok(Vec::new()),
			Self::List(items) => Ok(items),
			Self::JsonArr(arr) => {
				let mut out = Vec::with_capacity(arr.len());
				for v in arr {
					out.push(Self::from_json(v));
				}
				Ok(out)
			}
			Self::Map(_) | Self::JsonObj(_) => {
				let mut out = Vec::with_capacity(self.map_len());
				let mut it = self.iter_map();
				while let Some((k, _)) = it.next_entry() {
					out.push(Self::str_owned(k.to_string(), false));
				}
				Ok(out)
			}
			Self::Str(s, safe) => {
				let mut out = Vec::new();
				for ch in s.chars() {
					out.push(Self::str_owned(ch.to_string(), safe));
				}
				Ok(out)
			}
			_ => Err(render_err(line, "value is not iterable")),
		}
	}

	fn type_rank(&self) -> u8 {
		match self {
			Self::Undefined => 0,
			Self::Null => 1,
			Self::Bool(_) => 2,
			Self::Int(_) | Self::Float(_) => 3,
			Self::Str(..) => 4,
			Self::List(_) | Self::JsonArr(_) => 5,
			Self::Map(_) | Self::JsonObj(_) => 6,
			Self::Loop(_) => 7,
		}
	}
}

fn write_json_indent(out: &mut String, level: usize) {
	out.push('\n');
	for _ in 0..level {
		out.push_str("  ");
	}
}

fn write_quoted_str(out: &mut String, s: &str) {
	const HEX: &[u8; 16] = b"0123456789abcdef";
	out.push('"');
	for ch in s.chars() {
		match ch {
			'"' => out.push_str("\\\""),
			'\\' => out.push_str("\\\\"),
			'\x08' => out.push_str("\\b"),
			'\x0c' => out.push_str("\\f"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			c if (c as u32) < 0x20 => {
				let b = c as u8;
				out.push_str("\\u00");
				out.push(char::from(HEX[(b >> 4) as usize]));
				out.push(char::from(HEX[(b & 0x0f) as usize]));
			}
			other => out.push(other),
		}
	}
	out.push('"');
}

#[allow(clippy::float_cmp)]
fn val_eq(a: &TVal<'_>, b: &TVal<'_>) -> bool {
	match (a, b) {
		(TVal::Undefined, TVal::Undefined) | (TVal::Null, TVal::Null) => true,
		(TVal::Bool(x), TVal::Bool(y)) => x == y,
		(TVal::Int(x), TVal::Int(y)) => x == y,
		(TVal::Int(_) | TVal::Float(_), TVal::Int(_) | TVal::Float(_)) => a.as_f64() == b.as_f64(),
		(TVal::Str(x, _), TVal::Str(y, _)) => x.as_ref() == y.as_ref(),
		(TVal::Loop(x), TVal::Loop(y)) => x == y,
		(TVal::List(_) | TVal::JsonArr(_), TVal::List(_) | TVal::JsonArr(_)) => {
			let n = a.seq_len();
			if n != b.seq_len() {
				return false;
			}
			for i in 0..n {
				if !val_eq(&a.seq_get(i), &b.seq_get(i)) {
					return false;
				}
			}
			true
		}
		(TVal::Map(_) | TVal::JsonObj(_), TVal::Map(_) | TVal::JsonObj(_)) => {
			if a.map_len() != b.map_len() {
				return false;
			}
			let mut it = a.iter_map();
			while let Some((k, v)) = it.next_entry() {
				if !b.get_map_opt(k).is_some_and(|bv| val_eq(&v, &bv)) {
					return false;
				}
			}
			true
		}
		_ => false,
	}
}

fn val_cmp(a: &TVal<'_>, b: &TVal<'_>) -> Ordering {
	match (a, b) {
		(TVal::Int(x), TVal::Int(y)) => x.cmp(y),
		(TVal::Int(_) | TVal::Float(_), TVal::Int(_) | TVal::Float(_)) => {
			a.as_f64()
				.unwrap_or(0.0)
				.total_cmp(&b.as_f64().unwrap_or(0.0))
		}
		(TVal::Bool(x), TVal::Bool(y)) => x.cmp(y),
		(TVal::Str(x, _), TVal::Str(y, _)) => x.as_ref().cmp(y.as_ref()),
		(TVal::List(_) | TVal::JsonArr(_), TVal::List(_) | TVal::JsonArr(_)) => {
			let na = a.seq_len();
			let nb = b.seq_len();
			for i in 0..na.min(nb) {
				let ord = val_cmp(&a.seq_get(i), &b.seq_get(i));
				if ord != Ordering::Equal {
					return ord;
				}
			}
			na.cmp(&nb)
		}
		_ => a.type_rank().cmp(&b.type_rank()),
	}
}

fn eval_cmp(op: BinOp, a: &TVal<'_>, b: &TVal<'_>) -> bool {
	match op {
		BinOp::Eq => val_eq(a, b),
		BinOp::Ne => !val_eq(a, b),
		BinOp::Lt => val_cmp(a, b) == Ordering::Less,
		BinOp::Le => val_cmp(a, b) != Ordering::Greater,
		BinOp::Gt => val_cmp(a, b) == Ordering::Greater,
		BinOp::Ge => val_cmp(a, b) != Ordering::Less,
		_ => false,
	}
}

// ---------------------------------------------------------------------------
// Evaluator
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct EvalArgs<'p, 'a> {
	pos: &'p [TVal<'a>],
	kw: &'p [(String, TVal<'a>)],
}

impl<'p, 'a> EvalArgs<'p, 'a> {
	fn get(self, idx: usize, name: &str) -> Option<&'p TVal<'a>> {
		self.pos.get(idx).or_else(|| {
			if name.is_empty() {
				None
			} else {
				map_get(self.kw, name)
			}
		})
	}

	fn kw(self, name: &str) -> Option<&'p TVal<'a>> {
		map_get(self.kw, name)
	}

	fn flag(self, idx: usize, name: &str) -> bool {
		self.get(idx, name).is_some_and(TVal::is_truthy)
	}

	fn str_opt(self, idx: usize, name: &str) -> Option<&'p str> {
		self.get(idx, name).and_then(TVal::as_str)
	}

	fn i64_opt(self, idx: usize, name: &str) -> Option<i64> {
		self.get(idx, name).and_then(TVal::as_i64)
	}
}

struct LoopFrame<'a> {
	items: Vec<TVal<'a>>,
	index0: usize,
	depth: usize,
}

struct Evaluator<'a, 'o> {
	data: &'a HashMap<String, serde_json::Value>,
	overlay: &'o [(&'a str, &'a str)],
	scopes: Vec<MapEntries<'a>>,
	loops: Vec<LoopFrame<'a>>,
}

impl<'a, 'o> Evaluator<'a, 'o> {
	fn new(
		data: &'a HashMap<String, serde_json::Value>,
		overlay: &'o [(&'a str, &'a str)],
	) -> Self {
		Self {
			data,
			overlay,
			scopes: vec![Vec::new()],
			loops: Vec::new(),
		}
	}

	fn set_local(&mut self, name: String, value: TVal<'a>) {
		if let Some(frame) = self.scopes.last_mut() {
			map_set(frame, name, value);
		}
	}

	fn resolve_var(&self, name: &str) -> TVal<'a> {
		for frame in self.scopes.iter().rev() {
			if let Some(val) = map_get(frame, name) {
				return val.clone();
			}
		}
		if name == "loop" && !self.loops.is_empty() {
			return TVal::Loop(self.loops.len() - 1);
		}
		if let Some(arg) = lookup_overlay(self.overlay, name) {
			return TVal::str_borrowed(arg);
		}
		self.data.get(name).map_or(TVal::Undefined, TVal::from_json)
	}

	fn get_attr(&self, target: &TVal<'a>, attr: &str) -> TVal<'a> {
		if let TVal::Loop(idx) = target {
			let Some(frame) = self.loops.get(*idx) else {
				return TVal::Undefined;
			};
			let len = frame.items.len();
			let i0 = frame.index0;
			return match attr {
				"index" => TVal::Int((i0 + 1) as i64),
				"index0" => TVal::Int(i0 as i64),
				"revindex" => TVal::Int(len.saturating_sub(i0) as i64),
				"revindex0" => TVal::Int(len.saturating_sub(i0 + 1) as i64),
				"first" => TVal::Bool(i0 == 0),
				"last" => TVal::Bool(i0 + 1 == len),
				"length" => TVal::Int(len as i64),
				"depth" => TVal::Int(frame.depth as i64),
				"depth0" => TVal::Int(frame.depth.saturating_sub(1) as i64),
				"previtem" => {
					i0.checked_sub(1)
						.and_then(|p| frame.items.get(p))
						.cloned()
						.unwrap_or(TVal::Undefined)
				}
				"nextitem" => frame.items.get(i0 + 1).cloned().unwrap_or(TVal::Undefined),
				_ => TVal::Undefined,
			};
		}
		target.get_attr_value(attr)
	}

	fn eval_stmts(
		&mut self,
		stmts: &'a [Stmt<'a>],
		out: &mut String,
		depth: usize,
	) -> MdtResult<()> {
		if depth > MAX_DEPTH {
			return Err(render_err(0, "maximum template nesting depth exceeded"));
		}
		for stmt in stmts {
			match stmt {
				Stmt::Text(text) => out.push_str(text),
				Stmt::Expr(expr) => self.eval_expr(expr, depth + 1)?.write_display(out),
				Stmt::Block(block) => {
					match block.as_ref() {
						BlockStmt::If {
							branches,
							else_body,
						} => {
							let mut matched = false;
							for (cond, body) in branches {
								if self.eval_expr(cond, depth + 1)?.is_truthy() {
									self.eval_stmts(body, out, depth + 1)?;
									matched = true;
									break;
								}
							}
							if !matched && !else_body.is_empty() {
								self.eval_stmts(else_body, out, depth + 1)?;
							}
						}
						BlockStmt::For {
							targets,
							iter,
							filter,
							body,
							else_body,
							line,
						} => {
							self.eval_for(
								targets,
								iter,
								filter.as_ref(),
								body,
								else_body,
								*line,
								out,
								depth + 1,
							)?;
						}
						BlockStmt::Set {
							targets,
							value,
							line,
						} => {
							let val = match value {
								SetValue::Expr(expr) => self.eval_expr(expr, depth + 1)?,
								SetValue::Block(body) => {
									let mut buf = String::new();
									self.eval_stmts(body, &mut buf, depth + 1)?;
									TVal::str_owned(buf, false)
								}
							};
							self.bind_targets(targets, val, *line)?;
						}
					}
				}
			}
		}
		Ok(())
	}

	#[allow(clippy::too_many_arguments)]
	fn eval_for(
		&mut self,
		targets: &[&str],
		iter: &'a Expr<'a>,
		filter: Option<&'a Expr<'a>>,
		body: &'a [Stmt<'a>],
		else_body: &'a [Stmt<'a>],
		line: usize,
		out: &mut String,
		depth: usize,
	) -> MdtResult<()> {
		let iter_val = self.eval_expr(iter, depth)?;
		let raw_items = if targets.len() == 2 && iter_val.is_map() {
			iter_val.map_items()
		} else {
			iter_val.into_iter_items(line)?
		};

		let items = if let Some(filter_expr) = filter {
			self.scopes.push(Vec::new());
			let mut filtered = Vec::with_capacity(raw_items.len());
			for item in raw_items {
				if let Some(frame) = self.scopes.last_mut() {
					frame.clear();
				}
				if let Err(e) = self.bind_targets(targets, item.clone(), line) {
					self.scopes.pop();
					return Err(e);
				}
				match self.eval_expr(filter_expr, depth) {
					Ok(v) if v.is_truthy() => filtered.push(item),
					Ok(_) => {}
					Err(e) => {
						self.scopes.pop();
						return Err(e);
					}
				}
			}
			self.scopes.pop();
			filtered
		} else {
			raw_items
		};

		if items.is_empty() {
			if !else_body.is_empty() {
				self.eval_stmts(else_body, out, depth)?;
			}
			return Ok(());
		}

		let loop_depth = self.loops.len() + 1;
		let total = items.len();
		self.loops.push(LoopFrame {
			items,
			index0: 0,
			depth: loop_depth,
		});
		self.scopes.push(Vec::new());

		let mut result = Ok(());
		for i in 0..total {
			if let Some(frame) = self.scopes.last_mut() {
				frame.clear();
			}
			let current = self.loops.last_mut().map_or(TVal::Undefined, |lf| {
				lf.index0 = i;
				lf.items[i].clone()
			});
			if let Err(e) = self.bind_targets(targets, current, line) {
				result = Err(e);
				break;
			}
			if let Err(e) = self.eval_stmts(body, out, depth) {
				result = Err(e);
				break;
			}
		}

		self.scopes.pop();
		self.loops.pop();
		result
	}

	fn bind_targets(&mut self, targets: &[&str], val: TVal<'a>, line: usize) -> MdtResult<()> {
		if targets.len() == 1 {
			self.set_local(targets[0].to_string(), val);
			return Ok(());
		}
		let elems = val.into_iter_items(line)?;
		if elems.len() != targets.len() {
			return Err(render_err(line, "unpacking target count mismatch"));
		}
		for (&name, elem) in targets.iter().zip(elems) {
			self.set_local(name.to_string(), elem);
		}
		Ok(())
	}

	fn eval_opt(
		&mut self,
		expr: Option<&'a Expr<'a>>,
		depth: usize,
	) -> MdtResult<Option<TVal<'a>>> {
		match expr {
			Some(e) => Ok(Some(self.eval_expr(e, depth)?)),
			None => Ok(None),
		}
	}

	fn eval_call_args(
		&mut self,
		args: &'a CallArgs<'a>,
		depth: usize,
	) -> MdtResult<EvalCallArgs<'a>> {
		let mut pos = Vec::with_capacity(args.pos.len());
		for expr in &args.pos {
			pos.push(self.eval_expr(expr, depth)?);
		}
		let mut kw = Vec::new();
		for (&k, expr) in args.kw_names.iter().zip(&args.kw_vals) {
			kw.push((k.to_string(), self.eval_expr(expr, depth)?));
		}
		Ok((pos, kw))
	}

	#[allow(clippy::similar_names)]
	fn eval_expr(&mut self, expr: &'a Expr<'a>, depth: usize) -> MdtResult<TVal<'a>> {
		if depth > MAX_DEPTH {
			return Err(render_err(0, "maximum template nesting depth exceeded"));
		}
		match expr {
			Expr::Null => Ok(TVal::Null),
			Expr::Bool(b) => Ok(TVal::Bool(*b)),
			Expr::Int(i) => Ok(TVal::Int(*i)),
			Expr::Float(f) => Ok(TVal::Float(*f)),
			Expr::Str(s) => Ok(TVal::str_borrowed(s.as_str())),
			Expr::Var(name) => Ok(self.resolve_var(name)),
			Expr::List(items) => {
				let mut out = Vec::with_capacity(items.len());
				for item in items {
					out.push(self.eval_expr(item, depth + 1)?);
				}
				Ok(TVal::List(out))
			}
			Expr::Dict(entries) => {
				let mut map = Vec::new();
				for pair in entries.chunks_exact(2) {
					let key = self.eval_expr(&pair[0], depth + 1)?.to_display_string();
					let val = self.eval_expr(&pair[1], depth + 1)?;
					map_set(&mut map, key, val);
				}
				Ok(TVal::Map(map))
			}
			Expr::Node(node) => self.eval_compound(node, depth + 1),
		}
	}

	#[allow(clippy::similar_names)]
	fn eval_compound(&mut self, node: &'a CompoundExpr<'a>, depth: usize) -> MdtResult<TVal<'a>> {
		match node {
			CompoundExpr::Unary { op, expr, line } => {
				let val = self.eval_expr(expr, depth)?;
				match op {
					UnaryOp::Not => Ok(TVal::Bool(!val.is_truthy())),
					UnaryOp::Neg => {
						if let Some(i) = val.as_i64() {
							Ok(i.checked_neg()
								.map_or_else(|| TVal::Float(-(i as f64)), TVal::Int))
						} else if let Some(f) = val.as_f64() {
							Ok(TVal::Float(-f))
						} else {
							Err(render_err(*line, "cannot negate non-numeric value"))
						}
					}
					UnaryOp::Pos => {
						if val.is_strict_number() {
							Ok(val)
						} else {
							Err(render_err(*line, "unary `+` requires a number"))
						}
					}
				}
			}
			CompoundExpr::Binary {
				op,
				left,
				right,
				line,
			} => {
				let lv = self.eval_expr(left, depth)?;
				match op {
					BinOp::Or => {
						if lv.is_truthy() {
							Ok(lv)
						} else {
							self.eval_expr(right, depth)
						}
					}
					BinOp::And => {
						if lv.is_truthy() {
							self.eval_expr(right, depth)
						} else {
							Ok(lv)
						}
					}
					_ => {
						let rv = self.eval_expr(right, depth)?;
						eval_binary_eager(*op, lv, rv, *line)
					}
				}
			}
			CompoundExpr::Ternary {
				cond,
				then_expr,
				else_expr,
			} => {
				if self.eval_expr(cond, depth)?.is_truthy() {
					self.eval_expr(then_expr, depth)
				} else if let Some(e) = else_expr {
					self.eval_expr(e, depth)
				} else {
					Ok(TVal::Undefined)
				}
			}
			CompoundExpr::Attr { target, attr } => {
				let tv = self.eval_expr(target, depth)?;
				Ok(self.get_attr(&tv, attr))
			}
			CompoundExpr::Slice {
				target,
				start,
				stop,
				step,
				line,
			} => {
				let tv = self.eval_expr(target, depth)?;
				let start_v = self.eval_opt(start.as_ref(), depth)?;
				let stop_v = self.eval_opt(stop.as_ref(), depth)?;
				let step_v = self.eval_opt(step.as_ref(), depth)?;
				eval_slice(
					&tv,
					start_v.as_ref(),
					stop_v.as_ref(),
					step_v.as_ref(),
					*line,
				)
			}
			CompoundExpr::Invoke {
				kind,
				target,
				name,
				args,
				line,
			} => {
				let tv = self.eval_opt(target.as_ref(), depth)?;
				let (pos, kw) = self.eval_call_args(args, depth)?;
				let eval_args = EvalArgs { pos: &pos, kw: &kw };
				match kind {
					InvokeKind::Call => eval_function(name, eval_args, *line),
					InvokeKind::Method => {
						eval_method(&tv.unwrap_or(TVal::Undefined), name, eval_args, *line)
					}
					InvokeKind::Filter => {
						eval_filter(name, tv.unwrap_or(TVal::Undefined), eval_args, *line)
					}
					InvokeKind::Test { negated } => {
						let passed =
							eval_test(name, &tv.unwrap_or(TVal::Undefined), eval_args.pos, *line)?;
						Ok(TVal::Bool(if *negated { !passed } else { passed }))
					}
				}
			}
		}
	}
}

#[allow(clippy::float_cmp)]
fn eval_binary_eager<'a>(
	op: BinOp,
	left: TVal<'a>,
	right: TVal<'a>,
	line: usize,
) -> MdtResult<TVal<'a>> {
	match op {
		BinOp::Index => return Ok(eval_index(&left, &right)),
		BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
			return Ok(TVal::Bool(eval_cmp(op, &left, &right)));
		}
		BinOp::In => return Ok(TVal::Bool(eval_in(&left, &right, line)?)),
		BinOp::NotIn => return Ok(TVal::Bool(!eval_in(&left, &right, line)?)),
		BinOp::Concat => {
			let mut out = String::new();
			left.write_display(&mut out);
			right.write_display(&mut out);
			return Ok(TVal::str_owned(out, false));
		}
		BinOp::Add
		| BinOp::Sub
		| BinOp::Mul
		| BinOp::Div
		| BinOp::FloorDiv
		| BinOp::Mod
		| BinOp::Pow => {
			if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
				if matches!(op, BinOp::FloorDiv | BinOp::Mod) && b == 0 {
					return Err(render_err(line, "division by zero"));
				}
				match op {
					BinOp::Add | BinOp::Sub | BinOp::Mul => {
						let checked = match op {
							BinOp::Add => a.checked_add(b),
							BinOp::Sub => a.checked_sub(b),
							_ => a.checked_mul(b),
						};
						if let Some(res) = checked {
							return Ok(TVal::Int(res));
						}
					}
					BinOp::FloorDiv if a != i64::MIN || b != -1 => {
						let q = a / b;
						let r = a % b;
						return Ok(TVal::Int(if r != 0 && ((a < 0) ^ (b < 0)) {
							q - 1
						} else {
							q
						}));
					}
					BinOp::Mod => {
						if a == i64::MIN && b == -1 {
							return Ok(TVal::Int(0));
						}
						let r = a % b;
						return Ok(TVal::Int(if r != 0 && ((r < 0) ^ (b < 0)) {
							r + b
						} else {
							r
						}));
					}
					BinOp::Pow if b >= 0 => {
						if let Some(res) = u32::try_from(b).ok().and_then(|e| a.checked_pow(e)) {
							return Ok(TVal::Int(res));
						}
					}
					_ => {}
				}
			}
			if let (Some(a), Some(b)) = (left.as_f64(), right.as_f64()) {
				if matches!(op, BinOp::Div | BinOp::FloorDiv | BinOp::Mod) && b == 0.0 {
					return Err(render_err(line, "division by zero"));
				}
				let res = match op {
					BinOp::Add => a + b,
					BinOp::Sub => a - b,
					BinOp::Mul => a * b,
					BinOp::Div => a / b,
					BinOp::FloorDiv => (a / b).floor(),
					BinOp::Mod => ((a % b) + b) % b,
					_ => a.powf(b),
				};
				return Ok(TVal::Float(res));
			}
		}
		BinOp::Or | BinOp::And => {}
	}

	if matches!(op, BinOp::Add) {
		if let (Some(a), Some(b)) = (left.as_str(), right.as_str()) {
			let mut out = String::with_capacity(a.len() + b.len());
			out.push_str(a);
			out.push_str(b);
			return Ok(TVal::str_owned(out, left.is_safe() && right.is_safe()));
		}
		if left.is_list() && right.is_list() {
			let mut items = left.into_iter_items(line)?;
			items.extend(right.into_iter_items(line)?);
			return Ok(TVal::List(items));
		}
	} else if matches!(op, BinOp::Mul) {
		if let (Some(s), Some(n)) = (left.as_str(), right.as_i64()) {
			return repeat_str(s, left.is_safe(), n, line);
		}
		if let (Some(n), Some(s)) = (left.as_i64(), right.as_str()) {
			return repeat_str(s, right.is_safe(), n, line);
		}
		if left.is_list() {
			if let Some(n) = right.as_i64() {
				return repeat_list(&left.into_iter_items(line)?, n, line);
			}
		}
		if right.is_list() {
			if let Some(n) = left.as_i64() {
				return repeat_list(&right.into_iter_items(line)?, n, line);
			}
		}
	}

	Err(render_err(line, "unsupported operand types"))
}

fn repeat_str<'a>(s: &str, safe: bool, n: i64, line: usize) -> MdtResult<TVal<'a>> {
	if n <= 0 || s.is_empty() {
		return Ok(TVal::Str(Cow::Borrowed(""), safe));
	}
	let count = usize::try_from(n).unwrap_or(usize::MAX);
	if s.len().saturating_mul(count) > MAX_REPEAT_BYTES {
		return Err(render_err(line, "repeated string exceeds size limit"));
	}
	Ok(TVal::str_owned(s.repeat(count), safe))
}

fn repeat_list<'a>(items: &[TVal<'a>], n: i64, line: usize) -> MdtResult<TVal<'a>> {
	if n <= 0 || items.is_empty() {
		return Ok(TVal::List(Vec::new()));
	}
	let count = usize::try_from(n).unwrap_or(usize::MAX);
	if items.len().saturating_mul(count) > MAX_RANGE_LEN {
		return Err(render_err(line, "repeated list exceeds size limit"));
	}
	let mut out = Vec::with_capacity(items.len() * count);
	for _ in 0..count {
		out.extend(items.iter().cloned());
	}
	Ok(TVal::List(out))
}

fn eval_in(needle: &TVal<'_>, haystack: &TVal<'_>, line: usize) -> MdtResult<bool> {
	if haystack.is_undefined() || haystack.is_null() {
		return Ok(false);
	}
	if let Some(s) = haystack.as_str() {
		return Ok(needle.as_str().is_some_and(|n| s.contains(n)));
	}
	if haystack.is_map() {
		return Ok(haystack.get_map_opt(&needle.to_display_string()).is_some());
	}
	if haystack.is_list() {
		for i in 0..haystack.seq_len() {
			if val_eq(&haystack.seq_get(i), needle) {
				return Ok(true);
			}
		}
		return Ok(false);
	}
	Err(render_err(line, "cannot check membership in non-iterable"))
}

fn resolve_index(len: usize, idx: i64) -> Option<usize> {
	let resolved = if idx < 0 {
		(len as i64).checked_add(idx)?
	} else {
		idx
	};
	(resolved >= 0 && (resolved as usize) < len).then_some(resolved as usize)
}

fn eval_index<'a>(target: &TVal<'a>, index: &TVal<'a>) -> TVal<'a> {
	match target {
		TVal::Map(_) | TVal::JsonObj(_) => target.get_map_key(&index.to_display_string()),
		TVal::List(_) | TVal::JsonArr(_) => {
			index
				.as_i64()
				.and_then(|i| resolve_index(target.seq_len(), i))
				.map_or(TVal::Undefined, |i| target.seq_get(i))
		}
		TVal::Str(s, _) => {
			let ch = index.as_i64().and_then(|i| {
				if i >= 0 {
					usize::try_from(i).ok().and_then(|n| s.chars().nth(n))
				} else {
					usize::try_from(i.unsigned_abs() - 1)
						.ok()
						.and_then(|n| s.chars().rev().nth(n))
				}
			});
			ch.map_or(TVal::Undefined, |c| target.preserve_safety(c.to_string()))
		}
		_ => TVal::Undefined,
	}
}

fn slice_bound(v: Option<&TVal<'_>>, line: usize) -> MdtResult<Option<i64>> {
	match v {
		None => Ok(None),
		Some(val) if val.is_null() || val.is_undefined() => Ok(None),
		Some(val) => {
			val.as_i64()
				.map(Some)
				.ok_or_else(|| render_err(line, "slice bounds must be integers"))
		}
	}
}

#[allow(clippy::similar_names)]
fn slice_bounds(len: usize, start: Option<i64>, stop: Option<i64>, step: i64) -> (i64, i64) {
	let n = len as i64;
	let (lo, hi, def_start, def_stop) = if step > 0 {
		(0, n, 0, n)
	} else {
		(-1, n - 1, n - 1, -1)
	};
	let clamp = |v: i64| (if v < 0 { n + v } else { v }).clamp(lo, hi);
	(start.map_or(def_start, clamp), stop.map_or(def_stop, clamp))
}

#[allow(clippy::similar_names)]
fn eval_slice<'a>(
	target: &TVal<'a>,
	start: Option<&TVal<'a>>,
	stop: Option<&TVal<'a>>,
	step: Option<&TVal<'a>>,
	line: usize,
) -> MdtResult<TVal<'a>> {
	if target.is_undefined() || target.is_null() {
		return Ok(TVal::Undefined);
	}
	let start_i = slice_bound(start, line)?;
	let stop_i = slice_bound(stop, line)?;
	let step_i = slice_bound(step, line)?.unwrap_or(1);
	if step_i == 0 {
		return Err(render_err(line, "slice step cannot be zero"));
	}

	if let Some(s) = target.as_str() {
		let len = s.chars().count();
		let (begin, end) = slice_bounds(len, start_i, stop_i, step_i);
		let mut out = String::new();
		if step_i > 0 {
			for (pos, ch) in s.chars().enumerate() {
				let idx = pos as i64;
				if idx >= end {
					break;
				}
				if idx >= begin && (idx - begin) % step_i == 0 {
					out.push(ch);
				}
			}
		} else {
			let stride = step_i.unsigned_abs();
			for (rev_pos, ch) in s.chars().rev().enumerate() {
				let idx = len as i64 - 1 - rev_pos as i64;
				if idx <= end {
					break;
				}
				if idx <= begin && (begin - idx).unsigned_abs() % stride == 0 {
					out.push(ch);
				}
			}
		}
		return Ok(target.preserve_safety(out));
	}
	if target.is_list() {
		let (mut i, end) = slice_bounds(target.seq_len(), start_i, stop_i, step_i);
		let mut out = Vec::new();
		while (step_i > 0 && i < end) || (step_i < 0 && i > end) {
			out.push(target.seq_get(i as usize));
			let Some(next) = i.checked_add(step_i) else {
				break;
			};
			i = next;
		}
		return Ok(TVal::List(out));
	}
	Err(render_err(line, "value cannot be sliced"))
}

// ---------------------------------------------------------------------------
// Builtin functions & methods
// ---------------------------------------------------------------------------

#[allow(clippy::similar_names)]
fn eval_function<'a>(name: &str, args: EvalArgs<'_, 'a>, line: usize) -> MdtResult<TVal<'a>> {
	match name {
		"range" => {
			if !args.kw.is_empty() || args.pos.is_empty() || args.pos.len() > 3 {
				return Err(render_err(line, "`range()` expects 1 to 3 arguments"));
			}
			let mut nums = [0i64; 3];
			for (dst, v) in nums.iter_mut().zip(args.pos) {
				*dst = v
					.as_i64()
					.ok_or_else(|| render_err(line, "`range()` arguments must be integers"))?;
			}
			let (start, stop, step) = match args.pos.len() {
				1 => (0, nums[0], 1),
				2 => (nums[0], nums[1], 1),
				_ => (nums[0], nums[1], nums[2]),
			};
			if step == 0 {
				return Err(render_err(line, "cannot create range with step of 0"));
			}
			let (dist, stride) = if step > 0 {
				(i128::from(stop) - i128::from(start), i128::from(step))
			} else {
				(i128::from(start) - i128::from(stop), -i128::from(step))
			};
			let len = if dist <= 0 {
				0
			} else {
				usize::try_from((dist + stride - 1) / stride).unwrap_or(usize::MAX)
			};
			if len > MAX_RANGE_LEN {
				return Err(render_err(line, "range has too many elements"));
			}
			let mut out = Vec::with_capacity(len);
			let mut cur = start;
			for _ in 0..len {
				out.push(TVal::Int(cur));
				cur += step;
			}
			Ok(TVal::List(out))
		}
		"dict" => {
			if args.pos.len() > 1 {
				return Err(render_err(
					line,
					"`dict()` expects at most 1 positional argument",
				));
			}
			let mut map = Vec::new();
			if let Some(base) = args.pos.first() {
				if !base.is_undefined() {
					if !base.is_map() {
						return Err(render_err(
							line,
							"`dict()` positional argument must be a mapping",
						));
					}
					let mut it = base.iter_map();
					while let Some((k, v)) = it.next_entry() {
						map_set(&mut map, k.to_string(), v);
					}
				}
			}
			for (k, v) in args.kw {
				map_set(&mut map, k.clone(), v.clone());
			}
			Ok(TVal::Map(map))
		}
		other => Err(render_err_named(line, "unknown function", other)),
	}
}

fn eval_method<'a>(
	target: &TVal<'a>,
	method: &str,
	args: EvalArgs<'_, 'a>,
	line: usize,
) -> MdtResult<TVal<'a>> {
	if target.is_map() {
		return match method {
			"items" => Ok(TVal::List(target.map_items())),
			"keys" => Ok(TVal::List(target.clone().into_iter_items(line)?)),
			"values" => {
				let mut vals = Vec::with_capacity(target.map_len());
				let mut it = target.iter_map();
				while let Some((_, v)) = it.next_entry() {
					vals.push(v);
				}
				Ok(TVal::List(vals))
			}
			"get" => {
				let key = args
					.pos
					.first()
					.ok_or_else(|| render_err(line, "`.get()` requires a key argument"))?
					.to_display_string();
				let found = target.get_map_key(&key);
				if found.is_undefined() {
					Ok(args.pos.get(1).cloned().unwrap_or(TVal::Null))
				} else {
					Ok(found)
				}
			}
			other => Err(render_err_named(line, "unknown mapping method", other)),
		};
	}

	if let Some(s) = target.as_str() {
		return match method {
			"upper" | "lower" | "split" | "replace" => {
				eval_filter(method, target.clone(), args, line)
			}
			"strip" | "trim" => eval_filter("trim", target.clone(), args, line),
			"startswith" | "endswith" => {
				let arg = args
					.pos
					.first()
					.and_then(TVal::as_str)
					.ok_or_else(|| render_err(line, "method requires a string argument"))?;
				Ok(TVal::Bool(if method == "startswith" {
					s.starts_with(arg)
				} else {
					s.ends_with(arg)
				}))
			}
			other => Err(render_err_named(line, "unknown string method", other)),
		};
	}

	Err(render_err_named(line, "unknown method", method))
}

// ---------------------------------------------------------------------------
// Filters (compact match dispatch)
// ---------------------------------------------------------------------------

fn lookup_attr_path<'a>(value: &TVal<'a>, attr: Option<&str>) -> TVal<'a> {
	let Some(path) = attr else {
		return value.clone();
	};
	let mut current = value.clone();
	for part in path.split('.') {
		current = current.get_attr_value(part);
	}
	current
}

fn html_escape(input: &str) -> String {
	let mut out = String::with_capacity(input.len());
	for ch in input.chars() {
		match ch {
			'&' => out.push_str("&amp;"),
			'<' => out.push_str("&lt;"),
			'>' => out.push_str("&gt;"),
			'"' => out.push_str("&quot;"),
			'\'' => out.push_str("&#x27;"),
			other => out.push(other),
		}
	}
	out
}

fn contains_char(s: &str, target: char) -> bool {
	for ch in s.chars() {
		if ch == target {
			return true;
		}
	}
	false
}

fn trim_pat<'s>(mut s: &'s str, pat: &str) -> &'s str {
	while let Some(c) = s.chars().next() {
		if contains_char(pat, c) {
			s = &s[c.len_utf8()..];
		} else {
			break;
		}
	}
	while let Some(c) = s.chars().next_back() {
		if contains_char(pat, c) {
			s = &s[..s.len() - c.len_utf8()];
		} else {
			break;
		}
	}
	s
}

fn eval_filter<'a>(
	name: &str,
	value: TVal<'a>,
	args: EvalArgs<'_, 'a>,
	line: usize,
) -> MdtResult<TVal<'a>> {
	match name {
		"safe" => Ok(TVal::str_owned(value.to_display_string(), true)),
		"escape" | "e" => {
			if value.is_safe() {
				Ok(value)
			} else {
				Ok(TVal::str_owned(
					html_escape(&value.to_display_string()),
					true,
				))
			}
		}
		"upper" | "lower" | "title" | "capitalize" => {
			let s = value.to_display_string();
			let mut out = String::with_capacity(s.len());
			let mut upper_next = name != "lower";
			for ch in s.chars() {
				if name == "title" && !ch.is_alphanumeric() {
					out.push(ch);
					upper_next = true;
				} else if upper_next {
					for up in ch.to_uppercase() {
						out.push(up);
					}
					if name != "upper" {
						upper_next = false;
					}
				} else {
					for lo in ch.to_lowercase() {
						out.push(lo);
					}
				}
			}
			Ok(if name == "title" {
				TVal::str_owned(out, false)
			} else {
				value.preserve_safety(out)
			})
		}
		"trim" => {
			let s = value.to_display_string();
			let trimmed = match args.str_opt(0, "") {
				Some(pat) => trim_pat(&s, pat),
				None => s.trim(),
			};
			Ok(value.preserve_safety(trimmed.to_string()))
		}
		"replace" => {
			let (Some(from_v), Some(to_v)) = (args.pos.first(), args.pos.get(1)) else {
				return Err(render_err(
					line,
					"`replace` requires `from` and `to` arguments",
				));
			};
			let from = from_v.to_display_string();
			let to = to_v.to_display_string();
			let s = value.to_display_string();
			let limit = args
				.i64_opt(2, "")
				.and_then(|n| (n >= 0).then_some(n as usize))
				.unwrap_or(usize::MAX);
			Ok(value.preserve_safety(s.replacen(from.as_str(), &to, limit)))
		}
		"join" => {
			let sep = args
				.get(0, "d")
				.map(TVal::to_display_string)
				.unwrap_or_default();
			let attr = args.kw("attribute").and_then(TVal::as_str);
			let items = value.into_iter_items(line)?;
			let mut out = String::new();
			for (idx, item) in items.iter().enumerate() {
				if idx > 0 {
					out.push_str(&sep);
				}
				lookup_attr_path(item, attr).write_display(&mut out);
			}
			Ok(TVal::str_owned(out, false))
		}
		"split" => {
			let s = value.to_display_string();
			let safe = value.is_safe();
			let sep = args
				.pos
				.first()
				.and_then(|v| (!v.is_null() && !v.is_undefined()).then(|| v.to_display_string()));
			let max = args
				.i64_opt(1, "")
				.and_then(|n| (n >= 0).then_some(n as usize + 1))
				.unwrap_or(usize::MAX);
			let mut parts = Vec::new();
			if let Some(sep) = sep.as_deref() {
				for part in s.splitn(max, sep) {
					parts.push(TVal::str_owned(part.to_string(), safe));
				}
			} else {
				let mut rest = s.trim_start();
				while !rest.is_empty() {
					if parts.len() + 1 == max {
						parts.push(TVal::str_owned(rest.to_string(), safe));
						break;
					}
					if let Some(idx) = rest.find(char::is_whitespace) {
						parts.push(TVal::str_owned(rest[..idx].to_string(), safe));
						rest = rest[idx..].trim_start();
					} else {
						parts.push(TVal::str_owned(rest.to_string(), safe));
						break;
					}
				}
			}
			Ok(TVal::List(parts))
		}
		"length" | "count" => {
			let len = match &value {
				TVal::Undefined | TVal::Null => 0,
				TVal::Str(s, _) => s.chars().count(),
				TVal::List(_) | TVal::JsonArr(_) => value.seq_len(),
				TVal::Map(_) | TVal::JsonObj(_) => value.map_len(),
				_ => return Err(render_err(line, "value has no length")),
			};
			Ok(TVal::Int(len as i64))
		}
		"default" | "d" => {
			if args.pos.len() > 2 {
				return Err(render_err(line, "`default` accepts at most 2 arguments"));
			}
			let other = args
				.get(0, "default_value")
				.cloned()
				.unwrap_or(TVal::Str(Cow::Borrowed(""), false));
			let lax = args.flag(1, "boolean");
			if value.is_undefined() || (lax && !value.is_truthy()) {
				Ok(other)
			} else {
				Ok(value)
			}
		}
		"first" | "last" => {
			if value.is_undefined() {
				Ok(TVal::Undefined)
			} else if let Some(s) = value.as_str() {
				let ch = if name == "first" {
					s.chars().next()
				} else {
					s.chars().next_back()
				};
				Ok(ch.map_or(TVal::Undefined, |c| value.preserve_safety(c.to_string())))
			} else {
				let mut iter = value.into_iter_items(line)?.into_iter();
				let item = if name == "first" {
					iter.next()
				} else {
					iter.next_back()
				};
				Ok(item.unwrap_or(TVal::Undefined))
			}
		}
		"reverse" => {
			if let Some(s) = value.as_str() {
				let mut out = String::with_capacity(s.len());
				for ch in s.chars().rev() {
					out.push(ch);
				}
				Ok(value.preserve_safety(out))
			} else {
				let mut items = value.into_iter_items(line)?;
				items.reverse();
				Ok(TVal::List(items))
			}
		}
		"sort" => {
			let items = value.into_iter_items(line)?;
			Ok(TVal::List(sort_tvals(
				items,
				args.str_opt(2, "attribute"),
				args.flag(1, "case_sensitive"),
				args.flag(0, "reverse"),
			)))
		}
		"int" => filter_int(&value, args, line),
		"float" => filter_float(&value, args, line),
		"string" => {
			if value.is_string() {
				Ok(value)
			} else {
				Ok(TVal::str_owned(value.to_display_string(), false))
			}
		}
		"bool" => Ok(TVal::Bool(value.is_truthy())),
		"abs" => {
			if let Some(i) = value.as_i64() {
				Ok(i.checked_abs()
					.map_or_else(|| TVal::Float((i as f64).abs()), TVal::Int))
			} else if let Some(f) = value.as_f64() {
				Ok(TVal::Float(f.abs()))
			} else {
				Err(render_err(line, "cannot get absolute value"))
			}
		}
		"round" => filter_round(&value, args, line),
		"list" => Ok(TVal::List(value.into_iter_items(line)?)),
		"items" => {
			if value.is_undefined() || value.is_null() {
				Ok(TVal::List(Vec::new()))
			} else if value.is_map() {
				Ok(TVal::List(value.map_items()))
			} else {
				Err(render_err(line, "cannot get items from non-mapping"))
			}
		}
		"indent" => Ok(filter_indent(&value, args)),
		"tojson" => {
			let pretty = match args.get(0, "indent") {
				None => false,
				Some(v) if v.is_bool() => v.is_truthy(),
				Some(v) => v.as_i64().is_some_and(|n| n > 0),
			};
			let mut out = String::new();
			value.write_fmt(
				&mut out,
				if pretty {
					FmtMode::JsonPretty
				} else {
					FmtMode::JsonCompact
				},
				0,
			);
			Ok(TVal::str_owned(out, true))
		}
		"unique" => filter_unique(value, args, line),
		"map" => filter_map(value, args, line),
		"select" | "reject" => filter_select_reject(value, args.pos, name == "select", line),
		other => Err(render_err_named(line, "unknown filter", other)),
	}
}

fn cmp_ascii_ci(a: &str, b: &str) -> Ordering {
	for (&x, &y) in a.as_bytes().iter().zip(b.as_bytes()) {
		let ord = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
		if ord != Ordering::Equal {
			return ord;
		}
	}
	a.len().cmp(&b.len())
}

fn cmp_sort_key(
	a: &TVal<'_>,
	b: &TVal<'_>,
	attribute: Option<&str>,
	case_sensitive: bool,
	reverse: bool,
) -> Ordering {
	let ka = lookup_attr_path(a, attribute);
	let kb = lookup_attr_path(b, attribute);
	let ord = if case_sensitive {
		val_cmp(&ka, &kb)
	} else if let (Some(sa), Some(sb)) = (ka.as_str(), kb.as_str()) {
		cmp_ascii_ci(sa, sb)
	} else {
		val_cmp(&ka, &kb)
	};
	if reverse { ord.reverse() } else { ord }
}

fn sort_tvals<'a>(
	items: Vec<TVal<'a>>,
	attribute: Option<&str>,
	case_sensitive: bool,
	reverse: bool,
) -> Vec<TVal<'a>> {
	let len = items.len();
	if len <= 1 {
		return items;
	}
	let mid = len / 2;
	let mut it = items.into_iter();
	let mut left = Vec::with_capacity(mid);
	for _ in 0..mid {
		if let Some(v) = it.next() {
			left.push(v);
		}
	}
	let mut right = Vec::with_capacity(len - mid);
	for v in it {
		right.push(v);
	}
	let mut li = sort_tvals(left, attribute, case_sensitive, reverse).into_iter();
	let mut ri = sort_tvals(right, attribute, case_sensitive, reverse).into_iter();
	let mut merged = Vec::with_capacity(len);
	let mut next_l = li.next();
	let mut next_r = ri.next();
	while let (Some(a), Some(b)) = (&next_l, &next_r) {
		if cmp_sort_key(a, b, attribute, case_sensitive, reverse) == Ordering::Greater {
			if let Some(v) = next_r.take() {
				merged.push(v);
			}
			next_r = ri.next();
		} else {
			if let Some(v) = next_l.take() {
				merged.push(v);
			}
			next_l = li.next();
		}
	}
	if let Some(v) = next_l {
		merged.push(v);
	}
	if let Some(v) = next_r {
		merged.push(v);
	}
	for v in li {
		merged.push(v);
	}
	for v in ri {
		merged.push(v);
	}
	merged
}

fn filter_int<'a>(value: &TVal<'a>, args: EvalArgs<'_, 'a>, line: usize) -> MdtResult<TVal<'a>> {
	let default = args.get(0, "default").cloned();
	let base = args.i64_opt(1, "base").unwrap_or(10);
	if !(2..=36).contains(&base) {
		return Err(render_err(line, "int() base must be between 2 and 36"));
	}
	let base = base as u32;
	if value.is_null() || value.is_undefined() {
		return Ok(default.unwrap_or(TVal::Int(0)));
	}
	if let Some(i) = value.as_i64() {
		return Ok(TVal::Int(i));
	}
	if let Some(b) = value.as_bool() {
		return Ok(TVal::Int(i64::from(b)));
	}
	if let Some(f) = value.as_f64() {
		if f.is_finite() {
			return Ok(TVal::Int(f as i64));
		}
	}
	if let Some(s) = value.as_str() {
		let trimmed = s.trim();
		let prefix = match base {
			2 => b'b',
			8 => b'o',
			16 => b'x',
			_ => 0,
		};
		let stripped = if prefix != 0
			&& trimmed.len() >= 2
			&& trimmed.as_bytes()[0] == b'0'
			&& trimmed.as_bytes()[1].to_ascii_lowercase() == prefix
		{
			&trimmed[2..]
		} else {
			trimmed
		};
		if let Ok(i) = i64::from_str_radix(stripped, base) {
			return Ok(TVal::Int(i));
		}
		if base == 10 {
			if let Ok(f) = trimmed.parse::<f64>() {
				if f.is_finite() {
					return Ok(TVal::Int(f as i64));
				}
			}
		}
	}
	default.ok_or_else(|| render_err(line, "cannot convert value to int"))
}

fn filter_float<'a>(value: &TVal<'a>, args: EvalArgs<'_, 'a>, line: usize) -> MdtResult<TVal<'a>> {
	let default = args.get(0, "default").cloned();
	if value.is_null() || value.is_undefined() {
		return Ok(default.unwrap_or(TVal::Float(0.0)));
	}
	if let Some(b) = value.as_bool() {
		return Ok(TVal::Float(if b { 1.0 } else { 0.0 }));
	}
	if let Some(f) = value.as_f64() {
		return Ok(TVal::Float(f));
	}
	if let Some(s) = value.as_str() {
		if let Ok(f) = s.trim().parse::<f64>() {
			return Ok(TVal::Float(f));
		}
	}
	default.ok_or_else(|| render_err(line, "cannot convert value to float"))
}

fn filter_round<'a>(value: &TVal<'a>, args: EvalArgs<'_, 'a>, line: usize) -> MdtResult<TVal<'a>> {
	let precision = args.i64_opt(0, "precision").unwrap_or(0) as i32;
	let method = args.str_opt(1, "method").unwrap_or("common");
	if !matches!(method, "common" | "ceil" | "floor") {
		return Err(render_err(line, "method must be common, ceil or floor"));
	}
	let Some(f) = value.as_f64() else {
		return Err(render_err(line, "cannot round non-numeric value"));
	};
	if value.as_i64().is_some() && precision >= 0 {
		return Ok(value.clone());
	}
	let factor = 10_f64.powi(precision);
	let scaled = f * factor;
	let rounded = match method {
		"ceil" => scaled.ceil(),
		"floor" => scaled.floor(),
		_ => scaled.round(),
	} / factor;
	if value.as_i64().is_some() {
		Ok(TVal::Int(rounded as i64))
	} else {
		Ok(TVal::Float(rounded))
	}
}

fn filter_indent<'a>(value: &TVal<'a>, args: EvalArgs<'_, 'a>) -> TVal<'a> {
	fn strip_trailing_nl(input: &str) -> &str {
		let input = input.strip_suffix('\n').unwrap_or(input);
		input.strip_suffix('\r').unwrap_or(input)
	}
	let width = args
		.i64_opt(0, "width")
		.map_or(4usize, |n| n.max(0) as usize);
	let first = args.flag(1, "first");
	let blank = args.flag(2, "blank");

	let s = value.to_display_string();
	let input = strip_trailing_nl(&s);
	let indent_with = " ".repeat(width);
	let mut output = String::with_capacity(input.len() + width * 4);
	let mut lines = input.split('\n');
	if !first {
		if let Some(first_line) = lines.next() {
			output.push_str(first_line);
			output.push('\n');
		}
	}
	for line_str in lines {
		if !(line_str.is_empty() || line_str == "\r") || blank {
			output.push_str(&indent_with);
		}
		output.push_str(line_str);
		output.push('\n');
	}
	output.truncate(strip_trailing_nl(&output).len());
	value.preserve_safety(output)
}

fn filter_unique<'a>(value: TVal<'a>, args: EvalArgs<'_, 'a>, line: usize) -> MdtResult<TVal<'a>> {
	let case_sensitive = args.kw("case_sensitive").is_some_and(TVal::is_truthy);
	let attribute = args.kw("attribute").and_then(TVal::as_str);
	let items = value.into_iter_items(line)?;
	let mut out: Vec<TVal<'a>> = Vec::new();
	let mut seen: Vec<TVal<'a>> = Vec::new();
	for item in items {
		let key = lookup_attr_path(&item, attribute);
		let mut is_dup = false;
		for existing in &seen {
			let same = if case_sensitive {
				val_eq(existing, &key)
			} else if let (Some(a), Some(b)) = (existing.as_str(), key.as_str()) {
				a.eq_ignore_ascii_case(b)
			} else {
				val_eq(existing, &key)
			};
			if same {
				is_dup = true;
				break;
			}
		}
		if !is_dup {
			seen.push(key);
			out.push(item);
		}
	}
	Ok(TVal::List(out))
}

fn filter_map<'a>(value: TVal<'a>, args: EvalArgs<'_, 'a>, line: usize) -> MdtResult<TVal<'a>> {
	let items = value.into_iter_items(line)?;
	if let Some(attr) = args.kw("attribute").and_then(TVal::as_str) {
		let default = args.kw("default");
		let mut out = Vec::with_capacity(items.len());
		for item in &items {
			let extracted = lookup_attr_path(item, Some(attr));
			if extracted.is_undefined() {
				if let Some(def) = default {
					out.push(def.clone());
					continue;
				}
			}
			out.push(extracted);
		}
		return Ok(TVal::List(out));
	}
	let Some(filter_name) = args.str_opt(0, "") else {
		return Err(render_err(
			line,
			"`map` requires either `attribute=...` or a filter name",
		));
	};
	let sub = EvalArgs {
		pos: &args.pos[1..],
		kw: args.kw,
	};
	let mut out = Vec::with_capacity(items.len());
	for item in items {
		out.push(eval_filter(filter_name, item, sub, line)?);
	}
	Ok(TVal::List(out))
}

fn filter_select_reject<'a>(
	value: TVal<'a>,
	pos: &[TVal<'a>],
	keep_match: bool,
	line: usize,
) -> MdtResult<TVal<'a>> {
	let items = value.into_iter_items(line)?;
	let test_name = pos.first().and_then(TVal::as_str);
	let mut out = Vec::new();
	for item in items {
		let matched = match test_name {
			Some(t) => eval_test(t, &item, &pos[1..], line)?,
			None => item.is_truthy(),
		};
		if matched == keep_match {
			out.push(item);
		}
	}
	Ok(TVal::List(out))
}

// ---------------------------------------------------------------------------
// Tests (compact match dispatch)
// ---------------------------------------------------------------------------

#[allow(clippy::float_cmp)]
fn int_is_odd(v: &TVal<'_>) -> Option<bool> {
	match v {
		TVal::Int(i) => Some(i % 2 != 0),
		TVal::Float(x) => (x.fract() == 0.0).then(|| x % 2.0 != 0.0),
		_ => None,
	}
}

fn eval_test(name: &str, value: &TVal<'_>, pos: &[TVal<'_>], line: usize) -> MdtResult<bool> {
	let req_arg = || -> MdtResult<&TVal<'_>> {
		pos.first()
			.ok_or_else(|| render_err_named(line, "missing argument for test", name))
	};
	let cmp_op = match name {
		"eq" | "equalto" | "==" => Some(BinOp::Eq),
		"ne" | "!=" => Some(BinOp::Ne),
		"lt" | "lessthan" | "<" => Some(BinOp::Lt),
		"le" | "<=" => Some(BinOp::Le),
		"gt" | "greaterthan" | ">" => Some(BinOp::Gt),
		"ge" | ">=" => Some(BinOp::Ge),
		_ => None,
	};
	if let Some(op) = cmp_op {
		return Ok(eval_cmp(op, value, req_arg()?));
	}
	match name {
		"defined" => Ok(!value.is_undefined()),
		"undefined" => Ok(value.is_undefined()),
		"none" => Ok(value.is_null()),
		"safe" | "escaped" => Ok(value.is_safe()),
		"string" => Ok(value.is_string()),
		"number" => Ok(value.is_strict_number() || value.is_bool()),
		"integer" | "int" => Ok(matches!(value, TVal::Int(_))),
		"float" => Ok(matches!(value, TVal::Float(_))),
		"boolean" => Ok(value.is_bool()),
		"sequence" => Ok(value.is_undefined() || value.is_list()),
		"mapping" => Ok(value.is_map()),
		"iterable" => Ok(value.is_iterable()),
		"startingwith" | "endingwith" => {
			let pat = req_arg()?.to_display_string();
			let s = value.to_display_string();
			Ok(if name.starts_with('s') {
				s.starts_with(pat.as_str())
			} else {
				s.ends_with(pat.as_str())
			})
		}
		"in" => eval_in(value, req_arg()?, line),
		"odd" => Ok(int_is_odd(value) == Some(true)),
		"even" => Ok(int_is_odd(value) == Some(false)),
		"divisibleby" => {
			let other = req_arg()?;
			let to_f = |v: &TVal<'_>| {
				v.as_f64()
					.or_else(|| v.as_bool().map(|b| if b { 1.0 } else { 0.0 }))
			};
			let (Some(fa), Some(fb)) = (to_f(value), to_f(other)) else {
				return Ok(false);
			};
			if !other.is_truthy() {
				return Err(render_err(line, "division by zero"));
			}
			if let (Some(a), Some(b)) = (value.as_i64(), other.as_i64()) {
				return Ok(a.wrapping_rem(b) == 0);
			}
			#[allow(clippy::float_cmp)]
			Ok((fa % fb) == 0.0)
		}
		"true" => Ok(value.as_bool() == Some(true)),
		"false" => Ok(value.as_bool() == Some(false)),
		"lower" | "upper" => {
			let want_upper = name.starts_with('u');
			Ok(value.as_str().is_some_and(|s| {
				let mut has_lo = false;
				let mut has_up = false;
				for ch in s.chars() {
					has_lo |= ch.is_lowercase();
					has_up |= ch.is_uppercase();
				}
				if want_upper {
					has_up && !has_lo
				} else {
					has_lo && !has_up
				}
			}))
		}
		other => Err(render_err_named(line, "unknown test", other)),
	}
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
	use std::collections::HashMap;

	use serde_json::json;

	use super::render;
	use super::render_with_overlay;
	use super::undeclared_variables;
	use super::write_float;

	fn data_map(entries: Vec<(&str, serde_json::Value)>) -> HashMap<String, serde_json::Value> {
		entries
			.into_iter()
			.map(|(k, v)| (k.to_string(), v))
			.collect()
	}

	fn ok(tmpl: &str, data: &HashMap<String, serde_json::Value>) -> String {
		render(tmpl, data).unwrap_or_else(|e| panic!("render failed for `{tmpl}`: {e}"))
	}

	#[test]
	fn write_float_matches_precision_formatting_for_integral_values() {
		let integral = [
			0.0,
			-0.0,
			1.0,
			-1.0,
			42.0,
			-1234.0,
			1e15,
			9_007_199_254_740_992.0,
			-9_223_372_036_854_774_784.0,
			1e20,
		];
		for f in integral {
			let mut out = String::new();
			write_float(&mut out, f);
			assert_eq!(out, format!("{f:.1}"), "integral float {f:e}");
		}
		for f in [0.5, -2.25, 1.0e-7, 1234.5678, f64::NAN, f64::INFINITY] {
			let mut out = String::new();
			write_float(&mut out, f);
			assert_eq!(out, format!("{f}"), "non-integral float {f:e}");
		}
	}

	#[test]
	fn variables_dotted_paths_and_overlay() {
		let data = data_map(vec![(
			"pkg",
			json!({"name": "mdt", "version": "1.2.3", "flag": true, "count": 42, "ratio": 2.0}),
		)]);
		assert_eq!(ok("{{ pkg.name }}@{{ pkg.version }}", &data), "mdt@1.2.3");
		assert_eq!(
			ok("{{ pkg.flag }} {{ pkg.count }} {{ pkg.ratio }}", &data),
			"true 42 2.0"
		);
		assert_eq!(ok("{{ pkg.missing.deep }}", &data), "");
		let overlaid =
			render_with_overlay("{{ pkg.name }}:{{ crate }}", &data, &[("crate", "core")])
				.unwrap_or_else(|e| panic!("overlay render failed: {e}"));
		assert_eq!(overlaid, "mdt:core");
	}

	#[test]
	fn indexing_slicing_and_methods() {
		let data = data_map(vec![
			("items", json!(["a", "b", "c", "d"])),
			("word", json!("héllo")),
			("obj", json!({"x": 1, "y": 2})),
		]);
		assert_eq!(
			ok("{{ items[0] }} {{ items[-1] }} {{ items.2 }}", &data),
			"a d c"
		);
		assert_eq!(ok("{{ items[1:3] | join('-') }}", &data), "b-c");
		assert_eq!(ok("{{ items[::-1] | join(',') }}", &data), "d,c,b,a");
		assert_eq!(
			ok(
				"{{ word[1] }} {{ word[-1] }} {{ word[-2:] }} {{ word[::-1] }} {{ word[1:4:2] }} \
				 {{ word[3:0:-2] }}",
				&data
			),
			"é o lo olléh él lé"
		);
		assert_eq!(
			ok("{{ obj['x'] }} {{ obj.keys() | join(',') }}", &data),
			"1 x,y"
		);
		assert_eq!(ok("{{ obj.values() | join(',') }}", &data), "1,2");
		assert_eq!(
			ok(
				"{% for k, v in obj.items() %}{{ k }}={{ v }};{% endfor %}",
				&data
			),
			"x=1;y=2;"
		);
		assert_eq!(ok("{{ {'a': {'b': 1}}['a']['b'] }}", &data), "1");
		assert_eq!(
			ok(
				"{{ dict(b=2, a=1, b=3).items() | map('join', '=') | join(',') }}",
				&data
			),
			"a=1,b=3"
		);
	}

	#[test]
	fn conditionals_loops_set_and_raw() {
		let data = data_map(vec![
			("n", json!(2)),
			("items", json!(["a", "b", "c"])),
			("nums", json!([1, 2, 3, 4])),
			("empty", json!([])),
			("pairs", json!([["k1", "v1"], ["k2", "v2"]])),
			("map", json!({"a": 1, "b": 2})),
		]);
		assert_eq!(
			ok(
				"{% if n == 1 %}one{% elif n == 2 %}two{% else %}other{% endif %}",
				&data
			),
			"two"
		);
		assert_eq!(
			ok(
				"{% for x in items %}{{ loop.index }}/{{ loop.length }}:{{ loop.index0 }}:{{ \
				 loop.revindex }}:{{ loop.revindex0 }}:{{ loop.first }}:{{ loop.last }}:{{ \
				 loop.depth }}:{{ loop.depth0 }}:{{ loop.previtem }}:{{ loop.nextitem }}={{ x \
				 }}|{% endfor %}",
				&data
			),
			"1/3:0:3:2:true:false:1:0::b=a|2/3:1:2:1:false:false:1:0:a:c=b|3/3:2:1:0:false:true:1:\
			 0:b:=c|"
		);
		assert_eq!(
			ok("{% for x in nums if x > 2 %}{{ x }}{% endfor %}", &data),
			"34"
		);
		assert_eq!(
			ok("{% for x in empty %}item{% else %}none{% endfor %}", &data),
			"none"
		);
		assert_eq!(
			ok("{% for k, v in pairs %}{{ k }}:{{ v }} {% endfor %}", &data),
			"k1:v1 k2:v2 "
		);
		assert_eq!(
			ok("{% for k, v in map %}{{ k }}={{ v }} {% endfor %}", &data),
			"a=1 b=2 "
		);
		assert_eq!(
			ok(
				"{% set x = 10 %}{% if true %}{% set x = x + 5 %}{% endif %}{{ x }}",
				&data
			),
			"15"
		);
		assert_eq!(
			ok(
				"{% set greeting %}Hi {{ items[0] }}{% endset %}[{{ greeting }}]",
				&data
			),
			"[Hi a]"
		);
		assert_eq!(
			ok(
				"a  {%- raw -%}  {{ not_var }} {% if x %}  {%- endraw -%}  b",
				&data
			),
			"a{{ not_var }} {% if x %}b"
		);
	}

	#[test]
	fn whitespace_control_and_comments() {
		let data = data_map(vec![("v", json!("ok"))]);
		assert_eq!(ok("hello  {{- v -}}  world", &data), "hellookworld");
		assert_eq!(
			ok("a\n  {%- if true -%}\n  yes\n  {%- endif -%}\nb", &data),
			"ayesb"
		);
		assert_eq!(ok("hi  {#- ignored comment -#}  there", &data), "hithere");
		assert_eq!(ok("keep trailing\n", &data), "keep trailing\n");
	}

	#[test]
	fn expressions_operators_and_builtins() {
		let data = data_map(vec![("a", json!(7)), ("b", json!(2))]);
		assert_eq!(
			ok(
				"{{ a + b }} {{ a - b }} {{ a * b }} {{ a / b }} {{ a // b }} {{ a % b }} {{ 2 ** \
				 3 }}",
				&data
			),
			"9 5 14 3.5 3 1 8"
		);
		assert_eq!(ok("{{ -7 // 2 }} {{ -7 % 2 }}", &data), "-4 1");
		assert_eq!(ok("{{ 'v' ~ 1 ~ '.' ~ 2 }}", &data), "v1.2");
		assert_eq!(ok("{{ 'yes' if a > 5 else 'no' }}", &data), "yes");
		assert_eq!(
			ok(
				"{{ '' or 'fallback' }} {{ 'a' and 'b' }} {{ not false }}",
				&data
			),
			"fallback b true"
		);
		assert_eq!(
			ok("{{ 2 in [1, 2] }} {{ 3 not in [1, 2] }}", &data),
			"true true"
		);
		assert_eq!(
			ok(
				"{{ range(1, 6, 2) | join(',') }} {{ range(5, 0, -2) | join(',') }}",
				&data
			),
			"1,3,5 5,3,1"
		);
		assert_eq!(ok("{{ dict(a=1, b=2)['b'] }}", &data), "2");
	}

	#[test]
	fn filters_and_tests() {
		let data = data_map(vec![
			("s", json!("  hello world  ")),
			("html", json!("<b>a & 'b'</b>")),
			("nums", json!([3, 1, 2, 1])),
			("users", json!([{"name": "Bob"}, {"name": "Alice"}])),
			("obj", json!({"a": 1, "b": 2})),
		]);
		assert_eq!(ok("{{ s | trim | upper }}", &data), "HELLO WORLD");
		assert_eq!(ok("{{ 'HELLO' | lower | capitalize }}", &data), "Hello");
		assert_eq!(ok("{{ 'hello world' | title }}", &data), "Hello World");
		assert_eq!(ok("{{ 'a.b.c' | replace('.', '-') }}", &data), "a-b-c");
		assert_eq!(
			ok("{{ 'a,b,c' | split(',') | reverse | join(':') }}", &data),
			"c:b:a"
		);
		assert_eq!(
			ok("{{ '  a   b  c ' | split(none, 1) | join('|') }}", &data),
			"a|b  c "
		);
		assert_eq!(
			ok(
				"{{ nums | length }} {{ nums | count }} {{ nums | first }} {{ nums | last }}",
				&data
			),
			"4 4 3 1"
		);
		assert_eq!(
			ok(
				"{{ missing | default('x') }} {{ '' | d('y', true) }}",
				&data
			),
			"x y"
		);
		assert_eq!(ok("{{ nums | sort | unique | join(',') }}", &data), "1,2,3");
		assert_eq!(
			ok("{{ nums | sort(reverse=true) | join(',') }}", &data),
			"3,2,1,1"
		);
		assert_eq!(
			ok(
				"{{ users | sort(attribute='name') | map(attribute='name') | map('upper') | \
				 join(',') }}",
				&data
			),
			"ALICE,BOB"
		);
		assert_eq!(
			ok(
				"{{ nums | select('odd') | join(',') }} {{ [0, 1, '', 'a'] | select | join(',') }}",
				&data
			),
			"3,1,1 1,a"
		);
		assert_eq!(
			ok(
				"{{ nums | reject('eq', 1) | join(',') }} {{ [0, 1] | reject | join(',') }}",
				&data
			),
			"3,2 0"
		);
		assert_eq!(
			ok(
				"{{ '-5' | int | abs }} {{ '2.56' | float | round(1) }} {{ 1 | string }} {{ 0 | \
				 bool }}",
				&data
			),
			"5 2.6 1 false"
		);
		assert_eq!(ok("{{ 'ab' | list | join('-') }}", &data), "a-b");
		assert_eq!(
			ok(
				"{% for k, v in obj | items %}{{ k }}{{ v }}{% endfor %}",
				&data
			),
			"a1b2"
		);
		assert_eq!(ok("{{ 'a\nb' | indent(2) }}", &data), "a\n  b");
		assert_eq!(
			ok("{{ html | escape }} {{ html | safe is safe }}", &data),
			"&lt;b&gt;a &amp; &#x27;b&#x27;&lt;/b&gt; true"
		);
		assert_eq!(ok("{{ [1, 2] | tojson }}", &data), "[1,2]");
		assert_eq!(
			ok("{{ {'a': [1, true]} | tojson(indent=true) }}", &data),
			"{\n  \"a\": [\n    1,\n    true\n  ]\n}"
		);
		assert_eq!(
			ok(
				"{{ 4 is even }} {{ 3 is odd }} {{ 6 is divisibleby 3 }} {{ 'abc' is lower }} {{ \
				 'ABC' is upper }} {{ 'hi' is startingwith('h') }} {{ 'hi' is endingwith('i') }} \
				 {{ missing is undefined }} {{ s is defined }} {{ none is none }} {{ 'x' is \
				 string }} {{ 1 is integer }} {{ 1.5 is float }} {{ 1 is number }} {{ true is \
				 boolean }} {{ true is true }} {{ false is false }} {{ nums is sequence }} {{ obj \
				 is mapping }} {{ nums is iterable }} {{ 2 is == 2 }} {{ 1 is not == 2 }}",
				&data
			),
			"true true true true true true true true true true true true true true true true true \
			 true true true true true"
		);
	}

	#[test]
	fn undeclared_variables_tracks_scopes_and_paths() {
		let vars = undeclared_variables(
			"{% set local = a.b %}{% for item in items %}{{ loop.index }} {{ item.name }} {{ \
			 local }} {{ other.x }}{% endfor %}",
		)
		.unwrap_or_else(|e| panic!("undeclared failed: {e}"));
		assert_eq!(vars, vec!["a.b", "items", "other.x"]);

		let simple = undeclared_variables("{{ pkg.name }} {{ pkg.version }} {{ pkg.name }}")
			.unwrap_or_else(|e| panic!("simple undeclared failed: {e}"));
		assert_eq!(simple, vec!["pkg.name", "pkg.version"]);
	}

	#[test]
	fn syntax_and_filter_errors_report_line() {
		let data = data_map(vec![("v", json!("ok"))]);
		let err = render("\n\n{{ v \n\n", &data).unwrap_err();
		let msg = err.to_string();
		assert!(msg.contains("syntax error:"), "got: {msg}");
		assert!(msg.contains("(template line 3)"), "got: {msg}");

		assert!(render("{{ v | }}", &data).is_err());
		assert!(render("{{ v | no_such_filter }}", &data).is_err());
		assert!(render("{{ v is no_such_test }}", &data).is_err());
		assert!(render("{% if true %}unclosed", &data).is_err());
		assert!(render("{% for x in [1] %}unclosed", &data).is_err());
		assert!(render("{% raw %}unclosed", &data).is_err());
	}
}
