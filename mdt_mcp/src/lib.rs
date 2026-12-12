//! <!-- {=mdtMcpOverview|trim|linePrefix:"//! ":true} -->
//! `mdt_mcp` is a [Model Context Protocol](https://modelcontextprotocol.io/) (MCP) server for [mdt](https://github.com/ifiokjr/mdt). It gives AI assistants structured, JSON-first access to a project's providers and consumers.
//!
//! ### Tools
//!
//! - **`mdt_list`**: providers and consumers with locations, transformers, arguments, and status (`current`, `stale`, `render_error`, or `orphan`). Pass `include_content: true` to include block content.
//! - **`mdt_check`**: stale consumers, stale files, orphans with suggestions, render errors, and diagnostics.
//! - **`mdt_update`**: sync every consumer; `dry_run: true` previews. It refuses to write while validation errors exist.
//! - **`mdt_doctor`**: the same health checks as `mdt doctor` — config, data sources, template layout, duplicate providers, orphan consumers, unused providers, parser diagnostics, consumer sync, and cache — each with a `status` (`pass`, `warn`, `fail`, or `skip`), `message`, and fix `hint`.
//! - **`mdt_info`**: the same project inspection as `mdt info` — block counts, data namespaces, template directories and files, diagnostic totals, and cache state.
//! - **`mdt_find_reuse`**: rank existing providers by name (`block_name`) or content (`content_query`) before you create a new one.
//! - **`mdt_preview`**: a provider and each consumer's rendered and current content.
//! - **`mdt_get_block`**: a provider (or `null`) and its consumers, by name.
//! - **`mdt_init`**: set up a project the same way `mdt init` does.
//!
//! Every tool accepts an optional project `path`. `mdt_list`, `mdt_check`, `mdt_update`, and `mdt_doctor` also accept `ignore_unclosed_blocks`, `ignore_unused_blocks`, `ignore_invalid_names`, and `ignore_invalid_transformers`.
//!
//! ### Responses
//!
//! Every response is a JSON object with `ok`, `action`, and `summary`. A failure is a normal tool result with `ok: false` and `error: { code, message, help }`, for example `mdt::config_parse` or `mdt::path_outside_root`, rather than a protocol error.
//!
//! ### Agent Workflow
//!
//! - Call `mdt_find_reuse` (or `mdt_list`) before creating a provider, and reuse one that fits.
//! - Use `mdt_preview` to see what each consumer will contain before syncing.
//! - Keep provider names unique across the project.
//! - After editing providers, run `mdt_update`, then `mdt_check`.
//! - Run `mdt skill` for the full agent guide.
//!
//! ### Usage
//!
//! Start the MCP server through the CLI. Its project root is the directory given with `--path`; without it, the server walks up from its working directory to the nearest directory with an mdt config file, like the CLI. Tool `path` arguments must resolve inside that root.
//!
//! ```sh
//! mdt mcp
//! ```
//!
//! Add it to your MCP client configuration:
//!
//! ```json
//! {
//! 	"mcpServers": {
//! 		"mdt": {
//! 			"command": "mdt",
//! 			"args": ["mcp"]
//! 		}
//! 	}
//! }
//! ```
//!
//! `mdt assist <generic|claude|cursor|copilot|pi>` prints the exact setup for each client.
//! <!-- {/mdtMcpOverview} -->

use std::path::PathBuf;

use mdt_core::project::ValidationOptions;
use mdt_core::project::resolve_root;
use serde_json::Map;
use serde_json::Value;

use crate::confine::RootRequirement;
use crate::confine::confine_root;
pub use crate::protocol::CallToolResult;
pub use crate::protocol::tools_list_json;
use crate::response::JsonObj;
use crate::response::ToolError;

mod confine;
mod protocol;
mod response;
mod reuse;
mod tools;

/// Trimmed `value`, or `None` when it is missing or blank.
fn non_blank(value: Option<&str>) -> Option<&str> {
	value.map(str::trim).filter(|value| !value.is_empty())
}

const SERVER_INSTRUCTIONS: &str =
	"mdt (manage markdown templates) keeps documentation in sync. Providers (`{@name}` in \
	 `*.t.md`) define content once; consumers (`{=name}` in markdown and code comments) receive \
	 it. Every tool returns JSON (as text and structuredContent) with `ok`, `action`, and \
	 `summary`; `isError` results add `error.code` and `error.message`. Workflow: call \
	 mdt_find_reuse (or mdt_list) before creating a provider, inspect with mdt_get_block and \
	 mdt_preview, then run mdt_update and mdt_check. Tool paths must stay inside the server root. \
	 Run `mdt skill` (and `mdt skill --reference`) for the full syntax, transformer, and config \
	 guide.";

/// The MCP server for mdt.
#[derive(Debug, Clone)]
pub struct MdtMcpServer {
	/// Canonical directory that every tool path must resolve within.
	base_root: PathBuf,
}

impl MdtMcpServer {
	/// Build a server confined to the current directory.
	#[must_use]
	pub fn new() -> Self {
		Self::with_base_root(resolve_root(None))
	}

	/// Build a server whose tool paths must resolve within `base_root`.
	///
	/// Confinement matters because mdt executes config-declared shell
	/// commands (`[data]` scripts, formatters) and writes files relative to
	/// the project root: without it, a caller-supplied `path` could point the
	/// tools at any directory on disk and run whatever `mdt.toml` it finds
	/// there.
	pub fn with_base_root(base_root: impl Into<PathBuf>) -> Self {
		let base_root = base_root.into();
		// A root that does not exist cannot be canonicalized; keep its
		// absolute form so every tool reports it as missing.
		let base_root = base_root
			.canonicalize()
			.unwrap_or_else(|_| resolve_root(Some(&base_root)));
		Self { base_root }
	}

	/// Return MCP server capabilities, identity, and usage instructions as a
	/// JSON object matching the `initialize` response `result`.
	#[must_use]
	pub fn server_info(&self, protocol_version: Option<&str>) -> Value {
		JsonObj::with_capacity(4)
			.str(
				"protocolVersion",
				protocol_version.unwrap_or(protocol::DEFAULT_PROTOCOL_VERSION),
			)
			.set(
				"capabilities",
				JsonObj::with_capacity(1)
					.set("tools", JsonObj::new().build())
					.build(),
			)
			.set(
				"serverInfo",
				JsonObj::with_capacity(2)
					.str("name", "mdt")
					.str("version", env!("CARGO_PKG_VERSION"))
					.build(),
			)
			.str("instructions", SERVER_INSTRUCTIONS)
			.build()
	}

	/// Dispatch a tool call by name with JSON object arguments.
	///
	/// Returns `Err` with a message suitable for JSON-RPC `-32602` invalid
	/// params when the tool name is unknown or arguments fail validation.
	pub fn call_tool(
		&self,
		name: &str,
		args: &Map<String, Value>,
	) -> Result<CallToolResult, String> {
		protocol::dispatch_tool(self, name, args)
	}

	/// Confine `path` to the server root, then run `operation` with the
	/// resolved project root. A [`ToolError`] becomes an `isError` result for
	/// `action`.
	fn run_tool<F>(
		&self,
		action: &'static str,
		path: Option<&str>,
		requirement: RootRequirement,
		operation: F,
	) -> CallToolResult
	where
		F: FnOnce(PathBuf) -> Result<CallToolResult, ToolError>,
	{
		let root = match confine_root(&self.base_root, path, requirement) {
			Ok(root) => root,
			Err(error) => return error.into_result(action),
		};

		match operation(root) {
			Ok(result) => result,
			Err(error) => error.into_result(action),
		}
	}

	#[inline(never)]
	pub(crate) fn check(&self, path: Option<&str>, options: &ValidationOptions) -> CallToolResult {
		self.run_tool("check", path, RootRequirement::ExistingDirectory, |root| {
			tools::check(&root, options)
		})
	}

	#[inline(never)]
	pub(crate) fn doctor(&self, path: Option<&str>, options: &ValidationOptions) -> CallToolResult {
		self.run_tool("doctor", path, RootRequirement::ExistingDirectory, |root| {
			Ok(tools::doctor(&root, options))
		})
	}

	#[inline(never)]
	pub(crate) fn info(&self, path: Option<&str>) -> CallToolResult {
		self.run_tool("info", path, RootRequirement::ExistingDirectory, |root| {
			tools::info(&root, &ValidationOptions::default())
		})
	}

	#[inline(never)]
	pub(crate) fn update(
		&self,
		path: Option<&str>,
		options: &ValidationOptions,
		dry_run: bool,
		block_names: &[String],
	) -> CallToolResult {
		self.run_tool("update", path, RootRequirement::ExistingDirectory, |root| {
			tools::update(&root, options, dry_run, block_names)
		})
	}

	#[inline(never)]
	pub(crate) fn list(
		&self,
		path: Option<&str>,
		options: &ValidationOptions,
		include_content: bool,
	) -> CallToolResult {
		self.run_tool("list", path, RootRequirement::ExistingDirectory, |root| {
			tools::list(&root, options, include_content)
		})
	}

	#[inline(never)]
	pub(crate) fn find_reuse(
		&self,
		path: Option<&str>,
		block_name: Option<&str>,
		content_query: Option<&str>,
		limit: usize,
	) -> CallToolResult {
		let block_name = non_blank(block_name);
		let content_query = non_blank(content_query);
		let limit = limit.clamp(1, 20);
		self.run_tool(
			"find_reuse",
			path,
			RootRequirement::ExistingDirectory,
			|root| {
				tools::find_reuse(
					&root,
					&tools::ReuseQuery {
						block_name,
						content: content_query,
						limit,
					},
				)
			},
		)
	}

	#[inline(never)]
	pub(crate) fn get_block(&self, path: Option<&str>, block_name: &str) -> CallToolResult {
		self.run_tool(
			"get_block",
			path,
			RootRequirement::ExistingDirectory,
			|root| tools::get_block(&root, block_name),
		)
	}

	#[inline(never)]
	pub(crate) fn preview(&self, path: Option<&str>, block_name: &str) -> CallToolResult {
		self.run_tool(
			"preview",
			path,
			RootRequirement::ExistingDirectory,
			|root| tools::preview(&root, block_name),
		)
	}

	#[inline(never)]
	pub(crate) fn init(&self, path: Option<&str>) -> CallToolResult {
		let base_root = &self.base_root;
		self.run_tool("init", path, RootRequirement::Creatable, |root| {
			tools::init(base_root, &root)
		})
	}
}

impl Default for MdtMcpServer {
	fn default() -> Self {
		Self::new()
	}
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod __tests;

/// Start the MCP server on stdin/stdout, serving the current directory.
pub fn run_server() {
	run_server_in(resolve_root(None));
}

/// Start the MCP server on stdin/stdout, serving `root`: every tool `path`
/// must resolve inside it (`mdt mcp --path <dir>`).
pub fn run_server_in(root: PathBuf) {
	let stdin = std::io::stdin();
	let stdout = std::io::stdout();
	serve_in(root, stdin.lock(), stdout);
}

/// Serve the tools for `root` on `reader`/`writer` until the client disconnects.
pub(crate) fn serve_in<R, W>(root: PathBuf, reader: R, writer: W)
where
	R: std::io::BufRead,
	W: std::io::Write,
{
	init_tracing();

	let server = MdtMcpServer::with_base_root(root);
	protocol::serve_io(&server, reader, writer);
}

/// Log to stderr, filtered by `MDT_LOG` (default `info`).
///
/// The `mdt` CLI installs its own global subscriber when `MDT_LOG` is set.
/// That subscriber keeps receiving the server's events, so finding one
/// already installed is expected, not an error.
fn init_tracing() {
	if !mdt_core::logging::init_env_logging("MDT_LOG", Some("info")) {
		tracing::debug!("keeping the existing tracing subscriber");
	}
}
