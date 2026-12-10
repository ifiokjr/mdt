//! Lean native Model Context Protocol (MCP) JSON-RPC 2.0 stdio transport and
//! protocol types, replacing `rmcp`, `schemars`, `chrono`, `uuid`, and `tokio`.

use std::io::BufRead;
use std::io::Write;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use crate::BlockParam;
use crate::CheckParam;
use crate::DoctorParam;
use crate::InfoParam;
use crate::InitParam;
use crate::ListParam;
use crate::MdtMcpServer;
use crate::ReuseParam;
use crate::UpdateParam;

pub(crate) const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

/// Wrapper matching the ergonomic parameter convention for tool handlers.
#[derive(Debug, Clone)]
pub struct Parameters<T>(pub T);

/// Text content item returned inside [`CallToolResult::content`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextContent {
	pub text: String,
}

/// Content item returned by an MCP tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ContentBlock {
	Text(TextContent),
}

impl ContentBlock {
	#[must_use]
	pub fn text(text: impl Into<String>) -> Self {
		Self::Text(TextContent { text: text.into() })
	}
}

/// Result of invoking an MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
	pub content: Vec<ContentBlock>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub structured_content: Option<Value>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub is_error: Option<bool>,
}

impl CallToolResult {
	#[must_use]
	pub fn success(content: Vec<ContentBlock>) -> Self {
		Self {
			content,
			structured_content: None,
			is_error: Some(false),
		}
	}

	#[must_use]
	pub fn error(content: Vec<ContentBlock>) -> Self {
		Self {
			content,
			structured_content: None,
			is_error: Some(true),
		}
	}
}

/// MCP tool annotations describing read-only / destructive / idempotent hints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub read_only_hint: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub destructive_hint: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub idempotent_hint: Option<bool>,
}

/// MCP tool descriptor exposed by `tools/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Tool {
	pub name: &'static str,
	pub description: &'static str,
	pub input_schema: Value,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub annotations: Option<ToolAnnotations>,
}

/// Server implementation name and version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Implementation {
	pub name: String,
	pub version: String,
}

/// Tools capability marker.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ToolsCapability {}

/// Server capabilities reported in `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerCapabilities {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub tools: Option<ToolsCapability>,
}

/// Server metadata returned by `MdtMcpServer::get_info` and `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
	pub protocol_version: String,
	pub capabilities: ServerCapabilities,
	pub server_info: Implementation,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub instructions: Option<String>,
}

/// Tool registry for `MdtMcpServer`.
#[derive(Debug, Clone, Default)]
pub struct ToolRouter;

impl ToolRouter {
	/// Return metadata, JSON schemas, and annotations for all 9 mdt MCP tools.
	#[must_use]
	pub fn list_all(&self) -> Vec<Tool> {
		vec![
			Tool {
				name: "mdt_check",
				description: "Check that every consumer block matches its provider, exactly like \
				              `mdt check`. Read-only. Returns JSON with `ok` (false on stale \
				              consumers, formatter-only stale files, render errors, orphan \
				              consumers, or validation errors), `summary`, `stale`, \
				              `stale_files`, `render_errors`, `orphans` (with suggested provider \
				              names), `diagnostics` (parser and validation errors and warnings), \
				              `warnings` (undefined template variables), and \
				              `missing_provider_names`.",
				input_schema: schema_with_validation(&[]),
				annotations: Some(read_only_annotations()),
			},
			Tool {
				name: "mdt_doctor",
				description: "Run the same health checks as `mdt doctor` to diagnose an mdt \
				              project. Read-only. Checks config discovery and parsing, data \
				              sources, template layout, duplicate providers, orphan consumers, \
				              unused providers, parser diagnostics, consumer sync, and cache \
				              health. Returns JSON with `ok` (false when any check fails), \
				              `summary`, `counts` (`pass`, `warn`, `fail`, `skip`), and `checks`; \
				              each check carries `id`, `title`, `status` (`pass`, `warn`, `fail`, \
				              or `skip`), `message`, and an optional `hint` describing the fix.",
				input_schema: schema_with_validation(&[]),
				annotations: Some(read_only_annotations()),
			},
			Tool {
				name: "mdt_info",
				description: "Inspect a project the same way `mdt info` does. Read-only. Returns \
				              JSON with `ok`, `summary`, and the report sections at the top \
				              level: `project` (root and resolved config), `blocks` (provider, \
				              consumer, orphan, and unused counts), `data` (namespaces and their \
				              sources), `templates` (configured dirs, canonical hints, discovered \
				              files), `diagnostics` (totals and missing provider names), and \
				              `cache` (artifact state, schema compatibility, and reuse telemetry).",
				input_schema: json!({
					"type": "object",
					"properties": {
						"path": path_schema(false),
					},
				}),
				annotations: Some(read_only_annotations()),
			},
			Tool {
				name: "mdt_update",
				description: "Write the latest provider content into every stale consumer block, \
				              exactly like `mdt update`. With `dry_run: true`, reports what would \
				              change without writing. With `block_names`, syncs only consumers of \
				              those blocks (the scan stays project-wide; validation still gates \
				              on every error). Refuses to write when validation errors exist \
				              (isError, code `mdt::validation`, with `diagnostics`); an unknown \
				              block name is isError with code `mdt::block_not_found` and \
				              suggested provider names. Returns JSON with `ok` (false when a \
				              consumer failed to render), `summary`, `dry_run`, `block_names`, \
				              `updated_count`, `updated_files`, `render_errors` (consumers left \
				              unchanged), `diagnostics`, `warnings`, and `missing_provider_names`.",
				input_schema: schema_with_validation(&[
					(
						"dry_run",
						json!({
							"type": "boolean",
							"default": false,
							"description": "Report what would change without writing any file.",
						}),
					),
					(
						"block_names",
						json!({
							"type": ["array", "null"],
							"items": { "type": "string" },
							"description": "Only update consumers of these block names. Unknown names are an error result (code `mdt::block_not_found`) with suggested providers.",
						}),
					),
				]),
				annotations: Some(ToolAnnotations {
					read_only_hint: Some(false),
					destructive_hint: Some(true),
					idempotent_hint: Some(true),
				}),
			},
			Tool {
				name: "mdt_list",
				description: "List every provider and consumer block. Read-only. Providers carry \
				              location and `consumer_count`; their bodies are omitted unless \
				              `include_content` is true (use mdt_get_block for one block). \
				              Consumers carry `type` (`consumer` or `inline`), location, \
				              transformers, arguments, and `status` (`current`, `stale`, \
				              `render_error`, or `orphan`), computed exactly as `mdt check` does. \
				              Also returns `diagnostics`; `ok` is false when any is an error.",
				input_schema: schema_with_validation(&[(
					"include_content",
					json!({
						"type": "boolean",
						"default": false,
						"description": "Include each provider's trimmed body as `content`. Off by default to keep the response small; `mdt_get_block` returns one block's content.",
					}),
				)]),
				annotations: Some(read_only_annotations()),
			},
			Tool {
				name: "mdt_find_reuse",
				description: "Find existing providers to reuse before creating a new one. \
				              Read-only. With `block_name`, ranks providers by name: exact, then \
				              equal up to case and `-`/`_` separators, then prefix, substring, \
				              and close spellings; unrelated providers are left out. With \
				              `content_query`, also matches providers whose body contains the \
				              text. Without either, lists providers by consumer count. Each \
				              candidate carries `match`, `consumer_count`, and the markdown and \
				              code files that already consume it.",
				input_schema: json!({
					"type": "object",
					"properties": {
						"path": path_schema(false),
						"block_name": {
							"type": ["string", "null"],
							"description": "Proposed block name. Matches exact names first, then names equal up to case and `-`/`_` separators, then prefixes, substrings, and close spellings.",
						},
						"content_query": {
							"type": ["string", "null"],
							"description": "Text to look for in provider bodies, ignoring case.",
						},
						"limit": {
							"type": "integer",
							"minimum": 1,
							"maximum": 20,
							"default": 5,
							"description": "Maximum number of candidates to return. Values outside 1–20 are clamped.",
						},
					},
				}),
				annotations: Some(read_only_annotations()),
			},
			Tool {
				name: "mdt_get_block",
				description: "Get one block by name. Read-only. Returns `provider` (raw content, \
				              content rendered with project data, parameters, and consumer count; \
				              null when no provider has the name) and `consumers`: every consumer \
				              and inline block with the name, with its `current_content` and \
				              `status` exactly as `mdt check` computes it. `ok` is false when the \
				              provider or a consumer fails to render, or when the consumers have \
				              no provider.",
				input_schema: block_param_schema(),
				annotations: Some(read_only_annotations()),
			},
			Tool {
				name: "mdt_preview",
				description: "Preview what `mdt update` would write for a provider. Read-only. \
				              Returns the provider template and its rendering with project data, \
				              and for each consumer its `current_content` next to \
				              `rendered_content` (after data, arguments, transformers, and \
				              padding; before `[[formatters]]`) and its `status`. `ok` is false \
				              when rendering fails.",
				input_schema: block_param_schema(),
				annotations: Some(read_only_annotations()),
			},
			Tool {
				name: "mdt_init",
				description: "Initialize mdt exactly like `mdt init`, adding only what is \
				              missing: an annotated `mdt.toml`, a sample `greeting` provider in \
				              `.templates/template.t.md` (unless providers exist), a synced \
				              `readme.md` when the project has no README, and `.mdt/` in \
				              `.gitignore` for git repositories. Never overwrites files. Returns \
				              the `config`, `sample`, and `gitignore` outcomes, `written_files` \
				              (relative to the initialized root), and `next_steps`.",
				input_schema: json!({
					"type": "object",
					"properties": {
						"path": path_schema(true),
					},
				}),
				annotations: Some(ToolAnnotations {
					read_only_hint: Some(false),
					destructive_hint: Some(false),
					idempotent_hint: Some(true),
				}),
			},
		]
	}
}

fn read_only_annotations() -> ToolAnnotations {
	ToolAnnotations {
		read_only_hint: Some(true),
		destructive_hint: None,
		idempotent_hint: None,
	}
}

fn path_schema(creatable: bool) -> Value {
	let desc = if creatable {
		"Directory to initialize: absolute, or relative to the server root. Must resolve inside \
		 the server root; created when missing. Defaults to the server root."
	} else {
		"Project root: absolute, or relative to the server root. Must resolve to an existing \
		 directory inside the server root. Defaults to the server root."
	};
	json!({
		"type": ["string", "null"],
		"description": desc,
	})
}

fn block_param_schema() -> Value {
	json!({
		"type": "object",
		"required": ["block_name"],
		"properties": {
			"path": path_schema(false),
			"block_name": {
				"type": "string",
				"description": "The block name, without tag sigils (`greeting`, not `@greeting`).",
			},
		},
	})
}

fn schema_with_validation(extra: &[(&str, Value)]) -> Value {
	let mut props = serde_json::Map::new();
	props.insert("path".to_string(), path_schema(false));
	for (k, v) in extra {
		props.insert((*k).to_string(), v.clone());
	}
	props.insert(
		"ignore_unclosed_blocks".to_string(),
		json!({
			"type": "boolean",
			"default": false,
			"description": "Do not report unclosed blocks (`--ignore-unclosed-blocks`).",
		}),
	);
	props.insert(
		"ignore_unused_blocks".to_string(),
		json!({
			"type": "boolean",
			"default": false,
			"description": "Do not report providers that have no consumers (`--ignore-unused-blocks`).",
		}),
	);
	props.insert(
		"ignore_invalid_names".to_string(),
		json!({
			"type": "boolean",
			"default": false,
			"description": "Do not report comments that look like tags but do not parse (`--ignore-invalid-names`).",
		}),
	);
	props.insert(
		"ignore_invalid_transformers".to_string(),
		json!({
			"type": "boolean",
			"default": false,
			"description": "Do not report unknown transformers or wrong transformer argument counts (`--ignore-invalid-transformers`).",
		}),
	);
	json!({
		"type": "object",
		"properties": Value::Object(props),
	})
}

/// Serve newline-delimited JSON-RPC 2.0 MCP messages on `reader`/`writer`
/// until EOF.
pub(crate) fn serve_io<R, W>(server: &MdtMcpServer, mut reader: R, mut writer: W)
where
	R: BufRead,
	W: Write,
{
	let mut line = String::new();

	loop {
		line.clear();
		let read = match reader.read_line(&mut line) {
			Ok(0) => break,
			Ok(n) => n,
			Err(error) => {
				tracing::error!("failed reading MCP input: {error}");
				break;
			}
		};
		if read == 0 {
			break;
		}
		let trimmed = line.trim();
		if trimmed.is_empty() {
			continue;
		}

		let message: Value = match serde_json::from_str(trimmed) {
			Ok(val) => val,
			Err(error) => {
				write_json_line(
					&mut writer,
					&json_rpc_error(Value::Null, -32700, format!("parse error: {error}")),
				);
				continue;
			}
		};

		if let Some(response) = handle_message(server, &message) {
			write_json_line(&mut writer, &response);
		}
	}
}

fn write_json_line<W: Write>(out: &mut W, value: &Value) {
	if serde_json::to_writer(&mut *out, value).is_ok() {
		let _ = out.write_all(b"\n");
		let _ = out.flush();
	}
}

fn handle_message(server: &MdtMcpServer, message: &Value) -> Option<Value> {
	let id = message.get("id").cloned();
	let Some(method) = message.get("method").and_then(Value::as_str) else {
		// Response or malformed message without method.
		return id.map(|req_id| json_rpc_error(req_id, -32600, "invalid request: missing method"));
	};

	// Notifications have no `id` and expect no reply.
	let req_id = id?;
	let params = message.get("params");

	match method {
		"initialize" => {
			let mut info = server.get_info();
			if let Some(client_ver) = params
				.and_then(|p| p.get("protocolVersion"))
				.and_then(Value::as_str)
			{
				info.protocol_version = client_ver.to_string();
			}
			Some(json_rpc_ok(
				req_id,
				serde_json::to_value(info)
					.unwrap_or_else(|e| panic!("ServerInfo always serializes: {e}")),
			))
		}
		"ping" => Some(json_rpc_ok(req_id, json!({}))),
		"tools/list" => {
			Some(json_rpc_ok(
				req_id,
				json!({ "tools": server.tool_router.list_all() }),
			))
		}
		"tools/call" => Some(dispatch_tool_call(server, req_id, params)),
		other => {
			Some(json_rpc_error(
				req_id,
				-32601,
				format!("method not found: `{other}`"),
			))
		}
	}
}

fn dispatch_tool_call(server: &MdtMcpServer, req_id: Value, params: Option<&Value>) -> Value {
	let Some(params_obj) = params.and_then(Value::as_object) else {
		return json_rpc_error(req_id, -32602, "missing params for tools/call");
	};
	let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
		return json_rpc_error(req_id, -32602, "missing tool name in tools/call");
	};
	let args = params_obj
		.get("arguments")
		.filter(|v| !v.is_null())
		.cloned()
		.unwrap_or_else(|| Value::Object(serde_json::Map::new()));

	let result = match name {
		"mdt_check" => parse_args::<CheckParam>(args).map(|p| server.check(Parameters(p))),
		"mdt_doctor" => parse_args::<DoctorParam>(args).map(|p| server.doctor(Parameters(p))),
		"mdt_info" => parse_args::<InfoParam>(args).map(|p| server.info(Parameters(p))),
		"mdt_update" => parse_args::<UpdateParam>(args).map(|p| server.update(Parameters(p))),
		"mdt_list" => parse_args::<ListParam>(args).map(|p| server.list(Parameters(p))),
		"mdt_find_reuse" => {
			parse_args::<ReuseParam>(args).map(|p| server.find_reuse(Parameters(p)))
		}
		"mdt_get_block" => parse_args::<BlockParam>(args).map(|p| server.get_block(Parameters(p))),
		"mdt_preview" => parse_args::<BlockParam>(args).map(|p| server.preview(Parameters(p))),
		"mdt_init" => parse_args::<InitParam>(args).map(|p| server.init(Parameters(p))),
		other => {
			return json_rpc_error(req_id, -32602, format!("unknown tool: `{other}`"));
		}
	};

	match result {
		Ok(call_result) => {
			json_rpc_ok(
				req_id,
				serde_json::to_value(call_result)
					.unwrap_or_else(|e| panic!("CallToolResult always serializes: {e}")),
			)
		}
		Err(err_msg) => json_rpc_error(req_id, -32602, err_msg),
	}
}

fn parse_args<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T, String> {
	serde_json::from_value(args).map_err(|e| format!("invalid tool arguments: {e}"))
}

fn json_rpc_ok(id: Value, result: Value) -> Value {
	let mut obj = serde_json::Map::with_capacity(3);
	obj.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
	obj.insert("id".to_string(), id);
	obj.insert("result".to_string(), result);
	Value::Object(obj)
}

fn json_rpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
	let mut err = serde_json::Map::with_capacity(2);
	err.insert("code".to_string(), Value::from(code));
	err.insert("message".to_string(), Value::String(message.into()));

	let mut obj = serde_json::Map::with_capacity(3);
	obj.insert("jsonrpc".to_string(), Value::String("2.0".to_string()));
	obj.insert("id".to_string(), id);
	obj.insert("error".to_string(), Value::Object(err));
	Value::Object(obj)
}
