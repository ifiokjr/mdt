mod diagnostic;
mod diff;
mod hook;
mod skill;

#[cfg(test)]
mod __tests;

use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::process;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::Duration;
use std::time::SystemTime;

use mdt_cli::Assistant;
use mdt_cli::Commands;
use mdt_cli::HookCommand;
use mdt_cli::MdtCli;
use mdt_cli::OutputFormat;
use mdt_cli::OutputMode;
use mdt_cli::Shell;
use mdt_cli::generate_completions;
use mdt_core::BlockType;
use mdt_core::MdtConfig;
use mdt_core::MdtError;
use mdt_core::RemoteFetchOptions;
use mdt_core::TemplateWarning;
use mdt_core::UpdateScope;
use mdt_core::block_matches_pattern;
use mdt_core::check_project;
use mdt_core::compute_and_write_updates_with_sources;
use mdt_core::compute_updates;
use mdt_core::doctor::DoctorStatus;
use mdt_core::doctor::display_path;
use mdt_core::doctor::orphan_description;
use mdt_core::fetch_remote_namespaces;
use mdt_core::project::CheckScanOutcome;
use mdt_core::project::CleanCheckStamp;
use mdt_core::project::CleanUpdateStamp;
use mdt_core::project::ConsumerEntry;
use mdt_core::project::ProjectContext;
use mdt_core::project::ProjectDiagnostic;
use mdt_core::project::UpdateScanOutcome;
use mdt_core::project::ValidationOptions;
use mdt_core::project::normalize_lexically;
use mdt_core::project::record_clean_check_sig;
use mdt_core::project::record_clean_update;
use mdt_core::project::relative_display_path;
use mdt_core::project::resolve_root as resolve_root_path;
use mdt_core::project::scan_project_for_check;
use mdt_core::project::scan_project_for_list;
use mdt_core::project::scan_project_for_update;
use mdt_core::project::scan_project_for_update_checked;
use mdt_core::project::scan_project_with_config_and_remote_options;
use mdt_core::project::suggest_similar_provider_names;
use mdt_core::sort::sort_indices;
use serde_json::Map;
use serde_json::Value;

static NO_COLOR_FLAG: AtomicBool = AtomicBool::new(false);
static STDOUT_COLOR: OnceLock<bool> = OnceLock::new();
static STDERR_COLOR: OnceLock<bool> = OnceLock::new();

#[derive(Clone, Copy)]
enum ColorStream {
	Stdout,
	Stderr,
}

#[inline(never)]
fn color_enabled(stream: ColorStream) -> bool {
	if NO_COLOR_FLAG.load(Ordering::Relaxed) {
		return false;
	}
	match stream {
		ColorStream::Stdout => *STDOUT_COLOR.get_or_init(|| detect_color(ColorStream::Stdout)),
		ColorStream::Stderr => *STDERR_COLOR.get_or_init(|| detect_color(ColorStream::Stderr)),
	}
}

fn detect_color(stream: ColorStream) -> bool {
	use std::io::IsTerminal as _;

	if let Some(force) = std::env::var_os("CLICOLOR_FORCE") {
		return force != "0";
	}
	if std::env::var_os("NO_COLOR").is_some() {
		return false;
	}
	if std::env::var_os("CLICOLOR").as_deref() == Some(OsStr::new("0")) {
		return false;
	}
	if std::env::var_os("TERM").as_deref() == Some(OsStr::new("dumb")) {
		return false;
	}
	match stream {
		ColorStream::Stdout => std::io::stdout().is_terminal(),
		ColorStream::Stderr => std::io::stderr().is_terminal(),
	}
}

/// Zero-allocation ANSI style wrapper written directly through `Display`.
struct Styled<'a> {
	prefix: &'static str,
	suffix: &'static str,
	value: &'a str,
	enabled: bool,
}

impl fmt::Display for Styled<'_> {
	#[inline(never)]
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		if self.enabled {
			f.write_str(self.prefix)?;
			f.write_str(self.value)?;
			f.write_str(self.suffix)
		} else {
			f.write_str(self.value)
		}
	}
}

fn style_str<'a>(
	stream: ColorStream,
	prefix: &'static str,
	suffix: &'static str,
	value: &'a str,
) -> Styled<'a> {
	Styled {
		prefix,
		suffix,
		value,
		enabled: color_enabled(stream),
	}
}

/// Apply ANSI styles only when `enabled` is true.
fn paint<'a>(
	text: &'a str,
	prefix: &'static str,
	suffix: &'static str,
	enabled: bool,
) -> Styled<'a> {
	Styled {
		prefix,
		suffix,
		value: text,
		enabled,
	}
}

/// Apply ANSI styles only when the target stream supports color.
macro_rules! styled {
	(stdout, $text:expr,bold) => {
		style_str(ColorStream::Stdout, "\x1b[1m", "\x1b[0m", $text)
	};
	(stdout, $text:expr,red_bold) => {
		style_str(ColorStream::Stdout, "\x1b[1;31m", "\x1b[0m", $text)
	};
	(stdout, $text:expr,green_bold) => {
		style_str(ColorStream::Stdout, "\x1b[1;32m", "\x1b[0m", $text)
	};
	(stdout, $text:expr,yellow_bold) => {
		style_str(ColorStream::Stdout, "\x1b[1;33m", "\x1b[0m", $text)
	};
	(stderr, $text:expr,cyan) => {
		style_str(ColorStream::Stderr, "\x1b[36m", "\x1b[39m", $text)
	};
	(stderr, $text:expr,red_bold) => {
		style_str(ColorStream::Stderr, "\x1b[1;31m", "\x1b[0m", $text)
	};
	(stderr, $text:expr,yellow_bold) => {
		style_str(ColorStream::Stderr, "\x1b[1;33m", "\x1b[0m", $text)
	};
}

/// Lightweight builder for `serde_json::Value::Object` with non-generic
/// in-place setters, avoiding `serde_json::json!` monomorphization and
/// by-value `Map` copies across chained calls.
struct JsonObj(Map<String, Value>);

impl JsonObj {
	fn new() -> Self {
		Self(Map::new())
	}

	#[inline(never)]
	fn val(&mut self, key: &'static str, value: Value) -> &mut Self {
		self.0.insert(key.to_string(), value);
		self
	}

	#[inline(never)]
	fn str(&mut self, key: &'static str, value: &str) -> &mut Self {
		self.val(key, Value::String(value.to_string()))
	}

	#[inline(never)]
	fn string(&mut self, key: &'static str, value: String) -> &mut Self {
		self.val(key, Value::String(value))
	}

	#[inline(never)]
	fn bool(&mut self, key: &'static str, value: bool) -> &mut Self {
		self.val(key, Value::Bool(value))
	}

	#[inline(never)]
	fn usize(&mut self, key: &'static str, value: usize) -> &mut Self {
		self.val(key, Value::from(value))
	}

	#[inline(never)]
	fn null_or_str(&mut self, key: &'static str, value: Option<&str>) -> &mut Self {
		self.val(
			key,
			value.map_or(Value::Null, |v| Value::String(v.to_string())),
		)
	}

	#[inline(never)]
	fn null_or_usize(&mut self, key: &'static str, value: Option<usize>) -> &mut Self {
		self.val(key, value.map_or(Value::Null, Value::from))
	}

	#[inline(never)]
	fn strings(&mut self, key: &'static str, values: Vec<String>) -> &mut Self {
		let mut out = Vec::with_capacity(values.len());
		for value in values {
			out.push(Value::String(value));
		}
		self.val(key, Value::Array(out))
	}

	#[inline(never)]
	fn string_slice(&mut self, key: &'static str, values: &[String]) -> &mut Self {
		let mut out = Vec::with_capacity(values.len());
		for value in values {
			out.push(Value::String(value.clone()));
		}
		self.val(key, Value::Array(out))
	}

	#[inline(never)]
	fn str_slice(&mut self, key: &'static str, values: &[&str]) -> &mut Self {
		let mut out = Vec::with_capacity(values.len());
		for &value in values {
			out.push(Value::String(value.to_string()));
		}
		self.val(key, Value::Array(out))
	}

	#[inline(never)]
	fn values(&mut self, key: &'static str, values: Vec<Value>) -> &mut Self {
		self.val(key, Value::Array(values))
	}

	#[inline(never)]
	fn location(&mut self, file: &str, line: usize, column: usize) -> &mut Self {
		self.str("file", file)
			.usize("line", line)
			.usize("column", column)
	}

	#[inline(never)]
	fn rel_location(&mut self, file: &Path, root: &Path, line: usize, column: usize) -> &mut Self {
		self.string("file", relative_display_path(file, root))
			.usize("line", line)
			.usize("column", column)
	}

	fn build(self) -> Value {
		Value::Object(self.0)
	}
}

/// Print a compact JSON value via `serde_json::to_string`, avoiding pulling in
/// `fmt::Display for Value` (`WriterFormatter` + `to_writer` / `to_writer_pretty`).
#[inline(never)]
fn print_json_value(value: &Value) {
	if let Ok(json) = serde_json::to_string(value) {
		println!("{json}");
	}
}

/// Print a pretty JSON value via `serde_json::to_string_pretty`.
#[inline(never)]
fn print_json_pretty(value: &Value) {
	if let Ok(json) = serde_json::to_string_pretty(value) {
		println!("{json}");
	}
}

#[inline(never)]
fn format_location(file: &Path, line: usize, column: usize, root: &Path) -> String {
	format!("{}:{line}:{column}", relative_display_path(file, root))
}

fn main() {
	let args = MdtCli::parse();

	if args.no_color {
		NO_COLOR_FLAG.store(true, Ordering::Relaxed);
	}

	mdt_core::logging::init_env_logging("MDT_LOG", None);

	let root_info = match args.command {
		Commands::Init
		| Commands::Check { .. }
		| Commands::Update { .. }
		| Commands::Fetch { .. }
		| Commands::List { .. }
		| Commands::Info { .. }
		| Commands::Doctor { .. }
		| Commands::Hook { .. }
		| Commands::Mcp => Some(resolve_root(&args)),
		Commands::Assist { .. }
		| Commands::Skill { .. }
		| Commands::Completions { .. }
		| Commands::Lsp => None,
	};

	if matches!(
		args.command,
		Commands::Check { .. }
			| Commands::Update { .. }
			| Commands::Fetch { .. }
			| Commands::List { .. }
			| Commands::Info { .. }
			| Commands::Doctor { .. }
	) {
		if let Some((root, true)) = &root_info {
			eprintln!(
				"{} using the mdt project at {}",
				styled!(stderr, "note:", cyan),
				display_path(root)
			);
		}
	}

	let result = match validate_project_root(&args) {
		Err(error) => Err(error),
		Ok(()) => dispatch_command(&args, root_info.as_ref().map(|(r, _)| r.as_path())),
	};

	if let Err(e) = result {
		print_error(e);
		process::exit(2);
	}
}

#[inline(never)]
fn dispatch_command(args: &MdtCli, root: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
	let require_root = || root.unwrap_or_else(|| panic!("project root missing for command"));
	match &args.command {
		Commands::Init => run_init(args, require_root()),
		Commands::Check {
			diff,
			format,
			watch,
		} => run_check_with_root(args, require_root(), *diff, *format, *watch),
		Commands::Update {
			dry_run,
			watch,
			block,
			file,
			refresh,
			format,
		} => {
			run_update_with_root(
				args,
				require_root(),
				*dry_run,
				*watch,
				block,
				file,
				*refresh,
				*format,
			)
		}
		Commands::Fetch { frozen, format } => run_fetch(args, require_root(), *frozen, *format),
		Commands::List { namespace, format } => {
			run_list(args, require_root(), namespace.as_deref(), *format)
		}
		Commands::Info { format } => run_info(args, require_root(), *format),
		Commands::Doctor { format } => run_doctor(args, require_root(), *format),
		Commands::Assist { assistant, format } => {
			run_assist(*assistant, *format);
			Ok(())
		}
		Commands::Skill { reference, install } => run_skill(*reference, install.as_deref()),
		Commands::Completions { shell } => run_completions(*shell),
		Commands::Hook { command } => run_hook(require_root(), *command),
		Commands::Lsp => {
			run_lsp();
			Ok(())
		}
		Commands::Mcp => {
			run_mcp(require_root());
			Ok(())
		}
	}
}

#[inline(never)]
fn print_error(e: Box<dyn std::error::Error>) {
	// Render MdtError with diagnostic code, severity, and help text.
	match e.downcast::<MdtError>() {
		Ok(mdt_err) => {
			eprintln!(
				"{}",
				diagnostic::format_mdt_error(&mdt_err, color_enabled(ColorStream::Stderr))
			);
		}
		Err(e) => {
			eprintln!("{} {e}", styled!(stderr, "error:", red_bold));
		}
	}
}

#[inline(never)]
fn write_section(out: &mut String, title: &str) {
	use std::fmt::Write as _;

	let _ = writeln!(out);
	let _ = writeln!(out, "{}", styled!(stdout, title, bold));
}

/// The project root and whether it was discovered from an enclosing directory:
/// `--path` when given; otherwise the nearest directory, from the current one
/// up to the root of the enclosing git repository, that has an mdt config file,
/// so running from a subdirectory behaves like running from the project root.
/// The search never leaves the repository — a stray config in a parent
/// directory such as `$HOME` must not take over — and outside a git repository,
/// like `mdt init`, it uses the current directory.
#[inline(never)]
fn resolve_root(args: &MdtCli) -> (PathBuf, bool) {
	let root = resolve_root_path(args.path.as_deref());

	if args.path.is_some() || matches!(args.command, Commands::Init) {
		return (root, false);
	}

	let Some(repository) = root.ancestors().find(|dir| dir.join(".git").exists()) else {
		return (root, false);
	};

	match root
		.ancestors()
		.take_while(|dir| dir.starts_with(repository))
		.find(|dir| MdtConfig::resolve_path(dir).is_some())
	{
		Some(found) if found != root => (found.to_path_buf(), true),
		_ => (root, false),
	}
}

/// Reject a `--path` that is not an existing directory. A mistyped path used
/// to "pass" every check against an empty project (and create a stray
/// `.mdt/` cache there), which kept CI green. `mdt init` creates the
/// directory instead.
#[inline(never)]
fn validate_project_root(args: &MdtCli) -> Result<(), Box<dyn std::error::Error>> {
	let Some(path) = &args.path else {
		return Ok(());
	};

	if matches!(args.command, Commands::Init) || path.is_dir() {
		return Ok(());
	}
	let problem = if path.exists() {
		"is not a directory"
	} else {
		"does not exist"
	};

	Err(format!("project path `{}` {problem}", display_path(path)).into())
}

#[inline(never)]
fn write_field_args(out: &mut String, label: &str, value: fmt::Arguments<'_>) {
	use std::fmt::Write as _;

	let _ = writeln!(out, "{label:<28} {value}");
}

#[inline(never)]
fn write_field_str(out: &mut String, label: &str, value: &str) {
	use std::fmt::Write as _;

	let _ = writeln!(out, "{label:<28} {value}");
}

#[inline(never)]
fn write_field_num(out: &mut String, label: &str, value: u64) {
	use std::fmt::Write as _;

	let _ = writeln!(out, "{label:<28} {value}");
}

#[inline(never)]
fn run_init(args: &MdtCli, root: &Path) -> Result<(), Box<dyn std::error::Error>> {
	use mdt_core::init::ConfigOutcome;
	use mdt_core::init::GitignoreOutcome;
	use mdt_core::init::SampleOutcome;

	let report = mdt_core::init::init_project(root)
		.map_err(|error| format!("failed to initialize {}: {error}", display_path(root)))?;
	let rel = |path: &Path| relative_display_path(path, root);

	if args.path.is_some() {
		let verb = if report.created_root {
			"Created"
		} else {
			"Initializing"
		};

		println!("{verb} {}", display_path(root));
	}

	match &report.config {
		ConfigOutcome::Created(path) => println!("Created {}", rel(path)),
		ConfigOutcome::Exists(path) => println!("Using existing config {}", rel(path)),
		_ => {}
	}

	match &report.sample {
		SampleOutcome::CreatedWithReadme { template, readme }
		| SampleOutcome::CreatedWithoutConsumer { template, readme } => {
			println!(
				"Created {} with a sample `greeting` provider",
				rel(template)
			);
			if matches!(report.sample, SampleOutcome::CreatedWithReadme { .. }) {
				println!("Created {} with a synced `greeting` consumer", rel(readme));
			} else {
				println!("Left the existing {} unchanged", rel(readme));
			}
		}
		SampleOutcome::TemplateExists { template } => {
			println!("Template file already exists: {}", rel(template));
		}
		SampleOutcome::ProvidersExist { count } => {
			println!("Found {count} existing provider(s); skipped the sample template");
		}
		_ => {}
	}

	match &report.gitignore {
		GitignoreOutcome::Updated(path) | GitignoreOutcome::Created(path) => {
			println!("Added the `.mdt/` cache directory to {}", rel(path));
		}
		_ => {}
	}

	if let Some(enclosing) = &report.enclosing_project {
		eprintln!(
			"{} this is now a separate mdt project inside the one at {}, whose `mdt check` skips \
			 it; check it with `mdt check --path {}` too, or remove {} to keep one project",
			styled!(stderr, "warning:", yellow_bold),
			display_path(enclosing),
			display_path(root),
			match &report.config {
				ConfigOutcome::Created(path) => display_path(path),
				_ => "the new config".to_string(),
			}
		);
	}

	match &report.sample {
		SampleOutcome::CreatedWithReadme { template, readme } => {
			println!(
				"\nNext steps:\n  1. Open {} to see the synced sample block\n  2. Edit {}, then \
				 run `mdt update`\n  3. Run `mdt check` in CI to fail builds on stale docs",
				rel(readme),
				rel(template)
			);
		}
		SampleOutcome::CreatedWithoutConsumer { template, readme } => {
			println!(
				"\nNext steps:\n  1. Add a consumer to {}: <!-- {{=greeting}} --> <!-- \
				 {{/greeting}} -->\n  2. Run `mdt update` to fill it in (until then `mdt check` \
				 warns that `greeting` has no consumers)\n  3. Replace the sample in {} with your \
				 own providers",
				rel(readme),
				rel(template)
			);
		}
		_ => {}
	}

	Ok(())
}

fn validation_options(args: &MdtCli) -> ValidationOptions {
	ValidationOptions {
		ignore_unclosed_blocks: args.ignore_unclosed_blocks,
		ignore_unused_blocks: args.ignore_unused_blocks,
		ignore_invalid_names: args.ignore_invalid_names,
		ignore_invalid_transformers: args.ignore_invalid_transformers,
	}
}

fn remote_options_from_args(args: &MdtCli, refresh: bool) -> RemoteFetchOptions {
	RemoteFetchOptions {
		offline: args.offline,
		refresh,
		frozen: false,
	}
}

fn scan(args: &MdtCli, root: &Path) -> Result<ProjectContext, Box<dyn std::error::Error>> {
	scan_with_refresh(args, root, false)
}

fn scan_with_refresh(
	args: &MdtCli,
	root: &Path,
	refresh: bool,
) -> Result<ProjectContext, Box<dyn std::error::Error>> {
	let ctx =
		scan_project_with_config_and_remote_options(root, remote_options_from_args(args, refresh))?;
	print_verbose_scan(args, root, &ctx);
	Ok(ctx)
}

fn scan_for_list(args: &MdtCli, root: &Path) -> Result<ProjectContext, Box<dyn std::error::Error>> {
	let ctx = scan_project_for_list(root, remote_options_from_args(args, false))?;
	print_verbose_scan(args, root, &ctx);
	Ok(ctx)
}

#[inline(never)]
fn print_verbose_scan(args: &MdtCli, root: &Path, ctx: &ProjectContext) {
	if args.verbose {
		println!(
			"Scanned project: {} provider(s), {} consumer(s)",
			ctx.project.providers.len(),
			ctx.project.consumers.len()
		);

		if !ctx.project.providers.is_empty() {
			println!("  Providers:");
			let names: Vec<_> = ctx.project.providers.keys().collect();
			for idx in sort_indices(names.len(), &mut |a, b| names[a].cmp(names[b])) {
				let name = names[idx];
				let entry = &ctx.project.providers[name];
				println!("    @{name} ({})", relative_display_path(&entry.file, root));
			}
		}
	}
}

/// Diagnostics paired with their display-relative path, sorted in file and
/// line order so output is stable.
#[inline(never)]
fn sorted_diagnostics<'a>(
	ctx: &'a ProjectContext,
	root: &Path,
) -> Vec<(String, &'a ProjectDiagnostic)> {
	let list = &ctx.project.diagnostics;
	let mut rels = Vec::with_capacity(list.len());
	for diag in list {
		rels.push(relative_display_path(&diag.file, root));
	}
	let order = sort_indices(list.len(), &mut |a, b| {
		rels[a]
			.cmp(&rels[b])
			.then_with(|| list[a].line.cmp(&list[b].line))
			.then_with(|| list[a].column.cmp(&list[b].column))
	});
	let mut out = Vec::with_capacity(order.len());
	for i in order {
		out.push((std::mem::take(&mut rels[i]), &list[i]));
	}
	out
}

/// Sorted diagnostics visible under `options` (errors plus non-ignored warnings).
#[inline(never)]
fn visible_sorted_diagnostics<'a>(
	ctx: &'a ProjectContext,
	root: &Path,
	options: &ValidationOptions,
) -> Vec<(String, &'a ProjectDiagnostic)> {
	let mut out = Vec::new();
	for (rel, diag) in sorted_diagnostics(ctx, root) {
		if diag.is_error(options) || !diag.is_ignored(options) {
			out.push((rel, diag));
		}
	}
	out
}

/// Print scan diagnostics for text output: errors always, warnings unless an
/// `--ignore-*` flag silences them, and silenced ones only with `--verbose`.
/// Returns whether any diagnostic is an error.
#[inline(never)]
fn report_diagnostics(args: &MdtCli, ctx: &ProjectContext, root: &Path) -> bool {
	let options = validation_options(args);
	let mut has_errors = false;

	for (rel, diag) in sorted_diagnostics(ctx, root) {
		let is_error = diag.is_error(&options);
		has_errors |= is_error;

		if is_error || !diag.is_ignored(&options) || args.verbose {
			eprintln!(
				"{}",
				diagnostic::format_project_diagnostic(
					diag,
					&rel,
					is_error,
					color_enabled(ColorStream::Stderr)
				)
			);
		}
	}

	has_errors
}

/// Error returned once validation errors have been reported, so the process
/// exits with status 2 without repeating them.
fn validation_failed() -> Box<dyn std::error::Error> {
	"validation errors found; fix the errors above".into()
}

/// Consumer blocks whose name matches no provider, in file and line order.
#[inline(never)]
fn orphan_consumers(ctx: &ProjectContext) -> Vec<&ConsumerEntry> {
	let mut orphans = Vec::new();
	for consumer in &ctx.project.consumers {
		if consumer.block.r#type == BlockType::Consumer
			&& !ctx.project.providers.contains_key(&consumer.block.name)
		{
			orphans.push(consumer);
		}
	}
	let order = sort_indices(orphans.len(), &mut |a, b| {
		(&orphans[a].file, orphans[a].block.opening.start.line)
			.cmp(&(&orphans[b].file, orphans[b].block.opening.start.line))
	});
	let mut out = Vec::with_capacity(order.len());
	for i in order {
		out.push(orphans[i]);
	}
	out
}

/// Warn about consumers whose name matches no provider. `check` reports
/// these as failures instead.
#[inline(never)]
fn warn_orphans(ctx: &ProjectContext, root: &Path) -> usize {
	let orphans = orphan_consumers(ctx);
	let count = orphans.len();

	for consumer in orphans {
		let suggestions: Vec<String> = suggest_similar_provider_names(
			&consumer.block.name,
			ctx.project.providers.keys().map(String::as_str),
		)
		.into_iter()
		.map(str::to_string)
		.collect();
		let location = format_location(
			&consumer.file,
			consumer.block.opening.start.line,
			consumer.block.opening.start.column,
			root,
		);
		eprintln!(
			"{} {}",
			styled!(stderr, "warning:", yellow_bold),
			orphan_description(&consumer.block.name, &location, &suggestions)
		);
	}

	count
}

/// How a single `mdt check` run ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckStatus {
	/// Every consumer is linked and up to date.
	Clean,
	/// Stale, orphan, or unrenderable consumers (exit status 1).
	Failed,
	/// Validation errors stopped the check (exit status 2).
	Invalid,
}

#[cfg(test)]
fn run_check(
	args: &MdtCli,
	show_diff: bool,
	format: OutputFormat,
	watch: bool,
) -> Result<(), Box<dyn std::error::Error>> {
	let (root, _) = resolve_root(args);
	run_check_with_root(args, &root, show_diff, format, watch)
}

#[inline(never)]
fn run_check_with_root(
	args: &MdtCli,
	root: &Path,
	show_diff: bool,
	format: OutputFormat,
	watch: bool,
) -> Result<(), Box<dyn std::error::Error>> {
	let status = run_check_once(args, root, show_diff, format)?;

	if !watch {
		match status {
			CheckStatus::Clean => return Ok(()),
			CheckStatus::Failed => process::exit(1),
			CheckStatus::Invalid => process::exit(2),
		}
	}

	// Watch mode. Status messages go to stderr so `--format json` output on
	// stdout stays machine-readable.
	let (tx, mut rx) = mpsc::channel();

	// Keep the watcher guard alive for the lifetime of the loop.
	let _watcher = spawn_watcher(root, tx)?;

	watch_loop(&mut rx, "checking", || {
		run_check_once(args, root, show_diff, format).map(|_| ())
	});

	Ok(())
}

/// Run `rerun` after every watched change, until the watcher is dropped and
/// its sender closes. Status messages go to stderr so stdout stays
/// machine-readable for `--format json` and piped output.
fn watch_loop(
	rx: &mut mpsc::Receiver<()>,
	verb: &str,
	mut rerun: impl FnMut() -> Result<(), Box<dyn std::error::Error>>,
) {
	watch_loop_dyn(rx, verb, &mut rerun);
}

#[inline(never)]
fn watch_loop_dyn(
	rx: &mut mpsc::Receiver<()>,
	verb: &str,
	rerun: &mut dyn FnMut() -> Result<(), Box<dyn std::error::Error>>,
) {
	eprintln!("\nWatching for file changes... (press Ctrl+C to stop)");

	while rx.recv().is_ok() {
		// Debounce: drain additional events within 200ms.
		while rx.recv_timeout(Duration::from_millis(200)).is_ok() {}

		eprintln!("\nFile change detected, {verb}...");

		if let Err(e) = rerun() {
			eprintln!("{} {e}", styled!(stderr, "error:", red_bold));
		}
	}
}

const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(250);

type FileSnapshot = HashMap<PathBuf, (u64, SystemTime)>;

/// Guard for the background polling file watcher. Dropping it signals the
/// polling thread to stop.
struct PollingWatcher {
	stop: Arc<AtomicBool>,
}

impl Drop for PollingWatcher {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Relaxed);
	}
}

fn is_watcher_ignored_dir(name: &OsStr) -> bool {
	name.to_str().is_some_and(|s| {
		matches!(s, ".mdt" | ".git" | "target" | "node_modules")
			|| (s.starts_with('.') && !matches!(s, ".templates" | ".config" | ".github"))
	})
}

#[inline(never)]
fn snapshot_tree(root: &Path, out: &mut FileSnapshot) {
	out.clear();
	let mut stack = vec![root.to_path_buf()];

	while let Some(dir) = stack.pop() {
		let Ok(entries) = std::fs::read_dir(&dir) else {
			continue;
		};
		for entry in entries.flatten() {
			let Ok(file_type) = entry.file_type() else {
				continue;
			};
			let path = entry.path();
			if file_type.is_dir() {
				if !is_watcher_ignored_dir(&entry.file_name()) {
					stack.push(path);
				}
			} else if file_type.is_file() {
				if let Ok(meta) = entry.metadata() {
					let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
					out.insert(path, (meta.len(), mtime));
				}
			}
		}
	}
}

/// Build a cross-platform polling file watcher for `root` that signals `tx`
/// on file creations, modifications, and deletions.
///
/// Directories such as `<root>/.mdt/`, `.git/`, `target/`, and `node_modules/`
/// are ignored: every scan rewrites the index cache artifact inside `.mdt/`, so
/// watching it would cause an endless check/update loop in watch mode.
#[inline(never)]
fn spawn_watcher(root: &Path, tx: mpsc::Sender<()>) -> std::io::Result<PollingWatcher> {
	let stop = Arc::new(AtomicBool::new(false));
	let stop_flag = Arc::clone(&stop);
	let root = root.to_path_buf();

	let mut prev = FileSnapshot::new();
	snapshot_tree(&root, &mut prev);

	std::thread::Builder::new()
		.name("mdt-watch".to_string())
		.spawn(move || {
			let mut next = FileSnapshot::with_capacity(prev.len());
			while !stop_flag.load(Ordering::Relaxed) {
				std::thread::sleep(WATCH_POLL_INTERVAL);
				if stop_flag.load(Ordering::Relaxed) {
					break;
				}
				snapshot_tree(&root, &mut next);
				if next != prev {
					std::mem::swap(&mut prev, &mut next);
					if tx.send(()).is_err() {
						break;
					}
				}
			}
		})?;

	Ok(PollingWatcher { stop })
}

#[inline(never)]
fn diagnostic_json(diag: &ProjectDiagnostic, rel: &str, options: &ValidationOptions) -> Value {
	let mut obj = JsonObj::new();
	obj.str(
		"severity",
		if diag.is_error(options) {
			"error"
		} else {
			"warning"
		},
	)
	.str("code", diag.kind.code())
	.location(rel, diag.line, diag.column)
	.string("message", diag.message());
	obj.build()
}

#[inline(never)]
fn diagnostics_json(
	visible: &[(String, &ProjectDiagnostic)],
	options: &ValidationOptions,
) -> Vec<Value> {
	let mut out = Vec::with_capacity(visible.len());
	for (rel, diag) in visible {
		out.push(diagnostic_json(diag, rel, options));
	}
	out
}

#[inline(never)]
fn scan_error_diagnostic_json(error: &(dyn std::error::Error + 'static)) -> Value {
	let mut obj = JsonObj::new();
	obj.str("severity", "error")
		.string("code", error_code(error))
		.val("file", Value::Null)
		.val("line", Value::Null)
		.val("column", Value::Null)
		.string("message", error.to_string());
	obj.build()
}

#[inline(never)]
fn render_error_json(err: &mdt_core::RenderError, rel: &str) -> Value {
	let mut obj = JsonObj::new();
	obj.location(rel, err.line, err.column)
		.str("block", &err.block_name)
		.str("message", &err.message);
	obj.build()
}

#[inline(never)]
fn orphan_entry_json(
	file: &Path,
	root: &Path,
	block: &str,
	line: usize,
	column: usize,
	suggestions: &[String],
) -> Value {
	let mut obj = JsonObj::new();
	obj.rel_location(file, root, line, column)
		.str("block", block)
		.string_slice("suggestions", suggestions);
	obj.build()
}

#[inline(never)]
fn template_warning_json(
	warning: &TemplateWarning,
	location: Option<Location<'_>>,
	root: &Path,
) -> Value {
	let rel = relative_display_path(&warning.provider_file, root);
	let message = template_warning_message_with_rel(warning, &rel);
	let mut obj = JsonObj::new();
	obj.str("severity", "warning")
		.str("code", "mdt::undefined_variables")
		.string("file", rel)
		.null_or_usize("line", location.map(|(_, line, _)| line))
		.null_or_usize("column", location.map(|(_, _, column)| column))
		.string("message", message);
	obj.build()
}

#[inline(never)]
fn print_check_json(
	ok: bool,
	stale: Vec<Value>,
	stale_files: Vec<Value>,
	orphans: Vec<Value>,
	errors: Vec<Value>,
	diagnostics: Vec<Value>,
) {
	let mut obj = JsonObj::new();
	obj.bool("ok", ok)
		.values("stale", stale)
		.values("stale_files", stale_files)
		.values("orphans", orphans)
		.values("errors", errors)
		.values("diagnostics", diagnostics);
	print_json_value(&obj.build());
}

#[inline(never)]
fn print_check_json_empty(ok: bool, diagnostics: Vec<Value>) {
	print_check_json(
		ok,
		Vec::new(),
		Vec::new(),
		Vec::new(),
		Vec::new(),
		diagnostics,
	);
}

#[inline(never)]
fn print_check_passed() {
	println!(
		"{}",
		styled!(
			stdout,
			"Check passed: all consumer blocks are up to date.",
			green_bold
		)
	);
}

#[inline(never)]
fn report_check_json(
	ctx: &ProjectContext,
	result: &mdt_core::CheckResult,
	root: &Path,
	visible_diagnostics: &[(String, &ProjectDiagnostic)],
	options: &ValidationOptions,
) {
	let mut stale_entries = Vec::with_capacity(result.stale.len());
	for (rel, entry) in sorted_stale_entries_with_rel(result, root) {
		let mut obj = JsonObj::new();
		obj.location(&rel, entry.line, entry.column)
			.str("block", &entry.block_name);
		stale_entries.push(obj.build());
	}
	let mut stale_file_entries = Vec::with_capacity(result.stale_files.len());
	for (rel, _) in sorted_stale_files_with_rel(result, root) {
		let mut obj = JsonObj::new();
		obj.string("file", rel);
		stale_file_entries.push(obj.build());
	}
	let mut orphan_entries = Vec::with_capacity(result.orphans.len());
	for orphan in &result.orphans {
		orphan_entries.push(orphan_entry_json(
			&orphan.file,
			root,
			&orphan.block_name,
			orphan.line,
			orphan.column,
			&orphan.suggestions,
		));
	}
	let mut error_entries = Vec::with_capacity(result.render_errors.len());
	for (rel, err) in sorted_render_errors_with_rel(&result.render_errors, root) {
		error_entries.push(render_error_json(err, &rel));
	}
	let mut diagnostics = diagnostics_json(visible_diagnostics, options);
	for (warning, location) in template_warning_locations(&result.warnings, ctx) {
		diagnostics.push(template_warning_json(warning, location, root));
	}
	print_check_json(
		result.is_ok(),
		stale_entries,
		stale_file_entries,
		orphan_entries,
		error_entries,
		diagnostics,
	);
}

#[inline(never)]
fn report_check_github(
	ctx: &ProjectContext,
	result: &mdt_core::CheckResult,
	root: &Path,
	visible_diagnostics: &[(String, &ProjectDiagnostic)],
	options: &ValidationOptions,
) {
	let anchor = GithubAnchor::new(root);
	for (_, diag) in visible_diagnostics {
		print_github_diagnostic(diag, options, &anchor);
	}
	for (warning, location) in template_warning_locations(&result.warnings, ctx) {
		let rel = relative_display_path(&warning.provider_file, root);
		let message = template_warning_message_with_rel(warning, &rel);
		println!("{}", anchor.annotation("warning", location, &message));
	}
	for (_, err) in sorted_render_errors_with_rel(&result.render_errors, root) {
		let message = format!(
			"Template render failed for block `{}`: {}",
			err.block_name, err.message
		);
		println!(
			"{}",
			anchor.annotation("error", Some((&err.file, err.line, err.column)), &message)
		);
	}
	for orphan in &result.orphans {
		let location = format_location(&orphan.file, orphan.line, orphan.column, root);
		let message = orphan_description(&orphan.block_name, &location, &orphan.suggestions);
		println!(
			"{}",
			anchor.annotation(
				"error",
				Some((&orphan.file, orphan.line, orphan.column)),
				&message
			)
		);
	}
	for (_, entry) in sorted_stale_entries_with_rel(result, root) {
		let message = format!(
			"Consumer block `{}` is out of date; run `mdt update`",
			entry.block_name
		);
		println!(
			"{}",
			anchor.annotation(
				"error",
				Some((&entry.file, entry.line, entry.column)),
				&message
			)
		);
	}
	for (_, entry) in sorted_stale_files_with_rel(result, root) {
		println!(
			"{}",
			anchor.annotation(
				"error",
				Some((&entry.file, 1, 1)),
				"Formatter-normalized file output is out of date; run `mdt update`"
			)
		);
	}
	if result.is_ok() {
		println!("All consumer blocks are up to date.");
	} else {
		eprintln!("{}", check_summary(result));
	}
}

/// Run a single check and report how it ended.
#[inline(never)]
fn run_check_once(
	args: &MdtCli,
	root: &Path,
	show_diff: bool,
	format: OutputFormat,
) -> Result<CheckStatus, Box<dyn std::error::Error>> {
	let options = validation_options(args);

	let scan_res: Result<(ProjectContext, Option<CleanCheckStamp>), Box<dyn std::error::Error>> =
		if args.verbose {
			scan(args, root).map(|ctx| (ctx, None))
		} else {
			match scan_project_for_check(root, &options, remote_options_from_args(args, false)) {
				Ok(CheckScanOutcome::CleanHit) => {
					match format {
						OutputFormat::Json => print_check_json_empty(true, Vec::new()),
						OutputFormat::Github => {}
						OutputFormat::Text => print_check_passed(),
					}
					return Ok(CheckStatus::Clean);
				}
				Ok(CheckScanOutcome::Scanned {
					context,
					clean_check_stamp,
				}) => Ok((*context, clean_check_stamp)),
				Err(err) => Err(err.into()),
			}
		};

	let (ctx, clean_check_stamp) = match (scan_res, format) {
		(Ok(scanned), _) => scanned,
		(Err(error), OutputFormat::Text) => return Err(error),
		// Machine formats report scan failures (bad config, duplicate
		// providers, unreadable files) in their own shape instead of
		// leaving stdout empty.
		(Err(error), OutputFormat::Json) => {
			print_check_json_empty(false, vec![scan_error_diagnostic_json(error.as_ref())]);
			return Ok(CheckStatus::Invalid);
		}
		(Err(error), OutputFormat::Github) => {
			println!(
				"{}",
				github_unlocated_annotation("error", &error.to_string())
			);
			return Ok(CheckStatus::Invalid);
		}
	};

	let visible_diagnostics = match format {
		OutputFormat::Text => {
			if report_diagnostics(args, &ctx, root) {
				return Err(validation_failed());
			}
			Vec::new()
		}
		OutputFormat::Json | OutputFormat::Github => {
			let visible = visible_sorted_diagnostics(&ctx, root, &options);
			if visible.iter().any(|(_, diag)| diag.is_error(&options)) {
				if matches!(format, OutputFormat::Json) {
					print_check_json_empty(false, diagnostics_json(&visible, &options));
				} else {
					let anchor = GithubAnchor::new(root);
					for (_, diag) in &visible {
						print_github_diagnostic(diag, &options, &anchor);
					}
					eprintln!("Check aborted by validation errors.");
				}

				return Ok(CheckStatus::Invalid);
			}
			visible
		}
	};

	let result = check_project(&ctx)?;

	if result.is_ok() && result.warnings.is_empty() && result.orphans.is_empty() {
		record_clean_check_sig(root, &ctx, &options, clean_check_stamp);
	}

	// Always print template variable warnings (they don't affect exit code).
	if !result.warnings.is_empty() {
		print_template_warnings(&result.warnings, root);
	}

	match format {
		OutputFormat::Json => {
			report_check_json(&ctx, &result, root, &visible_diagnostics, &options);
		}
		OutputFormat::Github => {
			report_check_github(&ctx, &result, root, &visible_diagnostics, &options);
		}
		OutputFormat::Text => {
			if result.is_ok() {
				print_check_passed();
			} else {
				print_check_failure(&result, root, show_diff);
			}
		}
	}

	Ok(if result.is_ok() {
		CheckStatus::Clean
	} else {
		CheckStatus::Failed
	})
}

fn print_github_diagnostic(
	diag: &ProjectDiagnostic,
	options: &ValidationOptions,
	anchor: &GithubAnchor,
) {
	let level = if diag.is_error(options) {
		"error"
	} else {
		"warning"
	};

	println!(
		"{}",
		anchor.annotation(
			level,
			Some((&diag.file, diag.line, diag.column)),
			&diag.message()
		)
	);
}

/// A source location: file, 1-indexed line, and 1-indexed column.
type Location<'a> = (&'a Path, usize, usize);

fn escape_github_message(message: &str) -> String {
	message
		.replace('%', "%25")
		.replace('\r', "%0D")
		.replace('\n', "%0A")
}

fn github_unlocated_annotation(level: &str, message: &str) -> String {
	format!("::{level}::{}", escape_github_message(message))
}

/// Cached checkout root for `--format github` annotation paths so `canonicalize()`
/// and `.git` ancestor walks happen once per run instead of once per annotation.
struct GithubAnchor {
	raw_root: PathBuf,
	canonical_root: PathBuf,
	anchor: PathBuf,
	cwd: PathBuf,
	root_rel_to_anchor: Option<PathBuf>,
}

impl GithubAnchor {
	fn new(root: &Path) -> Self {
		let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
		let canonical_root = canonical(root);
		let git_root = canonical_root
			.ancestors()
			.find(|dir| dir.join(".git").exists())
			.map(Path::to_path_buf);
		let cwd = canonical(&std::env::current_dir().unwrap_or_default());
		let anchor = git_root.unwrap_or_else(|| cwd.clone());
		let root_rel_to_anchor = canonical_root
			.strip_prefix(&anchor)
			.ok()
			.map(Path::to_path_buf);

		Self {
			raw_root: root.to_path_buf(),
			canonical_root,
			anchor,
			cwd,
			root_rel_to_anchor,
		}
	}

	/// Format `file` relative to the enclosing git work tree (or working
	/// directory outside git) so GitHub Actions annotations match PR diffs.
	fn format_path(&self, file: &Path) -> String {
		if let Some(root_rel) = &self.root_rel_to_anchor {
			if let Ok(rel) = file
				.strip_prefix(&self.raw_root)
				.or_else(|_| file.strip_prefix(&self.canonical_root))
			{
				return if root_rel.as_os_str().is_empty() {
					display_path(rel)
				} else {
					display_path(root_rel.join(rel))
				};
			}
		}

		let canonical_file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
		if let Ok(rel) = canonical_file.strip_prefix(&self.anchor) {
			return display_path(rel);
		}
		if let Ok(rel) = canonical_file.strip_prefix(&self.cwd) {
			return display_path(rel);
		}
		display_path(&canonical_file)
	}

	/// Build a GitHub Actions workflow command, escaping newlines so multi-line
	/// errors remain on a single command line.
	fn annotation(&self, level: &str, location: Option<Location<'_>>, message: &str) -> String {
		let message = escape_github_message(message);
		let Some((file, line, column)) = location else {
			return format!("::{level}::{message}");
		};
		format!(
			"::{level} file={},line={line},col={column}::{message}",
			self.format_path(file)
		)
	}
}

/// The diagnostic code of an error, when it is one of mdt's.
fn error_code(error: &(dyn std::error::Error + 'static)) -> String {
	error.downcast_ref::<MdtError>().map_or_else(
		|| "mdt::error".to_string(),
		|error| error.code().to_string(),
	)
}

/// Each template warning with the location of its provider's opening tag.
fn template_warning_locations<'a>(
	warnings: &'a [TemplateWarning],
	ctx: &'a ProjectContext,
) -> Vec<(&'a TemplateWarning, Option<Location<'a>>)> {
	warnings
		.iter()
		.map(|warning| {
			let location = ctx
				.project
				.providers
				.get(&warning.block_name)
				.map(|provider| {
					(
						provider.file.as_path(),
						provider.block.opening.start.line,
						provider.block.opening.start.column,
					)
				});
			(warning, location)
		})
		.collect()
}

fn write_err_heading(
	err: &mut dyn std::io::Write,
	title: &str,
	color: &'static str,
	use_color: bool,
) {
	let _ = writeln!(err, "\n{}", paint(title, color, "\x1b[0m", use_color));
}

#[inline(never)]
fn print_check_failure(result: &mdt_core::CheckResult, root: &Path, show_diff: bool) {
	use std::io::Write as _;

	let stderr = std::io::stderr();
	let mut err = std::io::BufWriter::new(stderr.lock());
	let use_color = color_enabled(ColorStream::Stderr);
	let (tick_open, tick_close) = if use_color {
		("\x1b[33m`", "`\x1b[39m")
	} else {
		("`", "`")
	};

	let _ = writeln!(
		err,
		"{}",
		paint("Check failed.", "\x1b[1;31m", "\x1b[0m", use_color)
	);
	let counts = [
		("render errors:", result.render_errors.len()),
		("orphan consumers:", result.orphans.len()),
		("stale consumers:", result.stale.len()),
		("stale files:", result.stale_files.len()),
	];

	for (label, count) in counts {
		if count > 0 {
			let _ = writeln!(
				err,
				"  {} {}{count}{}",
				paint(label, "\x1b[1;33m", "\x1b[0m", use_color),
				if use_color { "\x1b[33m" } else { "" },
				if use_color { "\x1b[39m" } else { "" }
			);
		}
	}

	let sorted_errors = sorted_render_errors_with_rel(&result.render_errors, root);

	if !sorted_errors.is_empty() {
		write_err_heading(&mut err, "Render errors:", "\x1b[1;31m", use_color);

		for (rel, item) in sorted_errors {
			let _ = writeln!(
				err,
				"  block {tick_open}{}{tick_close} at {}:{}:{}: {}",
				item.block_name,
				paint(&rel, "\x1b[36m", "\x1b[39m", use_color),
				item.line,
				item.column,
				paint(&item.message, "\x1b[31m", "\x1b[39m", use_color)
			);
		}
	}

	if !result.orphans.is_empty() {
		write_err_heading(&mut err, "Orphan consumers:", "\x1b[1;33m", use_color);

		for orphan in &result.orphans {
			let location = format_location(&orphan.file, orphan.line, orphan.column, root);
			let _ = writeln!(
				err,
				"  {}",
				orphan_description(&orphan.block_name, &location, &orphan.suggestions)
			);
		}
	}

	let sorted_stale = sorted_stale_entries_with_rel(result, root);

	if !sorted_stale.is_empty() {
		write_err_heading(&mut err, "Stale consumers:", "\x1b[1;33m", use_color);

		for (rel, entry) in sorted_stale {
			let _ = writeln!(
				err,
				"  block {tick_open}{}{tick_close} at {}:{}:{}",
				entry.block_name,
				paint(&rel, "\x1b[36m", "\x1b[39m", use_color),
				entry.line,
				entry.column
			);

			if show_diff {
				write_diff(
					&mut err,
					&entry.current_content,
					&entry.expected_content,
					use_color,
				);
			}
		}
	}

	let sorted_stale_files = sorted_stale_files_with_rel(result, root);

	if !sorted_stale_files.is_empty() {
		write_err_heading(&mut err, "Stale files:", "\x1b[1;33m", use_color);

		for (rel, entry) in sorted_stale_files {
			let _ = writeln!(
				err,
				"  file {}",
				paint(&rel, "\x1b[36m", "\x1b[39m", use_color)
			);

			if show_diff {
				write_diff(
					&mut err,
					&entry.current_content,
					&entry.expected_content,
					use_color,
				);
			}
		}
	}

	let _ = writeln!(err, "\n{}", check_summary(result));
	let _ = err.flush();
}

/// Summarize a failed check and say how to fix each kind of failure.
#[inline(never)]
fn check_summary(result: &mdt_core::CheckResult) -> String {
	let mut problems = Vec::new();
	let mut fixes = Vec::new();

	if !result.render_errors.is_empty() {
		problems.push(format!("{} render error(s)", result.render_errors.len()));
		fixes.push("fix the provider templates named above");
	}

	if !result.orphans.is_empty() {
		problems.push(format!(
			"{} consumer block(s) have no provider",
			result.orphans.len()
		));
		fixes.push("rename those consumers or define the providers in `*.t.md` files");
	}

	let stale = result.stale.len() + result.stale_files.len();

	if stale > 0 {
		if !result.stale.is_empty() {
			problems.push(format!(
				"{} consumer block(s) are out of date",
				result.stale.len()
			));
		}

		if !result.stale_files.is_empty() {
			problems.push(format!(
				"{} formatter-normalized file(s) are out of date",
				result.stale_files.len()
			));
		}

		fixes.push("run `mdt update`");
	}

	let mut fix_text = fixes.join(", then ");

	if let Some(first) = fix_text.get(..1) {
		fix_text = first.to_uppercase() + &fix_text[1..];
	}

	format!("{}. {fix_text}.", problems.join(" and "))
}

#[inline(never)]
fn sorted_stale_entries_with_rel<'a>(
	result: &'a mdt_core::CheckResult,
	root: &Path,
) -> Vec<(String, &'a mdt_core::StaleEntry)> {
	let list = &result.stale;
	let mut rels = Vec::with_capacity(list.len());
	for entry in list {
		rels.push(relative_display_path(&entry.file, root));
	}
	let order = sort_indices(list.len(), &mut |a, b| {
		rels[a]
			.cmp(&rels[b])
			.then_with(|| list[a].line.cmp(&list[b].line))
			.then_with(|| list[a].column.cmp(&list[b].column))
			.then_with(|| list[a].block_name.cmp(&list[b].block_name))
	});
	let mut out = Vec::with_capacity(order.len());
	for i in order {
		out.push((std::mem::take(&mut rels[i]), &list[i]));
	}
	out
}

#[inline(never)]
fn sorted_stale_files_with_rel<'a>(
	result: &'a mdt_core::CheckResult,
	root: &Path,
) -> Vec<(String, &'a mdt_core::StaleFileEntry)> {
	let list = &result.stale_files;
	let mut rels = Vec::with_capacity(list.len());
	for entry in list {
		rels.push(relative_display_path(&entry.file, root));
	}
	let order = sort_indices(list.len(), &mut |a, b| rels[a].cmp(&rels[b]));
	let mut out = Vec::with_capacity(order.len());
	for i in order {
		out.push((std::mem::take(&mut rels[i]), &list[i]));
	}
	out
}

#[inline(never)]
fn sorted_render_errors_with_rel<'a>(
	errors: &'a [mdt_core::RenderError],
	root: &Path,
) -> Vec<(String, &'a mdt_core::RenderError)> {
	let mut rels = Vec::with_capacity(errors.len());
	for err in errors {
		rels.push(relative_display_path(&err.file, root));
	}
	let order = sort_indices(errors.len(), &mut |a, b| {
		rels[a]
			.cmp(&rels[b])
			.then_with(|| errors[a].line.cmp(&errors[b].line))
			.then_with(|| errors[a].column.cmp(&errors[b].column))
			.then_with(|| errors[a].block_name.cmp(&errors[b].block_name))
	});
	let mut out = Vec::with_capacity(order.len());
	for i in order {
		out.push((std::mem::take(&mut rels[i]), &errors[i]));
	}
	out
}

/// How a single `mdt update` run ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateStatus {
	/// Every linked consumer was updated (or already current).
	Clean,
	/// Some consumers were skipped because their provider failed to render
	/// (exit status 1).
	PartialFailure,
	/// Validation or config errors stopped the update (exit status 2).
	Invalid,
}

#[cfg(test)]
fn run_update(
	args: &MdtCli,
	dry_run: bool,
	watch: bool,
	blocks: &[String],
	files: &[PathBuf],
	format: OutputMode,
) -> Result<(), Box<dyn std::error::Error>> {
	let (root, _) = resolve_root(args);
	run_update_with_root(args, &root, dry_run, watch, blocks, files, false, format)
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn run_update_with_root(
	args: &MdtCli,
	root: &Path,
	dry_run: bool,
	watch: bool,
	blocks: &[String],
	files: &[PathBuf],
	refresh: bool,
	format: OutputMode,
) -> Result<(), Box<dyn std::error::Error>> {
	let status = run_update_once(args, root, dry_run, blocks, files, refresh, format)?;

	if !watch {
		match status {
			UpdateStatus::Clean => return Ok(()),
			UpdateStatus::PartialFailure => process::exit(1),
			UpdateStatus::Invalid => process::exit(2),
		}
	}

	// Watch mode. Status messages go to stderr so update output on stdout
	// stays machine-readable, matching `check --watch`.
	let (tx, mut rx) = mpsc::channel();

	// Keep the watcher guard alive for the lifetime of the loop.
	let _watcher = spawn_watcher(root, tx)?;

	watch_loop(&mut rx, "updating", || {
		run_update_once(args, root, false, blocks, files, false, format).map(|_| ())
	});

	Ok(())
}

/// Resolve `--block` and `--file` arguments into an [`UpdateScope`] against the
/// scanned project. File paths resolve against the current directory and must
/// stay inside the project root and match a scanned file with consumers.
#[inline(never)]
fn resolve_update_scope(
	ctx: &ProjectContext,
	root: &Path,
	blocks: &[String],
	files: &[PathBuf],
) -> Result<UpdateScope, Box<dyn std::error::Error>> {
	let mut scoped_files: Option<HashSet<PathBuf>> = None;

	if !files.is_empty() {
		let mut scanned: HashSet<&Path> = HashSet::with_capacity(ctx.project.consumers.len());
		for consumer in &ctx.project.consumers {
			scanned.insert(consumer.file.as_path());
		}
		let mut resolved: HashSet<PathBuf> = HashSet::new();

		for file in files {
			let absolute = normalize_lexically(&std::path::absolute(file)?);

			if !absolute.starts_with(root) {
				return Err(format!(
					"file `{}` is outside the project root {}",
					display_path(file),
					display_path(root)
				)
				.into());
			}

			if !scanned.contains(absolute.as_path()) {
				return Err(format!(
					"no scanned file with consumer blocks matches `{}`; run `mdt list` to see \
					 every consumer file",
					display_path(file)
				)
				.into());
			}

			resolved.insert(absolute);
		}

		scoped_files = Some(resolved);
	}

	let mut scope = UpdateScope::all();

	if !blocks.is_empty() {
		scope = scope.with_blocks(blocks.iter().cloned());
	}

	if let Some(files) = scoped_files {
		scope = scope.with_files(files);
	}

	Ok(scope)
}

/// Describe the scope for the `scoped to ...` line, or `None` when the update
/// covers every consumer.
#[inline(never)]
fn describe_update_scope(root: &Path, blocks: &[String], files: &[PathBuf]) -> Option<String> {
	let mut parts = Vec::new();

	if !blocks.is_empty() {
		let mut names: Vec<&str> = Vec::new();
		for name in blocks {
			if !names.contains(&name.as_str()) {
				names.push(name);
			}
		}
		parts.push(format!("{} block(s): {}", names.len(), names.join(", ")));
	}

	if !files.is_empty() {
		let mut paths: Vec<String> = Vec::new();
		for file in files {
			let display = relative_display_path(file, root);
			if !paths.contains(&display) {
				paths.push(display);
			}
		}
		parts.push(format!("{} file(s): {}", paths.len(), paths.join(", ")));
	}

	(!parts.is_empty()).then(|| parts.join("; "))
}

/// Orphan consumer blocks (consumers whose name matches no provider) with
/// did-you-mean suggestions, as JSON entries.
#[inline(never)]
fn orphan_json_entries(ctx: &ProjectContext, root: &Path) -> Vec<Value> {
	let orphans = orphan_consumers(ctx);
	let mut out = Vec::with_capacity(orphans.len());
	for consumer in orphans {
		let suggestions: Vec<String> = suggest_similar_provider_names(
			&consumer.block.name,
			ctx.project.providers.keys().map(String::as_str),
		)
		.into_iter()
		.map(str::to_string)
		.collect();
		out.push(orphan_entry_json(
			&consumer.file,
			root,
			&consumer.block.name,
			consumer.block.opening.start.line,
			consumer.block.opening.start.column,
			&suggestions,
		));
	}
	out
}

#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn print_update_json(
	ok: bool,
	dry_run: bool,
	updated_blocks: usize,
	updated_files: Vec<String>,
	errors: Vec<Value>,
	orphans: Vec<Value>,
	warnings: Vec<Value>,
	diagnostics: Vec<Value>,
) {
	let mut obj = JsonObj::new();
	obj.bool("ok", ok)
		.bool("dry_run", dry_run)
		.usize("updated_blocks", updated_blocks)
		.strings("updated_files", updated_files)
		.values("errors", errors)
		.values("orphans", orphans)
		.values("warnings", warnings)
		.values("diagnostics", diagnostics);
	print_json_value(&obj.build());
}

#[inline(never)]
fn print_update_json_error(dry_run: bool, orphans: Vec<Value>, diagnostics: Vec<Value>) {
	print_update_json(
		false,
		dry_run,
		0,
		Vec::new(),
		Vec::new(),
		orphans,
		Vec::new(),
		diagnostics,
	);
}

#[inline(never)]
fn print_sorted_relative_paths(paths: &[PathBuf], root: &Path) {
	for idx in sort_indices(paths.len(), &mut |a, b| paths[a].cmp(&paths[b])) {
		println!("  {}", relative_display_path(&paths[idx], root));
	}
}

type UpdateScanOutput = (
	ProjectContext,
	HashMap<PathBuf, mdt_core::RetainedFile>,
	Option<CleanUpdateStamp>,
);

#[inline(never)]
fn scan_for_update_run(
	args: &MdtCli,
	root: &Path,
	dry_run: bool,
	refresh: bool,
) -> Result<UpdateScanOutput, Box<dyn std::error::Error>> {
	if dry_run {
		scan_with_refresh(args, root, refresh).map(|ctx| (ctx, HashMap::new(), None))
	} else {
		let (ctx, retained) =
			scan_project_for_update(root, remote_options_from_args(args, refresh))?;
		print_verbose_scan(args, root, &ctx);
		Ok((ctx, retained, None))
	}
}

#[inline(never)]
fn print_update_text(
	args: &MdtCli,
	root: &Path,
	dry_run: bool,
	scoped: bool,
	orphan_count: usize,
	summary: &mdt_core::UpdateSummary,
	render_errors: &[(String, &mdt_core::RenderError)],
) {
	for (rel, err) in render_errors {
		eprintln!(
			"{} block `{}` at {rel}:{}:{} was not updated: {}",
			styled!(stderr, "error:", red_bold),
			err.block_name,
			err.line,
			err.column,
			err.message
		);
	}

	if summary.updated_paths.is_empty() {
		if render_errors.is_empty() {
			let linked = if orphan_count > 0 { "linked " } else { "" };
			let in_scope = if scoped { "in-scope " } else { "" };
			println!("All {linked}{in_scope}consumer blocks are already up to date.");
		}
		return;
	}

	let prefix = if dry_run { "Dry run: would " } else { "" };
	let punct = if dry_run { ':' } else { '.' };
	let files = summary.updated_paths.len();
	if summary.updated_count == 0 {
		let verb = if dry_run { "normalize" } else { "Normalized" };
		println!("{prefix}{verb} {files} file(s) via formatter integration{punct}");
	} else {
		let verb = if dry_run { "update" } else { "Updated" };
		println!(
			"{prefix}{verb} {} block(s) in {files} file(s){punct}",
			summary.updated_count
		);
	}

	if dry_run || args.verbose {
		print_sorted_relative_paths(&summary.updated_paths, root);
	}
}

/// Run a single update. Returns [`UpdateStatus::PartialFailure`] when some
/// consumers could not be updated because their provider failed to render.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn run_update_once(
	args: &MdtCli,
	root: &Path,
	dry_run: bool,
	blocks: &[String],
	files: &[PathBuf],
	refresh: bool,
	format: OutputMode,
) -> Result<UpdateStatus, Box<dyn std::error::Error>> {
	let options = validation_options(args);
	let scoped = !blocks.is_empty() || !files.is_empty();

	let scan_res: Result<UpdateScanOutput, Box<dyn std::error::Error>> =
		if !scoped && !args.verbose && !refresh {
			match scan_project_for_update_checked(
				root,
				&options,
				remote_options_from_args(args, false),
				!dry_run,
			) {
				Ok(UpdateScanOutcome::CleanHit) => {
					match format {
						OutputMode::Text => {
							println!("All consumer blocks are already up to date.");
						}
						OutputMode::Json => {
							print_update_json(
								true,
								dry_run,
								0,
								Vec::new(),
								Vec::new(),
								Vec::new(),
								Vec::new(),
								Vec::new(),
							);
						}
					}
					return Ok(UpdateStatus::Clean);
				}
				Ok(UpdateScanOutcome::Scanned {
					context,
					retained,
					clean_update_stamp,
				}) => Ok((*context, retained, clean_update_stamp)),
				Err(err) => Err(err.into()),
			}
		} else {
			scan_for_update_run(args, root, dry_run, refresh)
		};

	let (ctx, retained, clean_update_stamp) = match (scan_res, format) {
		(Ok(triple), _) => triple,
		(Err(error), OutputMode::Text) => return Err(error),
		// Machine output reports scan failures (bad config, duplicate
		// providers, unreadable files) in its own shape instead of leaving
		// stdout empty.
		(Err(error), OutputMode::Json) => {
			print_update_json_error(
				dry_run,
				Vec::new(),
				vec![scan_error_diagnostic_json(error.as_ref())],
			);
			return Ok(UpdateStatus::Invalid);
		}
	};

	let visible_diagnostics = match format {
		OutputMode::Text => {
			if report_diagnostics(args, &ctx, root) {
				return Err(validation_failed());
			}
			Vec::new()
		}
		OutputMode::Json => {
			let visible = visible_sorted_diagnostics(&ctx, root, &options);
			if visible.iter().any(|(_, diag)| diag.is_error(&options)) {
				print_update_json_error(
					dry_run,
					orphan_json_entries(&ctx, root),
					diagnostics_json(&visible, &options),
				);
				return Ok(UpdateStatus::Invalid);
			}
			visible
		}
	};

	let scope = resolve_update_scope(&ctx, root, blocks, files)?;

	let orphan_count = if matches!(format, OutputMode::Text) {
		if let Some(description) = describe_update_scope(root, blocks, files) {
			println!("scoped to {description}");
		}

		warn_orphans(&ctx, root)
	} else {
		0
	};
	let summary = if dry_run {
		compute_updates(&ctx, &scope)?.into()
	} else {
		compute_and_write_updates_with_sources(&ctx, &scope, &retained)?
	};

	let render_errors = sorted_render_errors_with_rel(&summary.render_errors, root);

	if matches!(format, OutputMode::Text) {
		// Print template variable warnings (they don't prevent updates).
		if !summary.warnings.is_empty() {
			print_template_warnings(&summary.warnings, root);
		}
		print_update_text(
			args,
			root,
			dry_run,
			scoped,
			orphan_count,
			&summary,
			&render_errors,
		);
	} else {
		report_update_json(
			&ctx,
			root,
			dry_run,
			&summary,
			&render_errors,
			&visible_diagnostics,
			&options,
		);
	}

	let status = if render_errors.is_empty() {
		UpdateStatus::Clean
	} else {
		UpdateStatus::PartialFailure
	};

	if summary.updated_paths.is_empty()
		&& summary.render_errors.is_empty()
		&& summary.warnings.is_empty()
	{
		drop(render_errors);
		drop(visible_diagnostics);
		record_clean_update(root, ctx, &options, clean_update_stamp);
	}

	Ok(status)
}

#[inline(never)]
fn report_update_json(
	ctx: &ProjectContext,
	root: &Path,
	dry_run: bool,
	summary: &mdt_core::UpdateSummary,
	render_errors: &[(String, &mdt_core::RenderError)],
	visible_diagnostics: &[(String, &ProjectDiagnostic)],
	options: &ValidationOptions,
) {
	let mut rels = Vec::with_capacity(summary.updated_paths.len());
	for path in &summary.updated_paths {
		rels.push(relative_display_path(path, root));
	}
	let order = sort_indices(rels.len(), &mut |a, b| rels[a].cmp(&rels[b]));
	let mut updated_files = Vec::with_capacity(order.len());
	for i in order {
		updated_files.push(std::mem::take(&mut rels[i]));
	}
	let warning_locs = template_warning_locations(&summary.warnings, ctx);
	let mut warnings = Vec::with_capacity(warning_locs.len());
	for (warning, location) in warning_locs {
		warnings.push(template_warning_json(warning, location, root));
	}
	let mut error_entries = Vec::with_capacity(render_errors.len());
	for (rel, err) in render_errors {
		error_entries.push(render_error_json(err, rel));
	}
	print_update_json(
		render_errors.is_empty(),
		dry_run,
		summary.updated_count,
		updated_files,
		error_entries,
		orphan_json_entries(ctx, root),
		warnings,
		diagnostics_json(visible_diagnostics, options),
	);
}

#[inline(never)]
fn run_fetch(
	args: &MdtCli,
	root: &Path,
	frozen: bool,
	format: OutputMode,
) -> Result<(), Box<dyn std::error::Error>> {
	let options = RemoteFetchOptions {
		offline: args.offline,
		refresh: !args.offline && !frozen,
		frozen,
	};
	let report = fetch_remote_namespaces(root, options)?;

	match format {
		OutputMode::Json => {
			println!("{}", report.to_json_pretty());
		}
		OutputMode::Text => {
			if report.namespaces.is_empty() {
				println!("No remote template namespaces configured.");
				return Ok(());
			}
			for entry in &report.namespaces {
				let status = if entry.from_cache {
					"cached"
				} else {
					"fetched"
				};
				let pin = entry
					.resolved_rev
					.as_deref()
					.map(|r| format!(" @{}", &r[..r.len().min(12)]))
					.or_else(|| {
						entry
							.sha256
							.as_deref()
							.map(|s| format!(" sha256:{}", &s[..s.len().min(12)]))
					})
					.unwrap_or_default();
				println!(
					"  {} [{}] {}{} ({})",
					styled!(stdout, &entry.namespace, bold),
					entry.kind,
					entry.source,
					pin,
					status
				);
			}
			if report.lockfile_updated {
				if let Some(lockfile) = &report.lockfile_path {
					println!("Updated {lockfile}.");
				}
			}
		}
	}

	Ok(())
}

fn count_consumers_by_name(ctx: &ProjectContext) -> HashMap<&str, usize> {
	let mut counts: HashMap<&str, usize> = HashMap::new();
	for consumer in &ctx.project.consumers {
		if consumer.block.r#type == BlockType::Consumer {
			*counts.entry(consumer.block.name.as_str()).or_default() += 1;
		}
	}
	counts
}

fn consumer_display_meta(
	ctx: &ProjectContext,
	consumer: &ConsumerEntry,
) -> (&'static str, &'static str, &'static str) {
	match consumer.block.r#type {
		BlockType::Consumer => {
			let status = if ctx.project.providers.contains_key(&consumer.block.name) {
				"linked"
			} else {
				"orphan"
			};
			("consumer", "=", status)
		}
		BlockType::Inline => ("inline", "~", "inline"),
		BlockType::Provider => ("provider", "@", "provider"),
		_ => ("unknown", "?", "unknown"),
	}
}

#[inline(never)]
fn run_list_json(
	args: &MdtCli,
	root: &Path,
	ctx: &ProjectContext,
	provider_names: &[&String],
	filter_pattern: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
	let options = validation_options(args);
	let visible = visible_sorted_diagnostics(ctx, root, &options);
	let has_errors = visible.iter().any(|(_, diag)| diag.is_error(&options));
	let diagnostics = diagnostics_json(&visible, &options);
	let consumer_counts = count_consumers_by_name(ctx);

	let mut providers = Vec::with_capacity(provider_names.len());
	for name in provider_names {
		let entry = &ctx.project.providers[*name];
		let mut obj = JsonObj::new();
		obj.str("name", name)
			.rel_location(
				&entry.file,
				root,
				entry.block.opening.start.line,
				entry.block.opening.start.column,
			)
			.usize(
				"consumers",
				consumer_counts.get(name.as_str()).copied().unwrap_or(0),
			);
		if let Some(ns) = &entry.namespace {
			obj.str("namespace", ns);
		}
		if entry.origin != mdt_core::TemplateOrigin::Local {
			obj.str("origin", entry.origin.as_str());
		}
		providers.push(obj.build());
	}

	let mut consumers = Vec::new();
	for consumer in &ctx.project.consumers {
		if filter_pattern
			.is_some_and(|pattern| !block_matches_pattern(&consumer.block.name, pattern))
		{
			continue;
		}
		let (kind, _, status) = consumer_display_meta(ctx, consumer);
		let mut transformers = Vec::with_capacity(consumer.block.transformers.len());
		for transformer in &consumer.block.transformers {
			transformers.push(TransformerDisplay(transformer).to_string());
		}
		let mut obj = JsonObj::new();
		obj.str("name", &consumer.block.name)
			.rel_location(
				&consumer.file,
				root,
				consumer.block.opening.start.line,
				consumer.block.opening.start.column,
			)
			.str("type", kind)
			.str("status", status)
			.strings("transformers", transformers);
		consumers.push(obj.build());
	}

	let mut summary = JsonObj::new();
	summary
		.usize("providers", providers.len())
		.usize("consumers", consumers.len());
	let mut output = JsonObj::new();
	output
		.values("providers", providers)
		.values("consumers", consumers)
		.val("summary", summary.build())
		.values("diagnostics", diagnostics);
	print_json_value(&output.build());

	if has_errors {
		return Err(validation_failed());
	}

	Ok(())
}

#[inline(never)]
fn write_list_text(
	ctx: &ProjectContext,
	root: &Path,
	provider_names: &[&String],
	filtered_consumers: &[&ConsumerEntry],
) -> std::io::Result<()> {
	use std::io::Write as _;

	let stdout = std::io::stdout();
	let mut out = std::io::BufWriter::new(stdout.lock());

	if provider_names.is_empty() && filtered_consumers.is_empty() {
		writeln!(out, "No provider or consumer blocks found.")?;
		return out.flush();
	}

	// Providers
	if !provider_names.is_empty() {
		writeln!(out, "{}", styled!(stdout, "Providers:", bold))?;
		let consumer_counts = count_consumers_by_name(ctx);

		for name in provider_names {
			let entry = &ctx.project.providers[*name];
			let rel = relative_display_path(&entry.file, root);
			let line = entry.block.opening.start.line;
			let consumer_count = consumer_counts.get(name.as_str()).copied().unwrap_or(0);
			writeln!(out, "  @{name} {rel}:{line} ({consumer_count} consumer(s))")?;
		}
	}

	// Consumers
	if !filtered_consumers.is_empty() {
		if !provider_names.is_empty() {
			writeln!(out)?;
		}

		writeln!(out, "{}", styled!(stdout, "Consumers:", bold))?;

		let mut last_file: Option<(&Path, String)> = None;

		for consumer in filtered_consumers {
			let rel = match &last_file {
				Some((prev_path, prev_rel)) if *prev_path == consumer.file.as_path() => {
					prev_rel.as_str()
				}
				_ => {
					let computed = relative_display_path(&consumer.file, root);
					last_file = Some((consumer.file.as_path(), computed));
					last_file.as_ref().map_or("", |(_, path)| path.as_str())
				}
			};

			let (_, sigil, status) = consumer_display_meta(ctx, consumer);
			write!(
				out,
				"  {sigil}{} {rel}:{}",
				consumer.block.name, consumer.block.opening.start.line
			)?;
			for (idx, transformer) in consumer.block.transformers.iter().enumerate() {
				out.write_all(if idx == 0 { b" |" } else { b"|" })?;
				write!(out, "{}", TransformerDisplay(transformer))?;
			}
			writeln!(out, " [{status}]")?;
		}
	}

	// Summary
	writeln!(
		out,
		"\n{} provider(s), {} consumer(s)",
		provider_names.len(),
		filtered_consumers.len()
	)?;
	out.flush()
}

/// List every block. Validation errors are reported but never hide the
/// listing — it is the tool for diagnosing them — and still exit with
/// status 2 afterwards.
#[inline(never)]
fn run_list(
	args: &MdtCli,
	root: &Path,
	namespace_filter: Option<&str>,
	format: OutputMode,
) -> Result<(), Box<dyn std::error::Error>> {
	let ctx = scan_for_list(args, root)?;

	let filter_pattern = namespace_filter.map(|ns| format!("{ns}.*"));
	let matches_ns = |name: &str| {
		filter_pattern
			.as_deref()
			.is_none_or(|pattern| block_matches_pattern(name, pattern))
	};

	let mut raw_names = Vec::new();
	for name in ctx.project.providers.keys() {
		if matches_ns(name) {
			raw_names.push(name);
		}
	}
	let order = sort_indices(raw_names.len(), &mut |a, b| raw_names[a].cmp(raw_names[b]));
	let mut provider_names = Vec::with_capacity(order.len());
	for i in order {
		provider_names.push(raw_names[i]);
	}

	if matches!(format, OutputMode::Json) {
		return run_list_json(args, root, &ctx, &provider_names, filter_pattern.as_deref());
	}

	let has_errors = report_diagnostics(args, &ctx, root);
	let mut filtered_consumers = Vec::new();
	for consumer in &ctx.project.consumers {
		if matches_ns(&consumer.block.name) {
			filtered_consumers.push(consumer);
		}
	}

	write_list_text(&ctx, root, &provider_names, &filtered_consumers)?;

	if has_errors {
		return Err(validation_failed());
	}

	Ok(())
}

/// Format a transformer as written in a tag, e.g. `linePrefix:"/// ":true`.
struct TransformerDisplay<'a>(&'a mdt_core::Transformer);

impl fmt::Display for TransformerDisplay<'_> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}", self.0.r#type)?;
		for argument in &self.0.args {
			match argument {
				mdt_core::Argument::String(value) => write!(f, ":{value:?}")?,
				mdt_core::Argument::Number(value) => write!(f, ":{value}")?,
				mdt_core::Argument::Boolean(value) => write!(f, ":{value}")?,
				_ => f.write_str(":?")?,
			}
		}
		Ok(())
	}
}

#[inline(never)]
fn run_info(
	args: &MdtCli,
	root: &Path,
	format: OutputMode,
) -> Result<(), Box<dyn std::error::Error>> {
	use std::fmt::Write as _;
	use std::io::Write as _;

	let options = validation_options(args);
	let report = mdt_core::info::info_report_with_remote_options(
		root,
		&options,
		remote_options_from_args(args, false),
	)?;

	if matches!(format, OutputMode::Json) {
		println!("{}", report.to_json_pretty());
		return Ok(());
	}

	let configured_dirs = if report.templates.configured_dirs.is_empty() {
		"default scan (*.t.md)".to_string()
	} else {
		report.templates.configured_dirs.join(", ")
	};

	let mut out = String::with_capacity(2048);
	let _ = writeln!(out, "{}", styled!(stdout, "mdt info", bold));

	write_section(&mut out, "Project");
	write_field_str(&mut out, "Project root", &report.project.root);
	write_field_str(&mut out, "Resolved config", &report.project.resolved_config);

	write_section(&mut out, "Blocks");
	write_field_num(&mut out, "Providers", report.blocks.providers as u64);
	write_field_num(&mut out, "Consumers", report.blocks.consumers as u64);
	write_field_num(
		&mut out,
		"Orphan consumers",
		report.blocks.orphan_consumers as u64,
	);
	write_field_num(
		&mut out,
		"Unused providers",
		report.blocks.unused_providers as u64,
	);

	write_section(&mut out, "Data");
	write_field_num(&mut out, "Namespaces", report.data.namespace_count as u64);
	if report.data.namespaces.is_empty() {
		write_field_str(&mut out, "Source files", "none");
	} else {
		for source in &report.data.namespaces {
			write_field_args(
				&mut out,
				"source",
				format_args!(
					"{} [{}] -> {}",
					source.namespace, source.kind, source.location
				),
			);
		}
	}

	write_section(&mut out, "Templates");
	write_field_num(
		&mut out,
		"Template files",
		report.templates.file_count as u64,
	);
	write_field_str(&mut out, "Configured dirs", &configured_dirs);
	write_field_str(
		&mut out,
		"Canonical hints",
		&report.templates.canonical_hints.join(", "),
	);
	if !report.templates.namespaces.is_empty() {
		write_field_num(
			&mut out,
			"Namespaces",
			report.templates.namespaces.len() as u64,
		);
		for ns in &report.templates.namespaces {
			let mut details = format!("{} [{}] -> {}", ns.namespace, ns.kind, ns.location);
			if let Some(rev) = &ns.resolved_rev {
				details.push_str(" (");
				details.push_str(&rev[..rev.len().min(12)]);
				details.push(')');
			} else if let Some(sha) = &ns.sha256 {
				details.push_str(" (sha256:");
				details.push_str(&sha[..sha.len().min(12)]);
				details.push(')');
			}
			if let Some(cached) = ns.cached {
				details.push_str(if cached { " [cached]" } else { " [not cached]" });
			}
			write_field_str(&mut out, "namespace", &details);
		}
	}
	if report.templates.discovered_files.is_empty() {
		write_field_str(&mut out, "Discovered files", "none");
	} else {
		for file in &report.templates.discovered_files {
			write_field_str(&mut out, "template file", file);
		}
	}

	write_section(&mut out, "Diagnostics");
	write_field_num(&mut out, "Total", report.diagnostics.total as u64);
	write_field_num(&mut out, "Errors", report.diagnostics.errors as u64);
	write_field_num(&mut out, "Warnings", report.diagnostics.warnings as u64);
	write_field_num(
		&mut out,
		"Missing providers",
		report.diagnostics.missing_provider_count as u64,
	);
	if report.diagnostics.missing_provider_names.is_empty() {
		write_field_str(&mut out, "Missing names", "none");
	} else {
		write_field_str(
			&mut out,
			"Missing names",
			&report.diagnostics.missing_provider_names.join(", "),
		);
	}

	write_section(&mut out, "Cache");
	write_field_str(&mut out, "Artifact path", &report.cache.path);
	let cache_status = if !report.cache.artifact.exists {
		"missing"
	} else if !report.cache.artifact.readable {
		"unreadable"
	} else if !report.cache.artifact.valid {
		"invalid"
	} else {
		"ok"
	};

	write_field_str(&mut out, "Artifact status", cache_status);
	if let Some(schema) = report.cache.schema_version {
		let status = if report.cache.compatibility.schema_supported {
			"supported"
		} else {
			"unsupported"
		};
		write_field_args(
			&mut out,
			"Schema version",
			format_args!("{schema} ({status})"),
		);
	} else {
		write_field_str(&mut out, "Schema version", "unknown");
	}
	write_field_str(
		&mut out,
		"Project key match",
		if report.cache.compatibility.project_key_matches {
			"yes"
		} else {
			"no"
		},
	);
	write_field_str(
		&mut out,
		"Hash verification",
		if report.cache.compatibility.hash_verification_enabled {
			"enabled"
		} else {
			"disabled"
		},
	);
	write_field_num(&mut out, "Scans recorded", report.cache.scan_count);
	write_field_args(
		&mut out,
		"Full project hits",
		format_args!(
			"{} ({})",
			report.cache.full_project_hit_count, report.cache.full_project_hit_rate
		),
	);
	write_field_args(
		&mut out,
		"File reuse totals",
		format_args!(
			"{} reused / {} reparsed ({})",
			report.cache.reused_file_count_total,
			report.cache.reparsed_file_count_total,
			report.cache.file_reuse_rate
		),
	);
	if let Some(last_scan) = &report.cache.last_scan {
		write_field_str(
			&mut out,
			"Last scan mode",
			if last_scan.full_project_hit {
				"full cache hit"
			} else {
				"incremental reuse"
			},
		);
		write_field_args(
			&mut out,
			"Last scan files",
			format_args!(
				"{} reused / {} reparsed / {} total",
				last_scan.reused_files, last_scan.reparsed_files, last_scan.total_files
			),
		);
		write_field_num(&mut out, "Last scan unix ms", last_scan.timestamp_unix_ms);
	} else {
		write_field_str(&mut out, "Last scan", "none");
	}

	std::io::stdout().lock().write_all(out.as_bytes())?;
	Ok(())
}

#[inline(never)]
fn run_doctor(
	args: &MdtCli,
	root: &Path,
	format: OutputMode,
) -> Result<(), Box<dyn std::error::Error>> {
	use std::fmt::Write as _;
	use std::io::Write as _;

	let options = validation_options(args);
	let report = mdt_core::doctor::doctor_report_with_remote_options(
		root,
		&options,
		remote_options_from_args(args, false),
	);

	match format {
		OutputMode::Json => {
			println!("{}", report.to_json_pretty());
		}
		OutputMode::Text => {
			let mut out = String::with_capacity(1024);
			let _ = writeln!(out, "{}", styled!(stdout, "mdt doctor", bold));
			for check in &report.checks {
				let tag = match check.status {
					DoctorStatus::Pass => styled!(stdout, check.status.tag(), green_bold),
					DoctorStatus::Warn => styled!(stdout, check.status.tag(), yellow_bold),
					DoctorStatus::Fail => styled!(stdout, check.status.tag(), red_bold),
					DoctorStatus::Skip => paint(check.status.tag(), "", "", false),
				};
				let _ = writeln!(out, "[{tag}] {:<22} {}", check.title, check.message);

				if let Some(hint) = &check.hint {
					let _ = writeln!(out, "       hint: {hint}");
				}
			}

			let _ = writeln!(
				out,
				"\nsummary: {} pass, {} warn, {} fail, {} skip",
				report.summary.pass, report.summary.warn, report.summary.fail, report.summary.skip
			);
			std::io::stdout().lock().write_all(out.as_bytes())?;
		}
	}

	if report.ok { Ok(()) } else { process::exit(1) }
}

#[inline(never)]
fn run_lsp() {
	mdt_lsp::run_server();
}

#[inline(never)]
fn run_mcp(root: &Path) {
	mdt_mcp::run_server_in(root.to_path_buf());
}

const ASSISTANT_GUIDANCE: &[&str] = &[
	"Before editing mdt templates or synced docs, run `mdt skill` to load the mdt agent skill \
	 (tag syntax, transformers, configuration, and workflow for the installed version).",
	"Edit providers in `.templates/*.t.md`, never the synced copies, and prefer reusing an \
	 existing provider (`mdt list` or `mdt_find_reuse`) over creating a new one.",
	"After documentation edits, run `mdt check`; run `mdt update` when consumers are stale.",
];

#[derive(Clone, Copy)]
enum McpConfigKind {
	McpServersPlain,
	McpServersStdio,
	VsCodeServersStdio,
}

impl McpConfigKind {
	const fn pretty_json(self) -> &'static str {
		match self {
			Self::McpServersPlain => {
				"{\n  \"mcpServers\": {\n    \"mdt\": {\n      \"args\": [\n        \"mcp\"\n      \
				 ],\n      \"command\": \"mdt\"\n    }\n  }\n}"
			}
			Self::McpServersStdio => {
				"{\n  \"mcpServers\": {\n    \"mdt\": {\n      \"args\": [\n        \"mcp\"\n      \
				 ],\n      \"command\": \"mdt\",\n      \"type\": \"stdio\"\n    }\n  }\n}"
			}
			Self::VsCodeServersStdio => {
				"{\n  \"servers\": {\n    \"mdt\": {\n      \"args\": [\n        \"mcp\"\n      \
				 ],\n      \"command\": \"mdt\",\n      \"type\": \"stdio\"\n    }\n  }\n}"
			}
		}
	}

	fn to_json_value(self) -> Value {
		serde_json::from_str(self.pretty_json()).unwrap_or(Value::Null)
	}
}

struct AssistantProfile {
	id: &'static str,
	display_name: &'static str,
	skills_dir: Option<&'static str>,
	mcp_config_file: Option<&'static str>,
	mcp_install_command: Option<&'static str>,
	mcp_config: Option<McpConfigKind>,
	notes: &'static [&'static str],
}

const ASSISTANT_PROFILES: [AssistantProfile; 5] = [
	AssistantProfile {
		id: "generic",
		display_name: "Generic MCP client",
		skills_dir: Some(".agents/skills"),
		mcp_config_file: Some("your client's MCP settings (stdio server)"),
		mcp_install_command: None,
		mcp_config: Some(McpConfigKind::McpServersPlain),
		notes: &[
			"Add the MCP snippet to any client that supports stdio MCP servers. The server's \
			 project root is the directory it starts in; add `--path <repo>` to `args` for a \
			 user-level config.",
			"`.agents/skills` is a shared project skills directory; check which directory your \
			 agent loads skills from. Agents without skill support can still learn mdt from `mdt \
			 skill` when the guidance above is in AGENTS.md.",
		],
	},
	AssistantProfile {
		id: "claude",
		display_name: "Claude Code",
		skills_dir: Some(".claude/skills"),
		mcp_config_file: Some(".mcp.json"),
		mcp_install_command: Some(
			"claude mcp add --transport stdio --scope project mdt -- mdt mcp",
		),
		mcp_config: Some(McpConfigKind::McpServersStdio),
		notes: &[
			"`claude mcp add ... --scope project` writes `.mcp.json` at the repository root; \
			 commit it to share the server with your team.",
			"`mdt skill --install .claude/skills` adds the skill for this project; use \
			 `~/.claude/skills` to install it for every project.",
		],
	},
	AssistantProfile {
		id: "cursor",
		display_name: "Cursor",
		skills_dir: None,
		mcp_config_file: Some(".cursor/mcp.json"),
		mcp_install_command: None,
		mcp_config: Some(McpConfigKind::McpServersPlain),
		notes: &[
			"Use `.cursor/mcp.json` for this project or `~/.cursor/mcp.json` for every project.",
			"Add the guidance above to `.cursor/rules` or AGENTS.md so agents load the skill with \
			 `mdt skill` before editing docs.",
		],
	},
	AssistantProfile {
		id: "copilot",
		display_name: "GitHub Copilot (VS Code)",
		skills_dir: Some(".github/skills"),
		mcp_config_file: Some(".vscode/mcp.json"),
		mcp_install_command: None,
		mcp_config: Some(McpConfigKind::VsCodeServersStdio),
		notes: &[
			"VS Code reads `.vscode/mcp.json`, which keys servers by `servers` (not `mcpServers`).",
			"`mdt skill --install .github/skills` adds the skill for Copilot agents in this \
			 repository.",
		],
	},
	AssistantProfile {
		id: "pi",
		display_name: "Pi",
		skills_dir: Some(".pi/skills"),
		mcp_config_file: None,
		mcp_install_command: None,
		mcp_config: None,
		notes: &[
			"Pi has no built-in MCP client, so it works with mdt through the CLI and the skill.",
			"Install the skill with `mdt skill --install .pi/skills`, or from npm with `pi \
			 install npm:@m-d-t/skills`.",
		],
	},
];

fn assistant_profile(assistant: Assistant) -> &'static AssistantProfile {
	let idx = match assistant {
		Assistant::Generic => 0,
		Assistant::Claude => 1,
		Assistant::Cursor => 2,
		Assistant::Copilot => 3,
		Assistant::Pi => 4,
	};
	&ASSISTANT_PROFILES[idx]
}

#[inline(never)]
fn run_assist(assistant: Assistant, format: OutputMode) {
	let profile = assistant_profile(assistant);

	if matches!(format, OutputMode::Json) {
		let skill_install = profile
			.skills_dir
			.map(|dir| format!("mdt skill --install {dir}"));
		let mut strategy = JsonObj::new();
		strategy
			.str("type", "official-profile")
			.str("scope", "config-snippets-and-guidance")
			.str(
				"summary",
				"mdt ships assistant setup presets and repo-local guidance, not a plugin \
				 marketplace.",
			);
		let mut skill = JsonObj::new();
		skill
			.str("print_command", "mdt skill")
			.null_or_str("install_command", skill_install.as_deref());
		let mut payload = JsonObj::new();
		payload
			.str("id", profile.id)
			.str("assistant", profile.display_name)
			.val("strategy", strategy.build())
			.val("skill", skill.build())
			.null_or_str("mcp_config_file", profile.mcp_config_file)
			.null_or_str("mcp_install_command", profile.mcp_install_command)
			.val(
				"mcp_config",
				profile
					.mcp_config
					.map_or(Value::Null, McpConfigKind::to_json_value),
			)
			.str_slice("repo_guidance", ASSISTANT_GUIDANCE)
			.str_slice("notes", profile.notes);
		print_json_pretty(&payload.build());
		return;
	}

	println!(
		"{}\n\nAssistant: {}\n\nLoad the mdt skill:",
		styled!(stdout, "mdt assist", bold),
		profile.display_name
	);
	if let Some(dir) = profile.skills_dir {
		println!(
			"  mdt skill --install {dir}\n  (or run `mdt skill` to print it into the conversation)"
		);
	} else {
		println!("  mdt skill");
	}

	println!("\nMCP server:");
	if let (Some(file), Some(config)) = (profile.mcp_config_file, profile.mcp_config) {
		if let Some(command) = profile.mcp_install_command {
			println!("  {command}\n  or add to {file}:");
		} else {
			println!("  add to {file}:");
		}
		println!("{}", config.pretty_json());
	} else {
		println!("  not supported by {}", profile.display_name);
	}

	println!("\nSuggested repo-local guidance:");
	for text in ASSISTANT_GUIDANCE {
		println!("- {text}");
	}

	println!("\nNotes for {}:", profile.display_name);
	for text in profile.notes {
		println!("- {text}");
	}
}

#[inline(never)]
fn run_skill(reference: bool, install: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
	let Some(skills_dir) = install else {
		let text = if reference {
			skill::reference_md()
		} else {
			skill::skill_md()
		};
		print!("{text}");

		return Ok(());
	};

	let written = skill::install(skills_dir).map_err(|error| {
		format!(
			"failed to install the mdt skill into {}: {error}",
			display_path(skills_dir.join(skill::SKILL_DIR_NAME))
		)
	})?;
	println!("Installed the mdt skill:");

	for path in written {
		println!("  {}", display_path(path));
	}

	Ok(())
}

#[inline(never)]
fn run_completions(shell: Shell) -> Result<(), Box<dyn std::error::Error>> {
	generate_completions(shell, &mut std::io::stdout())?;

	Ok(())
}

#[inline(never)]
fn run_hook(root: &Path, command: HookCommand) -> Result<(), Box<dyn std::error::Error>> {
	match command {
		HookCommand::Install { force } => {
			let (prefix, path, suffix) = match hook::install(root, force)? {
				hook::InstallOutcome::Installed(path) => {
					("Installed the mdt pre-commit hook at ", path, "")
				}
				hook::InstallOutcome::AlreadyInstalled(path) => {
					("The mdt pre-commit hook at ", path, " is already installed")
				}
				hook::InstallOutcome::Replaced(path) => {
					("Replaced the existing pre-commit hook at ", path, "")
				}
			};
			println!("{prefix}{}{suffix}", display_path(&path));
		}
	}

	Ok(())
}

/// Describe a template warning for humans using a precomputed relative path.
fn template_warning_message_with_rel(warning: &TemplateWarning, rel: &str) -> String {
	let vars = warning.undefined_variables.join(", ");

	if warning.template_rendered {
		format!(
			"provider block `{}` in {rel} references undefined variable(s): {vars}",
			warning.block_name
		)
	} else {
		format!(
			"provider block `{}` in {rel} uses template variable(s) {vars}, but this project has \
			 no `[data]`, so the text is copied without rendering; declare the namespace(s) under \
			 `[data]` in this project's mdt.toml",
			warning.block_name
		)
	}
}

/// Print warnings about undefined template variables.
#[inline(never)]
fn print_template_warnings(warnings: &[TemplateWarning], root: &Path) {
	let rels: Vec<String> = warnings
		.iter()
		.map(|warning| relative_display_path(&warning.provider_file, root))
		.collect();
	for idx in sort_indices(warnings.len(), &mut |a, b| {
		rels[a]
			.cmp(&rels[b])
			.then_with(|| warnings[a].block_name.cmp(&warnings[b].block_name))
	}) {
		eprintln!(
			"{} {}",
			styled!(stderr, "warning:", yellow_bold),
			template_warning_message_with_rel(&warnings[idx], &rels[idx])
		);
	}
}

/// Write a unified diff between two strings, colorized, into `out`.
#[inline(never)]
fn write_diff(out: &mut dyn std::io::Write, current: &str, expected: &str, use_color: bool) {
	for change in diff::diff_lines(current, expected) {
		let (prefix, reset) = match (change.tag, use_color) {
			(diff::ChangeTag::Delete, true) => ("  \x1b[31m-", "\x1b[39m"),
			(diff::ChangeTag::Delete, false) => ("  -", ""),
			(diff::ChangeTag::Insert, true) => ("  \x1b[32m+", "\x1b[39m"),
			(diff::ChangeTag::Insert, false) => ("  +", ""),
			(diff::ChangeTag::Equal, _) => ("   ", ""),
		};
		let suffix = if change.value.ends_with('\n') {
			""
		} else {
			"\n"
		};
		let _ = write!(out, "{prefix}{}{reset}{suffix}", change.value);
	}
}
