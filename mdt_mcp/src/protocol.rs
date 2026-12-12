//! Lean native Model Context Protocol (MCP) JSON-RPC 2.0 stdio transport and
//! direct argument validation without `serde` derive bloat.

use std::io::BufRead;
use std::io::Write;

use mdt_core::project::ValidationOptions;
use serde_json::Map;
use serde_json::Value;

use crate::MdtMcpServer;

pub(crate) const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";
const DEFAULT_REUSE_LIMIT: usize = 5;

/// Result of invoking an MCP tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallToolResult {
	pub payload: Value,
	pub is_error: bool,
}

impl CallToolResult {
	#[must_use]
	pub fn success(payload: Value) -> Self {
		Self {
			payload,
			is_error: false,
		}
	}

	#[must_use]
	pub fn error(payload: Value) -> Self {
		Self {
			payload,
			is_error: true,
		}
	}

	/// Serialize `payload` as compact JSON text (matching `content[0].text` on
	/// the wire).
	#[must_use]
	pub fn to_json_text(&self) -> String {
		serde_json::to_string(&self.payload)
			.unwrap_or_else(|error| panic!("a serde_json::Value always serializes: {error}"))
	}
}

/// Compact static JSON payload for the `tools/list` JSON-RPC `result`.
pub(crate) const TOOLS_LIST_RESULT_JSON: &str = concat!(
	r#"{"tools":["#,
	// mdt_check
	r#"{"name":"mdt_check","#,
	r#""description":"Check all consumers against providers like `mdt check`. Read-only. Returns `ok`, `summary`, `stale`, `stale_files`, `render_errors`, `orphans` (with suggestions), `diagnostics`, `warnings`, and `missing_provider_names`.","#,
	r#""inputSchema":{"type":"object","properties":{"#,
	r#""path":{"type":["string","null"],"description":"Project root inside server root (default: server root)."},"#,
	r#""ignore_unclosed_blocks":{"type":"boolean","default":false,"description":"Ignore unclosed blocks."},"#,
	r#""ignore_unused_blocks":{"type":"boolean","default":false,"description":"Ignore unused providers."},"#,
	r#""ignore_invalid_names":{"type":"boolean","default":false,"description":"Ignore invalid tag comments."},"#,
	r#""ignore_invalid_transformers":{"type":"boolean","default":false,"description":"Ignore unknown transformers or wrong arg counts."}"#,
	r#"}},"annotations":{"readOnlyHint":true}},"#,
	// mdt_doctor
	r#"{"name":"mdt_doctor","#,
	r#""description":"Run `mdt doctor` health checks on config, data sources, templates, duplicates, orphans, unused providers, diagnostics, sync, and cache. Read-only. Returns `ok`, `summary`, `counts`, and `checks` (`id`, `title`, `status`, `message`, `hint`).","#,
	r#""inputSchema":{"type":"object","properties":{"#,
	r#""path":{"type":["string","null"],"description":"Project root inside server root (default: server root)."},"#,
	r#""ignore_unclosed_blocks":{"type":"boolean","default":false,"description":"Ignore unclosed blocks."},"#,
	r#""ignore_unused_blocks":{"type":"boolean","default":false,"description":"Ignore unused providers."},"#,
	r#""ignore_invalid_names":{"type":"boolean","default":false,"description":"Ignore invalid tag comments."},"#,
	r#""ignore_invalid_transformers":{"type":"boolean","default":false,"description":"Ignore unknown transformers or wrong arg counts."}"#,
	r#"}},"annotations":{"readOnlyHint":true}},"#,
	// mdt_info
	r#"{"name":"mdt_info","#,
	r#""description":"Inspect project layout and cache state like `mdt info`. Read-only. Returns `ok`, `summary`, `project`, `blocks`, `data`, `templates`, `diagnostics`, and `cache`.","#,
	r#""inputSchema":{"type":"object","properties":{"#,
	r#""path":{"type":["string","null"],"description":"Project root inside server root (default: server root)."}"#,
	r#"}},"annotations":{"readOnlyHint":true}},"#,
	// mdt_update
	r#"{"name":"mdt_update","#,
	r#""description":"Sync stale consumers from providers like `mdt update`. Use `dry_run: true` to preview or `block_names` to scope updates (unknown names return `mdt::block_not_found`). Refuses to write if validation errors exist (`mdt::validation`). Returns `ok`, `summary`, `dry_run`, `block_names`, `updated_count`, `updated_files`, `render_errors`, `diagnostics`, `warnings`, and `missing_provider_names`.","#,
	r#""inputSchema":{"type":"object","properties":{"#,
	r#""path":{"type":["string","null"],"description":"Project root inside server root (default: server root)."},"#,
	r#""dry_run":{"type":"boolean","default":false,"description":"Preview changes without writing files."},"#,
	r#""block_names":{"type":["array","null"],"items":{"type":"string"},"description":"Sync only these block names (supports wildcards)."},"#,
	r#""ignore_unclosed_blocks":{"type":"boolean","default":false,"description":"Ignore unclosed blocks."},"#,
	r#""ignore_unused_blocks":{"type":"boolean","default":false,"description":"Ignore unused providers."},"#,
	r#""ignore_invalid_names":{"type":"boolean","default":false,"description":"Ignore invalid tag comments."},"#,
	r#""ignore_invalid_transformers":{"type":"boolean","default":false,"description":"Ignore unknown transformers or wrong arg counts."}"#,
	r#"}},"annotations":{"readOnlyHint":false,"destructiveHint":true,"idempotentHint":true}},"#,
	// mdt_list
	r#"{"name":"mdt_list","#,
	r#""description":"List all providers and consumers with locations, transformers, arguments, and `status` (`current`, `stale`, `render_error`, `orphan`). Read-only. Omits provider bodies unless `include_content: true`. Returns `ok`, `summary`, `providers`, `consumers`, and `diagnostics`.","#,
	r#""inputSchema":{"type":"object","properties":{"#,
	r#""path":{"type":["string","null"],"description":"Project root inside server root (default: server root)."},"#,
	r#""include_content":{"type":"boolean","default":false,"description":"Include trimmed provider bodies (use `mdt_get_block` for one block)."},"#,
	r#""ignore_unclosed_blocks":{"type":"boolean","default":false,"description":"Ignore unclosed blocks."},"#,
	r#""ignore_unused_blocks":{"type":"boolean","default":false,"description":"Ignore unused providers."},"#,
	r#""ignore_invalid_names":{"type":"boolean","default":false,"description":"Ignore invalid tag comments."},"#,
	r#""ignore_invalid_transformers":{"type":"boolean","default":false,"description":"Ignore unknown transformers or wrong arg counts."}"#,
	r#"}},"annotations":{"readOnlyHint":true}},"#,
	// mdt_find_reuse
	r#"{"name":"mdt_find_reuse","#,
	r#""description":"Find existing providers to reuse before creating a new one. Read-only. Ranks by `block_name` (exact, normalized, prefix, substring, similar), `content_query`, or consumer count. Returns `candidates` with `match`, `consumer_count`, `markdown_files`, and `code_files`.","#,
	r#""inputSchema":{"type":"object","properties":{"#,
	r#""path":{"type":["string","null"],"description":"Project root inside server root (default: server root)."},"#,
	r#""block_name":{"type":["string","null"],"description":"Proposed block name to rank against existing providers."},"#,
	r#""content_query":{"type":["string","null"],"description":"Case-insensitive text to search in provider bodies."},"#,
	r#""limit":{"type":"integer","minimum":1,"maximum":20,"default":5,"description":"Max candidates (clamped to 1-20)."}"#,
	r#"}},"annotations":{"readOnlyHint":true}},"#,
	// mdt_get_block
	r#"{"name":"mdt_get_block","#,
	r#""description":"Get one block by name. Read-only. Returns `provider` (raw and data-rendered content, parameters, consumer count; or null) and matching `consumers` with `current_content` and `status`. `ok` is false on render errors or orphan consumers.","#,
	r#""inputSchema":{"type":"object","required":["block_name"],"properties":{"#,
	r#""path":{"type":["string","null"],"description":"Project root inside server root (default: server root)."},"#,
	r#""block_name":{"type":"string","description":"Block name without sigils (e.g. `greeting`)."}"#,
	r#"}},"annotations":{"readOnlyHint":true}},"#,
	// mdt_preview
	r#"{"name":"mdt_preview","#,
	r#""description":"Preview what `mdt update` would write for a provider. Read-only. Returns `provider` and each consumer's `current_content`, `rendered_content` (before `[[formatters]]`), and `status`. `ok` is false on render errors.","#,
	r#""inputSchema":{"type":"object","required":["block_name"],"properties":{"#,
	r#""path":{"type":["string","null"],"description":"Project root inside server root (default: server root)."},"#,
	r#""block_name":{"type":"string","description":"Block name without sigils (e.g. `greeting`)."}"#,
	r#"}},"annotations":{"readOnlyHint":true}},"#,
	// mdt_init
	r#"{"name":"mdt_init","#,
	r#""description":"Initialize mdt like `mdt init`, adding missing `mdt.toml`, sample `.templates/template.t.md`, synced `readme.md` (if no README), and `.mdt/` in `.gitignore`. Never overwrites files. Returns `config`, `sample`, `gitignore`, `written_files`, and `next_steps`.","#,
	r#""inputSchema":{"type":"object","properties":{"#,
	r#""path":{"type":["string","null"],"description":"Directory inside server root to initialize; created if missing (default: server root)."}"#,
	r#"}},"annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true}}"#,
	r#"]}"#,
);

/// Return the compact JSON payload served for `tools/list`.
#[must_use]
pub const fn tools_list_json() -> &'static str {
	TOOLS_LIST_RESULT_JSON
}

/// Serve newline-delimited JSON-RPC 2.0 MCP messages on `reader`/`writer`
/// until EOF.
pub(crate) fn serve_io<R, W>(server: &MdtMcpServer, mut reader: R, mut writer: W)
where
	R: BufRead,
	W: Write,
{
	serve_dyn(server, &mut reader, &mut writer);
}

fn serve_dyn(server: &MdtMcpServer, reader: &mut dyn BufRead, writer: &mut dyn Write) {
	let mut line = String::new();
	let mut out_buf = Vec::with_capacity(4096);

	loop {
		line.clear();
		match reader.read_line(&mut line) {
			Ok(0) => break,
			Ok(_) => {}
			Err(error) => {
				mdt_core::mdt_error!("failed reading MCP input: {error}");
				break;
			}
		}

		let trimmed = line.trim();
		if trimmed.is_empty() {
			continue;
		}

		let message: Value = match serde_json::from_str(trimmed) {
			Ok(val) => val,
			Err(error) => {
				write_rpc_error(
					&mut out_buf,
					&Value::Null,
					-32700,
					&format!("parse error: {error}"),
				);
				flush_buf(writer, &mut out_buf);
				continue;
			}
		};

		let id = message.get("id");
		let Some(method) = message.get("method").and_then(Value::as_str) else {
			// Response or malformed message without method.
			if let Some(req_id) = id {
				write_rpc_error(
					&mut out_buf,
					req_id,
					-32600,
					"invalid request: missing method",
				);
				flush_buf(writer, &mut out_buf);
			}
			continue;
		};

		// Notifications have no `id` and expect no reply.
		let Some(req_id) = id else {
			continue;
		};
		let params = message.get("params");

		match method {
			"initialize" => {
				let client_ver = params
					.and_then(|p| p.get("protocolVersion"))
					.and_then(Value::as_str);
				let info = server.server_info(client_ver);
				write_rpc_ok(&mut out_buf, req_id, &info);
			}
			"ping" => write_rpc_raw_ok(&mut out_buf, req_id, "{}"),
			"tools/list" => write_rpc_raw_ok(&mut out_buf, req_id, TOOLS_LIST_RESULT_JSON),
			"tools/call" => {
				match dispatch_tool_call(server, params) {
					Ok(call_result) => write_rpc_tool_result(&mut out_buf, req_id, &call_result),
					Err(err_msg) => write_rpc_error(&mut out_buf, req_id, -32602, &err_msg),
				}
			}
			other => {
				write_rpc_error(
					&mut out_buf,
					req_id,
					-32601,
					&format!("method not found: `{other}`"),
				);
			}
		}

		flush_buf(writer, &mut out_buf);
	}
}

fn dispatch_tool_call(
	server: &MdtMcpServer,
	params: Option<&Value>,
) -> Result<CallToolResult, String> {
	let Some(params_obj) = params.and_then(Value::as_object) else {
		return Err("missing params for tools/call".to_string());
	};
	let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
		return Err("missing tool name in tools/call".to_string());
	};

	let empty = Map::new();
	let args = match params_obj.get("arguments") {
		None | Some(Value::Null) => &empty,
		Some(Value::Object(map)) => map,
		Some(_) => return Err("invalid tool arguments: expected an object".to_string()),
	};

	dispatch_tool(server, name, args)
}

#[inline(never)]
pub(crate) fn dispatch_tool(
	server: &MdtMcpServer,
	name: &str,
	args: &Map<String, Value>,
) -> Result<CallToolResult, String> {
	match name {
		"mdt_check" => Ok(server.check(opt_str(args, "path")?, &validation_options(args)?)),
		"mdt_doctor" => Ok(server.doctor(opt_str(args, "path")?, &validation_options(args)?)),
		"mdt_info" => Ok(server.info(opt_str(args, "path")?)),
		"mdt_update" => {
			let path = opt_str(args, "path")?;
			let options = validation_options(args)?;
			let dry_run = opt_bool(args, "dry_run")?;
			let block_names = opt_string_vec(args, "block_names")?;
			Ok(server.update(path, &options, dry_run, &block_names))
		}
		"mdt_list" => {
			let path = opt_str(args, "path")?;
			let options = validation_options(args)?;
			let include_content = opt_bool(args, "include_content")?;
			Ok(server.list(path, &options, include_content))
		}
		"mdt_find_reuse" => {
			let path = opt_str(args, "path")?;
			let block_name = opt_str(args, "block_name")?;
			let content_query = opt_str(args, "content_query")?;
			let limit = opt_usize(args, "limit", DEFAULT_REUSE_LIMIT)?;
			Ok(server.find_reuse(path, block_name, content_query, limit))
		}
		"mdt_get_block" => {
			let path = opt_str(args, "path")?;
			let block_name = req_str(args, "block_name")?;
			Ok(server.get_block(path, block_name))
		}
		"mdt_preview" => {
			let path = opt_str(args, "path")?;
			let block_name = req_str(args, "block_name")?;
			Ok(server.preview(path, block_name))
		}
		"mdt_init" => Ok(server.init(opt_str(args, "path")?)),
		other => Err(format!("unknown tool: `{other}`")),
	}
}

fn opt_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<Option<&'a str>, String> {
	match args.get(key) {
		None | Some(Value::Null) => Ok(None),
		Some(Value::String(s)) => Ok(Some(s.as_str())),
		Some(_) => Err(format!("invalid `{key}`: expected string")),
	}
}

fn req_str<'a>(args: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
	match args.get(key) {
		Some(Value::String(s)) => Ok(s.as_str()),
		None | Some(Value::Null) => Err(format!("missing required parameter `{key}`")),
		Some(_) => Err(format!("invalid `{key}`: expected string")),
	}
}

fn opt_bool(args: &Map<String, Value>, key: &str) -> Result<bool, String> {
	match args.get(key) {
		None => Ok(false),
		Some(Value::Bool(b)) => Ok(*b),
		Some(_) => Err(format!("invalid `{key}`: expected boolean")),
	}
}

fn opt_usize(args: &Map<String, Value>, key: &str, default: usize) -> Result<usize, String> {
	match args.get(key) {
		None => Ok(default),
		Some(Value::Number(n)) => {
			n.as_u64()
				.and_then(|v| usize::try_from(v).ok())
				.ok_or_else(|| format!("invalid `{key}`: expected non-negative integer"))
		}
		Some(_) => Err(format!("invalid `{key}`: expected non-negative integer")),
	}
}

fn opt_string_vec(args: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
	match args.get(key) {
		None | Some(Value::Null) => Ok(Vec::new()),
		Some(Value::Array(items)) => {
			let mut out = Vec::with_capacity(items.len());
			for item in items {
				let Some(s) = item.as_str() else {
					return Err(format!("invalid `{key}`: expected array of strings"));
				};
				out.push(s.to_string());
			}
			Ok(out)
		}
		Some(_) => Err(format!("invalid `{key}`: expected array of strings")),
	}
}

fn validation_options(args: &Map<String, Value>) -> Result<ValidationOptions, String> {
	Ok(ValidationOptions {
		ignore_unclosed_blocks: opt_bool(args, "ignore_unclosed_blocks")?,
		ignore_unused_blocks: opt_bool(args, "ignore_unused_blocks")?,
		ignore_invalid_names: opt_bool(args, "ignore_invalid_names")?,
		ignore_invalid_transformers: opt_bool(args, "ignore_invalid_transformers")?,
	})
}

fn flush_buf(out: &mut dyn Write, buf: &mut Vec<u8>) {
	let _ = out.write_all(buf);
	let _ = out.flush();
	buf.clear();
}

fn write_rpc_raw_ok(buf: &mut Vec<u8>, id: &Value, raw_result_json: &str) {
	buf.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":");
	let _ = serde_json::to_writer(&mut *buf, id);
	buf.extend_from_slice(b",\"result\":");
	buf.extend_from_slice(raw_result_json.as_bytes());
	buf.extend_from_slice(b"}\n");
}

fn write_rpc_ok(buf: &mut Vec<u8>, id: &Value, result: &Value) {
	buf.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":");
	let _ = serde_json::to_writer(&mut *buf, id);
	buf.extend_from_slice(b",\"result\":");
	let _ = serde_json::to_writer(&mut *buf, result);
	buf.extend_from_slice(b"}\n");
}

fn write_rpc_tool_result(buf: &mut Vec<u8>, id: &Value, result: &CallToolResult) {
	let payload_json = result.to_json_text();
	buf.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":");
	let _ = serde_json::to_writer(&mut *buf, id);
	buf.extend_from_slice(b",\"result\":{\"content\":[{\"type\":\"text\",\"text\":");
	let _ = serde_json::to_writer(&mut *buf, payload_json.as_str());
	buf.extend_from_slice(b"}],\"structuredContent\":");
	buf.extend_from_slice(payload_json.as_bytes());
	buf.extend_from_slice(if result.is_error {
		b",\"isError\":true}}\n"
	} else {
		b",\"isError\":false}}\n"
	});
}

fn write_rpc_error(buf: &mut Vec<u8>, id: &Value, code: i32, message: &str) {
	buf.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":");
	let _ = serde_json::to_writer(&mut *buf, id);
	buf.extend_from_slice(b",\"error\":{\"code\":");
	let _ = write!(buf, "{code}");
	buf.extend_from_slice(b",\"message\":");
	let _ = serde_json::to_writer(&mut *buf, message);
	buf.extend_from_slice(b"}}\n");
}
