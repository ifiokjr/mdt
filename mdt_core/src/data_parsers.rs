//! Lean, zero-external-crate data parsers for INI, KDL v2, and YAML 1.2.
//!
//! Replaces `serde_ini`, `kdl` (67 transitive crates), and `serde-saphyr`
//! (`granit-parser` + `annotate-snippets` + `encoding_rs`), directly producing
//! `serde_json::Value` with minimal binary size and fast parse latency.

use std::collections::HashMap;
use std::collections::HashSet;

use serde_json::Map;
use serde_json::Number;
use serde_json::Value;

use crate::MdtError;
use crate::MdtResult;

fn data_err(path_display: &str, reason: impl Into<String>) -> MdtError {
	MdtError::DataFile {
		path: path_display.to_string(),
		reason: reason.into(),
	}
}

// ===========================================================================
// INI parser
// ===========================================================================

/// Parse an INI document into a `serde_json::Value::Object`.
///
/// Top-level `key = value` entries become string fields on the root object, and
/// `[section]` blocks become nested objects of string fields (matching
/// `serde_ini`'s JSON representation).
pub(crate) fn parse_ini(content: &str, path_display: &str) -> MdtResult<Value> {
	let content = content.strip_prefix('\u{feff}').unwrap_or(content);
	let mut root = Map::new();
	let mut current_section: Option<String> = None;

	for (line_idx, raw_line) in content.lines().enumerate() {
		let line = raw_line.trim();
		if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
			continue;
		}

		if let Some(rest) = line.strip_prefix('[') {
			let Some(section_raw) = rest.strip_suffix(']') else {
				return Err(data_err(
					path_display,
					format!("line {}: unclosed section header `{line}`", line_idx + 1),
				));
			};
			let section = section_raw.trim();
			if section.is_empty() {
				return Err(data_err(
					path_display,
					format!("line {}: empty section header", line_idx + 1),
				));
			}
			let section_name = section.to_string();
			root.entry(section_name.clone())
				.or_insert_with(|| Value::Object(Map::new()));
			current_section = Some(section_name);
			continue;
		}

		let sep = line.find('=').or_else(|| line.find(':'));
		let Some(sep_idx) = sep else {
			return Err(data_err(
				path_display,
				format!(
					"line {}: expected `key = value`, got `{line}`",
					line_idx + 1
				),
			));
		};

		let key = line[..sep_idx].trim();
		if key.is_empty() {
			return Err(data_err(
				path_display,
				format!("line {}: missing key before separator", line_idx + 1),
			));
		}

		let raw_val = line[sep_idx + 1..].trim();
		let val = unquote_ini_value(raw_val);

		if let Some(ref sec) = current_section {
			if let Some(Value::Object(map)) = root.get_mut(sec) {
				map.insert(key.to_string(), Value::String(val));
			}
		} else {
			root.insert(key.to_string(), Value::String(val));
		}
	}

	Ok(Value::Object(root))
}

fn unquote_ini_value(raw: &str) -> String {
	if raw.len() >= 2
		&& ((raw.starts_with('"') && raw.ends_with('"'))
			|| (raw.starts_with('\'') && raw.ends_with('\'')))
	{
		raw[1..raw.len() - 1].to_string()
	} else {
		raw.to_string()
	}
}

// ===========================================================================
// KDL v2 parser
// ===========================================================================

enum KdlVal {
	String(String),
	Integer(i128),
	Float(f64),
	Bool(bool),
	Null,
}

struct KdlEntry {
	name: Option<String>,
	value: KdlVal,
}

struct KdlNode {
	name: String,
	entries: Vec<KdlEntry>,
	children: Option<Vec<KdlNode>>,
}

/// Parse a KDL v2 document into a `serde_json::Value`.
pub(crate) fn parse_kdl(content: &str, path_display: &str) -> MdtResult<Value> {
	let content = content.strip_prefix('\u{feff}').unwrap_or(content);
	let mut parser = KdlParser::new(content, path_display);
	let nodes = parser.parse_document(false)?;
	kdl_nodes_to_value(&nodes, path_display)
}

fn kdl_nodes_to_value(nodes: &[KdlNode], path_display: &str) -> MdtResult<Value> {
	let mut map = Map::new();
	let mut repeated_names = HashSet::new();

	for node in nodes {
		let value = kdl_node_to_value(node, path_display)?;
		match map.entry(node.name.clone()) {
			serde_json::map::Entry::Vacant(entry) => {
				entry.insert(value);
			}
			serde_json::map::Entry::Occupied(mut entry) => {
				if repeated_names.insert(entry.key().clone()) {
					let first = entry.get_mut().take();
					entry.insert(Value::Array(vec![first, value]));
				} else if let Value::Array(items) = entry.get_mut() {
					items.push(value);
				}
			}
		}
	}

	Ok(Value::Object(map))
}

fn kdl_node_to_value(node: &KdlNode, path_display: &str) -> MdtResult<Value> {
	if let Some(children) = &node.children {
		return kdl_nodes_to_value(children, path_display);
	}

	if node.entries.is_empty() {
		return Ok(Value::Null);
	}

	if node.entries.len() == 1 && node.entries[0].name.is_none() {
		return kdl_val_to_json(&node.entries[0].value, path_display);
	}

	if node.entries.iter().all(|e| e.name.is_some()) {
		let mut map = Map::new();
		for entry in &node.entries {
			if let Some(name) = &entry.name {
				map.insert(name.clone(), kdl_val_to_json(&entry.value, path_display)?);
			}
		}
		return Ok(Value::Object(map));
	}

	let values: MdtResult<Vec<Value>> = node
		.entries
		.iter()
		.map(|e| kdl_val_to_json(&e.value, path_display))
		.collect();
	Ok(Value::Array(values?))
}

fn kdl_val_to_json(val: &KdlVal, path_display: &str) -> MdtResult<Value> {
	match val {
		KdlVal::String(s) => Ok(Value::String(s.clone())),
		KdlVal::Integer(i) => {
			Ok(Number::from_i128(*i).map_or_else(|| Value::String(i.to_string()), Value::Number))
		}
		KdlVal::Float(f) => {
			Ok(Value::Number(Number::from_f64(*f).ok_or_else(|| {
				MdtError::UnconvertibleFloat {
					path: path_display.to_string(),
					value: f.to_string(),
				}
			})?))
		}
		KdlVal::Bool(b) => Ok(Value::Bool(*b)),
		KdlVal::Null => Ok(Value::Null),
	}
}

struct KdlParser<'a> {
	src: &'a str,
	pos: usize,
	path_display: &'a str,
}

impl<'a> KdlParser<'a> {
	fn new(src: &'a str, path_display: &'a str) -> Self {
		Self {
			src,
			pos: 0,
			path_display,
		}
	}

	fn rest(&self) -> &'a str {
		&self.src[self.pos..]
	}

	fn peek_char(&self) -> Option<char> {
		self.rest().chars().next()
	}

	fn next_char(&mut self) -> Option<char> {
		let ch = self.peek_char()?;
		self.pos += ch.len_utf8();
		Some(ch)
	}

	fn err(&self, msg: impl Into<String>) -> MdtError {
		data_err(self.path_display, msg)
	}

	fn skip_ws_and_comments(&mut self, allow_newlines: bool) -> MdtResult<()> {
		loop {
			let start = self.pos;
			while let Some(ch) = self.peek_char() {
				if is_kdl_ws(ch) || (allow_newlines && is_kdl_newline(ch)) {
					self.pos += ch.len_utf8();
				} else {
					break;
				}
			}

			let rest = self.rest();
			if rest.starts_with("//") {
				self.pos += 2;
				while let Some(ch) = self.peek_char() {
					if is_kdl_newline(ch) {
						break;
					}
					self.pos += ch.len_utf8();
				}
				continue;
			}
			if rest.starts_with("/*") {
				self.skip_block_comment()?;
				continue;
			}
			if !allow_newlines && rest.starts_with('\\') {
				// Line continuation `\` followed by optional ws/comments and newline.
				let saved = self.pos;
				self.pos += 1;
				self.skip_inline_ws_and_block_comments()?;
				if self.rest().starts_with("//") {
					self.pos += 2;
					while let Some(ch) = self.peek_char() {
						if is_kdl_newline(ch) {
							break;
						}
						self.pos += ch.len_utf8();
					}
				}
				if self.consume_newline() {
					continue;
				}
				self.pos = saved;
			}

			if self.pos == start {
				break;
			}
		}
		Ok(())
	}

	fn skip_inline_ws_and_block_comments(&mut self) -> MdtResult<()> {
		loop {
			let start = self.pos;
			while let Some(ch) = self.peek_char() {
				if is_kdl_ws(ch) {
					self.pos += ch.len_utf8();
				} else {
					break;
				}
			}
			if self.rest().starts_with("/*") {
				self.skip_block_comment()?;
			}
			if self.pos == start {
				break;
			}
		}
		Ok(())
	}

	fn skip_block_comment(&mut self) -> MdtResult<()> {
		self.pos += 2; // consume `/*`
		let mut depth = 1usize;
		while depth > 0 {
			if self.rest().starts_with("/*") {
				self.pos += 2;
				depth += 1;
			} else if self.rest().starts_with("*/") {
				self.pos += 2;
				depth -= 1;
			} else if let Some(ch) = self.next_char() {
				let _ = ch;
			} else {
				return Err(self.err("unterminated KDL block comment"));
			}
		}
		Ok(())
	}

	fn consume_newline(&mut self) -> bool {
		if self.rest().starts_with("\r\n") {
			self.pos += 2;
			true
		} else if let Some(ch) = self.peek_char() {
			if is_kdl_newline(ch) {
				self.pos += ch.len_utf8();
				true
			} else {
				false
			}
		} else {
			false
		}
	}

	fn parse_document(&mut self, inside_braces: bool) -> MdtResult<Vec<KdlNode>> {
		let mut nodes = Vec::new();
		loop {
			self.skip_ws_and_comments(true)?;
			// Skip standalone semicolons.
			while self.peek_char() == Some(';') {
				self.pos += 1;
				self.skip_ws_and_comments(true)?;
			}

			match self.peek_char() {
				None => {
					if inside_braces {
						return Err(self.err("unclosed '{' in KDL document"));
					}
					break;
				}
				Some('}') => {
					if !inside_braces {
						return Err(self.err("unexpected '}' in KDL document"));
					}
					self.pos += 1;
					break;
				}
				_ => {}
			}

			let slashdashed = if self.rest().starts_with("/-") {
				self.pos += 2;
				self.skip_ws_and_comments(true)?;
				true
			} else {
				false
			};

			let node = self.parse_node()?;
			if !slashdashed {
				nodes.push(node);
			}
		}
		Ok(nodes)
	}

	fn parse_node(&mut self) -> MdtResult<KdlNode> {
		// Optional type annotation `(type)` on the node.
		if self.peek_char() == Some('(') {
			self.skip_type_annotation()?;
			self.skip_ws_and_comments(false)?;
		}

		let name = self.parse_string()?;
		let mut entries = Vec::new();
		let mut children: Option<Vec<KdlNode>> = None;

		loop {
			let before_ws = self.pos;
			self.skip_ws_and_comments(false)?;
			let had_space = self.pos > before_ws;

			match self.peek_char() {
				None | Some('}') => break,
				Some(';') => {
					self.pos += 1;
					break;
				}
				Some(ch) if is_kdl_newline(ch) => {
					self.consume_newline();
					break;
				}
				Some('{') => {
					self.pos += 1;
					let child_nodes = self.parse_document(true)?;
					children = Some(child_nodes);
					// After child block, expect terminator or slashdashed blocks.
					self.skip_ws_and_comments(false)?;
					if self.peek_char() == Some(';') {
						self.pos += 1;
					} else if self.peek_char().is_some_and(is_kdl_newline) {
						self.consume_newline();
					} else if matches!(self.peek_char(), None | Some('}')) {
						// OK
					} else if !self.rest().starts_with("/-") {
						return Err(self.err("unexpected token after KDL child block"));
					}
					break;
				}
				_ => {}
			}

			if self.rest().starts_with("/-") {
				self.pos += 2;
				self.skip_ws_and_comments(true)?;
				if self.peek_char() == Some('{') {
					self.pos += 1;
					let _ = self.parse_document(true)?;
				} else {
					let _ = self.parse_entry()?;
				}
				continue;
			}

			if !had_space {
				return Err(self.err("expected whitespace between KDL node entries"));
			}

			let entry = self.parse_entry()?;
			entries.push(entry);
		}

		Ok(KdlNode {
			name,
			entries,
			children,
		})
	}

	fn parse_entry(&mut self) -> MdtResult<KdlEntry> {
		let saved = self.pos;

		// Try property `key=value` first (cannot have a leading type annotation on key).
		if self.peek_char() != Some('(') {
			if let Ok(key) = self.parse_string() {
				let after_key = self.pos;
				self.skip_inline_ws_and_block_comments()?;
				if self.peek_char() == Some('=') {
					self.pos += 1;
					self.skip_inline_ws_and_block_comments()?;
					let value = self.parse_value()?;
					return Ok(KdlEntry {
						name: Some(key),
						value,
					});
				}
				self.pos = after_key;
			}
			self.pos = saved;
		}

		let value = self.parse_value()?;
		Ok(KdlEntry { name: None, value })
	}

	fn skip_type_annotation(&mut self) -> MdtResult<()> {
		self.pos += 1; // consume `(`
		self.skip_ws_and_comments(false)?;
		let _ = self.parse_string()?;
		self.skip_ws_and_comments(false)?;
		if self.peek_char() != Some(')') {
			return Err(self.err("unclosed KDL type annotation '('"));
		}
		self.pos += 1;
		Ok(())
	}

	fn parse_value(&mut self) -> MdtResult<KdlVal> {
		if self.peek_char() == Some('(') {
			self.skip_type_annotation()?;
			self.skip_ws_and_comments(false)?;
		}

		let rest = self.rest();
		if rest.starts_with('#') {
			// Either raw string `#"..."#` or keyword `#true`/`#false`/`#null`/`#inf`/`#-inf`/`#nan`.
			if let Some(raw) = self.try_parse_raw_string()? {
				return Ok(KdlVal::String(raw));
			}
			self.pos += 1; // consume `#`
			let kw_start = self.pos;
			while let Some(ch) = self.peek_char() {
				if is_kdl_ident_char(ch) {
					self.pos += ch.len_utf8();
				} else {
					break;
				}
			}
			let kw = &self.src[kw_start..self.pos];
			return match kw {
				"true" => Ok(KdlVal::Bool(true)),
				"false" => Ok(KdlVal::Bool(false)),
				"null" => Ok(KdlVal::Null),
				"inf" => Ok(KdlVal::Float(f64::INFINITY)),
				"-inf" => Ok(KdlVal::Float(f64::NEG_INFINITY)),
				"nan" => Ok(KdlVal::Float(f64::NAN)),
				other => Err(self.err(format!("unknown KDL keyword `#{other}`"))),
			};
		}

		if rest.starts_with('"') {
			return Ok(KdlVal::String(self.parse_quoted_string()?));
		}

		let start = self.pos;
		let token = self.scan_bare_token()?;
		if let Some(num) = parse_kdl_number(token) {
			return Ok(num);
		}
		// Reject invalid numeric-looking tokens like `123abc` per KDL v2.
		if starts_like_kdl_number(token) {
			return Err(self.err(format!("invalid KDL number `{token}` at byte {start}")));
		}
		Ok(KdlVal::String(token.to_string()))
	}

	fn parse_string(&mut self) -> MdtResult<String> {
		if self.rest().starts_with('#') {
			if let Some(raw) = self.try_parse_raw_string()? {
				return Ok(raw);
			}
			return Err(self.err("expected KDL string, found `#` keyword"));
		}
		if self.rest().starts_with('"') {
			return self.parse_quoted_string();
		}
		let token = self.scan_bare_token()?;
		if starts_like_kdl_number(token) {
			return Err(self.err(format!("expected KDL identifier, found number `{token}`")));
		}
		Ok(token.to_string())
	}

	fn scan_bare_token(&mut self) -> MdtResult<&'a str> {
		let start = self.pos;
		while let Some(ch) = self.peek_char() {
			if is_kdl_ident_char(ch) {
				self.pos += ch.len_utf8();
			} else {
				break;
			}
		}
		if self.pos == start {
			return Err(self.err(format!(
				"unexpected character {:?} in KDL",
				self.peek_char()
			)));
		}
		Ok(&self.src[start..self.pos])
	}

	fn try_parse_raw_string(&mut self) -> MdtResult<Option<String>> {
		let saved = self.pos;
		let mut hashes = 0usize;
		while self.rest().starts_with('#') {
			self.pos += 1;
			hashes += 1;
		}
		if !self.rest().starts_with('"') {
			self.pos = saved;
			return Ok(None);
		}

		let multiline = self.rest().starts_with("\"\"\"");
		if multiline {
			self.pos += 3;
			if !self.consume_newline() {
				return Err(self.err("KDL multiline raw string must start with a newline"));
			}
		} else {
			self.pos += 1;
		}

		let content_start = self.pos;
		let quote_count = if multiline { 3 } else { 1 };
		loop {
			if self.pos >= self.src.len() {
				return Err(self.err("unterminated KDL raw string"));
			}
			if self.rest().starts_with(&"\""[..1].repeat(quote_count)) {
				let after_quotes = self.pos + quote_count;
				if self.src[after_quotes..].starts_with(&"#".repeat(hashes)) {
					let raw = &self.src[content_start..self.pos];
					self.pos = after_quotes + hashes;
					return if multiline {
						dedent_kdl_multiline(raw, self.path_display).map(Some)
					} else {
						Ok(Some(raw.to_string()))
					};
				}
			}
			if let Some(ch) = self.next_char() {
				if !multiline && is_kdl_newline(ch) {
					return Err(self.err("newline inside single-line KDL raw string"));
				}
			}
		}
	}

	fn parse_quoted_string(&mut self) -> MdtResult<String> {
		let multiline = self.rest().starts_with("\"\"\"");
		if multiline {
			self.pos += 3;
			if !self.consume_newline() {
				return Err(self.err("KDL multiline string must start with a newline"));
			}
		} else {
			self.pos += 1;
		}

		let mut out = String::new();
		loop {
			if multiline && self.rest().starts_with("\"\"\"") {
				self.pos += 3;
				return dedent_kdl_multiline(&out, self.path_display);
			}
			let Some(ch) = self.next_char() else {
				return Err(self.err("unterminated KDL string"));
			};
			if !multiline && ch == '"' {
				return Ok(out);
			}
			if !multiline && is_kdl_newline(ch) {
				return Err(self.err("unescaped newline in KDL string"));
			}
			if ch == '\\' {
				let Some(esc) = self.next_char() else {
					return Err(self.err("unterminated escape in KDL string"));
				};
				match esc {
					'n' => out.push('\n'),
					'r' => out.push('\r'),
					't' => out.push('\t'),
					'\\' => out.push('\\'),
					'"' => out.push('"'),
					'b' => out.push('\u{0008}'),
					'f' => out.push('\u{000C}'),
					's' => out.push(' '),
					'/' => out.push('/'),
					'u' => {
						if self.next_char() != Some('{') {
							return Err(self.err("expected '{' after \\u in KDL string"));
						}
						let hex_start = self.pos;
						while let Some(c) = self.peek_char() {
							if c == '}' {
								break;
							}
							self.pos += c.len_utf8();
						}
						let hex = &self.src[hex_start..self.pos];
						if self.next_char() != Some('}') {
							return Err(self.err("unclosed \\u{...} in KDL string"));
						}
						let code = u32::from_str_radix(hex, 16)
							.map_err(|_| self.err(format!("invalid unicode escape `{hex}`")))?;
						let decoded = char::from_u32(code)
							.ok_or_else(|| self.err(format!("invalid unicode scalar `{hex}`")))?;
						out.push(decoded);
					}
					c if is_kdl_ws(c) || is_kdl_newline(c) => {
						// Whitespace escape: skip all following ws and newlines.
						while let Some(w) = self.peek_char() {
							if is_kdl_ws(w) || is_kdl_newline(w) {
								self.pos += w.len_utf8();
							} else {
								break;
							}
						}
					}
					other => return Err(self.err(format!("invalid KDL escape `\\{other}`"))),
				}
			} else {
				out.push(ch);
			}
		}
	}
}

fn dedent_kdl_multiline(raw: &str, path_display: &str) -> MdtResult<String> {
	let Some(last_nl) = raw.rfind('\n') else {
		return Ok(raw.to_string());
	};
	let indent = &raw[last_nl + 1..];
	if !indent.chars().all(is_kdl_ws) {
		return Err(data_err(
			path_display,
			"closing `\"\"\"` in KDL multiline string must be preceded only by whitespace",
		));
	}
	let body = &raw[..last_nl];
	let mut out = String::with_capacity(body.len());
	for (i, line) in body.split('\n').enumerate() {
		if i > 0 {
			out.push('\n');
		}
		let line = line.strip_suffix('\r').unwrap_or(line);
		if line.chars().all(is_kdl_ws) {
			// Whitespace-only lines become empty lines.
		} else if let Some(stripped) = line.strip_prefix(indent) {
			out.push_str(stripped);
		} else {
			return Err(data_err(
				path_display,
				"KDL multiline string line has less indentation than closing delimiter",
			));
		}
	}
	Ok(out)
}

fn is_kdl_ws(ch: char) -> bool {
	matches!(
		ch,
		'\t' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
			..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
	)
}

fn is_kdl_newline(ch: char) -> bool {
	matches!(
		ch,
		'\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
	)
}

fn is_kdl_ident_char(ch: char) -> bool {
	!is_kdl_ws(ch)
		&& !is_kdl_newline(ch)
		&& !matches!(
			ch,
			'(' | ')' | '{' | '}' | '[' | ']' | '/' | '\\' | '"' | '#' | ';' | '='
		)
}

fn starts_like_kdl_number(token: &str) -> bool {
	let bytes = token.as_bytes();
	match bytes.first() {
		Some(b'0'..=b'9') => true,
		Some(b'+' | b'-' | b'.') => matches!(bytes.get(1), Some(b'0'..=b'9')),
		_ => false,
	}
}

fn parse_kdl_number(token: &str) -> Option<KdlVal> {
	if !starts_like_kdl_number(token) {
		return None;
	}
	let (neg, rest) = if let Some(r) = token.strip_prefix('-') {
		(true, r)
	} else if let Some(r) = token.strip_prefix('+') {
		(false, r)
	} else {
		(false, token)
	};

	if let Some(hex) = rest.strip_prefix("0x") {
		let cleaned = strip_underscores(hex)?;
		let mag = i128::from_str_radix(&cleaned, 16).ok()?;
		return Some(KdlVal::Integer(if neg { -mag } else { mag }));
	}
	if let Some(oct) = rest.strip_prefix("0o") {
		let cleaned = strip_underscores(oct)?;
		let mag = i128::from_str_radix(&cleaned, 8).ok()?;
		return Some(KdlVal::Integer(if neg { -mag } else { mag }));
	}
	if let Some(bin) = rest.strip_prefix("0b") {
		let cleaned = strip_underscores(bin)?;
		let mag = i128::from_str_radix(&cleaned, 2).ok()?;
		return Some(KdlVal::Integer(if neg { -mag } else { mag }));
	}

	let cleaned = strip_underscores(rest)?;
	if cleaned.contains('.') || cleaned.contains('e') || cleaned.contains('E') {
		let f: f64 = cleaned.parse().ok()?;
		Some(KdlVal::Float(if neg { -f } else { f }))
	} else {
		let mag: i128 = cleaned.parse().ok()?;
		Some(KdlVal::Integer(if neg { -mag } else { mag }))
	}
}

fn strip_underscores(s: &str) -> Option<String> {
	if s.is_empty() || s.starts_with('_') {
		return None;
	}
	let out: String = s.chars().filter(|&c| c != '_').collect();
	if out.is_empty() { None } else { Some(out) }
}

// ===========================================================================
// YAML 1.2 parser
// ===========================================================================

/// Parse a YAML 1.2 document into a `serde_json::Value`.
pub(crate) fn parse_yaml(content: &str, path_display: &str) -> MdtResult<Value> {
	let content = content.strip_prefix('\u{feff}').unwrap_or(content);
	let lines: Vec<&str> = content
		.lines()
		.map(|l| l.strip_suffix('\r').unwrap_or(l))
		.collect();

	let mut parser = YamlParser {
		lines,
		idx: 0,
		path_display,
		anchors: HashMap::new(),
	};

	parser.skip_blank_and_comments();
	// Skip YAML directives (`%YAML ...`, `%TAG ...`) and document start `---`.
	while parser.idx < parser.lines.len() {
		let trimmed = parser.lines[parser.idx].trim();
		if trimmed.starts_with('%') {
			parser.idx += 1;
			parser.skip_blank_and_comments();
		} else if trimmed == "---" || trimmed.starts_with("--- ") {
			let after = trimmed.strip_prefix("---").unwrap_or("").trim();
			if !after.is_empty() && !after.starts_with('#') {
				let val = parser.parse_inline_value(after, 0)?;
				return Ok(val);
			}
			parser.idx += 1;
			parser.skip_blank_and_comments();
			break;
		} else {
			break;
		}
	}

	if parser.idx >= parser.lines.len() {
		return Ok(Value::Null);
	}
	if parser.lines[parser.idx].trim() == "..." {
		return Ok(Value::Null);
	}

	let base_indent = count_indent(parser.lines[parser.idx]);
	parser.parse_block_node(base_indent)
}

struct YamlParser<'a> {
	lines: Vec<&'a str>,
	idx: usize,
	path_display: &'a str,
	anchors: HashMap<String, Value>,
}

impl YamlParser<'_> {
	fn err(&self, msg: impl Into<String>) -> MdtError {
		data_err(self.path_display, msg)
	}

	fn skip_blank_and_comments(&mut self) {
		while self.idx < self.lines.len() {
			let trimmed = self.lines[self.idx].trim();
			if trimmed.is_empty() || trimmed.starts_with('#') {
				self.idx += 1;
			} else {
				break;
			}
		}
	}

	fn parse_block_node(&mut self, min_indent: usize) -> MdtResult<Value> {
		self.skip_blank_and_comments();
		if self.idx >= self.lines.len() {
			return Ok(Value::Null);
		}
		let line = self.lines[self.idx];
		let indent = count_indent(line);
		if indent < min_indent {
			return Ok(Value::Null);
		}
		let trimmed = line[indent..].trim_end();
		if trimmed == "..." || trimmed == "---" {
			return Ok(Value::Null);
		}

		// Flow collection at block level (may span multiple lines).
		if trimmed.starts_with('{') || trimmed.starts_with('[') {
			return self.parse_multiline_flow();
		}

		if is_sequence_item(trimmed) {
			return self.parse_block_sequence(indent);
		}

		if split_mapping_key_value(trimmed).is_some() {
			return self.parse_block_mapping(indent);
		}

		// Standalone scalar line (possibly with anchor/tag or block scalar).
		self.idx += 1;
		self.parse_inline_value(trimmed, indent)
	}

	fn parse_block_sequence(&mut self, seq_indent: usize) -> MdtResult<Value> {
		let mut items = Vec::new();
		loop {
			self.skip_blank_and_comments();
			if self.idx >= self.lines.len() {
				break;
			}
			let line = self.lines[self.idx];
			let indent = count_indent(line);
			if indent < seq_indent {
				break;
			}
			if indent > seq_indent {
				return Err(self.err(format!(
					"line {}: unexpected indentation in YAML sequence",
					self.idx + 1
				)));
			}
			let rest = line[indent..].trim_end();
			if rest == "..." || rest == "---" {
				break;
			}
			if !is_sequence_item(rest) {
				break;
			}

			let after_dash = rest.strip_prefix('-').unwrap_or("");
			let spaces_after_dash = after_dash.len() - after_dash.trim_start_matches(' ').len();
			let content_indent = indent + 1 + spaces_after_dash;
			let item_text = after_dash.trim();

			self.idx += 1;

			let value = if item_text.is_empty() || item_text.starts_with('#') {
				self.skip_blank_and_comments();
				if self.idx < self.lines.len() && count_indent(self.lines[self.idx]) > seq_indent {
					let child_indent = count_indent(self.lines[self.idx]);
					self.parse_block_node(child_indent)?
				} else {
					Value::Null
				}
			} else if is_sequence_item(item_text) {
				// Compact nested sequence `- - item`.
				self.parse_compact_sequence_item(item_text, content_indent)?
			} else if let Some((k_raw, v_raw)) = split_mapping_key_value(item_text) {
				// Compact nested mapping `- key: val\n  key2: val2`.
				self.parse_compact_mapping(k_raw, v_raw, content_indent)?
			} else if item_text.starts_with('{') || item_text.starts_with('[') {
				self.idx -= 1;
				// Parse flow starting from item_text slice.
				let mut flow_buf = item_text.to_string();
				self.idx += 1;
				self.finish_flow_buffer(&mut flow_buf)?;
				self.parse_flow_str(&flow_buf)?
			} else {
				self.parse_inline_value(item_text, content_indent)?
			};

			items.push(value);
		}
		Ok(Value::Array(items))
	}

	fn parse_compact_sequence_item(
		&mut self,
		first_item_text: &str,
		indent: usize,
	) -> MdtResult<Value> {
		let after_dash = first_item_text.strip_prefix('-').unwrap_or("");
		let spaces = after_dash.len() - after_dash.trim_start_matches(' ').len();
		let inner_indent = indent + 1 + spaces;
		let inner_text = after_dash.trim();

		let first = if inner_text.is_empty() || inner_text.starts_with('#') {
			self.skip_blank_and_comments();
			if self.idx < self.lines.len() && count_indent(self.lines[self.idx]) > indent {
				let child_indent = count_indent(self.lines[self.idx]);
				self.parse_block_node(child_indent)?
			} else {
				Value::Null
			}
		} else if let Some((k, v)) = split_mapping_key_value(inner_text) {
			self.parse_compact_mapping(k, v, inner_indent)?
		} else {
			self.parse_inline_value(inner_text, inner_indent)?
		};

		let mut items = vec![first];
		// Collect any sibling items indented at `indent`.
		self.skip_blank_and_comments();
		if self.idx < self.lines.len()
			&& count_indent(self.lines[self.idx]) == indent
			&& is_sequence_item(self.lines[self.idx][indent..].trim_end())
		{
			if let Value::Array(rest) = self.parse_block_sequence(indent)? {
				items.extend(rest);
			}
		}
		Ok(Value::Array(items))
	}

	fn parse_compact_mapping(
		&mut self,
		first_key_raw: &str,
		first_val_raw: &str,
		map_indent: usize,
	) -> MdtResult<Value> {
		let mut map = Map::new();
		self.insert_mapping_entry(&mut map, first_key_raw, first_val_raw, map_indent)?;

		loop {
			self.skip_blank_and_comments();
			if self.idx >= self.lines.len() {
				break;
			}
			let line = self.lines[self.idx];
			let indent = count_indent(line);
			if indent < map_indent {
				break;
			}
			if indent > map_indent {
				return Err(self.err(format!(
					"line {}: unexpected indentation in YAML mapping",
					self.idx + 1
				)));
			}
			let trimmed = line[indent..].trim_end();
			if trimmed == "..." || trimmed == "---" || is_sequence_item(trimmed) {
				break;
			}
			let Some((k_raw, v_raw)) = split_mapping_key_value(trimmed) else {
				return Err(self.err(format!(
					"line {}: expected `key: value` in YAML mapping",
					self.idx + 1
				)));
			};
			self.idx += 1;
			self.insert_mapping_entry(&mut map, k_raw, v_raw, map_indent)?;
		}

		Ok(Value::Object(map))
	}

	fn parse_block_mapping(&mut self, map_indent: usize) -> MdtResult<Value> {
		let mut map = Map::new();
		loop {
			self.skip_blank_and_comments();
			if self.idx >= self.lines.len() {
				break;
			}
			let line = self.lines[self.idx];
			let indent = count_indent(line);
			if indent < map_indent {
				break;
			}
			if indent > map_indent {
				return Err(self.err(format!(
					"line {}: unexpected indentation in YAML mapping",
					self.idx + 1
				)));
			}
			let trimmed = line[indent..].trim_end();
			if trimmed == "..." || trimmed == "---" {
				break;
			}
			let Some((k_raw, v_raw)) = split_mapping_key_value(trimmed) else {
				return Err(self.err(format!(
					"line {}: expected `key: value` in YAML mapping",
					self.idx + 1
				)));
			};
			self.idx += 1;
			self.insert_mapping_entry(&mut map, k_raw, v_raw, map_indent)?;
		}
		Ok(Value::Object(map))
	}

	fn insert_mapping_entry(
		&mut self,
		map: &mut Map<String, Value>,
		k_raw: &str,
		v_raw: &str,
		map_indent: usize,
	) -> MdtResult<()> {
		let key = self.parse_yaml_key(k_raw)?;
		let v_trimmed = v_raw.trim();

		// Extract optional anchor (`&anchor`) before empty/nested value.
		let (anchor, v_after_anchor) = split_anchor_prefix(v_trimmed);

		let val = if v_after_anchor.is_empty() || v_after_anchor.starts_with('#') {
			self.skip_blank_and_comments();
			if self.idx < self.lines.len() {
				let next_indent = count_indent(self.lines[self.idx]);
				let next_trimmed = self.lines[self.idx][next_indent..].trim_end();
				// YAML allows block sequences at the SAME indent as the mapping key!
				if next_indent > map_indent
					|| (next_indent == map_indent && is_sequence_item(next_trimmed))
				{
					self.parse_block_node(next_indent)?
				} else {
					Value::Null
				}
			} else {
				Value::Null
			}
		} else if is_block_scalar_header(v_after_anchor) {
			self.parse_block_scalar(v_after_anchor, map_indent)?
		} else if v_after_anchor.starts_with('{') || v_after_anchor.starts_with('[') {
			let mut buf = v_after_anchor.to_string();
			self.finish_flow_buffer(&mut buf)?;
			self.parse_flow_str(&buf)?
		} else {
			self.parse_inline_value(v_after_anchor, map_indent)?
		};

		if let Some(anchor_name) = anchor {
			self.anchors.insert(anchor_name.to_string(), val.clone());
		}

		// Handle YAML merge key `<<`.
		if key == "<<" {
			match val {
				Value::Object(merged) => {
					for (mk, mv) in merged {
						map.entry(mk).or_insert(mv);
					}
					return Ok(());
				}
				Value::Array(items) => {
					for item in items {
						if let Value::Object(merged) = item {
							for (mk, mv) in merged {
								map.entry(mk).or_insert(mv);
							}
						}
					}
					return Ok(());
				}
				_ => {}
			}
		}

		map.insert(key, val);
		Ok(())
	}

	fn parse_yaml_key(&self, raw: &str) -> MdtResult<String> {
		let trimmed = raw.trim();
		if trimmed.is_empty() {
			return Err(self.err("empty mapping key in YAML"));
		}
		if trimmed.starts_with('"') {
			let (s, rest) = parse_yaml_double_quoted(trimmed, self.path_display)?;
			if !rest.trim().is_empty() {
				return Err(self.err("trailing characters after double-quoted YAML key"));
			}
			return Ok(s);
		}
		if trimmed.starts_with('\'') {
			let (s, rest) = parse_yaml_single_quoted(trimmed, self.path_display)?;
			if !rest.trim().is_empty() {
				return Err(self.err("trailing characters after single-quoted YAML key"));
			}
			return Ok(s);
		}
		Ok(trimmed.to_string())
	}

	fn parse_inline_value(&mut self, raw: &str, parent_indent: usize) -> MdtResult<Value> {
		let trimmed = raw.trim();
		let (anchor, rest) = split_anchor_prefix(trimmed);
		let rest = strip_yaml_tag_prefix(rest);

		let val = if rest.is_empty() || rest.starts_with('#') {
			Value::Null
		} else if is_block_scalar_header(rest) {
			self.parse_block_scalar(rest, parent_indent)?
		} else if let Some(alias_name) = rest.strip_prefix('*') {
			let alias = strip_inline_comment(alias_name).trim();
			self.anchors
				.get(alias)
				.cloned()
				.ok_or_else(|| self.err(format!("unknown YAML alias `*{alias}`")))?
		} else if rest.starts_with('"') {
			let (s, tail) = parse_yaml_double_quoted(rest, self.path_display)?;
			let tail = tail.trim();
			if !tail.is_empty() && !tail.starts_with('#') {
				return Err(self.err(format!(
					"unexpected trailing text after quoted string: `{tail}`"
				)));
			}
			Value::String(s)
		} else if rest.starts_with('\'') {
			let (s, tail) = parse_yaml_single_quoted(rest, self.path_display)?;
			let tail = tail.trim();
			if !tail.is_empty() && !tail.starts_with('#') {
				return Err(self.err(format!(
					"unexpected trailing text after quoted string: `{tail}`"
				)));
			}
			Value::String(s)
		} else if rest.starts_with('{') || rest.starts_with('[') {
			let mut buf = rest.to_string();
			self.finish_flow_buffer(&mut buf)?;
			self.parse_flow_str(&buf)?
		} else {
			let scalar = strip_inline_comment(rest).trim_end();
			// Check for multi-line plain scalar continuation lines (more indented).
			let mut combined = scalar.to_string();
			while self.idx < self.lines.len() {
				let next_line = self.lines[self.idx];
				let next_trimmed = next_line.trim();
				if next_trimmed.is_empty() || next_trimmed.starts_with('#') {
					break;
				}
				let next_indent = count_indent(next_line);
				if next_indent <= parent_indent {
					break;
				}
				if is_sequence_item(next_trimmed) || split_mapping_key_value(next_trimmed).is_some()
				{
					break;
				}
				combined.push(' ');
				combined.push_str(strip_inline_comment(next_trimmed).trim_end());
				self.idx += 1;
			}
			parse_yaml_plain_scalar(&combined)
		};

		if let Some(anchor_name) = anchor {
			self.anchors.insert(anchor_name.to_string(), val.clone());
		}
		Ok(val)
	}

	fn parse_block_scalar(&mut self, header: &str, parent_indent: usize) -> MdtResult<Value> {
		let header = strip_inline_comment(header).trim();
		let folded = header.starts_with('>');
		let indicators = &header[1..];

		let mut chomp = 0i8; // 0 = clip, -1 = strip, 1 = keep
		let mut explicit_indent: Option<usize> = None;
		for ch in indicators.chars() {
			match ch {
				'-' => chomp = -1,
				'+' => chomp = 1,
				'1'..='9' => explicit_indent = Some((ch as u8 - b'0') as usize),
				' ' | '\t' => {}
				_ => {
					return Err(self.err(format!("invalid YAML block scalar header `{header}`")));
				}
			}
		}

		let mut raw_lines: Vec<&str> = Vec::new();
		let mut block_indent: Option<usize> = explicit_indent.map(|n| parent_indent + n);

		while self.idx < self.lines.len() {
			let line = self.lines[self.idx];
			let trimmed = line.trim();
			if trimmed.is_empty() {
				raw_lines.push("");
				self.idx += 1;
				continue;
			}
			let indent = count_indent(line);
			let target_indent = if let Some(ind) = block_indent {
				ind
			} else {
				if indent <= parent_indent {
					break;
				}
				block_indent = Some(indent);
				indent
			};
			if indent < target_indent {
				break;
			}
			raw_lines.push(&line[target_indent..]);
			self.idx += 1;
		}

		let mut trailing_empty = 0usize;
		while raw_lines.last() == Some(&"") {
			raw_lines.pop();
			trailing_empty += 1;
		}

		let mut out = String::new();
		if folded {
			for (i, &line) in raw_lines.iter().enumerate() {
				if i > 0 {
					let prev = raw_lines[i - 1];
					let prev_more_indented = prev.starts_with(' ') || prev.starts_with('\t');
					let curr_more_indented = line.starts_with(' ') || line.starts_with('\t');
					if line.is_empty()
						|| prev.is_empty()
						|| prev_more_indented
						|| curr_more_indented
					{
						out.push('\n');
					} else {
						out.push(' ');
					}
				}
				out.push_str(line);
			}
		} else {
			for (i, &line) in raw_lines.iter().enumerate() {
				if i > 0 {
					out.push('\n');
				}
				out.push_str(line);
			}
		}

		match chomp {
			-1 => {}
			1 => {
				if !raw_lines.is_empty() || trailing_empty > 0 {
					out.push('\n');
				}
				for _ in 0..trailing_empty {
					out.push('\n');
				}
			}
			_ => {
				if !raw_lines.is_empty() {
					out.push('\n');
				}
			}
		}

		Ok(Value::String(out))
	}

	fn parse_multiline_flow(&mut self) -> MdtResult<Value> {
		let mut buf = self.lines[self.idx].trim().to_string();
		self.idx += 1;
		self.finish_flow_buffer(&mut buf)?;
		self.parse_flow_str(&buf)
	}

	fn finish_flow_buffer(&mut self, buf: &mut String) -> MdtResult<()> {
		while !flow_delimiters_balanced(buf) {
			if self.idx >= self.lines.len() {
				return Err(self.err("unclosed YAML flow collection"));
			}
			buf.push('\n');
			buf.push_str(self.lines[self.idx]);
			self.idx += 1;
		}
		Ok(())
	}

	fn parse_flow_str(&self, s: &str) -> MdtResult<Value> {
		let mut fp = YamlFlowParser {
			src: s,
			pos: 0,
			path_display: self.path_display,
			anchors: &self.anchors,
		};
		let val = fp.parse_value()?;
		fp.skip_ws();
		if fp.pos < fp.src.len() && !fp.rest().starts_with('#') {
			return Err(self.err("unexpected trailing tokens after YAML flow value"));
		}
		Ok(val)
	}
}

struct YamlFlowParser<'a> {
	src: &'a str,
	pos: usize,
	path_display: &'a str,
	anchors: &'a HashMap<String, Value>,
}

impl<'a> YamlFlowParser<'a> {
	fn rest(&self) -> &'a str {
		&self.src[self.pos..]
	}

	fn err(&self, msg: impl Into<String>) -> MdtError {
		data_err(self.path_display, msg)
	}

	fn skip_ws(&mut self) {
		loop {
			let start = self.pos;
			while let Some(b) = self.src.as_bytes().get(self.pos) {
				if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
					self.pos += 1;
				} else {
					break;
				}
			}
			if self.rest().starts_with('#') {
				while let Some(b) = self.src.as_bytes().get(self.pos) {
					self.pos += 1;
					if *b == b'\n' {
						break;
					}
				}
			}
			if self.pos == start {
				break;
			}
		}
	}

	fn parse_value(&mut self) -> MdtResult<Value> {
		self.skip_ws();
		let rest = self.rest();
		if rest.starts_with('[') {
			self.parse_array()
		} else if rest.starts_with('{') {
			self.parse_object()
		} else if rest.starts_with('"') {
			let (s, tail) = parse_yaml_double_quoted(rest, self.path_display)?;
			self.pos = self.src.len() - tail.len();
			Ok(Value::String(s))
		} else if rest.starts_with('\'') {
			let (s, tail) = parse_yaml_single_quoted(rest, self.path_display)?;
			self.pos = self.src.len() - tail.len();
			Ok(Value::String(s))
		} else if rest.starts_with('*') {
			self.pos += 1;
			let start = self.pos;
			while let Some(b) = self.src.as_bytes().get(self.pos) {
				if matches!(b, b',' | b']' | b'}' | b' ' | b'\t' | b'\n' | b'\r') {
					break;
				}
				self.pos += 1;
			}
			let name = &self.src[start..self.pos];
			self.anchors
				.get(name)
				.cloned()
				.ok_or_else(|| self.err(format!("unknown YAML alias `*{name}`")))
		} else {
			let start = self.pos;
			while let Some(b) = self.src.as_bytes().get(self.pos) {
				if matches!(b, b',' | b']' | b'}') {
					break;
				}
				self.pos += 1;
			}
			let raw = self.src[start..self.pos].trim();
			Ok(parse_yaml_plain_scalar(raw))
		}
	}

	fn parse_array(&mut self) -> MdtResult<Value> {
		self.pos += 1; // `[`
		let mut items = Vec::new();
		loop {
			self.skip_ws();
			if self.rest().starts_with(']') {
				self.pos += 1;
				return Ok(Value::Array(items));
			}
			if self.pos >= self.src.len() {
				return Err(self.err("unclosed '[' in YAML flow sequence"));
			}
			let val = self.parse_value()?;
			items.push(val);
			self.skip_ws();
			if self.rest().starts_with(',') {
				self.pos += 1;
			} else if self.rest().starts_with(']') {
				self.pos += 1;
				return Ok(Value::Array(items));
			} else {
				return Err(self.err("expected ',' or ']' in YAML flow sequence"));
			}
		}
	}

	fn parse_object(&mut self) -> MdtResult<Value> {
		self.pos += 1; // `{`
		let mut map = Map::new();
		loop {
			self.skip_ws();
			if self.rest().starts_with('}') {
				self.pos += 1;
				return Ok(Value::Object(map));
			}
			if self.pos >= self.src.len() {
				return Err(self.err("unclosed '{' in YAML flow mapping"));
			}
			let key = self.parse_flow_key()?;
			self.skip_ws();
			if !self.rest().starts_with(':') {
				return Err(self.err("expected ':' after key in YAML flow mapping"));
			}
			self.pos += 1;
			self.skip_ws();
			let val = if self.rest().starts_with(',') || self.rest().starts_with('}') {
				Value::Null
			} else {
				self.parse_value()?
			};
			map.insert(key, val);
			self.skip_ws();
			if self.rest().starts_with(',') {
				self.pos += 1;
			} else if self.rest().starts_with('}') {
				self.pos += 1;
				return Ok(Value::Object(map));
			} else {
				return Err(self.err("expected ',' or '}' in YAML flow mapping"));
			}
		}
	}

	fn parse_flow_key(&mut self) -> MdtResult<String> {
		self.skip_ws();
		let rest = self.rest();
		if rest.starts_with('"') {
			let (s, tail) = parse_yaml_double_quoted(rest, self.path_display)?;
			self.pos = self.src.len() - tail.len();
			return Ok(s);
		}
		if rest.starts_with('\'') {
			let (s, tail) = parse_yaml_single_quoted(rest, self.path_display)?;
			self.pos = self.src.len() - tail.len();
			return Ok(s);
		}
		let start = self.pos;
		while let Some(b) = self.src.as_bytes().get(self.pos) {
			if matches!(b, b':' | b',' | b'}') {
				break;
			}
			self.pos += 1;
		}
		let key = self.src[start..self.pos].trim();
		if key.is_empty() {
			return Err(self.err("empty key in YAML flow mapping"));
		}
		Ok(key.to_string())
	}
}

fn count_indent(line: &str) -> usize {
	line.bytes().take_while(|&b| b == b' ').count()
}

fn is_sequence_item(trimmed: &str) -> bool {
	trimmed == "-" || trimmed.starts_with("- ") || trimmed.starts_with("-\t")
}

fn is_block_scalar_header(s: &str) -> bool {
	let s = strip_inline_comment(s).trim();
	let Some(first) = s.as_bytes().first() else {
		return false;
	};
	if !matches!(first, b'|' | b'>') {
		return false;
	}
	s[1..]
		.chars()
		.all(|c| matches!(c, '-' | '+' | '1'..='9' | ' ' | '\t'))
}

fn split_anchor_prefix(s: &str) -> (Option<&str>, &str) {
	if let Some(rest) = s.strip_prefix('&') {
		let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
		if end > 0 {
			return (Some(&rest[..end]), rest[end..].trim_start());
		}
	}
	(None, s)
}

fn strip_yaml_tag_prefix(s: &str) -> &str {
	if s.starts_with('!') {
		if let Some(ws) = s.find(|c: char| c.is_whitespace()) {
			return s[ws..].trim_start();
		}
	}
	s
}

/// Split `key: value` at the first unquoted `:` followed by space, tab, or EOL.
fn split_mapping_key_value(line: &str) -> Option<(&str, &str)> {
	let bytes = line.as_bytes();
	let mut i = 0;
	let mut in_single = false;
	let mut in_double = false;
	let mut flow_depth = 0usize;

	while i < bytes.len() {
		let b = bytes[i];
		if in_double {
			if b == b'\\' {
				i += 2;
				continue;
			}
			if b == b'"' {
				in_double = false;
			}
			i += 1;
			continue;
		}
		if in_single {
			if b == b'\'' {
				if bytes.get(i + 1) == Some(&b'\'') {
					i += 2;
					continue;
				}
				in_single = false;
			}
			i += 1;
			continue;
		}
		match b {
			b'"' => in_double = true,
			b'\'' => in_single = true,
			b'[' | b'{' => flow_depth += 1,
			b']' | b'}' => flow_depth = flow_depth.saturating_sub(1),
			b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => break,
			b':' if flow_depth == 0 => {
				let next = bytes.get(i + 1);
				if matches!(next, None | Some(b' ' | b'\t')) {
					return Some((&line[..i], &line[i + 1..]));
				}
			}
			_ => {}
		}
		i += 1;
	}
	None
}

fn strip_inline_comment(s: &str) -> &str {
	let bytes = s.as_bytes();
	for i in 0..bytes.len() {
		if bytes[i] == b'#' && (i == 0 || matches!(bytes[i - 1], b' ' | b'\t')) {
			return &s[..i];
		}
	}
	s
}

fn flow_delimiters_balanced(s: &str) -> bool {
	let bytes = s.as_bytes();
	let mut i = 0;
	let mut depth = 0i32;
	let mut in_single = false;
	let mut in_double = false;

	while i < bytes.len() {
		let b = bytes[i];
		if in_double {
			if b == b'\\' {
				i += 2;
				continue;
			}
			if b == b'"' {
				in_double = false;
			}
			i += 1;
			continue;
		}
		if in_single {
			if b == b'\'' {
				if bytes.get(i + 1) == Some(&b'\'') {
					i += 2;
					continue;
				}
				in_single = false;
			}
			i += 1;
			continue;
		}
		match b {
			b'"' => in_double = true,
			b'\'' => in_single = true,
			b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n') => {
				while i < bytes.len() && bytes[i] != b'\n' {
					i += 1;
				}
				continue;
			}
			b'[' | b'{' => depth += 1,
			b']' | b'}' => depth -= 1,
			_ => {}
		}
		i += 1;
	}
	!in_single && !in_double && depth <= 0
}

fn parse_yaml_double_quoted<'a>(
	input: &'a str,
	path_display: &str,
) -> MdtResult<(String, &'a str)> {
	let mut chars = input.char_indices();
	let _ = chars.next(); // consume leading `"`
	let mut out = String::new();

	while let Some((idx, ch)) = chars.next() {
		if ch == '"' {
			return Ok((out, &input[idx + 1..]));
		}
		if ch == '\\' {
			let Some((_, esc)) = chars.next() else {
				return Err(data_err(path_display, "unterminated escape in YAML string"));
			};
			match esc {
				'0' => out.push('\0'),
				'a' => out.push('\u{0007}'),
				'b' => out.push('\u{0008}'),
				't' | '\t' => out.push('\t'),
				'n' => out.push('\n'),
				'v' => out.push('\u{000B}'),
				'f' => out.push('\u{000C}'),
				'r' => out.push('\r'),
				'e' => out.push('\u{001B}'),
				' ' => out.push(' '),
				'"' => out.push('"'),
				'/' => out.push('/'),
				'\\' => out.push('\\'),
				'N' => out.push('\u{0085}'),
				'_' => out.push('\u{00A0}'),
				'x' => out.push(take_hex_char(&mut chars, 2, path_display)?),
				'u' => out.push(take_hex_char(&mut chars, 4, path_display)?),
				'U' => out.push(take_hex_char(&mut chars, 8, path_display)?),
				'\n' => {}
				other => {
					return Err(data_err(
						path_display,
						format!("invalid YAML escape `\\{other}`"),
					));
				}
			}
		} else {
			out.push(ch);
		}
	}

	Err(data_err(
		path_display,
		"unterminated double-quoted YAML string",
	))
}

fn take_hex_char(
	chars: &mut std::str::CharIndices<'_>,
	count: usize,
	path_display: &str,
) -> MdtResult<char> {
	let mut hex = String::with_capacity(count);
	for _ in 0..count {
		let Some((_, c)) = chars.next() else {
			return Err(data_err(
				path_display,
				"truncated hex escape in YAML string",
			));
		};
		hex.push(c);
	}
	let code = u32::from_str_radix(&hex, 16)
		.map_err(|_| data_err(path_display, format!("invalid hex escape `{hex}`")))?;
	char::from_u32(code)
		.ok_or_else(|| data_err(path_display, format!("invalid unicode scalar `{hex}`")))
}

fn parse_yaml_single_quoted<'a>(
	input: &'a str,
	path_display: &str,
) -> MdtResult<(String, &'a str)> {
	let bytes = input.as_bytes();
	let mut i = 1; // skip opening `'`
	let mut out = String::new();
	while i < bytes.len() {
		if bytes[i] == b'\'' {
			if bytes.get(i + 1) == Some(&b'\'') {
				out.push('\'');
				i += 2;
				continue;
			}
			return Ok((out, &input[i + 1..]));
		}
		let ch = input[i..].chars().next().unwrap_or('\0');
		out.push(ch);
		i += ch.len_utf8();
	}
	Err(data_err(
		path_display,
		"unterminated single-quoted YAML string",
	))
}

fn parse_yaml_plain_scalar(s: &str) -> Value {
	match s {
		"" | "null" | "Null" | "NULL" | "~" => return Value::Null,
		"true" | "True" | "TRUE" => return Value::Bool(true),
		"false" | "False" | "FALSE" => return Value::Bool(false),
		_ => {}
	}

	// Hex / octal integers (YAML 1.2 Core Schema).
	if let Some(hex) = s.strip_prefix("0x") {
		if let Ok(v) = u64::from_str_radix(hex, 16) {
			return Value::Number(v.into());
		}
	}
	if let Some(oct) = s.strip_prefix("0o") {
		if let Ok(v) = u64::from_str_radix(oct, 8) {
			return Value::Number(v.into());
		}
	}

	// Decimal integer (avoid matching version numbers like `2.0.0` or leading-zero strings like `0123`).
	if is_yaml_int_syntax(s) {
		if let Ok(v) = s.parse::<i64>() {
			return Value::Number(v.into());
		}
		if let Ok(v) = s.parse::<u64>() {
			return Value::Number(v.into());
		}
	}

	// Decimal float (exactly one `.` or exponent, strictly numeric).
	if is_yaml_float_syntax(s) {
		if let Ok(f) = s.parse::<f64>() {
			if let Some(n) = Number::from_f64(f) {
				return Value::Number(n);
			}
		}
	}

	Value::String(s.to_string())
}

fn is_yaml_int_syntax(s: &str) -> bool {
	let rest = s.strip_prefix(['+', '-']).unwrap_or(s);
	!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
}

fn is_yaml_float_syntax(s: &str) -> bool {
	let rest = s.strip_prefix(['+', '-']).unwrap_or(s);
	if rest.is_empty() {
		return false;
	}
	let mut saw_dot = false;
	let mut saw_exp = false;
	let mut saw_digit = false;
	let bytes = rest.as_bytes();
	let mut i = 0;
	while i < bytes.len() {
		match bytes[i] {
			b'0'..=b'9' => saw_digit = true,
			b'.' if !saw_dot && !saw_exp => saw_dot = true,
			b'e' | b'E' if saw_digit && !saw_exp => {
				saw_exp = true;
				saw_digit = false;
				if matches!(bytes.get(i + 1), Some(b'+' | b'-')) {
					i += 1;
				}
			}
			_ => return false,
		}
		i += 1;
	}
	saw_digit && (saw_dot || saw_exp)
}

#[cfg(test)]
mod tests {
	use serde_json::json;

	use super::*;

	#[test]
	fn ini_parses_sections_comments_and_quotes() {
		let src = "\
# leading comment
; another comment
top = hello
quoted = \"spaced value\"

[database]
host = localhost
port : 5432
";
		let val = parse_ini(src, "app.ini").unwrap_or_else(|e| panic!("{e}"));
		assert_eq!(
			val,
			json!({
				"top": "hello",
				"quoted": "spaced value",
				"database": { "host": "localhost", "port": "5432" }
			})
		);
	}

	#[test]
	fn kdl_parses_comments_slashdash_raw_strings_numbers_and_types() {
		let src = concat!(
			"// line comment\n",
			"/* outer /* nested */ comment */\n",
			"/- skipped \"node\"\n",
			"(app)name #\"raw \"text\"\"#\n",
			"hex 0xff\n",
			"oct 0o75\n",
			"bin 0b1010\n",
			"big 1_000_000\n",
			"neg -42\n",
			"multi \"\"\"\n",
			"    line one\n",
			"    line two\n",
			"    \"\"\"\n",
			"node \"a\" /- \"ignored\" \"b\"\n",
		);
		let val = parse_kdl(src, "test.kdl").unwrap_or_else(|e| panic!("{e}"));
		assert_eq!(val["name"], json!("raw \"text\""));
		assert_eq!(val["hex"], json!(255));
		assert_eq!(val["oct"], json!(61));
		assert_eq!(val["bin"], json!(10));
		assert_eq!(val["big"], json!(1_000_000));
		assert_eq!(val["neg"], json!(-42));
		assert_eq!(val["multi"], json!("line one\nline two"));
		assert_eq!(val["node"], json!(["a", "b"]));
		assert!(val.get("skipped").is_none());
	}

	#[test]
	fn yaml_parses_maps_sequences_flow_block_scalars_and_anchors() {
		let src = "\
---
defaults: &defs
  retries: 3
  enabled: true
service:
  <<: *defs
  name: api-server
  version: 2.1.0
  tags:
    - rust
    - fast
  inline: [1, 2, {k: 'v''s'}]
  notes: |
    first line
    second line
  folded: >-
    hello
    world
  items:
    - id: 1
      label: alpha
    - id: 2
      label: beta
";
		let val = parse_yaml(src, "test.yaml").unwrap_or_else(|e| panic!("{e}"));
		assert_eq!(val["service"]["retries"], json!(3));
		assert_eq!(val["service"]["enabled"], json!(true));
		assert_eq!(val["service"]["name"], json!("api-server"));
		assert_eq!(val["service"]["version"], json!("2.1.0"));
		assert_eq!(val["service"]["tags"], json!(["rust", "fast"]));
		assert_eq!(val["service"]["inline"], json!([1, 2, {"k": "v's"}]));
		assert_eq!(val["service"]["notes"], json!("first line\nsecond line\n"));
		assert_eq!(val["service"]["folded"], json!("hello world"));
		assert_eq!(
			val["service"]["items"],
			json!([{"id": 1, "label": "alpha"}, {"id": 2, "label": "beta"}])
		);
	}
}
