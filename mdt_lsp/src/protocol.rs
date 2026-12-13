//! Lean native Language Server Protocol (LSP 3.17) types and Content-Length
//! framed JSON-RPC 2.0 stdio transport.
//!
//! Incoming request/notification payloads are read directly from
//! `serde_json::Value` and outgoing responses/notifications are built directly
//! as `serde_json::Value`, keeping the crate free of `serde` derive codegen.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::io::BufRead;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::Mutex;

use serde_json::Map;
use serde_json::Value;

use crate::MdtLanguageServer;

/// Maximum LSP message payload size accepted by [`read_lsp_frame`] (64 MiB).
const MAX_LSP_FRAME_BYTES: usize = 64 * 1024 * 1024;

// ---------------------------------------------------------------------------
// JSON object builder
// ---------------------------------------------------------------------------

/// Non-generic helper for building `serde_json::Value::Object` maps in place
/// without invoking `serde::Serialize`, `serde_json::to_value`, or by-value
/// `Map` copies across chained calls.
pub(crate) struct JsonObj(Map<String, Value>);

impl JsonObj {
	pub(crate) fn new() -> Self {
		Self(Map::new())
	}

	#[inline(never)]
	pub(crate) fn field(&mut self, key: &'static str, value: Value) -> &mut Self {
		self.0.insert(key.to_string(), value);
		self
	}

	#[inline(never)]
	pub(crate) fn str(&mut self, key: &'static str, value: &str) -> &mut Self {
		self.field(key, Value::String(value.to_string()))
	}

	#[inline(never)]
	pub(crate) fn string(&mut self, key: &'static str, value: String) -> &mut Self {
		self.field(key, Value::String(value))
	}

	#[inline(never)]
	pub(crate) fn u32(&mut self, key: &'static str, value: u32) -> &mut Self {
		self.field(key, Value::from(value))
	}

	#[inline(never)]
	pub(crate) fn opt_field(&mut self, key: &'static str, value: Option<Value>) -> &mut Self {
		if let Some(v) = value {
			self.field(key, v);
		}
		self
	}

	#[inline(never)]
	pub(crate) fn opt_string(&mut self, key: &'static str, value: Option<String>) -> &mut Self {
		if let Some(v) = value {
			self.string(key, v);
		}
		self
	}

	#[inline(never)]
	pub(crate) fn opt_u32(&mut self, key: &'static str, value: Option<u32>) -> &mut Self {
		if let Some(v) = value {
			self.u32(key, v);
		}
		self
	}

	pub(crate) fn build(self) -> Value {
		Value::Object(self.0)
	}
}

fn map_json_vec<T>(items: Vec<T>, into_json: fn(T) -> Value) -> Value {
	let mut out = Vec::with_capacity(items.len());
	for item in items {
		out.push(into_json(item));
	}
	Value::Array(out)
}

// ---------------------------------------------------------------------------
// URI
// ---------------------------------------------------------------------------

/// Borrowed path component of a [`Uri`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UriPath<'a>(&'a str);

impl<'a> UriPath<'a> {
	#[must_use]
	pub fn as_str(&self) -> &'a str {
		self.0
	}
}

/// RFC 3986 URI representation used by LSP (`file://...`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Uri(String);

/// Error returned when parsing a malformed URI string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UriParseError;

impl fmt::Display for UriParseError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str("invalid URI")
	}
}

impl std::error::Error for UriParseError {}

impl FromStr for Uri {
	type Err = UriParseError;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		let Some((scheme, _)) = s.split_once(':') else {
			return Err(UriParseError);
		};
		if scheme.is_empty()
			|| !scheme
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
		{
			return Err(UriParseError);
		}
		Ok(Self(s.to_string()))
	}
}

impl fmt::Display for Uri {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.0)
	}
}

impl Uri {
	#[must_use]
	pub fn as_str(&self) -> &str {
		&self.0
	}

	/// Return the path component of the URI (after `scheme://authority` or
	/// `scheme:`, before `?` or `#`).
	#[must_use]
	pub fn path(&self) -> UriPath<'_> {
		let s = self.0.as_str();
		let after_scheme = s.split_once(':').map_or(s, |(_, rest)| rest);
		let without_frag = after_scheme
			.split(['?', '#'])
			.next()
			.unwrap_or(after_scheme);
		let path_part = if let Some(after_slashes) = without_frag.strip_prefix("//") {
			after_slashes
				.find('/')
				.map_or("", |slash_idx| &after_slashes[slash_idx..])
		} else {
			without_frag
		};
		UriPath(path_part)
	}

	/// Convert an absolute filesystem path into a `file://` URI.
	#[must_use]
	pub fn from_file_path(path: &Path) -> Option<Self> {
		if !path.is_absolute() {
			return None;
		}
		let raw = path.to_str()?;
		let mut out = String::with_capacity(raw.len() + 16);
		out.push_str("file://");
		let normalized: Cow<'_, str> = if raw.contains('\\') {
			Cow::Owned(raw.replace('\\', "/"))
		} else {
			Cow::Borrowed(raw)
		};
		if !normalized.starts_with('/') {
			out.push('/');
		}
		for &b in normalized.as_bytes() {
			if is_uri_path_unreserved(b) || b == b'/' || b == b':' {
				out.push(b as char);
			} else {
				const HEX: &[u8; 16] = b"0123456789ABCDEF";
				out.push('%');
				out.push(HEX[(b >> 4) as usize] as char);
				out.push(HEX[(b & 0x0F) as usize] as char);
			}
		}
		Some(Self(out))
	}

	/// Convert a `file://` URI back into a filesystem [`Path`].
	#[must_use]
	pub fn to_file_path(&self) -> Option<Cow<'_, Path>> {
		let rest = self.0.strip_prefix("file://")?;
		let rest = rest.split(['?', '#']).next().unwrap_or(rest);
		// Accept empty authority (`file:///...`) or `localhost` (`file://localhost/...`).
		let path_part = if rest.starts_with('/') {
			rest
		} else if let Some(after_local) = rest.strip_prefix("localhost/") {
			&rest[rest.len() - after_local.len() - 1..]
		} else {
			return None;
		};

		let decoded = percent_decode(path_part)?;

		// On Windows, strip leading `/` before drive letters like `/C:/foo`.
		#[cfg(windows)]
		{
			let bytes = decoded.as_bytes();
			if bytes.len() >= 3
				&& bytes[0] == b'/'
				&& bytes[1].is_ascii_alphabetic()
				&& bytes[2] == b':'
			{
				return Some(Cow::Owned(PathBuf::from(decoded[1..].replace('/', "\\"))));
			}
		}

		Some(match decoded {
			Cow::Borrowed(s) => Cow::Borrowed(Path::new(s)),
			Cow::Owned(s) => Cow::Owned(PathBuf::from(s)),
		})
	}
}

fn is_uri_path_unreserved(b: u8) -> bool {
	b.is_ascii_alphanumeric()
		|| matches!(
			b,
			b'-' | b'.'
				| b'_'
				| b'~'
				| b'!'
				| b'$'
				| b'&'
				| b'\''
				| b'('
				| b')'
				| b'*'
				| b'+'
				| b','
				| b';'
				| b'='
				| b'@'
		)
}

fn percent_decode(input: &str) -> Option<Cow<'_, str>> {
	let bytes = input.as_bytes();
	if !bytes.contains(&b'%') {
		return Some(Cow::Borrowed(input));
	}
	let mut out = Vec::with_capacity(bytes.len());
	let mut i = 0;
	while i < bytes.len() {
		if bytes[i] == b'%' {
			if i + 2 >= bytes.len() {
				return None;
			}
			let hi = hex_nibble(bytes[i + 1])?;
			let lo = hex_nibble(bytes[i + 2])?;
			out.push((hi << 4) | lo);
			i += 3;
		} else {
			out.push(bytes[i]);
			i += 1;
		}
	}
	String::from_utf8(out).ok().map(Cow::Owned)
}

fn hex_nibble(b: u8) -> Option<u8> {
	match b {
		b'0'..=b'9' => Some(b - b'0'),
		b'a'..=b'f' => Some(b - b'a' + 10),
		b'A'..=b'F' => Some(b - b'A' + 10),
		_ => None,
	}
}

// ---------------------------------------------------------------------------
// LSP 3.17 core types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Position {
	pub line: u32,
	pub character: u32,
}

impl Position {
	#[must_use]
	#[inline(never)]
	pub fn to_json(self) -> Value {
		let mut obj = JsonObj::new();
		obj.u32("line", self.line).u32("character", self.character);
		obj.build()
	}
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Range {
	pub start: Position,
	pub end: Position,
}

impl Range {
	#[must_use]
	#[inline(never)]
	pub fn to_json(self) -> Value {
		let mut obj = JsonObj::new();
		obj.field("start", self.start.to_json())
			.field("end", self.end.to_json());
		obj.build()
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
	pub uri: Uri,
	pub range: Range,
}

impl Location {
	#[must_use]
	#[inline(never)]
	pub fn into_json(self) -> Value {
		let mut obj = JsonObj::new();
		obj.string("uri", self.uri.0)
			.field("range", self.range.to_json());
		obj.build()
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
	pub range: Range,
	pub new_text: String,
}

impl TextEdit {
	#[must_use]
	#[inline(never)]
	pub fn into_json(self) -> Value {
		let mut obj = JsonObj::new();
		obj.field("range", self.range.to_json())
			.string("newText", self.new_text);
		obj.build()
	}
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceEdit {
	pub changes: Option<HashMap<Uri, Vec<TextEdit>>>,
}

impl WorkspaceEdit {
	#[must_use]
	#[inline(never)]
	pub fn into_json(self) -> Value {
		let changes = self.changes.map(|map| {
			let mut obj = Map::new();
			for (uri, edits) in map {
				obj.insert(uri.0, map_json_vec(edits, TextEdit::into_json));
			}
			Value::Object(obj)
		});
		let mut out = JsonObj::new();
		out.opt_field("changes", changes);
		out.build()
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiagnosticSeverity(u32);

impl DiagnosticSeverity {
	pub const ERROR: Self = Self(1);
	pub const HINT: Self = Self(4);
	pub const INFORMATION: Self = Self(3);
	pub const WARNING: Self = Self(2);
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Diagnostic {
	pub range: Range,
	pub severity: Option<DiagnosticSeverity>,
	pub source: Option<String>,
	pub message: String,
	pub data: Option<Value>,
}

impl Diagnostic {
	#[must_use]
	#[inline(never)]
	pub fn into_json(self) -> Value {
		let mut obj = JsonObj::new();
		obj.field("range", self.range.to_json())
			.opt_u32("severity", self.severity.map(|s| s.0))
			.opt_string("source", self.source)
			.string("message", self.message)
			.opt_field("data", self.data);
		obj.build()
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkupKind {
	PlainText,
	Markdown,
}

impl MarkupKind {
	#[must_use]
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::PlainText => "plaintext",
			Self::Markdown => "markdown",
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkupContent {
	pub kind: MarkupKind,
	pub value: String,
}

impl MarkupContent {
	#[must_use]
	#[inline(never)]
	pub fn into_json(self) -> Value {
		let mut obj = JsonObj::new();
		obj.str("kind", self.kind.as_str())
			.string("value", self.value);
		obj.build()
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hover {
	pub contents: MarkupContent,
	pub range: Option<Range>,
}

impl Hover {
	#[must_use]
	#[inline(never)]
	pub fn into_json(self) -> Value {
		let mut obj = JsonObj::new();
		obj.field("contents", self.contents.into_json())
			.opt_field("range", self.range.map(Range::to_json));
		obj.build()
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionItemKind(u32);

impl CompletionItemKind {
	pub const FUNCTION: Self = Self(3);
	pub const REFERENCE: Self = Self(18);
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompletionItem {
	pub label: String,
	pub kind: Option<CompletionItemKind>,
	pub detail: Option<String>,
	pub documentation: Option<MarkupContent>,
	pub sort_text: Option<String>,
	pub text_edit: Option<TextEdit>,
}

impl CompletionItem {
	#[must_use]
	#[inline(never)]
	pub fn into_json(self) -> Value {
		let mut obj = JsonObj::new();
		obj.string("label", self.label)
			.opt_u32("kind", self.kind.map(|k| k.0))
			.opt_string("detail", self.detail)
			.opt_field(
				"documentation",
				self.documentation.map(MarkupContent::into_json),
			)
			.opt_string("sortText", self.sort_text)
			.opt_field("textEdit", self.text_edit.map(TextEdit::into_json));
		obj.build()
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GotoDefinitionResponse {
	Scalar(Location),
	Array(Vec<Location>),
}

impl GotoDefinitionResponse {
	#[must_use]
	#[inline(never)]
	pub fn into_json(self) -> Value {
		match self {
			Self::Scalar(loc) => loc.into_json(),
			Self::Array(locs) => map_json_vec(locs, Location::into_json),
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SymbolKind(u32);

impl SymbolKind {
	pub const CLASS: Self = Self(5);
	pub const VARIABLE: Self = Self(13);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentSymbol {
	pub name: String,
	pub kind: SymbolKind,
	pub range: Range,
	pub selection_range: Range,
}

impl DocumentSymbol {
	#[must_use]
	#[inline(never)]
	pub fn into_json(self) -> Value {
		let mut obj = JsonObj::new();
		obj.string("name", self.name)
			.u32("kind", self.kind.0)
			.field("range", self.range.to_json())
			.field("selectionRange", self.selection_range.to_json());
		obj.build()
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeActionKind(pub Cow<'static, str>);

impl CodeActionKind {
	pub const QUICKFIX: Self = Self(Cow::Borrowed("quickfix"));
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeAction {
	pub title: String,
	pub kind: Option<CodeActionKind>,
	pub diagnostics: Option<Vec<Diagnostic>>,
	pub edit: Option<WorkspaceEdit>,
}

impl CodeAction {
	#[must_use]
	#[inline(never)]
	pub fn into_json(self) -> Value {
		let mut obj = JsonObj::new();
		obj.string("title", self.title)
			.opt_string("kind", self.kind.map(|k| k.0.into_owned()))
			.opt_field(
				"diagnostics",
				self.diagnostics
					.map(|ds| map_json_vec(ds, Diagnostic::into_json)),
			)
			.opt_field("edit", self.edit.map(WorkspaceEdit::into_json));
		obj.build()
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageType(u32);

impl MessageType {
	pub const ERROR: Self = Self(1);
	pub const INFO: Self = Self(3);
	pub const LOG: Self = Self(4);
	pub const WARNING: Self = Self(2);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFolder {
	pub uri: Uri,
	pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextDocumentContentChangeEvent {
	pub range: Option<Range>,
	pub text: String,
}

/// Static LSP `InitializeResult` payload advertising `mdt-lsp` capabilities.
pub(crate) fn initialize_result_json() -> Value {
	const STATIC_RESULT: &str = concat!(
		r#"{"capabilities":{"textDocumentSync":2,"hoverProvider":true,"completionProvider":{"triggerCharacters":["=","@","|","."]},"definitionProvider":true,"referencesProvider":true,"renameProvider":{"prepareProvider":true},"documentSymbolProvider":true,"codeActionProvider":true},"serverInfo":{"name":"mdt-lsp","version":""#,
		env!("CARGO_PKG_VERSION"),
		r#""}}"#,
	);
	serde_json::from_str(STATIC_RESULT).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 Client & Content-Length framing transport
// ---------------------------------------------------------------------------

/// JSON-RPC error returned by LSP request handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonRpcError {
	pub code: i32,
	pub message: String,
}

pub type LspResult<T> = Result<T, JsonRpcError>;

/// Client handle for sending LSP notifications (`publishDiagnostics`,
/// `logMessage`) over the Content-Length framed transport.
#[derive(Clone)]
pub struct Client {
	writer: Option<Arc<Mutex<Box<dyn Write + Send>>>>,
}

impl fmt::Debug for Client {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Client")
			.field("connected", &self.writer.is_some())
			.finish()
	}
}

impl Client {
	/// Create a no-op client (for unit tests).
	#[must_use]
	pub fn noop() -> Self {
		Self { writer: None }
	}

	/// Create a client writing framed JSON-RPC messages to `writer`.
	pub(crate) fn from_writer(writer: Arc<Mutex<Box<dyn Write + Send>>>) -> Self {
		Self {
			writer: Some(writer),
		}
	}

	pub fn log_message(&self, typ: MessageType, message: impl Into<String>) {
		self.log_message_inner(typ, message.into());
	}

	#[inline(never)]
	fn log_message_inner(&self, typ: MessageType, message: String) {
		if self.writer.is_none() {
			return;
		}
		let mut params = JsonObj::new();
		params.u32("type", typ.0).string("message", message);
		self.send_notification("window/logMessage", params.build());
	}

	#[inline(never)]
	pub fn publish_diagnostics(
		&self,
		uri: Uri,
		diagnostics: Vec<Diagnostic>,
		version: Option<i32>,
	) {
		if self.writer.is_none() {
			return;
		}
		let mut params = JsonObj::new();
		params
			.string("uri", uri.0)
			.field(
				"diagnostics",
				map_json_vec(diagnostics, Diagnostic::into_json),
			)
			.opt_field("version", version.map(Value::from));
		self.send_notification("textDocument/publishDiagnostics", params.build());
	}

	#[inline(never)]
	fn send_notification(&self, method: &'static str, params: Value) {
		let Some(ref writer) = self.writer else {
			return;
		};
		let mut msg = rpc_envelope(None);
		msg.str("method", method).field("params", params);
		write_lsp_frame(writer, &msg.build());
	}
}

/// Minimal wrapper matching `tower_lsp_server::LspService` for tests.
#[cfg(test)]
pub(crate) struct LspService<T>(T);

#[cfg(test)]
pub(crate) struct LspSocket;

#[cfg(test)]
impl<T> LspService<T> {
	pub(crate) fn new(init: impl FnOnce(Client) -> T) -> (Self, LspSocket) {
		(Self(init(Client::noop())), LspSocket)
	}

	pub(crate) fn inner(&self) -> &T {
		&self.0
	}
}

// ---------------------------------------------------------------------------
// Direct `serde_json::Value` incoming parameter parsers
// ---------------------------------------------------------------------------

fn take_string(val: &mut Value, field: &'static str) -> Result<String, &'static str> {
	match val.get_mut(field).map(Value::take) {
		Some(Value::String(s)) => Ok(s),
		_ => Err(field),
	}
}

fn parse_u32(val: &Value, field: &'static str) -> Result<u32, &'static str> {
	val.get(field)
		.and_then(Value::as_u64)
		.and_then(|n| u32::try_from(n).ok())
		.ok_or(field)
}

fn parse_position(val: &Value) -> Result<Position, &'static str> {
	Ok(Position {
		line: parse_u32(val, "line")?,
		character: parse_u32(val, "character")?,
	})
}

#[inline(never)]
fn parse_range(val: &Value) -> Result<Range, &'static str> {
	let start = val.get("start").ok_or("start")?;
	let end = val.get("end").ok_or("end")?;
	Ok(Range {
		start: parse_position(start)?,
		end: parse_position(end)?,
	})
}

#[inline(never)]
fn parse_text_doc_uri(val: &Value) -> Result<Uri, &'static str> {
	let s = val
		.get("textDocument")
		.and_then(|td| td.get("uri"))
		.and_then(Value::as_str)
		.ok_or("textDocument.uri")?;
	Ok(Uri(s.to_string()))
}

#[inline(never)]
fn parse_text_doc_position(val: &Value) -> Result<(Uri, Position), &'static str> {
	let uri = parse_text_doc_uri(val)?;
	let pos = val.get("position").ok_or("position")?;
	Ok((uri, parse_position(pos)?))
}

#[inline(never)]
fn parse_workspace_folders(val: &Value) -> Vec<WorkspaceFolder> {
	let Some(folders) = val.get("workspaceFolders").and_then(Value::as_array) else {
		return Vec::new();
	};
	let mut out = Vec::with_capacity(folders.len());
	for folder in folders {
		if let Some(uri_str) = folder.get("uri").and_then(Value::as_str) {
			let name = folder
				.get("name")
				.and_then(Value::as_str)
				.unwrap_or_default()
				.to_string();
			out.push(WorkspaceFolder {
				uri: Uri(uri_str.to_string()),
				name,
			});
		}
	}
	out
}

#[inline(never)]
fn parse_did_open(params: &mut Value) -> Result<(Uri, String), &'static str> {
	let td = params.get_mut("textDocument").ok_or("textDocument")?;
	let uri = Uri(take_string(td, "uri")?);
	let text = take_string(td, "text")?;
	Ok((uri, text))
}

#[inline(never)]
fn parse_did_change(
	params: &mut Value,
) -> Result<(Uri, Vec<TextDocumentContentChangeEvent>), &'static str> {
	let td = params.get_mut("textDocument").ok_or("textDocument")?;
	let uri = Uri(take_string(td, "uri")?);
	let Value::Array(raw_changes) = params
		.get_mut("contentChanges")
		.map_or(Value::Null, Value::take)
	else {
		return Err("contentChanges");
	};
	let mut changes = Vec::with_capacity(raw_changes.len());
	for mut entry in raw_changes {
		let range = match entry.get("range") {
			Some(r) if !r.is_null() => Some(parse_range(r)?),
			_ => None,
		};
		let text = take_string(&mut entry, "text")?;
		changes.push(TextDocumentContentChangeEvent { range, text });
	}
	Ok((uri, changes))
}

// ---------------------------------------------------------------------------
// Framed JSON-RPC 2.0 stdio loop
// ---------------------------------------------------------------------------

/// Read Content-Length framed LSP JSON-RPC 2.0 messages from `reader` and write
/// framed responses/notifications to `writer` until `exit` or EOF.
pub(crate) fn serve_io<R, W>(mut reader: R, writer: W)
where
	R: BufRead,
	W: Write + Send + 'static,
{
	serve_dyn(&mut reader, Box::new(writer));
}

#[inline(never)]
fn serve_dyn(reader: &mut dyn BufRead, writer: Box<dyn Write + Send>) {
	let writer_arc: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(writer));
	let client = Client::from_writer(Arc::clone(&writer_arc));
	let server = MdtLanguageServer::new(client);

	let mut shutdown_requested = false;

	while let Some(body) = read_lsp_frame(reader) {
		if !handle_message(&server, &writer_arc, &body, &mut shutdown_requested) {
			break;
		}
	}
}

/// Process one raw JSON-RPC message frame. Returns `false` on `exit`.
#[inline(never)]
fn handle_message(
	server: &MdtLanguageServer,
	writer: &Mutex<Box<dyn Write + Send>>,
	body: &[u8],
	shutdown_requested: &mut bool,
) -> bool {
	let parsed: Result<Value, String> = match std::str::from_utf8(body) {
		Ok(text) => serde_json::from_str(text).map_err(|error| error.to_string()),
		Err(error) => Err(error.to_string()),
	};
	let message = match parsed {
		Ok(val) => val,
		Err(error) => {
			write_lsp_frame(
				writer,
				&rpc_error(Value::Null, -32700, &format!("parse error: {error}")),
			);
			return true;
		}
	};

	let Value::Object(mut obj) = message else {
		return true;
	};

	let id = obj.remove("id");
	let Some(method) = obj.remove("method").and_then(|v| {
		match v {
			Value::String(s) => Some(s),
			_ => None,
		}
	}) else {
		if let Some(req_id) = id {
			write_lsp_frame(
				writer,
				&rpc_error(req_id, -32600, "invalid request: missing method"),
			);
		}
		return true;
	};

	if method == "exit" {
		return false;
	}

	let mut params = obj.remove("params").unwrap_or(Value::Null);

	if let Some(req_id) = id {
		let response = handle_request(server, req_id, &method, &params, shutdown_requested);
		write_lsp_frame(writer, &response);
	} else {
		handle_notification(server, &method, &mut params);
	}

	true
}

fn to_json_array<T>(items: Option<Vec<T>>, into_json: fn(T) -> Value) -> Value {
	items.map_or(Value::Null, |xs| map_json_vec(xs, into_json))
}

#[inline(never)]
fn handle_request(
	server: &MdtLanguageServer,
	req_id: Value,
	method: &str,
	params: &Value,
	shutdown_requested: &mut bool,
) -> Value {
	if method == "initialize" {
		let folders = parse_workspace_folders(params);
		return finish_request(req_id, Ok(server.initialize(&folders)));
	}
	if method == "shutdown" {
		*shutdown_requested = true;
		return finish_request(req_id, Ok(server.shutdown().map(|()| Value::Null)));
	}
	if *shutdown_requested {
		return rpc_error(req_id, -32600, "server is shutting down");
	}

	let res = match method {
		"textDocument/hover"
		| "textDocument/completion"
		| "textDocument/definition"
		| "textDocument/references"
		| "textDocument/prepareRename"
		| "textDocument/rename" => {
			match parse_text_doc_position(params) {
				Err(field) => Err(field),
				Ok((uri, pos)) => {
					match method {
						"textDocument/hover" => {
							Ok(server
								.hover(&uri, pos)
								.map(|o| o.map_or(Value::Null, Hover::into_json)))
						}
						"textDocument/completion" => {
							Ok(server
								.completion(&uri, pos)
								.map(|o| to_json_array(o, CompletionItem::into_json)))
						}
						"textDocument/definition" => {
							Ok(server
								.goto_definition(&uri, pos)
								.map(|o| o.map_or(Value::Null, GotoDefinitionResponse::into_json)))
						}
						"textDocument/references" => {
							Ok(server
								.references(&uri, pos)
								.map(|o| to_json_array(o, Location::into_json)))
						}
						"textDocument/prepareRename" => {
							Ok(server
								.prepare_rename(&uri, pos)
								.map(|o| o.map_or(Value::Null, Range::to_json)))
						}
						_ => {
							match params.get("newName").and_then(Value::as_str) {
								Some(new_name) => {
									Ok(server
										.rename(&uri, pos, new_name)
										.map(|o| o.map_or(Value::Null, WorkspaceEdit::into_json)))
								}
								None => Err("newName"),
							}
						}
					}
				}
			}
		}
		"textDocument/documentSymbol" | "textDocument/codeAction" => {
			match parse_text_doc_uri(params) {
				Err(field) => Err(field),
				Ok(uri) => {
					if method == "textDocument/documentSymbol" {
						Ok(server
							.document_symbol(&uri)
							.map(|o| to_json_array(o, DocumentSymbol::into_json)))
					} else {
						match params.get("range").ok_or("range").and_then(parse_range) {
							Ok(range) => {
								Ok(server
									.code_action(&uri, range)
									.map(|o| to_json_array(o, CodeAction::into_json)))
							}
							Err(field) => Err(field),
						}
					}
				}
			}
		}
		other => return rpc_error(req_id, -32601, &format!("method not found: `{other}`")),
	};
	finish_request(req_id, res)
}

#[inline(never)]
fn handle_notification(server: &MdtLanguageServer, method: &str, params: &mut Value) {
	match method {
		"initialized" => server.initialized(),
		"textDocument/didOpen" => {
			if let Ok((uri, text)) = parse_did_open(params) {
				server.did_open(&uri, text);
			}
		}
		"textDocument/didChange" => {
			if let Ok((uri, changes)) = parse_did_change(params) {
				server.did_change(&uri, changes);
			}
		}
		"textDocument/didSave" => {
			if let Ok(uri) = parse_text_doc_uri(params) {
				server.did_save(&uri);
			}
		}
		"textDocument/didClose" => {
			if let Ok(uri) = parse_text_doc_uri(params) {
				server.did_close(uri);
			}
		}
		_ => {}
	}
}

#[inline(never)]
fn finish_request(id: Value, res: Result<LspResult<Value>, &'static str>) -> Value {
	match res {
		Err(field) => {
			rpc_error(
				id,
				-32602,
				&format!("invalid params: missing or invalid `{field}`"),
			)
		}
		Ok(Ok(val)) => rpc_ok(id, val),
		Ok(Err(err)) => rpc_error(id, err.code, &err.message),
	}
}

#[inline(never)]
fn rpc_envelope(id: Option<Value>) -> JsonObj {
	let mut obj = JsonObj::new();
	obj.str("jsonrpc", "2.0").opt_field("id", id);
	obj
}

#[inline(never)]
fn rpc_ok(id: Value, result: Value) -> Value {
	let mut obj = rpc_envelope(Some(id));
	obj.field("result", result);
	obj.build()
}

#[inline(never)]
fn rpc_error(id: Value, code: i32, message: &str) -> Value {
	let mut err = JsonObj::new();
	err.field("code", Value::from(code)).str("message", message);
	let mut obj = rpc_envelope(Some(id));
	obj.field("error", err.build());
	obj.build()
}

#[inline(never)]
fn read_lsp_frame(reader: &mut dyn BufRead) -> Option<Vec<u8>> {
	let mut content_length: Option<usize> = None;
	let mut header_line = String::new();

	loop {
		header_line.clear();
		let n = reader.read_line(&mut header_line).ok()?;
		if n == 0 {
			return None;
		}
		let trimmed = header_line.trim();
		if trimmed.is_empty() {
			break;
		}
		if let Some((name, val)) = trimmed.split_once(':') {
			if name.trim().eq_ignore_ascii_case("content-length") {
				content_length = val.trim().parse::<usize>().ok();
			}
		}
	}

	let len = content_length?;
	if len > MAX_LSP_FRAME_BYTES {
		mdt_core::mdt_error!(
			"rejecting LSP frame of {len} bytes (exceeds limit of {MAX_LSP_FRAME_BYTES} bytes)"
		);
		return None;
	}
	let mut body = vec![0u8; len];
	reader.read_exact(&mut body).ok()?;
	Some(body)
}

#[inline(never)]
fn write_lsp_frame(writer: &Mutex<Box<dyn Write + Send>>, value: &Value) {
	let Ok(payload) = serde_json::to_string(value) else {
		return;
	};
	let Ok(mut out) = writer.lock() else {
		return;
	};
	let _ = write!(out, "Content-Length: {}\r\n\r\n", payload.len());
	let _ = out.write_all(payload.as_bytes());
	let _ = out.flush();
}
