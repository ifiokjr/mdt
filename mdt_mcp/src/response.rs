//! JSON payloads shared by the tools.
//!
//! Every tool answers with a JSON object carrying `ok`, `action`, and
//! `summary`, sent both as text and as structured content. A tool that could
//! not perform its action answers with an `isError` result whose payload adds
//! `error: { code, message, help? }`, so clients that hide JSON-RPC errors from
//! the model still show it what went wrong.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use mdt_core::BlockType;
use mdt_core::CheckResult;
use mdt_core::MdtError;
use mdt_core::RenderError;
use mdt_core::TemplateWarning;
use mdt_core::project::ConsumerEntry;
use mdt_core::project::ProjectContext;
use mdt_core::project::ValidationOptions;
use mdt_core::project::relative_display_path;
use serde_json::Map;
use serde_json::Value;

use crate::protocol::CallToolResult;

/// Lightweight builder for `serde_json::Value::Object` with non-generic
/// in-place setters, avoiding `serde::Serialize` derives, `serde_json::json!`
/// monomorphization, and by-value `Map` copies across chained calls.
pub(crate) struct JsonObj(Map<String, Value>);

impl JsonObj {
	pub(crate) fn new() -> Self {
		Self(Map::new())
	}

	/// Parse a JSON object string into a mutable builder (falls back to an
	/// empty object if the input is not a JSON object).
	#[inline(never)]
	pub(crate) fn from_json_str(raw: &str) -> Self {
		match serde_json::from_str::<Value>(raw) {
			Ok(Value::Object(map)) => Self(map),
			_ => Self::new(),
		}
	}

	/// Start a standard MCP tool response carrying `ok`, `action`, and
	/// `summary`.
	#[inline(never)]
	pub(crate) fn tool_response(ok: bool, action: &'static str, summary: String) -> Self {
		let mut obj = Self::new();
		obj.bool("ok", ok)
			.str("action", action)
			.string("summary", summary);
		obj
	}

	#[inline(never)]
	pub(crate) fn remove(&mut self, key: &str) -> Option<Value> {
		self.0.remove(key)
	}

	#[inline(never)]
	pub(crate) fn set(&mut self, key: &'static str, value: Value) -> &mut Self {
		self.0.insert(key.to_string(), value);
		self
	}

	#[inline(never)]
	pub(crate) fn str(&mut self, key: &'static str, value: &str) -> &mut Self {
		self.set(key, Value::String(value.to_string()))
	}

	#[inline(never)]
	pub(crate) fn string(&mut self, key: &'static str, value: String) -> &mut Self {
		self.set(key, Value::String(value))
	}

	#[inline(never)]
	pub(crate) fn opt_str(&mut self, key: &'static str, value: Option<&str>) -> &mut Self {
		if let Some(v) = value {
			self.str(key, v);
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
	pub(crate) fn null_or_str(&mut self, key: &'static str, value: Option<&str>) -> &mut Self {
		let val = value.map_or(Value::Null, |v| Value::String(v.to_string()));
		self.set(key, val)
	}

	#[inline(never)]
	pub(crate) fn null_or_string(&mut self, key: &'static str, value: Option<String>) -> &mut Self {
		self.set(key, value.map_or(Value::Null, Value::String))
	}

	#[inline(never)]
	pub(crate) fn bool(&mut self, key: &'static str, value: bool) -> &mut Self {
		self.set(key, Value::Bool(value))
	}

	#[inline(never)]
	pub(crate) fn usize(&mut self, key: &'static str, value: usize) -> &mut Self {
		self.set(key, Value::from(value))
	}

	#[inline(never)]
	pub(crate) fn null_or_usize(&mut self, key: &'static str, value: Option<usize>) -> &mut Self {
		self.set(key, value.map_or(Value::Null, Value::from))
	}

	#[inline(never)]
	pub(crate) fn strings(&mut self, key: &'static str, values: Vec<String>) -> &mut Self {
		self.set(key, strings_value(values))
	}

	#[inline(never)]
	pub(crate) fn string_slice(&mut self, key: &'static str, values: &[String]) -> &mut Self {
		self.set(key, string_slice_value(values))
	}

	#[inline(never)]
	pub(crate) fn str_slice(&mut self, key: &'static str, values: &[&str]) -> &mut Self {
		self.set(key, str_slice_value(values))
	}

	#[inline(never)]
	pub(crate) fn values(&mut self, key: &'static str, values: Vec<Value>) -> &mut Self {
		self.set(key, Value::Array(values))
	}

	#[inline(never)]
	pub(crate) fn location(&mut self, file: &str, line: usize, column: usize) -> &mut Self {
		self.str("file", file)
			.usize("line", line)
			.usize("column", column)
	}

	#[inline(never)]
	pub(crate) fn rel_location(
		&mut self,
		file: &Path,
		root: &Path,
		line: usize,
		column: usize,
	) -> &mut Self {
		self.string("file", relative_display_path(file, root))
			.usize("line", line)
			.usize("column", column)
	}

	#[inline(never)]
	pub(crate) fn block_location(
		&mut self,
		block_name: &str,
		file: &str,
		line: usize,
		column: usize,
	) -> &mut Self {
		self.str("block_name", block_name)
			.location(file, line, column)
	}

	pub(crate) fn build(self) -> Value {
		Value::Object(self.0)
	}

	pub(crate) fn finish_tool(self) -> CallToolResult {
		CallToolResult::success(self.build())
	}
}

/// Return `0..len` sorted by `cmp`, sharing a single `slice::sort_by`
/// monomorphization across all MCP tool collections.
#[inline(never)]
pub(crate) fn sort_indices(
	len: usize,
	cmp: &mut dyn FnMut(usize, usize) -> std::cmp::Ordering,
) -> Vec<usize> {
	let mut indices: Vec<usize> = (0..len).collect();
	indices.sort_by(|&a, &b| cmp(a, b));
	indices
}

#[inline(never)]
pub(crate) fn strings_value(values: Vec<String>) -> Value {
	let mut out = Vec::with_capacity(values.len());
	for value in values {
		out.push(Value::String(value));
	}
	Value::Array(out)
}

#[inline(never)]
pub(crate) fn string_slice_value(values: &[String]) -> Value {
	let mut out = Vec::with_capacity(values.len());
	for value in values {
		out.push(Value::String(value.clone()));
	}
	Value::Array(out)
}

#[inline(never)]
pub(crate) fn str_slice_value(values: &[&str]) -> Value {
	let mut out = Vec::with_capacity(values.len());
	for &value in values {
		out.push(Value::String(value.to_string()));
	}
	Value::Array(out)
}

/// A failure that stopped a tool from performing its action.
#[derive(Debug)]
pub(crate) struct ToolError {
	/// Stable machine-readable code, such as `mdt::config_parse`.
	pub code: String,
	pub message: String,
	pub help: Option<String>,
	/// Extra top-level fields for the error payload, such as the requested
	/// `block_name`.
	details: Map<String, Value>,
}

impl ToolError {
	pub(crate) fn new(code: &str, message: impl Into<String>) -> Self {
		Self::new_inner(code, message.into())
	}

	#[inline(never)]
	fn new_inner(code: &str, message: String) -> Self {
		Self {
			code: code.to_string(),
			message,
			help: None,
			details: Map::new(),
		}
	}

	/// Add a top-level field to the error payload.
	#[inline(never)]
	pub(crate) fn with_detail(mut self, key: &'static str, value: Value) -> Self {
		self.details.insert(key.to_string(), value);
		self
	}

	/// The `isError` tool result reporting this failure for `action`.
	#[inline(never)]
	pub(crate) fn into_result(self, action: &'static str) -> CallToolResult {
		let mut error_obj = JsonObj::new();
		error_obj
			.string("code", self.code)
			.str("message", &self.message)
			.opt_string("help", self.help);
		let mut payload = JsonObj::tool_response(false, action, self.message);
		payload.set("error", error_obj.build());
		payload.0.extend(self.details);
		CallToolResult::error(payload.build())
	}
}

impl From<MdtError> for ToolError {
	fn from(error: MdtError) -> Self {
		Self {
			code: error.code().to_string(),
			help: error.help().map(Cow::into_owned),
			message: error.to_string(),
			details: Map::new(),
		}
	}
}

/// The project's diagnostics that `options` does not silence, in source
/// order, together with the count of error-severity diagnostics.
#[inline(never)]
pub(crate) fn diagnostics_json(
	ctx: &ProjectContext,
	root: &Path,
	options: &ValidationOptions,
) -> (Vec<Value>, usize) {
	let mut entries = Vec::new();
	for diagnostic in &ctx.project.diagnostics {
		if !diagnostic.is_ignored(options) {
			entries.push((relative_display_path(&diagnostic.file, root), diagnostic));
		}
	}
	let order = sort_indices(entries.len(), &mut |a, b| {
		(&entries[a].0, entries[a].1.line, entries[a].1.column).cmp(&(
			&entries[b].0,
			entries[b].1.line,
			entries[b].1.column,
		))
	});

	let mut errors = 0usize;
	let mut values = Vec::with_capacity(order.len());
	for idx in order {
		let (file, diagnostic) = &entries[idx];
		let code = diagnostic.kind.code();
		let severity = if diagnostic.is_error(options) {
			errors += 1;
			"error"
		} else {
			"warning"
		};
		let mut obj = JsonObj::new();
		obj.str("kind", code.trim_start_matches("mdt::"))
			.str("code", code)
			.str("severity", severity)
			.location(file, diagnostic.line, diagnostic.column)
			.string("message", diagnostic.message());
		values.push(obj.build());
	}

	(values, errors)
}

/// How a consumer or inline block compares with what `mdt update` would
/// write, as `mdt check` decides it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConsumerStatus {
	Current,
	Stale,
	/// The provider (or inline template) failed to render for this block.
	RenderError,
	/// No provider has this block's name.
	Orphan,
}

impl ConsumerStatus {
	pub(crate) const fn as_str(self) -> &'static str {
		match self {
			Self::Current => "current",
			Self::Stale => "stale",
			Self::RenderError => "render_error",
			Self::Orphan => "orphan",
		}
	}
}

/// Per-block outcome of [`mdt_core::check_project`], so project-wide tools
/// report the same staleness as `mdt check`, including `[padding]`, lenient
/// comparison, and `[[formatters]]`.
pub(crate) struct ConsumerStatuses {
	/// Keyed by file, then by the opening tag's line and column. Blocks
	/// without an entry are current.
	by_file: HashMap<PathBuf, StatusesByPosition>,
}

/// Status and render-failure reason, keyed by opening tag line and column.
type StatusesByPosition = HashMap<(usize, usize), (ConsumerStatus, Option<String>)>;

impl ConsumerStatuses {
	#[inline(never)]
	pub(crate) fn new(result: &CheckResult) -> Self {
		let mut statuses = Self {
			by_file: HashMap::new(),
		};

		for entry in &result.stale {
			statuses.insert(
				&entry.file,
				entry.line,
				entry.column,
				ConsumerStatus::Stale,
				None,
			);
		}

		for error in &result.render_errors {
			statuses.insert(
				&error.file,
				error.line,
				error.column,
				ConsumerStatus::RenderError,
				Some(error.message.clone()),
			);
		}

		for orphan in &result.orphans {
			statuses.insert(
				&orphan.file,
				orphan.line,
				orphan.column,
				ConsumerStatus::Orphan,
				None,
			);
		}

		statuses
	}

	fn insert(
		&mut self,
		file: &Path,
		line: usize,
		column: usize,
		status: ConsumerStatus,
		message: Option<String>,
	) {
		self.by_file
			.entry(file.to_path_buf())
			.or_default()
			.insert((line, column), (status, message));
	}

	/// The status of `consumer` and, for render failures, the reason.
	pub(crate) fn of(&self, consumer: &ConsumerEntry) -> (ConsumerStatus, Option<&str>) {
		let start = &consumer.block.opening.start;
		self.by_file
			.get(consumer.file.as_path())
			.and_then(|by_position| by_position.get(&(start.line, start.column)))
			.map_or((ConsumerStatus::Current, None), |(status, message)| {
				(*status, message.as_deref())
			})
	}
}

/// Build the base JSON object for a consumer or inline block.
#[inline(never)]
pub(crate) fn consumer_info_obj(
	consumer: &ConsumerEntry,
	root: &Path,
	status: ConsumerStatus,
	render_error: Option<&str>,
) -> JsonObj {
	let mut transformers = Vec::with_capacity(consumer.block.transformers.len());
	for transformer in &consumer.block.transformers {
		transformers.push(transformer.r#type.to_string());
	}

	let mut obj = JsonObj::new();
	obj.str("type", block_kind(consumer.block.r#type))
		.str("name", &consumer.block.name)
		.rel_location(
			&consumer.file,
			root,
			consumer.block.opening.start.line,
			consumer.block.opening.start.column,
		)
		.strings("transformers", transformers)
		.string_slice("arguments", &consumer.block.arguments)
		.str("status", status.as_str())
		.bool("is_stale", status == ConsumerStatus::Stale)
		.opt_str("render_error", render_error);
	obj
}

fn block_kind(block_type: BlockType) -> &'static str {
	match block_type {
		BlockType::Consumer => "consumer",
		BlockType::Inline => "inline",
		BlockType::Provider => "provider",
		// `BlockType` is non-exhaustive.
		_ => "unknown",
	}
}

/// Sort consumers into source order: by file, then position.
#[inline(never)]
pub(crate) fn sort_by_location<'a>(consumers: &[&'a ConsumerEntry]) -> Vec<&'a ConsumerEntry> {
	let order = sort_indices(consumers.len(), &mut |a, b| {
		let a_start = &consumers[a].block.opening.start;
		let b_start = &consumers[b].block.opening.start;
		(&consumers[a].file, a_start.line, a_start.column).cmp(&(
			&consumers[b].file,
			b_start.line,
			b_start.column,
		))
	});
	let mut out = Vec::with_capacity(order.len());
	for idx in order {
		out.push(consumers[idx]);
	}
	out
}

/// Render errors sorted into stable file, position, and block-name order.
#[inline(never)]
pub(crate) fn render_errors_json(errors: &[RenderError], root: &Path) -> Vec<Value> {
	let mut entries = Vec::with_capacity(errors.len());
	for error in errors {
		entries.push((relative_display_path(&error.file, root), error));
	}
	let order = sort_indices(entries.len(), &mut |a, b| {
		(
			&entries[a].0,
			entries[a].1.line,
			entries[a].1.column,
			&entries[a].1.block_name,
		)
			.cmp(&(
				&entries[b].0,
				entries[b].1.line,
				entries[b].1.column,
				&entries[b].1.block_name,
			))
	});
	let mut out = Vec::with_capacity(order.len());
	for idx in order {
		let (file, error) = &entries[idx];
		let mut obj = JsonObj::new();
		obj.block_location(&error.block_name, file, error.line, error.column)
			.str("message", &error.message);
		out.push(obj.build());
	}
	out
}

/// Undefined template variable warnings, sorted by file and block name.
#[inline(never)]
pub(crate) fn template_warnings_json(warnings: &[TemplateWarning], root: &Path) -> Vec<Value> {
	let mut entries = Vec::with_capacity(warnings.len());
	for warning in warnings {
		entries.push((relative_display_path(&warning.provider_file, root), warning));
	}
	let order = sort_indices(entries.len(), &mut |a, b| {
		(&entries[a].0, &entries[a].1.block_name).cmp(&(&entries[b].0, &entries[b].1.block_name))
	});

	let mut out = Vec::with_capacity(order.len());
	for idx in order {
		let (file, warning) = &entries[idx];
		let mut undefined_variables = warning.undefined_variables.clone();
		undefined_variables.sort();
		let mut obj = JsonObj::new();
		obj.str("block_name", &warning.block_name)
			.str("file", file)
			.strings("undefined_variables", undefined_variables)
			.bool("template_rendered", warning.template_rendered);
		out.push(obj.build());
	}
	out
}

/// The engine's explanation of a render failure, without the "template
/// rendering failed" prefix, matching [`mdt_core::RenderError::message`].
pub(crate) fn render_failure_message(error: MdtError) -> String {
	match error {
		MdtError::TemplateRender(message) => message,
		other => other.to_string(),
	}
}
