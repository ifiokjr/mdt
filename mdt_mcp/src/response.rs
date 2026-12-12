//! JSON payloads shared by the tools.
//!
//! Every tool answers with a JSON object carrying `ok`, `action`, and
//! `summary`, sent both as text and as structured content. A tool that could
//! not perform its action answers with an `isError` result whose payload adds
//! `error: { code, message, help? }`, so clients that hide JSON-RPC errors from
//! the model still show it what went wrong.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use mdt_core::BlockType;
use mdt_core::CheckResult;
use mdt_core::MdtError;
use mdt_core::RenderError;
use mdt_core::TemplateWarning;
use mdt_core::doctor::sorted_render_errors;
use mdt_core::project::ConsumerEntry;
use mdt_core::project::ProjectContext;
use mdt_core::project::ValidationOptions;
use mdt_core::project::relative_display_path;
use serde_json::Map;
use serde_json::Value;

use crate::protocol::CallToolResult;

/// Lightweight builder for `serde_json::Value::Object` with non-generic typed
/// setters, avoiding `serde::Serialize` derives and `serde_json::json!`
/// monomorphization bloat.
pub(crate) struct JsonObj(Map<String, Value>);

impl JsonObj {
	pub(crate) fn new() -> Self {
		Self(Map::new())
	}

	pub(crate) fn with_capacity(cap: usize) -> Self {
		Self(Map::with_capacity(cap))
	}

	#[inline(never)]
	fn insert_val(&mut self, key: &'static str, value: Value) {
		self.0.insert(key.to_string(), value);
	}

	pub(crate) fn set(mut self, key: &'static str, value: Value) -> Self {
		self.insert_val(key, value);
		self
	}

	pub(crate) fn str(mut self, key: &'static str, value: &str) -> Self {
		self.insert_val(key, Value::String(value.to_string()));
		self
	}

	pub(crate) fn string(mut self, key: &'static str, value: String) -> Self {
		self.insert_val(key, Value::String(value));
		self
	}

	pub(crate) fn opt_str(mut self, key: &'static str, value: Option<&str>) -> Self {
		if let Some(v) = value {
			self.insert_val(key, Value::String(v.to_string()));
		}
		self
	}

	pub(crate) fn opt_string(mut self, key: &'static str, value: Option<String>) -> Self {
		if let Some(v) = value {
			self.insert_val(key, Value::String(v));
		}
		self
	}

	pub(crate) fn null_or_str(mut self, key: &'static str, value: Option<&str>) -> Self {
		let val = value.map_or(Value::Null, |v| Value::String(v.to_string()));
		self.insert_val(key, val);
		self
	}

	pub(crate) fn null_or_string(mut self, key: &'static str, value: Option<String>) -> Self {
		self.insert_val(key, value.map_or(Value::Null, Value::String));
		self
	}

	pub(crate) fn bool(mut self, key: &'static str, value: bool) -> Self {
		self.insert_val(key, Value::Bool(value));
		self
	}

	pub(crate) fn opt_bool(mut self, key: &'static str, value: Option<bool>) -> Self {
		if let Some(v) = value {
			self.insert_val(key, Value::Bool(v));
		}
		self
	}

	pub(crate) fn usize(mut self, key: &'static str, value: usize) -> Self {
		self.insert_val(key, Value::from(value));
		self
	}

	pub(crate) fn null_or_usize(mut self, key: &'static str, value: Option<usize>) -> Self {
		self.insert_val(key, value.map_or(Value::Null, Value::from));
		self
	}

	pub(crate) fn null_or_u32(mut self, key: &'static str, value: Option<u32>) -> Self {
		self.insert_val(key, value.map_or(Value::Null, Value::from));
		self
	}

	pub(crate) fn u64(mut self, key: &'static str, value: u64) -> Self {
		self.insert_val(key, Value::from(value));
		self
	}

	pub(crate) fn strings(mut self, key: &'static str, values: Vec<String>) -> Self {
		self.insert_val(key, strings_value(values));
		self
	}

	pub(crate) fn values(mut self, key: &'static str, values: Vec<Value>) -> Self {
		self.insert_val(key, Value::Array(values));
		self
	}

	pub(crate) fn build(self) -> Value {
		Value::Object(self.0)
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
	Value::Array(values.into_iter().map(Value::String).collect())
}

#[inline(never)]
pub(crate) fn string_slice_value(values: &[String]) -> Value {
	Value::Array(values.iter().cloned().map(Value::String).collect())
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
		Self {
			code: code.to_string(),
			message: message.into(),
			help: None,
			details: Map::new(),
		}
	}

	/// Add a top-level field to the error payload.
	pub(crate) fn with_detail(mut self, key: &'static str, value: Value) -> Self {
		self.details.insert(key.to_string(), value);
		self
	}

	/// The `isError` tool result reporting this failure for `action`.
	pub(crate) fn into_result(self, action: &'static str) -> CallToolResult {
		let error_obj = JsonObj::with_capacity(3)
			.string("code", self.code)
			.str("message", &self.message)
			.opt_string("help", self.help)
			.build();
		let mut payload = Map::with_capacity(4 + self.details.len());
		payload.insert("ok".to_string(), Value::Bool(false));
		payload.insert("action".to_string(), Value::String(action.to_string()));
		payload.insert("summary".to_string(), Value::String(self.message));
		payload.insert("error".to_string(), error_obj);
		payload.extend(self.details);
		CallToolResult::error(Value::Object(payload))
	}
}

impl From<MdtError> for ToolError {
	fn from(error: MdtError) -> Self {
		use miette::Diagnostic as _;

		Self {
			code: error
				.code()
				.map_or_else(|| "mdt::error".to_string(), |code| code.to_string()),
			help: error.help().map(|help| help.to_string()),
			message: error.to_string(),
			details: Map::new(),
		}
	}
}

/// A successful tool result whose text and structured content are `payload`.
pub(crate) fn json_result(payload: Value) -> CallToolResult {
	CallToolResult::success(payload)
}

/// The project's diagnostics that `options` does not silence, in source
/// order, together with the count of error-severity diagnostics.
pub(crate) fn diagnostics_json(
	ctx: &ProjectContext,
	root: &Path,
	options: &ValidationOptions,
) -> (Vec<Value>, usize) {
	let entries: Vec<_> = ctx
		.project
		.diagnostics
		.iter()
		.filter(|diagnostic| !diagnostic.is_ignored(options))
		.map(|diagnostic| (relative_display_path(&diagnostic.file, root), diagnostic))
		.collect();
	let order = sort_indices(entries.len(), &mut |a, b| {
		(&entries[a].0, entries[a].1.line, entries[a].1.column).cmp(&(
			&entries[b].0,
			entries[b].1.line,
			entries[b].1.column,
		))
	});

	let mut errors = 0usize;
	let values = order
		.into_iter()
		.map(|idx| {
			let (file, diagnostic) = &entries[idx];
			let code = diagnostic.kind.code();
			let severity = if diagnostic.is_error(options) {
				errors += 1;
				"error"
			} else {
				"warning"
			};
			JsonObj::with_capacity(7)
				.str("kind", code.trim_start_matches("mdt::"))
				.str("code", code)
				.str("severity", severity)
				.str("file", file)
				.usize("line", diagnostic.line)
				.usize("column", diagnostic.column)
				.string("message", diagnostic.message())
				.build()
		})
		.collect();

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
pub(crate) fn consumer_info_obj(
	consumer: &ConsumerEntry,
	root: &Path,
	status: ConsumerStatus,
	render_error: Option<&str>,
) -> JsonObj {
	let transformers: Vec<String> = consumer
		.block
		.transformers
		.iter()
		.map(|transformer| transformer.r#type.to_string())
		.collect();

	JsonObj::with_capacity(12)
		.str("type", block_kind(consumer.block.r#type))
		.str("name", &consumer.block.name)
		.string("file", relative_display_path(&consumer.file, root))
		.usize("line", consumer.block.opening.start.line)
		.usize("column", consumer.block.opening.start.column)
		.strings("transformers", transformers)
		.set("arguments", string_slice_value(&consumer.block.arguments))
		.str("status", status.as_str())
		.bool("is_stale", status == ConsumerStatus::Stale)
		.opt_str("render_error", render_error)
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
	order.into_iter().map(|idx| consumers[idx]).collect()
}

fn render_error_to_json(error: &RenderError, file: &str) -> Value {
	JsonObj::with_capacity(5)
		.str("block_name", &error.block_name)
		.str("file", file)
		.usize("line", error.line)
		.usize("column", error.column)
		.str("message", &error.message)
		.build()
}

/// Render errors from a [`CheckResult`], ordered via
/// [`mdt_core::doctor::sorted_render_errors`].
pub(crate) fn check_render_errors_json(result: &CheckResult, root: &Path) -> Vec<Value> {
	sorted_render_errors(result, root)
		.into_iter()
		.map(|error| render_error_to_json(error, &relative_display_path(&error.file, root)))
		.collect()
}

/// Render errors from a slice (e.g. [`mdt_core::UpdateResult::render_errors`]),
/// sorted into stable file and position order.
pub(crate) fn slice_render_errors_json(errors: &[RenderError], root: &Path) -> Vec<Value> {
	let entries: Vec<_> = errors
		.iter()
		.map(|error| (relative_display_path(&error.file, root), error))
		.collect();
	let order = sort_indices(entries.len(), &mut |a, b| {
		entries[a]
			.0
			.cmp(&entries[b].0)
			.then_with(|| entries[a].1.line.cmp(&entries[b].1.line))
			.then_with(|| entries[a].1.column.cmp(&entries[b].1.column))
			.then_with(|| entries[a].1.block_name.cmp(&entries[b].1.block_name))
	});
	order
		.into_iter()
		.map(|idx| {
			let (file, error) = &entries[idx];
			render_error_to_json(error, file)
		})
		.collect()
}

/// Undefined template variable warnings, sorted by file and block name.
pub(crate) fn template_warnings_json(warnings: &[TemplateWarning], root: &Path) -> Vec<Value> {
	let entries: Vec<_> = warnings
		.iter()
		.map(|warning| (relative_display_path(&warning.provider_file, root), warning))
		.collect();
	let order = sort_indices(entries.len(), &mut |a, b| {
		(&entries[a].0, &entries[a].1.block_name).cmp(&(&entries[b].0, &entries[b].1.block_name))
	});

	order
		.into_iter()
		.map(|idx| {
			let (file, warning) = &entries[idx];
			let mut undefined_variables = warning.undefined_variables.clone();
			undefined_variables.sort();
			JsonObj::with_capacity(4)
				.str("block_name", &warning.block_name)
				.str("file", file)
				.strings("undefined_variables", undefined_variables)
				.bool("template_rendered", warning.template_rendered)
				.build()
		})
		.collect()
}

/// The engine's explanation of a render failure, without the "template
/// rendering failed" prefix, matching [`mdt_core::RenderError::message`].
pub(crate) fn render_failure_message(error: MdtError) -> String {
	match error {
		MdtError::TemplateRender(message) => message,
		other => other.to_string(),
	}
}
