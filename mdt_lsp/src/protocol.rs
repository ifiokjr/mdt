//! Lean native Language Server Protocol (LSP 3.17) types and Content-Length
//! framed JSON-RPC 2.0 stdio transport, replacing `tower-lsp-server`,
//! `ls-types`, `tower`, `fluent-uri`, `futures`, and `tokio`.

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

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

use crate::MdtLanguageServer;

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
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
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
		let normalized = raw.replace('\\', "/");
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

		Some(Cow::Owned(PathBuf::from(decoded)))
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

fn percent_decode(input: &str) -> Option<String> {
	let bytes = input.as_bytes();
	if !bytes.contains(&b'%') {
		return Some(input.to_string());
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
	String::from_utf8(out).ok()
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
	pub line: u32,
	pub character: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Range {
	pub start: Position,
	pub end: Position,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
	pub uri: Uri,
	pub range: Range,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocationLink {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub origin_selection_range: Option<Range>,
	pub target_uri: Uri,
	pub target_range: Range,
	pub target_selection_range: Range,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextEdit {
	pub range: Range,
	pub new_text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceEdit {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub changes: Option<HashMap<Uri, Vec<TextEdit>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DiagnosticSeverity(u32);

impl DiagnosticSeverity {
	pub const ERROR: Self = Self(1);
	pub const HINT: Self = Self(4);
	pub const INFORMATION: Self = Self(3);
	pub const WARNING: Self = Self(2);
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnostic {
	pub range: Range,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub severity: Option<DiagnosticSeverity>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub source: Option<String>,
	pub message: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub data: Option<Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarkupKind {
	PlainText,
	Markdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkupContent {
	pub kind: MarkupKind,
	pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HoverContents {
	Scalar(String),
	Markup(MarkupContent),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hover {
	pub contents: HoverContents,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub range: Option<Range>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CompletionItemKind(u32);

impl CompletionItemKind {
	pub const FUNCTION: Self = Self(3);
	pub const REFERENCE: Self = Self(18);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Documentation {
	String(String),
	MarkupContent(MarkupContent),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionItem {
	pub label: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub kind: Option<CompletionItemKind>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub detail: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub documentation: Option<Documentation>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub sort_text: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub text_edit: Option<TextEdit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CompletionResponse {
	Array(Vec<CompletionItem>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GotoDefinitionResponse {
	Scalar(Location),
	Array(Vec<Location>),
	Link(Vec<LocationLink>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SymbolKind(u32);

impl SymbolKind {
	pub const CLASS: Self = Self(5);
	pub const VARIABLE: Self = Self(13);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentSymbol {
	pub name: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub detail: Option<String>,
	pub kind: SymbolKind,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tags: Option<Vec<u32>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub deprecated: Option<bool>,
	pub range: Range,
	pub selection_range: Range,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub children: Option<Vec<DocumentSymbol>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DocumentSymbolResponse {
	Nested(Vec<DocumentSymbol>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CodeActionKind(pub Cow<'static, str>);

impl CodeActionKind {
	pub const QUICKFIX: Self = Self(Cow::Borrowed("quickfix"));
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
	pub title: String,
	pub command: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub arguments: Option<Vec<Value>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeAction {
	pub title: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub kind: Option<CodeActionKind>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub diagnostics: Option<Vec<Diagnostic>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub edit: Option<WorkspaceEdit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CodeActionOrCommand {
	Command(Command),
	CodeAction(CodeAction),
}

pub type CodeActionResponse = Vec<CodeActionOrCommand>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PrepareRenameResponse {
	Range(Range),
	RangeWithPlaceholder {
		range: Range,
		placeholder: String,
	},
	#[serde(rename_all = "camelCase")]
	DefaultBehavior {
		default_behavior: bool,
	},
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MessageType(u32);

impl MessageType {
	pub const ERROR: Self = Self(1);
	pub const INFO: Self = Self(3);
	pub const LOG: Self = Self(4);
	pub const WARNING: Self = Self(2);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OneOf<A, B> {
	Left(A),
	Right(B),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TextDocumentSyncKind(u32);

impl TextDocumentSyncKind {
	pub const FULL: Self = Self(1);
	pub const INCREMENTAL: Self = Self(2);
	pub const NONE: Self = Self(0);
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TextDocumentSyncCapability {
	Kind(TextDocumentSyncKind),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HoverProviderCapability {
	Simple(bool),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CodeActionProviderCapability {
	Simple(bool),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkDoneProgressOptions {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub work_done_progress: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionOptions {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub trigger_characters: Option<Vec<String>>,
	#[serde(flatten)]
	pub work_done_progress_options: WorkDoneProgressOptions,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameOptions {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub prepare_provider: Option<bool>,
	#[serde(flatten)]
	pub work_done_progress_options: WorkDoneProgressOptions,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub text_document_sync: Option<TextDocumentSyncCapability>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub hover_provider: Option<HoverProviderCapability>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub completion_provider: Option<CompletionOptions>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub definition_provider: Option<OneOf<bool, WorkDoneProgressOptions>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub references_provider: Option<OneOf<bool, WorkDoneProgressOptions>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub rename_provider: Option<OneOf<bool, RenameOptions>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub document_symbol_provider: Option<OneOf<bool, WorkDoneProgressOptions>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub code_action_provider: Option<CodeActionProviderCapability>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
	pub name: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
	pub capabilities: ServerCapabilities,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub server_info: Option<ServerInfo>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub offset_encoding: Option<String>,
}

// ---------------------------------------------------------------------------
// Request / Notification parameter types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFolder {
	pub uri: Uri,
	pub name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
	#[serde(default)]
	pub process_id: Option<u32>,
	#[serde(default)]
	pub workspace_folders: Option<Vec<WorkspaceFolder>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitializedParams {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextDocumentIdentifier {
	pub uri: Uri,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionedTextDocumentIdentifier {
	pub uri: Uri,
	pub version: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentItem {
	pub uri: Uri,
	pub language_id: String,
	pub version: i32,
	pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentPositionParams {
	pub text_document: TextDocumentIdentifier,
	pub position: Position,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkDoneProgressParams {
	#[serde(default)]
	pub work_done_token: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialResultParams {
	#[serde(default)]
	pub partial_result_token: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidOpenTextDocumentParams {
	pub text_document: TextDocumentItem,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDocumentContentChangeEvent {
	#[serde(default)]
	pub range: Option<Range>,
	#[serde(default)]
	pub range_length: Option<u32>,
	pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidChangeTextDocumentParams {
	pub text_document: VersionedTextDocumentIdentifier,
	pub content_changes: Vec<TextDocumentContentChangeEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidSaveTextDocumentParams {
	pub text_document: TextDocumentIdentifier,
	#[serde(default)]
	pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DidCloseTextDocumentParams {
	pub text_document: TextDocumentIdentifier,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HoverParams {
	#[serde(flatten)]
	pub text_document_position_params: TextDocumentPositionParams,
	#[serde(flatten)]
	pub work_done_progress_params: WorkDoneProgressParams,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompletionParams {
	#[serde(flatten)]
	pub text_document_position: TextDocumentPositionParams,
	#[serde(flatten)]
	pub work_done_progress_params: WorkDoneProgressParams,
	#[serde(flatten)]
	pub partial_result_params: PartialResultParams,
	#[serde(default)]
	pub context: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GotoDefinitionParams {
	#[serde(flatten)]
	pub text_document_position_params: TextDocumentPositionParams,
	#[serde(flatten)]
	pub work_done_progress_params: WorkDoneProgressParams,
	#[serde(flatten)]
	pub partial_result_params: PartialResultParams,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentSymbolParams {
	pub text_document: TextDocumentIdentifier,
	#[serde(flatten)]
	pub work_done_progress_params: WorkDoneProgressParams,
	#[serde(flatten)]
	pub partial_result_params: PartialResultParams,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeActionContext {
	#[serde(default)]
	pub diagnostics: Vec<Diagnostic>,
	#[serde(default)]
	pub only: Option<Vec<CodeActionKind>>,
	#[serde(default)]
	pub trigger_kind: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeActionParams {
	pub text_document: TextDocumentIdentifier,
	pub range: Range,
	pub context: CodeActionContext,
	#[serde(flatten)]
	pub work_done_progress_params: WorkDoneProgressParams,
	#[serde(flatten)]
	pub partial_result_params: PartialResultParams,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceContext {
	#[serde(default)]
	pub include_declaration: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferenceParams {
	#[serde(flatten)]
	pub text_document_position: TextDocumentPositionParams,
	#[serde(flatten)]
	pub work_done_progress_params: WorkDoneProgressParams,
	#[serde(flatten)]
	pub partial_result_params: PartialResultParams,
	pub context: ReferenceContext,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameParams {
	#[serde(flatten)]
	pub text_document_position: TextDocumentPositionParams,
	pub new_name: String,
	#[serde(flatten)]
	pub work_done_progress_params: WorkDoneProgressParams,
}

// ---------------------------------------------------------------------------
// JSON-RPC 2.0 Client & Content-Length framing transport
// ---------------------------------------------------------------------------

/// JSON-RPC error returned by LSP request handlers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
		self.send_notification(
			"window/logMessage",
			serde_json::json!({
				"type": typ,
				"message": message.into(),
			}),
		);
	}

	pub fn publish_diagnostics(
		&self,
		uri: Uri,
		diagnostics: Vec<Diagnostic>,
		version: Option<i32>,
	) {
		let mut params = serde_json::Map::with_capacity(3);
		params.insert(
			"uri".to_string(),
			serde_json::to_value(uri).unwrap_or(Value::Null),
		);
		params.insert(
			"diagnostics".to_string(),
			serde_json::to_value(diagnostics).unwrap_or(Value::Array(Vec::new())),
		);
		if let Some(v) = version {
			params.insert("version".to_string(), Value::from(v));
		}
		self.send_notification("textDocument/publishDiagnostics", Value::Object(params));
	}

	fn send_notification(&self, method: &str, params: Value) {
		let Some(ref writer) = self.writer else {
			return;
		};
		let mut msg = serde_json::Map::with_capacity(3);
		msg.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
		msg.insert("method".to_string(), Value::String(method.to_string()));
		msg.insert("params".to_string(), params);
		write_lsp_frame(writer, &Value::Object(msg));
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

/// Read Content-Length framed LSP JSON-RPC 2.0 messages from `reader` and write
/// framed responses/notifications to `writer` until `exit` or EOF.
pub(crate) fn serve_io<R, W>(mut reader: R, writer: W)
where
	R: BufRead,
	W: Write + Send + 'static,
{
	let writer_arc: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(writer)));
	let client = Client::from_writer(Arc::clone(&writer_arc));
	let server = MdtLanguageServer::new(client);

	let mut shutdown_requested = false;

	while let Some(body) = read_lsp_frame(&mut reader) {
		let message: Value = match serde_json::from_slice(&body) {
			Ok(val) => val,
			Err(error) => {
				write_lsp_frame(
					&writer_arc,
					&rpc_error(Value::Null, -32700, format!("parse error: {error}")),
				);
				continue;
			}
		};

		let id = message.get("id").cloned();
		let Some(method) = message.get("method").and_then(Value::as_str) else {
			if let Some(req_id) = id {
				write_lsp_frame(
					&writer_arc,
					&rpc_error(req_id, -32600, "invalid request: missing method"),
				);
			}
			continue;
		};

		if method == "exit" {
			break;
		}

		let params = message.get("params").cloned().unwrap_or(Value::Null);

		if let Some(req_id) = id {
			let response = match method {
				"initialize" => dispatch_request(req_id, params, |p| server.initialize(p)),
				"shutdown" => {
					shutdown_requested = true;
					match server.shutdown() {
						Ok(()) => rpc_ok(req_id, Value::Null),
						Err(err) => rpc_error(req_id, err.code, err.message),
					}
				}
				_ if shutdown_requested => rpc_error(req_id, -32600, "server is shutting down"),
				"textDocument/hover" => dispatch_request(req_id, params, |p| server.hover(p)),
				"textDocument/completion" => {
					dispatch_request(req_id, params, |p| server.completion(p))
				}
				"textDocument/definition" => {
					dispatch_request(req_id, params, |p| server.goto_definition(p))
				}
				"textDocument/documentSymbol" => {
					dispatch_request(req_id, params, |p| server.document_symbol(p))
				}
				"textDocument/codeAction" => {
					dispatch_request(req_id, params, |p| server.code_action(p))
				}
				"textDocument/references" => {
					dispatch_request(req_id, params, |p| server.references(p))
				}
				"textDocument/prepareRename" => {
					dispatch_request(req_id, params, |p| server.prepare_rename(p))
				}
				"textDocument/rename" => dispatch_request(req_id, params, |p| server.rename(p)),
				other => rpc_error(req_id, -32601, format!("method not found: `{other}`")),
			};
			write_lsp_frame(&writer_arc, &response);
		} else {
			// Notification
			match method {
				"initialized" => server.initialized(InitializedParams {}),
				"textDocument/didOpen" => {
					if let Ok(p) = serde_json::from_value(params) {
						server.did_open(p);
					}
				}
				"textDocument/didChange" => {
					if let Ok(p) = serde_json::from_value(params) {
						server.did_change(p);
					}
				}
				"textDocument/didSave" => {
					if let Ok(p) = serde_json::from_value(params) {
						server.did_save(p);
					}
				}
				"textDocument/didClose" => {
					if let Ok(p) = serde_json::from_value(params) {
						server.did_close(p);
					}
				}
				_ => {}
			}
		}
	}
}

fn dispatch_request<P, R, F>(id: Value, params: Value, handler: F) -> Value
where
	P: for<'de> Deserialize<'de>,
	R: Serialize,
	F: FnOnce(P) -> LspResult<R>,
{
	let parsed: P = match serde_json::from_value(params) {
		Ok(p) => p,
		Err(err) => return rpc_error(id, -32602, format!("invalid params: {err}")),
	};
	match handler(parsed) {
		Ok(res) => rpc_ok(id, serde_json::to_value(res).unwrap_or(Value::Null)),
		Err(err) => rpc_error(id, err.code, err.message),
	}
}

fn rpc_ok(id: Value, result: Value) -> Value {
	let mut obj = serde_json::Map::with_capacity(3);
	obj.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
	obj.insert("id".to_string(), id);
	obj.insert("result".to_string(), result);
	Value::Object(obj)
}

fn rpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
	let mut err = serde_json::Map::with_capacity(2);
	err.insert("code".to_string(), Value::from(code));
	err.insert("message".to_string(), Value::String(message.into()));

	let mut obj = serde_json::Map::with_capacity(3);
	obj.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
	obj.insert("id".to_string(), id);
	obj.insert("error".to_string(), Value::Object(err));
	Value::Object(obj)
}

fn read_lsp_frame<R: BufRead>(reader: &mut R) -> Option<Vec<u8>> {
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
	let mut body = vec![0u8; len];
	reader.read_exact(&mut body).ok()?;
	Some(body)
}

fn write_lsp_frame(writer: &Mutex<Box<dyn Write + Send>>, value: &Value) {
	let Ok(payload) = serde_json::to_vec(value) else {
		return;
	};
	let Ok(mut out) = writer.lock() else {
		return;
	};
	let header = format!("Content-Length: {}\r\n\r\n", payload.len());
	let _ = out.write_all(header.as_bytes());
	let _ = out.write_all(&payload);
	let _ = out.flush();
}
