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
const TOP_USAGE: &str = "mdt [OPTIONS] <COMMAND>";

const MISSING_SUBCOMMAND_ERR: &str = concat!(
	"error: 'mdt' requires a subcommand but one was not provided\n",
	"  [subcommands: init, check, update, fetch, list, info, doctor, assist, skill, completions, \
	 hook, lsp, mcp, help]\n",
	"\nUsage: mdt [OPTIONS] <COMMAND>\n\nFor more information, try '--help'.\n",
);

const MISSING_HOOK_SUBCOMMAND_ERR: &str = concat!(
	"error: 'mdt hook' requires a subcommand but one was not provided\n",
	"  [subcommands: install, help]\n",
	"\nUsage: mdt hook [OPTIONS] <COMMAND>\n\nFor more information, try '--help'.\n",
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
		parse_args(raw_iter.collect())
	}
}

// ---------------------------------------------------------------------------
// Declarative command/option table (drives parsing, `--help`, and completions)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum OptId {
	Path,
	Verbose,
	NoColor,
	IgnoreUnclosed,
	IgnoreUnused,
	IgnoreInvalidNames,
	IgnoreInvalidTransformers,
	Offline,
	Diff,
	Watch,
	DryRun,
	Refresh,
	Frozen,
	Reference,
	Force,
	CheckFormat,
	ModeFormat,
	Block,
	File,
	Namespace,
	Install,
}

#[derive(Clone, Copy)]
struct OptSpec {
	id: OptId,
	long: &'static str,
	short: Option<char>,
	value_name: Option<&'static str>,
	possible_values: &'static [&'static str],
	is_path: bool,
	help: &'static str,
}

impl OptSpec {
	const fn flag(id: OptId, long: &'static str, help: &'static str) -> Self {
		Self {
			id,
			long,
			short: None,
			value_name: None,
			possible_values: &[],
			is_path: false,
			help,
		}
	}

	const fn val(
		id: OptId,
		long: &'static str,
		v: &'static str,
		is_path: bool,
		help: &'static str,
	) -> Self {
		Self {
			value_name: Some(v),
			is_path,
			..Self::flag(id, long, help)
		}
	}

	const fn choices(
		id: OptId,
		long: &'static str,
		v: &'static str,
		possible_values: &'static [&'static str],
		help: &'static str,
	) -> Self {
		Self {
			possible_values,
			..Self::val(id, long, v, false, help)
		}
	}

	const fn short(mut self, ch: char) -> Self {
		self.short = Some(ch);
		self
	}
}

#[derive(Clone, Copy)]
struct PosSpec {
	name: &'static str,
	possible_values: &'static [&'static str],
	help: &'static str,
}

#[derive(Clone, Copy)]
enum CmdId {
	Init,
	Check,
	Update,
	Fetch,
	List,
	Info,
	Doctor,
	Assist,
	Skill,
	Completions,
	Hook,
	HookInstall,
	Lsp,
	Mcp,
}

struct CmdSpec {
	id: CmdId,
	name: &'static str,
	usage: &'static str,
	about: &'static str,
	options: &'static [OptSpec],
	positional: Option<&'static PosSpec>,
	subcommands: &'static [CmdSpec],
}

const fn cmd(
	id: CmdId,
	name: &'static str,
	usage: &'static str,
	about: &'static str,
	options: &'static [OptSpec],
) -> CmdSpec {
	CmdSpec {
		id,
		name,
		usage,
		about,
		options,
		positional: None,
		subcommands: &[],
	}
}

const CHECK_FORMATS: &[&str] = &["text", "json", "github"];
const TEXT_JSON_FORMATS: &[&str] = &["text", "json"];
const ASSISTANTS: &[&str] = &["generic", "claude", "cursor", "copilot", "pi"];
const SHELLS: &[&str] = &["bash", "elvish", "fish", "powershell", "zsh"];

const CHECK_FORMAT_VARIANTS: [OutputFormat; 3] =
	[OutputFormat::Text, OutputFormat::Json, OutputFormat::Github];
const OUTPUT_MODE_VARIANTS: [OutputMode; 2] = [OutputMode::Text, OutputMode::Json];
const ASSISTANT_VARIANTS: [Assistant; 5] = [
	Assistant::Generic,
	Assistant::Claude,
	Assistant::Cursor,
	Assistant::Copilot,
	Assistant::Pi,
];
const SHELL_VARIANTS: [Shell; 5] = [
	Shell::Bash,
	Shell::Elvish,
	Shell::Fish,
	Shell::PowerShell,
	Shell::Zsh,
];

const TEXT_JSON_OPT: OptSpec = OptSpec::choices(
	OptId::ModeFormat,
	"format",
	"FORMAT",
	TEXT_JSON_FORMATS,
	"Output format [default: text] [possible values: text, json]",
);
const TEXT_JSON_OPTIONS: &[OptSpec] = &[TEXT_JSON_OPT];

const GLOBAL_OPTIONS: &[OptSpec] = &[
	OptSpec::val(
		OptId::Path,
		"path",
		"PATH",
		true,
		"Path to the project root directory",
	)
	.short('p'),
	OptSpec::flag(OptId::Verbose, "verbose", "Enable verbose output").short('v'),
	OptSpec::flag(OptId::NoColor, "no-color", "Disable colored output"),
	OptSpec::flag(
		OptId::IgnoreUnclosed,
		"ignore-unclosed-blocks",
		"Ignore unclosed block errors during validation",
	),
	OptSpec::flag(
		OptId::IgnoreUnused,
		"ignore-unused-blocks",
		"Silence warnings about unused provider blocks",
	),
	OptSpec::flag(
		OptId::IgnoreInvalidNames,
		"ignore-invalid-names",
		"Ignore malformed comments that look like mdt tags",
	),
	OptSpec::flag(
		OptId::IgnoreInvalidTransformers,
		"ignore-invalid-transformers",
		"Ignore unknown transformers and invalid transformer arguments",
	),
	OptSpec::flag(
		OptId::Offline,
		"offline",
		"Do not access the network for remote template namespaces",
	),
];

const CHECK_OPTIONS: &[OptSpec] = &[
	OptSpec::flag(
		OptId::Diff,
		"diff",
		"Show a unified diff for each stale consumer block",
	),
	OptSpec::choices(
		OptId::CheckFormat,
		"format",
		"FORMAT",
		CHECK_FORMATS,
		"Output format [default: text] [possible values: text, json, github]",
	),
	OptSpec::flag(
		OptId::Watch,
		"watch",
		"Watch for file changes and re-run checks automatically",
	),
];

const UPDATE_OPTIONS: &[OptSpec] = &[
	OptSpec::flag(
		OptId::DryRun,
		"dry-run",
		"Preview changes without writing to disk",
	),
	OptSpec::flag(
		OptId::Watch,
		"watch",
		"Watch for file changes and re-run updates automatically",
	),
	OptSpec::val(
		OptId::Block,
		"block",
		"NAME",
		false,
		"Only update consumers of the named block or namespace wildcard (repeatable)",
	),
	OptSpec::val(
		OptId::File,
		"file",
		"PATH",
		true,
		"Only update consumers in the given file (repeatable)",
	),
	OptSpec::flag(
		OptId::Refresh,
		"refresh",
		"Re-fetch cached remote template namespaces before updating",
	),
	TEXT_JSON_OPT,
];

const FETCH_OPTIONS: &[OptSpec] = &[
	OptSpec::flag(
		OptId::Frozen,
		"frozen",
		"Require remote namespaces to match mdt.lock without modifying it",
	),
	TEXT_JSON_OPT,
];

const LIST_OPTIONS: &[OptSpec] = &[
	OptSpec::val(
		OptId::Namespace,
		"namespace",
		"NAMESPACE",
		false,
		"Only list blocks in the given namespace",
	),
	TEXT_JSON_OPT,
];

const SKILL_OPTIONS: &[OptSpec] = &[
	OptSpec::flag(
		OptId::Reference,
		"reference",
		"Print the detailed REFERENCE.md instead of SKILL.md",
	),
	OptSpec::val(
		OptId::Install,
		"install",
		"DIR",
		true,
		"Write SKILL.md and REFERENCE.md to <DIR>/mdt/",
	),
];

const HOOK_INSTALL_OPTIONS: &[OptSpec] = &[OptSpec::flag(
	OptId::Force,
	"force",
	"Replace an existing pre-commit hook even when it differs from the mdt hook",
)];

const HOOK_SUBCOMMANDS: &[CmdSpec] = &[cmd(
	CmdId::HookInstall,
	"install",
	"mdt hook install [OPTIONS]",
	"Write the `mdt check` pre-commit hook into `.git/hooks/pre-commit`",
	HOOK_INSTALL_OPTIONS,
)];

const ASSIST_POS: PosSpec = PosSpec {
	name: "ASSISTANT",
	possible_values: ASSISTANTS,
	help: "Assistant profile to print [possible values: generic, claude, cursor, copilot, pi]",
};

const COMPLETIONS_POS: PosSpec = PosSpec {
	name: "SHELL",
	possible_values: SHELLS,
	help: "Shell to generate completions for [possible values: bash, elvish, fish, powershell, \
	       zsh]",
};

const COMMANDS: &[CmdSpec] = &[
	cmd(
		CmdId::Init,
		"init",
		"mdt init [OPTIONS]",
		"Initialize mdt in a project, adding only what is missing",
		&[],
	),
	cmd(
		CmdId::Check,
		"check",
		"mdt check [OPTIONS]",
		"Check that all consumer blocks are up to date",
		CHECK_OPTIONS,
	),
	cmd(
		CmdId::Update,
		"update",
		"mdt update [OPTIONS]",
		"Update all consumer blocks with the latest provider content",
		UPDATE_OPTIONS,
	),
	cmd(
		CmdId::Fetch,
		"fetch",
		"mdt fetch [OPTIONS]",
		"Fetch and cache remote template namespaces and update mdt.lock",
		FETCH_OPTIONS,
	),
	cmd(
		CmdId::List,
		"list",
		"mdt list [OPTIONS]",
		"List all provider and consumer blocks in the project",
		LIST_OPTIONS,
	),
	cmd(
		CmdId::Info,
		"info",
		"mdt info [OPTIONS]",
		"Print a diagnostic summary of the current project",
		TEXT_JSON_OPTIONS,
	),
	cmd(
		CmdId::Doctor,
		"doctor",
		"mdt doctor [OPTIONS]",
		"Run project health checks with actionable remediation hints",
		TEXT_JSON_OPTIONS,
	),
	CmdSpec {
		positional: Some(&ASSIST_POS),
		..cmd(
			CmdId::Assist,
			"assist",
			"mdt assist [OPTIONS] <ASSISTANT>",
			"Print an official assistant setup profile",
			TEXT_JSON_OPTIONS,
		)
	},
	cmd(
		CmdId::Skill,
		"skill",
		"mdt skill [OPTIONS]",
		"Print or install the mdt agent skill for AI coding agents",
		SKILL_OPTIONS,
	),
	CmdSpec {
		positional: Some(&COMPLETIONS_POS),
		..cmd(
			CmdId::Completions,
			"completions",
			"mdt completions [OPTIONS] <SHELL>",
			"Generate shell completion scripts",
			&[],
		)
	},
	CmdSpec {
		subcommands: HOOK_SUBCOMMANDS,
		..cmd(
			CmdId::Hook,
			"hook",
			"mdt hook [OPTIONS] <COMMAND>",
			"Install or manage the mdt git pre-commit hook",
			&[],
		)
	},
	cmd(
		CmdId::Lsp,
		"lsp",
		"mdt lsp [OPTIONS]",
		"Start the mdt language server (LSP)",
		&[],
	),
	cmd(
		CmdId::Mcp,
		"mcp",
		"mdt mcp [OPTIONS]",
		"Start the mdt MCP (Model Context Protocol) server",
		&[],
	),
];

// ---------------------------------------------------------------------------
// Table-driven parser internals
// ---------------------------------------------------------------------------

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct LocalOpts {
	diff: bool,
	watch: bool,
	dry_run: bool,
	refresh: bool,
	frozen: bool,
	reference: bool,
	force: bool,
	check_format: Option<OutputFormat>,
	mode_format: Option<OutputMode>,
	block: Vec<String>,
	file: Vec<PathBuf>,
	namespace: Option<String>,
	install: Option<PathBuf>,
	positional: Option<usize>,
}

struct ArgCursor {
	args: std::vec::IntoIter<OsString>,
	after_double_dash: bool,
}

#[inline(never)]
fn usage_err(detail: fmt::Arguments<'_>, usage: &str) -> ParseError {
	ParseError::err(format!(
		"error: {detail}\n\nUsage: {usage}\n\nFor more information, try '--help'.\n"
	))
}

#[inline(never)]
fn conflict_err(first: &str, second: &str, usage: &str) -> ParseError {
	usage_err(
		format_args!("the argument '{first}' cannot be used with '{second}'"),
		usage,
	)
}

#[inline(never)]
fn invalid_enum_error(value: &str, target: &str, possible: &[&str]) -> ParseError {
	let mut out = format!("error: invalid value '{value}' for '{target}'\n  [possible values: ");
	for (idx, item) in possible.iter().enumerate() {
		if idx > 0 {
			out.push_str(", ");
		}
		out.push_str(item);
	}
	out.push_str("]\n\nFor more information, try '--help'.\n");
	ParseError::err(out)
}

fn unexpected_positional(raw: &OsStr, usage: &str) -> ParseError {
	usage_err(
		format_args!("unexpected argument '{}' found", raw.to_string_lossy()),
		usage,
	)
}

fn reject_inline_value(flag: &str, inline: Option<&str>, usage: &str) -> Result<(), ParseError> {
	if let Some(value) = inline {
		return Err(usage_err(
			format_args!("unexpected value '{value}' for '--{flag}' found; no more were expected"),
			usage,
		));
	}
	Ok(())
}

fn apply_opt(
	opt: &OptSpec,
	inline: Option<&str>,
	cursor: &mut ArgCursor,
	usage: &str,
	cli: &mut MdtCli,
	local: &mut LocalOpts,
) -> Result<(), ParseError> {
	let Some(val_name) = opt.value_name else {
		reject_inline_value(opt.long, inline, usage)?;
		match opt.id {
			OptId::Verbose => cli.verbose = true,
			OptId::NoColor => cli.no_color = true,
			OptId::IgnoreUnclosed => cli.ignore_unclosed_blocks = true,
			OptId::IgnoreUnused => cli.ignore_unused_blocks = true,
			OptId::IgnoreInvalidNames => cli.ignore_invalid_names = true,
			OptId::IgnoreInvalidTransformers => cli.ignore_invalid_transformers = true,
			OptId::Offline => cli.offline = true,
			OptId::Diff => local.diff = true,
			OptId::Watch => local.watch = true,
			OptId::DryRun => local.dry_run = true,
			OptId::Refresh => local.refresh = true,
			OptId::Frozen => local.frozen = true,
			OptId::Reference => local.reference = true,
			OptId::Force => local.force = true,
			_ => unreachable!(),
		}
		return Ok(());
	};

	let raw = match inline {
		Some(value) => OsString::from(value),
		None => {
			cursor.args.next().ok_or_else(|| {
				usage_err(
					format_args!(
						"a value is required for '--{} <{val_name}>' but none was supplied",
						opt.long
					),
					usage,
				)
			})?
		}
	};
	if opt.is_path {
		let path = PathBuf::from(raw);
		match opt.id {
			OptId::Path => cli.path = Some(path),
			OptId::File => local.file.push(path),
			OptId::Install => local.install = Some(path),
			_ => unreachable!(),
		}
		return Ok(());
	}

	let value = raw.into_string().map_err(|os| {
		usage_err(
			format_args!(
				"invalid UTF-8 value '{}' for '--{} <{val_name}>'",
				os.to_string_lossy(),
				opt.long
			),
			usage,
		)
	})?;

	if !opt.possible_values.is_empty() {
		let Some(idx) = opt.possible_values.iter().position(|&v| v == value) else {
			return Err(invalid_enum_error(
				&value,
				&format!("--{} <{val_name}>", opt.long),
				opt.possible_values,
			));
		};
		match opt.id {
			OptId::CheckFormat => local.check_format = Some(CHECK_FORMAT_VARIANTS[idx]),
			OptId::ModeFormat => local.mode_format = Some(OUTPUT_MODE_VARIANTS[idx]),
			_ => unreachable!(),
		}
		return Ok(());
	}

	match opt.id {
		OptId::Block => local.block.push(value),
		OptId::Namespace => local.namespace = Some(value),
		_ => unreachable!(),
	}
	Ok(())
}

fn parse_short_cluster(
	cli: &mut MdtCli,
	cursor: &mut ArgCursor,
	cluster: &str,
	spec: Option<&'static CmdSpec>,
) -> Result<(), ParseError> {
	let usage = spec.map_or(TOP_USAGE, |s| s.usage);
	for (idx, ch) in cluster.char_indices() {
		match ch {
			'h' => return Err(ParseError::ok(render_help(spec))),
			'V' if spec.is_none() => return Err(ParseError::ok(VERSION_TEXT.to_string())),
			'v' => cli.verbose = true,
			'p' => {
				let rest = &cluster[idx + ch.len_utf8()..];
				let value = if rest.is_empty() {
					cursor.args.next().ok_or_else(|| {
						usage_err(
							format_args!(
								"a value is required for '-p <PATH>' but none was supplied"
							),
							usage,
						)
					})?
				} else {
					OsString::from(rest)
				};
				cli.path = Some(PathBuf::from(value));
				break;
			}
			other => {
				return Err(usage_err(
					format_args!("unexpected argument '-{other}' found"),
					usage,
				));
			}
		}
	}
	Ok(())
}

/// Advance `cursor`, consuming global and (when `spec` is `Some`) command-local
/// options until the next positional token or end of input.
#[inline(never)]
fn parse_next_positional(
	cursor: &mut ArgCursor,
	cli: &mut MdtCli,
	local: &mut LocalOpts,
	spec: Option<&'static CmdSpec>,
) -> Result<Option<OsString>, ParseError> {
	let usage = spec.map_or(TOP_USAGE, |s| s.usage);
	let cmd_opts: &[OptSpec] = spec.map_or(&[], |s| s.options);

	while let Some(raw) = cursor.args.next() {
		if !cursor.after_double_dash {
			if raw == "--" {
				cursor.after_double_dash = true;
				continue;
			}
			if let Some(arg) = raw.to_str() {
				if let Some(rest) = arg.strip_prefix("--") {
					let (name, inline) = match rest.split_once('=') {
						Some((n, v)) => (n, Some(v)),
						None => (rest, None),
					};
					if name == "help" {
						reject_inline_value("help", inline, usage)?;
						return Err(ParseError::ok(render_help(spec)));
					}
					if spec.is_none() && name == "version" {
						reject_inline_value("version", inline, usage)?;
						return Err(ParseError::ok(VERSION_TEXT.to_string()));
					}
					let Some(opt) = GLOBAL_OPTIONS
						.iter()
						.chain(cmd_opts.iter())
						.find(|opt| opt.long == name)
					else {
						return Err(usage_err(
							format_args!("unexpected argument '--{name}' found"),
							usage,
						));
					};
					apply_opt(opt, inline, cursor, usage, cli, local)?;
					continue;
				}
				if arg.len() > 1 && arg.starts_with('-') {
					parse_short_cluster(cli, cursor, &arg[1..], spec)?;
					continue;
				}
			}
		}
		return Ok(Some(raw));
	}

	Ok(None)
}

#[inline(never)]
fn parse_args(args: Vec<OsString>) -> Result<MdtCli, ParseError> {
	if args.is_empty() {
		return Err(ParseError::err(render_help(None)));
	}

	let mut cursor = ArgCursor {
		args: args.into_iter(),
		after_double_dash: false,
	};
	let mut cli = MdtCli {
		command: Commands::Init,
		path: None,
		verbose: false,
		no_color: false,
		ignore_unclosed_blocks: false,
		ignore_unused_blocks: false,
		ignore_invalid_names: false,
		ignore_invalid_transformers: false,
		offline: false,
	};
	let mut local = LocalOpts::default();

	let Some(raw) = parse_next_positional(&mut cursor, &mut cli, &mut local, None)? else {
		return Err(ParseError::err(MISSING_SUBCOMMAND_ERR.to_string()));
	};
	let Some(cmd_name) = raw.to_str() else {
		return Err(usage_err(
			format_args!("unrecognized subcommand '{}'", raw.to_string_lossy()),
			TOP_USAGE,
		));
	};
	if cmd_name == "help" {
		return Err(resolve_help(&mut cursor, None));
	}

	cli.command = parse_subcommand(cmd_name, &mut cli, &mut local, &mut cursor)?;
	Ok(cli)
}

#[inline(never)]
fn resolve_help(cursor: &mut ArgCursor, parent: Option<&CmdSpec>) -> ParseError {
	let Some(first) = cursor.args.next() else {
		return ParseError::ok(render_help(parent));
	};
	let name = first.to_string_lossy();
	if parent.is_none() && name == "help" {
		return ParseError::ok(
			"Print this message or the help of the given subcommand(s)\n\nUsage: mdt help \
			 [COMMAND]\n"
				.to_string(),
		);
	}
	let list = parent.map_or(COMMANDS, |p| p.subcommands);
	let usage = parent.map_or(TOP_USAGE, |p| p.usage);
	let Some(spec) = list.iter().find(|cmd| cmd.name == name.as_ref()) else {
		return usage_err(format_args!("unrecognized subcommand '{name}'"), usage);
	};
	if parent.is_none() {
		if let Some(second) = cursor.args.next() {
			let sub_name = second.to_string_lossy();
			let Some(sub) = spec
				.subcommands
				.iter()
				.find(|cmd| cmd.name == sub_name.as_ref())
			else {
				return usage_err(
					format_args!("unrecognized subcommand '{sub_name}'"),
					spec.usage,
				);
			};
			return ParseError::ok(render_help(Some(sub)));
		}
	}
	ParseError::ok(render_help(Some(spec)))
}

fn parse_leaf(
	spec: &'static CmdSpec,
	cli: &mut MdtCli,
	local: &mut LocalOpts,
	cursor: &mut ArgCursor,
) -> Result<(), ParseError> {
	while let Some(raw) = parse_next_positional(cursor, cli, local, Some(spec))? {
		let Some(pos) = spec.positional else {
			return Err(unexpected_positional(&raw, spec.usage));
		};
		if local.positional.is_some() {
			return Err(unexpected_positional(&raw, spec.usage));
		}
		let val = raw.to_string_lossy();
		let Some(idx) = pos.possible_values.iter().position(|&v| v == val.as_ref()) else {
			return Err(invalid_enum_error(
				&val,
				&format!("<{}>", pos.name),
				pos.possible_values,
			));
		};
		local.positional = Some(idx);
	}
	if let Some(pos) = spec.positional {
		if local.positional.is_none() {
			return Err(usage_err(
				format_args!(
					"the following required arguments were not provided:\n  <{}>",
					pos.name
				),
				spec.usage,
			));
		}
	}
	Ok(())
}

#[inline(never)]
fn parse_subcommand(
	name: &str,
	cli: &mut MdtCli,
	local: &mut LocalOpts,
	cursor: &mut ArgCursor,
) -> Result<Commands, ParseError> {
	let Some(spec) = COMMANDS.iter().find(|cmd| cmd.name == name) else {
		return Err(usage_err(
			format_args!("unrecognized subcommand '{name}'"),
			TOP_USAGE,
		));
	};

	if matches!(spec.id, CmdId::Hook) {
		let Some(raw) = parse_next_positional(cursor, cli, local, Some(spec))? else {
			return Err(ParseError::err(MISSING_HOOK_SUBCOMMAND_ERR.to_string()));
		};
		let sub_name = raw.to_string_lossy();
		return match sub_name.as_ref() {
			"install" => {
				parse_leaf(&HOOK_SUBCOMMANDS[0], cli, local, cursor)?;
				Ok(Commands::Hook {
					command: HookCommand::Install { force: local.force },
				})
			}
			"help" => Err(resolve_help(cursor, Some(spec))),
			_ => {
				Err(usage_err(
					format_args!("unrecognized subcommand '{sub_name}'"),
					spec.usage,
				))
			}
		};
	}

	parse_leaf(spec, cli, local, cursor)?;
	let mode = local.mode_format.unwrap_or(OutputMode::Text);

	match spec.id {
		CmdId::Init => Ok(Commands::Init),
		CmdId::Check => {
			Ok(Commands::Check {
				diff: local.diff,
				format: local.check_format.unwrap_or(OutputFormat::Text),
				watch: local.watch,
			})
		}
		CmdId::Update => {
			if local.dry_run && local.watch {
				return Err(conflict_err("--dry-run", "--watch", spec.usage));
			}
			if local.refresh && cli.offline {
				return Err(conflict_err("--refresh", "--offline", spec.usage));
			}
			Ok(Commands::Update {
				dry_run: local.dry_run,
				watch: local.watch,
				block: std::mem::take(&mut local.block),
				file: std::mem::take(&mut local.file),
				refresh: local.refresh,
				format: mode,
			})
		}
		CmdId::Fetch => {
			Ok(Commands::Fetch {
				frozen: local.frozen,
				format: mode,
			})
		}
		CmdId::List => {
			Ok(Commands::List {
				namespace: local.namespace.take(),
				format: mode,
			})
		}
		CmdId::Info => Ok(Commands::Info { format: mode }),
		CmdId::Doctor => Ok(Commands::Doctor { format: mode }),
		CmdId::Assist => {
			Ok(Commands::Assist {
				assistant: ASSISTANT_VARIANTS[local.positional.unwrap_or(0)],
				format: mode,
			})
		}
		CmdId::Skill => {
			if local.reference && local.install.is_some() {
				return Err(conflict_err("--reference", "--install <DIR>", spec.usage));
			}
			Ok(Commands::Skill {
				reference: local.reference,
				install: local.install.take(),
			})
		}
		CmdId::Completions => {
			Ok(Commands::Completions {
				shell: SHELL_VARIANTS[local.positional.unwrap_or(0)],
			})
		}
		CmdId::Lsp => Ok(Commands::Lsp),
		CmdId::Mcp => Ok(Commands::Mcp),
		CmdId::Hook | CmdId::HookInstall => unreachable!(),
	}
}

// ---------------------------------------------------------------------------
// Help rendering
// ---------------------------------------------------------------------------

#[inline(never)]
fn render_help(spec: Option<&CmdSpec>) -> String {
	let mut out = String::with_capacity(if spec.is_none() { 1024 } else { 512 });
	let about = spec.map_or(
		"Keep documentation synchronized across your project using template tags.",
		|s| s.about,
	);
	let usage = spec.map_or(TOP_USAGE, |s| s.usage);
	let _ = writeln!(out, "{about}\n\nUsage: {usage}\n");

	if let Some(pos) = spec.and_then(|s| s.positional) {
		let label = format!("<{}>", pos.name);
		let _ = writeln!(out, "Arguments:\n  {label:<14} {}\n", pos.help);
	}

	let subcommands = spec.map_or(COMMANDS, |s| s.subcommands);
	if !subcommands.is_empty() {
		out.push_str("Commands:\n");
		for sub in subcommands {
			let _ = writeln!(out, "  {:<13}{}", sub.name, sub.about);
		}
		out.push_str(
			"  help         Print this message or the help of the given subcommand(s)\n\n",
		);
	}

	out.push_str("Options:\n");
	if let Some(s) = spec {
		write_option_list(&mut out, s.options);
	}
	write_option_list(&mut out, GLOBAL_OPTIONS);
	out.push_str("  -h, --help                         Print help\n");
	if spec.is_none() {
		out.push_str("  -V, --version                      Print version\n");
	}
	out
}

fn write_option_list(out: &mut String, options: &[OptSpec]) {
	let mut spec_str = String::with_capacity(40);
	for opt in options {
		spec_str.clear();
		match opt.short {
			Some(short) => {
				let _ = write!(spec_str, "-{short}, ");
			}
			None => spec_str.push_str("    "),
		}
		let _ = write!(spec_str, "--{}", opt.long);
		if let Some(val) = opt.value_name {
			let _ = write!(spec_str, " <{val}>");
		}
		let _ = writeln!(out, "  {spec_str:<34} {}", opt.help);
	}
}

// ---------------------------------------------------------------------------
// Shell completion generators (bash, zsh, fish, PowerShell, elvish)
// ---------------------------------------------------------------------------

/// Write a shell completion script for `mdt` to `out`.
pub fn generate_completions(shell: Shell, out: &mut impl io::Write) -> io::Result<()> {
	write_completions(shell, out)
}

#[inline(never)]
fn write_completions(shell: Shell, out: &mut dyn io::Write) -> io::Result<()> {
	match shell {
		Shell::Bash => write_bash(out),
		Shell::Zsh => write_zsh(out),
		Shell::Fish => write_fish(out),
		Shell::PowerShell => write_map_completions(out, true),
		Shell::Elvish => write_map_completions(out, false),
	}
}

#[inline(never)]
fn write_parts(out: &mut dyn io::Write, parts: &[&str]) -> io::Result<()> {
	for part in parts {
		out.write_all(part.as_bytes())?;
	}
	Ok(())
}

#[inline(never)]
fn write_joined(out: &mut dyn io::Write, vals: &[&str]) -> io::Result<()> {
	for (idx, val) in vals.iter().enumerate() {
		if idx > 0 {
			out.write_all(b" ")?;
		}
		out.write_all(val.as_bytes())?;
	}
	Ok(())
}

#[inline(never)]
fn write_escaped(
	out: &mut dyn io::Write,
	text: &str,
	quote_repl: &str,
	escape_brackets: bool,
) -> io::Result<()> {
	let mut start = 0;
	for (idx, ch) in text.char_indices() {
		let repl = match ch {
			'\'' => Some(quote_repl),
			'[' if escape_brackets => Some("\\["),
			']' if escape_brackets => Some("\\]"),
			_ => None,
		};
		if let Some(repl) = repl {
			out.write_all(&text.as_bytes()[start..idx])?;
			out.write_all(repl.as_bytes())?;
			start = idx + ch.len_utf8();
		}
	}
	out.write_all(&text.as_bytes()[start..])
}

fn push_opt_tokens(out: &mut String, options: &[OptSpec]) {
	for opt in options {
		if !out.is_empty() {
			out.push(' ');
		}
		if let Some(short) = opt.short {
			out.push('-');
			out.push(short);
			out.push(' ');
		}
		out.push_str("--");
		out.push_str(opt.long);
	}
}

const BASH_HEADER: &[u8] = b"\
_mdt() {
    local i cur prev opts cmd
    COMPREPLY=()
    cur=\"${COMP_WORDS[COMP_CWORD]}\"
    prev=\"${COMP_WORDS[COMP_CWORD-1]}\"
    cmd=\"mdt\"
    for ((i=1; i<COMP_CWORD; i++)); do
        case \"${COMP_WORDS[i]}\" in
            -p|--path|--format|--block|--file|--namespace|--install) ((i++)) ;;
            -*) ;;
            *)
                if [[ \"$cmd\" == \"mdt\" ]]; then cmd=\"mdt__${COMP_WORDS[i]}\"
                elif [[ \"$cmd\" == \"mdt__hook\" ]]; then cmd=\"mdt__hook__${COMP_WORDS[i]}\"
                fi ;;
        esac
    done
    case \"$prev\" in
        -p|--path|--install) COMPREPLY=($(compgen -d -- \"$cur\")); return 0 ;;
        --file) COMPREPLY=($(compgen -f -- \"$cur\")); return 0 ;;
        --format)
            if [[ \"$cmd\" == \"mdt__check\" ]]; then COMPREPLY=($(compgen -W \"text json github\" -- \"$cur\"))
            else COMPREPLY=($(compgen -W \"text json\" -- \"$cur\"))
            fi
            return 0 ;;
    esac
    case \"$cmd\" in
";

const BASH_FOOTER: &[u8] =
	b"        *) opts=\"\" ;;\n    esac\n    COMPREPLY=($(compgen -W \"$opts\" -- \"$cur\"))\n}\ncomplete -F _mdt -o bashdefault -o default mdt\n";

fn write_bash_case(
	out: &mut dyn io::Write,
	key_parts: &[&str],
	spec: &CmdSpec,
	global_flags: &str,
	buf: &mut String,
) -> io::Result<()> {
	buf.clear();
	push_opt_tokens(buf, spec.options);
	if !buf.is_empty() {
		buf.push(' ');
	}
	buf.push_str(global_flags);
	buf.push_str(" -h --help");
	if let Some(pos) = spec.positional {
		for val in pos.possible_values {
			buf.push(' ');
			buf.push_str(val);
		}
	}
	for sub in spec.subcommands {
		buf.push(' ');
		buf.push_str(sub.name);
	}
	if !spec.subcommands.is_empty() {
		buf.push_str(" help");
	}
	out.write_all(b"        ")?;
	write_parts(out, key_parts)?;
	write_parts(out, &[") opts=\"", buf, "\" ;;\n"])
}

#[inline(never)]
fn write_bash(out: &mut dyn io::Write) -> io::Result<()> {
	let mut global_flags = String::new();
	push_opt_tokens(&mut global_flags, GLOBAL_OPTIONS);
	let mut buf = String::new();
	out.write_all(BASH_HEADER)?;
	write_parts(
		out,
		&[
			"        mdt) opts=\"",
			&global_flags,
			" -h --help -V --version",
		],
	)?;
	for cmd in COMMANDS {
		write_parts(out, &[" ", cmd.name])?;
	}
	out.write_all(b" help\" ;;\n")?;
	for cmd in COMMANDS {
		write_bash_case(out, &["mdt__", cmd.name], cmd, &global_flags, &mut buf)?;
		for sub in cmd.subcommands {
			write_bash_case(
				out,
				&["mdt__", cmd.name, "__", sub.name],
				sub,
				&global_flags,
				&mut buf,
			)?;
		}
	}
	out.write_all(BASH_FOOTER)
}

#[inline(never)]
fn write_zsh_opt(out: &mut dyn io::Write, opt: &OptSpec) -> io::Result<()> {
	let mut short_buf = [0u8; 4];
	if let Some(short) = opt.short {
		let s = short.encode_utf8(&mut short_buf);
		write_parts(
			out,
			&[
				"        '(-",
				s,
				" --",
				opt.long,
				")'{-",
				s,
				",--",
				opt.long,
				"}'[",
			],
		)?;
	} else {
		write_parts(out, &["        '--", opt.long, "["])?;
	}
	write_escaped(out, opt.help, "'\\''", true)?;
	out.write_all(b"]")?;
	if let Some(val) = opt.value_name {
		write_parts(out, &[":", val, ":"])?;
		if opt.possible_values.is_empty() {
			out.write_all(if opt.is_path { b"_files" } else { b" " })?;
		} else {
			out.write_all(b"(")?;
			write_joined(out, opt.possible_values)?;
			out.write_all(b")")?;
		}
	}
	out.write_all(b"' \\\n")
}

#[inline(never)]
fn write_zsh(out: &mut dyn io::Write) -> io::Result<()> {
	out.write_all(b"#compdef mdt\n\n_mdt() {\n    local -a commands\n    commands=(\n")?;
	for cmd in COMMANDS {
		write_parts(out, &["        '", cmd.name, ":"])?;
		write_escaped(out, cmd.about, "'\\''", false)?;
		out.write_all(b"'\n")?;
	}
	out.write_all(
		b"        'help:Print this message or the help of the given subcommand(s)'\n    )\n\n    \
		  _arguments -C \\\n",
	)?;
	for opt in GLOBAL_OPTIONS {
		write_zsh_opt(out, opt)?;
	}
	out.write_all(
		b"        '(-h --help)'{-h,--help}'[Print help]' \\\n        '(-V \
		  --version)'{-V,--version}'[Print version]' \\\n        '1:command:->cmds' \\\n        \
		  '*::arg:->args'\n    case \"$state\" in\n        cmds) _describe -t commands 'mdt \
		  commands' commands ;;\n        args) case \"$line[1]\" in\n",
	)?;
	for cmd in COMMANDS {
		write_parts(
			out,
			&[
				"            ",
				cmd.name,
				")\n                _arguments \\\n",
			],
		)?;
		for opt in cmd.options.iter().chain(GLOBAL_OPTIONS.iter()) {
			write_zsh_opt(out, opt)?;
		}
		if let Some(pos) = cmd.positional {
			write_parts(out, &["                    '1:", pos.name, ":("])?;
			write_joined(out, pos.possible_values)?;
			out.write_all(b")' \\\n")?;
		}
		if !cmd.subcommands.is_empty() {
			out.write_all(b"                    '1:subcommand:(")?;
			for sub in cmd.subcommands {
				write_parts(out, &[sub.name, " "])?;
			}
			out.write_all(b"help)' \\\n")?;
			for sub in cmd.subcommands {
				for opt in sub.options {
					write_zsh_opt(out, opt)?;
				}
			}
		}
		out.write_all(
			b"                    '(-h --help)'{-h,--help}'[Print help]'\n                ;;\n",
		)?;
	}
	out.write_all(
		b"        esac ;;\n    esac\n}\nif [ \"$funcstack[1]\" = \"_mdt\" ]; then _mdt \"$@\"; else \
		  compdef _mdt mdt; fi\n",
	)
}

#[inline(never)]
fn write_fish_opt(out: &mut dyn io::Write, cond: &[&str], opt: &OptSpec) -> io::Result<()> {
	let mut short_buf = [0u8; 4];
	out.write_all(b"complete -c mdt")?;
	if !cond.is_empty() {
		out.write_all(b" -n \"")?;
		write_parts(out, cond)?;
		out.write_all(b"\"")?;
	}
	if let Some(short) = opt.short {
		write_parts(out, &[" -s ", short.encode_utf8(&mut short_buf)])?;
	}
	write_parts(out, &[" -l ", opt.long])?;
	if opt.value_name.is_some() {
		out.write_all(b" -r")?;
		if opt.possible_values.is_empty() {
			if opt.is_path {
				out.write_all(b" -F")?;
			}
		} else {
			out.write_all(b" -f -a \"")?;
			write_joined(out, opt.possible_values)?;
			out.write_all(b"\"")?;
		}
	}
	out.write_all(b" -d '")?;
	write_escaped(out, opt.help, "\\'", false)?;
	out.write_all(b"'\n")
}

#[inline(never)]
fn write_fish(out: &mut dyn io::Write) -> io::Result<()> {
	for opt in GLOBAL_OPTIONS {
		write_fish_opt(out, &[], opt)?;
	}
	out.write_all(
		b"complete -c mdt -n \"__fish_use_subcommand\" -s h -l help -d 'Print help'\n\
		  complete -c mdt -n \"__fish_use_subcommand\" -s V -l version -d 'Print version'\n",
	)?;
	for cmd in COMMANDS {
		write_parts(
			out,
			&[
				"complete -c mdt -n \"__fish_use_subcommand\" -f -a \"",
				cmd.name,
				"\" -d '",
			],
		)?;
		write_escaped(out, cmd.about, "\\'", false)?;
		out.write_all(b"'\n")?;
	}
	out.write_all(
		b"complete -c mdt -n \"__fish_use_subcommand\" -f -a \"help\" -d 'Print help'\n",
	)?;
	for cmd in COMMANDS {
		let cond = ["__fish_seen_subcommand_from ", cmd.name];
		for opt in cmd.options {
			write_fish_opt(out, &cond, opt)?;
		}
		if let Some(pos) = cmd.positional {
			write_parts(
				out,
				&[
					"complete -c mdt -n \"__fish_seen_subcommand_from ",
					cmd.name,
					"\" -f -a \"",
				],
			)?;
			write_joined(out, pos.possible_values)?;
			out.write_all(b"\"\n")?;
		}
		for sub in cmd.subcommands {
			write_parts(
				out,
				&[
					"complete -c mdt -n \"__fish_seen_subcommand_from ",
					cmd.name,
					"; and not __fish_seen_subcommand_from ",
					sub.name,
					"\" -f -a \"",
					sub.name,
					"\" -d '",
				],
			)?;
			write_escaped(out, sub.about, "\\'", false)?;
			out.write_all(b"'\n")?;
			let sub_cond = [
				"__fish_seen_subcommand_from ",
				cmd.name,
				"; and __fish_seen_subcommand_from ",
				sub.name,
			];
			for opt in sub.options {
				write_fish_opt(out, &sub_cond, opt)?;
			}
		}
		write_parts(
			out,
			&[
				"complete -c mdt -n \"__fish_seen_subcommand_from ",
				cmd.name,
				"\" -s h -l help -d 'Print help'\n",
			],
		)?;
	}
	Ok(())
}

const PS_HEADER: &[u8] = b"\
using namespace System.Management.Automation
using namespace System.Management.Automation.Language
Register-ArgumentCompleter -Native -CommandName 'mdt' -ScriptBlock {
    param($wordToComplete, $commandAst, $cursorPosition)
    $command = 'mdt'
    for ($i = 1; $i -lt $commandAst.CommandElements.Count; $i++) {
        $el = $commandAst.CommandElements[$i].ToString()
        if ($el.StartsWith('-')) { continue }
        if ($el -eq $wordToComplete) { break }
        $command = \"$command;$el\"
    }
    $completions = @(switch ($command) {
";
const PS_FOOTER: &[u8] =
	b"    })\n    $completions.Where{ $_.CompletionText -like \"$wordToComplete*\" }\n}\n";

const ELVISH_HEADER: &[u8] = b"\
use builtin; use str;
set edit:completion:arg-completer[mdt] = {|@words|
    fn spaces {|n| builtin:repeat $n ' ' | str:join '' }
    fn cand {|text desc| edit:complex-candidate $text &display=$text' '(spaces (- 14 (wcswidth $text)))$desc }
    var command = 'mdt'
    for word $words[1..-1] {
        if (str:has-prefix $word '-') { continue }
        set command = $command';'$word
    }
    var completions = [
";
const ELVISH_FOOTER: &[u8] =
	b"    ]\n    if (has-key $completions $command) { $completions[$command] }\n}\n";

#[inline(never)]
fn write_map_cand(
	out: &mut dyn io::Write,
	is_ps: bool,
	prefix: &str,
	text: &str,
	kind: &str,
	desc: &str,
) -> io::Result<()> {
	if is_ps {
		write_parts(
			out,
			&[
				"            [CompletionResult]::new('",
				prefix,
				text,
				"', '",
				prefix,
				text,
				"', [CompletionResultType]::",
				kind,
				", '",
			],
		)?;
		write_escaped(out, desc, "''", false)?;
		out.write_all(b"')\n")
	} else {
		write_parts(out, &["            cand ", prefix, text, " '"])?;
		write_escaped(out, desc, "''", false)?;
		out.write_all(b"'\n")
	}
}

fn write_map_opts(out: &mut dyn io::Write, is_ps: bool, options: &[OptSpec]) -> io::Result<()> {
	let mut short_buf = [0u8; 4];
	for opt in options {
		if let Some(short) = opt.short {
			write_map_cand(
				out,
				is_ps,
				"-",
				short.encode_utf8(&mut short_buf),
				"ParameterName",
				opt.help,
			)?;
		}
		write_map_cand(out, is_ps, "--", opt.long, "ParameterName", opt.help)?;
	}
	Ok(())
}

fn write_map_block(
	out: &mut dyn io::Write,
	is_ps: bool,
	key_parts: &[&str],
	cmd: Option<&CmdSpec>,
	sub: Option<&CmdSpec>,
) -> io::Result<()> {
	out.write_all(if is_ps { b"        '" } else { b"        &'" })?;
	write_parts(out, key_parts)?;
	out.write_all(if is_ps { b"' {\n" } else { b"'= {\n" })?;
	if let Some(active) = sub.or(cmd) {
		write_map_opts(out, is_ps, active.options)?;
	}
	write_map_opts(out, is_ps, GLOBAL_OPTIONS)?;
	write_map_cand(out, is_ps, "-", "h", "ParameterName", "Print help")?;
	write_map_cand(out, is_ps, "--", "help", "ParameterName", "Print help")?;
	match (cmd, sub) {
		(None, _) => {
			write_map_cand(out, is_ps, "-", "V", "ParameterName", "Print version")?;
			write_map_cand(
				out,
				is_ps,
				"--",
				"version",
				"ParameterName",
				"Print version",
			)?;
			for entry in COMMANDS {
				write_map_cand(out, is_ps, "", entry.name, "ParameterValue", entry.about)?;
			}
			write_map_cand(out, is_ps, "", "help", "ParameterValue", "Print help")?;
		}
		(Some(cmd), None) => {
			if let Some(pos) = cmd.positional {
				for val in pos.possible_values {
					write_map_cand(out, is_ps, "", val, "ParameterValue", pos.help)?;
				}
			}
			for entry in cmd.subcommands {
				write_map_cand(out, is_ps, "", entry.name, "ParameterValue", entry.about)?;
			}
		}
		(Some(_), Some(_)) => {}
	}
	out.write_all(if is_ps {
		b"            break\n        }\n"
	} else {
		b"        }\n"
	})
}

/// Shared generator for `PowerShell` (`is_ps = true`) and Elvish (`is_ps = false`).
#[inline(never)]
fn write_map_completions(out: &mut dyn io::Write, is_ps: bool) -> io::Result<()> {
	out.write_all(if is_ps { PS_HEADER } else { ELVISH_HEADER })?;
	write_map_block(out, is_ps, &["mdt"], None, None)?;
	for cmd in COMMANDS {
		write_map_block(out, is_ps, &["mdt;", cmd.name], Some(cmd), None)?;
		for sub in cmd.subcommands {
			write_map_block(
				out,
				is_ps,
				&["mdt;", cmd.name, ";", sub.name],
				Some(cmd),
				Some(sub),
			)?;
		}
	}
	out.write_all(if is_ps { PS_FOOTER } else { ELVISH_FOOTER })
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
