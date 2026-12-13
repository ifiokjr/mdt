use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::UNIX_EPOCH;

use serde_json::Map;
use serde_json::Value;

use crate::MdtError;
use crate::MdtResult;
use crate::glob::Glob;
use crate::glob::GlobError;
use crate::glob::GlobMatcher;

/// Default maximum file size in bytes (10 MB).
pub const DEFAULT_MAX_FILE_SIZE: u64 = 10 * 1024 * 1024;

/// Supported config file locations in discovery order (highest precedence
/// first).
pub const CONFIG_FILE_CANDIDATES: [&str; 3] = ["mdt.toml", ".mdt.toml", ".config/mdt.toml"];

/// Data source entry for a `[data]` namespace.
///
/// Backward-compatible string entries are supported:
///
/// ```toml
/// [data]
/// pkg = "package.json"
/// ```
///
/// Typed entries can provide an explicit format:
///
/// ```toml
/// [data]
/// release = { path = "release-info", format = "json" }
/// ```
///
/// Script-backed entries can execute commands and optionally cache output
/// based on watched files:
///
/// ```toml
/// [data]
/// version = { command = "cat VERSION", format = "text", watch = ["VERSION"] }
/// ```
#[derive(Debug, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum DataSource {
	Path(PathBuf),
	Typed(TypedDataSource),
	Script(ScriptDataSource),
}

impl DataSource {
	/// Returns the explicit format override (if configured) for typed or script
	/// entries.
	pub fn format(&self) -> Option<&str> {
		match self {
			Self::Path(_) => None,
			Self::Typed(typed) => Some(typed.format.as_str()),
			Self::Script(script) => script.format.as_deref(),
		}
	}
}

/// Typed data source configuration for `[data]` entries.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct TypedDataSource {
	pub path: PathBuf,
	pub format: String,
}

/// Script-backed data source configuration for `[data]` entries.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ScriptDataSource {
	pub command: String,
	pub format: Option<String>,
	pub watch: Vec<PathBuf>,
}

/// Configuration loaded from an `mdt.toml` file.
///
/// ```toml
/// [data]
/// package = "package.json"
/// cargo = "Cargo.toml"
///
/// [exclude]
/// patterns = ["vendor/", "generated/", "*.generated.md"]
/// markdown_codeblocks = true
/// blocks = ["internalOnly"]
///
/// [include]
/// patterns = ["docs/**/*.rs"]
///
/// [templates]
/// paths = ["shared/templates"]
///
/// [padding]
/// before = 1
/// after = 1
///
/// [[formatters]]
/// command = "dprint fmt --stdin \"{{ filePath }}\""
/// patterns = ["**"]
/// ignore = ["**/*.snap"]
///
/// disable_gitignore = false
/// ```
#[derive(Debug)]
pub struct MdtConfig {
	/// Map of namespace name to relative file path for data sources.
	pub data: BTreeMap<String, DataSource>,
	/// Exclusion configuration using gitignore-style patterns.
	pub exclude: ExcludeConfig,
	/// Inclusion configuration — additional glob patterns to scan.
	pub include: IncludeConfig,
	/// Template paths — additional directories to search for `*.t.md` files.
	pub templates: TemplatesConfig,
	/// Maximum file size in bytes to scan. Files larger than this are skipped.
	/// Defaults to 10 MB.
	pub max_file_size: u64,
	/// Padding configuration controlling blank lines between tags and content.
	/// Omitted keys default to `0`, so an absent section and a present one
	/// with omitted keys behave identically: content starts on the line after
	/// the opening tag and the closing tag starts on its own line.
	pub padding: Option<PaddingConfig>,
	/// Internal formatting applied to block content, independent of any
	/// external `[[formatters]]` pipeline.
	pub format: FormatConfig,
	/// Ordered formatter pipeline entries used to normalize full-file output.
	/// Each matching formatter reads the candidate file from stdin and writes
	/// the full replacement content to stdout.
	pub formatters: Vec<FormatterConfig>,
	/// When true, `.gitignore` files are not used for filtering. By default
	/// (`false`), mdt respects `.gitignore` patterns and skips files that
	/// would be ignored by git. Set to `true` when working outside a git
	/// repository or when you want full control over which files are
	/// scanned — in that case, use `[exclude]` patterns instead.
	pub disable_gitignore: bool,
	/// Check comparison configuration controlling how `mdt check` compares
	/// expected vs actual block content.
	pub check: CheckConfig,
}

/// Configuration for the `mdt check` comparison behavior.
///
/// ```toml
/// [check]
/// comparison = "lenient"
/// ```
///
/// When `comparison` is `"lenient"`, `mdt check` trims trailing whitespace
/// on every line and collapses runs of blank lines before comparing expected
/// and actual block content. It does not normalize indentation, table
/// padding, or JSON layout; use `[format] tables` or `[[formatters]]` for
/// those.
///
/// `mdt update` always writes exact bytes regardless of this setting.
#[derive(Debug, Clone, Default)]
pub struct CheckConfig {
	/// Comparison mode: `"strict"` (default) or `"lenient"`.
	pub comparison: ComparisonMode,
}

/// How `mdt check` compares expected vs actual content.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ComparisonMode {
	/// Byte-for-byte comparison (default).
	#[default]
	Strict,
	/// Whitespace-normalized comparison. Ignores differences in blank line
	/// count, trailing whitespace, and other insignificant whitespace so
	/// formatter rewrites do not cause false staleness.
	Lenient,
}

/// Configuration for mdt's internal formatting of block content.
///
/// ```toml
/// [format]
/// tables = true
/// ```
///
/// Internal formatting runs inside block boundaries only — never on text
/// outside blocks and never inside fenced code blocks — and happens before
/// transformers and padding. It mirrors what markdown formatters such as
/// dprint do to tables, so template files and formatter-owned output files
/// converge byte-for-byte without ignoring either side.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FormatConfig {
	/// Named rule set. `"dprint-markdown"` turns on every `[format]` rule
	/// mdt implements; an explicit rule key overrides the preset for that
	/// rule alone.
	pub preset: Option<FormatPreset>,
	/// Align GFM table columns inside block content (unset: follow the
	/// preset, else off).
	///
	/// When on, `mdt update` also rewrites provider blocks in `*.t.md`
	/// files whose tables are unaligned, so templates and their consumers
	/// carry identical table bytes.
	pub tables: Option<bool>,
	/// Trim trailing whitespace from every line of block content, outside
	/// fenced code blocks (unset: follow the preset, else off).
	pub trailing_whitespace: Option<bool>,
}

/// Named `[format]` rule sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatPreset {
	/// The rules mdt implements that dprint-plugin-markdown also applies to
	/// block content: `tables` and `trailing_whitespace`.
	DprintMarkdown,
}

/// `[format]` rules with `preset` defaults applied: an unset rule follows
/// the preset; an explicit key always wins.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResolvedFormatRules {
	/// Align GFM table columns (see [`FormatConfig::tables`]).
	pub tables: bool,
	/// Trim trailing whitespace outside fenced code blocks.
	pub trailing_whitespace: bool,
}

impl FormatConfig {
	/// Resolve the preset defaults against the explicit rule keys.
	pub fn resolved(&self) -> ResolvedFormatRules {
		let preset = matches!(self.preset, Some(FormatPreset::DprintMarkdown));

		ResolvedFormatRules {
			tables: self.tables.unwrap_or(preset),
			trailing_whitespace: self.trailing_whitespace.unwrap_or(preset),
		}
	}
}

/// Controls the number of blank lines between a tag and its content.
///
/// - `false` — Content appears inline with the tag (no newline separator).
/// - `0` — Content starts on the very next line (one newline, no blank lines).
/// - `1` — One blank line between the tag and content.
/// - `2` — Two blank lines, and so on.
///
/// When used in source code files with comment prefixes (e.g., `//!`, `///`),
/// blank lines include the comment prefix to maintain valid syntax.
#[derive(Debug, Clone)]
#[non_exhaustive]
#[allow(variant_size_differences)]
pub enum PaddingValue {
	/// `false` disables padding (inline). `true` is treated as 1 blank line.
	Bool(bool),
	/// Number of blank lines (0 = next line, 1 = one blank line, etc.).
	Lines(u32),
}

impl PaddingValue {
	/// Returns the number of blank lines to add, or `None` if padding is
	/// disabled (`false`).
	pub fn line_count(&self) -> Option<u32> {
		match self {
			Self::Bool(false) => None,
			Self::Bool(true) => Some(1),
			Self::Lines(n) => Some(*n),
		}
	}
}

impl Default for PaddingValue {
	fn default() -> Self {
		Self::Lines(0)
	}
}

/// Configuration for padding between block tags and their content.
///
/// ```toml
/// [padding]
/// before = 1
/// after = 1
/// ```
///
/// An omitted key and an absent section behave the same: content on the
/// next line, no blank lines. Padding applies only when configured — write
/// `1` (or more) for blank lines, or `false` for content inline with the
/// tag.
#[derive(Debug, Clone)]
pub struct PaddingConfig {
	/// Blank lines between the opening tag and the content.
	pub before: PaddingValue,
	/// Blank lines between the content and the closing tag.
	pub after: PaddingValue,
}

/// <!-- {=mdtFormatterPipelineDocs|trim|linePrefix:"/// ":true} -->
/// `[[formatters]]` entries run your formatter inside `mdt update` and `mdt check`. `mdt update` writes formatted files, and `mdt check` compares against formatted output, so the `mdt update` → formatter → `mdt check` loop settles instead of reporting stale blocks after every format.
///
/// ```toml
/// [[formatters]]
/// command = "dprint fmt --stdin \"{{ filePath }}\""
/// patterns = ["**/*.md"]
/// ignore = ["**/*.t.md"]
/// ```
///
/// Each matching entry:
///
/// - reads the whole file on stdin and writes the formatted file to stdout
/// - runs from the project root through `sh -c` (`cmd /C` on Windows)
/// - runs after block injection in `mdt update`, and before comparison in `mdt check`
/// - runs in declaration order when several entries match the same file
///
/// `command` can use three placeholders. mdt passes their values as the environment variables `MDT_FILE_PATH`, `MDT_RELATIVE_FILE_PATH`, and `MDT_ROOT_DIRECTORY`, so the shell never parses a file name. Keep placeholders inside double quotes; inside single quotes they stay literal.
///
/// - `{{ filePath }}`: absolute path of the file being formatted
/// - `{{ relativeFilePath }}`: path relative to the project root
/// - `{{ rootDirectory }}`: absolute project root
///
/// `patterns` and `ignore` are ordered lists of plain globs, not gitignore patterns. A `!` entry negates an earlier match. `vendor/` matches nothing inside the directory; write `vendor/**`.
///
/// A formatter that fails or exits non-zero is an error (exit status 2); mdt never falls back to unformatted output. Without `[[formatters]]`, mdt runs no formatter.
///
/// Keep `*.t.md` files out of formatter scope, both in `ignore` and in the formatter's own config (dprint `excludes`, `.prettierignore`): markdown formatters rewrite provider text such as `#` lines and `**` globs. `[format] tables = true` removes the table-alignment half of that fight — mdt aligns tables inside blocks itself, the same way dprint does, in templates and outputs alike, so the formatter finds nothing left to change. CI must install the same formatter versions you use locally.
/// <!-- {/mdtFormatterPipelineDocs} -->
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct FormatterConfig {
	/// Shell command that reads file content from stdin and writes formatted
	/// content to stdout.
	pub command: String,
	/// Glob patterns relative to the project root that determine which files
	/// this formatter applies to.
	pub patterns: Vec<String>,
	/// Glob patterns relative to the project root that should be excluded from
	/// this formatter, even if they match `patterns`.
	pub ignore: Vec<String>,
}

/// Precompiled glob rules for a formatter's `patterns` or `ignore` list.
///
/// Compiling a [`Glob`] matcher per pattern per file made formatter routing
/// O(patterns × files) compilations; compile the rules once and reuse the
/// matchers across every file instead.
#[derive(Debug, Clone, Default)]
pub struct FormatterRuleSet {
	matchers: Vec<(GlobMatcher, bool)>,
}

impl FormatterRuleSet {
	/// Compile an ordered pattern list. A leading `!` marks a negated
	/// pattern. Invalid globs are skipped, matching the lenient historical
	/// behavior (config load rejects them outright via validation).
	#[must_use]
	pub fn compile(patterns: &[String]) -> Self {
		let matchers = patterns
			.iter()
			.filter_map(|pattern| {
				let (glob_pattern, negated) = match pattern.strip_prefix('!') {
					Some(rest) => (rest, true),
					None => (pattern.as_str(), false),
				};

				Glob::new(glob_pattern)
					.ok()
					.map(|glob| (glob.into_matcher(), negated))
			})
			.collect();

		Self { matchers }
	}

	/// Ordered last-match-wins matching with `!` negation, matching
	/// gitignore-style semantics.
	#[must_use]
	pub fn is_match(&self, key: &str) -> bool {
		let mut matched = false;

		for (matcher, negated) in &self.matchers {
			if matcher.is_match_str(key) {
				matched = !negated;
			}
		}

		matched
	}
}

const DATA_CACHE_SCHEMA_VERSION: u32 = 1;
const DATA_CACHE_FILE_NAME: &str = "data-v1.json";

#[derive(Debug, Clone, Default)]
struct DataScriptCache {
	entries: Vec<(String, ScriptCacheEntry)>,
}

#[derive(Debug, Clone)]
struct ScriptCacheEntry {
	command: String,
	format: String,
	watch: Vec<String>,
	watch_fingerprints: Vec<(String, WatchFingerprint)>,
	value: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WatchFingerprint {
	/// Whether the watched path is an existing file. Script output is only
	/// cached while every watched path is one; a typo, glob, or directory
	/// could never signal a change.
	exists: bool,
	size: u64,
	modified_unix_ms: u64,
	changed_unix_ns: u64,
}

impl DataScriptCache {
	fn get(&self, key: &str) -> Option<&ScriptCacheEntry> {
		self.entries
			.iter()
			.find(|entry| entry.0 == key)
			.map(|(_, v)| v)
	}

	fn insert(&mut self, key: String, entry: ScriptCacheEntry) {
		if let Some(existing) = self.entries.iter_mut().find(|entry| entry.0 == key) {
			existing.1 = entry;
		} else {
			self.entries.push((key, entry));
			crate::sort::sort_slice_by(&mut self.entries, |a, b| a.0.cmp(&b.0));
		}
	}

	fn from_json(value: Value) -> Option<Self> {
		let Value::Object(root) = value else {
			return None;
		};
		let mut schema_ok = false;
		let mut raw_entries = None;
		for (k, v) in map_into_vec(root) {
			match k.as_str() {
				"schema_version" => {
					schema_ok = v.as_u64() == Some(u64::from(DATA_CACHE_SCHEMA_VERSION));
				}
				"entries" => raw_entries = Some(v),
				_ => {}
			}
		}
		if !schema_ok {
			return None;
		}
		let Value::Object(entries_map) = raw_entries? else {
			return None;
		};
		let entries = map_into_vec(entries_map)
			.into_iter()
			.map(|(ns, raw)| Some((ns, ScriptCacheEntry::from_json(raw)?)))
			.collect::<Option<Vec<_>>>()?;
		Some(Self { entries })
	}
}

impl ScriptCacheEntry {
	fn from_json(value: Value) -> Option<Self> {
		let Value::Object(obj) = value else {
			return None;
		};
		let mut command = None;
		let mut format = None;
		let mut watch = None;
		let mut watch_fingerprints = None;
		let mut val = None;
		for (k, v) in map_into_vec(obj) {
			match k.as_str() {
				"command" => {
					if let Value::String(s) = v {
						command = Some(s);
					}
				}
				"format" => {
					if let Value::String(s) = v {
						format = Some(s);
					}
				}
				"watch" => {
					if let Value::Array(raw_watch) = v {
						let mut items = Vec::with_capacity(raw_watch.len());
						for item in raw_watch {
							let Value::String(s) = item else {
								return None;
							};
							items.push(s);
						}
						watch = Some(items);
					}
				}
				"watch_fingerprints" => {
					if let Value::Object(raw_fps) = v {
						let parsed = map_into_vec(raw_fps)
							.into_iter()
							.map(|(path, raw_fp)| {
								Some((path, WatchFingerprint::from_json(&raw_fp)?))
							})
							.collect::<Option<Vec<_>>>()?;
						watch_fingerprints = Some(parsed);
					}
				}
				"value" => val = Some(v),
				_ => {}
			}
		}
		Some(Self {
			command: command?,
			format: format?,
			watch: watch?,
			watch_fingerprints: watch_fingerprints?,
			value: val?,
		})
	}
}

impl WatchFingerprint {
	fn from_json(value: &Value) -> Option<Self> {
		let obj = value.as_object()?;
		Some(Self {
			exists: obj.get("exists")?.as_bool()?,
			size: obj.get("size")?.as_u64()?,
			modified_unix_ms: obj.get("modified_unix_ms")?.as_u64()?,
			changed_unix_ns: match obj.get("changed_unix_ns") {
				Some(v) => v.as_u64()?,
				None => 0,
			},
		})
	}
}

fn data_cache_path(root: &Path) -> PathBuf {
	root.join(".mdt").join("cache").join(DATA_CACHE_FILE_NAME)
}

#[cold]
#[inline(never)]
fn load_script_cache(root: &Path) -> DataScriptCache {
	std::fs::read_to_string(data_cache_path(root))
		.ok()
		.and_then(|text| serde_json::from_str::<Value>(&text).ok())
		.and_then(DataScriptCache::from_json)
		.unwrap_or_default()
}

#[cold]
#[inline(never)]
fn save_script_cache(root: &Path, cache: &DataScriptCache) {
	let mut out = String::with_capacity(64 + cache.entries.len() * 192);
	let _ = write!(
		out,
		"{{\"schema_version\":{DATA_CACHE_SCHEMA_VERSION},\"entries\":{{"
	);
	for (i, (ns, entry)) in cache.entries.iter().enumerate() {
		let Ok(value_json) = serde_json::to_string(&entry.value) else {
			return;
		};
		if i > 0 {
			out.push(',');
		}
		crate::doctor::push_json_str(&mut out, ns);
		out.push_str(":{\"command\":");
		crate::doctor::push_json_str(&mut out, &entry.command);
		out.push_str(",\"format\":");
		crate::doctor::push_json_str(&mut out, &entry.format);
		out.push_str(",\"watch\":[");
		for (j, watch_path) in entry.watch.iter().enumerate() {
			if j > 0 {
				out.push(',');
			}
			crate::doctor::push_json_str(&mut out, watch_path);
		}
		out.push_str("],\"watch_fingerprints\":{");
		for (j, (path, fp)) in entry.watch_fingerprints.iter().enumerate() {
			if j > 0 {
				out.push(',');
			}
			crate::doctor::push_json_str(&mut out, path);
			let _ = write!(
				out,
				":{{\"exists\":{},\"size\":{},\"modified_unix_ms\":{},\"changed_unix_ns\":{}}}",
				fp.exists, fp.size, fp.modified_unix_ms, fp.changed_unix_ns
			);
		}
		out.push_str("},\"value\":");
		out.push_str(&value_json);
		out.push('}');
	}
	out.push_str("}}");
	let _ = crate::remote::write_file_atomic(&data_cache_path(root), out.as_bytes());
}

fn normalize_path_key(path: &Path) -> String {
	path.to_string_lossy().replace('\\', "/")
}

#[cold]
#[inline(never)]
fn validate_formatters(formatters: &[FormatterConfig]) -> MdtResult<()> {
	for formatter in formatters {
		if formatter.patterns.is_empty() {
			return Err(MdtError::ConfigParse(
				"each [[formatters]] entry must define at least one pattern".to_string(),
			));
		}

		for (label, list) in [
			("invalid formatter pattern", &formatter.patterns),
			("invalid formatter ignore pattern", &formatter.ignore),
		] {
			for pattern in list {
				validate_formatter_pattern(pattern).map_err(|e| {
					MdtError::ConfigParse(format!(
						"{label} `{pattern}` for command `{}`: {e}",
						formatter.command
					))
				})?;
			}
		}
	}

	Ok(())
}

fn validate_formatter_pattern(pattern: &str) -> Result<(), GlobError> {
	let glob_pattern = pattern.strip_prefix('!').unwrap_or(pattern);
	Glob::new(glob_pattern).map(|_| ())
}

fn watch_fingerprint(path: &Path) -> WatchFingerprint {
	match std::fs::metadata(path) {
		Ok(metadata) if metadata.is_file() => {
			WatchFingerprint {
				exists: true,
				size: metadata.len(),
				modified_unix_ms: metadata
					.modified()
					.ok()
					.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
					.and_then(|duration| duration.as_millis().try_into().ok())
					.unwrap_or(0),
				changed_unix_ns: crate::index_cache::changed_unix_ns(&metadata),
			}
		}

		_ => {
			WatchFingerprint {
				exists: false,
				size: 0,
				modified_unix_ms: 0,
				changed_unix_ns: 0,
			}
		}
	}
}

/// Controls filtering of mdt tags inside fenced code blocks in source files.
///
/// Can be:
/// - `false` (default): process tags in all code blocks normally.
/// - `true`: skip mdt tags inside **all** fenced code blocks.
/// - A string (e.g., `"ignore"`): skip tags in code blocks whose info string
///   contains the given string (e.g., `` ```rust,ignore ``).
/// - An array of strings: skip tags in code blocks whose info string contains
///   **any** of the given strings.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum CodeBlockFilter {
	/// `true` to skip all code blocks, `false` to process normally.
	Bool(bool),
	/// Skip code blocks whose info string contains any of these strings.
	InfoStrings(Vec<String>),
	/// Skip code blocks whose info string contains this string.
	InfoString(String),
}

impl Default for CodeBlockFilter {
	fn default() -> Self {
		Self::Bool(false)
	}
}

impl CodeBlockFilter {
	/// Returns `true` if code block filtering is enabled in any form.
	#[must_use]
	#[inline]
	pub fn is_enabled(&self) -> bool {
		match self {
			Self::Bool(b) => *b,
			Self::InfoString(_) => true,
			Self::InfoStrings(v) => !v.is_empty(),
		}
	}

	/// Returns `true` if a code block with the given info string should have
	/// its mdt tags skipped.
	#[must_use]
	#[inline]
	pub fn should_skip(&self, info_string: &str) -> bool {
		match self {
			Self::Bool(b) => *b,
			Self::InfoString(s) => info_string.contains(s.as_str()),
			Self::InfoStrings(v) => v.iter().any(|s| info_string.contains(s.as_str())),
		}
	}
}

/// Configuration for excluding files and directories from scanning.
///
/// Patterns follow gitignore syntax and are applied on top of any `.gitignore`
/// rules (unless `disable_gitignore` is set). Supports negation (`!pattern`),
/// directory markers (trailing `/`), and all standard gitignore wildcards.
#[derive(Debug, Default)]
pub struct ExcludeConfig {
	/// Gitignore-style patterns for files and directories to skip during
	/// scanning. These are relative to the project root.
	///
	/// Examples: `"build/"`, `"*.generated.md"`, `"!important.md"`.
	pub patterns: Vec<String>,
	/// Controls whether mdt tags inside fenced code blocks are processed.
	///
	/// - `false` (default): tags in code blocks are processed normally.
	/// - `true`: tags inside **all** fenced code blocks are skipped.
	/// - A string (e.g., `"ignore"`): tags in code blocks whose info string
	///   contains the given string are skipped.
	/// - An array of strings: tags in code blocks whose info string contains
	///   **any** of the given strings are skipped.
	pub markdown_codeblocks: CodeBlockFilter,
	/// Block names to exclude from processing. Any provider or consumer
	/// block whose name appears in this list is completely ignored — it
	/// won't be scanned, matched, or updated.
	pub blocks: Vec<String>,
}

/// Configuration for including additional files in scanning.
#[derive(Debug, Default)]
pub struct IncludeConfig {
	/// Additional glob patterns for files to scan.
	/// These are relative to the project root.
	pub patterns: Vec<String>,
}

/// Source definition for a `[templates.namespaces]` entry.
///
/// Supports four forms:
///
/// - Local directory or `*.t.md` file shorthand:
///   `cli = ".templates/cli"` or `api = ".templates/api.t.md"`
/// - Local directory or `*.t.md` file with options:
///   `cli = { path = ".templates/cli", vars = { env = "prod" } }`
/// - Git repository (pinned by `rev`, `tag`, or `branch`, with optional `path`):
///   `org = { git = "https://github.com/acme/templates.git", tag = "v1.0.0", path = ".templates" }`
/// - Remote HTTP(S) `*.t.md` URL (with optional `sha256` checksum):
///   `legal = { url = "https://example.com/license.t.md", sha256 = "..." }`
#[derive(Debug, Clone, Eq, PartialEq)]
#[non_exhaustive]
pub enum TemplateNamespaceSource {
	/// Shorthand local directory or `*.t.md` file path relative to the project root.
	Path(PathBuf),
	/// Local directory or `*.t.md` file with optional scoped variables / data allowlist.
	Local(LocalTemplateSource),
	/// Git repository template source.
	Git(GitTemplateSource),
	/// Remote HTTP(S) template URL.
	Url(UrlTemplateSource),
}

impl TemplateNamespaceSource {
	/// Return the configured local path if this is a local (`Path` or `Local`) source.
	#[must_use]
	pub fn local_path(&self) -> Option<&Path> {
		match self {
			Self::Path(path) => Some(path.as_path()),
			Self::Local(local) => Some(local.path.as_path()),
			Self::Git(_) | Self::Url(_) => None,
		}
	}

	/// Return `true` when this namespace is backed by a remote Git or HTTP(S) source.
	#[must_use]
	pub fn is_remote(&self) -> bool {
		matches!(self, Self::Git(_) | Self::Url(_))
	}

	/// Return namespace-scoped template variables (`vars`), if any.
	#[must_use]
	pub fn vars(&self) -> Option<&BTreeMap<String, Value>> {
		let map = match self {
			Self::Path(_) => return None,
			Self::Local(local) => &local.vars,
			Self::Git(git) => &git.vars,
			Self::Url(url) => &url.vars,
		};
		(!map.is_empty()).then_some(map)
	}

	/// Return the optional allowlist of project `[data]` namespaces visible to
	/// providers in this template namespace.
	#[must_use]
	pub fn data_allowlist(&self) -> Option<&[String]> {
		match self {
			Self::Path(_) => None,
			Self::Local(local) => local.data.as_deref(),
			Self::Git(git) => git.data.as_deref(),
			Self::Url(url) => url.data.as_deref(),
		}
	}

	/// Short kind label (`"local"`, `"git"`, or `"url"`) for reports and UIs.
	#[must_use]
	pub fn kind_label(&self) -> &'static str {
		match self {
			Self::Path(_) | Self::Local(_) => "local",
			Self::Git(_) => "git",
			Self::Url(_) => "url",
		}
	}

	/// Human-readable location string for reports, hover cards, and diagnostics.
	#[must_use]
	pub fn display_location(&self) -> String {
		match self {
			Self::Path(path) => normalize_path_key(path),
			Self::Local(local) => normalize_path_key(&local.path),
			Self::Git(git) => {
				let mut out = git.git.clone();
				if let Some(ref rev) = git.rev {
					out.push_str(" @rev:");
					out.push_str(rev);
				} else if let Some(ref tag) = git.tag {
					out.push_str(" @tag:");
					out.push_str(tag);
				} else if let Some(ref branch) = git.branch {
					out.push_str(" @branch:");
					out.push_str(branch);
				}
				if let Some(ref path) = git.path {
					out.push_str(" (");
					out.push_str(&normalize_path_key(path));
					out.push(')');
				}
				out
			}
			Self::Url(url) => url.url.clone(),
		}
	}

	/// Deterministic canonical representation for cache keys.
	pub(crate) fn cache_key_fragment(&self) -> String {
		let mut out = match self {
			Self::Path(path) => format!("path:{}", normalize_path_key(path)),
			Self::Local(local) => format!("local:{}", normalize_path_key(&local.path)),
			Self::Git(git) => {
				format!(
					"git:{}|rev={}|tag={}|branch={}|sub={}",
					git.git,
					git.rev.as_deref().unwrap_or(""),
					git.tag.as_deref().unwrap_or(""),
					git.branch.as_deref().unwrap_or(""),
					git.path
						.as_deref()
						.map_or_else(String::new, normalize_path_key),
				)
			}
			Self::Url(url) => {
				format!(
					"url:{}|sha256={}",
					url.url,
					url.sha256.as_deref().unwrap_or(""),
				)
			}
		};

		if let Some(vars) = self.vars() {
			out.push_str("|vars={");
			for (i, (k, v)) in vars.iter().enumerate() {
				if i > 0 {
					out.push(',');
				}
				crate::doctor::push_json_str(&mut out, k);
				out.push(':');
				if let Ok(json) = serde_json::to_string(v) {
					out.push_str(&json);
				}
			}
			out.push('}');
		}
		if let Some(allow) = self.data_allowlist() {
			let mut sorted: Vec<&str> = allow.iter().map(String::as_str).collect();
			crate::sort::sort_strs(&mut sorted);
			out.push_str("|data=");
			out.push_str(&sorted.join(","));
		}

		out
	}
}

/// Local directory or `*.t.md` file source under `[templates.namespaces]`.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct LocalTemplateSource {
	/// Path to a directory or `*.t.md` file, relative to the project root.
	pub path: PathBuf,
	/// Optional template variables scoped to providers in this namespace.
	/// Merged over project `[data]` and overridden by consumer block arguments.
	pub vars: BTreeMap<String, Value>,
	/// Optional allowlist of project `[data]` namespaces visible to this
	/// template namespace.
	pub data: Option<Vec<String>>,
}

/// Git repository source under `[templates.namespaces]`.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct GitTemplateSource {
	/// Git repository URL or path (HTTPS, SSH, or local repo path).
	pub git: String,
	/// Exact commit SHA to check out.
	pub rev: Option<String>,
	/// Git tag to check out.
	pub tag: Option<String>,
	/// Git branch to check out.
	pub branch: Option<String>,
	/// Optional subdirectory or `*.t.md` file inside the repository.
	pub path: Option<PathBuf>,
	/// Optional template variables scoped to providers in this namespace.
	pub vars: BTreeMap<String, Value>,
	/// Optional allowlist of project `[data]` namespaces visible to this
	/// template namespace.
	pub data: Option<Vec<String>>,
}

/// Remote HTTP(S) `*.t.md` URL source under `[templates.namespaces]`.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct UrlTemplateSource {
	/// HTTP(S) URL of a `*.t.md` template file.
	pub url: String,
	/// Optional 64-character hex SHA-256 digest for integrity verification.
	pub sha256: Option<String>,
	/// Optional template variables scoped to providers in this namespace.
	pub vars: BTreeMap<String, Value>,
	/// Optional allowlist of project `[data]` namespaces visible to this
	/// template namespace.
	pub data: Option<Vec<String>>,
}

/// Configuration for additional template search paths and template namespaces.
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct TemplatesConfig {
	/// Additional directories to search for global (un-namespaced) `*.t.md`
	/// template files. These are relative to the project root.
	pub paths: Vec<PathBuf>,
	/// Named template namespaces mapping a namespace prefix (such as `cli`,
	/// `org`, or `"docs.api"`) to a local directory/file, Git repository, or
	/// remote HTTP(S) URL.
	pub namespaces: BTreeMap<String, TemplateNamespaceSource>,
}

#[cold]
#[inline(never)]
fn ns_err(config_path: Option<&Path>, namespace: &str, detail: &str) -> MdtError {
	cfg_err(
		config_path,
		&format!("`[templates.namespaces.{namespace}]` {detail}"),
	)
}

#[cold]
#[inline(never)]
fn validate_templates(
	templates: &TemplatesConfig,
	root: &Path,
	config_path: &Path,
) -> MdtResult<()> {
	if templates.namespaces.is_empty() {
		return Ok(());
	}

	let global_paths: Vec<PathBuf> = templates
		.paths
		.iter()
		.map(|path| crate::project::normalize_lexically(&root.join(path)))
		.collect();
	let mut seen_local_paths: Vec<(PathBuf, &str)> = Vec::new();

	for (namespace, source) in &templates.namespaces {
		if !crate::lexer::is_valid_block_name(namespace) {
			return Err(cfg_err(
				Some(config_path),
				&format!(
					"invalid `[templates.namespaces]` key `{namespace}`: namespace keys must \
					 match `[A-Za-z_][A-Za-z0-9_-]*` segments separated by `.`"
				),
			));
		}

		if let Some(allowlist) = source.data_allowlist() {
			if allowlist.iter().any(|key| key.trim().is_empty()) {
				return Err(ns_err(
					Some(config_path),
					namespace,
					"`data` allowlist contains an empty entry",
				));
			}
		}

		match source {
			TemplateNamespaceSource::Path(_) | TemplateNamespaceSource::Local(_) => {
				if let Some(path) = source.local_path() {
					validate_local_namespace_path(
						namespace,
						path,
						root,
						config_path,
						&global_paths,
						&mut seen_local_paths,
					)?;
				}
			}
			TemplateNamespaceSource::Git(git) => {
				let repo = git.git.trim();
				if repo.is_empty() || repo.starts_with('-') {
					return Err(ns_err(
						Some(config_path),
						namespace,
						"`git` must be a non-empty repository URL or path and cannot start with \
						 `-`",
					));
				}

				let ref_count = usize::from(git.rev.is_some())
					+ usize::from(git.tag.is_some())
					+ usize::from(git.branch.is_some());
				if ref_count > 1 {
					return Err(ns_err(
						Some(config_path),
						namespace,
						"must specify at most one of `rev`, `tag`, or `branch`",
					));
				}

				for (label, value) in [
					("rev", git.rev.as_deref()),
					("tag", git.tag.as_deref()),
					("branch", git.branch.as_deref()),
				] {
					if let Some(raw) = value {
						let trimmed = raw.trim();
						if trimmed.is_empty() || trimmed.starts_with('-') {
							return Err(ns_err(
								Some(config_path),
								namespace,
								&format!("`{label}` must be non-empty and cannot start with `-`"),
							));
						}
					}
				}

				if let Some(subpath) = &git.path {
					if subpath.is_absolute()
						|| subpath.components().any(|component| {
							matches!(
								component,
								std::path::Component::ParentDir
									| std::path::Component::RootDir
									| std::path::Component::Prefix(_)
							)
						}) {
						return Err(ns_err(
							Some(config_path),
							namespace,
							&format!(
								"`path` (`{}`) must be a relative path inside the repository \
								 without `..`",
								subpath.display()
							),
						));
					}
				}
			}
			TemplateNamespaceSource::Url(url) => {
				let raw = url.url.trim();
				if !(raw.starts_with("https://") || raw.starts_with("http://"))
					|| raw
						.bytes()
						.any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
				{
					return Err(ns_err(
						Some(config_path),
						namespace,
						"`url` must be a valid `http://` or `https://` URL",
					));
				}

				if let Some(sha) = &url.sha256 {
					if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
						return Err(ns_err(
							Some(config_path),
							namespace,
							"`sha256` must be a 64-character hexadecimal SHA-256 digest",
						));
					}
				}
			}
		}
	}

	Ok(())
}

fn validate_local_namespace_path<'a>(
	namespace: &'a str,
	path: &Path,
	root: &Path,
	config_path: &Path,
	global_paths: &[PathBuf],
	seen_local_paths: &mut Vec<(PathBuf, &'a str)>,
) -> MdtResult<()> {
	if path.as_os_str().is_empty() {
		return Err(ns_err(Some(config_path), namespace, "path cannot be empty"));
	}

	let normalized = crate::project::normalize_lexically(&root.join(path));
	if let Some((_, existing_ns)) = seen_local_paths.iter().find(|entry| entry.0 == normalized) {
		return Err(cfg_err(
			Some(config_path),
			&format!(
				"`[templates.namespaces]` entries `{existing_ns}` and `{namespace}` map to the \
				 same path `{}`",
				normalize_path_key(path)
			),
		));
	}

	if global_paths.iter().any(|global| global == &normalized) {
		return Err(cfg_err(
			Some(config_path),
			&format!(
				"path `{}` cannot appear in both `[templates] paths` and \
				 `[templates.namespaces.{namespace}]`",
				normalize_path_key(path)
			),
		));
	}

	seen_local_paths.push((normalized, namespace));
	Ok(())
}

#[cold]
#[inline(never)]
fn cfg_err(config_path: Option<&Path>, message: &str) -> MdtError {
	match config_path {
		Some(path) => MdtError::ConfigParse(format!("{}: {message}", path.display())),
		None => MdtError::ConfigParse(message.to_string()),
	}
}

fn value_type_name(value: &Value) -> &'static str {
	match value {
		Value::Null => "null",
		Value::Bool(_) => "boolean",
		Value::Number(n) if n.is_f64() => "float",
		Value::Number(_) => "integer",
		Value::String(_) => "string",
		Value::Array(_) => "array",
		Value::Object(_) => "table",
	}
}

#[cold]
#[inline(never)]
fn type_err(config_path: Option<&Path>, field: &str, expected: &str, found: &Value) -> MdtError {
	cfg_err(
		config_path,
		&format!(
			"invalid type for `{field}`: expected {expected}, found {}",
			value_type_name(found)
		),
	)
}

#[cold]
#[inline(never)]
fn sub_type_err(
	config_path: Option<&Path>,
	prefix: &str,
	key: &str,
	suffix: &str,
	expected: &str,
	found: &Value,
) -> MdtError {
	type_err(
		config_path,
		&format!("{prefix}{key}{suffix}"),
		expected,
		found,
	)
}

#[cold]
#[inline(never)]
fn unknown_field_err(
	config_path: Option<&Path>,
	section: &str,
	field: &str,
	expected: &str,
) -> MdtError {
	if section.is_empty() {
		cfg_err(
			config_path,
			&format!("unknown field `{field}`, expected {expected}"),
		)
	} else {
		cfg_err(
			config_path,
			&format!("unknown field `{field}` in `{section}`, expected {expected}"),
		)
	}
}

#[cold]
#[inline(never)]
fn unknown_sub_field_err(
	config_path: Option<&Path>,
	prefix: &str,
	key: &str,
	field: &str,
	expected: &str,
) -> MdtError {
	unknown_field_err(config_path, &format!("[{prefix}.{key}]"), field, expected)
}

#[cold]
#[inline(never)]
fn unknown_variant_err(
	config_path: Option<&Path>,
	field: &str,
	found: &str,
	expected: &str,
) -> MdtError {
	cfg_err(
		config_path,
		&format!("unknown variant `{found}` for `{field}`, expected {expected}"),
	)
}

#[cold]
#[inline(never)]
fn missing_field_err(config_path: Option<&Path>, section: &str, field: &str) -> MdtError {
	cfg_err(config_path, &format!("`{section}` entry missing `{field}`"))
}

/// Convert a [`serde_json::Map`] into a sorted `Vec` in one non-inlined place
/// so `serde_json::map::IntoIter` is not duplicated across every config loop.
#[cold]
#[inline(never)]
pub(crate) fn map_into_vec(table: Map<String, Value>) -> Vec<(String, Value)> {
	table.into_iter().collect()
}

#[cold]
#[inline(never)]
fn expect_table_entries(
	value: Value,
	field: &str,
	config_path: Option<&Path>,
) -> MdtResult<Vec<(String, Value)>> {
	match value {
		Value::Object(table) => Ok(map_into_vec(table)),
		other => Err(type_err(config_path, field, "table", &other)),
	}
}

#[cold]
#[inline(never)]
fn expect_string(value: Value, field: &str, config_path: Option<&Path>) -> MdtResult<String> {
	match value {
		Value::String(s) => Ok(s),
		other => Err(type_err(config_path, field, "string", &other)),
	}
}

#[cold]
#[inline(never)]
fn expect_bool(value: Value, field: &str, config_path: Option<&Path>) -> MdtResult<bool> {
	match value {
		Value::Bool(b) => Ok(b),
		other => Err(type_err(config_path, field, "boolean", &other)),
	}
}

#[cold]
#[inline(never)]
fn expect_u64(value: Value, field: &str, config_path: Option<&Path>) -> MdtResult<u64> {
	match value {
		Value::Number(n) if !n.is_f64() => {
			n.as_u64().ok_or_else(|| {
				cfg_err(
					config_path,
					&format!("`{field}` must be a non-negative integer"),
				)
			})
		}
		other => Err(type_err(config_path, field, "integer", &other)),
	}
}

#[cold]
#[inline(never)]
fn expect_string_vec(
	value: Value,
	field: &str,
	config_path: Option<&Path>,
) -> MdtResult<Vec<String>> {
	match value {
		Value::Array(items) => {
			let mut out = Vec::with_capacity(items.len());
			for item in items {
				out.push(expect_string(item, field, config_path)?);
			}
			Ok(out)
		}
		other => Err(type_err(config_path, field, "array of strings", &other)),
	}
}

#[cold]
#[inline(never)]
fn expect_path_vec(
	value: Value,
	field: &str,
	config_path: Option<&Path>,
) -> MdtResult<Vec<PathBuf>> {
	Ok(expect_string_vec(value, field, config_path)?
		.into_iter()
		.map(PathBuf::from)
		.collect())
}

#[cold]
#[inline(never)]
fn parse_padding_value(
	value: Value,
	field: &str,
	config_path: Option<&Path>,
) -> MdtResult<PaddingValue> {
	match value {
		Value::Bool(b) => Ok(PaddingValue::Bool(b)),
		Value::Number(n) if !n.is_f64() => {
			n.as_u64()
				.and_then(|v| u32::try_from(v).ok())
				.map(PaddingValue::Lines)
				.ok_or_else(|| {
					cfg_err(
						config_path,
						&format!("`{field}` must be a non-negative integer"),
					)
				})
		}
		other => {
			Err(type_err(
				config_path,
				field,
				"boolean or non-negative integer",
				&other,
			))
		}
	}
}

#[cold]
#[inline(never)]
fn parse_code_block_filter(value: Value, config_path: Option<&Path>) -> MdtResult<CodeBlockFilter> {
	match value {
		Value::Bool(b) => Ok(CodeBlockFilter::Bool(b)),
		Value::String(s) => Ok(CodeBlockFilter::InfoString(s)),
		Value::Array(items) => {
			let mut out = Vec::with_capacity(items.len());
			for item in items {
				out.push(expect_string(
					item,
					"exclude.markdown_codeblocks",
					config_path,
				)?);
			}
			Ok(CodeBlockFilter::InfoStrings(out))
		}
		other => {
			Err(type_err(
				config_path,
				"exclude.markdown_codeblocks",
				"boolean, string, or array of strings",
				&other,
			))
		}
	}
}

#[cold]
#[inline(never)]
fn parse_data_source_value(
	value: Value,
	key_name: &str,
	config_path: Option<&Path>,
) -> MdtResult<DataSource> {
	const STR_FIELDS: [(&str, &str); 3] = [
		("path", "data.path"),
		("format", "data.format"),
		("command", "data.command"),
	];

	match value {
		Value::String(s) => Ok(DataSource::Path(PathBuf::from(s))),
		Value::Object(table) => {
			let mut strs: [Option<String>; 3] = [None, None, None];
			let mut watch: Option<Vec<PathBuf>> = None;

			for (k, v) in map_into_vec(table) {
				if let Some(idx) = STR_FIELDS.iter().position(|(name, _)| *name == k.as_str()) {
					strs[idx] = Some(expect_string(v, STR_FIELDS[idx].1, config_path)?);
				} else if k == "watch" {
					watch = Some(expect_path_vec(v, "data.watch", config_path)?);
				} else {
					return Err(unknown_sub_field_err(
						config_path,
						"data",
						key_name,
						&k,
						"one of `path`, `format`, `command`, `watch`",
					));
				}
			}

			let [path, format, command] = strs;
			if let Some(command) = command {
				if path.is_some() {
					return Err(cfg_err(
						config_path,
						&format!(
							"data source `{key_name}` cannot specify both `path` and `command`"
						),
					));
				}
				Ok(DataSource::Script(ScriptDataSource {
					command,
					format,
					watch: watch.unwrap_or_default(),
				}))
			} else if let Some(path) = path {
				if watch.is_some() {
					return Err(cfg_err(
						config_path,
						&format!("file data source `{key_name}` does not support `watch`"),
					));
				}
				let format = format.ok_or_else(|| {
					cfg_err(
						config_path,
						&format!("data source `{key_name}` is missing required field `format`"),
					)
				})?;
				Ok(DataSource::Typed(TypedDataSource {
					path: PathBuf::from(path),
					format,
				}))
			} else {
				Err(cfg_err(
					config_path,
					&format!(
						"data source `{key_name}` table must specify `path` (with `format`) or \
						 `command`"
					),
				))
			}
		}
		other => {
			Err(sub_type_err(
				config_path,
				"data.",
				key_name,
				"",
				"string or table",
				&other,
			))
		}
	}
}

#[cold]
#[inline(never)]
fn parse_template_namespace_source_value(
	value: Value,
	ns: &str,
	config_path: Option<&Path>,
) -> MdtResult<TemplateNamespaceSource> {
	const STR_KEYS: [&str; 7] = ["path", "git", "rev", "tag", "branch", "url", "sha256"];

	match value {
		Value::String(s) => Ok(TemplateNamespaceSource::Path(PathBuf::from(s))),
		Value::Object(table) => {
			let mut strs: [Option<String>; 7] = [None, None, None, None, None, None, None];
			let mut vars: BTreeMap<String, Value> = BTreeMap::new();
			let mut data: Option<Vec<String>> = None;

			for (k, v) in map_into_vec(table) {
				if let Some(idx) = STR_KEYS.iter().position(|&name| name == k.as_str()) {
					strs[idx] = Some(expect_string(v, STR_KEYS[idx], config_path)?);
				} else if k == "vars" {
					for (vk, vv) in expect_table_entries(v, "vars", config_path)? {
						vars.insert(vk, vv);
					}
				} else if k == "data" {
					data = Some(expect_string_vec(v, "data", config_path)?);
				} else {
					return Err(unknown_sub_field_err(
						config_path,
						"templates.namespaces",
						ns,
						&k,
						"one of `path`, `git`, `rev`, `tag`, `branch`, `url`, `sha256`, `vars`, \
						 `data`",
					));
				}
			}

			let [path, git, rev, tag, branch, url, sha256] = strs;
			if let Some(git) = git {
				if url.is_some() || sha256.is_some() {
					return Err(cfg_err(
						config_path,
						"git template namespace cannot specify `url` or `sha256`",
					));
				}
				Ok(TemplateNamespaceSource::Git(GitTemplateSource {
					git,
					rev,
					tag,
					branch,
					path: path.map(PathBuf::from),
					vars,
					data,
				}))
			} else if let Some(url) = url {
				if path.is_some() || rev.is_some() || tag.is_some() || branch.is_some() {
					return Err(cfg_err(
						config_path,
						"url template namespace cannot specify `path`, `rev`, `tag`, or `branch`",
					));
				}
				Ok(TemplateNamespaceSource::Url(UrlTemplateSource {
					url,
					sha256,
					vars,
					data,
				}))
			} else if let Some(path) = path {
				if rev.is_some() || tag.is_some() || branch.is_some() || sha256.is_some() {
					return Err(cfg_err(
						config_path,
						"local template namespace cannot specify `rev`, `tag`, `branch`, or \
						 `sha256`",
					));
				}
				Ok(TemplateNamespaceSource::Local(LocalTemplateSource {
					path: PathBuf::from(path),
					vars,
					data,
				}))
			} else {
				Err(ns_err(
					config_path,
					ns,
					"table must specify `path`, `git`, or `url`",
				))
			}
		}
		other => {
			Err(sub_type_err(
				config_path,
				"[templates.namespaces.",
				ns,
				"]",
				"string or table",
				&other,
			))
		}
	}
}

#[cold]
#[inline(never)]
fn parse_exclude_config(value: Value, config_path: Option<&Path>) -> MdtResult<ExcludeConfig> {
	let mut exclude = ExcludeConfig::default();
	for (k, v) in expect_table_entries(value, "exclude", config_path)? {
		match k.as_str() {
			"patterns" => exclude.patterns = expect_string_vec(v, "exclude.patterns", config_path)?,
			"markdown_codeblocks" => {
				exclude.markdown_codeblocks = parse_code_block_filter(v, config_path)?;
			}
			"blocks" => exclude.blocks = expect_string_vec(v, "exclude.blocks", config_path)?,
			other => {
				return Err(unknown_field_err(
					config_path,
					"[exclude]",
					other,
					"one of `patterns`, `markdown_codeblocks`, `blocks`",
				));
			}
		}
	}
	Ok(exclude)
}

#[cold]
#[inline(never)]
fn parse_include_config(value: Value, config_path: Option<&Path>) -> MdtResult<IncludeConfig> {
	let mut include = IncludeConfig::default();
	for (k, v) in expect_table_entries(value, "include", config_path)? {
		if k == "patterns" {
			include.patterns = expect_string_vec(v, "include.patterns", config_path)?;
		} else {
			return Err(unknown_field_err(
				config_path,
				"[include]",
				&k,
				"`patterns`",
			));
		}
	}
	Ok(include)
}

#[cold]
#[inline(never)]
fn parse_templates_config(value: Value, config_path: Option<&Path>) -> MdtResult<TemplatesConfig> {
	let mut templates = TemplatesConfig::default();
	for (k, v) in expect_table_entries(value, "templates", config_path)? {
		match k.as_str() {
			"paths" => templates.paths = expect_path_vec(v, "templates.paths", config_path)?,
			"namespaces" => {
				for (ns, src) in expect_table_entries(v, "templates.namespaces", config_path)? {
					let parsed = parse_template_namespace_source_value(src, &ns, config_path)?;
					templates.namespaces.insert(ns, parsed);
				}
			}
			other => {
				return Err(unknown_field_err(
					config_path,
					"[templates]",
					other,
					"one of `paths`, `namespaces`",
				));
			}
		}
	}
	Ok(templates)
}

#[cold]
#[inline(never)]
fn parse_padding_config(value: Value, config_path: Option<&Path>) -> MdtResult<PaddingConfig> {
	let mut before = PaddingValue::default();
	let mut after = PaddingValue::default();
	for (k, v) in expect_table_entries(value, "padding", config_path)? {
		match k.as_str() {
			"before" => before = parse_padding_value(v, "padding.before", config_path)?,
			"after" => after = parse_padding_value(v, "padding.after", config_path)?,
			other => {
				return Err(unknown_field_err(
					config_path,
					"[padding]",
					other,
					"one of `before`, `after`",
				));
			}
		}
	}
	Ok(PaddingConfig { before, after })
}

#[cold]
#[inline(never)]
fn parse_format_config(value: Value, config_path: Option<&Path>) -> MdtResult<FormatConfig> {
	let mut format = FormatConfig::default();
	for (k, v) in expect_table_entries(value, "format", config_path)? {
		match k.as_str() {
			"preset" => {
				let s = expect_string(v, "format.preset", config_path)?;
				if s == "dprint-markdown" {
					format.preset = Some(FormatPreset::DprintMarkdown);
				} else {
					return Err(unknown_variant_err(
						config_path,
						"format.preset",
						&s,
						"`dprint-markdown`",
					));
				}
			}
			"tables" => format.tables = Some(expect_bool(v, "format.tables", config_path)?),
			"trailing_whitespace" => {
				format.trailing_whitespace =
					Some(expect_bool(v, "format.trailing_whitespace", config_path)?);
			}
			other => {
				return Err(unknown_field_err(
					config_path,
					"[format]",
					other,
					"one of `preset`, `tables`, `trailing_whitespace`",
				));
			}
		}
	}
	Ok(format)
}

#[cold]
#[inline(never)]
fn parse_formatters_config(
	value: Value,
	config_path: Option<&Path>,
) -> MdtResult<Vec<FormatterConfig>> {
	let Value::Array(items) = value else {
		return Err(type_err(
			config_path,
			"formatters",
			"array of tables",
			&value,
		));
	};
	let mut formatters = Vec::with_capacity(items.len());
	for item in items {
		let mut command = None;
		let mut patterns = None;
		let mut ignore = Vec::new();
		for (k, v) in expect_table_entries(item, "formatters", config_path)? {
			match k.as_str() {
				"command" => command = Some(expect_string(v, "formatters.command", config_path)?),
				"patterns" => {
					patterns = Some(expect_string_vec(v, "formatters.patterns", config_path)?);
				}
				"ignore" => ignore = expect_string_vec(v, "formatters.ignore", config_path)?,
				other => {
					return Err(unknown_field_err(
						config_path,
						"[[formatters]]",
						other,
						"one of `command`, `patterns`, `ignore`",
					));
				}
			}
		}
		let command =
			command.ok_or_else(|| missing_field_err(config_path, "[[formatters]]", "command"))?;
		let patterns =
			patterns.ok_or_else(|| missing_field_err(config_path, "[[formatters]]", "patterns"))?;
		formatters.push(FormatterConfig {
			command,
			patterns,
			ignore,
		});
	}
	Ok(formatters)
}

#[cold]
#[inline(never)]
fn parse_check_config(value: Value, config_path: Option<&Path>) -> MdtResult<CheckConfig> {
	let mut check = CheckConfig::default();
	for (k, v) in expect_table_entries(value, "check", config_path)? {
		if k == "comparison" {
			let s = expect_string(v, "check.comparison", config_path)?;
			check.comparison = match s.as_str() {
				"strict" => ComparisonMode::Strict,
				"lenient" => ComparisonMode::Lenient,
				other => {
					return Err(unknown_variant_err(
						config_path,
						"check.comparison",
						other,
						"`strict` or `lenient`",
					));
				}
			};
		} else {
			return Err(unknown_field_err(
				config_path,
				"[check]",
				&k,
				"`comparison`",
			));
		}
	}
	Ok(check)
}

#[cold]
#[inline(never)]
fn parse_data_section(
	value: Value,
	config_path: Option<&Path>,
) -> MdtResult<BTreeMap<String, DataSource>> {
	let mut data = BTreeMap::new();
	for (ns, entry) in expect_table_entries(value, "data", config_path)? {
		let parsed = parse_data_source_value(entry, &ns, config_path)?;
		data.insert(ns, parsed);
	}
	Ok(data)
}

impl MdtConfig {
	/// Resolve the config path from known discovery candidates.
	#[must_use]
	pub fn resolve_path(root: &Path) -> Option<PathBuf> {
		CONFIG_FILE_CANDIDATES
			.iter()
			.map(|candidate| root.join(candidate))
			.find(|path| path.is_file())
	}

	/// Parse an [`MdtConfig`] from a TOML string.
	#[cold]
	#[inline(never)]
	pub fn from_toml_str(content: &str) -> MdtResult<Self> {
		let raw = crate::data_parsers::parse_toml_str(content).map_err(MdtError::ConfigParse)?;
		Self::from_json_value(raw, None)
	}

	/// Parse an [`MdtConfig`] from a generic [`Value`] tree produced by the
	/// built-in TOML parser.
	#[cold]
	#[inline(never)]
	fn from_json_value(value: Value, config_path: Option<&Path>) -> MdtResult<Self> {
		let mut config = Self {
			data: BTreeMap::new(),
			exclude: ExcludeConfig::default(),
			include: IncludeConfig::default(),
			templates: TemplatesConfig::default(),
			max_file_size: DEFAULT_MAX_FILE_SIZE,
			padding: None,
			format: FormatConfig::default(),
			formatters: Vec::new(),
			disable_gitignore: false,
			check: CheckConfig::default(),
		};

		for (key, val) in expect_table_entries(value, "mdt.toml", config_path)? {
			match key.as_str() {
				"data" => config.data = parse_data_section(val, config_path)?,
				"exclude" => config.exclude = parse_exclude_config(val, config_path)?,
				"include" => config.include = parse_include_config(val, config_path)?,
				"templates" => config.templates = parse_templates_config(val, config_path)?,
				"max_file_size" => {
					config.max_file_size = expect_u64(val, "max_file_size", config_path)?;
				}
				"padding" => config.padding = Some(parse_padding_config(val, config_path)?),
				"format" => config.format = parse_format_config(val, config_path)?,
				"formatters" => config.formatters = parse_formatters_config(val, config_path)?,
				"disable_gitignore" => {
					config.disable_gitignore = expect_bool(val, "disable_gitignore", config_path)?;
				}
				"check" => config.check = parse_check_config(val, config_path)?,
				other => {
					return Err(unknown_field_err(
						config_path,
						"",
						other,
						"one of `data`, `exclude`, `include`, `templates`, `max_file_size`, \
						 `padding`, `format`, `formatters`, `disable_gitignore`, `check`",
					));
				}
			}
		}

		Ok(config)
	}

	/// Load and validate an [`MdtConfig`] from an already-resolved config file path.
	#[cold]
	#[inline(never)]
	pub fn load_from_file(root: &Path, config_path: &Path) -> MdtResult<Self> {
		crate::mdt_debug!("loading config file config_path={}", config_path.display());
		let content = std::fs::read_to_string(config_path)?;
		let raw = crate::data_parsers::parse_toml_str(&content)
			.map_err(|error| cfg_err(Some(config_path), &error))?;
		let config = Self::from_json_value(raw, Some(config_path))?;
		validate_formatters(&config.formatters)?;
		validate_templates(&config.templates, root, config_path)?;

		for pattern in &config.include.patterns {
			Glob::new(pattern).map_err(|error| {
				cfg_err(
					Some(config_path),
					&format!("invalid `[include] patterns` entry `{pattern}`: {error}"),
				)
			})?;
		}

		Ok(config)
	}

	/// Load the config from the first discovered config file at `root`, returning
	/// both the resolved config path and the parsed [`MdtConfig`].
	pub(crate) fn load_with_path(root: &Path) -> MdtResult<Option<(PathBuf, MdtConfig)>> {
		let Some(config_path) = Self::resolve_path(root) else {
			crate::mdt_trace!("no config file found");
			return Ok(None);
		};

		let config = Self::load_from_file(root, &config_path)?;
		Ok(Some((config_path, config)))
	}

	/// Load the config from the first discovered config file at `root`.
	/// Returns `None` if the file does not exist.
	pub fn load(root: &Path) -> MdtResult<Option<MdtConfig>> {
		Ok(Self::load_with_path(root)?.map(|(_, config)| config))
	}

	/// Read each data file and parse it into a `serde_json::Value` keyed by
	/// namespace.
	pub fn load_data(&self, root: &Path) -> MdtResult<HashMap<String, Value>> {
		if self.data.is_empty() {
			return Ok(HashMap::new());
		}

		let mut data = HashMap::with_capacity(self.data.len());
		let mut script_cache: Option<DataScriptCache> = None;
		let mut cache_dirty = false;

		for (namespace, source) in &self.data {
			crate::mdt_trace!("loading data namespace namespace={namespace}");

			let value = match source {
				DataSource::Path(rel_path) => load_file_data_source(root, rel_path, None)?,
				DataSource::Typed(typed) => {
					load_file_data_source(root, &typed.path, Some(typed.format.trim()))?
				}
				DataSource::Script(script) => {
					if script.watch.is_empty() {
						let format = script_format(script);
						let stdout = execute_script(root, namespace, &script.command)?;
						parse_data_file(&stdout, &format, Path::new(namespace))?
					} else {
						let cache = script_cache.get_or_insert_with(|| load_script_cache(root));
						load_script_data_source(root, namespace, script, cache, &mut cache_dirty)?
					}
				}
			};

			data.insert(namespace.clone(), value);
		}

		if cache_dirty {
			if let Some(cache) = script_cache.as_ref() {
				save_script_cache(root, cache);
			}
		}

		crate::mdt_debug!(
			"data loading complete namespaces_loaded={} data_sources={}",
			data.len(),
			self.data.len()
		);

		Ok(data)
	}
}

#[inline(never)]
fn load_file_data_source(
	root: &Path,
	rel_path: &Path,
	explicit_format: Option<&str>,
) -> MdtResult<Value> {
	let abs_path = root.join(rel_path);
	let content = std::fs::read_to_string(&abs_path).map_err(|e| {
		MdtError::DataFile {
			path: rel_path.display().to_string(),
			reason: e.to_string(),
		}
	})?;
	let raw_format = explicit_format
		.unwrap_or_else(|| abs_path.extension().and_then(|e| e.to_str()).unwrap_or(""));
	let format = to_ascii_lowercase_cow(raw_format);
	parse_data_file(&content, &format, rel_path)
}

fn to_ascii_lowercase_cow(s: &str) -> Cow<'_, str> {
	if s.as_bytes().iter().any(u8::is_ascii_uppercase) {
		Cow::Owned(s.to_ascii_lowercase())
	} else {
		Cow::Borrowed(s)
	}
}

fn script_format(script: &ScriptDataSource) -> Cow<'_, str> {
	script
		.format
		.as_deref()
		.map(str::trim)
		.filter(|value| !value.is_empty())
		.map_or(Cow::Borrowed("text"), to_ascii_lowercase_cow)
}

#[cold]
#[inline(never)]
fn load_script_data_source(
	root: &Path,
	namespace: &str,
	script: &ScriptDataSource,
	cache: &mut DataScriptCache,
	cache_dirty: &mut bool,
) -> MdtResult<Value> {
	let format = script_format(script);

	let mut watch: Vec<String> = script
		.watch
		.iter()
		.map(|path| normalize_path_key(path))
		.collect();
	crate::sort::sort_strings(&mut watch);
	watch.dedup();

	let watch_fingerprints: Vec<(String, WatchFingerprint)> = watch
		.iter()
		.map(|watch_path| {
			let abs_watch = root.join(watch_path);
			(watch_path.clone(), watch_fingerprint(&abs_watch))
		})
		.collect();

	// Only use the cache when explicit watch files are configured and all of
	// them exist; otherwise nothing could ever invalidate the cached output.
	let cacheable = !watch.is_empty() && watch_fingerprints.iter().all(|(_, print)| print.exists);

	if cacheable {
		if let Some(cached) = cache.get(namespace) {
			if cached.command == script.command
				&& cached.format == *format
				&& cached.watch == watch
				&& cached.watch_fingerprints == watch_fingerprints
			{
				return Ok(cached.value.clone());
			}
		}
	}

	let stdout = execute_script(root, namespace, &script.command)?;
	let value = parse_data_file(&stdout, &format, Path::new(namespace))?;

	if cacheable {
		cache.insert(
			namespace.to_string(),
			ScriptCacheEntry {
				command: script.command.clone(),
				format: format.into_owned(),
				watch,
				watch_fingerprints,
				value: value.clone(),
			},
		);
		*cache_dirty = true;
	}

	Ok(value)
}

#[cold]
#[inline(never)]
fn execute_script(root: &Path, namespace: &str, command: &str) -> MdtResult<String> {
	let output = if cfg!(windows) {
		Command::new("cmd")
			.arg("/C")
			.arg(command)
			.current_dir(root)
			.output()?
	} else {
		Command::new("sh")
			.arg("-c")
			.arg(command)
			.current_dir(root)
			.output()?
	};

	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
		let reason = if stderr.is_empty() {
			format!(
				"command exited with status {}",
				output
					.status
					.code()
					.map_or_else(|| "unknown".to_string(), |code| code.to_string())
			)
		} else {
			stderr
		};

		return Err(MdtError::DataScript {
			namespace: namespace.to_string(),
			reason,
		});
	}

	Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

/// Parse a data file's content into a `serde_json::Value` based on its
/// format.
#[inline(never)]
fn parse_data_file(content: &str, format: &str, path: &Path) -> MdtResult<Value> {
	match format {
		"text" | "string" | "raw" | "txt" => {
			// Drop the single trailing newline that files and command output
			// end with, as shell `$(...)` does, so `{{ release }}` fits inline.
			let text = content
				.strip_suffix("\r\n")
				.or_else(|| content.strip_suffix('\n'))
				.unwrap_or(content);
			Ok(Value::String(text.to_string()))
		}
		"toml" => crate::data_parsers::parse_toml(content, path),
		"json" | "yaml" | "yml" | "kdl" | "ini" => {
			let path_display = path.to_string_lossy();
			match format {
				"json" => {
					serde_json::from_str(content).map_err(|e| {
						MdtError::DataFile {
							path: path_display.into_owned(),
							reason: e.to_string(),
						}
					})
				}
				"yaml" | "yml" => crate::data_parsers::parse_yaml(content, &path_display),
				"kdl" => crate::data_parsers::parse_kdl(content, &path_display),
				_ => crate::data_parsers::parse_ini(content, &path_display),
			}
		}
		other => Err(MdtError::UnsupportedDataFormat(other.to_string())),
	}
}
