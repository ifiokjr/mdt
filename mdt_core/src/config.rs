use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde::Serialize;
use tracing::debug;
use tracing::instrument;
use tracing::trace;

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

impl<'de> Deserialize<'de> for DataSource {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		struct DataSourceVisitor;

		impl<'de> serde::de::Visitor<'de> for DataSourceVisitor {
			type Value = DataSource;

			fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
				f.write_str("a file path string or a data source table")
			}

			fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
				Ok(DataSource::Path(PathBuf::from(v)))
			}

			fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
				Ok(DataSource::Path(PathBuf::from(v)))
			}

			fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
			where
				A: serde::de::MapAccess<'de>,
			{
				let mut path: Option<PathBuf> = None;
				let mut format: Option<String> = None;
				let mut command: Option<String> = None;
				let mut watch: Option<Vec<PathBuf>> = None;

				while let Some(key) = map.next_key::<String>()? {
					match key.as_str() {
						"path" => {
							if path.is_some() {
								return Err(serde::de::Error::duplicate_field("path"));
							}
							path = Some(map.next_value()?);
						}
						"format" => {
							if format.is_some() {
								return Err(serde::de::Error::duplicate_field("format"));
							}
							format = Some(map.next_value()?);
						}
						"command" => {
							if command.is_some() {
								return Err(serde::de::Error::duplicate_field("command"));
							}
							command = Some(map.next_value()?);
						}
						"watch" => {
							if watch.is_some() {
								return Err(serde::de::Error::duplicate_field("watch"));
							}
							watch = Some(map.next_value()?);
						}
						other => {
							return Err(serde::de::Error::custom(format!(
								"unknown data source field `{other}`, expected one of `path`, \
								 `format`, `command`, `watch`"
							)));
						}
					}
				}

				if let Some(command) = command {
					if path.is_some() {
						return Err(serde::de::Error::custom(
							"data source cannot specify both `path` and `command`",
						));
					}
					Ok(DataSource::Script(ScriptDataSource {
						command,
						format,
						watch: watch.unwrap_or_default(),
					}))
				} else if let Some(path) = path {
					if watch.is_some() {
						return Err(serde::de::Error::custom(
							"file data source does not support `watch`",
						));
					}
					let format = format.ok_or_else(|| serde::de::Error::missing_field("format"))?;
					Ok(DataSource::Typed(TypedDataSource { path, format }))
				} else {
					Err(serde::de::Error::custom(
						"data source table must specify `path` (with `format`) or `command`",
					))
				}
			}
		}

		deserializer.deserialize_any(DataSourceVisitor)
	}
}

impl DataSource {
	/// Returns the configured relative path for file-backed sources.
	pub fn path(&self) -> Option<&Path> {
		match self {
			Self::Path(path) => Some(path.as_path()),
			Self::Typed(typed) => Some(typed.path.as_path()),
			Self::Script(_) => None,
		}
	}

	/// Returns the explicit format override (if configured) for typed or script
	/// entries.
	pub fn format(&self) -> Option<&str> {
		match self {
			Self::Path(_) => None,
			Self::Typed(typed) => Some(typed.format.as_str()),
			Self::Script(script) => script.format.as_deref(),
		}
	}

	/// Returns the configured command for script-backed sources.
	pub fn command(&self) -> Option<&str> {
		match self {
			Self::Script(script) => Some(script.command.as_str()),
			_ => None,
		}
	}

	/// Returns watched files for script-backed sources.
	pub fn watch(&self) -> Option<&[PathBuf]> {
		match self {
			Self::Script(script) => Some(script.watch.as_slice()),
			_ => None,
		}
	}
}

/// Typed data source configuration for `[data]` entries.
#[derive(Debug, Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TypedDataSource {
	pub path: PathBuf,
	pub format: String,
}

/// Script-backed data source configuration for `[data]` entries.
#[derive(Debug, Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ScriptDataSource {
	pub command: String,
	#[serde(default)]
	pub format: Option<String>,
	#[serde(default)]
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
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MdtConfig {
	/// Map of namespace name to relative file path for data sources.
	#[serde(default)]
	pub data: HashMap<String, DataSource>,
	/// Exclusion configuration using gitignore-style patterns.
	#[serde(default)]
	pub exclude: ExcludeConfig,
	/// Inclusion configuration — additional glob patterns to scan.
	#[serde(default)]
	pub include: IncludeConfig,
	/// Template paths — additional directories to search for `*.t.md` files.
	#[serde(default)]
	pub templates: TemplatesConfig,
	/// Maximum file size in bytes to scan. Files larger than this are skipped.
	/// Defaults to 10 MB.
	#[serde(default = "default_max_file_size")]
	pub max_file_size: u64,
	/// Padding configuration controlling blank lines between tags and content.
	/// Omitted keys default to `0`, so an absent section and a present one
	/// with omitted keys behave identically: content starts on the line after
	/// the opening tag and the closing tag starts on its own line.
	#[serde(default)]
	pub padding: Option<PaddingConfig>,
	/// Internal formatting applied to block content, independent of any
	/// external `[[formatters]]` pipeline.
	#[serde(default)]
	pub format: FormatConfig,
	/// Ordered formatter pipeline entries used to normalize full-file output.
	/// Each matching formatter reads the candidate file from stdin and writes
	/// the full replacement content to stdout.
	#[serde(default)]
	pub formatters: Vec<FormatterConfig>,
	/// When true, `.gitignore` files are not used for filtering. By default
	/// (`false`), mdt respects `.gitignore` patterns and skips files that
	/// would be ignored by git. Set to `true` when working outside a git
	/// repository or when you want full control over which files are
	/// scanned — in that case, use `[exclude]` patterns instead.
	#[serde(default)]
	pub disable_gitignore: bool,
	/// Check comparison configuration controlling how `mdt check` compares
	/// expected vs actual block content.
	#[serde(default)]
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
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct CheckConfig {
	/// Comparison mode: `"strict"` (default) or `"lenient"`.
	#[serde(default)]
	pub comparison: ComparisonMode,
}

/// How `mdt check` compares expected vs actual content.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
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
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormatConfig {
	/// Named rule set. `"dprint-markdown"` turns on every `[format]` rule
	/// mdt implements; an explicit rule key overrides the preset for that
	/// rule alone.
	#[serde(default)]
	pub preset: Option<FormatPreset>,
	/// Align GFM table columns inside block content (unset: follow the
	/// preset, else off).
	///
	/// When on, `mdt update` also rewrites provider blocks in `*.t.md`
	/// files whose tables are unaligned, so templates and their consumers
	/// carry identical table bytes.
	#[serde(default)]
	pub tables: Option<bool>,
	/// Trim trailing whitespace from every line of block content, outside
	/// fenced code blocks (unset: follow the preset, else off).
	#[serde(default)]
	pub trailing_whitespace: Option<bool>,
}

/// Named `[format]` rule sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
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

impl<'de> Deserialize<'de> for PaddingValue {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		struct PaddingValueVisitor;

		impl serde::de::Visitor<'_> for PaddingValueVisitor {
			type Value = PaddingValue;

			fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
				f.write_str("a boolean or non-negative integer")
			}

			fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
				Ok(PaddingValue::Bool(v))
			}

			fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
				u32::try_from(v)
					.map(PaddingValue::Lines)
					.map_err(|_| E::custom("padding line count out of range"))
			}

			fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
				u32::try_from(v)
					.map(PaddingValue::Lines)
					.map_err(|_| E::custom("padding line count must be non-negative"))
			}
		}

		deserializer.deserialize_any(PaddingValueVisitor)
	}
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
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PaddingConfig {
	/// Blank lines between the opening tag and the content.
	#[serde(default)]
	pub before: PaddingValue,
	/// Blank lines between the content and the closing tag.
	#[serde(default)]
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
#[derive(Debug, Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FormatterConfig {
	/// Shell command that reads file content from stdin and writes formatted
	/// content to stdout.
	pub command: String,
	/// Glob patterns relative to the project root that determine which files
	/// this formatter applies to.
	pub patterns: Vec<String>,
	/// Glob patterns relative to the project root that should be excluded from
	/// this formatter, even if they match `patterns`.
	#[serde(default)]
	pub ignore: Vec<String>,
}

impl FormatterConfig {
	/// Returns true when this formatter applies to `file`, relative to `root`.
	#[must_use]
	pub fn matches_file(&self, root: &Path, file: &Path) -> bool {
		let relative = file.strip_prefix(root).unwrap_or(file);
		let key = normalize_path_key(relative);
		FormatterRuleSet::compile(&self.patterns).is_match(&key)
			&& !FormatterRuleSet::compile(&self.ignore).is_match(&key)
	}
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
					.map(|glob| (glob.compile_matcher(), negated))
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
			if matcher.is_match(key) {
				matched = !negated;
			}
		}

		matched
	}
}

fn default_max_file_size() -> u64 {
	DEFAULT_MAX_FILE_SIZE
}

const DATA_CACHE_SCHEMA_VERSION: u32 = 1;
const DATA_CACHE_FILE_NAME: &str = "data-v1.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct DataScriptCache {
	schema_version: u32,
	entries: BTreeMap<String, ScriptCacheEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ScriptCacheEntry {
	command: String,
	format: String,
	watch: Vec<String>,
	watch_fingerprints: BTreeMap<String, WatchFingerprint>,
	value: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct WatchFingerprint {
	/// Whether the watched path is an existing file. Script output is only
	/// cached while every watched path is one; a typo, glob, or directory
	/// could never signal a change.
	exists: bool,
	size: u64,
	modified_unix_ms: u64,
	#[serde(default)]
	changed_unix_ns: u64,
}

fn data_cache_path(root: &Path) -> PathBuf {
	root.join(".mdt").join("cache").join(DATA_CACHE_FILE_NAME)
}

#[cold]
#[inline(never)]
fn load_script_cache(root: &Path) -> DataScriptCache {
	let cache_path = data_cache_path(root);
	let Ok(bytes) = std::fs::read(cache_path) else {
		return DataScriptCache {
			schema_version: DATA_CACHE_SCHEMA_VERSION,
			entries: BTreeMap::new(),
		};
	};

	let Ok(cache) = serde_json::from_slice::<DataScriptCache>(&bytes) else {
		return DataScriptCache {
			schema_version: DATA_CACHE_SCHEMA_VERSION,
			entries: BTreeMap::new(),
		};
	};

	if cache.schema_version != DATA_CACHE_SCHEMA_VERSION {
		return DataScriptCache {
			schema_version: DATA_CACHE_SCHEMA_VERSION,
			entries: BTreeMap::new(),
		};
	}

	cache
}

#[cold]
#[inline(never)]
fn save_script_cache(root: &Path, cache: &DataScriptCache) {
	let cache_path = data_cache_path(root);
	let Some(cache_dir) = cache_path.parent() else {
		return;
	};

	if std::fs::create_dir_all(cache_dir).is_err() {
		return;
	}

	let Ok(payload) = serde_json::to_vec_pretty(cache) else {
		return;
	};

	let temp_path = cache_path.with_extension(format!(
		"json.tmp-{}-{}",
		std::process::id(),
		std::time::SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.map_or(0, |duration| duration.as_nanos())
	));

	if std::fs::write(&temp_path, payload).is_err() {
		return;
	}

	if std::fs::rename(&temp_path, &cache_path).is_err() {
		let _ = std::fs::remove_file(temp_path);
	}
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

		for pattern in &formatter.patterns {
			validate_formatter_pattern(pattern).map_err(|e| {
				MdtError::ConfigParse(format!(
					"invalid formatter pattern `{pattern}` for command `{}`: {e}",
					formatter.command
				))
			})?;
		}

		for pattern in &formatter.ignore {
			validate_formatter_pattern(pattern).map_err(|e| {
				MdtError::ConfigParse(format!(
					"invalid formatter ignore pattern `{pattern}` for command `{}`: {e}",
					formatter.command
				))
			})?;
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

impl<'de> Deserialize<'de> for CodeBlockFilter {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		struct CodeBlockFilterVisitor;

		impl<'de> serde::de::Visitor<'de> for CodeBlockFilterVisitor {
			type Value = CodeBlockFilter;

			fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
				f.write_str("a boolean, a string, or an array of strings")
			}

			fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
				Ok(CodeBlockFilter::Bool(v))
			}

			fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
				Ok(CodeBlockFilter::InfoString(v.to_string()))
			}

			fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
				Ok(CodeBlockFilter::InfoString(v))
			}

			fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
			where
				A: serde::de::SeqAccess<'de>,
			{
				let mut items = Vec::with_capacity(seq.size_hint().unwrap_or(0));
				while let Some(item) = seq.next_element::<String>()? {
					items.push(item);
				}
				Ok(CodeBlockFilter::InfoStrings(items))
			}
		}

		deserializer.deserialize_any(CodeBlockFilterVisitor)
	}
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
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludeConfig {
	/// Gitignore-style patterns for files and directories to skip during
	/// scanning. These are relative to the project root.
	///
	/// Examples: `"build/"`, `"*.generated.md"`, `"!important.md"`.
	#[serde(default)]
	pub patterns: Vec<String>,
	/// Controls whether mdt tags inside fenced code blocks are processed.
	///
	/// - `false` (default): tags in code blocks are processed normally.
	/// - `true`: tags inside **all** fenced code blocks are skipped.
	/// - A string (e.g., `"ignore"`): tags in code blocks whose info string
	///   contains the given string are skipped.
	/// - An array of strings: tags in code blocks whose info string contains
	///   **any** of the given strings are skipped.
	#[serde(default)]
	pub markdown_codeblocks: CodeBlockFilter,
	/// Block names to exclude from processing. Any provider or consumer
	/// block whose name appears in this list is completely ignored — it
	/// won't be scanned, matched, or updated.
	#[serde(default)]
	pub blocks: Vec<String>,
}

/// Configuration for including additional files in scanning.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncludeConfig {
	/// Additional glob patterns for files to scan.
	/// These are relative to the project root.
	#[serde(default)]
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

impl<'de> Deserialize<'de> for TemplateNamespaceSource {
	fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
	where
		D: serde::Deserializer<'de>,
	{
		struct TemplateNamespaceSourceVisitor;

		impl<'de> serde::de::Visitor<'de> for TemplateNamespaceSourceVisitor {
			type Value = TemplateNamespaceSource;

			fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
				f.write_str("a local template path string or a template namespace table")
			}

			fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
				Ok(TemplateNamespaceSource::Path(PathBuf::from(v)))
			}

			fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
				Ok(TemplateNamespaceSource::Path(PathBuf::from(v)))
			}

			fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
			where
				A: serde::de::MapAccess<'de>,
			{
				let mut path: Option<PathBuf> = None;
				let mut git: Option<String> = None;
				let mut rev: Option<String> = None;
				let mut tag: Option<String> = None;
				let mut branch: Option<String> = None;
				let mut url: Option<String> = None;
				let mut sha256: Option<String> = None;
				let mut vars: Option<BTreeMap<String, serde_json::Value>> = None;
				let mut data: Option<Vec<String>> = None;

				while let Some(key) = map.next_key::<String>()? {
					match key.as_str() {
						"path" => {
							if path.is_some() {
								return Err(serde::de::Error::duplicate_field("path"));
							}
							path = Some(map.next_value()?);
						}
						"git" => {
							if git.is_some() {
								return Err(serde::de::Error::duplicate_field("git"));
							}
							git = Some(map.next_value()?);
						}
						"rev" => {
							if rev.is_some() {
								return Err(serde::de::Error::duplicate_field("rev"));
							}
							rev = Some(map.next_value()?);
						}
						"tag" => {
							if tag.is_some() {
								return Err(serde::de::Error::duplicate_field("tag"));
							}
							tag = Some(map.next_value()?);
						}
						"branch" => {
							if branch.is_some() {
								return Err(serde::de::Error::duplicate_field("branch"));
							}
							branch = Some(map.next_value()?);
						}
						"url" => {
							if url.is_some() {
								return Err(serde::de::Error::duplicate_field("url"));
							}
							url = Some(map.next_value()?);
						}
						"sha256" => {
							if sha256.is_some() {
								return Err(serde::de::Error::duplicate_field("sha256"));
							}
							sha256 = Some(map.next_value()?);
						}
						"vars" => {
							if vars.is_some() {
								return Err(serde::de::Error::duplicate_field("vars"));
							}
							vars = Some(map.next_value()?);
						}
						"data" => {
							if data.is_some() {
								return Err(serde::de::Error::duplicate_field("data"));
							}
							data = Some(map.next_value()?);
						}
						other => {
							return Err(serde::de::Error::unknown_field(
								other,
								&[
									"path", "git", "rev", "tag", "branch", "url", "sha256", "vars",
									"data",
								],
							));
						}
					}
				}

				let vars = vars.unwrap_or_default();

				if let Some(git) = git {
					if url.is_some() || sha256.is_some() {
						return Err(serde::de::Error::custom(
							"git template namespace cannot specify `url` or `sha256`",
						));
					}
					Ok(TemplateNamespaceSource::Git(GitTemplateSource {
						git,
						rev,
						tag,
						branch,
						path,
						vars,
						data,
					}))
				} else if let Some(url) = url {
					if path.is_some() || rev.is_some() || tag.is_some() || branch.is_some() {
						return Err(serde::de::Error::custom(
							"url template namespace cannot specify `path`, `rev`, `tag`, or \
							 `branch`",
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
						return Err(serde::de::Error::custom(
							"local template namespace cannot specify `rev`, `tag`, `branch`, or \
							 `sha256`",
						));
					}
					Ok(TemplateNamespaceSource::Local(LocalTemplateSource {
						path,
						vars,
						data,
					}))
				} else {
					Err(serde::de::Error::custom(
						"template namespace table must specify `path`, `git`, or `url`",
					))
				}
			}
		}

		deserializer.deserialize_any(TemplateNamespaceSourceVisitor)
	}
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
	pub fn vars(&self) -> Option<&BTreeMap<String, serde_json::Value>> {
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
			if let Ok(json) = serde_json::to_string(vars) {
				out.push_str("|vars=");
				out.push_str(&json);
			}
		}
		if let Some(allow) = self.data_allowlist() {
			let mut sorted: Vec<&str> = allow.iter().map(String::as_str).collect();
			sorted.sort_unstable();
			out.push_str("|data=");
			out.push_str(&sorted.join(","));
		}

		out
	}
}

/// Local directory or `*.t.md` file source under `[templates.namespaces]`.
#[derive(Debug, Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LocalTemplateSource {
	/// Path to a directory or `*.t.md` file, relative to the project root.
	pub path: PathBuf,
	/// Optional template variables scoped to providers in this namespace.
	/// Merged over project `[data]` and overridden by consumer block arguments.
	#[serde(default)]
	pub vars: BTreeMap<String, serde_json::Value>,
	/// Optional allowlist of project `[data]` namespaces visible to this
	/// template namespace.
	#[serde(default)]
	pub data: Option<Vec<String>>,
}

/// Git repository source under `[templates.namespaces]`.
#[derive(Debug, Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct GitTemplateSource {
	/// Git repository URL or path (HTTPS, SSH, or local repo path).
	pub git: String,
	/// Exact commit SHA to check out.
	#[serde(default)]
	pub rev: Option<String>,
	/// Git tag to check out.
	#[serde(default)]
	pub tag: Option<String>,
	/// Git branch to check out.
	#[serde(default)]
	pub branch: Option<String>,
	/// Optional subdirectory or `*.t.md` file inside the repository.
	#[serde(default)]
	pub path: Option<PathBuf>,
	/// Optional template variables scoped to providers in this namespace.
	#[serde(default)]
	pub vars: BTreeMap<String, serde_json::Value>,
	/// Optional allowlist of project `[data]` namespaces visible to this
	/// template namespace.
	#[serde(default)]
	pub data: Option<Vec<String>>,
}

/// Remote HTTP(S) `*.t.md` URL source under `[templates.namespaces]`.
#[derive(Debug, Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UrlTemplateSource {
	/// HTTP(S) URL of a `*.t.md` template file.
	pub url: String,
	/// Optional 64-character hex SHA-256 digest for integrity verification.
	#[serde(default)]
	pub sha256: Option<String>,
	/// Optional template variables scoped to providers in this namespace.
	#[serde(default)]
	pub vars: BTreeMap<String, serde_json::Value>,
	/// Optional allowlist of project `[data]` namespaces visible to this
	/// template namespace.
	#[serde(default)]
	pub data: Option<Vec<String>>,
}

/// Configuration for additional template search paths and template namespaces.
#[derive(Debug, Default, Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TemplatesConfig {
	/// Additional directories to search for global (un-namespaced) `*.t.md`
	/// template files. These are relative to the project root.
	#[serde(default)]
	pub paths: Vec<PathBuf>,
	/// Named template namespaces mapping a namespace prefix (such as `cli`,
	/// `org`, or `"docs.api"`) to a local directory/file, Git repository, or
	/// remote HTTP(S) URL.
	#[serde(default)]
	pub namespaces: BTreeMap<String, TemplateNamespaceSource>,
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
	let mut seen_local_paths: HashMap<PathBuf, &str> = HashMap::new();

	for (namespace, source) in &templates.namespaces {
		if !crate::lexer::is_valid_block_name(namespace) {
			return Err(MdtError::ConfigParse(format!(
				"{}: invalid `[templates.namespaces]` key `{namespace}`: namespace keys must \
				 match `[A-Za-z_][A-Za-z0-9_-]*` segments separated by `.`",
				config_path.display()
			)));
		}

		if let Some(allowlist) = source.data_allowlist() {
			for key in allowlist {
				if key.trim().is_empty() {
					return Err(MdtError::ConfigParse(format!(
						"{}: `[templates.namespaces.{namespace}]` `data` allowlist contains an \
						 empty entry",
						config_path.display()
					)));
				}
			}
		}

		match source {
			TemplateNamespaceSource::Path(path) => {
				validate_local_namespace_path(
					namespace,
					path,
					root,
					config_path,
					&global_paths,
					&mut seen_local_paths,
				)?;
			}
			TemplateNamespaceSource::Local(local) => {
				validate_local_namespace_path(
					namespace,
					&local.path,
					root,
					config_path,
					&global_paths,
					&mut seen_local_paths,
				)?;
			}
			TemplateNamespaceSource::Git(git) => {
				let repo = git.git.trim();
				if repo.is_empty() || repo.starts_with('-') {
					return Err(MdtError::ConfigParse(format!(
						"{}: `[templates.namespaces.{namespace}]` `git` must be a non-empty \
						 repository URL or path and cannot start with `-`",
						config_path.display()
					)));
				}

				let ref_count = usize::from(git.rev.is_some())
					+ usize::from(git.tag.is_some())
					+ usize::from(git.branch.is_some());
				if ref_count > 1 {
					return Err(MdtError::ConfigParse(format!(
						"{}: `[templates.namespaces.{namespace}]` must specify at most one of \
						 `rev`, `tag`, or `branch`",
						config_path.display()
					)));
				}

				for (label, value) in [
					("rev", git.rev.as_deref()),
					("tag", git.tag.as_deref()),
					("branch", git.branch.as_deref()),
				] {
					if let Some(raw) = value {
						let trimmed = raw.trim();
						if trimmed.is_empty() || trimmed.starts_with('-') {
							return Err(MdtError::ConfigParse(format!(
								"{}: `[templates.namespaces.{namespace}]` `{label}` must be \
								 non-empty and cannot start with `-`",
								config_path.display()
							)));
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
						return Err(MdtError::ConfigParse(format!(
							"{}: `[templates.namespaces.{namespace}]` `path` (`{}`) must be a \
							 relative path inside the repository without `..`",
							config_path.display(),
							subpath.display()
						)));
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
					return Err(MdtError::ConfigParse(format!(
						"{}: `[templates.namespaces.{namespace}]` `url` must be a valid \
						 `http://` or `https://` URL",
						config_path.display()
					)));
				}

				if let Some(sha) = &url.sha256 {
					if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
						return Err(MdtError::ConfigParse(format!(
							"{}: `[templates.namespaces.{namespace}]` `sha256` must be a \
							 64-character hexadecimal SHA-256 digest",
							config_path.display()
						)));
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
	seen_local_paths: &mut HashMap<PathBuf, &'a str>,
) -> MdtResult<()> {
	if path.as_os_str().is_empty() {
		return Err(MdtError::ConfigParse(format!(
			"{}: `[templates.namespaces.{namespace}]` path cannot be empty",
			config_path.display()
		)));
	}

	let normalized = crate::project::normalize_lexically(&root.join(path));
	if let Some(existing_ns) = seen_local_paths.insert(normalized.clone(), namespace) {
		return Err(MdtError::ConfigParse(format!(
			"{}: `[templates.namespaces]` entries `{existing_ns}` and `{namespace}` map to the \
			 same path `{}`",
			config_path.display(),
			normalize_path_key(path)
		)));
	}

	if global_paths.iter().any(|global| global == &normalized) {
		return Err(MdtError::ConfigParse(format!(
			"{}: path `{}` cannot appear in both `[templates] paths` and \
			 `[templates.namespaces.{namespace}]`",
			config_path.display(),
			normalize_path_key(path)
		)));
	}

	Ok(())
}

#[cold]
#[inline(never)]
fn cfg_err(config_path: &Path, message: impl std::fmt::Display) -> MdtError {
	MdtError::ConfigParse(format!("{}: {message}", config_path.display()))
}

#[cold]
#[inline(never)]
fn expect_table(
	value: toml::Value,
	field: &str,
	config_path: &Path,
) -> MdtResult<toml::map::Map<String, toml::Value>> {
	match value {
		toml::Value::Table(table) => Ok(table),
		other => {
			Err(cfg_err(
				config_path,
				format!(
					"invalid type for `{field}`: expected table, found {}",
					other.type_str()
				),
			))
		}
	}
}

#[cold]
#[inline(never)]
fn expect_string(value: toml::Value, field: &str, config_path: &Path) -> MdtResult<String> {
	match value {
		toml::Value::String(s) => Ok(s),
		other => {
			Err(cfg_err(
				config_path,
				format!(
					"invalid type for `{field}`: expected string, found {}",
					other.type_str()
				),
			))
		}
	}
}

#[cold]
#[inline(never)]
fn expect_bool(value: toml::Value, field: &str, config_path: &Path) -> MdtResult<bool> {
	match value {
		toml::Value::Boolean(b) => Ok(b),
		other => {
			Err(cfg_err(
				config_path,
				format!(
					"invalid type for `{field}`: expected boolean, found {}",
					other.type_str()
				),
			))
		}
	}
}

#[cold]
#[inline(never)]
fn expect_string_vec(
	value: toml::Value,
	field: &str,
	config_path: &Path,
) -> MdtResult<Vec<String>> {
	match value {
		toml::Value::Array(items) => {
			let mut out = Vec::with_capacity(items.len());
			for item in items {
				out.push(expect_string(item, field, config_path)?);
			}
			Ok(out)
		}
		other => {
			Err(cfg_err(
				config_path,
				format!(
					"invalid type for `{field}`: expected array of strings, found {}",
					other.type_str()
				),
			))
		}
	}
}

#[cold]
#[inline(never)]
fn expect_path_vec(value: toml::Value, field: &str, config_path: &Path) -> MdtResult<Vec<PathBuf>> {
	Ok(expect_string_vec(value, field, config_path)?
		.into_iter()
		.map(PathBuf::from)
		.collect())
}

#[cold]
#[inline(never)]
fn parse_padding_value(
	value: toml::Value,
	field: &str,
	config_path: &Path,
) -> MdtResult<PaddingValue> {
	match value {
		toml::Value::Boolean(b) => Ok(PaddingValue::Bool(b)),
		toml::Value::Integer(i) => {
			u32::try_from(i).map(PaddingValue::Lines).map_err(|_| {
				cfg_err(
					config_path,
					format!("`{field}` must be a non-negative integer"),
				)
			})
		}
		other => {
			Err(cfg_err(
				config_path,
				format!(
					"invalid type for `{field}`: expected boolean or non-negative integer, found \
					 {}",
					other.type_str()
				),
			))
		}
	}
}

#[cold]
#[inline(never)]
fn parse_code_block_filter(value: toml::Value, config_path: &Path) -> MdtResult<CodeBlockFilter> {
	match value {
		toml::Value::Boolean(b) => Ok(CodeBlockFilter::Bool(b)),
		toml::Value::String(s) => Ok(CodeBlockFilter::InfoString(s)),
		toml::Value::Array(items) => {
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
			Err(cfg_err(
				config_path,
				format!(
					"invalid type for `exclude.markdown_codeblocks`: expected boolean, string, or \
					 array of strings, found {}",
					other.type_str()
				),
			))
		}
	}
}

#[cold]
#[inline(never)]
fn parse_data_source_value(
	value: toml::Value,
	key_name: &str,
	config_path: &Path,
) -> MdtResult<DataSource> {
	match value {
		toml::Value::String(s) => Ok(DataSource::Path(PathBuf::from(s))),
		toml::Value::Table(table) => {
			let mut path: Option<PathBuf> = None;
			let mut format: Option<String> = None;
			let mut command: Option<String> = None;
			let mut watch: Option<Vec<PathBuf>> = None;

			for (k, v) in table {
				match k.as_str() {
					"path" => {
						path = Some(PathBuf::from(expect_string(v, "data.path", config_path)?));
					}
					"format" => format = Some(expect_string(v, "data.format", config_path)?),
					"command" => command = Some(expect_string(v, "data.command", config_path)?),
					"watch" => watch = Some(expect_path_vec(v, "data.watch", config_path)?),
					other => {
						return Err(cfg_err(
							config_path,
							format!(
								"unknown data source field `{other}` in `[data.{key_name}]`, \
								 expected one of `path`, `format`, `command`, `watch`"
							),
						));
					}
				}
			}

			if let Some(command) = command {
				if path.is_some() {
					return Err(cfg_err(
						config_path,
						format!(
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
						format!("file data source `{key_name}` does not support `watch`"),
					));
				}
				let format = format.ok_or_else(|| {
					cfg_err(
						config_path,
						format!("data source `{key_name}` is missing required field `format`"),
					)
				})?;
				Ok(DataSource::Typed(TypedDataSource { path, format }))
			} else {
				Err(cfg_err(
					config_path,
					format!(
						"data source `{key_name}` table must specify `path` (with `format`) or \
						 `command`"
					),
				))
			}
		}
		other => {
			Err(cfg_err(
				config_path,
				format!(
					"invalid type for data source `{key_name}`: expected string or table, found {}",
					other.type_str()
				),
			))
		}
	}
}

#[cold]
#[inline(never)]
fn parse_template_namespace_source_value(
	value: toml::Value,
	ns: &str,
	config_path: &Path,
) -> MdtResult<TemplateNamespaceSource> {
	match value {
		toml::Value::String(s) => Ok(TemplateNamespaceSource::Path(PathBuf::from(s))),
		toml::Value::Table(table) => {
			let mut path: Option<PathBuf> = None;
			let mut git: Option<String> = None;
			let mut rev: Option<String> = None;
			let mut tag: Option<String> = None;
			let mut branch: Option<String> = None;
			let mut url: Option<String> = None;
			let mut sha256: Option<String> = None;
			let mut vars: BTreeMap<String, serde_json::Value> = BTreeMap::new();
			let mut data: Option<Vec<String>> = None;

			for (k, v) in table {
				match k.as_str() {
					"path" => path = Some(PathBuf::from(expect_string(v, "path", config_path)?)),
					"git" => git = Some(expect_string(v, "git", config_path)?),
					"rev" => rev = Some(expect_string(v, "rev", config_path)?),
					"tag" => tag = Some(expect_string(v, "tag", config_path)?),
					"branch" => branch = Some(expect_string(v, "branch", config_path)?),
					"url" => url = Some(expect_string(v, "url", config_path)?),
					"sha256" => sha256 = Some(expect_string(v, "sha256", config_path)?),
					"vars" => {
						let vars_table = expect_table(v, "vars", config_path)?;
						let path_display = config_path.display().to_string();
						for (vk, vv) in vars_table {
							vars.insert(vk, toml_to_json(vv, &path_display)?);
						}
					}
					"data" => data = Some(expect_string_vec(v, "data", config_path)?),
					other => {
						return Err(cfg_err(
							config_path,
							format!(
								"unknown field `{other}` in `[templates.namespaces.{ns}]`, \
								 expected one of `path`, `git`, `rev`, `tag`, `branch`, `url`, \
								 `sha256`, `vars`, `data`"
							),
						));
					}
				}
			}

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
					path,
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
					path,
					vars,
					data,
				}))
			} else {
				Err(cfg_err(
					config_path,
					format!(
						"`[templates.namespaces.{ns}]` table must specify `path`, `git`, or `url`"
					),
				))
			}
		}
		other => {
			Err(cfg_err(
				config_path,
				format!(
					"invalid type for `[templates.namespaces.{ns}]`: expected string or table, \
					 found {}",
					other.type_str()
				),
			))
		}
	}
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

	/// Parse an [`MdtConfig`] from a generic [`toml::Value`] tree, reusing the
	/// single `toml::Value` deserializer shared with TOML `[data]` sources.
	#[cold]
	#[inline(never)]
	fn from_toml_value(value: toml::Value, config_path: &Path) -> MdtResult<Self> {
		let root_table = expect_table(value, "mdt.toml", config_path)?;

		let mut data = HashMap::new();
		let mut exclude = ExcludeConfig::default();
		let mut include = IncludeConfig::default();
		let mut templates = TemplatesConfig::default();
		let mut max_file_size = DEFAULT_MAX_FILE_SIZE;
		let mut padding = None;
		let mut format = FormatConfig::default();
		let mut formatters = Vec::new();
		let mut disable_gitignore = false;
		let mut check = CheckConfig::default();

		for (key, val) in root_table {
			match key.as_str() {
				"data" => {
					let table = expect_table(val, "data", config_path)?;
					for (ns, entry) in table {
						let parsed = parse_data_source_value(entry, &ns, config_path)?;
						data.insert(ns, parsed);
					}
				}
				"exclude" => {
					let table = expect_table(val, "exclude", config_path)?;
					for (k, v) in table {
						match k.as_str() {
							"patterns" => {
								exclude.patterns =
									expect_string_vec(v, "exclude.patterns", config_path)?;
							}
							"markdown_codeblocks" => {
								exclude.markdown_codeblocks =
									parse_code_block_filter(v, config_path)?;
							}
							"blocks" => {
								exclude.blocks =
									expect_string_vec(v, "exclude.blocks", config_path)?;
							}
							other => {
								return Err(cfg_err(
									config_path,
									format!(
										"unknown field `{other}` in `[exclude]`, expected one of \
										 `patterns`, `markdown_codeblocks`, `blocks`"
									),
								));
							}
						}
					}
				}
				"include" => {
					let table = expect_table(val, "include", config_path)?;
					for (k, v) in table {
						match k.as_str() {
							"patterns" => {
								include.patterns =
									expect_string_vec(v, "include.patterns", config_path)?;
							}
							other => {
								return Err(cfg_err(
									config_path,
									format!(
										"unknown field `{other}` in `[include]`, expected \
										 `patterns`"
									),
								));
							}
						}
					}
				}
				"templates" => {
					let table = expect_table(val, "templates", config_path)?;
					for (k, v) in table {
						match k.as_str() {
							"paths" => {
								templates.paths =
									expect_path_vec(v, "templates.paths", config_path)?;
							}
							"namespaces" => {
								let ns_table =
									expect_table(v, "templates.namespaces", config_path)?;
								for (ns, src) in ns_table {
									let parsed = parse_template_namespace_source_value(
										src,
										&ns,
										config_path,
									)?;
									templates.namespaces.insert(ns, parsed);
								}
							}
							other => {
								return Err(cfg_err(
									config_path,
									format!(
										"unknown field `{other}` in `[templates]`, expected one \
										 of `paths`, `namespaces`"
									),
								));
							}
						}
					}
				}
				"max_file_size" => {
					match val {
						toml::Value::Integer(i) => {
							max_file_size = u64::try_from(i).map_err(|_| {
								cfg_err(
									config_path,
									"`max_file_size` must be a non-negative integer",
								)
							})?;
						}
						other => {
							return Err(cfg_err(
								config_path,
								format!(
									"invalid type for `max_file_size`: expected integer, found {}",
									other.type_str()
								),
							));
						}
					}
				}
				"padding" => {
					let table = expect_table(val, "padding", config_path)?;
					let mut before = PaddingValue::default();
					let mut after = PaddingValue::default();
					for (k, v) in table {
						match k.as_str() {
							"before" => {
								before = parse_padding_value(v, "padding.before", config_path)?;
							}
							"after" => {
								after = parse_padding_value(v, "padding.after", config_path)?;
							}
							other => {
								return Err(cfg_err(
									config_path,
									format!(
										"unknown field `{other}` in `[padding]`, expected one of \
										 `before`, `after`"
									),
								));
							}
						}
					}
					padding = Some(PaddingConfig { before, after });
				}
				"format" => {
					let table = expect_table(val, "format", config_path)?;
					for (k, v) in table {
						match k.as_str() {
							"preset" => {
								let s = expect_string(v, "format.preset", config_path)?;
								match s.as_str() {
									"dprint-markdown" => {
										format.preset = Some(FormatPreset::DprintMarkdown);
									}
									other => {
										return Err(cfg_err(
											config_path,
											format!(
												"unknown variant `{other}` for `format.preset`, \
												 expected `dprint-markdown`"
											),
										));
									}
								}
							}
							"tables" => {
								format.tables = Some(expect_bool(v, "format.tables", config_path)?);
							}
							"trailing_whitespace" => {
								format.trailing_whitespace = Some(expect_bool(
									v,
									"format.trailing_whitespace",
									config_path,
								)?);
							}
							other => {
								return Err(cfg_err(
									config_path,
									format!(
										"unknown field `{other}` in `[format]`, expected one of \
										 `preset`, `tables`, `trailing_whitespace`"
									),
								));
							}
						}
					}
				}
				"formatters" => {
					match val {
						toml::Value::Array(items) => {
							for item in items {
								let table = expect_table(item, "formatters", config_path)?;
								let mut command: Option<String> = None;
								let mut patterns: Option<Vec<String>> = None;
								let mut ignore: Vec<String> = Vec::new();
								for (k, v) in table {
									match k.as_str() {
										"command" => {
											command = Some(expect_string(
												v,
												"formatters.command",
												config_path,
											)?);
										}
										"patterns" => {
											patterns = Some(expect_string_vec(
												v,
												"formatters.patterns",
												config_path,
											)?);
										}
										"ignore" => {
											ignore = expect_string_vec(
												v,
												"formatters.ignore",
												config_path,
											)?;
										}
										other => {
											return Err(cfg_err(
												config_path,
												format!(
													"unknown field `{other}` in `[[formatters]]`, \
													 expected one of `command`, `patterns`, \
													 `ignore`"
												),
											));
										}
									}
								}
								let command = command.ok_or_else(|| {
									cfg_err(config_path, "`[[formatters]]` entry missing `command`")
								})?;
								let patterns = patterns.ok_or_else(|| {
									cfg_err(
										config_path,
										"`[[formatters]]` entry missing `patterns`",
									)
								})?;
								formatters.push(FormatterConfig {
									command,
									patterns,
									ignore,
								});
							}
						}
						other => {
							return Err(cfg_err(
								config_path,
								format!(
									"invalid type for `formatters`: expected array of tables, \
									 found {}",
									other.type_str()
								),
							));
						}
					}
				}
				"disable_gitignore" => {
					disable_gitignore = expect_bool(val, "disable_gitignore", config_path)?;
				}
				"check" => {
					let table = expect_table(val, "check", config_path)?;
					for (k, v) in table {
						match k.as_str() {
							"comparison" => {
								let s = expect_string(v, "check.comparison", config_path)?;
								check.comparison = match s.as_str() {
									"strict" => ComparisonMode::Strict,
									"lenient" => ComparisonMode::Lenient,
									other => {
										return Err(cfg_err(
											config_path,
											format!(
												"unknown variant `{other}` for \
												 `check.comparison`, expected `strict` or \
												 `lenient`"
											),
										));
									}
								};
							}
							other => {
								return Err(cfg_err(
									config_path,
									format!(
										"unknown field `{other}` in `[check]`, expected \
										 `comparison`"
									),
								));
							}
						}
					}
				}
				other => {
					return Err(cfg_err(
						config_path,
						format!(
							"unknown field `{other}`, expected one of `data`, `exclude`, \
							 `include`, `templates`, `max_file_size`, `padding`, `format`, \
							 `formatters`, `disable_gitignore`, `check`"
						),
					));
				}
			}
		}

		Ok(Self {
			data,
			exclude,
			include,
			templates,
			max_file_size,
			padding,
			format,
			formatters,
			disable_gitignore,
			check,
		})
	}

	/// Load the config from the first discovered config file at `root`, returning
	/// both the resolved config path and the parsed [`MdtConfig`].
	#[instrument]
	pub(crate) fn load_with_path(root: &Path) -> MdtResult<Option<(PathBuf, MdtConfig)>> {
		let Some(config_path) = Self::resolve_path(root) else {
			trace!("no config file found");

			return Ok(None);
		};

		debug!(config_path = %config_path.display(), "loading config file");
		let content = std::fs::read_to_string(&config_path)?;
		let raw: toml::Value = toml::from_str(&content).map_err(|error| {
			MdtError::ConfigParse(format!("{}: {error}", config_path.display()))
		})?;
		let config = Self::from_toml_value(raw, &config_path)?;
		validate_formatters(&config.formatters)?;
		validate_templates(&config.templates, root, &config_path)?;

		for pattern in &config.include.patterns {
			Glob::new(pattern).map_err(|error| {
				MdtError::ConfigParse(format!(
					"{}: invalid `[include] patterns` entry `{pattern}`: {error}",
					config_path.display()
				))
			})?;
		}

		Ok(Some((config_path, config)))
	}

	/// Load the config from the first discovered config file at `root`.
	/// Returns `None` if the file does not exist.
	pub fn load(root: &Path) -> MdtResult<Option<MdtConfig>> {
		Ok(Self::load_with_path(root)?.map(|(_, config)| config))
	}

	/// Read each data file and parse it into a `serde_json::Value` keyed by
	/// namespace.
	#[instrument(skip(self), fields(data_sources = self.data.len()))]
	pub fn load_data(&self, root: &Path) -> MdtResult<HashMap<String, serde_json::Value>> {
		if self.data.is_empty() {
			return Ok(HashMap::new());
		}

		let mut data = HashMap::with_capacity(self.data.len());
		let mut script_cache: Option<DataScriptCache> = None;

		let mut namespaces: Vec<&str> = self.data.keys().map(String::as_str).collect();
		namespaces.sort_unstable();

		for namespace in namespaces {
			trace!(namespace = %namespace, "loading data namespace");
			let source = self
				.data
				.get(namespace)
				.unwrap_or_else(|| panic!("missing namespace `{namespace}`"));

			let value = match source {
				DataSource::Path(rel_path) => {
					let abs_path = root.join(rel_path);
					let content = std::fs::read_to_string(&abs_path).map_err(|e| {
						MdtError::DataFile {
							path: rel_path.display().to_string(),
							reason: e.to_string(),
						}
					})?;
					let format = abs_path
						.extension()
						.and_then(|e| e.to_str())
						.unwrap_or("")
						.to_ascii_lowercase();
					parse_data_file(&content, format.as_str(), &rel_path.display().to_string())?
				}
				DataSource::Typed(typed) => {
					let rel_path = typed.path.as_path();
					let abs_path = root.join(rel_path);
					let content = std::fs::read_to_string(&abs_path).map_err(|e| {
						MdtError::DataFile {
							path: rel_path.display().to_string(),
							reason: e.to_string(),
						}
					})?;
					let format = typed.format.trim().to_ascii_lowercase();
					parse_data_file(&content, format.as_str(), &rel_path.display().to_string())?
				}
				DataSource::Script(script) => {
					let cache = script_cache.get_or_insert_with(|| {
						let mut loaded = load_script_cache(root);
						loaded.schema_version = DATA_CACHE_SCHEMA_VERSION;
						loaded
					});
					load_script_data_source(root, namespace, script, cache)?
				}
			};

			data.insert(namespace.to_string(), value);
		}

		if let Some(cache) = script_cache {
			save_script_cache(root, &cache);
		}

		debug!(namespaces_loaded = data.len(), "data loading complete");

		Ok(data)
	}
}

#[cold]
#[inline(never)]
fn load_script_data_source(
	root: &Path,
	namespace: &str,
	script: &ScriptDataSource,
	cache: &mut DataScriptCache,
) -> MdtResult<serde_json::Value> {
	let format = script
		.format
		.as_deref()
		.map(str::trim)
		.filter(|value| !value.is_empty())
		.map_or_else(|| "text".to_string(), str::to_ascii_lowercase);

	let mut watch: Vec<String> = script
		.watch
		.iter()
		.map(|path| normalize_path_key(path))
		.collect();
	watch.sort();
	watch.dedup();

	let watch_fingerprints: BTreeMap<String, WatchFingerprint> = watch
		.iter()
		.map(|watch_path| {
			let abs_watch = root.join(watch_path);
			(watch_path.clone(), watch_fingerprint(&abs_watch))
		})
		.collect();

	// Only use the cache when explicit watch files are configured and all of
	// them exist; otherwise nothing could ever invalidate the cached output.
	let cacheable = !watch.is_empty() && watch_fingerprints.values().all(|print| print.exists);

	if cacheable {
		if let Some(cached) = cache.entries.get(namespace) {
			if cached.command == script.command
				&& cached.format == format
				&& cached.watch == watch
				&& cached.watch_fingerprints == watch_fingerprints
			{
				return Ok(cached.value.clone());
			}
		}
	}

	let stdout = execute_script(root, namespace, &script.command)?;
	let value = parse_data_file(&stdout, &format, namespace)?;

	cache.entries.insert(
		namespace.to_string(),
		ScriptCacheEntry {
			command: script.command.clone(),
			format,
			watch,
			watch_fingerprints,
			value: value.clone(),
		},
	);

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
fn parse_data_file(
	content: &str,
	format: &str,
	path_display: &str,
) -> MdtResult<serde_json::Value> {
	match format {
		"text" | "string" | "raw" | "txt" => {
			// Drop the single trailing newline that files and command output
			// end with, as shell `$(...)` does, so `{{ release }}` fits inline.
			let text = content
				.strip_suffix("\r\n")
				.or_else(|| content.strip_suffix('\n'))
				.unwrap_or(content);
			Ok(serde_json::Value::String(text.to_string()))
		}
		"json" => {
			serde_json::from_str(content).map_err(|e| {
				MdtError::DataFile {
					path: path_display.to_string(),
					reason: e.to_string(),
				}
			})
		}
		"toml" => {
			let toml_value: toml::Value = toml::from_str(content).map_err(|e| {
				MdtError::DataFile {
					path: path_display.to_string(),
					reason: e.to_string(),
				}
			})?;
			toml_to_json(toml_value, path_display)
		}
		"yaml" | "yml" => crate::data_parsers::parse_yaml(content, path_display),
		"kdl" => crate::data_parsers::parse_kdl(content, path_display),
		"ini" => crate::data_parsers::parse_ini(content, path_display),
		other => Err(MdtError::UnsupportedDataFormat(other.to_string())),
	}
}

/// Convert a `toml::Value` to a `serde_json::Value`.
fn toml_to_json(value: toml::Value, path_display: &str) -> MdtResult<serde_json::Value> {
	let json = match value {
		toml::Value::String(s) => serde_json::Value::String(s),
		toml::Value::Integer(i) => serde_json::Value::from(i),
		toml::Value::Float(f) => {
			serde_json::Value::Number(serde_json::Number::from_f64(f).ok_or_else(|| {
				MdtError::UnconvertibleFloat {
					path: path_display.to_string(),
					value: f.to_string(),
				}
			})?)
		}
		toml::Value::Boolean(b) => serde_json::Value::Bool(b),
		toml::Value::Datetime(dt) => serde_json::Value::String(dt.to_string()),
		toml::Value::Array(arr) => {
			let items: MdtResult<Vec<serde_json::Value>> = arr
				.into_iter()
				.map(|v| toml_to_json(v, path_display))
				.collect();
			serde_json::Value::Array(items?)
		}
		toml::Value::Table(table) => {
			let mut map = serde_json::Map::new();
			for (k, v) in table {
				map.insert(k, toml_to_json(v, path_display)?);
			}

			serde_json::Value::Object(map)
		}
	};

	Ok(json)
}
