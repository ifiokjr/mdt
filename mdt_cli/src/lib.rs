//! Command-line argument parser and shell completion generator for `mdt`.
//!
//! Implemented with zero external dependencies using a single declarative
//! command/option metadata table that drives parsing, `--help` rendering, and
//! completion scripts for bash, elvish, fish, `PowerShell`, and zsh.

use std::ffi::OsStr;
use std::ffi::OsString;
use std::fmt;
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;

const VERSION_TEXT: &str = concat!("mdt ", env!("CARGO_PKG_VERSION"), "\n");

const MISSING_SUBCOMMAND_ERR: &str = concat!(
	"error: 'mdt' requires a subcommand but one was not provided\n",
	"  [subcommands: init, check, update, fetch, list, info, doctor, assist, skill, completions, \
	 hook, lsp, mcp, help]\n",
	"\n",
	"Usage: mdt [OPTIONS] <COMMAND>\n",
	"\n",
	"For more information, try '--help'.\n",
);

/// Parsed top-level CLI options and subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct MdtCli {
	pub command: Commands,

	/// Path to the project root directory.
	pub path: Option<PathBuf>,

	/// Enable verbose output.
	pub verbose: bool,

	/// Disable colored output.
	pub no_color: bool,

	/// Ignore unclosed block errors during validation.
	pub ignore_unclosed_blocks: bool,

	/// Silence warnings about provider blocks that have no consumers.
	pub ignore_unused_blocks: bool,

	/// Ignore markdown comments that look like mdt tags but cannot be parsed.
	pub ignore_invalid_names: bool,

	/// Ignore unknown transformer names and invalid transformer argument errors.
	pub ignore_invalid_transformers: bool,

	/// Do not access the network when resolving remote `[templates.namespaces]`.
	pub offline: bool,
}

/// Top-level `mdt` subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Commands {
	/// Initialize `mdt` in a project, adding only what is missing.
	Init,
	/// Check that all consumer blocks are up to date.
	Check {
		diff: bool,
		format: OutputFormat,
		watch: bool,
	},
	/// Update all consumer blocks with the latest provider content.
	Update {
		dry_run: bool,
		watch: bool,
		block: Vec<String>,
		file: Vec<PathBuf>,
		refresh: bool,
		format: OutputMode,
	},
	/// Fetch and cache remote `[templates.namespaces]` sources and update `mdt.lock`.
	Fetch { frozen: bool, format: OutputMode },
	/// List all provider and consumer blocks in the project.
	List {
		namespace: Option<String>,
		format: OutputMode,
	},
	/// Print a diagnostic summary of the current project.
	Info { format: OutputMode },
	/// Run project health checks with actionable remediation hints.
	Doctor { format: OutputMode },
	/// Print an official assistant setup profile.
	Assist {
		assistant: Assistant,
		format: OutputMode,
	},
	/// Print or install the embedded `mdt` agent skill.
	Skill {
		reference: bool,
		install: Option<PathBuf>,
	},
	/// Generate shell completion scripts.
	Completions { shell: Shell },
	/// Install or manage the `mdt` git pre-commit hook.
	Hook { command: HookCommand },
	/// Start the `mdt` language server (LSP).
	Lsp,
	/// Start the `mdt` MCP server.
	Mcp,
}

/// Output format for `mdt check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
	/// Human-readable text output.
	Text,
	/// JSON output for programmatic consumption.
	Json,
	/// GitHub Actions inline annotation format.
	Github,
}

/// Shared `text` / `json` output mode used by `update`, `fetch`, `list`,
/// `info`, `doctor`, and `assist`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
	/// Human-readable text output.
	Text,
	/// JSON output for programmatic consumption.
	Json,
}

pub type UpdateOutputFormat = OutputMode;
pub type FetchOutputFormat = OutputMode;
pub type ListOutputFormat = OutputMode;
pub type InfoOutputFormat = OutputMode;
pub type DoctorOutputFormat = OutputMode;
pub type AssistOutputFormat = OutputMode;

/// Subcommands under `mdt hook`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookCommand {
	/// Write the `mdt check` pre-commit hook into `.git/hooks/pre-commit`.
	Install { force: bool },
}

/// Supported AI assistant setup profiles for `mdt assist`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Assistant {
	/// Generic MCP client configuration.
	Generic,
	/// Anthropic Claude / Claude Code setup.
	Claude,
	/// Cursor editor MCP setup.
	Cursor,
	/// GitHub Copilot / VS Code MCP setup.
	Copilot,
	/// Pi coding agent setup.
	Pi,
}

/// Supported shells for `mdt completions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
	Bash,
	Elvish,
	Fish,
	PowerShell,
	Zsh,
}

/// Outcome returned when CLI parsing terminates early (help, version, or usage error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
	message: String,
	exit_code: i32,
}

impl ParseError {
	fn ok(message: String) -> Self {
		Self {
			message,
			exit_code: 0,
		}
	}

	fn err(message: String) -> Self {
		Self {
			message,
			exit_code: 2,
		}
	}

	fn usage(detail: impl fmt::Display, usage: &str) -> Self {
		Self::err(format!(
			"error: {detail}\n\nUsage: {usage}\n\nFor more information, try '--help'.\n"
		))
	}

	/// Process exit status (`0` for `--help`/`--version`, `2` for usage errors).
	pub fn exit_code(&self) -> i32 {
		self.exit_code
	}

	/// Whether this represents a clean `--help` or `--version` exit.
	pub fn is_help_or_version(&self) -> bool {
		self.exit_code == 0
	}

	/// Rendered message text.
	pub fn message(&self) -> &str {
		&self.message
	}

	/// Print the message to stdout (exit code 0) or stderr (non-zero) and exit.
	pub fn exit(&self) -> ! {
		if self.exit_code == 0 {
			print!("{}", self.message);
		} else {
			eprint!("{}", self.message);
		}
		std::process::exit(self.exit_code)
	}
}

impl fmt::Display for ParseError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.message)
	}
}

impl std::error::Error for ParseError {}

impl MdtCli {
	/// Parse arguments from `std::env::args_os()`, exiting on `--help`,
	/// `--version`, or invalid arguments.
	pub fn parse() -> Self {
		Self::parse_from(std::env::args_os())
	}

	/// Parse arguments from an iterator (including argv\[0]), exiting on
	/// `--help`, `--version`, or invalid arguments.
	pub fn parse_from<I, T>(iter: I) -> Self
	where
		I: IntoIterator<Item = T>,
		T: Into<OsString>,
	{
		Self::try_parse_from(iter).unwrap_or_else(|error| error.exit())
	}

	/// Try parsing arguments from an iterator (including argv\[0]).
	pub fn try_parse_from<I, T>(iter: I) -> Result<Self, ParseError>
	where
		I: IntoIterator<Item = T>,
		T: Into<OsString>,
	{
		let mut raw_iter = iter.into_iter().map(Into::into);
		let _bin = raw_iter.next();
		let args: Vec<OsString> = raw_iter.collect();

		if args.is_empty() {
			return Err(ParseError::err(render_top_help()));
		}

		let mut cursor = ArgCursor::new(args);
		let mut globals = GlobalOpts::default();
		let top_usage = "mdt [OPTIONS] <COMMAND>";

		while let Some(raw) = cursor.next_os() {
			if !cursor.after_double_dash {
				if raw == "--" {
					cursor.after_double_dash = true;
					continue;
				}
				if let Some(arg) = raw.to_str() {
					if let Some(rest) = arg.strip_prefix("--") {
						let (name, inline) = split_long(rest);
						match name {
							"help" => {
								reject_inline_value("--help", inline, top_usage)?;
								return Err(ParseError::ok(render_top_help()));
							}
							"version" => {
								reject_inline_value("--version", inline, top_usage)?;
								return Err(ParseError::ok(VERSION_TEXT.to_string()));
							}
							_ => {
								if try_parse_global_long(
									&mut globals,
									&mut cursor,
									name,
									inline,
									top_usage,
								)? {
									continue;
								}
								return Err(ParseError::usage(
									format!("unexpected argument '--{name}' found"),
									top_usage,
								));
							}
						}
					}
					if arg.len() > 1 && arg.starts_with('-') {
						parse_short_cluster(
							&mut globals,
							&mut cursor,
							&arg[1..],
							true,
							top_usage,
							render_top_help,
						)?;
						continue;
					}
				}
			}

			let Some(cmd_name) = raw.to_str() else {
				return Err(ParseError::usage(
					format!("unrecognized subcommand '{}'", raw.to_string_lossy()),
					top_usage,
				));
			};

			if cmd_name == "help" {
				return Err(parse_help_subcommand(&mut cursor));
			}

			let command = parse_subcommand(cmd_name, &mut globals, &mut cursor)?;
			return Ok(globals.into_cli(command));
		}

		Err(ParseError::err(MISSING_SUBCOMMAND_ERR.to_string()))
	}
}

// ---------------------------------------------------------------------------
// Declarative command/option table (drives `--help` and all 5 completions)
// ---------------------------------------------------------------------------

struct OptSpec {
	long: &'static str,
	short: Option<char>,
	value_name: Option<&'static str>,
	possible_values: &'static [&'static str],
	is_path: bool,
	help: &'static str,
}

struct PosSpec {
	name: &'static str,
	possible_values: &'static [&'static str],
	help: &'static str,
}

struct CmdSpec {
	name: &'static str,
	usage: &'static str,
	about: &'static str,
	options: &'static [OptSpec],
	positionals: &'static [PosSpec],
	subcommands: &'static [CmdSpec],
}

const CHECK_FORMATS: &[&str] = &["text", "json", "github"];
const TEXT_JSON_FORMATS: &[&str] = &["text", "json"];
const ASSISTANTS: &[&str] = &["generic", "claude", "cursor", "copilot", "pi"];
const SHELLS: &[&str] = &["bash", "elvish", "fish", "powershell", "zsh"];

const GLOBAL_OPTIONS: &[OptSpec] = &[
	OptSpec {
		long: "path",
		short: Some('p'),
		value_name: Some("PATH"),
		possible_values: &[],
		is_path: true,
		help: "Path to the project root directory",
	},
	OptSpec {
		long: "verbose",
		short: Some('v'),
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Enable verbose output",
	},
	OptSpec {
		long: "no-color",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Disable colored output",
	},
	OptSpec {
		long: "ignore-unclosed-blocks",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Ignore unclosed block errors during validation",
	},
	OptSpec {
		long: "ignore-unused-blocks",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Silence warnings about unused provider blocks",
	},
	OptSpec {
		long: "ignore-invalid-names",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Ignore malformed comments that look like mdt tags",
	},
	OptSpec {
		long: "ignore-invalid-transformers",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Ignore unknown transformers and invalid transformer arguments",
	},
	OptSpec {
		long: "offline",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Do not access the network for remote template namespaces",
	},
];

const CHECK_OPTIONS: &[OptSpec] = &[
	OptSpec {
		long: "diff",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Show a unified diff for each stale consumer block",
	},
	OptSpec {
		long: "format",
		short: None,
		value_name: Some("FORMAT"),
		possible_values: CHECK_FORMATS,
		is_path: false,
		help: "Output format [default: text] [possible values: text, json, github]",
	},
	OptSpec {
		long: "watch",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Watch for file changes and re-run checks automatically",
	},
];

const UPDATE_OPTIONS: &[OptSpec] = &[
	OptSpec {
		long: "dry-run",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Preview changes without writing to disk",
	},
	OptSpec {
		long: "watch",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Watch for file changes and re-run updates automatically",
	},
	OptSpec {
		long: "block",
		short: None,
		value_name: Some("NAME"),
		possible_values: &[],
		is_path: false,
		help: "Only update consumers of the named block or namespace wildcard (repeatable)",
	},
	OptSpec {
		long: "file",
		short: None,
		value_name: Some("PATH"),
		possible_values: &[],
		is_path: true,
		help: "Only update consumers in the given file (repeatable)",
	},
	OptSpec {
		long: "refresh",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Re-fetch cached remote template namespaces before updating",
	},
	OptSpec {
		long: "format",
		short: None,
		value_name: Some("FORMAT"),
		possible_values: TEXT_JSON_FORMATS,
		is_path: false,
		help: "Output format [default: text] [possible values: text, json]",
	},
];

const FETCH_OPTIONS: &[OptSpec] = &[
	OptSpec {
		long: "frozen",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Require remote namespaces to match mdt.lock without modifying it",
	},
	OptSpec {
		long: "format",
		short: None,
		value_name: Some("FORMAT"),
		possible_values: TEXT_JSON_FORMATS,
		is_path: false,
		help: "Output format [default: text] [possible values: text, json]",
	},
];

const LIST_OPTIONS: &[OptSpec] = &[
	OptSpec {
		long: "namespace",
		short: None,
		value_name: Some("NAMESPACE"),
		possible_values: &[],
		is_path: false,
		help: "Only list blocks in the given namespace",
	},
	OptSpec {
		long: "format",
		short: None,
		value_name: Some("FORMAT"),
		possible_values: TEXT_JSON_FORMATS,
		is_path: false,
		help: "Output format [default: text] [possible values: text, json]",
	},
];

const TEXT_JSON_OPTION: &[OptSpec] = &[OptSpec {
	long: "format",
	short: None,
	value_name: Some("FORMAT"),
	possible_values: TEXT_JSON_FORMATS,
	is_path: false,
	help: "Output format [default: text] [possible values: text, json]",
}];

const ASSIST_POSITIONALS: &[PosSpec] = &[PosSpec {
	name: "ASSISTANT",
	possible_values: ASSISTANTS,
	help: "Assistant profile to print [possible values: generic, claude, cursor, copilot, pi]",
}];

const SKILL_OPTIONS: &[OptSpec] = &[
	OptSpec {
		long: "reference",
		short: None,
		value_name: None,
		possible_values: &[],
		is_path: false,
		help: "Print the detailed REFERENCE.md instead of SKILL.md",
	},
	OptSpec {
		long: "install",
		short: None,
		value_name: Some("DIR"),
		possible_values: &[],
		is_path: true,
		help: "Write SKILL.md and REFERENCE.md to <DIR>/mdt/",
	},
];

const COMPLETIONS_POSITIONALS: &[PosSpec] = &[PosSpec {
	name: "SHELL",
	possible_values: SHELLS,
	help: "Shell to generate completions for [possible values: bash, elvish, fish, powershell, \
	       zsh]",
}];

const HOOK_INSTALL_OPTIONS: &[OptSpec] = &[OptSpec {
	long: "force",
	short: None,
	value_name: None,
	possible_values: &[],
	is_path: false,
	help: "Replace an existing pre-commit hook even when it differs from the mdt hook",
}];

const HOOK_SUBCOMMANDS: &[CmdSpec] = &[CmdSpec {
	name: "install",
	usage: "mdt hook install [OPTIONS]",
	about: "Write the `mdt check` pre-commit hook into `.git/hooks/pre-commit`",
	options: HOOK_INSTALL_OPTIONS,
	positionals: &[],
	subcommands: &[],
}];

const COMMANDS: &[CmdSpec] = &[
	CmdSpec {
		name: "init",
		usage: "mdt init [OPTIONS]",
		about: "Initialize mdt in a project, adding only what is missing",
		options: &[],
		positionals: &[],
		subcommands: &[],
	},
	CmdSpec {
		name: "check",
		usage: "mdt check [OPTIONS]",
		about: "Check that all consumer blocks are up to date",
		options: CHECK_OPTIONS,
		positionals: &[],
		subcommands: &[],
	},
	CmdSpec {
		name: "update",
		usage: "mdt update [OPTIONS]",
		about: "Update all consumer blocks with the latest provider content",
		options: UPDATE_OPTIONS,
		positionals: &[],
		subcommands: &[],
	},
	CmdSpec {
		name: "fetch",
		usage: "mdt fetch [OPTIONS]",
		about: "Fetch and cache remote template namespaces and update mdt.lock",
		options: FETCH_OPTIONS,
		positionals: &[],
		subcommands: &[],
	},
	CmdSpec {
		name: "list",
		usage: "mdt list [OPTIONS]",
		about: "List all provider and consumer blocks in the project",
		options: LIST_OPTIONS,
		positionals: &[],
		subcommands: &[],
	},
	CmdSpec {
		name: "info",
		usage: "mdt info [OPTIONS]",
		about: "Print a diagnostic summary of the current project",
		options: TEXT_JSON_OPTION,
		positionals: &[],
		subcommands: &[],
	},
	CmdSpec {
		name: "doctor",
		usage: "mdt doctor [OPTIONS]",
		about: "Run project health checks with actionable remediation hints",
		options: TEXT_JSON_OPTION,
		positionals: &[],
		subcommands: &[],
	},
	CmdSpec {
		name: "assist",
		usage: "mdt assist [OPTIONS] <ASSISTANT>",
		about: "Print an official assistant setup profile",
		options: TEXT_JSON_OPTION,
		positionals: ASSIST_POSITIONALS,
		subcommands: &[],
	},
	CmdSpec {
		name: "skill",
		usage: "mdt skill [OPTIONS]",
		about: "Print or install the mdt agent skill for AI coding agents",
		options: SKILL_OPTIONS,
		positionals: &[],
		subcommands: &[],
	},
	CmdSpec {
		name: "completions",
		usage: "mdt completions [OPTIONS] <SHELL>",
		about: "Generate shell completion scripts",
		options: &[],
		positionals: COMPLETIONS_POSITIONALS,
		subcommands: &[],
	},
	CmdSpec {
		name: "hook",
		usage: "mdt hook [OPTIONS] <COMMAND>",
		about: "Install or manage the mdt git pre-commit hook",
		options: &[],
		positionals: &[],
		subcommands: HOOK_SUBCOMMANDS,
	},
	CmdSpec {
		name: "lsp",
		usage: "mdt lsp [OPTIONS]",
		about: "Start the mdt language server (LSP)",
		options: &[],
		positionals: &[],
		subcommands: &[],
	},
	CmdSpec {
		name: "mcp",
		usage: "mdt mcp [OPTIONS]",
		about: "Start the mdt MCP (Model Context Protocol) server",
		options: &[],
		positionals: &[],
		subcommands: &[],
	},
];

// ---------------------------------------------------------------------------
// Parser internals
// ---------------------------------------------------------------------------

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct GlobalOpts {
	path: Option<PathBuf>,
	verbose: bool,
	no_color: bool,
	ignore_unclosed_blocks: bool,
	ignore_unused_blocks: bool,
	ignore_invalid_names: bool,
	ignore_invalid_transformers: bool,
	offline: bool,
}

impl GlobalOpts {
	fn into_cli(self, command: Commands) -> MdtCli {
		MdtCli {
			command,
			path: self.path,
			verbose: self.verbose,
			no_color: self.no_color,
			ignore_unclosed_blocks: self.ignore_unclosed_blocks,
			ignore_unused_blocks: self.ignore_unused_blocks,
			ignore_invalid_names: self.ignore_invalid_names,
			ignore_invalid_transformers: self.ignore_invalid_transformers,
			offline: self.offline,
		}
	}
}

struct ArgCursor {
	args: std::vec::IntoIter<OsString>,
	after_double_dash: bool,
}

impl ArgCursor {
	fn new(args: Vec<OsString>) -> Self {
		Self {
			args: args.into_iter(),
			after_double_dash: false,
		}
	}

	fn next_os(&mut self) -> Option<OsString> {
		self.args.next()
	}
}

fn split_long(rest: &str) -> (&str, Option<&str>) {
	match rest.split_once('=') {
		Some((name, value)) => (name, Some(value)),
		None => (rest, None),
	}
}

fn reject_inline_value(flag: &str, inline: Option<&str>, usage: &str) -> Result<(), ParseError> {
	if let Some(value) = inline {
		return Err(ParseError::usage(
			format!("unexpected value '{value}' for '{flag}' found; no more were expected"),
			usage,
		));
	}
	Ok(())
}

fn take_os_value(
	cursor: &mut ArgCursor,
	flag_display: &str,
	inline: Option<&str>,
	usage: &str,
) -> Result<OsString, ParseError> {
	if let Some(value) = inline {
		return Ok(OsString::from(value));
	}
	cursor.next_os().ok_or_else(|| {
		ParseError::usage(
			format!("a value is required for '{flag_display}' but none was supplied"),
			usage,
		)
	})
}

fn take_str_value(
	cursor: &mut ArgCursor,
	flag_display: &str,
	inline: Option<&str>,
	usage: &str,
) -> Result<String, ParseError> {
	let raw = take_os_value(cursor, flag_display, inline, usage)?;
	raw.into_string().map_err(|os| {
		ParseError::usage(
			format!(
				"invalid UTF-8 value '{}' for '{flag_display}'",
				os.to_string_lossy()
			),
			usage,
		)
	})
}

fn try_parse_global_long(
	globals: &mut GlobalOpts,
	cursor: &mut ArgCursor,
	name: &str,
	inline: Option<&str>,
	usage: &str,
) -> Result<bool, ParseError> {
	match name {
		"path" => {
			let value = take_os_value(cursor, "--path <PATH>", inline, usage)?;
			globals.path = Some(PathBuf::from(value));
			Ok(true)
		}
		"verbose" => {
			reject_inline_value("--verbose", inline, usage)?;
			globals.verbose = true;
			Ok(true)
		}
		"no-color" => {
			reject_inline_value("--no-color", inline, usage)?;
			globals.no_color = true;
			Ok(true)
		}
		"ignore-unclosed-blocks" => {
			reject_inline_value("--ignore-unclosed-blocks", inline, usage)?;
			globals.ignore_unclosed_blocks = true;
			Ok(true)
		}
		"ignore-unused-blocks" => {
			reject_inline_value("--ignore-unused-blocks", inline, usage)?;
			globals.ignore_unused_blocks = true;
			Ok(true)
		}
		"ignore-invalid-names" => {
			reject_inline_value("--ignore-invalid-names", inline, usage)?;
			globals.ignore_invalid_names = true;
			Ok(true)
		}
		"ignore-invalid-transformers" => {
			reject_inline_value("--ignore-invalid-transformers", inline, usage)?;
			globals.ignore_invalid_transformers = true;
			Ok(true)
		}
		"offline" => {
			reject_inline_value("--offline", inline, usage)?;
			globals.offline = true;
			Ok(true)
		}
		_ => Ok(false),
	}
}

fn parse_short_cluster(
	globals: &mut GlobalOpts,
	cursor: &mut ArgCursor,
	cluster: &str,
	allow_version: bool,
	usage: &str,
	help_fn: impl FnOnce() -> String,
) -> Result<(), ParseError> {
	for (idx, ch) in cluster.char_indices() {
		match ch {
			'h' => return Err(ParseError::ok(help_fn())),
			'V' if allow_version => return Err(ParseError::ok(VERSION_TEXT.to_string())),
			'v' => globals.verbose = true,
			'p' => {
				let rest = &cluster[idx + ch.len_utf8()..];
				let value = if rest.is_empty() {
					cursor.next_os().ok_or_else(|| {
						ParseError::usage(
							"a value is required for '-p <PATH>' but none was supplied",
							usage,
						)
					})?
				} else {
					OsString::from(rest)
				};
				globals.path = Some(PathBuf::from(value));
				break;
			}
			other => {
				return Err(ParseError::usage(
					format!("unexpected argument '-{other}' found"),
					usage,
				));
			}
		}
	}
	Ok(())
}

fn parse_help_subcommand(cursor: &mut ArgCursor) -> ParseError {
	let Some(first) = cursor.next_os() else {
		return ParseError::ok(render_top_help());
	};
	let first_str = first.to_string_lossy();
	if first_str == "help" {
		return ParseError::ok(
			"Print this message or the help of the given subcommand(s)\n\nUsage: mdt help \
			 [COMMAND]\n"
				.to_string(),
		);
	}
	let Some(spec) = find_command(&first_str) else {
		return ParseError::usage(
			format!("unrecognized subcommand '{first_str}'"),
			"mdt [OPTIONS] <COMMAND>",
		);
	};
	if let Some(second) = cursor.next_os() {
		let second_str = second.to_string_lossy();
		let Some(sub) = spec.subcommands.iter().find(|cmd| cmd.name == second_str) else {
			return ParseError::usage(
				format!("unrecognized subcommand '{second_str}'"),
				spec.usage,
			);
		};
		return ParseError::ok(render_cmd_help(sub));
	}
	ParseError::ok(render_cmd_help(spec))
}

fn parse_subcommand(
	name: &str,
	globals: &mut GlobalOpts,
	cursor: &mut ArgCursor,
) -> Result<Commands, ParseError> {
	match name {
		"init" => {
			parse_no_options(spec_by_name("init"), globals, cursor)?;
			Ok(Commands::Init)
		}
		"check" => parse_check(globals, cursor),
		"update" => parse_update(globals, cursor),
		"fetch" => parse_fetch(globals, cursor),
		"list" => parse_list(globals, cursor),
		"info" => {
			parse_format_only(spec_by_name("info"), globals, cursor)
				.map(|format| Commands::Info { format })
		}
		"doctor" => {
			parse_format_only(spec_by_name("doctor"), globals, cursor)
				.map(|format| Commands::Doctor { format })
		}
		"assist" => parse_assist(globals, cursor),
		"skill" => parse_skill(globals, cursor),
		"completions" => parse_completions(globals, cursor),
		"hook" => parse_hook(globals, cursor),
		"lsp" => {
			parse_no_options(spec_by_name("lsp"), globals, cursor)?;
			Ok(Commands::Lsp)
		}
		"mcp" => {
			parse_no_options(spec_by_name("mcp"), globals, cursor)?;
			Ok(Commands::Mcp)
		}
		_ => {
			Err(ParseError::usage(
				format!("unrecognized subcommand '{name}'"),
				"mdt [OPTIONS] <COMMAND>",
			))
		}
	}
}

/// Shared token loop for subcommands. Handles `--`, `-h`/`--help`, global short
/// and long options, then delegates subcommand-specific long flags and
/// positional tokens to closures.
fn parse_subcommand_tokens(
	spec: &CmdSpec,
	globals: &mut GlobalOpts,
	cursor: &mut ArgCursor,
	mut on_long: impl FnMut(&mut ArgCursor, &str, Option<&str>) -> Result<bool, ParseError>,
	mut on_positional: impl FnMut(OsString) -> Result<(), ParseError>,
) -> Result<(), ParseError> {
	while let Some(raw) = cursor.next_os() {
		if !cursor.after_double_dash {
			if raw == "--" {
				cursor.after_double_dash = true;
				continue;
			}
			if let Some(arg) = raw.to_str() {
				if let Some(rest) = arg.strip_prefix("--") {
					let (name, inline) = split_long(rest);
					if name == "help" {
						reject_inline_value("--help", inline, spec.usage)?;
						return Err(ParseError::ok(render_cmd_help(spec)));
					}
					if try_parse_global_long(globals, cursor, name, inline, spec.usage)? {
						continue;
					}
					if on_long(cursor, name, inline)? {
						continue;
					}
					return Err(ParseError::usage(
						format!("unexpected argument '--{name}' found"),
						spec.usage,
					));
				}
				if arg.len() > 1 && arg.starts_with('-') {
					parse_short_cluster(globals, cursor, &arg[1..], false, spec.usage, || {
						render_cmd_help(spec)
					})?;
					continue;
				}
			}
		}

		on_positional(raw)?;
	}

	Ok(())
}

fn unexpected_positional(raw: &OsStr, usage: &str) -> ParseError {
	ParseError::usage(
		format!("unexpected argument '{}' found", raw.to_string_lossy()),
		usage,
	)
}

fn parse_no_options(
	spec: &CmdSpec,
	globals: &mut GlobalOpts,
	cursor: &mut ArgCursor,
) -> Result<(), ParseError> {
	parse_subcommand_tokens(
		spec,
		globals,
		cursor,
		|_, _, _| Ok(false),
		|raw| Err(unexpected_positional(&raw, spec.usage)),
	)
}

fn parse_output_format(value: &str) -> Result<OutputFormat, ParseError> {
	match value {
		"text" => Ok(OutputFormat::Text),
		"json" => Ok(OutputFormat::Json),
		"github" => Ok(OutputFormat::Github),
		_ => {
			Err(invalid_enum_error(
				value,
				"--format <FORMAT>",
				CHECK_FORMATS,
			))
		}
	}
}

fn parse_output_mode(value: &str) -> Result<OutputMode, ParseError> {
	match value {
		"text" => Ok(OutputMode::Text),
		"json" => Ok(OutputMode::Json),
		_ => {
			Err(invalid_enum_error(
				value,
				"--format <FORMAT>",
				TEXT_JSON_FORMATS,
			))
		}
	}
}

fn parse_assistant(value: &str) -> Result<Assistant, ParseError> {
	match value {
		"generic" => Ok(Assistant::Generic),
		"claude" => Ok(Assistant::Claude),
		"cursor" => Ok(Assistant::Cursor),
		"copilot" => Ok(Assistant::Copilot),
		"pi" => Ok(Assistant::Pi),
		_ => Err(invalid_enum_error(value, "<ASSISTANT>", ASSISTANTS)),
	}
}

fn parse_shell(value: &str) -> Result<Shell, ParseError> {
	match value {
		"bash" => Ok(Shell::Bash),
		"elvish" => Ok(Shell::Elvish),
		"fish" => Ok(Shell::Fish),
		"powershell" => Ok(Shell::PowerShell),
		"zsh" => Ok(Shell::Zsh),
		_ => Err(invalid_enum_error(value, "<SHELL>", SHELLS)),
	}
}

fn invalid_enum_error(value: &str, target: &str, possible: &[&str]) -> ParseError {
	ParseError::err(format!(
		"error: invalid value '{value}' for '{target}'\n  [possible values: {}]\n\nFor more \
		 information, try '--help'.\n",
		possible.join(", ")
	))
}

fn parse_check(globals: &mut GlobalOpts, cursor: &mut ArgCursor) -> Result<Commands, ParseError> {
	let spec = spec_by_name("check");
	let mut diff = false;
	let mut format = OutputFormat::Text;
	let mut watch = false;

	parse_subcommand_tokens(
		spec,
		globals,
		cursor,
		|cursor, name, inline| {
			match name {
				"diff" => {
					reject_inline_value("--diff", inline, spec.usage)?;
					diff = true;
					Ok(true)
				}
				"watch" => {
					reject_inline_value("--watch", inline, spec.usage)?;
					watch = true;
					Ok(true)
				}
				"format" => {
					let value = take_str_value(cursor, "--format <FORMAT>", inline, spec.usage)?;
					format = parse_output_format(&value)?;
					Ok(true)
				}
				_ => Ok(false),
			}
		},
		|raw| Err(unexpected_positional(&raw, spec.usage)),
	)?;

	Ok(Commands::Check {
		diff,
		format,
		watch,
	})
}

fn parse_update(globals: &mut GlobalOpts, cursor: &mut ArgCursor) -> Result<Commands, ParseError> {
	let spec = spec_by_name("update");
	let mut dry_run = false;
	let mut watch = false;
	let mut block = Vec::new();
	let mut file = Vec::new();
	let mut refresh = false;
	let mut format = OutputMode::Text;

	parse_subcommand_tokens(
		spec,
		globals,
		cursor,
		|cursor, name, inline| {
			match name {
				"dry-run" => {
					reject_inline_value("--dry-run", inline, spec.usage)?;
					dry_run = true;
					Ok(true)
				}
				"watch" => {
					reject_inline_value("--watch", inline, spec.usage)?;
					watch = true;
					Ok(true)
				}
				"block" => {
					let value = take_str_value(cursor, "--block <NAME>", inline, spec.usage)?;
					block.push(value);
					Ok(true)
				}
				"file" => {
					let value = take_os_value(cursor, "--file <PATH>", inline, spec.usage)?;
					file.push(PathBuf::from(value));
					Ok(true)
				}
				"refresh" => {
					reject_inline_value("--refresh", inline, spec.usage)?;
					refresh = true;
					Ok(true)
				}
				"format" => {
					let value = take_str_value(cursor, "--format <FORMAT>", inline, spec.usage)?;
					format = parse_output_mode(&value)?;
					Ok(true)
				}
				_ => Ok(false),
			}
		},
		|raw| Err(unexpected_positional(&raw, spec.usage)),
	)?;

	if dry_run && watch {
		return Err(ParseError::usage(
			"the argument '--dry-run' cannot be used with '--watch'",
			spec.usage,
		));
	}
	if refresh && globals.offline {
		return Err(ParseError::usage(
			"the argument '--refresh' cannot be used with '--offline'",
			spec.usage,
		));
	}

	Ok(Commands::Update {
		dry_run,
		watch,
		block,
		file,
		refresh,
		format,
	})
}

fn parse_fetch(globals: &mut GlobalOpts, cursor: &mut ArgCursor) -> Result<Commands, ParseError> {
	let spec = spec_by_name("fetch");
	let mut frozen = false;
	let mut format = OutputMode::Text;

	parse_subcommand_tokens(
		spec,
		globals,
		cursor,
		|cursor, name, inline| {
			match name {
				"frozen" => {
					reject_inline_value("--frozen", inline, spec.usage)?;
					frozen = true;
					Ok(true)
				}
				"format" => {
					let value = take_str_value(cursor, "--format <FORMAT>", inline, spec.usage)?;
					format = parse_output_mode(&value)?;
					Ok(true)
				}
				_ => Ok(false),
			}
		},
		|raw| Err(unexpected_positional(&raw, spec.usage)),
	)?;

	Ok(Commands::Fetch { frozen, format })
}

fn parse_list(globals: &mut GlobalOpts, cursor: &mut ArgCursor) -> Result<Commands, ParseError> {
	let spec = spec_by_name("list");
	let mut namespace = None;
	let mut format = OutputMode::Text;

	parse_subcommand_tokens(
		spec,
		globals,
		cursor,
		|cursor, name, inline| {
			match name {
				"namespace" => {
					let value =
						take_str_value(cursor, "--namespace <NAMESPACE>", inline, spec.usage)?;
					namespace = Some(value);
					Ok(true)
				}
				"format" => {
					let value = take_str_value(cursor, "--format <FORMAT>", inline, spec.usage)?;
					format = parse_output_mode(&value)?;
					Ok(true)
				}
				_ => Ok(false),
			}
		},
		|raw| Err(unexpected_positional(&raw, spec.usage)),
	)?;

	Ok(Commands::List { namespace, format })
}

fn parse_format_only(
	spec: &CmdSpec,
	globals: &mut GlobalOpts,
	cursor: &mut ArgCursor,
) -> Result<OutputMode, ParseError> {
	let mut format = OutputMode::Text;

	parse_subcommand_tokens(
		spec,
		globals,
		cursor,
		|cursor, name, inline| {
			if name == "format" {
				let value = take_str_value(cursor, "--format <FORMAT>", inline, spec.usage)?;
				format = parse_output_mode(&value)?;
				Ok(true)
			} else {
				Ok(false)
			}
		},
		|raw| Err(unexpected_positional(&raw, spec.usage)),
	)?;

	Ok(format)
}

fn parse_assist(globals: &mut GlobalOpts, cursor: &mut ArgCursor) -> Result<Commands, ParseError> {
	let spec = spec_by_name("assist");
	let mut assistant = None;
	let mut format = OutputMode::Text;

	parse_subcommand_tokens(
		spec,
		globals,
		cursor,
		|cursor, name, inline| {
			if name == "format" {
				let value = take_str_value(cursor, "--format <FORMAT>", inline, spec.usage)?;
				format = parse_output_mode(&value)?;
				Ok(true)
			} else {
				Ok(false)
			}
		},
		|raw| {
			if assistant.is_some() {
				return Err(unexpected_positional(&raw, spec.usage));
			}
			let value = raw.to_string_lossy();
			assistant = Some(parse_assistant(&value)?);
			Ok(())
		},
	)?;

	let Some(assistant) = assistant else {
		return Err(ParseError::usage(
			"the following required arguments were not provided:\n  <ASSISTANT>",
			spec.usage,
		));
	};

	Ok(Commands::Assist { assistant, format })
}

fn parse_skill(globals: &mut GlobalOpts, cursor: &mut ArgCursor) -> Result<Commands, ParseError> {
	let spec = spec_by_name("skill");
	let mut reference = false;
	let mut install = None;

	parse_subcommand_tokens(
		spec,
		globals,
		cursor,
		|cursor, name, inline| {
			match name {
				"reference" => {
					reject_inline_value("--reference", inline, spec.usage)?;
					reference = true;
					Ok(true)
				}
				"install" => {
					let value = take_os_value(cursor, "--install <DIR>", inline, spec.usage)?;
					install = Some(PathBuf::from(value));
					Ok(true)
				}
				_ => Ok(false),
			}
		},
		|raw| Err(unexpected_positional(&raw, spec.usage)),
	)?;

	if reference && install.is_some() {
		return Err(ParseError::usage(
			"the argument '--reference' cannot be used with '--install <DIR>'",
			spec.usage,
		));
	}

	Ok(Commands::Skill { reference, install })
}

fn parse_completions(
	globals: &mut GlobalOpts,
	cursor: &mut ArgCursor,
) -> Result<Commands, ParseError> {
	let spec = spec_by_name("completions");
	let mut shell = None;

	parse_subcommand_tokens(
		spec,
		globals,
		cursor,
		|_, _, _| Ok(false),
		|raw| {
			if shell.is_some() {
				return Err(unexpected_positional(&raw, spec.usage));
			}
			let value = raw.to_string_lossy();
			shell = Some(parse_shell(&value)?);
			Ok(())
		},
	)?;

	let Some(shell) = shell else {
		return Err(ParseError::usage(
			"the following required arguments were not provided:\n  <SHELL>",
			spec.usage,
		));
	};

	Ok(Commands::Completions { shell })
}

fn parse_hook(globals: &mut GlobalOpts, cursor: &mut ArgCursor) -> Result<Commands, ParseError> {
	let spec = spec_by_name("hook");

	while let Some(raw) = cursor.next_os() {
		if !cursor.after_double_dash {
			if raw == "--" {
				cursor.after_double_dash = true;
				continue;
			}
			if let Some(arg) = raw.to_str() {
				if let Some(rest) = arg.strip_prefix("--") {
					let (name, inline) = split_long(rest);
					if name == "help" {
						reject_inline_value("--help", inline, spec.usage)?;
						return Err(ParseError::ok(render_cmd_help(spec)));
					}
					if try_parse_global_long(globals, cursor, name, inline, spec.usage)? {
						continue;
					}
					return Err(ParseError::usage(
						format!("unexpected argument '--{name}' found"),
						spec.usage,
					));
				}
				if arg.len() > 1 && arg.starts_with('-') {
					parse_short_cluster(globals, cursor, &arg[1..], false, spec.usage, || {
						render_cmd_help(spec)
					})?;
					continue;
				}
			}
		}

		let sub_name = raw.to_string_lossy();
		match sub_name.as_ref() {
			"install" => {
				let install_spec = &HOOK_SUBCOMMANDS[0];
				let mut force = false;
				parse_subcommand_tokens(
					install_spec,
					globals,
					cursor,
					|_, name, inline| {
						if name == "force" {
							reject_inline_value("--force", inline, install_spec.usage)?;
							force = true;
							Ok(true)
						} else {
							Ok(false)
						}
					},
					|arg| Err(unexpected_positional(&arg, install_spec.usage)),
				)?;
				return Ok(Commands::Hook {
					command: HookCommand::Install { force },
				});
			}
			"help" => {
				if let Some(next) = cursor.next_os() {
					let next_str = next.to_string_lossy();
					if next_str == "install" {
						return Err(ParseError::ok(render_cmd_help(&HOOK_SUBCOMMANDS[0])));
					}
					return Err(ParseError::usage(
						format!("unrecognized subcommand '{next_str}'"),
						spec.usage,
					));
				}
				return Err(ParseError::ok(render_cmd_help(spec)));
			}
			_ => {
				return Err(ParseError::usage(
					format!("unrecognized subcommand '{sub_name}'"),
					spec.usage,
				));
			}
		}
	}

	Err(ParseError::err(
		"error: 'mdt hook' requires a subcommand but one was not provided\n  [subcommands: \
		 install, help]\n\nUsage: mdt hook [OPTIONS] <COMMAND>\n\nFor more information, try \
		 '--help'.\n"
			.to_string(),
	))
}

fn find_command(name: &str) -> Option<&'static CmdSpec> {
	COMMANDS.iter().find(|cmd| cmd.name == name)
}

fn spec_by_name(name: &str) -> &'static CmdSpec {
	find_command(name).unwrap_or_else(|| panic!("unknown command spec: {name}"))
}

// ---------------------------------------------------------------------------
// Help rendering
// ---------------------------------------------------------------------------

fn render_top_help() -> String {
	let mut out = String::with_capacity(1024);
	out.push_str("Keep documentation synchronized across your project using template tags.\n\n");
	out.push_str("Usage: mdt [OPTIONS] <COMMAND>\n\n");
	out.push_str("Commands:\n");
	for cmd in COMMANDS {
		let _ = writeln!(out, "  {:<13}{}", cmd.name, cmd.about);
	}
	out.push_str("  help         Print this message or the help of the given subcommand(s)\n\n");
	out.push_str("Options:\n");
	write_option_list(&mut out, GLOBAL_OPTIONS, true);
	out
}

fn render_cmd_help(spec: &CmdSpec) -> String {
	let mut out = String::with_capacity(512);
	let _ = writeln!(out, "{}\n", spec.about);
	let _ = writeln!(out, "Usage: {}\n", spec.usage);

	if !spec.positionals.is_empty() {
		out.push_str("Arguments:\n");
		for pos in spec.positionals {
			let label = format!("<{}>", pos.name);
			let _ = writeln!(out, "  {label:<14} {}", pos.help);
		}
		out.push('\n');
	}

	if !spec.subcommands.is_empty() {
		out.push_str("Commands:\n");
		for sub in spec.subcommands {
			let _ = writeln!(out, "  {:<13}{}", sub.name, sub.about);
		}
		out.push_str(
			"  help         Print this message or the help of the given subcommand(s)\n\n",
		);
	}

	out.push_str("Options:\n");
	write_option_list(&mut out, spec.options, false);
	write_option_list(&mut out, GLOBAL_OPTIONS, false);
	out.push_str("  -h, --help                         Print help\n");
	out
}

fn write_option_list(out: &mut String, options: &[OptSpec], include_help_version: bool) {
	for opt in options {
		let mut spec_str = String::new();
		if let Some(short) = opt.short {
			let _ = write!(spec_str, "-{short}, ");
		} else {
			spec_str.push_str("    ");
		}
		let _ = write!(spec_str, "--{}", opt.long);
		if let Some(val) = opt.value_name {
			let _ = write!(spec_str, " <{val}>");
		}
		let _ = writeln!(out, "  {spec_str:<34} {}", opt.help);
	}
	if include_help_version {
		out.push_str("  -h, --help                         Print help\n");
		out.push_str("  -V, --version                      Print version\n");
	}
}

// ---------------------------------------------------------------------------
// Shell completion generators (bash, zsh, fish, PowerShell, elvish)
// ---------------------------------------------------------------------------

/// Write a shell completion script for `mdt` to `out`.
pub fn generate_completions(shell: Shell, out: &mut impl io::Write) -> io::Result<()> {
	match shell {
		Shell::Bash => generate_bash(out),
		Shell::Zsh => generate_zsh(out),
		Shell::Fish => generate_fish(out),
		Shell::PowerShell => generate_powershell(out),
		Shell::Elvish => generate_elvish(out),
	}
}

fn format_opt_tokens(options: &[OptSpec]) -> String {
	let mut tokens = String::new();
	for opt in options {
		if !tokens.is_empty() {
			tokens.push(' ');
		}
		if let Some(short) = opt.short {
			let _ = write!(tokens, "-{short} ");
		}
		let _ = write!(tokens, "--{}", opt.long);
	}
	tokens
}

fn generate_bash(out: &mut impl io::Write) -> io::Result<()> {
	let global_flags = format_opt_tokens(GLOBAL_OPTIONS);
	let mut top_cmds = String::new();
	for cmd in COMMANDS {
		if !top_cmds.is_empty() {
			top_cmds.push(' ');
		}
		top_cmds.push_str(cmd.name);
	}
	top_cmds.push_str(" help");

	writeln!(out, "_mdt() {{")?;
	writeln!(out, "    local i cur prev opts cmd")?;
	writeln!(out, "    COMPREPLY=()")?;
	writeln!(out, "    cur=\"${{COMP_WORDS[COMP_CWORD]}}\"")?;
	writeln!(out, "    prev=\"${{COMP_WORDS[COMP_CWORD-1]}}\"")?;
	writeln!(out, "    cmd=\"mdt\"")?;
	writeln!(out)?;
	writeln!(out, "    for ((i=1; i<COMP_CWORD; i++)); do")?;
	writeln!(out, "        case \"${{COMP_WORDS[i]}}\" in")?;
	writeln!(
		out,
		"            -p|--path|--format|--block|--file|--namespace|--install) ((i++)) ;;"
	)?;
	writeln!(out, "            -*) ;;")?;
	writeln!(out, "            *)")?;
	writeln!(out, "                if [[ \"$cmd\" == \"mdt\" ]]; then")?;
	writeln!(out, "                    cmd=\"mdt__${{COMP_WORDS[i]}}\"")?;
	writeln!(
		out,
		"                elif [[ \"$cmd\" == \"mdt__hook\" ]]; then"
	)?;
	writeln!(
		out,
		"                    cmd=\"mdt__hook__${{COMP_WORDS[i]}}\""
	)?;
	writeln!(out, "                fi")?;
	writeln!(out, "                ;;")?;
	writeln!(out, "        esac")?;
	writeln!(out, "    done")?;
	writeln!(out)?;
	writeln!(out, "    case \"$prev\" in")?;
	writeln!(
		out,
		"        -p|--path|--install) COMPREPLY=($(compgen -d -- \"$cur\")); return 0 ;;"
	)?;
	writeln!(
		out,
		"        --file) COMPREPLY=($(compgen -f -- \"$cur\")); return 0 ;;"
	)?;
	writeln!(out, "        --format)")?;
	writeln!(out, "            if [[ \"$cmd\" == \"mdt__check\" ]]; then")?;
	writeln!(
		out,
		"                COMPREPLY=($(compgen -W \"text json github\" -- \"$cur\"))"
	)?;
	writeln!(out, "            else")?;
	writeln!(
		out,
		"                COMPREPLY=($(compgen -W \"text json\" -- \"$cur\"))"
	)?;
	writeln!(out, "            fi")?;
	writeln!(out, "            return 0")?;
	writeln!(out, "            ;;")?;
	writeln!(out, "    esac")?;
	writeln!(out)?;
	writeln!(out, "    case \"$cmd\" in")?;
	writeln!(
		out,
		"        mdt) opts=\"{global_flags} -h --help -V --version {top_cmds}\" ;;"
	)?;

	for cmd in COMMANDS {
		let mut words = format_opt_tokens(cmd.options);
		if !words.is_empty() {
			words.push(' ');
		}
		words.push_str(&global_flags);
		words.push_str(" -h --help");
		for pos in cmd.positionals {
			for val in pos.possible_values {
				let _ = write!(words, " {val}");
			}
		}
		for sub in cmd.subcommands {
			let _ = write!(words, " {}", sub.name);
		}
		if !cmd.subcommands.is_empty() {
			words.push_str(" help");
		}
		writeln!(out, "        mdt__{}) opts=\"{words}\" ;;", cmd.name)?;

		for sub in cmd.subcommands {
			let mut sub_words = format_opt_tokens(sub.options);
			if !sub_words.is_empty() {
				sub_words.push(' ');
			}
			sub_words.push_str(&global_flags);
			sub_words.push_str(" -h --help");
			writeln!(
				out,
				"        mdt__{}__{}) opts=\"{sub_words}\" ;;",
				cmd.name, sub.name
			)?;
		}
	}

	writeln!(out, "        *) opts=\"\" ;;")?;
	writeln!(out, "    esac")?;
	writeln!(out)?;
	writeln!(out, "    COMPREPLY=($(compgen -W \"$opts\" -- \"$cur\"))")?;
	writeln!(out, "}}")?;
	writeln!(out)?;
	writeln!(out, "complete -F _mdt -o bashdefault -o default mdt")?;
	Ok(())
}

fn write_zsh_opt(out: &mut impl io::Write, opt: &OptSpec) -> io::Result<()> {
	let desc = opt
		.help
		.replace('\'', "'\\''")
		.replace('[', "\\[")
		.replace(']', "\\]");
	let value_spec = if let Some(val) = opt.value_name {
		if opt.possible_values.is_empty() {
			if opt.is_path {
				format!(":{val}:_files")
			} else {
				format!(":{val}: ")
			}
		} else {
			format!(":{val}:({})", opt.possible_values.join(" "))
		}
	} else {
		String::new()
	};

	if let Some(short) = opt.short {
		writeln!(
			out,
			"        '(-{short} --{long})'{{-{short},--{long}}}'[{desc}]{value_spec}' \\",
			long = opt.long
		)
	} else {
		writeln!(
			out,
			"        '--{long}[{desc}]{value_spec}' \\",
			long = opt.long
		)
	}
}

fn generate_zsh(out: &mut impl io::Write) -> io::Result<()> {
	writeln!(out, "#compdef mdt")?;
	writeln!(out)?;
	writeln!(out, "_mdt() {{")?;
	writeln!(out, "    local -a commands")?;
	writeln!(out, "    commands=(")?;
	for cmd in COMMANDS {
		let desc = cmd.about.replace('\'', "'\\''");
		writeln!(out, "        '{}:{desc}'", cmd.name)?;
	}
	writeln!(
		out,
		"        'help:Print this message or the help of the given subcommand(s)'"
	)?;
	writeln!(out, "    )")?;
	writeln!(out)?;
	writeln!(out, "    _arguments -C \\")?;
	for opt in GLOBAL_OPTIONS {
		write_zsh_opt(out, opt)?;
	}
	writeln!(out, "        '(-h --help)'{{-h,--help}}'[Print help]' \\")?;
	writeln!(
		out,
		"        '(-V --version)'{{-V,--version}}'[Print version]' \\"
	)?;
	writeln!(out, "        '1:command:->cmds' \\")?;
	writeln!(out, "        '*::arg:->args'")?;
	writeln!(out)?;
	writeln!(out, "    case \"$state\" in")?;
	writeln!(out, "        cmds)")?;
	writeln!(
		out,
		"            _describe -t commands 'mdt commands' commands"
	)?;
	writeln!(out, "            ;;")?;
	writeln!(out, "        args)")?;
	writeln!(out, "            case \"$line[1]\" in")?;
	for cmd in COMMANDS {
		writeln!(out, "                {})", cmd.name)?;
		writeln!(out, "                    _arguments \\")?;
		for opt in cmd.options {
			write_zsh_opt(out, opt)?;
		}
		for opt in GLOBAL_OPTIONS {
			write_zsh_opt(out, opt)?;
		}
		for (idx, pos) in cmd.positionals.iter().enumerate() {
			let n = idx + 1;
			if !pos.possible_values.is_empty() {
				writeln!(
					out,
					"                        '{n}:{}:({})' \\",
					pos.name,
					pos.possible_values.join(" ")
				)?;
			}
		}
		if !cmd.subcommands.is_empty() {
			let subs: Vec<&str> = cmd.subcommands.iter().map(|sub| sub.name).collect();
			writeln!(
				out,
				"                        '1:subcommand:({} help)' \\",
				subs.join(" ")
			)?;
			for sub in cmd.subcommands {
				for opt in sub.options {
					write_zsh_opt(out, opt)?;
				}
			}
		}
		writeln!(
			out,
			"                        '(-h --help)'{{-h,--help}}'[Print help]'"
		)?;
		writeln!(out, "                    ;;")?;
	}
	writeln!(out, "            esac")?;
	writeln!(out, "            ;;")?;
	writeln!(out, "    esac")?;
	writeln!(out, "}}")?;
	writeln!(out)?;
	writeln!(
		out,
		"if [ \"$funcstack[1]\" = \"_mdt\" ]; then _mdt \"$@\"; else compdef _mdt mdt; fi"
	)?;
	Ok(())
}

fn write_fish_opt(out: &mut impl io::Write, cond: &str, opt: &OptSpec) -> io::Result<()> {
	let desc = opt.help.replace('\'', "\\'");
	write!(out, "complete -c mdt")?;
	if !cond.is_empty() {
		write!(out, " -n \"{cond}\"")?;
	}
	if let Some(short) = opt.short {
		write!(out, " -s {short}")?;
	}
	write!(out, " -l {}", opt.long)?;
	if opt.value_name.is_some() {
		write!(out, " -r")?;
		if opt.possible_values.is_empty() {
			if opt.is_path {
				write!(out, " -F")?;
			}
		} else {
			write!(out, " -f -a \"{}\"", opt.possible_values.join(" "))?;
		}
	}
	writeln!(out, " -d '{desc}'")
}

fn generate_fish(out: &mut impl io::Write) -> io::Result<()> {
	for opt in GLOBAL_OPTIONS {
		write_fish_opt(out, "", opt)?;
	}
	writeln!(
		out,
		"complete -c mdt -n \"__fish_use_subcommand\" -s h -l help -d 'Print help'"
	)?;
	writeln!(
		out,
		"complete -c mdt -n \"__fish_use_subcommand\" -s V -l version -d 'Print version'"
	)?;

	for cmd in COMMANDS {
		let desc = cmd.about.replace('\'', "\\'");
		writeln!(
			out,
			"complete -c mdt -n \"__fish_use_subcommand\" -f -a \"{}\" -d '{desc}'",
			cmd.name
		)?;
	}
	writeln!(
		out,
		"complete -c mdt -n \"__fish_use_subcommand\" -f -a \"help\" -d 'Print help for a \
		 subcommand'"
	)?;

	for cmd in COMMANDS {
		let cond = format!("__fish_seen_subcommand_from {}", cmd.name);
		for opt in cmd.options {
			write_fish_opt(out, &cond, opt)?;
		}
		for pos in cmd.positionals {
			if !pos.possible_values.is_empty() {
				writeln!(
					out,
					"complete -c mdt -n \"{cond}\" -f -a \"{}\"",
					pos.possible_values.join(" ")
				)?;
			}
		}
		for sub in cmd.subcommands {
			let desc = sub.about.replace('\'', "\\'");
			writeln!(
				out,
				"complete -c mdt -n \"{cond}; and not __fish_seen_subcommand_from {}\" -f -a \
				 \"{}\" -d '{desc}'",
				sub.name, sub.name
			)?;
			let sub_cond = format!(
				"__fish_seen_subcommand_from {}; and __fish_seen_subcommand_from {}",
				cmd.name, sub.name
			);
			for opt in sub.options {
				write_fish_opt(out, &sub_cond, opt)?;
			}
		}
		writeln!(
			out,
			"complete -c mdt -n \"{cond}\" -s h -l help -d 'Print help'"
		)?;
	}
	Ok(())
}

fn write_ps_cand(out: &mut impl io::Write, text: &str, kind: &str, desc: &str) -> io::Result<()> {
	let escaped = desc.replace('\'', "''");
	writeln!(
		out,
		"            [CompletionResult]::new('{text}', '{text}', [CompletionResultType]::{kind}, \
		 '{escaped}')"
	)
}

fn write_ps_opts(out: &mut impl io::Write, options: &[OptSpec]) -> io::Result<()> {
	for opt in options {
		if let Some(short) = opt.short {
			write_ps_cand(out, &format!("-{short}"), "ParameterName", opt.help)?;
		}
		write_ps_cand(out, &format!("--{}", opt.long), "ParameterName", opt.help)?;
	}
	Ok(())
}

fn generate_powershell(out: &mut impl io::Write) -> io::Result<()> {
	writeln!(out, "using namespace System.Management.Automation")?;
	writeln!(out, "using namespace System.Management.Automation.Language")?;
	writeln!(out)?;
	writeln!(
		out,
		"Register-ArgumentCompleter -Native -CommandName 'mdt' -ScriptBlock {{"
	)?;
	writeln!(
		out,
		"    param($wordToComplete, $commandAst, $cursorPosition)"
	)?;
	writeln!(out, "    $commandElements = $commandAst.CommandElements")?;
	writeln!(out, "    $command = 'mdt'")?;
	writeln!(
		out,
		"    for ($i = 1; $i -lt $commandElements.Count; $i++) {{"
	)?;
	writeln!(out, "        $el = $commandElements[$i].ToString()")?;
	writeln!(out, "        if ($el.StartsWith('-')) {{ continue }}")?;
	writeln!(out, "        if ($el -eq $wordToComplete) {{ break }}")?;
	writeln!(out, "        $command = \"$command;$el\"")?;
	writeln!(out, "    }}")?;
	writeln!(out, "    $completions = @(switch ($command) {{")?;

	writeln!(out, "        'mdt' {{")?;
	write_ps_opts(out, GLOBAL_OPTIONS)?;
	write_ps_cand(out, "-h", "ParameterName", "Print help")?;
	write_ps_cand(out, "--help", "ParameterName", "Print help")?;
	write_ps_cand(out, "-V", "ParameterName", "Print version")?;
	write_ps_cand(out, "--version", "ParameterName", "Print version")?;
	for cmd in COMMANDS {
		write_ps_cand(out, cmd.name, "ParameterValue", cmd.about)?;
	}
	write_ps_cand(out, "help", "ParameterValue", "Print help for a subcommand")?;
	writeln!(out, "            break")?;
	writeln!(out, "        }}")?;

	for cmd in COMMANDS {
		writeln!(out, "        'mdt;{}' {{", cmd.name)?;
		write_ps_opts(out, cmd.options)?;
		write_ps_opts(out, GLOBAL_OPTIONS)?;
		write_ps_cand(out, "-h", "ParameterName", "Print help")?;
		write_ps_cand(out, "--help", "ParameterName", "Print help")?;
		for pos in cmd.positionals {
			for val in pos.possible_values {
				write_ps_cand(out, val, "ParameterValue", pos.help)?;
			}
		}
		for sub in cmd.subcommands {
			write_ps_cand(out, sub.name, "ParameterValue", sub.about)?;
		}
		writeln!(out, "            break")?;
		writeln!(out, "        }}")?;

		for sub in cmd.subcommands {
			writeln!(out, "        'mdt;{};{}' {{", cmd.name, sub.name)?;
			write_ps_opts(out, sub.options)?;
			write_ps_opts(out, GLOBAL_OPTIONS)?;
			write_ps_cand(out, "-h", "ParameterName", "Print help")?;
			write_ps_cand(out, "--help", "ParameterName", "Print help")?;
			writeln!(out, "            break")?;
			writeln!(out, "        }}")?;
		}
	}

	writeln!(out, "    }})")?;
	writeln!(
		out,
		"    $completions.Where{{ $_.CompletionText -like \"$wordToComplete*\" }}"
	)?;
	writeln!(out, "}}")?;
	Ok(())
}

fn write_elvish_opt(out: &mut impl io::Write, opt: &OptSpec) -> io::Result<()> {
	let desc = opt.help.replace('\'', "''");
	if let Some(short) = opt.short {
		writeln!(out, "            cand -{short} '{desc}'")?;
	}
	writeln!(out, "            cand --{} '{desc}'", opt.long)
}

fn generate_elvish(out: &mut impl io::Write) -> io::Result<()> {
	writeln!(out, "use builtin;")?;
	writeln!(out, "use str;")?;
	writeln!(out)?;
	writeln!(out, "set edit:completion:arg-completer[mdt] = {{|@words|")?;
	writeln!(
		out,
		"    fn spaces {{|n| builtin:repeat $n ' ' | str:join '' }}"
	)?;
	writeln!(
		out,
		"    fn cand {{|text desc| edit:complex-candidate $text &display=$text' '(spaces (- 14 \
		 (wcswidth $text)))$desc }}"
	)?;
	writeln!(out, "    var command = 'mdt'")?;
	writeln!(out, "    for word $words[1..-1] {{")?;
	writeln!(out, "        if (str:has-prefix $word '-') {{ continue }}")?;
	writeln!(out, "        set command = $command';'$word")?;
	writeln!(out, "    }}")?;
	writeln!(out, "    var completions = [")?;

	writeln!(out, "        &'mdt'= {{")?;
	for opt in GLOBAL_OPTIONS {
		write_elvish_opt(out, opt)?;
	}
	writeln!(out, "            cand -h 'Print help'")?;
	writeln!(out, "            cand --help 'Print help'")?;
	writeln!(out, "            cand -V 'Print version'")?;
	writeln!(out, "            cand --version 'Print version'")?;
	for cmd in COMMANDS {
		let desc = cmd.about.replace('\'', "''");
		writeln!(out, "            cand {} '{desc}'", cmd.name)?;
	}
	writeln!(out, "            cand help 'Print help for a subcommand'")?;
	writeln!(out, "        }}")?;

	for cmd in COMMANDS {
		writeln!(out, "        &'mdt;{}'= {{", cmd.name)?;
		for opt in cmd.options {
			write_elvish_opt(out, opt)?;
		}
		for opt in GLOBAL_OPTIONS {
			write_elvish_opt(out, opt)?;
		}
		writeln!(out, "            cand -h 'Print help'")?;
		writeln!(out, "            cand --help 'Print help'")?;
		for pos in cmd.positionals {
			for val in pos.possible_values {
				let desc = pos.help.replace('\'', "''");
				writeln!(out, "            cand {val} '{desc}'")?;
			}
		}
		for sub in cmd.subcommands {
			let desc = sub.about.replace('\'', "''");
			writeln!(out, "            cand {} '{desc}'", sub.name)?;
		}
		writeln!(out, "        }}")?;

		for sub in cmd.subcommands {
			writeln!(out, "        &'mdt;{};{}'= {{", cmd.name, sub.name)?;
			for opt in sub.options {
				write_elvish_opt(out, opt)?;
			}
			for opt in GLOBAL_OPTIONS {
				write_elvish_opt(out, opt)?;
			}
			writeln!(out, "            cand -h 'Print help'")?;
			writeln!(out, "            cand --help 'Print help'")?;
			writeln!(out, "        }}")?;
		}
	}

	writeln!(out, "    ]")?;
	writeln!(out, "    if (has-key $completions $command) {{")?;
	writeln!(out, "        $completions[$command]")?;
	writeln!(out, "    }}")?;
	writeln!(out, "}}")?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::Assistant;
	use super::Commands;
	use super::HookCommand;
	use super::MdtCli;
	use super::OutputFormat;
	use super::OutputMode;
	use super::Shell;
	use super::generate_completions;

	#[test]
	fn parses_global_flags_before_and_after_subcommand() {
		let cli = MdtCli::try_parse_from([
			"mdt",
			"--verbose",
			"--no-color",
			"--offline",
			"--path=/tmp/proj",
			"check",
			"--diff",
			"--format=github",
			"--ignore-unused-blocks",
		])
		.unwrap_or_else(|e| panic!("unexpected parse error: {e}"));

		assert!(cli.verbose);
		assert!(cli.no_color);
		assert!(cli.offline);
		assert!(cli.ignore_unused_blocks);
		assert_eq!(cli.path, Some(PathBuf::from("/tmp/proj")));
		assert_eq!(
			cli.command,
			Commands::Check {
				diff: true,
				format: OutputFormat::Github,
				watch: false,
			}
		);
	}

	#[test]
	fn parses_short_flag_bundling() {
		let cli = MdtCli::try_parse_from(["mdt", "-vp", "/tmp/a", "init"])
			.unwrap_or_else(|e| panic!("unexpected parse error: {e}"));
		assert!(cli.verbose);
		assert_eq!(cli.path, Some(PathBuf::from("/tmp/a")));
		assert_eq!(cli.command, Commands::Init);

		let attached = MdtCli::try_parse_from(["mdt", "init", "-vp/tmp/b"])
			.unwrap_or_else(|e| panic!("unexpected parse error: {e}"));
		assert!(attached.verbose);
		assert_eq!(attached.path, Some(PathBuf::from("/tmp/b")));
	}

	#[test]
	fn parses_repeatable_update_flags_and_hook_install() {
		let cli = MdtCli::try_parse_from([
			"mdt",
			"update",
			"--block",
			"a",
			"--block=b.*",
			"--file",
			"one.md",
			"--file=two.md",
			"--dry-run",
			"--format",
			"json",
		])
		.unwrap_or_else(|e| panic!("unexpected parse error: {e}"));

		assert_eq!(
			cli.command,
			Commands::Update {
				dry_run: true,
				watch: false,
				block: vec!["a".to_string(), "b.*".to_string()],
				file: vec![PathBuf::from("one.md"), PathBuf::from("two.md")],
				refresh: false,
				format: OutputMode::Json,
			}
		);

		let hook = MdtCli::try_parse_from(["mdt", "hook", "--path", "repo", "install", "--force"])
			.unwrap_or_else(|e| panic!("unexpected parse error: {e}"));
		assert_eq!(hook.path, Some(PathBuf::from("repo")));
		assert_eq!(
			hook.command,
			Commands::Hook {
				command: HookCommand::Install { force: true }
			}
		);
	}

	#[test]
	fn enforces_flag_conflicts() {
		let dry_watch = MdtCli::try_parse_from(["mdt", "update", "--dry-run", "--watch"])
			.err()
			.unwrap_or_else(|| panic!("expected conflict"));
		assert_eq!(dry_watch.exit_code(), 2);
		assert!(dry_watch.message().contains("cannot be used with"));

		let refresh_offline = MdtCli::try_parse_from(["mdt", "--offline", "update", "--refresh"])
			.err()
			.unwrap_or_else(|| panic!("expected conflict"));
		assert_eq!(refresh_offline.exit_code(), 2);
		assert!(refresh_offline.message().contains("cannot be used with"));

		let refresh_offline_after =
			MdtCli::try_parse_from(["mdt", "update", "--refresh", "--offline"])
				.err()
				.unwrap_or_else(|| panic!("expected conflict"));
		assert_eq!(refresh_offline_after.exit_code(), 2);
		assert!(
			refresh_offline_after
				.message()
				.contains("cannot be used with")
		);

		let skill_conflict =
			MdtCli::try_parse_from(["mdt", "skill", "--reference", "--install", "skills"])
				.err()
				.unwrap_or_else(|| panic!("expected conflict"));
		assert_eq!(skill_conflict.exit_code(), 2);
		assert!(skill_conflict.message().contains("cannot be used with"));
	}

	#[test]
	fn handles_help_version_and_errors() {
		let version = MdtCli::try_parse_from(["mdt", "--version"])
			.err()
			.unwrap_or_else(|| panic!("expected version exit"));
		assert_eq!(version.exit_code(), 0);
		assert!(version.message().starts_with("mdt "));

		let help = MdtCli::try_parse_from(["mdt", "help", "check"])
			.err()
			.unwrap_or_else(|| panic!("expected help exit"));
		assert_eq!(help.exit_code(), 0);
		assert!(help.message().contains("mdt check [OPTIONS]"));

		let missing = MdtCli::try_parse_from(["mdt", "--path", "/tmp/x"])
			.err()
			.unwrap_or_else(|| panic!("expected missing subcommand"));
		assert_eq!(missing.exit_code(), 2);
		assert!(missing.message().contains("requires a subcommand"));

		let assist = MdtCli::try_parse_from(["mdt", "assist", "copilot"])
			.unwrap_or_else(|e| panic!("unexpected parse error: {e}"));
		assert_eq!(
			assist.command,
			Commands::Assist {
				assistant: Assistant::Copilot,
				format: OutputMode::Text,
			}
		);
	}

	#[test]
	fn generates_completions_for_all_shells() {
		let cases = [
			(Shell::Bash, "_mdt"),
			(Shell::Zsh, "#compdef mdt"),
			(Shell::Fish, "complete -c mdt"),
			(Shell::PowerShell, "Register-ArgumentCompleter"),
			(Shell::Elvish, "edit:completion"),
		];
		for (shell, marker) in cases {
			let mut buf = Vec::new();
			generate_completions(shell, &mut buf)
				.unwrap_or_else(|e| panic!("completions failed: {e}"));
			let script = String::from_utf8(buf).unwrap_or_else(|e| panic!("utf8: {e}"));
			assert!(script.contains(marker), "missing {marker} in:\n{script}");
		}
	}
}
