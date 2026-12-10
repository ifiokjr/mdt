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
use serde::Deserialize;

use crate::confine::RootRequirement;
use crate::confine::confine_root;
pub use crate::protocol::CallToolResult;
pub use crate::protocol::ContentBlock;
pub use crate::protocol::Implementation;
pub use crate::protocol::Parameters;
pub use crate::protocol::ServerCapabilities;
pub use crate::protocol::ServerInfo;
pub use crate::protocol::TextContent;
pub use crate::protocol::Tool;
pub use crate::protocol::ToolAnnotations;
pub use crate::protocol::ToolRouter;
pub use crate::protocol::ToolsCapability;
use crate::response::ToolError;

mod confine;
mod protocol;
mod response;
mod reuse;
mod tools;

/// Validation switches mirroring the `mdt` CLI's `--ignore-*` flags.
/// Diagnostics they silence are left out of `diagnostics` entirely.
#[derive(Debug, Clone, Default, Deserialize)]
#[allow(clippy::struct_excessive_bools)]
pub struct ValidationParam {
	/// Do not report unclosed blocks (`--ignore-unclosed-blocks`).
	#[serde(default)]
	pub ignore_unclosed_blocks: bool,
	/// Do not report providers that have no consumers
	/// (`--ignore-unused-blocks`).
	#[serde(default)]
	pub ignore_unused_blocks: bool,
	/// Do not report comments that look like tags but do not parse
	/// (`--ignore-invalid-names`).
	#[serde(default)]
	pub ignore_invalid_names: bool,
	/// Do not report unknown transformers or wrong transformer argument
	/// counts (`--ignore-invalid-transformers`).
	#[serde(default)]
	pub ignore_invalid_transformers: bool,
}

impl From<ValidationParam> for ValidationOptions {
	fn from(param: ValidationParam) -> Self {
		Self {
			ignore_unclosed_blocks: param.ignore_unclosed_blocks,
			ignore_unused_blocks: param.ignore_unused_blocks,
			ignore_invalid_names: param.ignore_invalid_names,
			ignore_invalid_transformers: param.ignore_invalid_transformers,
		}
	}
}

/// Parameters for `mdt_check`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CheckParam {
	/// Project root: absolute, or relative to the server root. Must resolve
	/// to an existing directory inside the server root. Defaults to the
	/// server root.
	pub path: Option<String>,
	#[serde(flatten)]
	pub validation: ValidationParam,
}

/// Parameters for `mdt_update`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateParam {
	/// Project root: absolute, or relative to the server root. Must resolve
	/// to an existing directory inside the server root. Defaults to the
	/// server root.
	pub path: Option<String>,
	/// Report what would change without writing any file.
	#[serde(default)]
	pub dry_run: bool,
	/// Only update consumers of these block names. Unknown names are an
	/// error result (code `mdt::block_not_found`) with suggested providers.
	#[serde(default)]
	pub block_names: Option<Vec<String>>,
	#[serde(flatten)]
	pub validation: ValidationParam,
}

/// Parameters for `mdt_doctor`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DoctorParam {
	/// Project root: absolute, or relative to the server root. Must resolve
	/// to an existing directory inside the server root. Defaults to the
	/// server root.
	pub path: Option<String>,
	#[serde(flatten)]
	pub validation: ValidationParam,
}

/// Parameters for `mdt_info`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct InfoParam {
	/// Project root: absolute, or relative to the server root. Must resolve
	/// to an existing directory inside the server root. Defaults to the
	/// server root.
	pub path: Option<String>,
}

/// Parameters for `mdt_list`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListParam {
	/// Project root: absolute, or relative to the server root. Must resolve
	/// to an existing directory inside the server root. Defaults to the
	/// server root.
	pub path: Option<String>,
	/// Include each provider's trimmed body as `content`. Off by default to
	/// keep the response small; `mdt_get_block` returns one block's content.
	#[serde(default)]
	pub include_content: bool,
	#[serde(flatten)]
	pub validation: ValidationParam,
}

/// Parameters for tools that look up one block by name.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct BlockParam {
	/// Project root: absolute, or relative to the server root. Must resolve
	/// to an existing directory inside the server root. Defaults to the
	/// server root.
	pub path: Option<String>,
	/// The block name, without tag sigils (`greeting`, not `@greeting`).
	pub block_name: String,
}

/// Parameters for `mdt_init`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct InitParam {
	/// Directory to initialize: absolute, or relative to the server root.
	/// Must resolve inside the server root; created when missing. Defaults
	/// to the server root.
	pub path: Option<String>,
}

/// Parameters for `mdt_find_reuse`.
#[derive(Debug, Clone, Deserialize)]
pub struct ReuseParam {
	/// Project root: absolute, or relative to the server root. Must resolve
	/// to an existing directory inside the server root. Defaults to the
	/// server root.
	pub path: Option<String>,
	/// Proposed block name. Matches exact names first, then names equal up
	/// to case and `-`/`_` separators, then prefixes, substrings, and close
	/// spellings.
	pub block_name: Option<String>,
	/// Text to look for in provider bodies, ignoring case.
	pub content_query: Option<String>,
	/// Maximum number of candidates to return. Values outside 1–20 are
	/// clamped.
	#[serde(default = "default_reuse_limit")]
	pub limit: usize,
}

impl Default for ReuseParam {
	fn default() -> Self {
		Self {
			path: None,
			block_name: None,
			content_query: None,
			limit: default_reuse_limit(),
		}
	}
}

fn default_reuse_limit() -> usize {
	5
}

/// Trimmed `value`, or `None` when it is missing or blank.
fn non_blank(value: Option<String>) -> Option<String> {
	value
		.map(|value| value.trim().to_string())
		.filter(|value| !value.is_empty())
}

const SERVER_INSTRUCTIONS: &str =
	"mdt (manage markdown templates) keeps documentation in sync. Provider blocks (`{@name}` tags \
	 in `*.t.md` files) define content once; consumer blocks (`{=name}` tags in markdown and \
	 source-code comments) receive it. Every tool returns a JSON object, also sent as structured \
	 content, with `ok`, `action`, and `summary`; results marked isError add `error.code` and \
	 `error.message`. Workflow: before creating a provider, call mdt_find_reuse (or mdt_list) and \
	 reuse an existing block when one fits. Use mdt_get_block and mdt_preview to inspect a block \
	 and what each consumer will receive. After editing, run mdt_update, then mdt_check, which \
	 fails on stale consumers, render errors, orphan consumers, and validation errors, exactly \
	 like `mdt check`. Tool paths must stay inside the directory the server serves. For the full \
	 syntax, transformer, and configuration guide, run `mdt skill` (and `mdt skill --reference`) \
	 in a shell.";

/// The MCP server for mdt.
#[derive(Debug, Clone)]
pub struct MdtMcpServer {
	pub tool_router: ToolRouter,
	/// Canonical directory that every tool path must resolve within.
	base_root: PathBuf,
}

impl MdtMcpServer {
	/// Build a server confined to the current directory.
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
		Self {
			tool_router: ToolRouter,
			base_root,
		}
	}

	/// Return MCP server capabilities, identity, and usage instructions.
	#[must_use]
	pub fn get_info(&self) -> ServerInfo {
		ServerInfo {
			protocol_version: protocol::DEFAULT_PROTOCOL_VERSION.to_string(),
			capabilities: ServerCapabilities {
				tools: Some(ToolsCapability::default()),
			},
			server_info: Implementation {
				name: "mdt".to_string(),
				version: env!("CARGO_PKG_VERSION").to_string(),
			},
			instructions: Some(SERVER_INSTRUCTIONS.to_string()),
		}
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

	pub(crate) fn check(&self, Parameters(params): Parameters<CheckParam>) -> CallToolResult {
		let options = ValidationOptions::from(params.validation);
		self.run_tool(
			"check",
			params.path.as_deref(),
			RootRequirement::ExistingDirectory,
			move |root| tools::check(&root, &options),
		)
	}

	pub(crate) fn doctor(&self, Parameters(params): Parameters<DoctorParam>) -> CallToolResult {
		let options = ValidationOptions::from(params.validation);
		self.run_tool(
			"doctor",
			params.path.as_deref(),
			RootRequirement::ExistingDirectory,
			move |root| Ok(tools::doctor(&root, &options)),
		)
	}

	pub(crate) fn info(&self, Parameters(params): Parameters<InfoParam>) -> CallToolResult {
		self.run_tool(
			"info",
			params.path.as_deref(),
			RootRequirement::ExistingDirectory,
			move |root| tools::info(&root, &ValidationOptions::default()),
		)
	}

	pub(crate) fn update(&self, Parameters(params): Parameters<UpdateParam>) -> CallToolResult {
		let options = ValidationOptions::from(params.validation);
		let dry_run = params.dry_run;
		let block_names = params.block_names.unwrap_or_default();
		self.run_tool(
			"update",
			params.path.as_deref(),
			RootRequirement::ExistingDirectory,
			move |root| tools::update(&root, &options, dry_run, &block_names),
		)
	}

	pub(crate) fn list(&self, Parameters(params): Parameters<ListParam>) -> CallToolResult {
		let options = ValidationOptions::from(params.validation);
		let include_content = params.include_content;
		self.run_tool(
			"list",
			params.path.as_deref(),
			RootRequirement::ExistingDirectory,
			move |root| tools::list(&root, &options, include_content),
		)
	}

	pub(crate) fn find_reuse(&self, Parameters(params): Parameters<ReuseParam>) -> CallToolResult {
		let block_name = non_blank(params.block_name);
		let content_query = non_blank(params.content_query);
		let limit = params.limit.clamp(1, 20);
		self.run_tool(
			"find_reuse",
			params.path.as_deref(),
			RootRequirement::ExistingDirectory,
			move |root| {
				tools::find_reuse(
					&root,
					&tools::ReuseQuery {
						block_name: block_name.as_deref(),
						content: content_query.as_deref(),
						limit,
					},
				)
			},
		)
	}

	pub(crate) fn get_block(&self, Parameters(params): Parameters<BlockParam>) -> CallToolResult {
		let block_name = params.block_name;
		self.run_tool(
			"get_block",
			params.path.as_deref(),
			RootRequirement::ExistingDirectory,
			move |root| tools::get_block(&root, &block_name),
		)
	}

	pub(crate) fn preview(&self, Parameters(params): Parameters<BlockParam>) -> CallToolResult {
		let block_name = params.block_name;
		self.run_tool(
			"preview",
			params.path.as_deref(),
			RootRequirement::ExistingDirectory,
			move |root| tools::preview(&root, &block_name),
		)
	}

	pub(crate) fn init(&self, Parameters(params): Parameters<InitParam>) -> CallToolResult {
		let base_root = self.base_root.clone();
		self.run_tool(
			"init",
			params.path.as_deref(),
			RootRequirement::Creatable,
			move |root| tools::init(&base_root, &root),
		)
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
