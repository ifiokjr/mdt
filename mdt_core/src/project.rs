use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::fs::Metadata;
use std::hash::Hash;
use std::hash::Hasher;
use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use serde::Deserialize;
use serde::Serialize;
use tracing::debug;
use tracing::instrument;

use crate::Block;
use crate::BlockType;
use crate::MdtError;
use crate::MdtResult;
use crate::config::CodeBlockFilter;
use crate::config::DEFAULT_MAX_FILE_SIZE;
use crate::config::FormatterConfig;
use crate::config::MdtConfig;
use crate::config::PaddingConfig;
use crate::engine::validate_transformers;
use crate::glob::Gitignore;
use crate::glob::GitignoreBuilder;
use crate::glob::Glob;
use crate::glob::GlobSet;
use crate::glob::GlobSetBuilder;
use crate::glob::IgnoreMatch;
use crate::index_cache;
use crate::index_cache::CachedFileEntry;
use crate::index_cache::FileFingerprint;
use crate::index_cache::ProjectIndexCache;
use crate::parser::ParseDiagnostic;
use crate::parser::parse_with_diagnostics;
use crate::source_scanner::parse_source_with_diagnostics;

/// Options for controlling how a project is scanned.
///
/// Use [`ScanOptions::default()`] for sensible defaults or
/// [`ScanOptions::from_config`] to construct from an [`MdtConfig`].
#[derive(Debug, Clone)]
pub struct ScanOptions {
	/// Gitignore-style patterns to exclude from scanning.
	pub exclude_patterns: Vec<String>,
	/// Glob patterns restricting which files to include.
	pub include_set: GlobSet,
	/// Directories to search for template files.
	pub template_paths: Vec<PathBuf>,
	/// Maximum file size to scan in bytes.
	pub max_file_size: u64,
	/// Whether to disable `.gitignore` integration.
	pub disable_gitignore: bool,
	/// How to handle markdown code blocks.
	pub markdown_codeblocks: CodeBlockFilter,
	/// Block names to exclude from scanning.
	pub excluded_blocks: Vec<String>,
	/// Whether to include content hashes in file fingerprints for cache validation.
	pub cache_verify_hash: bool,
}

impl Default for ScanOptions {
	fn default() -> Self {
		Self {
			exclude_patterns: Vec::new(),
			include_set: GlobSet::empty(),
			template_paths: Vec::new(),
			max_file_size: DEFAULT_MAX_FILE_SIZE,
			disable_gitignore: false,
			markdown_codeblocks: CodeBlockFilter::default(),
			excluded_blocks: Vec::new(),
			cache_verify_hash: false,
		}
	}
}

impl ScanOptions {
	/// Construct [`ScanOptions`] from an [`MdtConfig`].
	///
	/// This extracts the relevant scanning parameters from the configuration
	/// and builds the include glob set.
	pub fn from_config(config: Option<&MdtConfig>) -> Self {
		let exclude_patterns = config
			.map(|c| c.exclude.patterns.clone())
			.unwrap_or_default();
		let include_patterns = config.map(|c| &c.include.patterns[..]).unwrap_or_default();
		let template_paths = config
			.map(|c| c.templates.paths.clone())
			.unwrap_or_default();
		let max_file_size = config.map_or(DEFAULT_MAX_FILE_SIZE, |c| c.max_file_size);
		let disable_gitignore = config.is_some_and(|c| c.disable_gitignore);
		let markdown_codeblocks = config
			.map(|c| c.exclude.markdown_codeblocks.clone())
			.unwrap_or_default();
		let excluded_blocks = config.map(|c| c.exclude.blocks.clone()).unwrap_or_default();
		let cache_verify_hash = std::env::var_os("MDT_CACHE_VERIFY_HASH").is_some();

		let include_set = build_glob_set(include_patterns);

		Self {
			exclude_patterns,
			include_set,
			template_paths,
			max_file_size,
			disable_gitignore,
			markdown_codeblocks,
			excluded_blocks,
			cache_verify_hash,
		}
	}
}

/// Options controlling which validations are performed during check/update.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ValidationOptions {
	/// If true, unclosed blocks are ignored (not reported as diagnostics).
	pub ignore_unclosed_blocks: bool,
	/// If true, unused provider blocks (with no consumers) are ignored.
	pub ignore_unused_blocks: bool,
	/// If true, invalid block names are ignored.
	pub ignore_invalid_names: bool,
	/// If true, unknown transformer names and invalid transformer arguments
	/// are ignored.
	pub ignore_invalid_transformers: bool,
}

/// The kind of diagnostic produced during project scanning and validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub enum DiagnosticKind {
	/// A block was opened but never closed.
	UnclosedBlock { name: String },
	/// An unknown transformer name was used.
	UnknownTransformer { name: String },
	/// A transformer received the wrong number of arguments.
	InvalidTransformerArgs {
		name: String,
		expected: String,
		got: usize,
	},
	/// A provider block has no matching consumers.
	UnusedProvider { name: String },
	/// A closing tag has no open block with the same name.
	UnmatchedClosingTag { name: String },
	/// A comment that looks like an mdt tag but does not parse, so mdt
	/// ignores it.
	InvalidTag { tag: String },
	/// A block opens inside another block. Blocks cannot be nested: inside a
	/// consumer `mdt update` would overwrite the inner block, and inside a
	/// provider its tags would be copied into every consumer.
	NestedBlock { outer: String, inner: String },
	/// A provider tag outside a `*.t.md` template file, which mdt ignores.
	ProviderOutsideTemplate { name: String },
}

impl DiagnosticKind {
	/// The stable machine-readable code for this kind, such as
	/// `mdt::unclosed_block`, shared by the CLI, MCP server, and docs.
	pub fn code(&self) -> &'static str {
		match self {
			Self::UnclosedBlock { .. } => "mdt::unclosed_block",
			Self::UnknownTransformer { .. } => "mdt::unknown_transformer",
			Self::InvalidTransformerArgs { .. } => "mdt::invalid_transformer_args",
			Self::UnusedProvider { .. } => "mdt::unused_provider",
			Self::UnmatchedClosingTag { .. } => "mdt::unmatched_closing_tag",
			Self::InvalidTag { .. } => "mdt::invalid_tag",
			Self::NestedBlock { .. } => "mdt::nested_block",
			Self::ProviderOutsideTemplate { .. } => "mdt::provider_outside_template",
		}
	}
}

/// A diagnostic produced during project scanning and validation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectDiagnostic {
	/// The file where the diagnostic was found.
	pub file: PathBuf,
	/// The kind of diagnostic.
	pub kind: DiagnosticKind,
	/// 1-indexed line number.
	pub line: usize,
	/// 1-indexed column number.
	pub column: usize,
}

impl ProjectDiagnostic {
	/// Check whether this diagnostic should be treated as an error given the
	/// supplied options. Errors stop `check`, `update`, and `list`.
	pub fn is_error(&self, options: &ValidationOptions) -> bool {
		match &self.kind {
			// An unmatched closing tag is the other half of a misspelled or
			// malformed opening tag, so that block silently stops syncing.
			DiagnosticKind::UnclosedBlock { .. } | DiagnosticKind::UnmatchedClosingTag { .. } => {
				!options.ignore_unclosed_blocks
			}
			DiagnosticKind::UnknownTransformer { .. }
			| DiagnosticKind::InvalidTransformerArgs { .. } => !options.ignore_invalid_transformers,
			DiagnosticKind::InvalidTag { .. } => !options.ignore_invalid_names,
			DiagnosticKind::NestedBlock { .. } => true,
			DiagnosticKind::UnusedProvider { .. }
			| DiagnosticKind::ProviderOutsideTemplate { .. } => false,
		}
	}

	/// Check whether the supplied options silence this diagnostic entirely.
	/// Diagnostics that are neither errors nor ignored are warnings.
	pub fn is_ignored(&self, options: &ValidationOptions) -> bool {
		match &self.kind {
			DiagnosticKind::UnclosedBlock { .. } | DiagnosticKind::UnmatchedClosingTag { .. } => {
				options.ignore_unclosed_blocks
			}
			DiagnosticKind::UnknownTransformer { .. }
			| DiagnosticKind::InvalidTransformerArgs { .. } => options.ignore_invalid_transformers,
			DiagnosticKind::UnusedProvider { .. } => options.ignore_unused_blocks,
			DiagnosticKind::InvalidTag { .. } => options.ignore_invalid_names,
			DiagnosticKind::NestedBlock { .. } | DiagnosticKind::ProviderOutsideTemplate { .. } => {
				false
			}
		}
	}

	/// Human-readable message for this diagnostic.
	pub fn message(&self) -> String {
		match &self.kind {
			DiagnosticKind::UnclosedBlock { name } => {
				format!("missing closing tag for block `{name}`")
			}
			DiagnosticKind::UnknownTransformer { name } => {
				format!("unknown transformer `{name}`")
			}
			DiagnosticKind::InvalidTransformerArgs {
				name,
				expected,
				got,
			} => format!("transformer `{name}` expects {expected} argument(s), got {got}"),
			DiagnosticKind::UnusedProvider { name } => {
				format!("provider block `{name}` has no consumers")
			}
			DiagnosticKind::UnmatchedClosingTag { name } => {
				format!("closing tag `{{/{name}}}` has no matching opening tag")
			}
			DiagnosticKind::InvalidTag { tag } => {
				format!("`{tag}` looks like an mdt tag but cannot be parsed, so it is ignored")
			}
			DiagnosticKind::NestedBlock { outer, inner } => {
				format!("block `{inner}` is nested inside block `{outer}`; blocks cannot be nested")
			}
			DiagnosticKind::ProviderOutsideTemplate { name } => {
				format!(
					"provider block `{name}` is ignored because providers are only read from \
					 `*.t.md` files"
				)
			}
		}
	}
}

/// A scanned project containing all discovered blocks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
	/// Provider blocks keyed by block name. Each value is the provider block
	/// and the file path it was found in.
	pub providers: HashMap<String, ProviderEntry>,
	/// Consumer blocks grouped by file path.
	pub consumers: Vec<ConsumerEntry>,
	/// Diagnostics collected during scanning and validation.
	pub diagnostics: Vec<ProjectDiagnostic>,
}

/// A scanned project together with its loaded template data context.
///
/// This is the main entry point returned by [`scan_project_with_config`] and
/// consumed by [`check_project`](crate::check_project) and
/// [`compute_updates`](crate::compute_updates).
#[derive(Debug)]
pub struct ProjectContext {
	/// Project root used for config resolution and formatter execution.
	pub root: PathBuf,
	/// The scanned project with providers and consumers.
	pub project: Project,
	/// Template data loaded from files referenced in `mdt.toml`.
	pub data: HashMap<String, serde_json::Value>,
	/// Padding configuration controlling blank lines between tags and content.
	/// `None` means no padding is applied.
	pub padding: Option<PaddingConfig>,
	/// Internal formatting applied to block content.
	pub format: crate::config::ResolvedFormatRules,
	/// Ordered formatter pipeline entries used to normalize full-file output.
	pub formatters: Vec<FormatterConfig>,
	/// Source scanning code block filtering needed when reparsing source files.
	pub markdown_codeblocks: CodeBlockFilter,
	/// Check comparison mode (`strict` or `lenient`).
	pub comparison: crate::config::ComparisonMode,
}

impl ProjectContext {
	/// Find all provider block names referenced by consumers but missing a
	/// provider definition.
	pub fn find_missing_providers(&self) -> Vec<String> {
		find_missing_providers(&self.project)
	}
}

/// Resolve an optional project root path to an absolute path.
///
/// If `path` is `None`, falls back to the current working directory and uses
/// `.` if the current directory cannot be determined. Relative paths are
/// made absolute and `.`/`..` components are resolved lexically, so every
/// file path derived from the root — including paths stored in the scan
/// cache — stays valid no matter which directory mdt runs from.
pub fn resolve_root(path: Option<&Path>) -> PathBuf {
	let root = path.map_or_else(
		|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
		PathBuf::from,
	);
	let absolute = std::path::absolute(&root).unwrap_or(root);
	normalize_lexically(&absolute)
}

/// Remove `.` components and resolve `..` against the preceding component
/// without touching the filesystem.
pub fn normalize_lexically(path: &Path) -> PathBuf {
	let mut components: Vec<std::path::Component<'_>> = Vec::new();

	for component in path.components() {
		match component {
			std::path::Component::CurDir => {}
			std::path::Component::ParentDir => {
				let parent_is_normal =
					matches!(components.last(), Some(std::path::Component::Normal(_)));
				if parent_is_normal {
					components.pop();
				} else if !matches!(
					components.last(),
					Some(std::path::Component::RootDir | std::path::Component::Prefix(_))
				) {
					components.push(component);
				}
			}
			other => components.push(other),
		}
	}

	components.iter().collect()
}

/// Render a path relative to the project root for user-facing display.
///
/// If `path` is outside `root`, the full path is returned unchanged.
/// Separators are normalized to forward slashes on every platform so
/// diagnostics render identically across operating systems.
pub fn relative_display_path(path: &Path, root: &Path) -> String {
	let rendered = path
		.strip_prefix(root)
		.unwrap_or(path)
		.display()
		.to_string();

	if rendered.contains('\\') {
		rendered.replace('\\', "/")
	} else {
		rendered
	}
}

/// Returns true if the path uses a markdown-style extension supported by mdt.
pub fn is_markdown_path(path: &Path) -> bool {
	path.extension()
		.and_then(|ext| ext.to_str())
		.is_some_and(|ext| matches!(ext, "md" | "mdx" | "markdown"))
}

/// Metrics for the most recent cache-assisted project scan.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectCacheLastScan {
	/// Unix timestamp in milliseconds when the scan completed.
	pub timestamp_unix_ms: u64,
	/// Whether the scan reused the entire cached project without reparsing.
	pub full_project_hit: bool,
	/// Number of files reused from cache.
	pub reused_files: u64,
	/// Number of files reparsed from disk.
	pub reparsed_files: u64,
	/// Total files considered by this scan.
	pub total_files: u64,
}

/// Cumulative cache telemetry persisted in the project index cache artifact.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectCacheTelemetry {
	/// Number of scans recorded in this cache artifact lineage.
	pub scan_count: u64,
	/// Number of scans that were full cache hits.
	pub full_project_hit_count: u64,
	/// Total number of file entries reused from cache across scans.
	pub reused_file_count_total: u64,
	/// Total number of file entries reparsed from disk across scans.
	pub reparsed_file_count_total: u64,
	/// Metrics for the most recent scan, if available.
	pub last_scan: Option<ProjectCacheLastScan>,
}

/// Readability and validity of the cache artifact itself.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectCacheArtifactState {
	/// Whether a cache artifact file exists at the expected path.
	pub exists: bool,
	/// Whether the artifact could be read from disk.
	pub readable: bool,
	/// Whether the artifact parsed and matched the supported schema.
	pub valid: bool,
}

/// Compatibility details for the current scan mode vs cached metadata.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectCacheCompatibilityState {
	/// Whether the artifact schema matches the current implementation.
	pub schema_supported: bool,
	/// Whether the artifact key matches current scan options.
	pub project_key_matches: bool,
	/// Whether content-hash cache verification is enabled for this scan mode.
	pub hash_verification_enabled: bool,
}

/// Read-only inspection of the on-disk project index cache artifact.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectCacheInspection {
	/// Absolute path to the cache artifact.
	pub path: PathBuf,
	/// Readability and validity details for the artifact.
	pub artifact: ProjectCacheArtifactState,
	/// Schema version read from the artifact, if present.
	pub schema_version: Option<u32>,
	/// Compatibility details for current scan options.
	pub compatibility: ProjectCacheCompatibilityState,
	/// Persisted telemetry metrics if the artifact parsed successfully.
	pub telemetry: Option<ProjectCacheTelemetry>,
}

impl ProjectCacheInspection {
	/// True when a cache artifact exists.
	#[must_use]
	#[inline]
	pub fn exists(&self) -> bool {
		self.artifact.exists
	}

	/// True when the cache artifact can be read from disk.
	#[must_use]
	#[inline]
	pub fn readable(&self) -> bool {
		self.artifact.readable
	}

	/// True when the cache artifact parsed and matched supported schema.
	#[must_use]
	#[inline]
	pub fn valid(&self) -> bool {
		self.artifact.valid
	}

	/// True when cache schema version is supported.
	#[must_use]
	#[inline]
	pub fn schema_supported(&self) -> bool {
		self.compatibility.schema_supported
	}

	/// True when cache key matches current scan options.
	#[must_use]
	#[inline]
	pub fn project_key_matches(&self) -> bool {
		self.compatibility.project_key_matches
	}

	/// True when content-hash verification mode is enabled.
	#[must_use]
	#[inline]
	pub fn hash_verification_enabled(&self) -> bool {
		self.compatibility.hash_verification_enabled
	}
}

impl From<index_cache::LastScanTelemetry> for ProjectCacheLastScan {
	fn from(value: index_cache::LastScanTelemetry) -> Self {
		Self {
			timestamp_unix_ms: value.timestamp_unix_ms,
			full_project_hit: value.full_project_hit,
			reused_files: value.reused_files,
			reparsed_files: value.reparsed_files,
			total_files: value.total_files,
		}
	}
}

impl From<index_cache::CacheTelemetry> for ProjectCacheTelemetry {
	fn from(value: index_cache::CacheTelemetry) -> Self {
		Self {
			scan_count: value.scan_count,
			full_project_hit_count: value.full_project_hit_count,
			reused_file_count_total: value.reused_file_count_total,
			reparsed_file_count_total: value.reparsed_file_count_total,
			last_scan: value.last_scan.map(Into::into),
		}
	}
}

/// A provider block with its source file and content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderEntry {
	pub block: Block,
	pub file: PathBuf,
	/// The raw content between the provider's opening and closing tags.
	pub content: String,
}

/// A consumer block with its source file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConsumerEntry {
	pub block: Block,
	pub file: PathBuf,
	/// The current content between the consumer's opening and closing tags.
	pub content: String,
}

/// Scan a directory and discover all provider and consumer blocks.
///
/// # Errors
///
/// Returns [`MdtError`] if I/O operations fail or if config parsing fails.
#[instrument]
pub fn scan_project(root: &Path) -> MdtResult<Project> {
	scan_project_with_options(root, &ScanOptions::default())
}

/// Scan a project with config — loads discovered project config, reads data files, and scans.
///
/// # Errors
///
/// Returns [`MdtError`] if config loading, data file reading, or I/O operations fail.
#[instrument]
pub fn scan_project_with_config(root: &Path) -> MdtResult<ProjectContext> {
	let config = MdtConfig::load(root)?;
	debug!(config_found = config.is_some(), "loaded project config");
	let options = ScanOptions::from_config(config.as_ref());
	let project = scan_project_with_options(root, &options)?;
	debug!(
		providers = project.providers.len(),
		consumers = project.consumers.len(),
		diagnostics = project.diagnostics.len(),
		"project scan complete",
	);
	let padding = config.as_ref().and_then(|c| c.padding.clone());
	let format = config
		.as_ref()
		.map_or_else(crate::config::ResolvedFormatRules::default, |c| {
			c.format.resolved()
		});
	let formatters = config
		.as_ref()
		.map_or_else(Vec::new, |c| c.formatters.clone());
	let comparison = config
		.as_ref()
		.map_or_else(Default::default, |c| c.check.comparison.clone());

	let markdown_codeblocks = options.markdown_codeblocks.clone();

	let data = match config {
		Some(config) => config.load_data(root)?,
		None => HashMap::new(),
	};

	debug!(data_namespaces = data.len(), "loaded data sources");

	Ok(ProjectContext {
		root: root.to_path_buf(),
		project,
		data,
		padding,
		format,
		formatters,
		markdown_codeblocks,
		comparison,
	})
}

/// Build a `GlobSet` from a list of glob pattern strings.
fn build_glob_set(patterns: &[String]) -> GlobSet {
	let mut builder = GlobSetBuilder::new();

	for pattern in patterns {
		if let Ok(glob) = Glob::new(pattern) {
			builder.add(glob);
		}
	}

	builder.build().unwrap_or_else(|_| GlobSet::empty())
}

/// Normalize CRLF line endings to LF without allocating when already LF.
pub(crate) fn normalize_line_endings_cow(content: &str) -> Cow<'_, str> {
	if memchr::memchr(b'\r', content.as_bytes()).is_some() {
		Cow::Owned(content.replace("\r\n", "\n").replace('\r', "\n"))
	} else {
		Cow::Borrowed(content)
	}
}

/// Normalize CRLF line endings to LF.
pub fn normalize_line_endings(content: &str) -> String {
	normalize_line_endings_cow(content).into_owned()
}

/// Convert LF-normalized content back to the line-ending style of `raw`
/// without allocating when `raw` uses LF.
pub(crate) fn restore_line_endings_cow<'a>(normalized: &'a str, raw: &str) -> Cow<'a, str> {
	if memchr::memchr(b'\r', raw.as_bytes()).is_none() {
		return Cow::Borrowed(normalized);
	}
	if raw.contains("\r\n") {
		Cow::Owned(normalized.replace('\n', "\r\n"))
	} else {
		Cow::Owned(normalized.replace('\n', "\r"))
	}
}

/// Convert LF-normalized content back to the line-ending style of `raw`.
///
/// All block offsets are computed against LF-normalized text, so read paths
/// must normalize before splicing. This restores the original file's line
/// endings so writing an update does not churn the whole file's EOL style.
pub fn restore_line_endings(normalized: &str, raw: &str) -> String {
	restore_line_endings_cow(normalized, raw).into_owned()
}

/// The cache stores absolute file paths, so the key includes the root: a
/// project that moved, or is reached through another path, rescans instead
/// of reusing paths that point at the old location.
pub(crate) fn build_project_cache_key(root: &Path, options: &ScanOptions) -> String {
	let mut exclude_patterns = options.exclude_patterns.clone();
	exclude_patterns.sort();

	let mut template_paths: Vec<String> = options
		.template_paths
		.iter()
		.map(|path| path.to_string_lossy().replace('\\', "/"))
		.collect();
	template_paths.sort();

	let mut excluded_blocks = options.excluded_blocks.clone();
	excluded_blocks.sort();

	format!(
		"index-v3|root={}|max={}|disable_gitignore={}|markdown={:?\
		 }|exclude={}|templates={}|excluded_blocks={}|cache_verify_hash={}",
		root.display(),
		options.max_file_size,
		options.disable_gitignore,
		options.markdown_codeblocks,
		exclude_patterns.join("\u{1f}"),
		template_paths.join("\u{1f}"),
		excluded_blocks.join("\u{1f}"),
		options.cache_verify_hash,
	)
}

/// Return the absolute path to the current project's cache artifact.
pub fn project_cache_path(root: &Path) -> PathBuf {
	index_cache::cache_path(root)
}

/// Inspect the project's cache artifact without mutating it.
///
/// This is intended for diagnostics surfaces (`mdt info`, `mdt doctor`) that
/// need to report cache health and telemetry details.
pub fn inspect_project_cache(root: &Path, options: &ScanOptions) -> ProjectCacheInspection {
	let path = project_cache_path(root);
	let mut inspection = ProjectCacheInspection {
		path: path.clone(),
		artifact: ProjectCacheArtifactState {
			exists: path.is_file(),
			readable: false,
			valid: false,
		},
		schema_version: None,
		compatibility: ProjectCacheCompatibilityState {
			schema_supported: false,
			project_key_matches: false,
			hash_verification_enabled: options.cache_verify_hash,
		},
		telemetry: None,
	};

	if !inspection.artifact.exists {
		return inspection;
	}

	let Ok(bytes) = std::fs::read(&path) else {
		return inspection;
	};
	inspection.artifact.readable = true;

	let expected_project_key = build_project_cache_key(root, options);

	if let Ok(manifest) = serde_json::from_slice::<index_cache::CacheManifest>(&bytes) {
		inspection.schema_version = Some(manifest.schema_version);
		inspection.compatibility.schema_supported =
			manifest.schema_version == index_cache::CACHE_SCHEMA_VERSION;
		inspection.compatibility.project_key_matches = manifest.project_key == expected_project_key;
		inspection.artifact.valid = inspection.compatibility.schema_supported;
		inspection.telemetry = Some(manifest.telemetry.into());
		return inspection;
	}

	let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
		return inspection;
	};

	let schema_version = value
		.get("schema_version")
		.and_then(serde_json::Value::as_u64)
		.and_then(|version| u32::try_from(version).ok());
	inspection.schema_version = schema_version;
	inspection.compatibility.schema_supported =
		schema_version == Some(index_cache::CACHE_SCHEMA_VERSION);
	inspection.compatibility.project_key_matches = value
		.get("project_key")
		.and_then(serde_json::Value::as_str)
		.is_some_and(|key| key == expected_project_key);

	inspection
}

fn collect_file_fingerprints(
	root: &Path,
	files: Vec<(PathBuf, Metadata)>,
	max_file_size: u64,
	verify_hash: bool,
) -> MdtResult<Vec<(String, PathBuf, FileFingerprint)>> {
	let mut fingerprints = Vec::with_capacity(files.len());

	for (file, metadata) in files {
		if metadata.len() > max_file_size {
			return Err(MdtError::FileTooLarge {
				path: file.display().to_string(),
				size: metadata.len(),
				limit: max_file_size,
			});
		}

		let content_hash = if verify_hash {
			Some(hash_file_contents(&file)?)
		} else {
			None
		};

		let rel_key = index_cache::relative_file_key(root, &file);
		let fingerprint = index_cache::build_file_fingerprint(&metadata, content_hash);
		fingerprints.push((rel_key, file, fingerprint));
	}

	Ok(fingerprints)
}

fn hash_file_contents(path: &Path) -> MdtResult<u64> {
	let bytes = std::fs::read(path)?;
	let mut hasher = DefaultHasher::new();
	bytes.hash(&mut hasher);
	Ok(hasher.finish())
}

fn parse_diagnostic_to_project(file: &Path, diag: ParseDiagnostic) -> ProjectDiagnostic {
	match diag {
		ParseDiagnostic::UnclosedBlock { name, line, column } => {
			ProjectDiagnostic {
				file: file.to_path_buf(),
				kind: DiagnosticKind::UnclosedBlock { name },
				line,
				column,
			}
		}
		ParseDiagnostic::UnknownTransformer { name, line, column } => {
			ProjectDiagnostic {
				file: file.to_path_buf(),
				kind: DiagnosticKind::UnknownTransformer { name },
				line,
				column,
			}
		}
		ParseDiagnostic::InvalidTransformerArgs {
			name,
			expected,
			got,
			line,
			column,
		} => {
			ProjectDiagnostic {
				file: file.to_path_buf(),
				kind: DiagnosticKind::InvalidTransformerArgs {
					name,
					expected,
					got,
				},
				line,
				column,
			}
		}
		ParseDiagnostic::UnmatchedClosingTag { name, line, column } => {
			ProjectDiagnostic {
				file: file.to_path_buf(),
				kind: DiagnosticKind::UnmatchedClosingTag { name },
				line,
				column,
			}
		}
		ParseDiagnostic::InvalidTag { tag, line, column } => {
			ProjectDiagnostic {
				file: file.to_path_buf(),
				kind: DiagnosticKind::InvalidTag { tag },
				line,
				column,
			}
		}
		ParseDiagnostic::NestedBlock {
			outer,
			inner,
			line,
			column,
		} => {
			ProjectDiagnostic {
				file: file.to_path_buf(),
				kind: DiagnosticKind::NestedBlock { outer, inner },
				line,
				column,
			}
		}
	}
}

const READ_BUF_LEN: usize = 16 * 1024;

fn read_file_bytes<'a>(
	file: &Path,
	known_size: u64,
	stack_buf: &'a mut [u8; READ_BUF_LEN],
	scratch: &'a mut Vec<u8>,
) -> std::io::Result<&'a [u8]> {
	let mut handle = File::open(file)?;
	let mut filled = 0usize;

	loop {
		match handle.read(&mut stack_buf[filled..]) {
			Ok(0) => return Ok(&stack_buf[..filled]),
			Ok(n) => {
				filled += n;
				if filled == stack_buf.len() {
					break;
				}
			}
			Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
			Err(err) => return Err(err),
		}
	}

	scratch.clear();
	let reserve = usize::try_from(known_size)
		.unwrap_or(0)
		.min(16 * 1024 * 1024)
		.max(filled.saturating_mul(2));
	scratch.reserve(reserve);
	scratch.extend_from_slice(&stack_buf[..filled]);

	loop {
		match handle.read(stack_buf) {
			Ok(0) => return Ok(scratch.as_slice()),
			Ok(n) => scratch.extend_from_slice(&stack_buf[..n]),
			Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
			Err(err) => return Err(err),
		}
	}
}

fn parse_file_for_scan(
	file: &Path,
	known_size: u64,
	options: &ScanOptions,
	stack_buf: &mut [u8; READ_BUF_LEN],
	scratch: &mut Vec<u8>,
) -> MdtResult<index_cache::CachedFileData> {
	let read_error = |reason: String| {
		MdtError::ReadFile {
			path: file.display().to_string(),
			reason,
		}
	};
	let bytes = read_file_bytes(file, known_size, stack_buf, scratch)
		.map_err(|error| read_error(error.to_string()))?;
	// Every tag is an HTML comment, so a file without one has nothing to
	// parse. Checking the bytes first skips large tag-free docs cheaply and
	// never fails on tag-free files in other encodings (legacy C sources).
	if crate::lexer::memstr(bytes, b"<!--").is_none() {
		return Ok(index_cache::CachedFileData {
			providers: Vec::new(),
			consumers: Vec::new(),
			diagnostics: Vec::new(),
		});
	}

	let raw_content =
		std::str::from_utf8(bytes).map_err(|error| read_error(error.to_string()))?;
	let content = normalize_line_endings_cow(raw_content);
	let (blocks, parse_diagnostics) = if is_markdown_file(file) {
		parse_with_diagnostics(&content)?
	} else {
		parse_source_with_diagnostics(&content, &options.markdown_codeblocks)?
	};

	let is_excluded = |name: &str| {
		options
			.excluded_blocks
			.iter()
			.any(|excluded| excluded == name)
	};
	let mut diagnostics: Vec<ProjectDiagnostic> = parse_diagnostics
		.into_iter()
		.map(|diag| parse_diagnostic_to_project(file, diag))
		.filter(|diagnostic| {
			// `[exclude] blocks` removes a block from every check, including
			// the structural ones.
			match &diagnostic.kind {
				DiagnosticKind::UnclosedBlock { name }
				| DiagnosticKind::UnmatchedClosingTag { name }
				| DiagnosticKind::ProviderOutsideTemplate { name } => !is_excluded(name),
				DiagnosticKind::NestedBlock { outer, inner } => {
					!is_excluded(outer) && !is_excluded(inner)
				}
				_ => true,
			}
		})
		.collect();
	let mut providers = Vec::new();
	let mut consumers = Vec::with_capacity(blocks.len());

	let is_template = is_template_file(file);

	for block in blocks.iter().filter(|block| !is_excluded(&block.name)) {
		if let Err(MdtError::InvalidTransformerArgs {
			name,
			expected,
			got,
		}) = validate_transformers(&block.transformers)
		{
			diagnostics.push(ProjectDiagnostic {
				file: file.to_path_buf(),
				kind: DiagnosticKind::InvalidTransformerArgs {
					name,
					expected,
					got,
				},
				line: block.opening.start.line,
				column: block.opening.start.column,
			});
		}
	}

	for block in blocks {
		if is_excluded(&block.name) {
			continue;
		}

		let block_content = extract_content_between_tags(&content, &block);

		match block.r#type {
			BlockType::Provider => {
				if !is_template {
					diagnostics.push(ProjectDiagnostic {
						file: file.to_path_buf(),
						kind: DiagnosticKind::ProviderOutsideTemplate {
							name: block.name.clone(),
						},
						line: block.opening.start.line,
						column: block.opening.start.column,
					});
					continue;
				}

				providers.push(ProviderEntry {
					block,
					file: file.to_path_buf(),
					content: block_content,
				});
			}
			BlockType::Consumer | BlockType::Inline => {
				consumers.push(ConsumerEntry {
					block,
					file: file.to_path_buf(),
					content: block_content,
				});
			}
		}
	}

	Ok(index_cache::CachedFileData {
		providers,
		consumers,
		diagnostics,
	})
}

/// Parse `files` across the available cores, returning results in input
/// order. Small batches stay on the calling thread — worker startup costs
/// more than it saves — while larger batches dynamically claim small slices
/// via an atomic cursor, with the calling thread participating directly as
/// worker 0 and each worker reusing a single read buffer across files.
fn parse_files_parallel(
	files: &[(&Path, u64)],
	options: &ScanOptions,
) -> Vec<MdtResult<index_cache::CachedFileData>> {
	let worker_count = if files.len() < 4 {
		1
	} else {
		std::thread::available_parallelism()
			.map_or(1, std::num::NonZeroUsize::get)
			.min(files.len())
	};

	if worker_count <= 1 {
		let mut stack_buf = [0u8; READ_BUF_LEN];
		let mut scratch = Vec::new();
		return files
			.iter()
			.map(|&(file, size)| {
				parse_file_for_scan(file, size, options, &mut stack_buf, &mut scratch)
			})
			.collect();
	}

	const BATCH_SIZE: usize = 8;
	let cursor = AtomicUsize::new(0);
	let run_worker = || {
		let mut stack_buf = [0u8; READ_BUF_LEN];
		let mut scratch = Vec::new();
		let mut local = Vec::new();
		loop {
			let start = cursor.fetch_add(BATCH_SIZE, Ordering::Relaxed);
			if start >= files.len() {
				break;
			}
			let end = (start + BATCH_SIZE).min(files.len());
			for (offset, &(file, size)) in files[start..end].iter().enumerate() {
				local.push((
					start + offset,
					parse_file_for_scan(file, size, options, &mut stack_buf, &mut scratch),
				));
			}
		}
		local
	};

	let mut ordered: Vec<Option<MdtResult<index_cache::CachedFileData>>> =
		(0..files.len()).map(|_| None).collect();

	std::thread::scope(|scope| {
		let handles: Vec<_> = (1..worker_count)
			.map(|_| scope.spawn(run_worker))
			.collect();

		let main_local = run_worker();
		for (idx, result) in main_local {
			ordered[idx] = Some(result);
		}

		for handle in handles {
			// A worker only panics when parsing itself panics; resume that
			// panic on the scanning thread instead of swallowing it.
			let worker_local = handle
				.join()
				.unwrap_or_else(|payload| std::panic::resume_unwind(payload));
			for (idx, result) in worker_local {
				ordered[idx] = Some(result);
			}
		}
	});

	ordered
		.into_iter()
		.map(|slot| slot.unwrap_or_else(|| panic!("missing parallel parse result")))
		.collect()
}

fn build_project_from_entries_owned(
	root: &Path,
	entries: Vec<CachedFileEntry>,
) -> MdtResult<Project> {
	let mut providers: HashMap<String, ProviderEntry> = HashMap::new();
	let mut consumers = Vec::with_capacity(entries.len());
	let mut diagnostics = Vec::new();

	for entry in entries {
		diagnostics.extend(entry.data.diagnostics);

		for provider in entry.data.providers {
			if let Some(existing) = providers.get(&provider.block.name) {
				let location = |entry: &ProviderEntry| {
					format!(
						"{}:{}",
						relative_display_path(&entry.file, root),
						entry.block.opening.start.line
					)
				};
				return Err(MdtError::DuplicateProvider {
					name: provider.block.name.clone(),
					first_file: location(existing),
					second_file: location(&provider),
				});
			}

			providers.insert(provider.block.name.clone(), provider);
		}

		// Only the project's own files are consumers: a shared `*.t.md` read
		// through `[templates] paths` may contain consumers of its own, and
		// updating them would write outside the project.
		consumers.extend(
			entry
				.data
				.consumers
				.into_iter()
				.filter(|consumer| consumer.file.starts_with(root)),
		);
	}

	add_unused_provider_diagnostics(root, &providers, &consumers, &mut diagnostics);

	Ok(Project {
		providers,
		consumers,
		diagnostics,
	})
}

fn build_project_from_entries_ref(root: &Path, entries: &[CachedFileEntry]) -> MdtResult<Project> {
	let mut providers: HashMap<String, ProviderEntry> = HashMap::new();
	let mut consumers = Vec::with_capacity(entries.len());
	let mut diagnostics = Vec::new();

	for entry in entries {
		diagnostics.extend(entry.data.diagnostics.iter().cloned());

		for provider in &entry.data.providers {
			if let Some(existing) = providers.get(&provider.block.name) {
				let location = |entry: &ProviderEntry| {
					format!(
						"{}:{}",
						relative_display_path(&entry.file, root),
						entry.block.opening.start.line
					)
				};
				return Err(MdtError::DuplicateProvider {
					name: provider.block.name.clone(),
					first_file: location(existing),
					second_file: location(provider),
				});
			}

			providers.insert(provider.block.name.clone(), provider.clone());
		}

		consumers.extend(
			entry
				.data
				.consumers
				.iter()
				.filter(|consumer| consumer.file.starts_with(root))
				.cloned(),
		);
	}

	add_unused_provider_diagnostics(root, &providers, &consumers, &mut diagnostics);

	Ok(Project {
		providers,
		consumers,
		diagnostics,
	})
}

fn add_unused_provider_diagnostics(
	root: &Path,
	providers: &HashMap<String, ProviderEntry>,
	consumers: &[ConsumerEntry],
	diagnostics: &mut Vec<ProjectDiagnostic>,
) {
	if providers.is_empty() {
		return;
	}

	let referenced_names: HashSet<&str> = consumers
		.iter()
		.filter(|consumer| consumer.block.r#type == BlockType::Consumer)
		.map(|consumer| consumer.block.name.as_str())
		.collect();

	for (name, entry) in providers {
		// Providers shared from outside the project (a `[templates] paths`
		// entry such as `../../.templates`) are a library: each project uses
		// only some of them.
		let shared = !entry.file.starts_with(root);

		if !shared && !referenced_names.contains(name.as_str()) {
			diagnostics.push(ProjectDiagnostic {
				file: entry.file.clone(),
				kind: DiagnosticKind::UnusedProvider { name: name.clone() },
				line: entry.block.opening.start.line,
				column: entry.block.opening.start.column,
			});
		}
	}
}

/// Scan a directory with the given [`ScanOptions`].
///
/// # Errors
///
/// Returns [`MdtError`] if I/O operations fail, file reading fails, or duplicate providers are found.
#[instrument(skip(options), fields(
	exclude_count = options.exclude_patterns.len(),
	template_paths = options.template_paths.len(),
	max_file_size = options.max_file_size,
	disable_gitignore = options.disable_gitignore,
))]
pub fn scan_project_with_options(root: &Path, options: &ScanOptions) -> MdtResult<Project> {
	let files = collect_project_files(root, options)?;

	debug!(files = files.len(), "collected files for scanning");

	let project_key = build_project_cache_key(root, options);
	let collected = collect_file_fingerprints(
		root,
		files,
		options.max_file_size,
		options.cache_verify_hash,
	)?;
	let total_files = collected.len();
	let cache = index_cache::load(root, &project_key);

	if let Some(mut cached) = cache {
		let full_hit = cached.entries.len() == total_files
			&& cached
				.entries
				.iter()
				.zip(&collected)
				.all(|(entry, (rel_key, _, fp))| {
					entry.fingerprint == *fp && entry.rel_key == *rel_key
				});

		if full_hit {
			cached
				.manifest
				.telemetry
				.record_scan(true, total_files, 0, total_files);
			index_cache::save_manifest_only(root, &cached.manifest);

			return build_project_from_entries_owned(root, cached.entries);
		}

		// Partial / incremental reuse: index previous entries by rel_key and
		// move unchanged entries directly into the next entry list.
		let previous_telemetry = Some(cached.manifest.telemetry);
		let previous_generation = cached.manifest.generation;
		let mut prev_slots: Vec<Option<CachedFileEntry>> =
			cached.entries.into_iter().map(Some).collect();
		let prev_index: HashMap<&str, usize> = prev_slots
			.iter()
			.enumerate()
			.filter_map(|(idx, slot)| slot.as_ref().map(|entry| (entry.rel_key.as_str(), idx)))
			.collect();

		let mut reuse_slot: Vec<Option<usize>> = Vec::with_capacity(total_files);
		let mut miss_indices: Vec<usize> = Vec::new();
		let mut reused_file_count = 0usize;

		for (idx, (rel_key, _, fp)) in collected.iter().enumerate() {
			if let Some(&prev_idx) = prev_index.get(rel_key.as_str()) {
				if prev_slots[prev_idx]
					.as_ref()
					.is_some_and(|entry| entry.fingerprint == *fp)
				{
					reuse_slot.push(Some(prev_idx));
					reused_file_count += 1;
					continue;
				}
			}
			reuse_slot.push(None);
			miss_indices.push(idx);
		}

		drop(prev_index);

		let miss_paths: Vec<(&Path, u64)> = miss_indices
			.iter()
			.map(|&idx| (collected[idx].1.as_path(), collected[idx].2.size))
			.collect();
		let parse_results = parse_files_parallel(&miss_paths, options);
		let mut parsed_misses = Vec::with_capacity(miss_indices.len());
		for result in parse_results {
			parsed_misses.push(result?);
		}

		let mut miss_iter = parsed_misses.into_iter();
		let mut next_entries = Vec::with_capacity(total_files);
		for (idx, (rel_key, _, fp)) in collected.into_iter().enumerate() {
			if let Some(prev_idx) = reuse_slot[idx] {
				if let Some(entry) = prev_slots[prev_idx].take() {
					next_entries.push(entry);
					continue;
				}
			}
			let data = miss_iter
				.next()
				.unwrap_or_else(|| panic!("missing parsed result for cache miss"));
			next_entries.push(CachedFileEntry {
				rel_key,
				fingerprint: fp,
				data,
			});
		}

		let reparsed_file_count = miss_indices.len();
		let project = build_project_from_entries_ref(root, &next_entries)?;
		let mut next_cache = ProjectIndexCache::new(
			project_key,
			next_entries,
			previous_telemetry,
			previous_generation,
		);
		next_cache.manifest.telemetry.record_scan(
			false,
			reused_file_count,
			reparsed_file_count,
			total_files,
		);
		index_cache::save(root, &next_cache);

		return Ok(project);
	}

	// Cold scan: no compatible cache exists.
	let all_paths: Vec<(&Path, u64)> = collected
		.iter()
		.map(|(_, p, fp)| (p.as_path(), fp.size))
		.collect();
	let parse_results = parse_files_parallel(&all_paths, options);
	let mut next_entries = Vec::with_capacity(total_files);
	for ((rel_key, _, fp), result) in collected.into_iter().zip(parse_results) {
		next_entries.push(CachedFileEntry {
			rel_key,
			fingerprint: fp,
			data: result?,
		});
	}

	let project = build_project_from_entries_ref(root, &next_entries)?;
	let mut next_cache = ProjectIndexCache::new(project_key, next_entries, None, 0);
	next_cache
		.manifest
		.telemetry
		.record_scan(false, 0, total_files, total_files);
	index_cache::save(root, &next_cache);

	Ok(project)
}

/// Extract the text content between a block's opening tag end and closing tag
/// start. The opening position's end marks where the opening comment ends,
/// and the closing position's start marks where the closing comment begins.
pub fn extract_content_between_tags(source: &str, block: &Block) -> String {
	let start_offset = block.opening.end.offset;
	let end_offset = block.closing.start.offset;

	if start_offset >= end_offset || end_offset > source.len() {
		return String::new();
	}

	source[start_offset..end_offset].to_string()
}

/// Build a `Gitignore` matcher from exclude patterns specified in
/// `mdt.toml` `[exclude]`. These follow `.gitignore` syntax and are applied
/// on top of any `.gitignore` rules.
fn build_exclude_matcher(root: &Path, patterns: &[String]) -> MdtResult<Gitignore> {
	let mut builder = GitignoreBuilder::new(root);

	for pattern in patterns {
		builder.add_line(pattern).map_err(|e| {
			MdtError::ConfigParse(format!("invalid exclude pattern `{pattern}`: {e}"))
		})?;
	}

	Ok(builder.build())
}

/// Collect every file the scan should parse: markdown and supported source
/// files, `*.t.md` files from `[templates] paths`, and files matching
/// `[include] patterns`. Each file appears once, even when reachable through
/// several symlinks, and is paired with its [`Metadata`] so fingerprinting
/// avoids a second `stat` syscall per file.
fn collect_project_files(
	root: &Path,
	options: &ScanOptions,
) -> MdtResult<Vec<(PathBuf, Metadata)>> {
	let exclude = build_exclude_matcher(root, &options.exclude_patterns)?;
	let use_gitignore = !options.disable_gitignore;
	let base_ignores = IgnoreRoot::for_root(root, use_gitignore);
	let mut files = Vec::new();
	let mut saw_symlink = false;
	let mut root_visited_dirs = HashSet::new();

	let has_include = !options.include_set.is_empty();
	let accept_root = |path: &Path| {
		is_scannable_file(path)
			|| (has_include
				&& path
					.strip_prefix(root)
					.is_ok_and(|relative| options.include_set.is_match(relative)))
	};

	if let Ok(root_meta) = std::fs::metadata(root) {
		if root_meta.is_dir() {
			let walk_config = WalkConfig {
				exclude: &exclude,
				use_gitignore,
				nested_gitignore: base_ignores.nested,
				accept: &accept_root,
			};
			let outcome = walk_tree(
				root.to_path_buf(),
				root_meta,
				base_ignores.chain.clone(),
				&walk_config,
				&mut files,
			)?;
			saw_symlink |= outcome.saw_symlink;
			root_visited_dirs = outcome.visited_dirs;
		}
	}

	for template_dir in &options.template_paths {
		// Normalized so shared directories outside the project are
		// recognizably outside `root`.
		let dir = normalize_lexically(&root.join(template_dir));
		let Ok(dir_meta) = std::fs::metadata(&dir) else {
			return Err(MdtError::TemplatesPath {
				path: template_dir.display().to_string(),
			});
		};

		if !dir_meta.is_dir() {
			return Err(MdtError::TemplatesPath {
				path: template_dir.display().to_string(),
			});
		}

		// When a `[templates] paths` entry sits directly under `root` (e.g.
		// `.templates`) and was already scanned during the root walk with the
		// exact same root ignore rules, all `*.t.md` files inside it are
		// already in `files` because `is_scannable_file` accepts `.md`.
		if dir.parent() == Some(root)
			&& root_visited_dirs.contains(&visited_dir_key(&dir, &dir_meta))
		{
			continue;
		}

		let walk_config = WalkConfig {
			exclude: &exclude,
			use_gitignore,
			nested_gitignore: base_ignores.nested,
			accept: &is_template_file,
		};
		let outcome = walk_tree(
			dir,
			dir_meta,
			base_ignores.chain.clone(),
			&walk_config,
			&mut files,
		)?;
		saw_symlink |= outcome.saw_symlink;
	}

	// Overlapping walks (`[templates] paths` inside the project) may find the
	// same paths again. Only symlinks can make two different paths name one
	// file, so deduplicate by inode (Unix) / canonical path (non-Unix) only
	// when a walk encountered a symlink.
	files.sort_by(|a, b| a.0.cmp(&b.0));
	files.dedup_by(|a, b| a.0 == b.0);

	if saw_symlink {
		#[cfg(unix)]
		{
			use std::os::unix::fs::MetadataExt;

			let mut seen_inodes: HashSet<(u64, u64)> = HashSet::with_capacity(files.len());
			files.retain(|(_, meta)| seen_inodes.insert((meta.dev(), meta.ino())));
		}
		#[cfg(not(unix))]
		{
			let mut canonical_files = HashSet::with_capacity(files.len());
			files.retain(|(file, _)| {
				canonical_files.insert(file.canonicalize().unwrap_or_else(|_| file.clone()))
			});
		}
	}

	Ok(files)
}

/// Persistent linked list of active `.gitignore` matchers from innermost to
/// outermost so parallel directory walks share parent rules via `Arc::clone`
/// in O(1) without cloning any matcher tables.
struct IgnoreChain {
	matcher: Gitignore,
	parent: Option<Arc<IgnoreChain>>,
}

impl IgnoreChain {
	fn push_file(
		parent: Option<Arc<Self>>,
		dir: &Path,
		file: &Path,
	) -> Option<Arc<Self>> {
		if !file.is_file() {
			return parent;
		}

		let mut builder = GitignoreBuilder::new(dir);
		// A malformed line only disables that line, as in git.
		builder.add(file);
		Some(Arc::new(Self {
			matcher: builder.build(),
			parent,
		}))
	}

	/// Deeper rules win, and a `!` whitelist re-includes a path that an
	/// outer file ignores — the same precedence git uses.
	fn is_ignored(chain: Option<&Arc<Self>>, path: &Path, is_dir: bool) -> bool {
		let mut current = chain.map(Arc::as_ref);
		while let Some(node) = current {
			match node.matcher.matched(path, is_dir) {
				IgnoreMatch::Ignore => return true,
				IgnoreMatch::Whitelist => return false,
				IgnoreMatch::None => {}
			}
			current = node.parent.as_deref();
		}
		false
	}
}

/// Root-level gitignore state shared across walks of the project and its
/// `[templates] paths`.
struct IgnoreRoot {
	nested: bool,
	chain: Option<Arc<IgnoreChain>>,
}

impl IgnoreRoot {
	fn for_root(root: &Path, enabled: bool) -> Self {
		if !enabled {
			return Self {
				nested: false,
				chain: None,
			};
		}

		let repository_root = root.ancestors().find(|dir| dir.join(".git").exists());
		let Some(repository_root) = repository_root else {
			let chain = IgnoreChain::push_file(None, root, &root.join(".gitignore"));
			return Self {
				nested: false,
				chain,
			};
		};

		let mut chain = IgnoreChain::push_file(
			None,
			repository_root,
			&repository_root.join(".git/info/exclude"),
		);
		let ancestors: Vec<&Path> = root
			.ancestors()
			.take_while(|dir| dir.starts_with(repository_root))
			.collect();

		for dir in ancestors.into_iter().rev() {
			chain = IgnoreChain::push_file(chain, dir, &dir.join(".gitignore"));
		}

		Self {
			nested: true,
			chain,
		}
	}
}

#[cfg(unix)]
type VisitedDirKey = (u64, u64);

#[cfg(not(unix))]
type VisitedDirKey = PathBuf;

struct WalkConfig<'a> {
	exclude: &'a Gitignore,
	use_gitignore: bool,
	nested_gitignore: bool,
	accept: &'a (dyn Fn(&Path) -> bool + Sync),
}

struct DirTask {
	dir: PathBuf,
	meta: Metadata,
	is_subdir: bool,
	ignores: Option<Arc<IgnoreChain>>,
}

struct WalkOutcome {
	saw_symlink: bool,
	visited_dirs: HashSet<VisitedDirKey>,
}

struct SharedWalkState {
	visited_dirs: Mutex<HashSet<VisitedDirKey>>,
	saw_symlink: AtomicBool,
	error: Mutex<Option<MdtError>>,
	aborted: AtomicBool,
}

struct WorkQueue {
	tasks: Vec<DirTask>,
	active: usize,
}

/// Walk a directory tree using mdt's scanning rules (hidden dirs except
/// `.templates`, `node_modules`, and `target` skipped; gitignore and `[exclude]`
/// applied; sub-projects with their own mdt config skipped; cycle-safe via
/// `(dev, ino)`).
///
/// Small trees stay completely single-threaded. Once traversal discovers at
/// least two subdirectories on a multi-core machine, remaining directories are
/// walked in parallel across cores with the calling thread participating as
/// worker 0.
fn walk_tree(
	root_dir: PathBuf,
	root_meta: Metadata,
	root_ignores: Option<Arc<IgnoreChain>>,
	config: &WalkConfig<'_>,
	files: &mut Vec<(PathBuf, Metadata)>,
) -> MdtResult<WalkOutcome> {
	let shared = SharedWalkState {
		visited_dirs: Mutex::new(HashSet::new()),
		saw_symlink: AtomicBool::new(false),
		error: Mutex::new(None),
		aborted: AtomicBool::new(false),
	};

	let mut pending = Vec::new();
	walk_single_dir(
		DirTask {
			dir: root_dir,
			meta: root_meta,
			is_subdir: false,
			ignores: root_ignores,
		},
		config,
		&shared,
		files,
		&mut pending,
	)?;

	let worker_count = std::thread::available_parallelism()
		.map_or(1, std::num::NonZeroUsize::get)
		.min(8);

	// Descend one single-child chain inline before deciding whether to spawn
	// threads so single-root trees (e.g. `src/` containing 20 modules) still
	// parallelize while tiny trees pay zero thread-spawn overhead.
	while pending.len() == 1 {
		if let Some(task) = pending.pop() {
			walk_single_dir(task, config, &shared, files, &mut pending)?;
		}
	}

	if pending.is_empty() || worker_count <= 1 {
		while let Some(task) = pending.pop() {
			walk_single_dir(task, config, &shared, files, &mut pending)?;
		}
	} else {
		let queue = Mutex::new(WorkQueue {
			tasks: pending,
			active: 0,
		});
		let cvar = Condvar::new();

		let run_worker = || -> Vec<(PathBuf, Metadata)> {
			let mut local_files = Vec::new();
			let mut local_subdirs = Vec::new();
			loop {
				let task = {
					let mut q = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
					loop {
						if shared.aborted.load(Ordering::Relaxed) {
							cvar.notify_all();
							return local_files;
						}
						if let Some(next) = q.tasks.pop() {
							q.active += 1;
							break Some(next);
						}
						if q.active == 0 {
							cvar.notify_all();
							break None;
						}
						q = cvar
							.wait(q)
							.unwrap_or_else(std::sync::PoisonError::into_inner);
					}
				};

				let Some(task) = task else {
					break;
				};

				let res = walk_single_dir(
					task,
					config,
					&shared,
					&mut local_files,
					&mut local_subdirs,
				);

				let mut q = queue.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
				q.active -= 1;
				if let Err(err) = res {
					let mut err_slot = shared
						.error
						.lock()
						.unwrap_or_else(std::sync::PoisonError::into_inner);
					if err_slot.is_none() {
						*err_slot = Some(err);
					}
					shared.aborted.store(true, Ordering::Relaxed);
					cvar.notify_all();
					break;
				}
				if !local_subdirs.is_empty() {
					q.tasks.append(&mut local_subdirs);
					cvar.notify_all();
				} else if q.tasks.is_empty() && q.active == 0 {
					cvar.notify_all();
				}
			}
			local_files
		};

		std::thread::scope(|scope| {
			let handles: Vec<_> = (1..worker_count)
				.map(|_| scope.spawn(run_worker))
				.collect();

			let main_files = run_worker();
			files.extend(main_files);

			for handle in handles {
				let worker_files = handle
					.join()
					.unwrap_or_else(|payload| std::panic::resume_unwind(payload));
				files.extend(worker_files);
			}
		});

		if let Some(err) = shared
			.error
			.into_inner()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
		{
			return Err(err);
		}
	}

	Ok(WalkOutcome {
		saw_symlink: shared.saw_symlink.load(Ordering::Relaxed),
		visited_dirs: shared
			.visited_dirs
			.into_inner()
			.unwrap_or_else(std::sync::PoisonError::into_inner),
	})
}

fn walk_single_dir(
	task: DirTask,
	config: &WalkConfig<'_>,
	shared: &SharedWalkState,
	out_files: &mut Vec<(PathBuf, Metadata)>,
	out_subdirs: &mut Vec<DirTask>,
) -> MdtResult<()> {
	let dir_key = visited_dir_key(&task.dir, &task.meta);
	{
		let visited = shared
			.visited_dirs
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		if visited.contains(&dir_key) {
			return Ok(());
		}
	}

	// Read directory entries once, inspecting names in memory to detect
	// sub-project configs (`mdt.toml`, `.mdt.toml`, `.config/mdt.toml`)
	// and nested `.gitignore` files without issuing 4 extra `statx` calls
	// per directory.
	let mut entries = Vec::new();
	let mut has_gitignore = false;
	let check_gitignore = task.is_subdir && config.use_gitignore && config.nested_gitignore;

	for entry in std::fs::read_dir(&task.dir)? {
		let entry = entry?;
		let file_name = entry.file_name();
		let name_str = file_name.to_str();

		if task.is_subdir {
			match name_str {
				Some("mdt.toml" | ".mdt.toml") => {
					let is_file = match entry.file_type() {
						Ok(ft) if ft.is_file() => true,
						Ok(ft) if ft.is_symlink() => {
							std::fs::metadata(entry.path()).is_ok_and(|m| m.is_file())
						}
						Ok(_) => false,
						Err(_) => entry.path().is_file(),
					};
					if is_file {
						return Ok(());
					}
				}
				Some(".config") if entry.path().join("mdt.toml").is_file() => {
					return Ok(());
				}
				_ => {}
			}
		}

		if check_gitignore && name_str == Some(".gitignore") {
			has_gitignore = true;
		}

		if name_str.is_some_and(is_ignored_directory_name) {
			continue;
		}

		entries.push(entry);
	}

	// Record this directory as visited only after confirming it is not a
	// separate sub-project, and before enqueueing any children so symlink
	// cycles still terminate immediately.
	{
		let mut visited = shared
			.visited_dirs
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		if !visited.insert(dir_key) {
			return Ok(());
		}
	}

	let ignores = if has_gitignore {
		IgnoreChain::push_file(task.ignores, &task.dir, &task.dir.join(".gitignore"))
	} else {
		task.ignores
	};

	for entry in entries {
		let path = entry.path();
		let file_type = entry.file_type();

		match file_type {
			Ok(ft) if ft.is_file() => {
				// Reject non-scannable regular files before touching
				// ignore rules or issuing a `statx` syscall.
				if !(config.accept)(&path) {
					continue;
				}
				if IgnoreChain::is_ignored(ignores.as_ref(), &path, false)
					|| config.exclude.matched(&path, false).is_ignore()
				{
					continue;
				}
				if let Ok(metadata) = entry.metadata() {
					out_files.push((path, metadata));
				}
			}
			Ok(ft) if ft.is_dir() => {
				if IgnoreChain::is_ignored(ignores.as_ref(), &path, true)
					|| config.exclude.matched(&path, true).is_ignore()
				{
					continue;
				}
				if let Ok(metadata) = entry.metadata() {
					out_subdirs.push(DirTask {
						dir: path,
						meta: metadata,
						is_subdir: true,
						ignores: ignores.clone(),
					});
				}
			}
			other => {
				if other.is_ok_and(|ft| ft.is_symlink()) {
					shared.saw_symlink.store(true, Ordering::Relaxed);
				}
				let Ok(metadata) = std::fs::metadata(&path) else {
					continue;
				};
				let is_dir = metadata.is_dir();

				if IgnoreChain::is_ignored(ignores.as_ref(), &path, is_dir)
					|| config.exclude.matched(&path, is_dir).is_ignore()
				{
					continue;
				}

				if is_dir {
					out_subdirs.push(DirTask {
						dir: path,
						meta: metadata,
						is_subdir: true,
						ignores: ignores.clone(),
					});
				} else if metadata.is_file() && (config.accept)(&path) {
					out_files.push((path, metadata));
				}
			}
		}
	}

	Ok(())
}

fn is_ignored_directory_name(name: &str) -> bool {
	(name.starts_with('.') && name != ".templates") || name == "node_modules" || name == "target"
}

/// Compute the deduplication key for a directory.
///
/// On Unix, directories are tracked by `(dev, ino)` from their already-fetched
/// metadata (avoiding `canonicalize()` / `readlink` syscalls on every directory).
/// Elsewhere, directories are tracked by canonical path.
fn visited_dir_key(dir: &Path, meta: &Metadata) -> VisitedDirKey {
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt;

		let _ = dir;
		(meta.dev(), meta.ino())
	}
	#[cfg(not(unix))]
	{
		let _ = meta;
		dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf())
	}
}

/// Check if a file should be scanned for mdt blocks.
fn is_scannable_file(path: &Path) -> bool {
	let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
		return false;
	};

	matches!(
		ext,
		"md" | "mdx"
			| "markdown"
			| "rs"
			| "ts"
			| "tsx"
			| "mts"
			| "cts"
			| "js"
			| "jsx"
			| "mjs"
			| "cjs"
			| "py"
			| "go"
			| "java"
			| "kt"
			| "swift"
			| "c"
			| "cc"
			| "cpp"
			| "cxx"
			| "h"
			| "hh"
			| "hpp"
			| "cs"
			| "dart"
	)
}

/// Check if a file is a markdown file (parsed via the markdown AST).
fn is_markdown_file(path: &Path) -> bool {
	let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
		return false;
	};

	matches!(ext, "md" | "mdx" | "markdown")
}

/// Check if a specific file is a template definition file.
pub fn is_template_file(path: &Path) -> bool {
	path.file_name()
		.and_then(|name| name.to_str())
		.is_some_and(|name| name.ends_with(".t.md"))
}

/// Find all provider block names that are referenced by consumers but have no
/// matching provider.
#[instrument(skip(project), fields(
	providers = project.providers.len(),
	consumers = project.consumers.len(),
))]
pub fn find_missing_providers(project: &Project) -> Vec<String> {
	let mut missing = Vec::new();

	for consumer in &project.consumers {
		if consumer.block.r#type != BlockType::Consumer {
			continue;
		}

		if !project.providers.contains_key(&consumer.block.name)
			&& !missing.contains(&consumer.block.name)
		{
			missing.push(consumer.block.name.clone());
		}
	}

	debug!(missing = missing.len(), "found missing providers");
	missing
}

/// Compute the Levenshtein edit distance between two strings.
pub fn levenshtein_distance(a: &str, b: &str) -> usize {
	let a_len = a.len();
	let b_len = b.len();

	if a_len == 0 {
		return b_len;
	}

	if b_len == 0 {
		return a_len;
	}

	let mut prev_row: Vec<usize> = (0..=b_len).collect();
	let mut curr_row = vec![0; b_len + 1];

	for (i, a_char) in a.chars().enumerate() {
		curr_row[0] = i + 1;

		for (j, b_char) in b.chars().enumerate() {
			let cost = usize::from(a_char != b_char);
			curr_row[j + 1] = (prev_row[j + 1] + 1)
				.min(curr_row[j] + 1)
				.min(prev_row[j] + cost);
		}

		std::mem::swap(&mut prev_row, &mut curr_row);
	}

	prev_row[b_len]
}

/// Suggest up to three similar provider names for a missing consumer reference.
pub fn suggest_similar_provider_names<'a>(
	name: &str,
	provider_names: impl IntoIterator<Item = &'a str>,
) -> Vec<&'a str> {
	let max_distance = (name.len() / 2).max(2);
	let mut candidates: Vec<(&'a str, usize)> = provider_names
		.into_iter()
		.map(|provider_name| (provider_name, levenshtein_distance(name, provider_name)))
		.filter(|(_, distance)| *distance <= max_distance && *distance > 0)
		.collect();
	candidates.sort_by_key(|(_, distance)| *distance);
	candidates.truncate(3);
	candidates
		.into_iter()
		.map(|(provider_name, _)| provider_name)
		.collect()
}

/// Validate that all consumer blocks have matching providers.
#[instrument(skip(project), fields(
	providers = project.providers.len(),
	consumers = project.consumers.len(),
))]
pub fn validate_project(project: &Project) -> MdtResult<()> {
	let missing = find_missing_providers(project);

	if let Some(name) = missing.into_iter().next() {
		return Err(MdtError::MissingProvider(name));
	}

	debug!("project validation passed");
	Ok(())
}
