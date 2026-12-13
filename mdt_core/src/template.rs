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
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt::Write as _;

use crate::MdtError;
use crate::MdtResult;

const MAX_DEPTH: usize = 64;
const MAX_RANGE_LEN: usize = 100_000;
const MAX_REPEAT_BYTES: usize = 10 * 1024 * 1024;

type EvalCallArgs<'a> = (Vec<TVal<'a>>, Vec<(String, TVal<'a>)>);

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
		&& rest
			.iter()
			.all(|&b| b.is_ascii_alphanumeric() || b == b'_')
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

#[allow(clippy::float_cmp)]
fn write_float(out: &mut String, f: f64) {
	if f.is_finite() && f.fract() == 0.0 {
		let _ = write!(out, "{f:.1}");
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
					if let Some((_, arg)) = overlay.iter().rfind(|(param, _)| *param == root) {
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
							if n.as_i64().is_some() || n.as_u64().is_some() {
								let _ = write!(out, "{n}");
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

fn try_collect_simple_template_paths(content: &str) -> Option<Vec<&str>> {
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
				paths.push(path);
				scan = close_idx + 2;
			}
			_ => scan = idx + 1,
		}
	}

	paths.sort_unstable();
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
	content: &str,
	data: &'a HashMap<String, serde_json::Value>,
	overlay: &[(&'a str, &'a str)],
) -> MdtResult<String> {
	let chunks = scan_chunks(content)?;
	let mut parser = TemplateParser::new(&chunks);
	let ast = parser.parse_root()?;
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
		return Ok(paths.into_iter().map(str::to_string).collect());
	}
	undeclared_variables_full(content)
}

#[cold]
#[inline(never)]
fn undeclared_variables_full(content: &str) -> MdtResult<Vec<String>> {
	let chunks = scan_chunks(content)?;
	let mut parser = TemplateParser::new(&chunks);
	let ast = parser.parse_root()?;
	let mut collector = UndeclaredCollector {
		scopes: vec![Vec::new()],
		found: Vec::new(),
	};
	collector.visit_stmts(&ast);
	collector.found.sort_unstable();
	collector.found.dedup();
	Ok(collector.found)
}

// ---------------------------------------------------------------------------
// Cold, non-generic error constructors (minimizes `.text` size)
// ---------------------------------------------------------------------------

#[cold]
#[inline(never)]
fn syntax_err(line: usize, detail: &str) -> MdtError {
	MdtError::TemplateRender(format!("syntax error: {detail} (template line {line})"))
}

#[cold]
#[inline(never)]
fn syntax_err_named(line: usize, prefix: &str, name: &str) -> MdtError {
	MdtError::TemplateRender(format!(
		"syntax error: {prefix} `{name}` (template line {line})"
	))
}

#[cold]
#[inline(never)]
fn render_err(line: usize, detail: &str) -> MdtError {
	MdtError::TemplateRender(format!("{detail} (template line {line})"))
}

#[cold]
#[inline(never)]
fn render_err_named(line: usize, prefix: &str, name: &str) -> MdtError {
	MdtError::TemplateRender(format!("{prefix} `{name}` (template line {line})"))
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
		if close_first == b'}' { "}}" } else { "%}" },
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
			let rest = &src[cursor..];
			let after_ws = cursor + (rest.len() - rest.trim_start().len());
			if src[after_ws..].starts_with("endraw") {
				let after_kw = after_ws + 6;
				let tail = &src[after_kw..];
				let close_pos = after_kw + (tail.len() - tail.trim_start().len());
				if src[close_pos..].starts_with("-%}") {
					return Ok((idx, close_pos + 3, trim_left, true));
				}
				if src[close_pos..].starts_with("%}") {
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
		if !matches!(second, b'{' | b'%' | b'#') {
			scan = open_idx + 1;
			continue;
		}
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

		let mut pos;
		match second {
			b'#' => {
				let mut i = body_start;
				let mut found = None;
				while i < bytes.len() {
					if bytes[i] == b'-'
						&& bytes.get(i + 1) == Some(&b'#')
						&& bytes.get(i + 2) == Some(&b'}')
					{
						found = Some((i + 3, true));
						break;
					}
					if bytes[i] == b'#' && bytes.get(i + 1) == Some(&b'}') {
						found = Some((i + 2, false));
						break;
					}
					i += 1;
				}
				let Some((after_close, trim_right)) = found else {
					return Err(syntax_err(open_line, "unclosed comment, expected `#}`"));
				};
				line += count_newlines(&src[open_idx..after_close]);
				pos = after_close;
				if trim_right {
					skip_leading_ws(src, &mut pos, &mut line);
				}
			}
			b'{' => {
				let (body_end, after_close, trim_right) =
					find_tag_close(src, body_start, b'}', open_line)?;
				chunks.push(Chunk::Expr {
					body: &src[body_start..body_end],
					line: open_line,
				});
				line += count_newlines(&src[open_idx..after_close]);
				pos = after_close;
				if trim_right {
					skip_leading_ws(src, &mut pos, &mut line);
				}
			}
			b'%' => {
				let (body_end, after_close, trim_right) =
					find_tag_close(src, body_start, b'%', open_line)?;
				let body = &src[body_start..body_end];
				line += count_newlines(&src[open_idx..after_close]);
				pos = after_close;
				if body.trim() == "raw" {
					if trim_right {
						skip_leading_ws(src, &mut pos, &mut line);
					}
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
					if trim_right {
						skip_leading_ws(src, &mut pos, &mut line);
					}
				}
			}
			_ => unreachable!(),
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

#[derive(Debug, Clone, PartialEq)]
enum TokKind {
	Ident(String),
	Str(String),
	Int(i64),
	Float(f64),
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

#[derive(Debug, Clone)]
struct Tok {
	kind: TokKind,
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
					let hex = src
						.get(i + 1..i + 5)
						.ok_or_else(|| syntax_err(*line, "invalid `\\u` escape"))?;
					let code = u32::from_str_radix(hex, 16)
						.map_err(|_| syntax_err_named(*line, "invalid unicode escape", hex))?;
					let ch = char::from_u32(code)
						.ok_or_else(|| syntax_err_named(*line, "invalid unicode scalar", hex))?;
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

fn lex_number(src: &str, start: usize, line: usize) -> MdtResult<(TokKind, usize)> {
	let bytes = src.as_bytes();
	let mut i = start;
	let mut is_float = false;

	while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
		i += 1;
	}
	if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
		is_float = true;
		i += 1;
		while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
			i += 1;
		}
	}
	if matches!(bytes.get(i), Some(b'e' | b'E')) {
		let mut exp_i = i + 1;
		if matches!(bytes.get(exp_i), Some(b'+' | b'-')) {
			exp_i += 1;
		}
		if bytes.get(exp_i).is_some_and(u8::is_ascii_digit) {
			is_float = true;
			i = exp_i;
			while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
				i += 1;
			}
		}
	}

	let raw = &src[start..i];
	let cleaned: Cow<'_, str> = if raw.contains('_') {
		Cow::Owned(raw.replace('_', ""))
	} else {
		Cow::Borrowed(raw)
	};
	if is_float {
		let val = cleaned
			.parse::<f64>()
			.map_err(|_| syntax_err_named(line, "invalid float literal", raw))?;
		Ok((TokKind::Float(val), i))
	} else if let Ok(val) = cleaned.parse::<i64>() {
		Ok((TokKind::Int(val), i))
	} else {
		let val = cleaned
			.parse::<f64>()
			.map_err(|_| syntax_err_named(line, "invalid integer literal", raw))?;
		Ok((TokKind::Float(val), i))
	}
}

fn lex_expr(src: &str, start_line: usize) -> MdtResult<Vec<Tok>> {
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
				kind: TokKind::Ident(src[start..i].to_string()),
				line,
			});
			continue;
		}
		let next_b = bytes.get(i + 1).copied();
		let (kind, adv) = match (b, next_b) {
			(b'=', Some(b'=')) => (TokKind::Eq, 2),
			(b'!', Some(b'=')) => (TokKind::Ne, 2),
			(b'<', Some(b'=')) => (TokKind::Le, 2),
			(b'>', Some(b'=')) => (TokKind::Ge, 2),
			(b'*', Some(b'*')) => (TokKind::StarStar, 2),
			(b'/', Some(b'/')) => (TokKind::SlashSlash, 2),
			(b'=', _) => (TokKind::Assign, 1),
			(b'<', _) => (TokKind::Lt, 1),
			(b'>', _) => (TokKind::Gt, 1),
			(b'.', _) => (TokKind::Dot, 1),
			(b',', _) => (TokKind::Comma, 1),
			(b':', _) => (TokKind::Colon, 1),
			(b'|', _) => (TokKind::Pipe, 1),
			(b'~', _) => (TokKind::Tilde, 1),
			(b'(', _) => (TokKind::LParen, 1),
			(b')', _) => (TokKind::RParen, 1),
			(b'[', _) => (TokKind::LBracket, 1),
			(b']', _) => (TokKind::RBracket, 1),
			(b'{', _) => (TokKind::LBrace, 1),
			(b'}', _) => (TokKind::RBrace, 1),
			(b'+', _) => (TokKind::Plus, 1),
			(b'-', _) => (TokKind::Minus, 1),
			(b'*', _) => (TokKind::Star, 1),
			(b'/', _) => (TokKind::Slash, 1),
			(b'%', _) => (TokKind::Percent, 1),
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
		tokens.push(Tok { kind, line });
		i += adv;
	}

	tokens.push(Tok {
		kind: TokKind::Eof,
		line,
	});
	Ok(tokens)
}

// ---------------------------------------------------------------------------
// AST
// ---------------------------------------------------------------------------

enum Stmt<'a> {
	Text(&'a str),
	Expr(Box<Expr>),
	If(Box<IfStmt<'a>>),
	For(Box<ForStmt<'a>>),
	Set(Box<SetStmt<'a>>),
}

struct IfStmt<'a> {
	branches: Vec<(Expr, Vec<Stmt<'a>>)>,
	else_body: Vec<Stmt<'a>>,
}

struct ForStmt<'a> {
	targets: Vec<String>,
	iter: Expr,
	filter: Option<Expr>,
	body: Vec<Stmt<'a>>,
	else_body: Vec<Stmt<'a>>,
	line: usize,
}

enum SetValue<'a> {
	Expr(Expr),
	Block(Vec<Stmt<'a>>),
}

struct SetStmt<'a> {
	targets: Vec<String>,
	value: SetValue<'a>,
	line: usize,
}

#[derive(Debug, Clone, Copy)]
enum UnaryOp {
	Neg,
	Pos,
	Not,
}

#[derive(Debug, Clone, Copy)]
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
}

#[derive(Debug, Clone)]
struct CallArgs {
	pos: Vec<Expr>,
	kw: Vec<(String, Expr)>,
}

#[derive(Debug, Clone)]
struct BinaryExpr {
	op: BinOp,
	left: Expr,
	right: Expr,
	line: usize,
}

#[derive(Debug, Clone)]
struct TernaryExpr {
	cond: Expr,
	then_expr: Expr,
	else_expr: Option<Expr>,
}

#[derive(Debug, Clone)]
struct SliceExpr {
	target: Expr,
	start: Option<Expr>,
	stop: Option<Expr>,
	step: Option<Expr>,
	line: usize,
}

#[derive(Debug, Clone)]
struct FilterExpr {
	target: Expr,
	name: String,
	args: CallArgs,
	line: usize,
}

#[derive(Debug, Clone)]
struct TestExpr {
	target: Expr,
	name: String,
	negated: bool,
	args: CallArgs,
	line: usize,
}

#[derive(Debug, Clone)]
struct CallExpr {
	name: String,
	args: CallArgs,
	line: usize,
}

#[derive(Debug, Clone)]
struct MethodCallExpr {
	target: Expr,
	method: String,
	args: CallArgs,
	line: usize,
}

#[derive(Debug, Clone)]
enum Expr {
	Null,
	Bool(bool),
	Int(i64),
	Float(f64),
	Str(String),
	Var(String),
	List(Vec<Expr>),
	Dict(Vec<(Expr, Expr)>),
	Unary {
		op: UnaryOp,
		expr: Box<Expr>,
		line: usize,
	},
	Binary(Box<BinaryExpr>),
	Ternary(Box<TernaryExpr>),
	Attr(Box<(Expr, String)>),
	Index(Box<(Expr, Expr)>),
	Slice(Box<SliceExpr>),
	Filter(Box<FilterExpr>),
	Test(Box<TestExpr>),
	Call(Box<CallExpr>),
	MethodCall(Box<MethodCallExpr>),
}

// ---------------------------------------------------------------------------
// Expression parser (precedence climbing)
// ---------------------------------------------------------------------------

struct ExprParser {
	tokens: Vec<Tok>,
	pos: usize,
}

impl ExprParser {
	fn new(tokens: Vec<Tok>) -> Self {
		Self { tokens, pos: 0 }
	}

	fn peek(&self) -> &Tok {
		&self.tokens[self.pos]
	}

	fn peek_at(&self, offset: usize) -> Option<&Tok> {
		self.tokens.get(self.pos + offset)
	}

	fn bump(&mut self) -> &Tok {
		let tok = &self.tokens[self.pos];
		if self.pos + 1 < self.tokens.len() {
			self.pos += 1;
		}
		tok
	}

	fn is_kw(&self, kw: &str) -> bool {
		matches!(&self.peek().kind, TokKind::Ident(s) if s == kw)
	}

	fn eat_kw(&mut self, kw: &str) -> bool {
		if self.is_kw(kw) {
			self.bump();
			true
		} else {
			false
		}
	}

	fn expect_eof(&self) -> MdtResult<()> {
		if self.peek().kind == TokKind::Eof {
			Ok(())
		} else {
			Err(syntax_err(
				self.peek().line,
				"unexpected trailing token in expression",
			))
		}
	}

	fn parse_expr(&mut self, depth: usize) -> MdtResult<Expr> {
		if depth > MAX_DEPTH {
			return Err(syntax_err(
				self.peek().line,
				"maximum expression nesting depth exceeded",
			));
		}
		let expr = self.parse_binop(1, depth)?;
		if self.eat_kw("if") {
			let cond = self.parse_binop(1, depth + 1)?;
			let else_expr = if self.eat_kw("else") {
				Some(self.parse_expr(depth + 1)?)
			} else {
				None
			};
			Ok(Expr::Ternary(Box::new(TernaryExpr {
				cond,
				then_expr: expr,
				else_expr,
			})))
		} else {
			Ok(expr)
		}
	}

	fn peek_binop(&self) -> Option<(u8, BinOp, usize)> {
		match &self.peek().kind {
			TokKind::Ident(s) if s == "or" => Some((1, BinOp::Or, 1)),
			TokKind::Ident(s) if s == "and" => Some((2, BinOp::And, 1)),
			TokKind::Eq => Some((3, BinOp::Eq, 1)),
			TokKind::Ne => Some((3, BinOp::Ne, 1)),
			TokKind::Lt => Some((3, BinOp::Lt, 1)),
			TokKind::Le => Some((3, BinOp::Le, 1)),
			TokKind::Gt => Some((3, BinOp::Gt, 1)),
			TokKind::Ge => Some((3, BinOp::Ge, 1)),
			TokKind::Ident(s) if s == "in" => Some((3, BinOp::In, 1)),
			TokKind::Ident(s)
				if s == "not"
					&& matches!(
						self.peek_at(1).map(|t| &t.kind),
						Some(TokKind::Ident(n)) if n == "in"
					) =>
			{
				Some((3, BinOp::NotIn, 2))
			}
			TokKind::Tilde => Some((4, BinOp::Concat, 1)),
			TokKind::Plus => Some((5, BinOp::Add, 1)),
			TokKind::Minus => Some((5, BinOp::Sub, 1)),
			TokKind::Star => Some((6, BinOp::Mul, 1)),
			TokKind::Slash => Some((6, BinOp::Div, 1)),
			TokKind::SlashSlash => Some((6, BinOp::FloorDiv, 1)),
			TokKind::Percent => Some((6, BinOp::Mod, 1)),
			_ => None,
		}
	}

	fn parse_binop(&mut self, min_prec: u8, depth: usize) -> MdtResult<Expr> {
		if depth > MAX_DEPTH {
			return Err(syntax_err(
				self.peek().line,
				"maximum expression nesting depth exceeded",
			));
		}
		let mut left = if min_prec <= 3 && self.is_kw("not") {
			let line = self.bump().line;
			let expr = self.parse_binop(3, depth + 1)?;
			Expr::Unary {
				op: UnaryOp::Not,
				expr: Box::new(expr),
				line,
			}
		} else {
			self.parse_filter(depth)?
		};

		loop {
			if min_prec <= 3 && self.eat_kw("is") {
				let negated = self.eat_kw("not");
				let (name, test_line) = self.parse_test_name()?;
				let args = if self.peek().kind == TokKind::LParen {
					self.parse_call_args(depth + 1)?
				} else if self.can_start_test_arg() {
					CallArgs {
						pos: vec![self.parse_binop(4, depth + 1)?],
						kw: Vec::new(),
					}
				} else {
					CallArgs {
						pos: Vec::new(),
						kw: Vec::new(),
					}
				};
				left = Expr::Test(Box::new(TestExpr {
					target: left,
					name,
					negated,
					args,
					line: test_line,
				}));
				continue;
			}

			let Some((prec, op, consume)) = self.peek_binop() else {
				break;
			};
			if prec < min_prec {
				break;
			}
			let line = self.peek().line;
			for _ in 0..consume {
				self.bump();
			}
			let right = self.parse_binop(prec + 1, depth)?;
			left = Expr::Binary(Box::new(BinaryExpr {
				op,
				left,
				right,
				line,
			}));
		}
		Ok(left)
	}

	fn parse_test_name(&mut self) -> MdtResult<(String, usize)> {
		let tok = self.bump().clone();
		let name = match tok.kind {
			TokKind::Ident(s) => s,
			TokKind::Eq => "==".to_string(),
			TokKind::Ne => "!=".to_string(),
			TokKind::Lt => "<".to_string(),
			TokKind::Le => "<=".to_string(),
			TokKind::Gt => ">".to_string(),
			TokKind::Ge => ">=".to_string(),
			_ => return Err(syntax_err(tok.line, "expected test name after `is`")),
		};
		Ok((name, tok.line))
	}

	fn can_start_test_arg(&self) -> bool {
		match &self.peek().kind {
			TokKind::Str(_)
			| TokKind::Int(_)
			| TokKind::Float(_)
			| TokKind::LParen
			| TokKind::LBracket
			| TokKind::LBrace
			| TokKind::Minus
			| TokKind::Plus => true,
			TokKind::Ident(s) => {
				!matches!(
					s.as_str(),
					"and" | "or" | "if" | "else" | "elif" | "in" | "not" | "is"
				)
			}
			_ => false,
		}
	}

	fn parse_filter(&mut self, depth: usize) -> MdtResult<Expr> {
		let mut expr = self.parse_unary(depth)?;
		while self.peek().kind == TokKind::Pipe {
			let pipe_line = self.bump().line;
			let TokKind::Ident(name) = self.bump().kind.clone() else {
				return Err(syntax_err(pipe_line, "expected filter name after `|`"));
			};
			let args = if self.peek().kind == TokKind::LParen {
				self.parse_call_args(depth + 1)?
			} else {
				CallArgs {
					pos: Vec::new(),
					kw: Vec::new(),
				}
			};
			expr = Expr::Filter(Box::new(FilterExpr {
				target: expr,
				name,
				args,
				line: pipe_line,
			}));
		}
		Ok(expr)
	}

	fn parse_unary(&mut self, depth: usize) -> MdtResult<Expr> {
		if depth > MAX_DEPTH {
			return Err(syntax_err(
				self.peek().line,
				"maximum expression nesting depth exceeded",
			));
		}
		let op = match self.peek().kind {
			TokKind::Minus => UnaryOp::Neg,
			TokKind::Plus => UnaryOp::Pos,
			_ => return self.parse_pow(depth),
		};
		let line = self.bump().line;
		let expr = self.parse_unary(depth + 1)?;
		Ok(Expr::Unary {
			op,
			expr: Box::new(expr),
			line,
		})
	}

	fn parse_pow(&mut self, depth: usize) -> MdtResult<Expr> {
		let left = self.parse_postfix(depth)?;
		if self.peek().kind == TokKind::StarStar {
			let line = self.bump().line;
			let right = self.parse_unary(depth + 1)?;
			Ok(Expr::Binary(Box::new(BinaryExpr {
				op: BinOp::Pow,
				left,
				right,
				line,
			})))
		} else {
			Ok(left)
		}
	}

	#[allow(clippy::similar_names)]
	fn parse_postfix(&mut self, depth: usize) -> MdtResult<Expr> {
		let mut expr = self.parse_primary(depth)?;
		loop {
			match self.peek().kind {
				TokKind::Dot => {
					let dot_line = self.bump().line;
					let attr = match self.bump().kind.clone() {
						TokKind::Ident(s) => s,
						TokKind::Int(i) if i >= 0 => i.to_string(),
						_ => {
							return Err(syntax_err(dot_line, "expected attribute name after `.`"));
						}
					};
					if self.peek().kind == TokKind::LParen {
						let args = self.parse_call_args(depth + 1)?;
						expr = Expr::MethodCall(Box::new(MethodCallExpr {
							target: expr,
							method: attr,
							args,
							line: dot_line,
						}));
					} else {
						expr = Expr::Attr(Box::new((expr, attr)));
					}
				}
				TokKind::LBracket => {
					let line = self.bump().line;
					expr = self.parse_subscript_or_slice(expr, line, depth + 1)?;
				}
				_ => break,
			}
		}
		Ok(expr)
	}

	#[allow(clippy::similar_names)]
	fn parse_subscript_or_slice(
		&mut self,
		target: Expr,
		line: usize,
		depth: usize,
	) -> MdtResult<Expr> {
		let start = if self.peek().kind == TokKind::Colon {
			None
		} else {
			Some(self.parse_expr(depth)?)
		};
		if self.peek().kind == TokKind::Colon {
			self.bump();
			let stop = if matches!(self.peek().kind, TokKind::Colon | TokKind::RBracket) {
				None
			} else {
				Some(self.parse_expr(depth)?)
			};
			let step = if self.peek().kind == TokKind::Colon {
				self.bump();
				if self.peek().kind == TokKind::RBracket {
					None
				} else {
					Some(self.parse_expr(depth)?)
				}
			} else {
				None
			};
			if self.peek().kind != TokKind::RBracket {
				return Err(syntax_err(self.peek().line, "expected `]` to close slice"));
			}
			self.bump();
			Ok(Expr::Slice(Box::new(SliceExpr {
				target,
				start,
				stop,
				step,
				line,
			})))
		} else {
			if self.peek().kind != TokKind::RBracket {
				return Err(syntax_err(
					self.peek().line,
					"expected `]` to close subscript",
				));
			}
			self.bump();
			let Some(index) = start else {
				return Err(syntax_err(line, "empty subscript `[]`"));
			};
			Ok(Expr::Index(Box::new((target, index))))
		}
	}

	fn parse_call_args(&mut self, depth: usize) -> MdtResult<CallArgs> {
		let open_line = self.bump().line;
		let mut pos = Vec::new();
		let mut kw = Vec::new();
		while self.peek().kind != TokKind::RParen {
			if self.peek().kind == TokKind::Eof {
				return Err(syntax_err(open_line, "unclosed `(` in call arguments"));
			}
			let is_kwarg = matches!(
				(&self.peek().kind, self.peek_at(1).map(|t| &t.kind)),
				(TokKind::Ident(_), Some(TokKind::Assign))
			);
			if is_kwarg {
				let TokKind::Ident(key) = self.bump().kind.clone() else {
					unreachable!();
				};
				self.bump();
				kw.push((key, self.parse_expr(depth)?));
			} else {
				if !kw.is_empty() {
					return Err(syntax_err(
						self.peek().line,
						"positional argument cannot follow keyword argument",
					));
				}
				pos.push(self.parse_expr(depth)?);
			}
			if self.peek().kind == TokKind::Comma {
				self.bump();
			} else {
				break;
			}
		}
		if self.peek().kind != TokKind::RParen {
			return Err(syntax_err(self.peek().line, "expected `)` after arguments"));
		}
		self.bump();
		Ok(CallArgs { pos, kw })
	}

	fn parse_primary(&mut self, depth: usize) -> MdtResult<Expr> {
		let tok = self.bump().clone();
		match tok.kind {
			TokKind::Str(s) => Ok(Expr::Str(s)),
			TokKind::Int(i) => Ok(Expr::Int(i)),
			TokKind::Float(f) => Ok(Expr::Float(f)),
			TokKind::Ident(s) => {
				match s.as_str() {
					"true" | "True" => Ok(Expr::Bool(true)),
					"false" | "False" => Ok(Expr::Bool(false)),
					"none" | "None" => Ok(Expr::Null),
					_ if self.peek().kind == TokKind::LParen => {
						let args = self.parse_call_args(depth + 1)?;
						Ok(Expr::Call(Box::new(CallExpr {
							name: s,
							args,
							line: tok.line,
						})))
					}
					_ => Ok(Expr::Var(s)),
				}
			}
			TokKind::LParen => {
				if self.peek().kind == TokKind::RParen {
					self.bump();
					return Ok(Expr::List(Vec::new()));
				}
				let first = self.parse_expr(depth + 1)?;
				if self.peek().kind == TokKind::Comma {
					let mut items = vec![first];
					while self.peek().kind == TokKind::Comma {
						self.bump();
						if self.peek().kind == TokKind::RParen {
							break;
						}
						items.push(self.parse_expr(depth + 1)?);
					}
					if self.peek().kind != TokKind::RParen {
						return Err(syntax_err(self.peek().line, "expected `)` to close tuple"));
					}
					self.bump();
					Ok(Expr::List(items))
				} else {
					if self.peek().kind != TokKind::RParen {
						return Err(syntax_err(self.peek().line, "expected `)`"));
					}
					self.bump();
					Ok(first)
				}
			}
			TokKind::LBracket => {
				let mut items = Vec::new();
				while self.peek().kind != TokKind::RBracket {
					if self.peek().kind == TokKind::Eof {
						return Err(syntax_err(tok.line, "unclosed `[` in list literal"));
					}
					items.push(self.parse_expr(depth + 1)?);
					if self.peek().kind == TokKind::Comma {
						self.bump();
					} else {
						break;
					}
				}
				if self.peek().kind != TokKind::RBracket {
					return Err(syntax_err(self.peek().line, "expected `]` to close list"));
				}
				self.bump();
				Ok(Expr::List(items))
			}
			TokKind::LBrace => {
				let mut entries = Vec::new();
				while self.peek().kind != TokKind::RBrace {
					if self.peek().kind == TokKind::Eof {
						return Err(syntax_err(tok.line, "unclosed `{` in dict literal"));
					}
					let key = self.parse_expr(depth + 1)?;
					if self.peek().kind != TokKind::Colon {
						return Err(syntax_err(self.peek().line, "expected `:` in dict literal"));
					}
					self.bump();
					entries.push((key, self.parse_expr(depth + 1)?));
					if self.peek().kind == TokKind::Comma {
						self.bump();
					} else {
						break;
					}
				}
				if self.peek().kind != TokKind::RBrace {
					return Err(syntax_err(self.peek().line, "expected `}` to close dict"));
				}
				self.bump();
				Ok(Expr::Dict(entries))
			}
			TokKind::Eof => Err(syntax_err(tok.line, "unexpected end of expression")),
			_ => Err(syntax_err(tok.line, "unexpected token in expression")),
		}
	}
}

// ---------------------------------------------------------------------------
// Statement / template block parser
// ---------------------------------------------------------------------------

enum StopTag {
	Eof,
	Elif(Box<Expr>),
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
		let (stmts, _) = self.parse_block(BlockMode::Root, 0)?;
		Ok(stmts)
	}

	fn parse_block(&mut self, mode: BlockMode, depth: usize) -> MdtResult<(Vec<Stmt<'a>>, StopTag)> {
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
					let expr = ep.parse_expr(0)?;
					ep.expect_eof()?;
					stmts.push(Stmt::Expr(Box::new(expr)));
				}
				Chunk::Stmt { body, line } => {
					let mut ep = ExprParser::new(lex_expr(body, line)?);
					let TokKind::Ident(tag) = ep.bump().kind.clone() else {
						return Err(syntax_err(line, "expected statement tag name"));
					};
					match tag.as_str() {
						"if" => {
							let cond = ep.parse_expr(0)?;
							ep.expect_eof()?;
							stmts.push(Stmt::If(Box::new(self.parse_if(cond, line, depth + 1)?)));
						}
						"elif" => {
							if mode != BlockMode::If {
								return Err(syntax_err(line, "unexpected `elif` tag"));
							}
							let cond = ep.parse_expr(0)?;
							ep.expect_eof()?;
							return Ok((stmts, StopTag::Elif(Box::new(cond))));
						}
						"else" => {
							if !matches!(mode, BlockMode::If | BlockMode::For) {
								return Err(syntax_err(line, "unexpected `else` tag"));
							}
							ep.expect_eof()?;
							return Ok((stmts, StopTag::Else));
						}
						"endif" => {
							if !matches!(mode, BlockMode::If | BlockMode::IfElse) {
								return Err(syntax_err(line, "unexpected `endif` tag"));
							}
							ep.expect_eof()?;
							return Ok((stmts, StopTag::EndIf));
						}
						"for" => {
							let stmt = self.parse_for(&mut ep, line, depth + 1)?;
							stmts.push(Stmt::For(Box::new(stmt)));
						}
						"endfor" => {
							if !matches!(mode, BlockMode::For | BlockMode::ForElse) {
								return Err(syntax_err(line, "unexpected `endfor` tag"));
							}
							ep.expect_eof()?;
							return Ok((stmts, StopTag::EndFor));
						}
						"set" => {
							let stmt = self.parse_set(&mut ep, line, depth + 1)?;
							stmts.push(Stmt::Set(Box::new(stmt)));
						}
						"endset" => {
							if mode != BlockMode::Set {
								return Err(syntax_err(line, "unexpected `endset` tag"));
							}
							ep.expect_eof()?;
							return Ok((stmts, StopTag::EndSet));
						}
						other => return Err(syntax_err_named(line, "unknown tag", other)),
					}
				}
			}
		}

		Ok((stmts, StopTag::Eof))
	}

	fn parse_if(&mut self, mut cond: Expr, if_line: usize, depth: usize) -> MdtResult<IfStmt<'a>> {
		let mut branches = Vec::new();
		let mut else_body = Vec::new();
		loop {
			let (body, stop) = self.parse_block(BlockMode::If, depth)?;
			branches.push((cond, body));
			match stop {
				StopTag::Elif(next) => cond = *next,
				StopTag::Else => {
					let (eb, end_stop) = self.parse_block(BlockMode::IfElse, depth)?;
					if !matches!(end_stop, StopTag::EndIf) {
						return Err(syntax_err(
							if_line,
							"unclosed `if` block, expected `{% endif %}`",
						));
					}
					else_body = eb;
					break;
				}
				StopTag::EndIf => break,
				_ => {
					return Err(syntax_err(
						if_line,
						"unclosed `if` block, expected `{% endif %}`",
					));
				}
			}
		}
		Ok(IfStmt {
			branches,
			else_body,
		})
	}

	fn parse_targets(ep: &mut ExprParser, line: usize) -> MdtResult<Vec<String>> {
		let paren = ep.peek().kind == TokKind::LParen;
		if paren {
			ep.bump();
		}
		let mut targets = Vec::new();
		loop {
			let TokKind::Ident(name) = ep.bump().kind.clone() else {
				return Err(syntax_err(line, "expected variable name"));
			};
			targets.push(name);
			if ep.peek().kind == TokKind::Comma {
				ep.bump();
				if paren && ep.peek().kind == TokKind::RParen {
					break;
				}
			} else {
				break;
			}
		}
		if paren {
			if ep.peek().kind != TokKind::RParen {
				return Err(syntax_err(ep.peek().line, "expected `)` after targets"));
			}
			ep.bump();
		}
		Ok(targets)
	}

	fn parse_for(
		&mut self,
		ep: &mut ExprParser,
		for_line: usize,
		depth: usize,
	) -> MdtResult<ForStmt<'a>> {
		let targets = Self::parse_targets(ep, for_line)?;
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

		let (body, stop) = self.parse_block(BlockMode::For, depth)?;
		let else_body = match stop {
			StopTag::EndFor => Vec::new(),
			StopTag::Else => {
				let (eb, end_stop) = self.parse_block(BlockMode::ForElse, depth)?;
				if !matches!(end_stop, StopTag::EndFor) {
					return Err(syntax_err(
						for_line,
						"unclosed `for` block, expected `{% endfor %}`",
					));
				}
				eb
			}
			_ => {
				return Err(syntax_err(
					for_line,
					"unclosed `for` block, expected `{% endfor %}`",
				));
			}
		};
		Ok(ForStmt {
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
		ep: &mut ExprParser,
		set_line: usize,
		depth: usize,
	) -> MdtResult<SetStmt<'a>> {
		let targets = Self::parse_targets(ep, set_line)?;
		let value = if ep.peek().kind == TokKind::Assign {
			ep.bump();
			let expr = ep.parse_expr(0)?;
			ep.expect_eof()?;
			SetValue::Expr(expr)
		} else if targets.len() == 1 && ep.peek().kind == TokKind::Eof {
			let (body, stop) = self.parse_block(BlockMode::Set, depth)?;
			if !matches!(stop, StopTag::EndSet) {
				return Err(syntax_err(
					set_line,
					"unclosed `set` block, expected `{% endset %}`",
				));
			}
			SetValue::Block(body)
		} else {
			return Err(syntax_err(
				ep.peek().line,
				"expected `=` or end of tag in `set` statement",
			));
		};
		Ok(SetStmt {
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
		is_jinja_reserved_root(name) || self.scopes.iter().rev().any(|s| s.contains(&name))
	}

	fn bind(&mut self, name: &'a str) {
		if let Some(top) = self.scopes.last_mut() {
			if !top.contains(&name) {
				top.push(name);
			}
		}
	}

	fn visit_stmts(&mut self, stmts: &'a [Stmt<'_>]) {
		for stmt in stmts {
			match stmt {
				Stmt::Text(_) => {}
				Stmt::Expr(expr) => self.visit_expr(expr),
				Stmt::If(if_stmt) => {
					for (cond, body) in &if_stmt.branches {
						self.visit_expr(cond);
						self.visit_stmts(body);
					}
					self.visit_stmts(&if_stmt.else_body);
				}
				Stmt::For(for_stmt) => {
					self.visit_expr(&for_stmt.iter);
					let mut frame = Vec::with_capacity(for_stmt.targets.len() + 1);
					frame.push("loop");
					for t in &for_stmt.targets {
						frame.push(t.as_str());
					}
					self.scopes.push(frame);
					if let Some(filter) = &for_stmt.filter {
						self.visit_expr(filter);
					}
					self.visit_stmts(&for_stmt.body);
					self.scopes.pop();
					self.visit_stmts(&for_stmt.else_body);
				}
				Stmt::Set(set_stmt) => {
					match &set_stmt.value {
						SetValue::Expr(expr) => self.visit_expr(expr),
						SetValue::Block(body) => self.visit_stmts(body),
					}
					for t in &set_stmt.targets {
						self.bind(t.as_str());
					}
				}
			}
		}
	}

	fn visit_call_args(&mut self, args: &'a CallArgs) {
		for a in &args.pos {
			self.visit_expr(a);
		}
		for (_, v) in &args.kw {
			self.visit_expr(v);
		}
	}

	fn collect_attr_chain<'e>(expr: &'e Expr, out: &mut Vec<&'e str>) -> bool {
		match expr {
			Expr::Var(name) => {
				out.push(name.as_str());
				true
			}
			Expr::Attr(pair) if Self::collect_attr_chain(&pair.0, out) => {
				out.push(pair.1.as_str());
				true
			}
			_ => false,
		}
	}

	fn visit_expr(&mut self, expr: &'a Expr) {
		match expr {
			Expr::Null | Expr::Bool(_) | Expr::Int(_) | Expr::Float(_) | Expr::Str(_) => {}
			Expr::Var(name) => {
				if !self.is_bound(name) {
					self.found.push(name.clone());
				}
			}
			Expr::Attr(pair) => {
				let mut chain = Vec::new();
				if Self::collect_attr_chain(expr, &mut chain) {
					if let Some(&root) = chain.first() {
						if !self.is_bound(root) {
							self.found.push(chain.join("."));
						}
					}
				} else {
					self.visit_expr(&pair.0);
				}
			}
			Expr::List(items) => {
				for item in items {
					self.visit_expr(item);
				}
			}
			Expr::Dict(entries) => {
				for (k, v) in entries {
					self.visit_expr(k);
					self.visit_expr(v);
				}
			}
			Expr::Unary { expr: inner, .. } => self.visit_expr(inner),
			Expr::Binary(b) => {
				self.visit_expr(&b.left);
				self.visit_expr(&b.right);
			}
			Expr::Ternary(t) => {
				self.visit_expr(&t.cond);
				self.visit_expr(&t.then_expr);
				if let Some(e) = &t.else_expr {
					self.visit_expr(e);
				}
			}
			Expr::Index(pair) => {
				self.visit_expr(&pair.0);
				self.visit_expr(&pair.1);
			}
			Expr::Slice(s) => {
				self.visit_expr(&s.target);
				if let Some(e) = &s.start {
					self.visit_expr(e);
				}
				if let Some(e) = &s.stop {
					self.visit_expr(e);
				}
				if let Some(e) = &s.step {
					self.visit_expr(e);
				}
			}
			Expr::Filter(f) => {
				self.visit_expr(&f.target);
				self.visit_call_args(&f.args);
			}
			Expr::Test(t) => {
				self.visit_expr(&t.target);
				self.visit_call_args(&t.args);
			}
			Expr::Call(c) => {
				if !self.is_bound(&c.name) {
					self.found.push(c.name.clone());
				}
				self.visit_call_args(&c.args);
			}
			Expr::MethodCall(m) => {
				self.visit_expr(&m.target);
				self.visit_call_args(&m.args);
			}
		}
	}
}

// ---------------------------------------------------------------------------
// Runtime value (`TVal`) — borrows `&serde_json::Value` lazily with zero cloning
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum TVal<'a> {
	Undefined,
	Null,
	Bool(bool),
	Int(i64),
	Float(f64),
	Loop(usize),
	JsonArr(&'a [serde_json::Value]),
	JsonObj(&'a serde_json::Map<String, serde_json::Value>),
	Str(Cow<'a, str>),
	SafeStr(String),
	List(Vec<TVal<'a>>),
	Map(BTreeMap<String, TVal<'a>>),
}

impl<'a> TVal<'a> {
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
			serde_json::Value::String(s) => Self::Str(Cow::Borrowed(s.as_str())),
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
		matches!(self, Self::SafeStr(_))
	}

	fn is_bool(&self) -> bool {
		matches!(self, Self::Bool(_))
	}

	fn is_strict_number(&self) -> bool {
		matches!(self, Self::Int(_) | Self::Float(_))
	}

	fn is_string(&self) -> bool {
		matches!(self, Self::Str(_) | Self::SafeStr(_))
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
				| Self::Str(_)
				| Self::SafeStr(_)
				| Self::List(_)
				| Self::JsonArr(_)
				| Self::Map(_)
				| Self::JsonObj(_)
		)
	}

	fn as_str(&self) -> Option<&str> {
		match self {
			Self::Str(s) => Some(s.as_ref()),
			Self::SafeStr(s) => Some(s.as_str()),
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
			Self::Str(s) => !s.is_empty(),
			Self::SafeStr(s) => !s.is_empty(),
			Self::List(l) => !l.is_empty(),
			Self::JsonArr(l) => !l.is_empty(),
			Self::Map(m) => !m.is_empty(),
			Self::JsonObj(m) => !m.is_empty(),
			Self::Loop(_) => true,
		}
	}

	fn preserve_safety(&self, s: String) -> Self {
		if self.is_safe() {
			Self::SafeStr(s)
		} else {
			Self::Str(Cow::Owned(s))
		}
	}

	fn write_display(&self, out: &mut String) {
		match self {
			Self::Undefined | Self::Null => {}
			Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
			Self::Int(i) => {
				let _ = write!(out, "{i}");
			}
			Self::Float(f) => write_float(out, *f),
			Self::Str(s) => out.push_str(s),
			Self::SafeStr(s) => out.push_str(s),
			Self::List(items) => {
				out.push('[');
				for (i, item) in items.iter().enumerate() {
					if i > 0 {
						out.push_str(", ");
					}
					item.write_repr(out);
				}
				out.push(']');
			}
			Self::JsonArr(items) => {
				out.push('[');
				for (i, item) in items.iter().enumerate() {
					if i > 0 {
						out.push_str(", ");
					}
					Self::from_json(item).write_repr(out);
				}
				out.push(']');
			}
			Self::Map(map) => {
				out.push('{');
				for (i, (k, v)) in map.iter().enumerate() {
					if i > 0 {
						out.push_str(", ");
					}
					write_quoted_str(out, k);
					out.push_str(": ");
					v.write_repr(out);
				}
				out.push('}');
			}
			Self::JsonObj(map) => {
				out.push('{');
				for (i, (k, v)) in map.iter().enumerate() {
					if i > 0 {
						out.push_str(", ");
					}
					write_quoted_str(out, k);
					out.push_str(": ");
					Self::from_json(v).write_repr(out);
				}
				out.push('}');
			}
			Self::Loop(_) => out.push_str("<loop>"),
		}
	}

	fn write_repr(&self, out: &mut String) {
		match self {
			Self::Undefined => out.push_str("undefined"),
			Self::Null => out.push_str("none"),
			Self::Str(s) => write_quoted_str(out, s),
			Self::SafeStr(s) => write_quoted_str(out, s),
			other => other.write_display(out),
		}
	}

	fn to_display_string(&self) -> String {
		let mut out = String::new();
		self.write_display(&mut out);
		out
	}

	fn to_json(&self) -> serde_json::Value {
		match self {
			Self::Undefined | Self::Null => serde_json::Value::Null,
			Self::Bool(b) => serde_json::Value::Bool(*b),
			Self::Int(i) => serde_json::Value::Number((*i).into()),
			Self::Float(f) => {
				serde_json::Number::from_f64(*f)
					.map_or(serde_json::Value::Null, serde_json::Value::Number)
			}
			Self::Str(s) => serde_json::Value::String(s.to_string()),
			Self::SafeStr(s) => serde_json::Value::String(s.clone()),
			Self::List(l) => serde_json::Value::Array(l.iter().map(Self::to_json).collect()),
			Self::JsonArr(l) => serde_json::Value::Array(l.to_vec()),
			Self::Map(m) => {
				serde_json::Value::Object(
					m.iter().map(|(k, v)| (k.clone(), v.to_json())).collect(),
				)
			}
			Self::JsonObj(m) => serde_json::Value::Object((*m).clone()),
			Self::Loop(_) => serde_json::Value::String("<loop>".to_string()),
		}
	}

	fn into_iter_items(self, line: usize) -> MdtResult<Vec<Self>> {
		match self {
			Self::Undefined | Self::Null => Ok(Vec::new()),
			Self::List(items) => Ok(items),
			Self::JsonArr(arr) => Ok(arr.iter().map(Self::from_json).collect()),
			Self::Map(map) => Ok(map.into_keys().map(|k| Self::Str(Cow::Owned(k))).collect()),
			Self::JsonObj(map) => {
				Ok(map
					.keys()
					.map(|k| Self::Str(Cow::Borrowed(k.as_str())))
					.collect())
			}
			Self::Str(s) => {
				Ok(s.chars()
					.map(|c| Self::Str(Cow::Owned(c.to_string())))
					.collect())
			}
			Self::SafeStr(s) => Ok(s.chars().map(|c| Self::SafeStr(c.to_string())).collect()),
			_ => Err(render_err(line, "value is not iterable")),
		}
	}

	fn get_map_key(&self, key: &str) -> Self {
		match self {
			Self::Map(map) => map.get(key).cloned().unwrap_or(Self::Undefined),
			Self::JsonObj(map) => map.get(key).map_or(Self::Undefined, Self::from_json),
			_ => Self::Undefined,
		}
	}

	fn type_rank(&self) -> u8 {
		match self {
			Self::Undefined => 0,
			Self::Null => 1,
			Self::Bool(_) => 2,
			Self::Int(_) | Self::Float(_) => 3,
			Self::Str(_) | Self::SafeStr(_) => 4,
			Self::List(_) | Self::JsonArr(_) => 5,
			Self::Map(_) | Self::JsonObj(_) => 6,
			Self::Loop(_) => 7,
		}
	}
}

fn write_quoted_str(out: &mut String, s: &str) {
	out.push('"');
	for ch in s.chars() {
		match ch {
			'"' => out.push_str("\\\""),
			'\\' => out.push_str("\\\\"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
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
		(TVal::Int(_) | TVal::Float(_), TVal::Int(_) | TVal::Float(_)) => {
			a.as_f64() == b.as_f64()
		}
		(TVal::Str(_) | TVal::SafeStr(_), TVal::Str(_) | TVal::SafeStr(_)) => {
			a.as_str() == b.as_str()
		}
		(TVal::List(la), TVal::List(lb)) => {
			la.len() == lb.len() && la.iter().zip(lb).all(|(x, y)| val_eq(x, y))
		}
		(TVal::JsonArr(la), TVal::JsonArr(lb)) => la == lb,
		(TVal::List(la), TVal::JsonArr(lb)) => {
			la.len() == lb.len()
				&& la
					.iter()
					.zip(*lb)
					.all(|(x, y)| val_eq(x, &TVal::from_json(y)))
		}
		(TVal::JsonArr(la), TVal::List(lb)) => {
			la.len() == lb.len()
				&& la
					.iter()
					.zip(lb)
					.all(|(x, y)| val_eq(&TVal::from_json(x), y))
		}
		(TVal::Map(ma), TVal::Map(mb)) => {
			ma.len() == mb.len()
				&& ma
					.iter()
					.all(|(k, v)| mb.get(k).is_some_and(|bv| val_eq(v, bv)))
		}
		(TVal::JsonObj(ma), TVal::JsonObj(mb)) => ma == mb,
		(TVal::Map(ma), TVal::JsonObj(mb)) => {
			ma.len() == mb.len()
				&& ma
					.iter()
					.all(|(k, v)| mb.get(k).is_some_and(|bv| val_eq(v, &TVal::from_json(bv))))
		}
		(TVal::JsonObj(ma), TVal::Map(mb)) => {
			ma.len() == mb.len()
				&& ma
					.iter()
					.all(|(k, v)| mb.get(k).is_some_and(|bv| val_eq(&TVal::from_json(v), bv)))
		}
		(TVal::Loop(x), TVal::Loop(y)) => x == y,
		_ => false,
	}
}

fn val_cmp(a: &TVal<'_>, b: &TVal<'_>) -> Ordering {
	match (a, b) {
		(TVal::Int(x), TVal::Int(y)) => x.cmp(y),
		(TVal::Int(_) | TVal::Float(_), TVal::Int(_) | TVal::Float(_)) => {
			let fa = a.as_f64().unwrap_or(0.0);
			let fb = b.as_f64().unwrap_or(0.0);
			fa.total_cmp(&fb)
		}
		(TVal::Bool(x), TVal::Bool(y)) => x.cmp(y),
		(TVal::Str(_) | TVal::SafeStr(_), TVal::Str(_) | TVal::SafeStr(_)) => {
			a.as_str().cmp(&b.as_str())
		}
		(TVal::List(_) | TVal::JsonArr(_), TVal::List(_) | TVal::JsonArr(_)) => {
			let la = a.clone().into_iter_items(0).unwrap_or_default();
			let lb = b.clone().into_iter_items(0).unwrap_or_default();
			for (x, y) in la.iter().zip(&lb) {
				let ord = val_cmp(x, y);
				if ord != Ordering::Equal {
					return ord;
				}
			}
			la.len().cmp(&lb.len())
		}
		_ => a.type_rank().cmp(&b.type_rank()),
	}
}

// ---------------------------------------------------------------------------
// Evaluator
// ---------------------------------------------------------------------------

struct LoopFrame<'a> {
	items: Vec<TVal<'a>>,
	index0: usize,
	depth: usize,
}

struct Evaluator<'a, 'o> {
	data: &'a HashMap<String, serde_json::Value>,
	overlay: &'o [(&'a str, &'a str)],
	scopes: Vec<Vec<(String, TVal<'a>)>>,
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
			if let Some((_, slot)) = frame.iter_mut().rev().find(|(k, _)| k == &name) {
				*slot = value;
				return;
			}
			frame.push((name, value));
		}
	}

	fn resolve_var(&self, name: &str) -> TVal<'a> {
		for frame in self.scopes.iter().rev() {
			if let Some((_, val)) = frame.iter().rev().find(|(k, _)| k == name) {
				return val.clone();
			}
		}
		if name == "loop" && !self.loops.is_empty() {
			return TVal::Loop(self.loops.len() - 1);
		}
		if let Some((_, arg)) = self.overlay.iter().rfind(|(k, _)| *k == name) {
			return TVal::Str(Cow::Borrowed(arg));
		}
		self.data
			.get(name)
			.map_or(TVal::Undefined, TVal::from_json)
	}

	fn get_attr(&self, target: &TVal<'a>, attr: &str) -> TVal<'a> {
		match target {
			TVal::Map(map) => map.get(attr).cloned().unwrap_or(TVal::Undefined),
			TVal::JsonObj(map) => map.get(attr).map_or(TVal::Undefined, TVal::from_json),
			TVal::List(items) => {
				attr.parse::<usize>()
					.ok()
					.and_then(|i| items.get(i).cloned())
					.unwrap_or(TVal::Undefined)
			}
			TVal::JsonArr(items) => {
				attr.parse::<usize>()
					.ok()
					.and_then(|i| items.get(i).map(TVal::from_json))
					.unwrap_or(TVal::Undefined)
			}
			TVal::Loop(idx) => {
				let Some(frame) = self.loops.get(*idx) else {
					return TVal::Undefined;
				};
				let len = frame.items.len();
				let i0 = frame.index0;
				match attr {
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
						if i0 > 0 {
							frame.items[i0 - 1].clone()
						} else {
							TVal::Undefined
						}
					}
					"nextitem" => frame.items.get(i0 + 1).cloned().unwrap_or(TVal::Undefined),
					_ => TVal::Undefined,
				}
			}
			_ => TVal::Undefined,
		}
	}

	fn eval_stmts(&mut self, stmts: &[Stmt<'_>], out: &mut String, depth: usize) -> MdtResult<()> {
		if depth > MAX_DEPTH {
			return Err(MdtError::TemplateRender(
				"maximum template nesting depth exceeded".to_string(),
			));
		}
		for stmt in stmts {
			match stmt {
				Stmt::Text(text) => out.push_str(text),
				Stmt::Expr(expr) => self.eval_expr(expr, depth + 1)?.write_display(out),
				Stmt::If(if_stmt) => {
					let mut matched = false;
					for (cond, body) in &if_stmt.branches {
						if self.eval_expr(cond, depth + 1)?.is_truthy() {
							self.eval_stmts(body, out, depth + 1)?;
							matched = true;
							break;
						}
					}
					if !matched && !if_stmt.else_body.is_empty() {
						self.eval_stmts(&if_stmt.else_body, out, depth + 1)?;
					}
				}
				Stmt::For(for_stmt) => self.eval_for(for_stmt, out, depth + 1)?,
				Stmt::Set(set_stmt) => self.eval_set(set_stmt, depth + 1)?,
			}
		}
		Ok(())
	}

	fn eval_for(&mut self, for_stmt: &ForStmt<'_>, out: &mut String, depth: usize) -> MdtResult<()> {
		let iter_val = self.eval_expr(&for_stmt.iter, depth)?;
		let raw_items: Vec<TVal<'a>> = if for_stmt.targets.len() == 2 && iter_val.is_map() {
			match iter_val {
				TVal::Map(map) => {
					map.into_iter()
						.map(|(k, v)| TVal::List(vec![TVal::Str(Cow::Owned(k)), v]))
						.collect()
				}
				TVal::JsonObj(map) => {
					map.iter()
						.map(|(k, v)| {
							TVal::List(vec![
								TVal::Str(Cow::Borrowed(k.as_str())),
								TVal::from_json(v),
							])
						})
						.collect()
				}
				_ => Vec::new(),
			}
		} else {
			iter_val.into_iter_items(for_stmt.line)?
		};

		let items: Vec<TVal<'a>> = if let Some(filter) = &for_stmt.filter {
			let mut filtered = Vec::with_capacity(raw_items.len());
			for item in raw_items {
				self.scopes.push(Vec::new());
				let bind_res = self.bind_targets(&for_stmt.targets, item.clone(), for_stmt.line);
				let keep = match bind_res {
					Ok(()) => self.eval_expr(filter, depth).map(|v| v.is_truthy()),
					Err(e) => Err(e),
				};
				self.scopes.pop();
				if keep? {
					filtered.push(item);
				}
			}
			filtered
		} else {
			raw_items
		};

		if items.is_empty() {
			if !for_stmt.else_body.is_empty() {
				self.eval_stmts(&for_stmt.else_body, out, depth)?;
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

		let result = (|| -> MdtResult<()> {
			for i in 0..total {
				if let Some(frame) = self.scopes.last_mut() {
					frame.clear();
				}
				let current = if let Some(lf) = self.loops.last_mut() {
					lf.index0 = i;
					lf.items[i].clone()
				} else {
					TVal::Undefined
				};
				self.bind_targets(&for_stmt.targets, current, for_stmt.line)?;
				self.eval_stmts(&for_stmt.body, out, depth)?;
			}
			Ok(())
		})();

		self.scopes.pop();
		self.loops.pop();
		result
	}

	fn eval_set(&mut self, set_stmt: &SetStmt<'_>, depth: usize) -> MdtResult<()> {
		let val = match &set_stmt.value {
			SetValue::Expr(expr) => self.eval_expr(expr, depth)?,
			SetValue::Block(body) => {
				let mut buf = String::new();
				self.eval_stmts(body, &mut buf, depth)?;
				TVal::Str(Cow::Owned(buf))
			}
		};
		self.bind_targets(&set_stmt.targets, val, set_stmt.line)
	}

	fn bind_targets(&mut self, targets: &[String], val: TVal<'a>, line: usize) -> MdtResult<()> {
		if targets.len() == 1 {
			self.set_local(targets[0].clone(), val);
			return Ok(());
		}
		let elems = val.into_iter_items(line)?;
		if elems.len() != targets.len() {
			return Err(render_err(line, "unpacking target count mismatch"));
		}
		for (name, elem) in targets.iter().zip(elems) {
			self.set_local(name.clone(), elem);
		}
		Ok(())
	}

	fn eval_call_args(
		&mut self,
		args: &CallArgs,
		depth: usize,
	) -> MdtResult<EvalCallArgs<'a>> {
		let mut pos = Vec::with_capacity(args.pos.len());
		for expr in &args.pos {
			pos.push(self.eval_expr(expr, depth)?);
		}
		let mut kw = Vec::with_capacity(args.kw.len());
		for (k, expr) in &args.kw {
			kw.push((k.clone(), self.eval_expr(expr, depth)?));
		}
		Ok((pos, kw))
	}

	#[allow(clippy::similar_names)]
	fn eval_expr(&mut self, expr: &Expr, depth: usize) -> MdtResult<TVal<'a>> {
		if depth > MAX_DEPTH {
			return Err(MdtError::TemplateRender(
				"maximum template nesting depth exceeded".to_string(),
			));
		}
		match expr {
			Expr::Null => Ok(TVal::Null),
			Expr::Bool(b) => Ok(TVal::Bool(*b)),
			Expr::Int(i) => Ok(TVal::Int(*i)),
			Expr::Float(f) => Ok(TVal::Float(*f)),
			Expr::Str(s) => Ok(TVal::Str(Cow::Owned(s.clone()))),
			Expr::Var(name) => Ok(self.resolve_var(name)),
			Expr::List(items) => {
				let mut out = Vec::with_capacity(items.len());
				for item in items {
					out.push(self.eval_expr(item, depth + 1)?);
				}
				Ok(TVal::List(out))
			}
			Expr::Dict(entries) => {
				let mut map = BTreeMap::new();
				for (k, v) in entries {
					let key = self.eval_expr(k, depth + 1)?.to_display_string();
					let val = self.eval_expr(v, depth + 1)?;
					map.insert(key, val);
				}
				Ok(TVal::Map(map))
			}
			Expr::Unary {
				op,
				expr: inner,
				line,
			} => {
				let val = self.eval_expr(inner, depth + 1)?;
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
			Expr::Binary(b) => self.eval_binary(b, depth + 1),
			Expr::Ternary(t) => {
				if self.eval_expr(&t.cond, depth + 1)?.is_truthy() {
					self.eval_expr(&t.then_expr, depth + 1)
				} else if let Some(else_expr) = &t.else_expr {
					self.eval_expr(else_expr, depth + 1)
				} else {
					Ok(TVal::Undefined)
				}
			}
			Expr::Attr(pair) => {
				let target = self.eval_expr(&pair.0, depth + 1)?;
				Ok(self.get_attr(&target, &pair.1))
			}
			Expr::Index(pair) => {
				let target = self.eval_expr(&pair.0, depth + 1)?;
				let index = self.eval_expr(&pair.1, depth + 1)?;
				Ok(eval_index(&target, &index))
			}
			Expr::Slice(s) => {
				let target = self.eval_expr(&s.target, depth + 1)?;
				let start = s
					.start
					.as_ref()
					.map(|e| self.eval_expr(e, depth + 1))
					.transpose()?;
				let stop = s
					.stop
					.as_ref()
					.map(|e| self.eval_expr(e, depth + 1))
					.transpose()?;
				let step = s
					.step
					.as_ref()
					.map(|e| self.eval_expr(e, depth + 1))
					.transpose()?;
				eval_slice(&target, start.as_ref(), stop.as_ref(), step.as_ref(), s.line)
			}
			Expr::Filter(f) => {
				let target = self.eval_expr(&f.target, depth + 1)?;
				let (pos, kw) = self.eval_call_args(&f.args, depth + 1)?;
				eval_filter(&f.name, target, &pos, &kw, f.line)
			}
			Expr::Test(t) => {
				let target = self.eval_expr(&t.target, depth + 1)?;
				let (pos, _) = self.eval_call_args(&t.args, depth + 1)?;
				let passed = eval_test(&t.name, &target, &pos, t.line)?;
				Ok(TVal::Bool(if t.negated { !passed } else { passed }))
			}
			Expr::Call(c) => {
				let (pos, kw) = self.eval_call_args(&c.args, depth + 1)?;
				eval_function(&c.name, &pos, &kw, c.line)
			}
			Expr::MethodCall(m) => {
				let target = self.eval_expr(&m.target, depth + 1)?;
				let (pos, kw) = self.eval_call_args(&m.args, depth + 1)?;
				eval_method(&target, &m.method, &pos, &kw, m.line)
			}
		}
	}

	fn eval_binary(&mut self, b: &BinaryExpr, depth: usize) -> MdtResult<TVal<'a>> {
		match b.op {
			BinOp::Or => {
				let left = self.eval_expr(&b.left, depth)?;
				if left.is_truthy() {
					Ok(left)
				} else {
					self.eval_expr(&b.right, depth)
				}
			}
			BinOp::And => {
				let left = self.eval_expr(&b.left, depth)?;
				if left.is_truthy() {
					self.eval_expr(&b.right, depth)
				} else {
					Ok(left)
				}
			}
			_ => {
				let left = self.eval_expr(&b.left, depth)?;
				let right = self.eval_expr(&b.right, depth)?;
				eval_binary_eager(b.op, left, right, b.line)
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
		BinOp::Eq => Ok(TVal::Bool(val_eq(&left, &right))),
		BinOp::Ne => Ok(TVal::Bool(!val_eq(&left, &right))),
		BinOp::Lt => Ok(TVal::Bool(val_cmp(&left, &right) == Ordering::Less)),
		BinOp::Le => Ok(TVal::Bool(val_cmp(&left, &right) != Ordering::Greater)),
		BinOp::Gt => Ok(TVal::Bool(val_cmp(&left, &right) == Ordering::Greater)),
		BinOp::Ge => Ok(TVal::Bool(val_cmp(&left, &right) != Ordering::Less)),
		BinOp::In => Ok(TVal::Bool(eval_in(&left, &right, line)?)),
		BinOp::NotIn => Ok(TVal::Bool(!eval_in(&left, &right, line)?)),
		BinOp::Concat => {
			let mut out = String::new();
			left.write_display(&mut out);
			right.write_display(&mut out);
			Ok(TVal::Str(Cow::Owned(out)))
		}
		BinOp::Add => {
			if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
				return Ok(a
					.checked_add(b)
					.map_or_else(|| TVal::Float(a as f64 + b as f64), TVal::Int));
			}
			if let (Some(a), Some(b)) = (left.as_f64(), right.as_f64()) {
				return Ok(TVal::Float(a + b));
			}
			if let (Some(a), Some(b)) = (left.as_str(), right.as_str()) {
				let mut out = String::with_capacity(a.len() + b.len());
				out.push_str(a);
				out.push_str(b);
				return Ok(if left.is_safe() && right.is_safe() {
					TVal::SafeStr(out)
				} else {
					TVal::Str(Cow::Owned(out))
				});
			}
			if left.is_list() && right.is_list() {
				let mut items = left.into_iter_items(line)?;
				items.extend(right.into_iter_items(line)?);
				return Ok(TVal::List(items));
			}
			Err(render_err(line, "unsupported operand types for `+`"))
		}
		BinOp::Sub => {
			if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
				return Ok(a
					.checked_sub(b)
					.map_or_else(|| TVal::Float(a as f64 - b as f64), TVal::Int));
			}
			if let (Some(a), Some(b)) = (left.as_f64(), right.as_f64()) {
				return Ok(TVal::Float(a - b));
			}
			Err(render_err(line, "unsupported operand types for `-`"))
		}
		BinOp::Mul => {
			if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
				return Ok(a
					.checked_mul(b)
					.map_or_else(|| TVal::Float(a as f64 * b as f64), TVal::Int));
			}
			if let (Some(a), Some(b)) = (left.as_f64(), right.as_f64()) {
				return Ok(TVal::Float(a * b));
			}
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
			Err(render_err(line, "unsupported operand types for `*`"))
		}
		BinOp::Div => {
			if let (Some(a), Some(b)) = (left.as_f64(), right.as_f64()) {
				if b == 0.0 {
					return Err(render_err(line, "division by zero"));
				}
				return Ok(TVal::Float(a / b));
			}
			Err(render_err(line, "unsupported operand types for `/`"))
		}
		BinOp::FloorDiv => {
			if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
				if b == 0 {
					return Err(render_err(line, "division by zero"));
				}
				if a == i64::MIN && b == -1 {
					return Ok(TVal::Float(-(i64::MIN as f64)));
				}
				let q = a / b;
				let r = a % b;
				return Ok(TVal::Int(if r != 0 && ((a < 0) ^ (b < 0)) {
					q - 1
				} else {
					q
				}));
			}
			if let (Some(a), Some(b)) = (left.as_f64(), right.as_f64()) {
				if b == 0.0 {
					return Err(render_err(line, "division by zero"));
				}
				return Ok(TVal::Float((a / b).floor()));
			}
			Err(render_err(line, "unsupported operand types for `//`"))
		}
		BinOp::Mod => {
			if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
				if b == 0 {
					return Err(render_err(line, "division by zero"));
				}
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
			if let (Some(a), Some(b)) = (left.as_f64(), right.as_f64()) {
				if b == 0.0 {
					return Err(render_err(line, "division by zero"));
				}
				return Ok(TVal::Float(((a % b) + b) % b));
			}
			Err(render_err(line, "unsupported operand types for `%`"))
		}
		BinOp::Pow => {
			if let (Some(a), Some(b)) = (left.as_i64(), right.as_i64()) {
				if b >= 0 {
					if let Some(res) = u32::try_from(b).ok().and_then(|e| a.checked_pow(e)) {
						return Ok(TVal::Int(res));
					}
				}
			}
			if let (Some(a), Some(b)) = (left.as_f64(), right.as_f64()) {
				return Ok(TVal::Float(a.powf(b)));
			}
			Err(render_err(line, "unsupported operand types for `**`"))
		}
		BinOp::Or | BinOp::And => unreachable!(),
	}
}

fn repeat_str<'a>(s: &str, safe: bool, n: i64, line: usize) -> MdtResult<TVal<'a>> {
	if n <= 0 || s.is_empty() {
		return Ok(if safe {
			TVal::SafeStr(String::new())
		} else {
			TVal::Str(Cow::Borrowed(""))
		});
	}
	let count = usize::try_from(n).unwrap_or(usize::MAX);
	if s.len().saturating_mul(count) > MAX_REPEAT_BYTES {
		return Err(render_err(line, "repeated string exceeds size limit"));
	}
	let repeated = s.repeat(count);
	Ok(if safe {
		TVal::SafeStr(repeated)
	} else {
		TVal::Str(Cow::Owned(repeated))
	})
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
		return Ok(!haystack.get_map_key(&needle.to_display_string()).is_undefined());
	}
	if haystack.is_list() {
		let items = haystack.clone().into_iter_items(line)?;
		return Ok(items.iter().any(|item| val_eq(item, needle)));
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
		TVal::List(items) => {
			index
				.as_i64()
				.and_then(|i| resolve_index(items.len(), i))
				.map_or(TVal::Undefined, |i| items[i].clone())
		}
		TVal::JsonArr(items) => {
			index
				.as_i64()
				.and_then(|i| resolve_index(items.len(), i))
				.map_or(TVal::Undefined, |i| TVal::from_json(&items[i]))
		}
		TVal::Str(_) | TVal::SafeStr(_) => {
			let chars: Vec<char> = target.as_str().unwrap_or_default().chars().collect();
			index
				.as_i64()
				.and_then(|i| resolve_index(chars.len(), i))
				.map_or(TVal::Undefined, |i| {
					target.preserve_safety(chars[i].to_string())
				})
		}
		_ => TVal::Undefined,
	}
}

#[allow(clippy::similar_names)]
fn compute_slice_indices(
	len: usize,
	start: Option<i64>,
	stop: Option<i64>,
	step: i64,
) -> Vec<usize> {
	let n = len as i64;
	let mut out = Vec::new();
	if step > 0 {
		let clamp = |v: i64| if v < 0 { (n + v).clamp(0, n) } else { v.clamp(0, n) };
		let mut i = start.map_or(0, clamp);
		let e = stop.map_or(n, clamp);
		while i < e {
			out.push(i as usize);
			i += step;
		}
	} else {
		let clamp = |v: i64| {
			if v < 0 {
				(n + v).clamp(-1, n - 1)
			} else {
				v.clamp(-1, n - 1)
			}
		};
		let mut i = start.map_or(n - 1, clamp);
		let e = stop.map_or(-1, clamp);
		while i > e {
			out.push(i as usize);
			i += step;
		}
	}
	out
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
	let to_opt_i64 = |v: Option<&TVal<'a>>| -> MdtResult<Option<i64>> {
		match v {
			None => Ok(None),
			Some(val) if val.is_null() || val.is_undefined() => Ok(None),
			Some(val) => {
				val.as_i64()
					.map(Some)
					.ok_or_else(|| render_err(line, "slice bounds must be integers"))
			}
		}
	};
	let start_i = to_opt_i64(start)?;
	let stop_i = to_opt_i64(stop)?;
	let step_i = to_opt_i64(step)?.unwrap_or(1);
	if step_i == 0 {
		return Err(render_err(line, "slice step cannot be zero"));
	}

	if let Some(s) = target.as_str() {
		let chars: Vec<char> = s.chars().collect();
		let indices = compute_slice_indices(chars.len(), start_i, stop_i, step_i);
		let out: String = indices.into_iter().map(|i| chars[i]).collect();
		return Ok(target.preserve_safety(out));
	}
	if target.is_list() {
		let items = target.clone().into_iter_items(line)?;
		let indices = compute_slice_indices(items.len(), start_i, stop_i, step_i);
		return Ok(TVal::List(
			indices.into_iter().map(|i| items[i].clone()).collect(),
		));
	}
	Err(render_err(line, "value cannot be sliced"))
}

// ---------------------------------------------------------------------------
// Builtin functions & methods
// ---------------------------------------------------------------------------

#[allow(clippy::similar_names)]
fn eval_function<'a>(
	name: &str,
	pos: &[TVal<'a>],
	kw: &[(String, TVal<'a>)],
	line: usize,
) -> MdtResult<TVal<'a>> {
	match name {
		"range" => {
			if !kw.is_empty() || pos.is_empty() || pos.len() > 3 {
				return Err(render_err(line, "`range()` expects 1 to 3 arguments"));
			}
			let arg_i = |idx: usize| -> MdtResult<i64> {
				pos[idx]
					.as_i64()
					.ok_or_else(|| render_err(line, "`range()` arguments must be integers"))
			};
			let (start, stop, step) = match pos.len() {
				1 => (0, arg_i(0)?, 1),
				2 => (arg_i(0)?, arg_i(1)?, 1),
				_ => (arg_i(0)?, arg_i(1)?, arg_i(2)?),
			};
			if step == 0 {
				return Err(render_err(line, "cannot create range with step of 0"));
			}
			let len = if step > 0 {
				if start >= stop {
					0
				} else {
					let st = i128::from(step);
					usize::try_from((i128::from(stop) - i128::from(start) + st - 1) / st)
						.unwrap_or(usize::MAX)
				}
			} else if start <= stop {
				0
			} else {
				let st = -i128::from(step);
				usize::try_from((i128::from(start) - i128::from(stop) + st - 1) / st)
					.unwrap_or(usize::MAX)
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
			if pos.len() > 1 {
				return Err(render_err(
					line,
					"`dict()` expects at most 1 positional argument",
				));
			}
			let mut map = BTreeMap::new();
			if let Some(base) = pos.first() {
				if !base.is_undefined() {
					match base {
						TVal::Map(m) => {
							for (k, v) in m {
								map.insert(k.clone(), v.clone());
							}
						}
						TVal::JsonObj(m) => {
							for (k, v) in *m {
								map.insert(k.clone(), TVal::from_json(v));
							}
						}
						_ => {
							return Err(render_err(
								line,
								"`dict()` positional argument must be a mapping",
							));
						}
					}
				}
			}
			for (k, v) in kw {
				map.insert(k.clone(), v.clone());
			}
			Ok(TVal::Map(map))
		}
		other => Err(render_err_named(line, "unknown function", other)),
	}
}

fn eval_method<'a>(
	target: &TVal<'a>,
	method: &str,
	pos: &[TVal<'a>],
	kw: &[(String, TVal<'a>)],
	line: usize,
) -> MdtResult<TVal<'a>> {
	if target.is_map() {
		return match method {
			"items" => filter_items(target.clone(), line),
			"keys" => Ok(TVal::List(target.clone().into_iter_items(line)?)),
			"values" => {
				let vals: Vec<TVal<'a>> = match target {
					TVal::Map(m) => m.values().cloned().collect(),
					TVal::JsonObj(m) => m.values().map(TVal::from_json).collect(),
					_ => Vec::new(),
				};
				Ok(TVal::List(vals))
			}
			"get" => {
				let key = pos
					.first()
					.ok_or_else(|| render_err(line, "`.get()` requires a key argument"))?
					.to_display_string();
				let found = target.get_map_key(&key);
				if found.is_undefined() {
					Ok(pos.get(1).cloned().unwrap_or(TVal::Null))
				} else {
					Ok(found)
				}
			}
			other => Err(render_err_named(line, "unknown mapping method", other)),
		};
	}

	if target.is_string() {
		return match method {
			"upper" | "lower" | "split" | "replace" => {
				eval_filter(method, target.clone(), pos, kw, line)
			}
			"strip" | "trim" => eval_filter("trim", target.clone(), pos, kw, line),
			"startswith" | "endswith" => {
				let arg = pos
					.first()
					.and_then(TVal::as_str)
					.ok_or_else(|| render_err(line, "method requires a string argument"))?;
				let s = target.as_str().unwrap_or_default();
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

fn find_kw<'k, 'a>(kw: &'k [(String, TVal<'a>)], key: &str) -> Option<&'k TVal<'a>> {
	kw.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

fn lookup_attr_path<'a>(value: &TVal<'a>, attr: Option<&str>) -> TVal<'a> {
	let Some(path) = attr else {
		return value.clone();
	};
	let mut current = value.clone();
	for part in path.split('.') {
		current = match &current {
			TVal::Map(m) => m.get(part).cloned().unwrap_or(TVal::Undefined),
			TVal::JsonObj(m) => m.get(part).map_or(TVal::Undefined, TVal::from_json),
			TVal::List(l) => {
				part.parse::<usize>()
					.ok()
					.and_then(|i| l.get(i).cloned())
					.unwrap_or(TVal::Undefined)
			}
			TVal::JsonArr(l) => {
				part.parse::<usize>()
					.ok()
					.and_then(|i| l.get(i).map(TVal::from_json))
					.unwrap_or(TVal::Undefined)
			}
			_ => TVal::Undefined,
		};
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

fn split_whitespace_n(s: &str, max: usize) -> Vec<&str> {
	if max == 0 {
		return Vec::new();
	}
	let mut out = Vec::new();
	let mut rest = s.trim_start();
	while !rest.is_empty() {
		if out.len() + 1 == max {
			out.push(rest);
			break;
		}
		if let Some(idx) = rest.find(char::is_whitespace) {
			out.push(&rest[..idx]);
			rest = rest[idx..].trim_start();
		} else {
			out.push(rest);
			break;
		}
	}
	out
}

fn filter_items(value: TVal<'_>, line: usize) -> MdtResult<TVal<'_>> {
	if value.is_undefined() || value.is_null() {
		return Ok(TVal::List(Vec::new()));
	}
	match value {
		TVal::Map(map) => {
			Ok(TVal::List(
				map.into_iter()
					.map(|(k, v)| TVal::List(vec![TVal::Str(Cow::Owned(k)), v]))
					.collect(),
			))
		}
		TVal::JsonObj(map) => {
			Ok(TVal::List(
				map.iter()
					.map(|(k, v)| {
						TVal::List(vec![
							TVal::Str(Cow::Borrowed(k.as_str())),
							TVal::from_json(v),
						])
					})
					.collect(),
			))
		}
		_ => Err(render_err(line, "cannot get items from non-mapping")),
	}
}

fn eval_filter<'a>(
	name: &str,
	value: TVal<'a>,
	pos: &[TVal<'a>],
	kw: &[(String, TVal<'a>)],
	line: usize,
) -> MdtResult<TVal<'a>> {
	match name {
		"safe" => Ok(TVal::SafeStr(value.to_display_string())),
		"escape" | "e" => {
			if value.is_safe() {
				Ok(value)
			} else {
				Ok(TVal::SafeStr(html_escape(&value.to_display_string())))
			}
		}
		"upper" => Ok(value.preserve_safety(value.to_display_string().to_uppercase())),
		"lower" => Ok(value.preserve_safety(value.to_display_string().to_lowercase())),
		"title" => {
			let s = value.to_display_string();
			let mut out = String::with_capacity(s.len());
			let mut start_word = true;
			for ch in s.chars() {
				if ch.is_alphanumeric() {
					if start_word {
						for up in ch.to_uppercase() {
							out.push(up);
						}
						start_word = false;
					} else {
						for lo in ch.to_lowercase() {
							out.push(lo);
						}
					}
				} else {
					out.push(ch);
					start_word = true;
				}
			}
			Ok(TVal::Str(Cow::Owned(out)))
		}
		"capitalize" => {
			let s = value.to_display_string();
			let mut chars = s.chars();
			let out = match chars.next() {
				Some(first) => {
					let mut buf = String::with_capacity(s.len());
					for up in first.to_uppercase() {
						buf.push(up);
					}
					for ch in chars {
						for lo in ch.to_lowercase() {
							buf.push(lo);
						}
					}
					buf
				}
				None => String::new(),
			};
			Ok(value.preserve_safety(out))
		}
		"trim" => {
			let s = value.to_display_string();
			let trimmed = match pos.first().and_then(TVal::as_str) {
				Some(pat) => s.trim_matches(|ch| pat.contains(ch)),
				None => s.trim(),
			};
			Ok(value.preserve_safety(trimmed.to_string()))
		}
		"replace" => {
			let from = pos
				.first()
				.ok_or_else(|| render_err(line, "`replace` requires `from` and `to` arguments"))?
				.to_display_string();
			let to = pos
				.get(1)
				.ok_or_else(|| render_err(line, "`replace` requires `from` and `to` arguments"))?
				.to_display_string();
			let s = value.to_display_string();
			let replaced = match pos.get(2).and_then(TVal::as_i64) {
				Some(n) if n >= 0 => s.replacen(from.as_str(), &to, n as usize),
				_ => s.replace(from.as_str(), &to),
			};
			Ok(value.preserve_safety(replaced))
		}
		"join" => {
			let sep = pos
				.first()
				.or_else(|| find_kw(kw, "d"))
				.map(TVal::to_display_string)
				.unwrap_or_default();
			let attr = find_kw(kw, "attribute").and_then(TVal::as_str);
			let items = value.into_iter_items(line)?;
			let mut out = String::new();
			for (idx, item) in items.iter().enumerate() {
				if idx > 0 {
					out.push_str(&sep);
				}
				lookup_attr_path(item, attr).write_display(&mut out);
			}
			Ok(TVal::Str(Cow::Owned(out)))
		}
		"split" => {
			let s = value.to_display_string();
			let safe = value.is_safe();
			let sep = pos.first().and_then(|v| {
				(!v.is_null() && !v.is_undefined()).then(|| v.to_display_string())
			});
			let limit = pos
				.get(1)
				.and_then(TVal::as_i64)
				.and_then(|n| (n >= 0).then_some(n as usize + 1));
			let wrap = |part: &str| {
				if safe {
					TVal::SafeStr(part.to_string())
				} else {
					TVal::Str(Cow::Owned(part.to_string()))
				}
			};
			let parts: Vec<TVal<'a>> = match (sep.as_deref(), limit) {
				(None, None) => s.split_whitespace().map(wrap).collect(),
				(Some(sep), None) => s.split(sep).map(wrap).collect(),
				(Some(sep), Some(n)) => s.splitn(n, sep).map(wrap).collect(),
				(None, Some(n)) => split_whitespace_n(&s, n).into_iter().map(wrap).collect(),
			};
			Ok(TVal::List(parts))
		}
		"length" | "count" => {
			let len = match &value {
				TVal::Undefined | TVal::Null => 0,
				TVal::Str(s) => s.chars().count(),
				TVal::SafeStr(s) => s.chars().count(),
				TVal::List(l) => l.len(),
				TVal::JsonArr(l) => l.len(),
				TVal::Map(m) => m.len(),
				TVal::JsonObj(m) => m.len(),
				_ => return Err(render_err(line, "value has no length")),
			};
			Ok(TVal::Int(len as i64))
		}
		"default" | "d" => {
			if pos.len() > 2 {
				return Err(render_err(line, "`default` accepts at most 2 arguments"));
			}
			let other = pos
				.first()
				.or_else(|| find_kw(kw, "default_value"))
				.cloned()
				.unwrap_or(TVal::Str(Cow::Borrowed("")));
			let lax = pos
				.get(1)
				.or_else(|| find_kw(kw, "boolean"))
				.is_some_and(TVal::is_truthy);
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
				Ok(value.preserve_safety(s.chars().rev().collect()))
			} else {
				let mut items = value.into_iter_items(line)?;
				items.reverse();
				Ok(TVal::List(items))
			}
		}
		"sort" => filter_sort(value, pos, kw, line),
		"int" => filter_int(&value, pos, kw, line),
		"float" => filter_float(&value, pos, kw, line),
		"string" => {
			if value.is_string() {
				Ok(value)
			} else {
				Ok(TVal::Str(Cow::Owned(value.to_display_string())))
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
		"round" => filter_round(&value, pos, kw, line),
		"list" => Ok(TVal::List(value.into_iter_items(line)?)),
		"items" => filter_items(value, line),
		"indent" => Ok(filter_indent(&value, pos, kw)),
		"tojson" => filter_tojson(&value, pos, kw, line),
		"unique" => filter_unique(value, kw, line),
		"map" => filter_map(value, pos, kw, line),
		"select" => filter_select_reject(value, pos, true, line),
		"reject" => filter_select_reject(value, pos, false, line),
		other => Err(render_err_named(line, "unknown filter", other)),
	}
}

fn filter_sort<'a>(
	value: TVal<'a>,
	pos: &[TVal<'a>],
	kw: &[(String, TVal<'a>)],
	line: usize,
) -> MdtResult<TVal<'a>> {
	let reverse = pos
		.first()
		.or_else(|| find_kw(kw, "reverse"))
		.is_some_and(TVal::is_truthy);
	let case_sensitive = pos
		.get(1)
		.or_else(|| find_kw(kw, "case_sensitive"))
		.is_some_and(TVal::is_truthy);
	let attribute = pos
		.get(2)
		.or_else(|| find_kw(kw, "attribute"))
		.and_then(TVal::as_str);

	let mut items = value.into_iter_items(line)?;
	items.sort_by(|a, b| {
		let ka = lookup_attr_path(a, attribute);
		let kb = lookup_attr_path(b, attribute);
		let ord = if case_sensitive {
			val_cmp(&ka, &kb)
		} else if let (Some(sa), Some(sb)) = (ka.as_str(), kb.as_str()) {
			sa.bytes()
				.map(|byte| byte.to_ascii_lowercase())
				.cmp(sb.bytes().map(|byte| byte.to_ascii_lowercase()))
		} else {
			val_cmp(&ka, &kb)
		};
		if reverse { ord.reverse() } else { ord }
	});
	Ok(TVal::List(items))
}

fn filter_int<'a>(
	value: &TVal<'a>,
	pos: &[TVal<'a>],
	kw: &[(String, TVal<'a>)],
	line: usize,
) -> MdtResult<TVal<'a>> {
	let default = pos.first().or_else(|| find_kw(kw, "default")).cloned();
	let base = pos
		.get(1)
		.or_else(|| find_kw(kw, "base"))
		.and_then(TVal::as_i64)
		.unwrap_or(10);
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
		let stripped = match base {
			2 => {
				trimmed
					.strip_prefix("0b")
					.or_else(|| trimmed.strip_prefix("0B"))
					.unwrap_or(trimmed)
			}
			8 => {
				trimmed
					.strip_prefix("0o")
					.or_else(|| trimmed.strip_prefix("0O"))
					.unwrap_or(trimmed)
			}
			16 => {
				trimmed
					.strip_prefix("0x")
					.or_else(|| trimmed.strip_prefix("0X"))
					.unwrap_or(trimmed)
			}
			_ => trimmed,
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

fn filter_float<'a>(
	value: &TVal<'a>,
	pos: &[TVal<'a>],
	kw: &[(String, TVal<'a>)],
	line: usize,
) -> MdtResult<TVal<'a>> {
	let default = pos.first().or_else(|| find_kw(kw, "default")).cloned();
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

fn filter_round<'a>(
	value: &TVal<'a>,
	pos: &[TVal<'a>],
	kw: &[(String, TVal<'a>)],
	line: usize,
) -> MdtResult<TVal<'a>> {
	let precision = pos
		.first()
		.or_else(|| find_kw(kw, "precision"))
		.and_then(TVal::as_i64)
		.unwrap_or(0) as i32;
	let method = pos
		.get(1)
		.or_else(|| find_kw(kw, "method"))
		.and_then(TVal::as_str)
		.unwrap_or("common");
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

fn filter_indent<'a>(value: &TVal<'a>, pos: &[TVal<'a>], kw: &[(String, TVal<'a>)]) -> TVal<'a> {
	fn strip_trailing_nl(mut input: &str) -> &str {
		if let Some(s) = input.strip_suffix('\n') {
			input = s;
		}
		if let Some(s) = input.strip_suffix('\r') {
			input = s;
		}
		input
	}
	let width = pos
		.first()
		.or_else(|| find_kw(kw, "width"))
		.and_then(TVal::as_i64)
		.map_or(4usize, |n| n.max(0) as usize);
	let first = pos
		.get(1)
		.or_else(|| find_kw(kw, "first"))
		.is_some_and(TVal::is_truthy);
	let blank = pos
		.get(2)
		.or_else(|| find_kw(kw, "blank"))
		.is_some_and(TVal::is_truthy);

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

fn filter_tojson<'a>(
	value: &TVal<'a>,
	pos: &[TVal<'a>],
	kw: &[(String, TVal<'a>)],
	line: usize,
) -> MdtResult<TVal<'a>> {
	let indent = pos.first().or_else(|| find_kw(kw, "indent"));
	let pretty = match indent {
		None => false,
		Some(v) if v.is_bool() => v.is_truthy(),
		Some(v) => v.as_i64().is_some_and(|n| n > 0),
	};
	let json_val = value.to_json();
	let rendered = if pretty {
		serde_json::to_string_pretty(&json_val)
	} else {
		serde_json::to_string(&json_val)
	}
	.map_err(|_| render_err(line, "unable to format to JSON"))?;
	Ok(TVal::SafeStr(rendered))
}

fn filter_unique<'a>(
	value: TVal<'a>,
	kw: &[(String, TVal<'a>)],
	line: usize,
) -> MdtResult<TVal<'a>> {
	let case_sensitive = find_kw(kw, "case_sensitive").is_some_and(TVal::is_truthy);
	let attribute = find_kw(kw, "attribute").and_then(TVal::as_str);
	let items = value.into_iter_items(line)?;
	let mut out: Vec<TVal<'a>> = Vec::new();
	let mut seen: Vec<TVal<'a>> = Vec::new();
	for item in items {
		let key = lookup_attr_path(&item, attribute);
		let is_dup = seen.iter().any(|existing| {
			if !case_sensitive {
				if let (Some(a), Some(b)) = (existing.as_str(), key.as_str()) {
					return a.eq_ignore_ascii_case(b);
				}
			}
			val_eq(existing, &key)
		});
		if !is_dup {
			seen.push(key);
			out.push(item);
		}
	}
	Ok(TVal::List(out))
}

fn filter_map<'a>(
	value: TVal<'a>,
	pos: &[TVal<'a>],
	kw: &[(String, TVal<'a>)],
	line: usize,
) -> MdtResult<TVal<'a>> {
	let items = value.into_iter_items(line)?;
	if let Some(attr) = find_kw(kw, "attribute").and_then(TVal::as_str) {
		let default = find_kw(kw, "default");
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
	let Some(filter_name) = pos.first().and_then(TVal::as_str) else {
		return Err(render_err(
			line,
			"`map` requires either `attribute=...` or a filter name",
		));
	};
	let mut out = Vec::with_capacity(items.len());
	for item in items {
		out.push(eval_filter(filter_name, item, &pos[1..], kw, line)?);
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
	let mut out = Vec::new();
	if let Some(test_name) = pos.first().and_then(TVal::as_str) {
		for item in items {
			if eval_test(test_name, &item, &pos[1..], line)? == keep_match {
				out.push(item);
			}
		}
	} else {
		for item in items {
			if item.is_truthy() == keep_match {
				out.push(item);
			}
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

fn eval_test(
	name: &str,
	value: &TVal<'_>,
	pos: &[TVal<'_>],
	line: usize,
) -> MdtResult<bool> {
	let req_arg = || -> MdtResult<&TVal<'_>> {
		pos.first()
			.ok_or_else(|| render_err_named(line, "missing argument for test", name))
	};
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
		"startingwith" => {
			let prefix = req_arg()?.to_display_string();
			Ok(value.to_display_string().starts_with(prefix.as_str()))
		}
		"endingwith" => {
			let suffix = req_arg()?.to_display_string();
			Ok(value.to_display_string().ends_with(suffix.as_str()))
		}
		"in" => eval_in(value, req_arg()?, line),
		"eq" | "equalto" | "==" => Ok(val_eq(value, req_arg()?)),
		"ne" | "!=" => Ok(!val_eq(value, req_arg()?)),
		"lt" | "lessthan" | "<" => Ok(val_cmp(value, req_arg()?) == Ordering::Less),
		"le" | "<=" => Ok(val_cmp(value, req_arg()?) != Ordering::Greater),
		"gt" | "greaterthan" | ">" => Ok(val_cmp(value, req_arg()?) == Ordering::Greater),
		"ge" | ">=" => Ok(val_cmp(value, req_arg()?) != Ordering::Less),
		"odd" => Ok(int_is_odd(value) == Some(true)),
		"even" => Ok(int_is_odd(value) == Some(false)),
		"divisibleby" => {
			let other = req_arg()?;
			let is_num = |v: &TVal<'_>| v.is_strict_number() || v.is_bool();
			if !is_num(value) || !is_num(other) {
				return Ok(false);
			}
			if !other.is_truthy() {
				return Err(render_err(line, "division by zero"));
			}
			if let (Some(a), Some(b)) = (value.as_i64(), other.as_i64()) {
				return Ok(b != 0 && a.wrapping_rem(b) == 0);
			}
			let to_f = |v: &TVal<'_>| {
				v.as_f64()
					.or_else(|| v.as_bool().map(|b| if b { 1.0 } else { 0.0 }))
			};
			if let (Some(a), Some(b)) = (to_f(value), to_f(other)) {
				#[allow(clippy::float_cmp)]
				return Ok(b != 0.0 && (a % b) == 0.0);
			}
			Ok(false)
		}
		"true" => Ok(value.as_bool() == Some(true)),
		"false" => Ok(value.as_bool() == Some(false)),
		"lower" => {
			Ok(value.as_str().is_some_and(|s| {
				s.chars().any(char::is_lowercase) && !s.chars().any(char::is_uppercase)
			}))
		}
		"upper" => {
			Ok(value.as_str().is_some_and(|s| {
				s.chars().any(char::is_uppercase) && !s.chars().any(char::is_lowercase)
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
		let overlaid = render_with_overlay("{{ pkg.name }}:{{ crate }}", &data, &[("crate", "core")])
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
		assert_eq!(ok("{{ items[0] }} {{ items[-1] }}", &data), "a d");
		assert_eq!(ok("{{ items[1:3] | join('-') }}", &data), "b-c");
		assert_eq!(ok("{{ items[::-1] | join(',') }}", &data), "d,c,b,a");
		assert_eq!(
			ok("{{ word[1] }} {{ word[-2:] }} {{ word[::-1] }}", &data),
			"é lo olléh"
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
				"{% for x in items %}{{ loop.index }}/{{ loop.length }}:{{ loop.index0 }}:{{ loop.revindex }}:{{ loop.revindex0 }}:{{ loop.first }}:{{ loop.last }}:{{ loop.depth }}:{{ loop.depth0 }}:{{ loop.previtem }}:{{ loop.nextitem }}={{ x }}|{% endfor %}",
				&data
			),
			"1/3:0:3:2:true:false:1:0::b=a|2/3:1:2:1:false:false:1:0:a:c=b|3/3:2:1:0:false:true:1:0:b:=c|"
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
				"{{ a + b }} {{ a - b }} {{ a * b }} {{ a / b }} {{ a // b }} {{ a % b }} {{ 2 ** 3 }}",
				&data
			),
			"9 5 14 3.5 3 1 8"
		);
		assert_eq!(ok("{{ -7 // 2 }} {{ -7 % 2 }}", &data), "-4 1");
		assert_eq!(ok("{{ 'v' ~ 1 ~ '.' ~ 2 }}", &data), "v1.2");
		assert_eq!(ok("{{ 'yes' if a > 5 else 'no' }}", &data), "yes");
		assert_eq!(
			ok("{{ '' or 'fallback' }} {{ 'a' and 'b' }} {{ not false }}", &data),
			"fallback b true"
		);
		assert_eq!(
			ok("{{ 2 in [1, 2] }} {{ 3 not in [1, 2] }}", &data),
			"true true"
		);
		assert_eq!(
			ok("{{ range(1, 6, 2) | join(',') }} {{ range(5, 0, -2) | join(',') }}", &data),
			"1,3,5 5,3,1"
		);
		assert_eq!(
			ok("{{ dict(a=1, b=2)['b'] }}", &data),
			"2"
		);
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
			ok("{{ nums | length }} {{ nums | count }} {{ nums | first }} {{ nums | last }}", &data),
			"4 4 3 1"
		);
		assert_eq!(
			ok("{{ missing | default('x') }} {{ '' | d('y', true) }}", &data),
			"x y"
		);
		assert_eq!(ok("{{ nums | sort | unique | join(',') }}", &data), "1,2,3");
		assert_eq!(
			ok(
				"{{ users | sort(attribute='name') | map(attribute='name') | map('upper') | join(',') }}",
				&data
			),
			"ALICE,BOB"
		);
		assert_eq!(
			ok("{{ nums | select('odd') | join(',') }} {{ [0, 1, '', 'a'] | select | join(',') }}", &data),
			"3,1,1 1,a"
		);
		assert_eq!(
			ok("{{ nums | reject('eq', 1) | join(',') }} {{ [0, 1] | reject | join(',') }}", &data),
			"3,2 0"
		);
		assert_eq!(
			ok("{{ '-5' | int | abs }} {{ '2.56' | float | round(1) }} {{ 1 | string }} {{ 0 | bool }}", &data),
			"5 2.6 1 false"
		);
		assert_eq!(ok("{{ 'ab' | list | join('-') }}", &data), "a-b");
		assert_eq!(
			ok("{% for k, v in obj | items %}{{ k }}{{ v }}{% endfor %}", &data),
			"a1b2"
		);
		assert_eq!(ok("{{ 'a\nb' | indent(2) }}", &data), "a\n  b");
		assert_eq!(
			ok("{{ html | escape }} {{ html | safe is safe }}", &data),
			"&lt;b&gt;a &amp; &#x27;b&#x27;&lt;/b&gt; true"
		);
		assert_eq!(ok("{{ [1, 2] | tojson }}", &data), "[1,2]");
		assert_eq!(
			ok(
				"{{ 4 is even }} {{ 3 is odd }} {{ 6 is divisibleby 3 }} {{ 'abc' is lower }} {{ 'ABC' is upper }} {{ 'hi' is startingwith('h') }} {{ 'hi' is endingwith('i') }} {{ missing is undefined }} {{ s is defined }} {{ none is none }} {{ 'x' is string }} {{ 1 is integer }} {{ 1.5 is float }} {{ 1 is number }} {{ true is boolean }} {{ true is true }} {{ false is false }} {{ nums is sequence }} {{ obj is mapping }} {{ nums is iterable }} {{ 2 is == 2 }} {{ 1 is not == 2 }}",
				&data
			),
			"true true true true true true true true true true true true true true true true true true true true true true"
		);
	}

	#[test]
	fn undeclared_variables_tracks_scopes_and_paths() {
		let vars = undeclared_variables(
			"{% set local = a.b %}{% for item in items %}{{ loop.index }} {{ item.name }} {{ local }} {{ other.x }}{% endfor %}",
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
