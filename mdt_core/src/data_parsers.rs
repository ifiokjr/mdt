//! Lean, zero-external-crate data parsers for INI, TOML 1.0, KDL v2, and YAML 1.2.
//!
//! Replaces `serde_ini`, `toml` (+ `toml_parser`/`winnow`/`toml_datetime`/`serde_spanned`),
//! `kdl` (67 transitive crates), and `serde-saphyr`
//! (`granit-parser` + `annotate-snippets` + `encoding_rs`), directly producing
//! `serde_json::Value` with minimal binary size and fast parse latency.

use std::borrow::Cow;
use std::path::Path;

use memchr::memchr;
use memchr::memchr2;
use serde_json::Map;
use serde_json::Number;
use serde_json::Value;

use crate::MdtError;
use crate::MdtResult;

#[cold]
#[inline(never)]
fn data_err(path_display: &str, reason: &str) -> MdtError {
	MdtError::DataFile {
		path: path_display.to_string(),
		reason: reason.to_string(),
	}
}

#[cold]
#[inline(never)]
fn unconvertible_float_err(path_display: &str, value: &str) -> MdtError {
	MdtError::UnconvertibleFloat {
		path: path_display.to_string(),
		value: value.to_string(),
	}
}

// ===========================================================================
// Shared escape & numeric parsing primitives (TOML, KDL, YAML)
// ===========================================================================

fn common_escape_char(ch: char) -> Option<char> {
	match ch {
		'b' => Some('\u{0008}'),
		't' => Some('\t'),
		'n' => Some('\n'),
		'f' => Some('\u{000C}'),
		'r' => Some('\r'),
		'"' => Some('"'),
		'\\' => Some('\\'),
		_ => None,
	}
}

#[inline(never)]
fn parse_unicode_hex_bytes(bytes: &[u8]) -> Result<char, &'static str> {
	if bytes.is_empty() {
		return Err("invalid unicode escape");
	}
	let mut code = 0u32;
	for &b in bytes {
		let digit = match b {
			b'0'..=b'9' => u32::from(b - b'0'),
			b'a'..=b'f' => u32::from(b - b'a' + 10),
			b'A'..=b'F' => u32::from(b - b'A' + 10),
			_ => return Err("invalid hex digit in unicode escape"),
		};
		code = (code << 4) | digit;
		if code > 0x0010_FFFF {
			return Err("invalid unicode scalar value in escape");
		}
	}
	char::from_u32(code).ok_or("invalid unicode scalar value in escape")
}

#[inline(never)]
fn parse_fixed_hex_escape(src: &str, pos: &mut usize, count: usize) -> Result<char, &'static str> {
	let bytes = src.as_bytes();
	if *pos + count > bytes.len() {
		return Err("truncated unicode escape sequence");
	}
	let ch = parse_unicode_hex_bytes(&bytes[*pos..*pos + count])?;
	*pos += count;
	Ok(ch)
}

#[derive(Clone, Copy)]
enum UnderscorePolicy {
	None,
	AnyNonLeading,
	Strict,
}

enum RadixInt {
	Val(u128),
	Invalid,
	Overflow,
}

fn strip_sign(s: &str) -> (bool, &str) {
	match s.as_bytes().first() {
		Some(b'-') => (true, &s[1..]),
		Some(b'+') => (false, &s[1..]),
		_ => (false, s),
	}
}

fn strip_radix_prefix(s: &str) -> Option<(u32, &str)> {
	if let Some(rest) = s.strip_prefix("0x") {
		Some((16, rest))
	} else if let Some(rest) = s.strip_prefix("0o") {
		Some((8, rest))
	} else {
		s.strip_prefix("0b").map(|rest| (2, rest))
	}
}

#[inline(never)]
fn parse_radix_u128(digits: &str, radix: u32, underscores: UnderscorePolicy) -> RadixInt {
	let bytes = digits.as_bytes();
	if bytes.is_empty() {
		return RadixInt::Invalid;
	}
	let mut val = 0u128;
	let mut prev_us = false;
	let mut saw_digit = false;
	for (i, &b) in bytes.iter().enumerate() {
		if b == b'_' {
			match underscores {
				UnderscorePolicy::None => return RadixInt::Invalid,
				UnderscorePolicy::AnyNonLeading => {
					if i == 0 {
						return RadixInt::Invalid;
					}
					continue;
				}
				UnderscorePolicy::Strict => {
					if i == 0 || i + 1 == bytes.len() || prev_us {
						return RadixInt::Invalid;
					}
					prev_us = true;
					continue;
				}
			}
		}
		prev_us = false;
		let digit = match b {
			b'0'..=b'9' => u32::from(b - b'0'),
			b'a'..=b'f' => u32::from(b - b'a' + 10),
			b'A'..=b'F' => u32::from(b - b'A' + 10),
			_ => return RadixInt::Invalid,
		};
		if digit >= radix {
			return RadixInt::Invalid;
		}
		saw_digit = true;
		let Some(next) = val
			.checked_mul(u128::from(radix))
			.and_then(|v| v.checked_add(u128::from(digit)))
		else {
			return RadixInt::Overflow;
		};
		val = next;
	}
	if saw_digit {
		RadixInt::Val(val)
	} else {
		RadixInt::Invalid
	}
}

fn json_int_from_u128(v: u128, neg: bool) -> Option<Number> {
	if neg {
		let signed = i128::try_from(v)
			.ok()
			.and_then(|n| i64::try_from(-n).ok())?;
		Some(Number::from(signed))
	} else if let Ok(signed) = i64::try_from(v) {
		Some(Number::from(signed))
	} else {
		u64::try_from(v).ok().map(Number::from)
	}
}

fn strip_underscores(s: &str) -> Option<Cow<'_, str>> {
	if s.is_empty() || s.starts_with('_') {
		return None;
	}
	if !s.contains('_') {
		return Some(Cow::Borrowed(s));
	}
	let out: String = s.chars().filter(|&c| c != '_').collect();
	if out.is_empty() {
		None
	} else {
		Some(Cow::Owned(out))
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
#[inline(never)]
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
					&format!("line {}: unclosed section header `{line}`", line_idx + 1),
				));
			};
			let section = section_raw.trim();
			if section.is_empty() {
				return Err(data_err(
					path_display,
					&format!("line {}: empty section header", line_idx + 1),
				));
			}
			if !root.contains_key(section) {
				root.insert(section.to_string(), Value::Object(Map::new()));
			}
			current_section = Some(section.to_string());
			continue;
		}

		let sep = line.find('=').or_else(|| line.find(':'));
		let Some(sep_idx) = sep else {
			return Err(data_err(
				path_display,
				&format!(
					"line {}: expected `key = value`, got `{line}`",
					line_idx + 1
				),
			));
		};

		let key = line[..sep_idx].trim();
		if key.is_empty() {
			return Err(data_err(
				path_display,
				&format!("line {}: missing key before separator", line_idx + 1),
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
// TOML 1.0 parser
// ===========================================================================

const TOML_MAX_NESTING_DEPTH: usize = 128;

enum TomlParseError {
	Syntax(String),
	UnconvertibleFloat(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TomlTableKind {
	Implicit,
	Explicit,
	Dotted,
}

struct TomlTable {
	kind: TomlTableKind,
	entries: Vec<(String, TomlNode)>,
}

impl TomlTable {
	fn new(kind: TomlTableKind) -> Self {
		Self {
			kind,
			entries: Vec::new(),
		}
	}

	fn get_mut(&mut self, key: &str) -> Option<&mut TomlNode> {
		self.entries
			.iter_mut()
			.find(|entry| entry.0 == key)
			.map(|(_, v)| v)
	}

	fn get_or_insert_table(&mut self, key: String, kind: TomlTableKind) -> &mut TomlNode {
		if let Some(pos) = self.entries.iter().position(|entry| entry.0 == key) {
			&mut self.entries[pos].1
		} else {
			self.entries.push((key, TomlNode::Table(Self::new(kind))));
			let last = self.entries.len() - 1;
			&mut self.entries[last].1
		}
	}
}

enum TomlNode {
	Value(Value),
	Table(TomlTable),
	ArrayOfTables(Vec<TomlTable>),
}

enum TomlNumberResult {
	Number(Number),
	Invalid,
	IntOverflow,
	NonFinite(&'static str),
}

/// Parse a TOML 1.0 document into a `serde_json::Value`.
///
/// Syntax errors return [`MdtError::DataFile`]; non-finite floats (`inf`,
/// `+inf`, `-inf`, `nan`, `+nan`, `-nan`) return [`MdtError::UnconvertibleFloat`].
#[inline(never)]
pub fn parse_toml(input: &str, path: &Path) -> MdtResult<Value> {
	parse_toml_inner(input).map_err(|err| {
		let path_display = path.to_string_lossy();
		match err {
			TomlParseError::Syntax(reason) => data_err(&path_display, &reason),
			TomlParseError::UnconvertibleFloat(value) => {
				unconvertible_float_err(&path_display, &value)
			}
		}
	})
}

/// Parse a TOML 1.0 document string into a `serde_json::Value`, returning a
/// human-readable error message on failure.
#[inline(never)]
pub fn parse_toml_str(input: &str) -> Result<Value, String> {
	parse_toml_inner(input).map_err(|err| {
		match err {
			TomlParseError::Syntax(msg) => msg,
			TomlParseError::UnconvertibleFloat(value) => {
				format!("unconvertible float value: {value}")
			}
		}
	})
}

#[inline(never)]
fn parse_toml_inner(input: &str) -> Result<Value, TomlParseError> {
	let src = input.strip_prefix('\u{feff}').unwrap_or(input);
	let mut parser = TomlParser { src, pos: 0 };
	parser.parse_document()
}

#[inline(never)]
fn toml_table_to_json(table: TomlTable) -> Value {
	let mut map = Map::new();
	for (k, node) in table.entries {
		let val = match node {
			TomlNode::Value(v) => v,
			TomlNode::Table(t) => toml_table_to_json(t),
			TomlNode::ArrayOfTables(arr) => {
				Value::Array(arr.into_iter().map(toml_table_to_json).collect())
			}
		};
		map.insert(k, val);
	}
	Value::Object(map)
}

fn resolve_table_mut<'t>(
	mut current: &'t mut TomlTable,
	path: &[String],
) -> Option<&'t mut TomlTable> {
	for seg in path {
		current = match current.get_mut(seg)? {
			TomlNode::Table(tbl) => tbl,
			TomlNode::ArrayOfTables(arr) => arr.last_mut()?,
			TomlNode::Value(_) => return None,
		};
	}
	Some(current)
}

struct TomlParser<'a> {
	src: &'a str,
	pos: usize,
}

impl<'a> TomlParser<'a> {
	fn rest(&self) -> &'a str {
		&self.src[self.pos..]
	}

	#[cold]
	#[inline(never)]
	fn syntax_err(&self, msg: &str) -> TomlParseError {
		let line = self.src[..self.pos].bytes().filter(|&b| b == b'\n').count() + 1;
		TomlParseError::Syntax(format!("line {line}: {msg}"))
	}

	fn skip_inline_ws(&mut self) {
		let bytes = self.src.as_bytes();
		while self.pos < bytes.len() && matches!(bytes[self.pos], b' ' | b'\t') {
			self.pos += 1;
		}
	}

	fn skip_comment(&mut self) -> Result<(), TomlParseError> {
		let bytes = self.src.as_bytes();
		self.pos += 1; // `#`
		while self.pos < bytes.len() {
			match bytes[self.pos] {
				b'\n' => break,
				b'\r' if bytes.get(self.pos + 1) == Some(&b'\n') => break,
				b if is_toml_control_char(b) => {
					return Err(self.syntax_err("invalid control character in comment"));
				}
				_ => self.pos += 1,
			}
		}
		Ok(())
	}

	#[inline(never)]
	fn skip_ws_and_newlines(&mut self, allow_comments: bool) -> Result<(), TomlParseError> {
		let bytes = self.src.as_bytes();
		while self.pos < bytes.len() {
			match bytes[self.pos] {
				b' ' | b'\t' | b'\n' => self.pos += 1,
				b'\r' => {
					if bytes.get(self.pos + 1) != Some(&b'\n') {
						return Err(self.syntax_err("bare carriage return"));
					}
					self.pos += 2;
				}
				b'#' if allow_comments => self.skip_comment()?,
				_ => break,
			}
		}
		Ok(())
	}

	fn consume_newline(&mut self) -> Result<bool, TomlParseError> {
		let bytes = self.src.as_bytes();
		match bytes.get(self.pos) {
			Some(b'\n') => {
				self.pos += 1;
				Ok(true)
			}
			Some(b'\r') if bytes.get(self.pos + 1) == Some(&b'\n') => {
				self.pos += 2;
				Ok(true)
			}
			Some(b'\r') => Err(self.syntax_err("bare carriage return")),
			_ => Ok(false),
		}
	}

	fn expect_line_end(&mut self) -> Result<(), TomlParseError> {
		self.skip_inline_ws();
		if self.rest().starts_with('#') {
			self.skip_comment()?;
		}
		if self.pos >= self.src.len() || self.consume_newline()? {
			Ok(())
		} else {
			Err(self.syntax_err("expected newline or comment at end of line"))
		}
	}

	fn parse_document(&mut self) -> Result<Value, TomlParseError> {
		let mut root = TomlTable::new(TomlTableKind::Explicit);
		let mut current_path: Vec<String> = Vec::new();

		loop {
			self.skip_ws_and_newlines(true)?;
			if self.pos >= self.src.len() {
				break;
			}

			if self.rest().starts_with('[') {
				let is_array = self.rest().starts_with("[[");
				let delim = if is_array { "]]" } else { "]" };
				self.pos += if is_array { 2 } else { 1 };
				self.skip_inline_ws();
				let keys = self.parse_dotted_key()?;
				self.skip_inline_ws();
				if !self.rest().starts_with(delim) {
					return Err(self.syntax_err(&format!("expected `{delim}` to close header")));
				}
				self.pos += delim.len();
				self.expect_line_end()?;
				self.open_header(&mut root, &keys, is_array)?;
				current_path = keys;
			} else {
				let keys = self.parse_dotted_key()?;
				self.skip_inline_ws();
				if !self.rest().starts_with('=') {
					return Err(self.syntax_err("expected `=` after key"));
				}
				self.pos += 1;
				self.skip_inline_ws();
				let val = self.parse_value(0)?;
				self.expect_line_end()?;
				let target = resolve_table_mut(&mut root, &current_path)
					.ok_or_else(|| self.syntax_err("missing active TOML table"))?;
				self.insert_dotted_key(target, keys, TomlNode::Value(val))?;
			}
		}

		Ok(toml_table_to_json(root))
	}

	#[inline(never)]
	fn open_header(
		&self,
		mut current: &mut TomlTable,
		keys: &[String],
		is_array: bool,
	) -> Result<(), TomlParseError> {
		let Some((last, prefix)) = keys.split_last() else {
			return Err(self.syntax_err("empty table header"));
		};
		for seg in prefix {
			let node = current.get_or_insert_table(seg.clone(), TomlTableKind::Implicit);
			current = match node {
				TomlNode::Table(tbl) => tbl,
				TomlNode::ArrayOfTables(arr) => {
					arr.last_mut()
						.ok_or_else(|| self.syntax_err(&format!("empty array of tables `{seg}`")))?
				}
				TomlNode::Value(_) => {
					return Err(self.syntax_err(&format!(
						"cannot create sub-table under non-table key `{seg}`"
					)));
				}
			};
		}
		match (is_array, current.get_mut(last)) {
			(false, None) => {
				current.entries.push((
					last.clone(),
					TomlNode::Table(TomlTable::new(TomlTableKind::Explicit)),
				));
				Ok(())
			}
			(false, Some(TomlNode::Table(tbl))) if tbl.kind == TomlTableKind::Implicit => {
				tbl.kind = TomlTableKind::Explicit;
				Ok(())
			}
			(false, Some(TomlNode::Table(_))) => {
				Err(self.syntax_err(&format!("duplicate table header `[{last}]`")))
			}
			(false, Some(_)) => {
				Err(self.syntax_err(&format!("cannot redefine `{last}` as a table")))
			}
			(true, None) => {
				current.entries.push((
					last.clone(),
					TomlNode::ArrayOfTables(vec![TomlTable::new(TomlTableKind::Explicit)]),
				));
				Ok(())
			}
			(true, Some(TomlNode::ArrayOfTables(arr))) => {
				arr.push(TomlTable::new(TomlTableKind::Explicit));
				Ok(())
			}
			(true, Some(_)) => {
				Err(self.syntax_err(&format!("cannot redefine `{last}` as an array of tables")))
			}
		}
	}

	#[inline(never)]
	fn insert_dotted_key(
		&self,
		mut current: &mut TomlTable,
		keys: Vec<String>,
		val: TomlNode,
	) -> Result<(), TomlParseError> {
		let mut iter = keys.into_iter().peekable();
		while let Some(seg) = iter.next() {
			if iter.peek().is_none() {
				if current.get_mut(&seg).is_some() {
					return Err(self.syntax_err(&format!("duplicate key `{seg}`")));
				}
				current.entries.push((seg, val));
				return Ok(());
			}
			let node = current.get_or_insert_table(seg, TomlTableKind::Dotted);
			current = match node {
				TomlNode::Table(tbl)
					if matches!(tbl.kind, TomlTableKind::Dotted | TomlTableKind::Implicit) =>
				{
					tbl.kind = TomlTableKind::Dotted;
					tbl
				}
				_ => {
					return Err(
						self.syntax_err("cannot extend existing table or value with dotted key")
					);
				}
			};
		}
		Err(self.syntax_err("empty key"))
	}

	fn parse_dotted_key(&mut self) -> Result<Vec<String>, TomlParseError> {
		let mut keys = vec![self.parse_key_segment()?];
		loop {
			self.skip_inline_ws();
			if !self.rest().starts_with('.') {
				break;
			}
			self.pos += 1;
			self.skip_inline_ws();
			keys.push(self.parse_key_segment()?);
		}
		Ok(keys)
	}

	fn parse_key_segment(&mut self) -> Result<String, TomlParseError> {
		let rest = self.rest();
		if rest.starts_with("\"\"\"") || rest.starts_with("'''") {
			return Err(self.syntax_err("multiline string cannot be used as a key"));
		}
		if rest.starts_with('"') {
			return self.parse_basic_string(false);
		}
		if rest.starts_with('\'') {
			return self.parse_literal_string(false);
		}
		let start = self.pos;
		let bytes = self.src.as_bytes();
		while self.pos < bytes.len()
			&& (bytes[self.pos].is_ascii_alphanumeric() || matches!(bytes[self.pos], b'_' | b'-'))
		{
			self.pos += 1;
		}
		if self.pos == start {
			return Err(self.syntax_err("expected key"));
		}
		Ok(self.src[start..self.pos].to_string())
	}

	#[inline(never)]
	fn parse_value(&mut self, depth: usize) -> Result<Value, TomlParseError> {
		if depth > TOML_MAX_NESTING_DEPTH {
			return Err(self.syntax_err("TOML nesting depth exceeded"));
		}
		let rest = self.rest();
		if rest.starts_with("\"\"\"") {
			self.parse_basic_string(true).map(Value::String)
		} else if rest.starts_with('"') {
			self.parse_basic_string(false).map(Value::String)
		} else if rest.starts_with("'''") {
			self.parse_literal_string(true).map(Value::String)
		} else if rest.starts_with('\'') {
			self.parse_literal_string(false).map(Value::String)
		} else if rest.starts_with('[') {
			self.parse_array(depth + 1)
		} else if rest.starts_with('{') {
			self.parse_inline_table(depth + 1)
		} else {
			self.parse_scalar()
		}
	}

	#[inline(never)]
	fn parse_array(&mut self, depth: usize) -> Result<Value, TomlParseError> {
		self.pos += 1; // `[`
		let mut items = Vec::new();
		loop {
			self.skip_ws_and_newlines(true)?;
			if self.rest().starts_with(']') {
				self.pos += 1;
				return Ok(Value::Array(items));
			}
			if self.pos >= self.src.len() {
				return Err(self.syntax_err("unclosed `[` in array"));
			}
			items.push(self.parse_value(depth)?);
			self.skip_ws_and_newlines(true)?;
			if self.rest().starts_with(',') {
				self.pos += 1;
			} else if self.rest().starts_with(']') {
				self.pos += 1;
				return Ok(Value::Array(items));
			} else {
				return Err(self.syntax_err("expected `,` or `]` in array"));
			}
		}
	}

	#[inline(never)]
	fn parse_inline_table(&mut self, depth: usize) -> Result<Value, TomlParseError> {
		self.pos += 1; // `{`
		let mut table = TomlTable::new(TomlTableKind::Explicit);
		loop {
			self.skip_ws_and_newlines(true)?;
			if self.rest().starts_with('}') {
				self.pos += 1;
				return Ok(toml_table_to_json(table));
			}
			if self.pos >= self.src.len() {
				return Err(self.syntax_err("unclosed `{` in inline table"));
			}
			let keys = self.parse_dotted_key()?;
			self.skip_inline_ws();
			if !self.rest().starts_with('=') {
				return Err(self.syntax_err("expected `=` in inline table"));
			}
			self.pos += 1;
			self.skip_inline_ws();
			let val = self.parse_value(depth)?;
			self.insert_dotted_key(&mut table, keys, TomlNode::Value(val))?;
			self.skip_ws_and_newlines(true)?;
			if self.rest().starts_with(',') {
				self.pos += 1;
			} else if self.rest().starts_with('}') {
				self.pos += 1;
				return Ok(toml_table_to_json(table));
			} else {
				return Err(self.syntax_err("expected `,` or `}` in inline table"));
			}
		}
	}

	#[inline(never)]
	fn parse_basic_string(&mut self, multiline: bool) -> Result<String, TomlParseError> {
		self.pos += if multiline { 3 } else { 1 };
		if multiline {
			self.consume_newline()?;
		}
		let bytes = self.src.as_bytes();
		let mut chunk_start = self.pos;
		let mut out: Option<String> = None;

		while self.pos < bytes.len() {
			match bytes[self.pos] {
				b'"' => {
					if !multiline {
						let tail = &self.src[chunk_start..self.pos];
						self.pos += 1;
						return Ok(finish_string_buf(out, tail, ""));
					}
					let mut quotes = 0usize;
					while self.pos + quotes < bytes.len() && bytes[self.pos + quotes] == b'"' {
						quotes += 1;
					}
					let tail = &self.src[chunk_start..self.pos];
					self.pos += quotes;
					match quotes {
						1..=2 => {
							let buf = out.get_or_insert_with(String::new);
							buf.push_str(tail);
							buf.push_str(&"\"\""[..quotes]);
							chunk_start = self.pos;
						}
						3..=5 => {
							return Ok(finish_string_buf(out, tail, &"\"\""[..quotes - 3]));
						}
						_ => {
							return Err(self.syntax_err(
								"too many consecutive quotes in multiline basic string",
							));
						}
					}
				}
				b'\\' => {
					let buf = out.get_or_insert_with(String::new);
					buf.push_str(&self.src[chunk_start..self.pos]);
					self.pos += 1;
					if multiline
						&& self.pos < bytes.len()
						&& matches!(bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
					{
						self.skip_inline_ws();
						if !self.consume_newline()? {
							return Err(self.syntax_err(
								"expected newline after line-ending backslash in string",
							));
						}
						self.skip_ws_and_newlines(false)?;
					} else {
						buf.push(self.parse_basic_escape()?);
					}
					chunk_start = self.pos;
				}
				b'\n' if multiline => self.pos += 1,
				b'\r' if multiline && bytes.get(self.pos + 1) == Some(&b'\n') => self.pos += 2,
				b if is_toml_control_char(b) => {
					return Err(self.syntax_err("unescaped control character in basic string"));
				}
				_ => self.pos += 1,
			}
		}
		Err(self.syntax_err("unterminated basic string"))
	}

	#[inline(never)]
	fn parse_basic_escape(&mut self) -> Result<char, TomlParseError> {
		let Some(esc) = self.rest().chars().next() else {
			return Err(self.syntax_err("unterminated escape sequence in string"));
		};
		self.pos += esc.len_utf8();
		if let Some(ch) = common_escape_char(esc) {
			return Ok(ch);
		}
		match esc {
			'u' | 'U' => {
				let count = if esc == 'u' { 4 } else { 8 };
				parse_fixed_hex_escape(self.src, &mut self.pos, count)
					.map_err(|msg| self.syntax_err(msg))
			}
			other => Err(self.syntax_err(&format!("invalid escape sequence `\\{other}`"))),
		}
	}

	#[inline(never)]
	fn parse_literal_string(&mut self, multiline: bool) -> Result<String, TomlParseError> {
		self.pos += if multiline { 3 } else { 1 };
		if multiline {
			self.consume_newline()?;
		}
		let bytes = self.src.as_bytes();
		let start = self.pos;
		while self.pos < bytes.len() {
			match bytes[self.pos] {
				b'\'' => {
					if !multiline {
						let s = self.src[start..self.pos].to_string();
						self.pos += 1;
						return Ok(s);
					}
					let mut quotes = 0usize;
					while self.pos + quotes < bytes.len() && bytes[self.pos + quotes] == b'\'' {
						quotes += 1;
					}
					if quotes >= 3 {
						if quotes > 5 {
							return Err(self.syntax_err(
								"too many consecutive quotes in multiline literal string",
							));
						}
						let end = self.pos + (quotes - 3);
						self.pos += quotes;
						return Ok(self.src[start..end].to_string());
					}
					self.pos += quotes;
				}
				b'\n' if multiline => self.pos += 1,
				b'\r' if multiline && bytes.get(self.pos + 1) == Some(&b'\n') => self.pos += 2,
				b if is_toml_control_char(b) => {
					return Err(self.syntax_err("control character in literal string"));
				}
				_ => self.pos += 1,
			}
		}
		Err(self.syntax_err("unterminated literal string"))
	}

	#[inline(never)]
	fn parse_scalar(&mut self) -> Result<Value, TomlParseError> {
		let start = self.pos;
		let bytes = self.src.as_bytes();
		while self.pos < bytes.len() && !is_toml_value_delim(bytes[self.pos]) {
			self.pos += 1;
		}
		if self.pos == start {
			return Err(self.syntax_err("expected value"));
		}

		// Space-separated RFC 3339 date-time: `YYYY-MM-DD HH:MM:SS...`.
		if self.pos - start == 10
			&& is_valid_toml_date(&self.src[start..self.pos])
			&& bytes.get(self.pos) == Some(&b' ')
			&& bytes.get(self.pos + 1).is_some_and(u8::is_ascii_digit)
		{
			let saved = self.pos;
			self.pos += 1;
			let time_start = self.pos;
			while self.pos < bytes.len() && !is_toml_value_delim(bytes[self.pos]) {
				self.pos += 1;
			}
			if is_valid_toml_time_with_optional_offset(&self.src[time_start..self.pos]) {
				return Ok(Value::String(self.src[start..self.pos].to_string()));
			}
			self.pos = saved;
		}

		let token = &self.src[start..self.pos];
		match token {
			"true" => return Ok(Value::Bool(true)),
			"false" => return Ok(Value::Bool(false)),
			"inf" | "+inf" => return Err(TomlParseError::UnconvertibleFloat("inf".to_string())),
			"-inf" => return Err(TomlParseError::UnconvertibleFloat("-inf".to_string())),
			"nan" | "+nan" | "-nan" => {
				return Err(TomlParseError::UnconvertibleFloat("NaN".to_string()));
			}
			_ => {}
		}

		if is_valid_toml_datetime(token) {
			return Ok(Value::String(token.to_string()));
		}

		match parse_toml_number(token) {
			TomlNumberResult::Number(n) => Ok(Value::Number(n)),
			TomlNumberResult::NonFinite(v) => {
				Err(TomlParseError::UnconvertibleFloat(v.to_string()))
			}
			TomlNumberResult::IntOverflow => {
				Err(self.syntax_err(&format!("integer out of range `{token}`")))
			}
			TomlNumberResult::Invalid => {
				Err(self.syntax_err(&format!("invalid TOML value `{token}`")))
			}
		}
	}
}

fn finish_string_buf(out: Option<String>, tail: &str, extra: &str) -> String {
	match out {
		Some(mut s) => {
			s.push_str(tail);
			s.push_str(extra);
			s
		}
		None if extra.is_empty() => tail.to_string(),
		None => {
			let mut s = String::with_capacity(tail.len() + extra.len());
			s.push_str(tail);
			s.push_str(extra);
			s
		}
	}
}

fn is_toml_control_char(b: u8) -> bool {
	b <= 0x08 || (0x0A..=0x1F).contains(&b) || b == 0x7F
}

fn is_toml_value_delim(b: u8) -> bool {
	matches!(b, b' ' | b'\t' | b'\n' | b'\r' | b'#' | b',' | b']' | b'}')
}

fn is_valid_toml_digits(s: &str) -> bool {
	let bytes = s.as_bytes();
	if bytes.is_empty() || !bytes[0].is_ascii_digit() || !bytes[bytes.len() - 1].is_ascii_digit() {
		return false;
	}
	let mut prev_us = false;
	for &b in bytes {
		if b == b'_' {
			if prev_us {
				return false;
			}
			prev_us = true;
		} else if b.is_ascii_digit() {
			prev_us = false;
		} else {
			return false;
		}
	}
	true
}

fn is_valid_toml_dec_int_part(s: &str) -> bool {
	is_valid_toml_digits(s) && !(s.as_bytes()[0] == b'0' && s.len() > 1)
}

#[inline(never)]
fn parse_toml_number(token: &str) -> TomlNumberResult {
	let int_spec = if let Some((radix, digits)) = strip_radix_prefix(token) {
		Some((digits, radix, false))
	} else {
		let (neg, rest) = strip_sign(token);
		if rest.is_empty() {
			return TomlNumberResult::Invalid;
		}
		if rest.bytes().any(|b| matches!(b, b'.' | b'e' | b'E')) {
			None
		} else {
			if !is_valid_toml_dec_int_part(rest) {
				return TomlNumberResult::Invalid;
			}
			Some((rest, 10, neg))
		}
	};

	if let Some((digits, radix, neg)) = int_spec {
		return match parse_radix_u128(digits, radix, UnderscorePolicy::Strict) {
			RadixInt::Val(v) => {
				json_int_from_u128(v, neg)
					.map_or(TomlNumberResult::IntOverflow, TomlNumberResult::Number)
			}
			RadixInt::Invalid => TomlNumberResult::Invalid,
			RadixInt::Overflow => TomlNumberResult::IntOverflow,
		};
	}

	let (_, rest) = strip_sign(token);
	let (mantissa, exp_opt) = rest
		.find(['e', 'E'])
		.map_or((rest, None), |i| (&rest[..i], Some(&rest[i + 1..])));
	let (int_part, frac_opt) = mantissa.find('.').map_or((mantissa, None), |i| {
		(&mantissa[..i], Some(&mantissa[i + 1..]))
	});
	if !is_valid_toml_dec_int_part(int_part)
		|| frac_opt.is_some_and(|f| !is_valid_toml_digits(f))
		|| exp_opt.is_some_and(|e| !is_valid_toml_digits(e.strip_prefix(['+', '-']).unwrap_or(e)))
	{
		return TomlNumberResult::Invalid;
	}

	let Some(cleaned) = strip_underscores(token) else {
		return TomlNumberResult::Invalid;
	};
	match cleaned.parse::<f64>() {
		Ok(f) => {
			Number::from_f64(f).map_or_else(
				|| {
					let label = if f.is_nan() {
						"NaN"
					} else if f.is_sign_negative() {
						"-inf"
					} else {
						"inf"
					};
					TomlNumberResult::NonFinite(label)
				},
				TomlNumberResult::Number,
			)
		}
		Err(_) => TomlNumberResult::Invalid,
	}
}

fn parse_ascii_digits(bytes: &[u8]) -> Option<u32> {
	let mut val = 0u32;
	for &b in bytes {
		if !b.is_ascii_digit() {
			return None;
		}
		val = val * 10 + u32::from(b - b'0');
	}
	Some(val)
}

fn is_valid_toml_date(s: &str) -> bool {
	let b = s.as_bytes();
	if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
		return false;
	}
	let (Some(year), Some(month), Some(day)) = (
		parse_ascii_digits(&b[0..4]),
		parse_ascii_digits(&b[5..7]),
		parse_ascii_digits(&b[8..10]),
	) else {
		return false;
	};
	let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
	let max_day = match month {
		1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
		4 | 6 | 9 | 11 => 30,
		2 if leap => 29,
		2 => 28,
		_ => return false,
	};
	(1..=max_day).contains(&day)
}

fn split_valid_toml_time(s: &str) -> Option<&str> {
	let b = s.as_bytes();
	if b.len() < 8 || b[2] != b':' || b[5] != b':' {
		return None;
	}
	let (hour, min, sec) = (
		parse_ascii_digits(&b[0..2])?,
		parse_ascii_digits(&b[3..5])?,
		parse_ascii_digits(&b[6..8])?,
	);
	if hour > 23 || min > 59 || sec > 60 {
		return None;
	}
	let mut pos = 8;
	if b.get(pos) == Some(&b'.') {
		pos += 1;
		let frac_start = pos;
		while pos < b.len() && b[pos].is_ascii_digit() {
			pos += 1;
		}
		if pos == frac_start {
			return None;
		}
	}
	Some(&s[pos..])
}

fn is_valid_toml_time_with_optional_offset(s: &str) -> bool {
	let Some(rest) = split_valid_toml_time(s) else {
		return false;
	};
	if rest.is_empty() || rest.eq_ignore_ascii_case("z") {
		return true;
	}
	let b = rest.as_bytes();
	if b.len() != 6 || !matches!(b[0], b'+' | b'-') || b[3] != b':' {
		return false;
	}
	matches!(
		(parse_ascii_digits(&b[1..3]), parse_ascii_digits(&b[4..6])),
		(Some(oh), Some(om)) if oh <= 23 && om <= 59
	)
}

fn is_valid_toml_datetime(s: &str) -> bool {
	if s.len() == 10 {
		return is_valid_toml_date(s);
	}
	if s.len() > 10 && s.is_char_boundary(10) && is_valid_toml_date(&s[..10]) {
		return matches!(s.as_bytes()[10], b'T' | b't' | b' ')
			&& is_valid_toml_time_with_optional_offset(&s[11..]);
	}
	split_valid_toml_time(s) == Some("")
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
#[inline(never)]
pub(crate) fn parse_kdl(content: &str, path_display: &str) -> MdtResult<Value> {
	let content = content.strip_prefix('\u{feff}').unwrap_or(content);
	let mut parser = KdlParser::new(content, path_display);
	let nodes = parser.parse_document(false)?;
	kdl_nodes_to_value(nodes, path_display)
}

#[inline(never)]
fn kdl_nodes_to_value(nodes: Vec<KdlNode>, path_display: &str) -> MdtResult<Value> {
	let mut map = Map::new();
	let mut repeated: Vec<String> = Vec::new();

	for node in nodes {
		let name = node.name;
		let value = kdl_node_to_value(node.entries, node.children, path_display)?;
		if let Some(existing) = map.get_mut(&name) {
			if repeated.contains(&name) {
				if let Value::Array(items) = existing {
					items.push(value);
				}
			} else {
				let first = existing.take();
				*existing = Value::Array(vec![first, value]);
				repeated.push(name);
			}
		} else {
			map.insert(name, value);
		}
	}

	Ok(Value::Object(map))
}

#[inline(never)]
fn kdl_node_to_value(
	entries: Vec<KdlEntry>,
	children: Option<Vec<KdlNode>>,
	path_display: &str,
) -> MdtResult<Value> {
	if let Some(children) = children {
		return kdl_nodes_to_value(children, path_display);
	}

	if entries.is_empty() {
		return Ok(Value::Null);
	}

	if entries.len() == 1 && entries[0].name.is_none() {
		if let Some(entry) = entries.into_iter().next() {
			return kdl_val_to_json(entry.value, path_display);
		}
		return Ok(Value::Null);
	}

	if entries.iter().all(|e| e.name.is_some()) {
		let mut map = Map::new();
		for entry in entries {
			if let Some(name) = entry.name {
				map.insert(name, kdl_val_to_json(entry.value, path_display)?);
			}
		}
		return Ok(Value::Object(map));
	}

	let values: MdtResult<Vec<Value>> = entries
		.into_iter()
		.map(|e| kdl_val_to_json(e.value, path_display))
		.collect();
	Ok(Value::Array(values?))
}

fn kdl_val_to_json(val: KdlVal, path_display: &str) -> MdtResult<Value> {
	match val {
		KdlVal::String(s) => Ok(Value::String(s)),
		KdlVal::Integer(i) => {
			Ok(Number::from_i128(i).map_or_else(|| Value::String(i.to_string()), Value::Number))
		}
		KdlVal::Float(f) => {
			Number::from_f64(f)
				.map(Value::Number)
				.ok_or_else(|| unconvertible_float_err(path_display, &f.to_string()))
		}
		KdlVal::Bool(b) => Ok(Value::Bool(b)),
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

	fn err(&self, msg: &str) -> MdtError {
		data_err(self.path_display, msg)
	}

	fn skip_line_comment(&mut self) {
		self.pos += 2; // consume `//`
		while let Some(ch) = self.peek_char() {
			if is_kdl_newline(ch) {
				break;
			}
			self.pos += ch.len_utf8();
		}
	}

	#[inline(never)]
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
				self.skip_line_comment();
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
					self.skip_line_comment();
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

	#[inline(never)]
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
			} else if self.next_char().is_none() {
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

	#[inline(never)]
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
					children = Some(self.parse_document(true)?);
					// After child block, expect terminator or slashdashed blocks.
					self.skip_ws_and_comments(false)?;
					match self.peek_char() {
						Some(';') => self.pos += 1,
						Some(ch) if is_kdl_newline(ch) => {
							self.consume_newline();
						}
						None | Some('}') => {}
						_ if self.rest().starts_with("/-") => {}
						_ => return Err(self.err("unexpected token after KDL child block")),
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

			entries.push(self.parse_entry()?);
		}

		Ok(KdlNode {
			name,
			entries,
			children,
		})
	}

	#[inline(never)]
	fn parse_entry(&mut self) -> MdtResult<KdlEntry> {
		// A leading type annotation `(type)` always introduces a positional value.
		if self.peek_char() == Some('(') {
			return Ok(KdlEntry {
				name: None,
				value: self.parse_value()?,
			});
		}

		// Parse a string or bare token once without rewinding or double allocation.
		let maybe_str = if self.rest().starts_with('#') {
			self.try_parse_raw_string()?
		} else if self.rest().starts_with('"') {
			Some(self.parse_quoted_string()?)
		} else {
			match self.parse_bare_value()? {
				KdlVal::String(s) => Some(s),
				other => {
					return Ok(KdlEntry {
						name: None,
						value: other,
					});
				}
			}
		};

		if let Some(s) = maybe_str {
			let after_str = self.pos;
			self.skip_inline_ws_and_block_comments()?;
			if self.peek_char() == Some('=') {
				self.pos += 1;
				self.skip_inline_ws_and_block_comments()?;
				let value = self.parse_value()?;
				return Ok(KdlEntry {
					name: Some(s),
					value,
				});
			}
			self.pos = after_str;
			return Ok(KdlEntry {
				name: None,
				value: KdlVal::String(s),
			});
		}

		let value = self.parse_value()?;
		Ok(KdlEntry { name: None, value })
	}

	fn parse_bare_value(&mut self) -> MdtResult<KdlVal> {
		let start = self.pos;
		let token = self.scan_bare_token()?;
		if let Some(num) = parse_kdl_number(token) {
			return Ok(num);
		}
		// Reject invalid numeric-looking tokens like `123abc` per KDL v2.
		if starts_like_kdl_number(token) {
			return Err(self.err(&format!("invalid KDL number `{token}` at byte {start}")));
		}
		Ok(KdlVal::String(token.to_string()))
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
				other => Err(self.err(&format!("unknown KDL keyword `#{other}`"))),
			};
		}

		if rest.starts_with('"') {
			return Ok(KdlVal::String(self.parse_quoted_string()?));
		}

		self.parse_bare_value()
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
			return Err(self.err(&format!("expected KDL identifier, found number `{token}`")));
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
			return Err(self.err(&format!(
				"unexpected character {:?} in KDL",
				self.peek_char()
			)));
		}
		Ok(&self.src[start..self.pos])
	}

	#[inline(never)]
	fn try_parse_raw_string(&mut self) -> MdtResult<Option<String>> {
		let saved = self.pos;
		let bytes = self.src.as_bytes();
		let mut hashes = 0usize;
		while self.pos < bytes.len() && bytes[self.pos] == b'#' {
			self.pos += 1;
			hashes += 1;
		}
		if bytes.get(self.pos) != Some(&b'"') {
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
		let mut scan = self.pos;
		loop {
			let Some(rel) = memchr(b'"', &bytes[scan..]) else {
				if !multiline && self.src[scan..].chars().any(is_kdl_newline) {
					return Err(self.err("newline inside single-line KDL raw string"));
				}
				return Err(self.err("unterminated KDL raw string"));
			};
			let qpos = scan + rel;
			if !multiline && self.src[scan..qpos].chars().any(is_kdl_newline) {
				return Err(self.err("newline inside single-line KDL raw string"));
			}
			let after_quotes = qpos + quote_count;
			let after_hashes = after_quotes + hashes;
			if after_hashes <= bytes.len()
				&& bytes[qpos..after_quotes].iter().all(|&b| b == b'"')
				&& bytes[after_quotes..after_hashes].iter().all(|&b| b == b'#')
			{
				let raw = &self.src[content_start..qpos];
				self.pos = after_hashes;
				return if multiline {
					dedent_kdl_multiline(raw, self.path_display).map(Some)
				} else {
					Ok(Some(raw.to_string()))
				};
			}
			scan = qpos + 1;
		}
	}

	#[inline(never)]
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
				self.parse_kdl_escape(&mut out)?;
			} else {
				out.push(ch);
			}
		}
	}

	#[inline(never)]
	fn parse_kdl_escape(&mut self, out: &mut String) -> MdtResult<()> {
		let Some(esc) = self.next_char() else {
			return Err(self.err("unterminated escape in KDL string"));
		};
		if let Some(ch) = common_escape_char(esc) {
			out.push(ch);
			return Ok(());
		}
		match esc {
			's' => out.push(' '),
			'/' => out.push('/'),
			'u' => {
				if self.next_char() != Some('{') {
					return Err(self.err("expected '{' after \\u in KDL string"));
				}
				let Some(rel) = memchr(b'}', &self.src.as_bytes()[self.pos..]) else {
					return Err(self.err("unclosed \\u{...} in KDL string"));
				};
				let hex = &self.src.as_bytes()[self.pos..self.pos + rel];
				self.pos += rel + 1;
				out.push(parse_unicode_hex_bytes(hex).map_err(|msg| self.err(msg))?);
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
			other => return Err(self.err(&format!("invalid KDL escape `\\{other}`"))),
		}
		Ok(())
	}
}

#[inline(never)]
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

#[inline(never)]
fn parse_kdl_number(token: &str) -> Option<KdlVal> {
	if !starts_like_kdl_number(token) {
		return None;
	}
	let (neg, rest) = strip_sign(token);
	let (radix, digits) = if let Some(pair) = strip_radix_prefix(rest) {
		pair
	} else if rest.bytes().any(|b| matches!(b, b'.' | b'e' | b'E')) {
		let cleaned = strip_underscores(rest)?;
		let f: f64 = cleaned.parse().ok()?;
		return Some(KdlVal::Float(if neg { -f } else { f }));
	} else {
		(10, rest)
	};
	let RadixInt::Val(v) = parse_radix_u128(digits, radix, UnderscorePolicy::AnyNonLeading) else {
		return None;
	};
	let mag = i128::try_from(v).ok()?;
	Some(KdlVal::Integer(if neg { -mag } else { mag }))
}

// ===========================================================================
// YAML 1.2 parser
// ===========================================================================

/// Parse a YAML 1.2 document into a `serde_json::Value`.
#[inline(never)]
pub(crate) fn parse_yaml(content: &str, path_display: &str) -> MdtResult<Value> {
	let content = content.strip_prefix('\u{feff}').unwrap_or(content);
	let lines: Vec<&str> = content.lines().collect();

	let mut parser = YamlParser {
		lines,
		idx: 0,
		path_display,
		anchors: Vec::new(),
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
				return parser.parse_inline_value(after, 0);
			}
			parser.idx += 1;
			parser.skip_blank_and_comments();
			break;
		} else {
			break;
		}
	}

	if parser.idx >= parser.lines.len() || parser.lines[parser.idx].trim() == "..." {
		return Ok(Value::Null);
	}

	let base_indent = count_indent(parser.lines[parser.idx]);
	parser.parse_block_node(base_indent)
}

#[inline(never)]
fn lookup_yaml_anchor(
	anchors: &[(String, Value)],
	name: &str,
	path_display: &str,
) -> MdtResult<Value> {
	anchors
		.iter()
		.find(|entry| entry.0 == name)
		.map(|(_, v)| v.clone())
		.ok_or_else(|| data_err(path_display, &format!("unknown YAML alias `*{name}`")))
}

fn merge_yaml_object(target: &mut Map<String, Value>, merged: Map<String, Value>) {
	for (mk, mv) in merged {
		if !target.contains_key(&mk) {
			target.insert(mk, mv);
		}
	}
}

struct YamlParser<'a> {
	lines: Vec<&'a str>,
	idx: usize,
	path_display: &'a str,
	anchors: Vec<(String, Value)>,
}

impl YamlParser<'_> {
	fn err(&self, msg: &str) -> MdtError {
		data_err(self.path_display, msg)
	}

	fn insert_anchor(&mut self, name: &str, val: &Value) {
		if let Some(existing) = self.anchors.iter_mut().find(|entry| entry.0 == name) {
			existing.1 = val.clone();
		} else {
			self.anchors.push((name.to_string(), val.clone()));
		}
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
			self.idx += 1;
			return self.parse_flow(trimmed);
		}

		if is_sequence_item(trimmed) {
			return self.parse_block_sequence(indent);
		}

		if split_mapping_key_value(trimmed).is_some() {
			return self.parse_mapping(indent, None);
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
				return Err(self.err(&format!(
					"line {}: unexpected indentation in YAML sequence",
					self.idx + 1
				)));
			}
			let rest = line[indent..].trim_end();
			if rest == "..." || rest == "---" || !is_sequence_item(rest) {
				break;
			}

			self.idx += 1;
			items.push(self.parse_sequence_item_value(rest, seq_indent)?);
		}
		Ok(Value::Array(items))
	}

	fn parse_sequence_item_value(&mut self, rest: &str, seq_indent: usize) -> MdtResult<Value> {
		let after_dash = rest.strip_prefix('-').unwrap_or("");
		let spaces_after_dash = after_dash.len() - after_dash.trim_start_matches(' ').len();
		let content_indent = seq_indent + 1 + spaces_after_dash;
		let item_text = after_dash.trim();

		if item_text.is_empty() || item_text.starts_with('#') {
			self.skip_blank_and_comments();
			if self.idx < self.lines.len() && count_indent(self.lines[self.idx]) > seq_indent {
				let child_indent = count_indent(self.lines[self.idx]);
				self.parse_block_node(child_indent)
			} else {
				Ok(Value::Null)
			}
		} else if is_sequence_item(item_text) {
			// Compact nested sequence `- - item`.
			let first = self.parse_sequence_item_value(item_text, content_indent)?;
			let mut items = vec![first];
			// Collect any sibling items indented at `content_indent`.
			self.skip_blank_and_comments();
			if self.idx < self.lines.len()
				&& count_indent(self.lines[self.idx]) == content_indent
				&& is_sequence_item(self.lines[self.idx][content_indent..].trim_end())
			{
				if let Value::Array(rest_items) = self.parse_block_sequence(content_indent)? {
					items.extend(rest_items);
				}
			}
			Ok(Value::Array(items))
		} else if let Some((k_raw, v_raw)) = split_mapping_key_value(item_text) {
			// Compact nested mapping `- key: val\n  key2: val2`.
			self.parse_mapping(content_indent, Some((k_raw, v_raw)))
		} else if item_text.starts_with('{') || item_text.starts_with('[') {
			self.parse_flow(item_text)
		} else {
			self.parse_inline_value(item_text, content_indent)
		}
	}

	fn parse_mapping(
		&mut self,
		map_indent: usize,
		first_entry: Option<(&str, &str)>,
	) -> MdtResult<Value> {
		let mut map = Map::new();
		let compact = first_entry.is_some();
		if let Some((k_raw, v_raw)) = first_entry {
			self.insert_mapping_entry(&mut map, k_raw, v_raw, map_indent)?;
		}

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
				return Err(self.err(&format!(
					"line {}: unexpected indentation in YAML mapping",
					self.idx + 1
				)));
			}
			let trimmed = line[indent..].trim_end();
			if trimmed == "..." || trimmed == "---" || (compact && is_sequence_item(trimmed)) {
				break;
			}
			let Some((k_raw, v_raw)) = split_mapping_key_value(trimmed) else {
				return Err(self.err(&format!(
					"line {}: expected `key: value` in YAML mapping",
					self.idx + 1
				)));
			};
			self.idx += 1;
			self.insert_mapping_entry(&mut map, k_raw, v_raw, map_indent)?;
		}

		Ok(Value::Object(map))
	}

	#[inline(never)]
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
			self.parse_flow(v_after_anchor)?
		} else {
			self.parse_inline_value(v_after_anchor, map_indent)?
		};

		if let Some(anchor_name) = anchor {
			self.insert_anchor(anchor_name, &val);
		}

		// Handle YAML merge key `<<`.
		if key == "<<" {
			match val {
				Value::Object(merged) => {
					merge_yaml_object(map, merged);
					return Ok(());
				}
				Value::Array(items) => {
					for item in items {
						if let Value::Object(merged) = item {
							merge_yaml_object(map, merged);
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
		if let Some((s, rest)) = parse_yaml_quoted_opt(trimmed, self.path_display)? {
			if !rest.trim().is_empty() {
				return Err(self.err("trailing characters after quoted YAML key"));
			}
			return Ok(s);
		}
		Ok(trimmed.to_string())
	}

	#[inline(never)]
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
			lookup_yaml_anchor(&self.anchors, alias, self.path_display)?
		} else if let Some((s, tail)) = parse_yaml_quoted_opt(rest, self.path_display)? {
			let tail = tail.trim();
			if !tail.is_empty() && !tail.starts_with('#') {
				return Err(self.err(&format!(
					"unexpected trailing text after quoted string: `{tail}`"
				)));
			}
			Value::String(s)
		} else if rest.starts_with('{') || rest.starts_with('[') {
			self.parse_flow(rest)?
		} else {
			let scalar = strip_inline_comment(rest).trim_end();
			// Check for multi-line plain scalar continuation lines (more indented)
			// without heap-allocating single-line scalars.
			let mut combined = Cow::Borrowed(scalar);
			while self.idx < self.lines.len() {
				let next_line = self.lines[self.idx];
				let next_trimmed = next_line.trim();
				if next_trimmed.is_empty() || next_trimmed.starts_with('#') {
					break;
				}
				let next_indent = count_indent(next_line);
				if next_indent <= parent_indent
					|| is_sequence_item(next_trimmed)
					|| split_mapping_key_value(next_trimmed).is_some()
				{
					break;
				}
				let owned = combined.to_mut();
				owned.push(' ');
				owned.push_str(strip_inline_comment(next_trimmed).trim_end());
				self.idx += 1;
			}
			parse_yaml_plain_scalar(combined)
		};

		if let Some(anchor_name) = anchor {
			self.insert_anchor(anchor_name, &val);
		}
		Ok(val)
	}

	#[inline(never)]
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
					return Err(self.err(&format!("invalid YAML block scalar header `{header}`")));
				}
			}
		}

		let mut raw_lines: Vec<&str> = Vec::new();
		let mut block_indent: Option<usize> = explicit_indent.map(|n| parent_indent + n);

		while self.idx < self.lines.len() {
			let line = self.lines[self.idx];
			if line.trim().is_empty() {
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
		for (i, &line) in raw_lines.iter().enumerate() {
			if i > 0 {
				let sep = if folded
					&& !line.is_empty()
					&& !raw_lines[i - 1].is_empty()
					&& !raw_lines[i - 1].starts_with([' ', '\t'])
					&& !line.starts_with([' ', '\t'])
				{
					' '
				} else {
					'\n'
				};
				out.push(sep);
			}
			out.push_str(line);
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

	#[inline(never)]
	fn parse_flow(&mut self, first_line: &str) -> MdtResult<Value> {
		let mut state = YamlScanState::default();
		state.feed_flow_line(first_line, false);
		if state.is_balanced() {
			return self.parse_flow_str(first_line);
		}

		let mut buf = String::from(first_line);
		while !state.is_balanced() {
			if self.idx >= self.lines.len() {
				return Err(self.err("unclosed YAML flow collection"));
			}
			let next_line = self.lines[self.idx];
			buf.push('\n');
			buf.push_str(next_line);
			state.feed_flow_line(next_line, true);
			self.idx += 1;
		}
		self.parse_flow_str(&buf)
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
	anchors: &'a [(String, Value)],
}

impl<'a> YamlFlowParser<'a> {
	fn rest(&self) -> &'a str {
		&self.src[self.pos..]
	}

	fn err(&self, msg: &str) -> MdtError {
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

	fn try_parse_quoted(&mut self) -> MdtResult<Option<String>> {
		if let Some((s, tail)) = parse_yaml_quoted_opt(self.rest(), self.path_display)? {
			self.pos = self.src.len() - tail.len();
			return Ok(Some(s));
		}
		Ok(None)
	}

	#[inline(never)]
	fn parse_value(&mut self) -> MdtResult<Value> {
		self.skip_ws();
		let rest = self.rest();
		if rest.starts_with('[') {
			self.parse_array()
		} else if rest.starts_with('{') {
			self.parse_object()
		} else if let Some(s) = self.try_parse_quoted()? {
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
			lookup_yaml_anchor(self.anchors, &self.src[start..self.pos], self.path_display)
		} else {
			let start = self.pos;
			while let Some(b) = self.src.as_bytes().get(self.pos) {
				if matches!(b, b',' | b']' | b'}') {
					break;
				}
				self.pos += 1;
			}
			let raw = self.src[start..self.pos].trim();
			Ok(parse_yaml_plain_scalar(Cow::Borrowed(raw)))
		}
	}

	#[inline(never)]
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
			items.push(self.parse_value()?);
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

	#[inline(never)]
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
		if let Some(s) = self.try_parse_quoted()? {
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

#[derive(Default, PartialEq, Eq)]
enum YamlQuote {
	#[default]
	None,
	Single,
	Double,
	DoubleEscape,
}

#[derive(Default)]
struct YamlScanState {
	depth: i32,
	quote: YamlQuote,
}

impl YamlScanState {
	/// Advance quote/escape state for `bytes[i]`. Returns `Some(step)` when the
	/// byte is inside or opens a quoted string, or `None` for unquoted content.
	fn step_quote(&mut self, bytes: &[u8], i: usize) -> Option<usize> {
		let b = bytes[i];
		match self.quote {
			YamlQuote::DoubleEscape => {
				self.quote = YamlQuote::Double;
				Some(1)
			}
			YamlQuote::Double => {
				if b == b'\\' {
					self.quote = YamlQuote::DoubleEscape;
				} else if b == b'"' {
					self.quote = YamlQuote::None;
				}
				Some(1)
			}
			YamlQuote::Single => {
				if b == b'\'' {
					if bytes.get(i + 1) == Some(&b'\'') {
						return Some(2);
					}
					self.quote = YamlQuote::None;
				}
				Some(1)
			}
			YamlQuote::None => {
				match b {
					b'"' => {
						self.quote = YamlQuote::Double;
						Some(1)
					}
					b'\'' => {
						self.quote = YamlQuote::Single;
						Some(1)
					}
					_ => None,
				}
			}
		}
	}

	fn feed_flow_line(&mut self, line: &str, preceded_by_newline: bool) {
		if preceded_by_newline && self.quote == YamlQuote::DoubleEscape {
			// The `\n` inserted before this line satisfied the trailing `\` escape.
			self.quote = YamlQuote::Double;
		}
		let bytes = line.as_bytes();
		let mut i = 0;
		while i < bytes.len() {
			if let Some(step) = self.step_quote(bytes, i) {
				i += step;
				continue;
			}
			match bytes[i] {
				b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => break,
				b'[' | b'{' => self.depth += 1,
				b']' | b'}' => self.depth -= 1,
				_ => {}
			}
			i += 1;
		}
	}

	fn is_balanced(&self) -> bool {
		self.quote == YamlQuote::None && self.depth <= 0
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
		let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
		if end > 0 {
			return (Some(&rest[..end]), rest[end..].trim_start());
		}
	}
	(None, s)
}

fn strip_yaml_tag_prefix(s: &str) -> &str {
	if s.starts_with('!') {
		if let Some(ws) = s.find(char::is_whitespace) {
			return s[ws..].trim_start();
		}
	}
	s
}

/// Split `key: value` at the first unquoted `:` followed by space, tab, or EOL.
#[inline(never)]
fn split_mapping_key_value(line: &str) -> Option<(&str, &str)> {
	let bytes = line.as_bytes();
	let mut state = YamlScanState::default();
	let mut i = 0;

	while i < bytes.len() {
		if let Some(step) = state.step_quote(bytes, i) {
			i += step;
			continue;
		}
		match bytes[i] {
			b'[' | b'{' => state.depth += 1,
			b']' | b'}' => state.depth = (state.depth - 1).max(0),
			b'#' if i == 0 || matches!(bytes[i - 1], b' ' | b'\t') => break,
			b':' if state.depth == 0 => {
				if matches!(bytes.get(i + 1), None | Some(b' ' | b'\t')) {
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

#[inline(never)]
fn parse_yaml_quoted_opt<'a>(
	input: &'a str,
	path_display: &str,
) -> MdtResult<Option<(String, &'a str)>> {
	if input.starts_with('"') {
		parse_yaml_double_quoted(input, path_display).map(Some)
	} else if input.starts_with('\'') {
		parse_yaml_single_quoted(input, path_display).map(Some)
	} else {
		Ok(None)
	}
}

fn parse_yaml_double_quoted<'a>(
	input: &'a str,
	path_display: &str,
) -> MdtResult<(String, &'a str)> {
	let bytes = input.as_bytes();
	let mut pos = 1; // skip leading `"`
	let mut out = String::new();

	while let Some(rel) = memchr2(b'"', b'\\', &bytes[pos..]) {
		let hit = pos + rel;
		out.push_str(&input[pos..hit]);
		pos = hit + 1;
		if bytes[hit] == b'"' {
			return Ok((out, &input[pos..]));
		}
		let Some(esc) = input[pos..].chars().next() else {
			return Err(data_err(path_display, "unterminated escape in YAML string"));
		};
		pos += esc.len_utf8();
		if let Some(ch) = common_escape_char(esc) {
			out.push(ch);
		} else {
			match esc {
				'0' => out.push('\0'),
				'a' => out.push('\u{0007}'),
				'\t' => out.push('\t'),
				'v' => out.push('\u{000B}'),
				'e' => out.push('\u{001B}'),
				' ' => out.push(' '),
				'/' => out.push('/'),
				'N' => out.push('\u{0085}'),
				'_' => out.push('\u{00A0}'),
				'x' | 'u' | 'U' => {
					let count = match esc {
						'x' => 2,
						'u' => 4,
						_ => 8,
					};
					out.push(
						parse_fixed_hex_escape(input, &mut pos, count)
							.map_err(|msg| data_err(path_display, msg))?,
					);
				}
				'\n' => {}
				other => {
					return Err(data_err(
						path_display,
						&format!("invalid YAML escape `\\{other}`"),
					));
				}
			}
		}
	}

	Err(data_err(
		path_display,
		"unterminated double-quoted YAML string",
	))
}

fn parse_yaml_single_quoted<'a>(
	input: &'a str,
	path_display: &str,
) -> MdtResult<(String, &'a str)> {
	let bytes = input.as_bytes();
	let mut start = 1; // skip opening `'`
	let mut out = String::new();
	while let Some(rel) = memchr(b'\'', &bytes[start..]) {
		let end = start + rel;
		out.push_str(&input[start..end]);
		if bytes.get(end + 1) == Some(&b'\'') {
			out.push('\'');
			start = end + 2;
		} else {
			return Ok((out, &input[end + 1..]));
		}
	}
	Err(data_err(
		path_display,
		"unterminated single-quoted YAML string",
	))
}

#[inline(never)]
fn parse_yaml_plain_scalar(s: Cow<'_, str>) -> Value {
	let raw: &str = &s;
	match raw {
		"" | "null" | "Null" | "NULL" | "~" => return Value::Null,
		"true" | "True" | "TRUE" => return Value::Bool(true),
		"false" | "False" | "FALSE" => return Value::Bool(false),
		_ => {}
	}

	// Hex / octal integers (YAML 1.2 Core Schema).
	for (prefix, radix) in [("0x", 16), ("0o", 8)] {
		if let Some(digits) = raw.strip_prefix(prefix) {
			if let RadixInt::Val(v) = parse_radix_u128(digits, radix, UnderscorePolicy::None) {
				if let Some(n) = json_int_from_u128(v, false) {
					return Value::Number(n);
				}
			}
		}
	}

	// Decimal integer (avoid matching version numbers like `2.0.0`).
	let (neg, rest) = strip_sign(raw);
	if let RadixInt::Val(v) = parse_radix_u128(rest, 10, UnderscorePolicy::None) {
		if let Some(n) = json_int_from_u128(v, neg) {
			return Value::Number(n);
		}
	}

	// Decimal float (exactly one `.` or exponent, strictly numeric).
	if is_yaml_float_syntax(raw) {
		if let Ok(f) = raw.parse::<f64>() {
			if let Some(n) = Number::from_f64(f) {
				return Value::Number(n);
			}
		}
	}

	Value::String(s.into_owned())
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
	fn toml_parses_mdt_config_cargo_and_lockfile_constructs() {
		let mdt_src = concat!(
			"\u{feff}# mdt.toml fixture\r\n",
			"max_file_size = 10_485_760\r\n",
			"disable_gitignore = false\r\n",
			"\r\n",
			"[padding]\r\n",
			"before = 0\r\n",
			"after = false\r\n",
			"\r\n",
			"[data]\r\n",
			"cargo = \"Cargo.toml\"\r\n",
			"release = { path = \"release-info\", format = \"json\" }\r\n",
			"version = { command = \"cat VERSION\", watch = [\"VERSION\"] }\r\n",
			"\r\n",
			"[exclude]\r\n",
			"patterns = [\r\n",
			"  \"**/tests/\", # trailing comment\r\n",
			"  \"**/snapshots/\",\r\n",
			"]\r\n",
			"\r\n",
			"[templates.namespaces]\r\n",
			"\"cli.sub\" = \".templates/cli/sub\"\r\n",
			"org = { git = \"https://example.com/repo.git\", vars = { env = \"prod\", retries = 3 \
			 } }\r\n",
			"\r\n",
			"[[formatters]]\r\n",
			"command = \"dprint fmt --stdin \\\"{{ filePath }}\\\"\"\r\n",
			"patterns = [\"**/*.md\"]\r\n",
			"ignore = [\"**/*.t.md\"]\r\n",
			"\r\n",
			"[[formatters]]\r\n",
			"command = 'prettier --stdin-filepath \"{{ filePath }}\"'\r\n",
			"patterns = [\"**/*.ts\"]\r\n",
		);
		let val = parse_toml(mdt_src, Path::new("mdt.toml")).unwrap_or_else(|e| panic!("{e}"));
		assert_eq!(val["max_file_size"], json!(10_485_760));
		assert_eq!(val["disable_gitignore"], json!(false));
		assert_eq!(val["padding"]["after"], json!(false));
		assert_eq!(val["data"]["release"]["format"], json!("json"));
		assert_eq!(
			val["exclude"]["patterns"],
			json!(["**/tests/", "**/snapshots/"])
		);
		assert_eq!(
			val["templates"]["namespaces"]["cli.sub"],
			json!(".templates/cli/sub")
		);
		assert_eq!(
			val["templates"]["namespaces"]["org"]["vars"]["retries"],
			json!(3)
		);
		assert_eq!(val["formatters"].as_array().map(Vec::len), Some(2));
		assert_eq!(
			val["formatters"][0]["command"],
			json!("dprint fmt --stdin \"{{ filePath }}\"")
		);
		assert_eq!(
			val["formatters"][1]["command"],
			json!("prettier --stdin-filepath \"{{ filePath }}\"")
		);

		let cargo_src = "\
[workspace.dependencies]
tracing = { default-features = false, version = \"^0.1\", features = [\"attributes\"] }

[profile.release.package.memchr]
opt-level = 3

[workspace.lints.clippy]
pedantic = { level = \"warn\", priority = -1 }
tabs-in-doc-comments = \"allow\"
";
		let cargo = parse_toml_str(cargo_src).unwrap_or_else(|e| panic!("{e}"));
		assert_eq!(
			cargo["workspace"]["dependencies"]["tracing"]["features"],
			json!(["attributes"])
		);
		assert_eq!(
			cargo["profile"]["release"]["package"]["memchr"]["opt-level"],
			json!(3)
		);
		assert_eq!(
			cargo["workspace"]["lints"]["clippy"]["pedantic"]["priority"],
			json!(-1)
		);
		assert_eq!(
			cargo["workspace"]["lints"]["clippy"]["tabs-in-doc-comments"],
			json!("allow")
		);

		let lock_src = r#"version = 1

[namespaces.org]
kind = "git"
source = "https://example.com/org.git"
rev = "deadbeef"

[namespaces."docs.api"]
kind = "url"
source = "https://example.com/api.t.md"
sha256 = "0123456789abcdef"
"#;
		let lock = parse_toml_str(lock_src).unwrap_or_else(|e| panic!("{e}"));
		assert_eq!(lock["version"], json!(1));
		assert_eq!(lock["namespaces"]["org"]["rev"], json!("deadbeef"));
		assert_eq!(lock["namespaces"]["docs.api"]["kind"], json!("url"));
	}

	#[test]
	fn toml_parses_strings_numbers_datetimes_dotted_keys_and_arrays_of_tables() {
		let dup_empty = "\"\" = \"a\"\n'' = \"b\"\n";
		assert!(parse_toml_str(dup_empty).is_err());

		let valid = concat!(
			"basic = \"a\\tb\\nc\\r\\\"\\\\\\b\\f\\u0041\\U0001F600\"\n",
			"literal = 'C:\\Users\\nodejs\\templates'\n",
			"ml_basic = \"\"\"\nhello \\\n   world\n\"one\" \"\"two\"\"\"\"\"\n",
			"ml_literal = '''\nfirst\\nline\n'one' ''two'''''\n",
			"\"\" = \"empty\"\n",
			"dec_pos = +99\n",
			"dec_neg = -42\n",
			"dec_zero = -0\n",
			"dec_sep = 1_000_000\n",
			"hex = 0xdead_beef\n",
			"oct = 0o755\n",
			"bin = 0b1101_0110\n",
			"flt1 = 4.25\n",
			"flt2 = -0.01\n",
			"flt3 = 1e6\n",
			"flt4 = 5e+22\n",
			"flt5 = 1_000.5\n",
			"odt1 = 1979-05-27T07:32:00Z\n",
			"odt2 = 1979-05-27 07:32:00-07:00\n",
			"odt3 = 2024-02-29t00:32:00.999999+05:30\n",
			"ldt = 1979-05-27T07:32:00\n",
			"ld = 1979-05-27\n",
			"lt = 07:32:00.999\n",
			"dates = [1979-05-27 07:32:00Z, 2024-01-15]\n",
			"mixed = [1, \"two\", true, { a.b = 3 }, [4, 5,]]\n",
			"fruit.apple.color = \"red\"\n",
			"fruit.apple.taste.sweet = true\n",
			"\n",
			"[fruit.apple.texture]\n",
			"smooth = true\n",
			"\n",
			"[super.sub]\n",
			"k = 1\n",
			"[super]\n",
			"parent = 2\n",
			"\n",
			"[[fruits]]\n",
			"name = \"apple\"\n",
			"[fruits.physical]\n",
			"color = \"red\"\n",
			"[[fruits.varieties]]\n",
			"name = \"red delicious\"\n",
			"[[fruits.varieties]]\n",
			"name = \"granny smith\"\n",
			"[[fruits]]\n",
			"name = \"banana\"\n",
		);

		let val = parse_toml_str(valid).unwrap_or_else(|e| panic!("{e}"));
		assert_eq!(val["basic"], json!("a\tb\nc\r\"\\\u{0008}\u{000C}A😀"));
		assert_eq!(val["literal"], json!("C:\\Users\\nodejs\\templates"));
		assert_eq!(val["ml_basic"], json!("hello world\n\"one\" \"\"two\"\""));
		assert_eq!(val["ml_literal"], json!("first\\nline\n'one' ''two''"));
		assert_eq!(val[""], json!("empty"));
		assert_eq!(val["dec_pos"], json!(99));
		assert_eq!(val["dec_neg"], json!(-42));
		assert_eq!(val["dec_zero"], json!(0));
		assert_eq!(val["dec_sep"], json!(1_000_000));
		assert_eq!(val["hex"], json!(0xdead_beef_u64));
		assert_eq!(val["oct"], json!(0o755));
		assert_eq!(val["bin"], json!(0b1101_0110));
		assert_eq!(val["flt1"], json!(4.25));
		assert_eq!(val["flt2"], json!(-0.01));
		assert_eq!(val["flt3"], json!(1e6));
		assert_eq!(val["flt4"], json!(5e22));
		assert_eq!(val["flt5"], json!(1000.5));
		assert_eq!(val["odt1"], json!("1979-05-27T07:32:00Z"));
		assert_eq!(val["odt2"], json!("1979-05-27 07:32:00-07:00"));
		assert_eq!(val["odt3"], json!("2024-02-29t00:32:00.999999+05:30"));
		assert_eq!(val["ldt"], json!("1979-05-27T07:32:00"));
		assert_eq!(val["ld"], json!("1979-05-27"));
		assert_eq!(val["lt"], json!("07:32:00.999"));
		assert_eq!(val["dates"], json!(["1979-05-27 07:32:00Z", "2024-01-15"]));
		assert_eq!(
			val["mixed"],
			json!([1, "two", true, {"a": {"b": 3}}, [4, 5]])
		);
		assert_eq!(val["fruit"]["apple"]["color"], json!("red"));
		assert_eq!(val["fruit"]["apple"]["taste"]["sweet"], json!(true));
		assert_eq!(val["fruit"]["apple"]["texture"]["smooth"], json!(true));
		assert_eq!(val["super"]["parent"], json!(2));
		assert_eq!(val["super"]["sub"]["k"], json!(1));
		assert_eq!(val["fruits"][0]["name"], json!("apple"));
		assert_eq!(val["fruits"][0]["physical"]["color"], json!("red"));
		assert_eq!(
			val["fruits"][0]["varieties"][1]["name"],
			json!("granny smith")
		);
		assert_eq!(val["fruits"][1]["name"], json!("banana"));
	}

	#[test]
	fn toml_rejects_unconvertible_floats_and_invalid_syntax() {
		for special in ["inf", "+inf", "-inf", "nan", "+nan", "-nan"] {
			let doc = format!("x = {special}\n");
			let err = parse_toml(&doc, Path::new("special.toml"))
				.err()
				.unwrap_or_else(|| panic!("expected error for `{special}`"));
			assert!(
				matches!(err, MdtError::UnconvertibleFloat { .. }),
				"expected UnconvertibleFloat for `{special}`, got {err:?}"
			);
			assert!(parse_toml_str(&doc).is_err());
		}

		let invalid_cases = [
			"a = 01\n",
			"a = 01.5\n",
			"a = .5\n",
			"a = 5.\n",
			"a = 1__0\n",
			"a = 1_.5\n",
			"a = +0x1\n",
			"a = 0x_1\n",
			"a = 2023-02-29\n",
			"a = 2024-13-01\n",
			"a = 25:00:00\n",
			"a = \"bad\\q\"\n",
			"a = \"raw\nnewline\"\n",
			"a = \"\"\"six\"\"\"\"\"\"\n",
			"\"\"\"ml\"\"\" = 1\n",
			"a = 1\na = 2\n",
			"[a]\nx = 1\n[a]\ny = 2\n",
			"a.b = 1\n[a]\nc = 2\n",
			"[a.b]\nc = 1\n[a]\nb.d = 2\n",
			"a = { b = 1 }\na.c = 2\n",
			"a = { b = 1 }\n[a.c]\nd = 2\n",
			"a = []\n[[a]]\nb = 1\n",
			"a = 1 b = 2\n",
			"[unclosed\n",
			"[[mismatch]\n",
			"a = [1 2]\n",
			"a = { b = 1, b = 2 }\n",
		];
		for case in invalid_cases {
			let res = parse_toml(case, Path::new("bad.toml"));
			assert!(
				matches!(res, Err(MdtError::DataFile { .. })),
				"expected DataFile error for `{case:?}`, got {res:?}"
			);
		}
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
  multiline_flow: [
    \"a, \\\"b\\\"\", # comment with ]
    'c''d',
    { nested: [10, 20] }
  ]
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
  nested_seq:
    - - x
      - y
";
		let val = parse_yaml(src, "test.yaml").unwrap_or_else(|e| panic!("{e}"));
		assert_eq!(val["service"]["retries"], json!(3));
		assert_eq!(val["service"]["enabled"], json!(true));
		assert_eq!(val["service"]["name"], json!("api-server"));
		assert_eq!(val["service"]["version"], json!("2.1.0"));
		assert_eq!(val["service"]["tags"], json!(["rust", "fast"]));
		assert_eq!(val["service"]["inline"], json!([1, 2, {"k": "v's"}]));
		assert_eq!(
			val["service"]["multiline_flow"],
			json!(["a, \"b\"", "c'd", {"nested": [10, 20]}])
		);
		assert_eq!(val["service"]["notes"], json!("first line\nsecond line\n"));
		assert_eq!(val["service"]["folded"], json!("hello world"));
		assert_eq!(
			val["service"]["items"],
			json!([{"id": 1, "label": "alpha"}, {"id": 2, "label": "beta"}])
		);
		assert_eq!(val["service"]["nested_seq"], json!([["x", "y"]]));
	}
}
