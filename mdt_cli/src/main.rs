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
use mdt_core::project::ConsumerEntry;
use mdt_core::project::ProjectContext;
use mdt_core::project::ProjectDiagnostic;
use mdt_core::project::ValidationOptions;
use mdt_core::project::normalize_lexically;
use mdt_core::project::relative_display_path;
use mdt_core::project::resolve_root as resolve_root_path;
use mdt_core::project::record_clean_check;
use mdt_core::project::scan_project_for_list;
use mdt_core::project::scan_project_for_update;
use mdt_core::project::try_fast_clean_check;
use mdt_core::project::scan_project_with_config_and_remote_options;
use mdt_core::project::suggest_similar_provider_names;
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

/// Apply ANSI styles only when the target stream supports color.
macro_rules! styled {
	(stdout, $text:expr, bold) => {
		style_str(ColorStream::Stdout, "\x1b[1m", "\x1b[0m", $text)
	};
	(stdout, $text:expr, red_bold) => {
		style_str(ColorStream::Stdout, "\x1b[1;31m", "\x1b[0m", $text)
	};
	(stdout, $text:expr, green_bold) => {
		style_str(ColorStream::Stdout, "\x1b[1;32m", "\x1b[0m", $text)
	};
	(stdout, $text:expr, yellow_bold) => {
		style_str(ColorStream::Stdout, "\x1b[1;33m", "\x1b[0m", $text)
	};
	(stderr, $text:expr, red) => {
		style_str(ColorStream::Stderr, "\x1b[31m", "\x1b[39m", $text)
	};
	(stderr, $text:expr, cyan) => {
		style_str(ColorStream::Stderr, "\x1b[36m", "\x1b[39m", $text)
	};
	(stderr, $text:expr, red_bold) => {
		style_str(ColorStream::Stderr, "\x1b[1;31m", "\x1b[0m", $text)
	};
	(stderr, $text:expr, yellow_bold) => {
		style_str(ColorStream::Stderr, "\x1b[1;33m", "\x1b[0m", $text)
	};
}

/// Lightweight builder for `serde_json::Value::Object` with non-generic typed
/// setters, avoiding `serde_json::json!` monomorphization and panic-branch bloat.
struct JsonObj(Map<String, Value>);

impl JsonObj {
	fn new() -> Self {
		Self(Map::new())
	}

	#[inline(never)]
	fn val(mut self, key: &'static str, value: Value) -> Self {
		self.0.insert(key.to_string(), value);
		self
	}

	#[inline(never)]
	fn str(self, key: &'static str, value: &str) -> Self {
		self.val(key, Value::String(value.to_string()))
	}

	#[inline(never)]
	fn string(self, key: &'static str, value: String) -> Self {
		self.val(key, Value::String(value))
	}

	#[inline(never)]
	fn bool(self, key: &'static str, value: bool) -> Self {
		self.val(key, Value::Bool(value))
	}

	#[inline(never)]
	fn usize(self, key: &'static str, value: usize) -> Self {
		self.val(key, Value::from(value))
	}

	#[inline(never)]
	fn null(self, key: &'static str) -> Self {
		self.val(key, Value::Null)
	}

	#[inline(never)]
	fn null_or_str(self, key: &'static str, value: Option<&str>) -> Self {
		self.val(
			key,
			value.map_or(Value::Null, |v| Value::String(v.to_string())),
		)
	}

	#[inline(never)]
	fn null_or_string(self, key: &'static str, value: Option<String>) -> Self {
		self.val(key, value.map_or(Value::Null, Value::String))
	}

	#[inline(never)]
	fn null_or_usize(self, key: &'static str, value: Option<usize>) -> Self {
		self.val(key, value.map_or(Value::Null, Value::from))
	}

	#[inline(never)]
	fn null_or_val(self, key: &'static str, value: Option<Value>) -> Self {
		self.val(key, value.unwrap_or(Value::Null))
	}

	#[inline(never)]
	fn strings(self, key: &'static str, values: Vec<String>) -> Self {
		self.val(
			key,
			Value::Array(values.into_iter().map(Value::String).collect()),
		)
	}

	#[inline(never)]
	fn string_slice(self, key: &'static str, values: &[String]) -> Self {
		self.val(
			key,
			Value::Array(values.iter().cloned().map(Value::String).collect()),
		)
	}

	#[inline(never)]
	fn str_slice(self, key: &'static str, values: &[&str]) -> Self {
		self.val(
			key,
			Value::Array(
				values
					.iter()
					.map(|v| Value::String((*v).to_string()))
					.collect(),
			),
		)
	}

	#[inline(never)]
	fn values(self, key: &'static str, values: Vec<Value>) -> Self {
		self.val(key, Value::Array(values))
	}

	fn build(self) -> Value {
		Value::Object(self.0)
	}
}

/// Return `0..len` sorted by `cmp`, sharing a single `slice::sort_by`
/// monomorphization across all CLI collections.
#[inline(never)]
fn sort_indices(
	len: usize,
	cmp: &mut dyn FnMut(usize, usize) -> std::cmp::Ordering,
) -> Vec<usize> {
	let mut indices: Vec<usize> = (0..len).collect();
	indices.sort_by(|&a, &b| cmp(a, b));
	indices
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
fn dispatch_command(
	args: &MdtCli,
	root: Option<&Path>,
) -> Result<(), Box<dyn std::error::Error>> {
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
		Commands::Assist { assistant, format } => run_assist(*assistant, *format),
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
fn print_section(title: &str) {
	println!();
	println!("{}", styled!(stdout, title, bold));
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
fn print_field_args(label: &str, value: fmt::Arguments<'_>) {
	println!("{label:<28} {value}");
}

fn print_field(label: &str, value: impl fmt::Display) {
	print_field_args(label, format_args!("{value}"));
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
		SampleOutcome::CreatedWithReadme { template, readme } => {
			println!(
				"Created {} with a sample `greeting` provider",
				rel(template)
			);
			println!("Created {} with a synced `greeting` consumer", rel(readme));
		}
		SampleOutcome::CreatedWithoutConsumer { template, readme } => {
			println!(
				"Created {} with a sample `greeting` provider",
				rel(template)
			);
			println!("Left the existing {} unchanged", rel(readme));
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

	let next_steps: Vec<String> = match &report.sample {
		SampleOutcome::CreatedWithReadme { template, readme } => {
			vec![
				format!("Open {} to see the synced sample block", rel(readme)),
				format!("Edit {}, then run `mdt update`", rel(template)),
				"Run `mdt check` in CI to fail builds on stale docs".to_string(),
			]
		}
		SampleOutcome::CreatedWithoutConsumer { template, readme } => {
			vec![
				format!(
					"Add a consumer to {}: <!-- {{=greeting}} --> <!-- {{/greeting}} -->",
					rel(readme)
				),
				"Run `mdt update` to fill it in (until then `mdt check` warns that `greeting` has \
				 no consumers)"
					.to_string(),
				format!(
					"Replace the sample in {} with your own providers",
					rel(template)
				),
			]
		}
		_ => Vec::new(),
	};

	if !next_steps.is_empty() {
		println!();
		println!("Next steps:");

		for (index, step) in next_steps.iter().enumerate() {
			println!("  {}. {step}", index + 1);
		}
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
	let mut rels: Vec<String> = list
		.iter()
		.map(|diag| relative_display_path(&diag.file, root))
		.collect();
	let order = sort_indices(list.len(), &mut |a, b| {
		rels[a]
			.cmp(&rels[b])
			.then_with(|| list[a].line.cmp(&list[b].line))
			.then_with(|| list[a].column.cmp(&list[b].column))
	});
	order
		.into_iter()
		.map(|i| (std::mem::take(&mut rels[i]), &list[i]))
		.collect()
}

/// Sorted diagnostics visible under `options` (errors plus non-ignored warnings).
fn visible_sorted_diagnostics<'a>(
	ctx: &'a ProjectContext,
	root: &Path,
	options: &ValidationOptions,
) -> Vec<(String, &'a ProjectDiagnostic)> {
	sorted_diagnostics(ctx, root)
		.into_iter()
		.filter(|(_, diag)| diag.is_error(options) || !diag.is_ignored(options))
		.collect()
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
	let orphans: Vec<&ConsumerEntry> = ctx
		.project
		.consumers
		.iter()
		.filter(|consumer| {
			consumer.block.r#type == BlockType::Consumer
				&& !ctx.project.providers.contains_key(&consumer.block.name)
		})
		.collect();
	let order = sort_indices(orphans.len(), &mut |a, b| {
		(&orphans[a].file, orphans[a].block.opening.start.line)
			.cmp(&(&orphans[b].file, orphans[b].block.opening.start.line))
	});
	order.into_iter().map(|i| orphans[i]).collect()
}

/// Warn about consumers whose name matches no provider. `check` reports
/// these as failures instead.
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
		let location = format!(
			"{}:{}:{}",
			relative_display_path(&consumer.file, root),
			consumer.block.opening.start.line,
			consumer.block.opening.start.column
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
fn diagnostic_json(
	diag: &ProjectDiagnostic,
	rel: &str,
	options: &ValidationOptions,
) -> Value {
	JsonObj::new()
		.str(
			"severity",
			if diag.is_error(options) {
				"error"
			} else {
				"warning"
			},
		)
		.str("code", diag.kind.code())
		.str("file", rel)
		.usize("line", diag.line)
		.usize("column", diag.column)
		.string("message", diag.message())
		.build()
}

#[inline(never)]
fn diagnostics_json(
	visible: &[(String, &ProjectDiagnostic)],
	options: &ValidationOptions,
) -> Vec<Value> {
	visible
		.iter()
		.map(|(rel, diag)| diagnostic_json(diag, rel, options))
		.collect()
}

#[inline(never)]
fn scan_error_diagnostic_json(error: &(dyn std::error::Error + 'static)) -> Value {
	JsonObj::new()
		.str("severity", "error")
		.string("code", error_code(error))
		.null("file")
		.null("line")
		.null("column")
		.string("message", error.to_string())
		.build()
}

#[inline(never)]
fn render_error_json(err: &mdt_core::RenderError, rel: &str) -> Value {
	JsonObj::new()
		.str("file", rel)
		.str("block", &err.block_name)
		.usize("line", err.line)
		.usize("column", err.column)
		.str("message", &err.message)
		.build()
}

#[inline(never)]
fn orphan_entry_json(
	file: String,
	block: &str,
	line: usize,
	column: usize,
	suggestions: &[String],
) -> Value {
	JsonObj::new()
		.string("file", file)
		.str("block", block)
		.usize("line", line)
		.usize("column", column)
		.string_slice("suggestions", suggestions)
		.build()
}

#[inline(never)]
fn template_warning_json(
	warning: &TemplateWarning,
	location: Option<Location<'_>>,
	root: &Path,
) -> Value {
	let rel = relative_display_path(&warning.provider_file, root);
	let message = template_warning_message_with_rel(warning, &rel);
	JsonObj::new()
		.str("severity", "warning")
		.str("code", "mdt::undefined_variables")
		.string("file", rel)
		.null_or_usize("line", location.map(|(_, line, _)| line))
		.null_or_usize("column", location.map(|(_, _, column)| column))
		.string("message", message)
		.build()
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
	let output = JsonObj::new()
		.bool("ok", ok)
		.values("stale", stale)
		.values("stale_files", stale_files)
		.values("orphans", orphans)
		.values("errors", errors)
		.values("diagnostics", diagnostics)
		.build();
	println!("{output}");
}

#[inline(never)]
fn report_check_json(
	ctx: &ProjectContext,
	result: &mdt_core::CheckResult,
	root: &Path,
	visible_diagnostics: &[(String, &ProjectDiagnostic)],
	options: &ValidationOptions,
) {
	let stale_entries: Vec<Value> = sorted_stale_entries_with_rel(result, root)
		.into_iter()
		.map(|(rel, entry)| {
			JsonObj::new()
				.string("file", rel)
				.str("block", &entry.block_name)
				.usize("line", entry.line)
				.usize("column", entry.column)
				.build()
		})
		.collect();
	let stale_file_entries: Vec<Value> = sorted_stale_files_with_rel(result, root)
		.into_iter()
		.map(|(rel, _)| JsonObj::new().string("file", rel).build())
		.collect();
	let orphan_entries: Vec<Value> = result
		.orphans
		.iter()
		.map(|orphan| {
			orphan_entry_json(
				relative_display_path(&orphan.file, root),
				&orphan.block_name,
				orphan.line,
				orphan.column,
				&orphan.suggestions,
			)
		})
		.collect();
	let error_entries: Vec<Value> = sorted_render_errors_with_rel(&result.render_errors, root)
		.into_iter()
		.map(|(rel, err)| render_error_json(err, &rel))
		.collect();
	let mut diagnostics = diagnostics_json(visible_diagnostics, options);
	diagnostics.extend(
		template_warning_locations(&result.warnings, ctx)
			.into_iter()
			.map(|(warning, location)| template_warning_json(warning, location, root)),
	);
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
		let location = format!(
			"{}:{}:{}",
			relative_display_path(&orphan.file, root),
			orphan.line,
			orphan.column
		);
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

	if !args.verbose
		&& matches!(
			try_fast_clean_check(root, &options, remote_options_from_args(args, false)),
			Ok(Some(()))
		)
	{
		match format {
			OutputFormat::Json => {
				print_check_json(
					true,
					Vec::new(),
					Vec::new(),
					Vec::new(),
					Vec::new(),
					Vec::new(),
				);
			}
			OutputFormat::Github => {}
			OutputFormat::Text => {
				println!(
					"{}",
					styled!(
						stdout,
						"Check passed: all consumer blocks are up to date.",
						green_bold
					)
				);
			}
		}
		return Ok(CheckStatus::Clean);
	}

	let ctx = match (scan(args, root), format) {
		(Ok(ctx), _) => ctx,
		(Err(error), OutputFormat::Text) => return Err(error),
		// Machine formats report scan failures (bad config, duplicate
		// providers, unreadable files) in their own shape instead of
		// leaving stdout empty.
		(Err(error), OutputFormat::Json) => {
			print_check_json(
				false,
				Vec::new(),
				Vec::new(),
				Vec::new(),
				Vec::new(),
				vec![scan_error_diagnostic_json(error.as_ref())],
			);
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
			let has_errors = visible.iter().any(|(_, diag)| diag.is_error(&options));
			if has_errors {
				match format {
					OutputFormat::Json => {
						print_check_json(
							false,
							Vec::new(),
							Vec::new(),
							Vec::new(),
							Vec::new(),
							diagnostics_json(&visible, &options),
						);
					}
					OutputFormat::Github => {
						let anchor = GithubAnchor::new(root);
						for (_, diag) in &visible {
							print_github_diagnostic(diag, &options, &anchor);
						}

						eprintln!("Check aborted by validation errors.");
					}
					OutputFormat::Text => {}
				}

				return Ok(CheckStatus::Invalid);
			}
			visible
		}
	};

	let result = check_project(&ctx)?;

	if result.is_ok() && result.warnings.is_empty() && result.orphans.is_empty() {
		record_clean_check(root, &ctx, &options);
	}

	// Always print template variable warnings (they don't affect exit code).
	if !result.warnings.is_empty() {
		print_template_warnings(&result.warnings, root);
	}

	match format {
		OutputFormat::Json => report_check_json(&ctx, &result, root, &visible_diagnostics, &options),
		OutputFormat::Github => {
			report_check_github(&ctx, &result, root, &visible_diagnostics, &options);
		}
		OutputFormat::Text => {
			if result.is_ok() {
				println!(
					"{}",
					styled!(
						stdout,
						"Check passed: all consumer blocks are up to date.",
						green_bold
					)
				);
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
	error
		.downcast_ref::<MdtError>()
		.map_or_else(|| "mdt::error".to_string(), |error| error.code().to_string())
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

#[inline(never)]
fn print_check_failure(result: &mdt_core::CheckResult, root: &Path, show_diff: bool) {
	use std::io::Write as _;

	let stderr = std::io::stderr();
	let mut err = std::io::BufWriter::new(stderr.lock());
	let use_color = color_enabled(ColorStream::Stderr);

	let _ = writeln!(err, "{}", styled!(stderr, "Check failed.", red_bold));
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
				styled!(stderr, label, yellow_bold),
				if use_color { "\x1b[33m" } else { "" },
				if use_color { "\x1b[39m" } else { "" }
			);
		}
	}

	let sorted_errors = sorted_render_errors_with_rel(&result.render_errors, root);

	if !sorted_errors.is_empty() {
		let _ = writeln!(err);
		let _ = writeln!(err, "{}", styled!(stderr, "Render errors:", red_bold));

		for (rel, item) in sorted_errors {
			let _ = writeln!(
				err,
				"  block {}{}{} at {}:{}:{}: {}",
				if use_color { "\x1b[33m`" } else { "`" },
				item.block_name,
				if use_color { "`\x1b[39m" } else { "`" },
				styled!(stderr, &rel, cyan),
				item.line,
				item.column,
				styled!(stderr, &item.message, red)
			);
		}
	}

	if !result.orphans.is_empty() {
		let _ = writeln!(err);
		let _ = writeln!(err, "{}", styled!(stderr, "Orphan consumers:", yellow_bold));

		for orphan in &result.orphans {
			let location = format!(
				"{}:{}:{}",
				relative_display_path(&orphan.file, root),
				orphan.line,
				orphan.column
			);
			let _ = writeln!(
				err,
				"  {}",
				orphan_description(&orphan.block_name, &location, &orphan.suggestions)
			);
		}
	}

	let sorted_stale = sorted_stale_entries_with_rel(result, root);

	if !sorted_stale.is_empty() {
		let _ = writeln!(err);
		let _ = writeln!(err, "{}", styled!(stderr, "Stale consumers:", yellow_bold));

		for (rel, entry) in sorted_stale {
			if use_color {
				let _ = writeln!(
					err,
					"  block \x1b[33m`{}`\x1b[39m at \x1b[36m{rel}\x1b[39m:{}:{}",
					entry.block_name, entry.line, entry.column
				);
			} else {
				let _ = writeln!(
					err,
					"  block `{}` at {rel}:{}:{}",
					entry.block_name, entry.line, entry.column
				);
			}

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
		let _ = writeln!(err);
		let _ = writeln!(err, "{}", styled!(stderr, "Stale files:", yellow_bold));

		for (rel, entry) in sorted_stale_files {
			if use_color {
				let _ = writeln!(err, "  file \x1b[36m{rel}\x1b[39m");
			} else {
				let _ = writeln!(err, "  file {rel}");
			}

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

	let _ = writeln!(err);
	let _ = writeln!(err, "{}", check_summary(result));
	let _ = err.flush();
}

/// Summarize a failed check and say how to fix each kind of failure.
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
	let mut rels: Vec<String> = list
		.iter()
		.map(|entry| relative_display_path(&entry.file, root))
		.collect();
	let order = sort_indices(list.len(), &mut |a, b| {
		rels[a]
			.cmp(&rels[b])
			.then_with(|| list[a].line.cmp(&list[b].line))
			.then_with(|| list[a].column.cmp(&list[b].column))
			.then_with(|| list[a].block_name.cmp(&list[b].block_name))
	});
	order
		.into_iter()
		.map(|i| (std::mem::take(&mut rels[i]), &list[i]))
		.collect()
}

#[inline(never)]
fn sorted_stale_files_with_rel<'a>(
	result: &'a mdt_core::CheckResult,
	root: &Path,
) -> Vec<(String, &'a mdt_core::StaleFileEntry)> {
	let list = &result.stale_files;
	let mut rels: Vec<String> = list
		.iter()
		.map(|entry| relative_display_path(&entry.file, root))
		.collect();
	let order = sort_indices(list.len(), &mut |a, b| rels[a].cmp(&rels[b]));
	order
		.into_iter()
		.map(|i| (std::mem::take(&mut rels[i]), &list[i]))
		.collect()
}

#[inline(never)]
fn sorted_render_errors_with_rel<'a>(
	errors: &'a [mdt_core::RenderError],
	root: &Path,
) -> Vec<(String, &'a mdt_core::RenderError)> {
	let mut rels: Vec<String> = errors
		.iter()
		.map(|err| relative_display_path(&err.file, root))
		.collect();
	let order = sort_indices(errors.len(), &mut |a, b| {
		rels[a]
			.cmp(&rels[b])
			.then_with(|| errors[a].line.cmp(&errors[b].line))
			.then_with(|| errors[a].column.cmp(&errors[b].column))
			.then_with(|| errors[a].block_name.cmp(&errors[b].block_name))
	});
	order
		.into_iter()
		.map(|i| (std::mem::take(&mut rels[i]), &errors[i]))
		.collect()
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
fn resolve_update_scope(
	ctx: &ProjectContext,
	root: &Path,
	blocks: &[String],
	files: &[PathBuf],
) -> Result<UpdateScope, Box<dyn std::error::Error>> {
	let mut scoped_files: Option<HashSet<PathBuf>> = None;

	if !files.is_empty() {
		let scanned: HashSet<&Path> = ctx
			.project
			.consumers
			.iter()
			.map(|consumer| consumer.file.as_path())
			.collect();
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
	orphan_consumers(ctx)
		.into_iter()
		.map(|consumer| {
			let suggestions: Vec<String> = suggest_similar_provider_names(
				&consumer.block.name,
				ctx.project.providers.keys().map(String::as_str),
			)
			.into_iter()
			.map(str::to_string)
			.collect();
			orphan_entry_json(
				relative_display_path(&consumer.file, root),
				&consumer.block.name,
				consumer.block.opening.start.line,
				consumer.block.opening.start.column,
				&suggestions,
			)
		})
		.collect()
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
	let output = JsonObj::new()
		.bool("ok", ok)
		.bool("dry_run", dry_run)
		.usize("updated_blocks", updated_blocks)
		.strings("updated_files", updated_files)
		.values("errors", errors)
		.values("orphans", orphans)
		.values("warnings", warnings)
		.values("diagnostics", diagnostics)
		.build();
	println!("{output}");
}

#[inline(never)]
fn print_sorted_relative_paths(paths: &[PathBuf], root: &Path) {
	for idx in sort_indices(paths.len(), &mut |a, b| paths[a].cmp(&paths[b])) {
		println!("  {}", relative_display_path(&paths[idx], root));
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
	let scan_res: Result<(ProjectContext, HashMap<PathBuf, mdt_core::RetainedFile>), Box<dyn std::error::Error>> =
		if dry_run {
			scan_with_refresh(args, root, refresh).map(|ctx| (ctx, HashMap::new()))
		} else {
			scan_project_for_update(root, remote_options_from_args(args, refresh))
				.map(|(ctx, retained)| {
					print_verbose_scan(args, root, &ctx);
					(ctx, retained)
				})
				.map_err(Into::into)
		};
	let (ctx, retained) = match (scan_res, format) {
		(Ok(pair), _) => pair,
		(Err(error), OutputMode::Text) => return Err(error),
		// Machine output reports scan failures (bad config, duplicate
		// providers, unreadable files) in its own shape instead of leaving
		// stdout empty.
		(Err(error), OutputMode::Json) => {
			print_update_json(
				false,
				dry_run,
				0,
				Vec::new(),
				Vec::new(),
				Vec::new(),
				Vec::new(),
				vec![scan_error_diagnostic_json(error.as_ref())],
			);
			return Ok(UpdateStatus::Invalid);
		}
	};
	let options = validation_options(args);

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
				print_update_json(
					false,
					dry_run,
					0,
					Vec::new(),
					Vec::new(),
					orphan_json_entries(&ctx, root),
					Vec::new(),
					diagnostics_json(&visible, &options),
				);
				return Ok(UpdateStatus::Invalid);
			}
			visible
		}
	};

	let scope = resolve_update_scope(&ctx, root, blocks, files)?;
	let scoped = !blocks.is_empty() || !files.is_empty();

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

	// Print template variable warnings (they don't prevent updates).
	if matches!(format, OutputMode::Text) && !summary.warnings.is_empty() {
		print_template_warnings(&summary.warnings, root);
	}

	let render_errors = sorted_render_errors_with_rel(&summary.render_errors, root);

	if matches!(format, OutputMode::Text) {
		for (rel, err) in &render_errors {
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
		} else if dry_run {
			if summary.updated_count == 0 {
				println!(
					"Dry run: would normalize {} file(s) via formatter integration:",
					summary.updated_paths.len()
				);
			} else {
				println!(
					"Dry run: would update {} block(s) in {} file(s):",
					summary.updated_count,
					summary.updated_paths.len()
				);
			}
			print_sorted_relative_paths(&summary.updated_paths, root);
		} else {
			if summary.updated_count == 0 {
				println!(
					"Normalized {} file(s) via formatter integration.",
					summary.updated_paths.len()
				);
			} else {
				println!(
					"Updated {} block(s) in {} file(s).",
					summary.updated_count,
					summary.updated_paths.len()
				);
			}

			if args.verbose {
				print_sorted_relative_paths(&summary.updated_paths, root);
			}
		}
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

	Ok(if render_errors.is_empty() {
		UpdateStatus::Clean
	} else {
		UpdateStatus::PartialFailure
	})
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
	let mut rels: Vec<String> = summary
		.updated_paths
		.iter()
		.map(|path| relative_display_path(path, root))
		.collect();
	let order = sort_indices(rels.len(), &mut |a, b| rels[a].cmp(&rels[b]));
	let updated_files: Vec<String> = order
		.into_iter()
		.map(|i| std::mem::take(&mut rels[i]))
		.collect();
	let warnings: Vec<Value> = template_warning_locations(&summary.warnings, ctx)
		.into_iter()
		.map(|(warning, location)| template_warning_json(warning, location, root))
		.collect();
	let error_entries: Vec<Value> = render_errors
		.iter()
		.map(|(rel, err)| render_error_json(err, rel))
		.collect();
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

	let providers: Vec<Value> = provider_names
		.iter()
		.map(|name| {
			let entry = &ctx.project.providers[*name];
			let mut obj = JsonObj::new()
				.str("name", name)
				.string("file", relative_display_path(&entry.file, root))
				.usize("line", entry.block.opening.start.line)
				.usize("column", entry.block.opening.start.column)
				.usize(
					"consumers",
					consumer_counts.get(name.as_str()).copied().unwrap_or(0),
				);
			if let Some(ns) = &entry.namespace {
				obj = obj.str("namespace", ns);
			}
			if entry.origin != mdt_core::TemplateOrigin::Local {
				obj = obj.str("origin", entry.origin.as_str());
			}
			obj.build()
		})
		.collect();

	let consumers: Vec<Value> = ctx
		.project
		.consumers
		.iter()
		.filter(|consumer| {
			filter_pattern.is_none_or(|pattern| block_matches_pattern(&consumer.block.name, pattern))
		})
		.map(|consumer| {
			let (kind, status) = match consumer.block.r#type {
				BlockType::Consumer => {
					let has_provider = ctx.project.providers.contains_key(&consumer.block.name);
					let status = if has_provider { "linked" } else { "orphan" };
					("consumer", status)
				}
				BlockType::Inline => ("inline", "inline"),
				BlockType::Provider => ("provider", "provider"),
				_ => ("unknown", "unknown"),
			};
			let transformers: Vec<String> = consumer
				.block
				.transformers
				.iter()
				.map(|transformer| TransformerDisplay(transformer).to_string())
				.collect();
			JsonObj::new()
				.str("name", &consumer.block.name)
				.string("file", relative_display_path(&consumer.file, root))
				.usize("line", consumer.block.opening.start.line)
				.usize("column", consumer.block.opening.start.column)
				.str("type", kind)
				.str("status", status)
				.strings("transformers", transformers)
				.build()
		})
		.collect();

	let provider_count = providers.len();
	let consumer_count = consumers.len();
	let output = JsonObj::new()
		.values("providers", providers)
		.values("consumers", consumers)
		.val(
			"summary",
			JsonObj::new()
				.usize("providers", provider_count)
				.usize("consumers", consumer_count)
				.build(),
		)
		.values("diagnostics", diagnostics)
		.build();
	println!("{output}");

	if has_errors {
		return Err(validation_failed());
	}

	Ok(())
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
	use std::io::Write as _;

	let ctx = scan_for_list(args, root)?;

	let filter_pattern = namespace_filter.map(|ns| format!("{ns}.*"));
	let matches_ns = |name: &str| {
		filter_pattern
			.as_deref()
			.is_none_or(|pattern| block_matches_pattern(name, pattern))
	};

	let raw_names: Vec<_> = ctx
		.project
		.providers
		.keys()
		.filter(|name| matches_ns(name))
		.collect();
	let provider_names: Vec<_> = sort_indices(raw_names.len(), &mut |a, b| {
		raw_names[a].cmp(raw_names[b])
	})
	.into_iter()
	.map(|i| raw_names[i])
	.collect();

	if matches!(format, OutputMode::Json) {
		return run_list_json(args, root, &ctx, &provider_names, filter_pattern.as_deref());
	}

	let has_errors = report_diagnostics(args, &ctx, root);
	let stdout = std::io::stdout();
	let mut out = std::io::BufWriter::new(stdout.lock());

	let filtered_consumers: Vec<_> = ctx
		.project
		.consumers
		.iter()
		.filter(|consumer| matches_ns(&consumer.block.name))
		.collect();

	if provider_names.is_empty() && filtered_consumers.is_empty() {
		writeln!(out, "No provider or consumer blocks found.")?;
		out.flush()?;

		return if has_errors {
			Err(validation_failed())
		} else {
			Ok(())
		};
	}

	// Providers
	if !provider_names.is_empty() {
		writeln!(out, "{}", styled!(stdout, "Providers:", bold))?;
		let consumer_counts = count_consumers_by_name(&ctx);

		for name in &provider_names {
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

		for consumer in &filtered_consumers {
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

			let (sigil, status) = match consumer.block.r#type {
				BlockType::Consumer => {
					let has_provider = ctx.project.providers.contains_key(&consumer.block.name);
					let status = if has_provider { "linked" } else { "orphan" };
					("=", status)
				}
				BlockType::Inline => ("~", "inline"),
				BlockType::Provider => ("@", "provider"),
				_ => ("?", "unknown"),
			};

			write!(
				out,
				"  {sigil}{} {rel}:{}",
				consumer.block.name, consumer.block.opening.start.line
			)?;
			for (idx, transformer) in consumer.block.transformers.iter().enumerate() {
				if idx == 0 {
					out.write_all(b" |")?;
				} else {
					out.write_all(b"|")?;
				}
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
	out.flush()?;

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
	let options = validation_options(args);
	let report = mdt_core::info::info_report_with_remote_options(
		root,
		&options,
		remote_options_from_args(args, false),
	)?;

	let configured_template_dirs_display = if report.templates.configured_dirs.is_empty() {
		"default scan (*.t.md)".to_string()
	} else {
		report.templates.configured_dirs.join(", ")
	};

	match format {
		OutputMode::Json => {
			println!("{}", report.to_json_pretty());
		}
		OutputMode::Text => {
			println!("{}", styled!(stdout, "mdt info", bold));

			print_section("Project");
			print_field("Project root", &report.project.root);
			print_field("Resolved config", &report.project.resolved_config);

			print_section("Blocks");
			print_field("Providers", report.blocks.providers);
			print_field("Consumers", report.blocks.consumers);
			print_field("Orphan consumers", report.blocks.orphan_consumers);
			print_field("Unused providers", report.blocks.unused_providers);

			print_section("Data");
			print_field("Namespaces", report.data.namespace_count);
			if report.data.namespaces.is_empty() {
				print_field("Source files", "none");
			} else {
				for source in &report.data.namespaces {
					println!(
						"{:<28} {} [{}] -> {}",
						"source", source.namespace, source.kind, source.location
					);
				}
			}

			print_section("Templates");
			print_field("Template files", report.templates.file_count);
			print_field("Configured dirs", configured_template_dirs_display);
			print_field(
				"Canonical hints",
				report.templates.canonical_hints.join(", "),
			);
			if !report.templates.namespaces.is_empty() {
				print_field("Namespaces", report.templates.namespaces.len());
				for ns in &report.templates.namespaces {
					let mut details = format!("{} [{}] -> {}", ns.namespace, ns.kind, ns.location);
					if let Some(rev) = &ns.resolved_rev {
						let short = &rev[..rev.len().min(12)];
						details.push_str(" (");
						details.push_str(short);
						details.push(')');
					} else if let Some(sha) = &ns.sha256 {
						let short = &sha[..sha.len().min(12)];
						details.push_str(" (sha256:");
						details.push_str(short);
						details.push(')');
					}
					if let Some(cached) = ns.cached {
						details.push_str(if cached { " [cached]" } else { " [not cached]" });
					}
					println!("{:<28} {details}", "namespace");
				}
			}
			if report.templates.discovered_files.is_empty() {
				print_field("Discovered files", "none");
			} else {
				for file in &report.templates.discovered_files {
					println!("{:<28} {file}", "template file");
				}
			}

			print_section("Diagnostics");
			print_field("Total", report.diagnostics.total);
			print_field("Errors", report.diagnostics.errors);
			print_field("Warnings", report.diagnostics.warnings);
			print_field(
				"Missing providers",
				report.diagnostics.missing_provider_count,
			);
			if report.diagnostics.missing_provider_names.is_empty() {
				print_field("Missing names", "none");
			} else {
				print_field(
					"Missing names",
					report.diagnostics.missing_provider_names.join(", "),
				);
			}

			print_section("Cache");
			print_field("Artifact path", &report.cache.path);
			let cache_status = if !report.cache.artifact.exists {
				"missing"
			} else if !report.cache.artifact.readable {
				"unreadable"
			} else if !report.cache.artifact.valid {
				"invalid"
			} else {
				"ok"
			};

			print_field("Artifact status", cache_status);
			if let Some(schema) = report.cache.schema_version {
				let status = if report.cache.compatibility.schema_supported {
					"supported"
				} else {
					"unsupported"
				};
				print_field_args("Schema version", format_args!("{schema} ({status})"));
			} else {
				print_field("Schema version", "unknown");
			}
			print_field(
				"Project key match",
				if report.cache.compatibility.project_key_matches {
					"yes"
				} else {
					"no"
				},
			);
			print_field(
				"Hash verification",
				if report.cache.compatibility.hash_verification_enabled {
					"enabled"
				} else {
					"disabled"
				},
			);
			print_field("Scans recorded", report.cache.scan_count);
			print_field_args(
				"Full project hits",
				format_args!(
					"{} ({})",
					report.cache.full_project_hit_count, report.cache.full_project_hit_rate
				),
			);
			print_field_args(
				"File reuse totals",
				format_args!(
					"{} reused / {} reparsed ({})",
					report.cache.reused_file_count_total,
					report.cache.reparsed_file_count_total,
					report.cache.file_reuse_rate
				),
			);
			if let Some(last_scan) = &report.cache.last_scan {
				print_field(
					"Last scan mode",
					if last_scan.full_project_hit {
						"full cache hit"
					} else {
						"incremental reuse"
					},
				);
				print_field_args(
					"Last scan files",
					format_args!(
						"{} reused / {} reparsed / {} total",
						last_scan.reused_files, last_scan.reparsed_files, last_scan.total_files
					),
				);
				print_field("Last scan unix ms", last_scan.timestamp_unix_ms);
			} else {
				print_field("Last scan", "none");
			}
		}
	}

	Ok(())
}

#[inline(never)]
fn run_doctor(
	args: &MdtCli,
	root: &Path,
	format: OutputMode,
) -> Result<(), Box<dyn std::error::Error>> {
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
			println!("{}", styled!(stdout, "mdt doctor", bold));
			for check in &report.checks {
				let tag = match check.status {
					DoctorStatus::Pass => styled!(stdout, check.status.tag(), green_bold),
					DoctorStatus::Warn => styled!(stdout, check.status.tag(), yellow_bold),
					DoctorStatus::Fail => styled!(stdout, check.status.tag(), red_bold),
					DoctorStatus::Skip => {
						Styled {
							prefix: "",
							suffix: "",
							value: check.status.tag(),
							enabled: false,
						}
					}
				};
				println!("[{tag}] {:<22} {}", check.title, check.message);

				if let Some(hint) = &check.hint {
					println!("       hint: {hint}");
				}
			}

			println!();
			println!(
				"summary: {} pass, {} warn, {} fail, {} skip",
				report.summary.pass, report.summary.warn, report.summary.fail, report.summary.skip
			);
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
		let (root_key, include_type) = match self {
			Self::McpServersPlain => ("mcpServers", false),
			Self::McpServersStdio => ("mcpServers", true),
			Self::VsCodeServersStdio => ("servers", true),
		};
		let mut server = JsonObj::new()
			.str("command", "mdt")
			.str_slice("args", &["mcp"]);
		if include_type {
			server = server.str("type", "stdio");
		}
		JsonObj::new()
			.val(root_key, JsonObj::new().val("mdt", server.build()).build())
			.build()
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

fn assistant_profile(assistant: Assistant) -> AssistantProfile {
	match assistant {
		Assistant::Generic => {
			AssistantProfile {
				id: "generic",
				display_name: "Generic MCP client",
				skills_dir: Some(".agents/skills"),
				mcp_config_file: Some("your client's MCP settings (stdio server)"),
				mcp_install_command: None,
				mcp_config: Some(McpConfigKind::McpServersPlain),
				notes: &[
					"Add the MCP snippet to any client that supports stdio MCP servers. The \
					 server's project root is the directory it starts in; add `--path <repo>` to \
					 `args` for a user-level config.",
					"`.agents/skills` is a shared project skills directory; check which directory \
					 your agent loads skills from. Agents without skill support can still learn \
					 mdt from `mdt skill` when the guidance above is in AGENTS.md.",
				],
			}
		}
		Assistant::Claude => {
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
					"`claude mcp add ... --scope project` writes `.mcp.json` at the repository \
					 root; commit it to share the server with your team.",
					"`mdt skill --install .claude/skills` adds the skill for this project; use \
					 `~/.claude/skills` to install it for every project.",
				],
			}
		}
		Assistant::Cursor => {
			AssistantProfile {
				id: "cursor",
				display_name: "Cursor",
				skills_dir: None,
				mcp_config_file: Some(".cursor/mcp.json"),
				mcp_install_command: None,
				mcp_config: Some(McpConfigKind::McpServersPlain),
				notes: &[
					"Use `.cursor/mcp.json` for this project or `~/.cursor/mcp.json` for every \
					 project.",
					"Add the guidance above to `.cursor/rules` or AGENTS.md so agents load the \
					 skill with `mdt skill` before editing docs.",
				],
			}
		}
		Assistant::Copilot => {
			AssistantProfile {
				id: "copilot",
				display_name: "GitHub Copilot (VS Code)",
				skills_dir: Some(".github/skills"),
				mcp_config_file: Some(".vscode/mcp.json"),
				mcp_install_command: None,
				mcp_config: Some(McpConfigKind::VsCodeServersStdio),
				notes: &[
					"VS Code reads `.vscode/mcp.json`, which keys servers by `servers` (not \
					 `mcpServers`).",
					"`mdt skill --install .github/skills` adds the skill for Copilot agents in \
					 this repository.",
				],
			}
		}
		Assistant::Pi => {
			AssistantProfile {
				id: "pi",
				display_name: "Pi",
				skills_dir: Some(".pi/skills"),
				mcp_config_file: None,
				mcp_install_command: None,
				mcp_config: None,
				notes: &[
					"Pi has no built-in MCP client, so it works with mdt through the CLI and the \
					 skill.",
					"Install the skill with `mdt skill --install .pi/skills`, or from npm with \
					 `pi install npm:@m-d-t/skills`.",
				],
			}
		}
	}
}

#[inline(never)]
fn run_assist(
	assistant: Assistant,
	format: OutputMode,
) -> Result<(), Box<dyn std::error::Error>> {
	let profile = assistant_profile(assistant);

	match format {
		OutputMode::Json => {
			let skill_install = profile
				.skills_dir
				.map(|dir| format!("mdt skill --install {dir}"));
			let payload = JsonObj::new()
				.str("id", profile.id)
				.str("assistant", profile.display_name)
				.val(
					"strategy",
					JsonObj::new()
						.str("type", "official-profile")
						.str("scope", "config-snippets-and-guidance")
						.str(
							"summary",
							"mdt ships assistant setup presets and repo-local guidance, not a \
							 plugin marketplace.",
						)
						.build(),
				)
				.val(
					"skill",
					JsonObj::new()
						.str("print_command", "mdt skill")
						.null_or_string("install_command", skill_install)
						.build(),
				)
				.null_or_str("mcp_config_file", profile.mcp_config_file)
				.null_or_str("mcp_install_command", profile.mcp_install_command)
				.null_or_val(
					"mcp_config",
					profile.mcp_config.map(McpConfigKind::to_json_value),
				)
				.str_slice("repo_guidance", ASSISTANT_GUIDANCE)
				.str_slice("notes", profile.notes)
				.build();
			println!("{}", serde_json::to_string_pretty(&payload)?);
		}
		OutputMode::Text => {
			println!("{}", styled!(stdout, "mdt assist", bold));
			println!();
			println!("Assistant: {}", profile.display_name);
			println!();
			println!("Load the mdt skill:");
			if let Some(dir) = profile.skills_dir {
				println!("  mdt skill --install {dir}");
				println!("  (or run `mdt skill` to print it into the conversation)");
			} else {
				println!("  mdt skill");
			}

			println!();
			println!("MCP server:");
			if let (Some(file), Some(config)) = (profile.mcp_config_file, profile.mcp_config) {
				if let Some(command) = profile.mcp_install_command {
					println!("  {command}");
					println!("  or add to {file}:");
				} else {
					println!("  add to {file}:");
				}

				println!("{}", config.pretty_json());
			} else {
				println!("  not supported by {}", profile.display_name);
			}

			println!();
			println!("Suggested repo-local guidance:");
			for text in ASSISTANT_GUIDANCE {
				println!("- {text}");
			}

			println!();
			println!("Notes for {}:", profile.display_name);
			for text in profile.notes {
				println!("- {text}");
			}
		}
	}

	Ok(())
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
			let outcome = hook::install(root, force)?;
			match outcome {
				hook::InstallOutcome::Installed(path) => {
					println!(
						"Installed the mdt pre-commit hook at {}",
						display_path(&path)
					);
				}
				hook::InstallOutcome::AlreadyInstalled(path) => {
					println!(
						"The mdt pre-commit hook at {} is already installed",
						display_path(&path)
					);
				}
				hook::InstallOutcome::Replaced(path) => {
					println!(
						"Replaced the existing pre-commit hook at {}",
						display_path(&path)
					);
				}
			}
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
