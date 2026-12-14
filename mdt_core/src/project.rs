use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::DefaultHasher;
use std::ffi::OsStr;
use std::fmt::Write as _;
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

use crate::Block;
use crate::BlockType;
use crate::MdtError;
use crate::MdtResult;
use crate::config::CodeBlockFilter;
use crate::config::DEFAULT_MAX_FILE_SIZE;
use crate::config::DataSource;
use crate::config::FormatterConfig;
use crate::config::MdtConfig;
use crate::config::PaddingConfig;
use crate::config::TemplateNamespaceSource;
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
use crate::parser::block_matches_pattern;
use crate::parser::parse_with_diagnostics;
use crate::parser::split_qualified_name;
use crate::remote::RemoteFetchOptions;
use crate::remote::materialize_remote_namespaces;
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
	/// Directories to search for global (un-namespaced) template files.
	pub template_paths: Vec<PathBuf>,
	/// Named template namespaces from `[templates.namespaces]`.
	pub template_namespaces: BTreeMap<String, TemplateNamespaceSource>,
	/// Controls network/cache behavior for remote template namespaces.
	pub remote_options: RemoteFetchOptions,
	/// Maximum file size to scan in bytes.
	pub max_file_size: u64,
	/// Whether to disable `.gitignore` integration.
	pub disable_gitignore: bool,
	/// How to handle markdown code blocks.
	pub markdown_codeblocks: CodeBlockFilter,
	/// Block names or namespace wildcards (`ns.*`) to exclude from scanning.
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
			template_namespaces: BTreeMap::new(),
			remote_options: RemoteFetchOptions::default(),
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
		let template_namespaces = config
			.map(|c| c.templates.namespaces.clone())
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
			template_namespaces,
			remote_options: RemoteFetchOptions::default(),
			max_file_size,
			disable_gitignore,
			markdown_codeblocks,
			excluded_blocks,
			cache_verify_hash,
		}
	}

	/// Construct [`ScanOptions`] by moving owned fields out of an [`MdtConfig`]
	/// to avoid cloning pattern lists and namespace maps during config-backed scans.
	fn from_config_taking(
		config: Option<&mut MdtConfig>,
		remote_options: RemoteFetchOptions,
	) -> Self {
		let cache_verify_hash = std::env::var_os("MDT_CACHE_VERIFY_HASH").is_some();
		let Some(config) = config else {
			return Self {
				remote_options,
				cache_verify_hash,
				..Self::default()
			};
		};

		let include_set = build_glob_set(&config.include.patterns);

		Self {
			exclude_patterns: std::mem::take(&mut config.exclude.patterns),
			include_set,
			template_paths: std::mem::take(&mut config.templates.paths),
			template_namespaces: std::mem::take(&mut config.templates.namespaces),
			remote_options,
			max_file_size: config.max_file_size,
			disable_gitignore: config.disable_gitignore,
			markdown_codeblocks: std::mem::take(&mut config.exclude.markdown_codeblocks),
			excluded_blocks: std::mem::take(&mut config.exclude.blocks),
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
#[derive(Debug, Clone)]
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
#[derive(Debug, Clone)]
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
#[derive(Debug, Clone)]
pub struct Project {
	/// Provider blocks keyed by block name. Each value is the provider block
	/// and the file path it was found in.
	pub providers: HashMap<String, ProviderEntry>,
	/// Consumer blocks grouped by file path.
	pub consumers: Vec<ConsumerEntry>,
	/// Diagnostics collected during scanning and validation.
	pub diagnostics: Vec<ProjectDiagnostic>,
}

/// Namespace-scoped template rendering overrides configured under
/// `[templates.namespaces.<name>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamespaceRenderConfig {
	/// Scoped variables merged over project `[data]` (and overridden by
	/// consumer block arguments).
	pub vars: BTreeMap<String, serde_json::Value>,
	/// Optional allowlist of project `[data]` namespaces visible to providers
	/// in this template namespace.
	pub data_allowlist: Option<Vec<String>>,
}

impl NamespaceRenderConfig {
	/// Build the map of namespace render overrides from an [`MdtConfig`].
	#[must_use]
	pub fn from_config(config: Option<&MdtConfig>) -> HashMap<String, Self> {
		let Some(config) = config else {
			return HashMap::new();
		};
		let mut map = HashMap::new();
		for (namespace, source) in &config.templates.namespaces {
			let vars = source.vars().cloned().unwrap_or_default();
			let data_allowlist = source.data_allowlist().map(<[String]>::to_vec);
			if !vars.is_empty() || data_allowlist.is_some() {
				map.insert(
					namespace.clone(),
					Self {
						vars,
						data_allowlist,
					},
				);
			}
		}
		map
	}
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
	/// Per-namespace rendering variables and `[data]` allowlists configured in
	/// `[templates.namespaces]`.
	pub namespace_contexts: HashMap<String, NamespaceRenderConfig>,
	/// Configured `[templates.namespaces]` mounts for incremental file-to-namespace
	/// resolution (used by `mdt_lsp`).
	pub template_namespaces: BTreeMap<String, TemplateNamespaceSource>,
}

impl ProjectContext {
	/// Construct a [`ProjectContext`] from pre-scanned parts, consuming
	/// [`MdtConfig`] fields without cloning.
	pub(crate) fn from_parts(
		root: PathBuf,
		project: Project,
		data: HashMap<String, serde_json::Value>,
		config: Option<MdtConfig>,
	) -> Self {
		match config {
			Some(config) => {
				let format = config.format.resolved();
				let namespace_contexts = NamespaceRenderConfig::from_config(Some(&config));
				Self {
					root,
					project,
					data,
					padding: config.padding,
					format,
					formatters: config.formatters,
					markdown_codeblocks: config.exclude.markdown_codeblocks,
					comparison: config.check.comparison,
					namespace_contexts,
					template_namespaces: config.templates.namespaces,
				}
			}
			None => {
				Self {
					root,
					project,
					data,
					padding: None,
					format: crate::config::ResolvedFormatRules::default(),
					formatters: Vec::new(),
					markdown_codeblocks: CodeBlockFilter::default(),
					comparison: crate::config::ComparisonMode::default(),
					namespace_contexts: HashMap::new(),
					template_namespaces: BTreeMap::new(),
				}
			}
		}
	}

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
#[inline]
pub fn is_markdown_path(path: &Path) -> bool {
	is_markdown_file(path)
}

/// Metrics for the most recent cache-assisted project scan.
#[derive(Debug, Clone)]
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
#[derive(Debug, Clone)]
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
#[derive(Debug, Clone)]
pub struct ProjectCacheArtifactState {
	/// Whether a cache artifact file exists at the expected path.
	pub exists: bool,
	/// Whether the artifact could be read from disk.
	pub readable: bool,
	/// Whether the artifact parsed and matched the supported schema.
	pub valid: bool,
}

/// Compatibility details for the current scan mode vs cached metadata.
#[derive(Debug, Clone)]
pub struct ProjectCacheCompatibilityState {
	/// Whether the artifact schema matches the current implementation.
	pub schema_supported: bool,
	/// Whether the artifact key matches current scan options.
	pub project_key_matches: bool,
	/// Whether content-hash cache verification is enabled for this scan mode.
	pub hash_verification_enabled: bool,
}

/// Read-only inspection of the on-disk project index cache artifact.
#[derive(Debug, Clone)]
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

/// Where a provider template file originated.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TemplateOrigin {
	/// Discovered inside the project root.
	#[default]
	Local,
	/// Loaded from a local directory or file outside the project root via
	/// `[templates] paths` or `[templates.namespaces]`.
	External,
	/// Materialized from a remote Git repository or HTTP(S) URL via
	/// `[templates.namespaces]`.
	Remote,
}

impl TemplateOrigin {
	/// Return the lowercase string representation (`"local"`, `"external"`, or
	/// `"remote"`).
	#[must_use]
	pub const fn as_str(&self) -> &'static str {
		match self {
			Self::Local => "local",
			Self::External => "external",
			Self::Remote => "remote",
		}
	}
}

/// A provider block with its source file and content.
#[derive(Debug, Clone)]
pub struct ProviderEntry {
	pub block: Block,
	pub file: PathBuf,
	/// The raw content between the provider's opening and closing tags.
	pub content: String,
	/// Configured namespace mount prefix (e.g. `Some("cli")`), or `None` when
	/// registered in the global pool.
	pub namespace: Option<String>,
	/// Whether this provider came from inside the project, an external local
	/// directory/file, or a remote source.
	pub origin: TemplateOrigin,
}

impl ProviderEntry {
	/// Return the fully-qualified lookup name for this provider:
	/// `"{namespace}.{block.name}"` when mounted under a namespace, or
	/// `block.name` otherwise.
	#[must_use]
	pub fn qualified_name(&self) -> Cow<'_, str> {
		match &self.namespace {
			Some(ns) => Cow::Owned(format!("{ns}.{}", self.block.name)),
			None => Cow::Borrowed(&self.block.name),
		}
	}
}

/// A consumer block with its source file.
#[derive(Debug, Clone)]
pub struct ConsumerEntry {
	pub block: Block,
	pub file: PathBuf,
	/// The current content between the consumer's opening and closing tags.
	pub content: String,
}

/// Raw file contents and metadata retained from a scan so `mdt update`
/// can splice and atomically rewrite dirty files without re-reading or
/// re-statting them from disk.
#[derive(Debug, Clone)]
pub struct RetainedFile {
	pub content: String,
	pub mode: Option<u32>,
	pub is_symlink: bool,
}

type DetailedScanResult = (
	ProjectContext,
	ProjectCacheInspection,
	HashMap<PathBuf, RetainedFile>,
);

type OptionsScanResult = (
	Project,
	ProjectCacheInspection,
	HashMap<PathBuf, RetainedFile>,
);

type ParsedFileResult = (index_cache::CachedFileData, Option<RetainedFile>);

/// Cache persistence state returned alongside [`OptionsScanResult`].
#[derive(Debug)]
enum CoreCacheState {
	/// Manifest already persisted by this scan (`write_cache == true`).
	SavedManifest(index_cache::CacheManifest),
	/// Manifest to persist on clean no-op when `index-v3.bin` already matches disk.
	DeferredManifest(index_cache::CacheManifest),
	/// Full cache snapshot to persist only when an update turns out to be a clean no-op.
	DeferredFull {
		key_hex: String,
		previous_telemetry: Option<index_cache::CacheTelemetry>,
		previous_generation: u64,
		reused_files: usize,
		reparsed_files: usize,
		files: Vec<(String, FileFingerprint)>,
	},
}

/// [`OptionsScanResult`] plus optional cache persistence state.
type CoreScanResult = (OptionsScanResult, Option<CoreCacheState>);

/// Outcome of [`scan_project_for_check`].
#[derive(Debug)]
pub enum CheckScanOutcome {
	/// Every scanned file, `[data]` source, config setting, and validation flag
	/// matched a previously verified clean check, so binary block decoding,
	/// `[data]` parsing, and consumer evaluation were skipped.
	CleanHit,
	/// A full or incremental scan produced a [`ProjectContext`] that must be
	/// checked with [`check_project`](crate::check_project).
	Scanned {
		context: Box<ProjectContext>,
		/// Pending clean-check stamp to pass to [`record_clean_check_sig`] if
		/// the check succeeds cleanly. `None` when the fast clean-check path is
		/// ineligible or the scan could not persist the index cache.
		clean_check_stamp: Option<CleanCheckStamp>,
	},
}

/// Opaque, pending clean-check signature produced by [`scan_project_for_check`].
///
/// Holds the exact `.mdt/cache/index-v2.json` manifest the scan just wrote,
/// so [`record_clean_check_sig`] can persist the signature with a single
/// manifest write instead of re-reading the manifest from disk.
#[derive(Debug)]
pub struct CleanCheckStamp {
	manifest: index_cache::CacheManifest,
	sig: String,
}

/// Outcome of [`scan_project_for_update_checked`].
#[derive(Debug)]
pub enum UpdateScanOutcome {
	/// Every scanned file, `[data]` source, strict comparison setting, and
	/// validation flag matched a previously verified clean project state, so
	/// binary block decoding, `[data]` parsing, and consumer evaluation were
	/// skipped.
	CleanHit,
	/// A full or incremental scan produced a [`ProjectContext`] and retained
	/// consumer file contents for updating.
	Scanned {
		context: Box<ProjectContext>,
		retained: HashMap<PathBuf, RetainedFile>,
		/// Pending clean-cache state to pass to [`record_clean_update`] when
		/// the update writes no files and has no errors, orphans, warnings, or
		/// visible diagnostics.
		clean_update_stamp: Option<CleanUpdateStamp>,
	},
}

/// Opaque, pending clean-update cache state produced by
/// [`scan_project_for_update_checked`].
#[derive(Debug)]
pub struct CleanUpdateStamp {
	inner: Box<CleanUpdateStampInner>,
}

#[derive(Debug)]
struct CleanUpdateStampInner {
	state: CoreCacheState,
	sig: String,
}

/// Scan a directory and discover all provider and consumer blocks.
///
/// # Errors
///
/// Returns [`MdtError`] if I/O operations fail or if config parsing fails.
pub fn scan_project(root: &Path) -> MdtResult<Project> {
	scan_project_with_options(root, &ScanOptions::default())
}

/// Scan a project with config — loads discovered project config, reads data files, and scans.
///
/// # Errors
///
/// Returns [`MdtError`] if config loading, data file reading, or I/O operations fail.
pub fn scan_project_with_config(root: &Path) -> MdtResult<ProjectContext> {
	scan_project_with_config_and_remote_options(root, RemoteFetchOptions::default())
}

fn build_project_context(
	root: &Path,
	project: Project,
	mut config: Option<MdtConfig>,
	options: ScanOptions,
	load_data: bool,
) -> MdtResult<ProjectContext> {
	crate::mdt_debug!(
		"project scan complete providers={} consumers={} diagnostics={}",
		project.providers.len(),
		project.consumers.len(),
		project.diagnostics.len()
	);

	if let Some(cfg) = config.as_mut() {
		cfg.exclude.markdown_codeblocks = options.markdown_codeblocks;
		cfg.templates.namespaces = options.template_namespaces;
	}

	let data = if load_data {
		match config.as_ref() {
			Some(cfg) => cfg.load_data(root)?,
			None => HashMap::new(),
		}
	} else {
		HashMap::new()
	};

	crate::mdt_debug!("loaded data sources data_namespaces={}", data.len());

	Ok(ProjectContext::from_parts(
		root.to_path_buf(),
		project,
		data,
		config,
	))
}

fn scan_project_with_config_inner(
	root: &Path,
	remote_options: RemoteFetchOptions,
	load_data: bool,
	write_cache: bool,
	retain_consumers: bool,
) -> MdtResult<DetailedScanResult> {
	let mut config = MdtConfig::load_with_path(root)?.map(|(_, cfg)| cfg);
	crate::mdt_debug!("loaded project config config_found={}", config.is_some());
	let options = ScanOptions::from_config_taking(config.as_mut(), remote_options);
	let (project, cache_inspection, retained) =
		scan_project_with_options_inner(root, &options, write_cache, retain_consumers)?;
	let ctx = build_project_context(root, project, config, options, load_data)?;
	Ok((ctx, cache_inspection, retained))
}

#[inline(never)]
#[allow(clippy::type_complexity)]
fn scan_with_clean_fast_path(
	root: &Path,
	validation: &ValidationOptions,
	remote_options: RemoteFetchOptions,
	require_strict_comparison: bool,
	cache_write: CacheWriteMode,
	retain_consumers: bool,
) -> MdtResult<
	Option<(
		ProjectContext,
		HashMap<PathBuf, RetainedFile>,
		Option<(String, CoreCacheState)>,
	)>,
> {
	let mut config = MdtConfig::load_with_path(root)?.map(|(_, cfg)| cfg);
	crate::mdt_debug!("loaded project config config_found={}", config.is_some());
	let strict_ok = !require_strict_comparison
		|| config
			.as_ref()
			.is_none_or(|cfg| cfg.check.comparison == crate::config::ComparisonMode::Strict);
	let fast_clean_eligible = strict_ok
		&& !config
			.as_ref()
			.is_some_and(config_disables_fast_clean_check);
	let options = ScanOptions::from_config_taking(config.as_mut(), remote_options);
	let (key_hash, key_hex) = build_project_cache_key_parts(root, &options);
	let expected_clean_sig = if fast_clean_eligible && !options.cache_verify_hash {
		compute_clean_check_sig(root, key_hash, config.as_ref(), validation)
	} else {
		None
	};

	let effective_cache_write = match cache_write {
		CacheWriteMode::Deferred if expected_clean_sig.is_none() => CacheWriteMode::Skip,
		mode => mode,
	};
	let args = ScanCoreArgs {
		root,
		options: &options,
		key_hash,
		key_hex: &key_hex,
		cache_write: effective_cache_write,
		retain_consumers,
		expected_clean_sig: expected_clean_sig.as_deref(),
	};
	let Some(((project, _inspection, retained), cache_state)) =
		scan_project_with_options_core(&args)?
	else {
		return Ok(None);
	};

	let pending = match (expected_clean_sig, cache_state) {
		(Some(sig), Some(state)) => Some((sig, state)),
		_ => None,
	};
	let ctx = build_project_context(root, project, config, options, true)?;
	Ok(Some((ctx, retained, pending)))
}

/// Fused single-walk scan for `mdt check`.
///
/// Loads `mdt.toml`, walks and fingerprints project files, and reads
/// `.mdt/cache/` headers once. When every scanned file, `[data]` source file,
/// config option, and [`ValidationOptions`] flag matches a previously verified
/// clean check, updates cache telemetry and returns
/// [`CheckScanOutcome::CleanHit`] without decoding cached blocks, parsing
/// `[data]` files, or evaluating consumers. Otherwise finishes building the
/// [`ProjectContext`] directly from the already-walked files and loaded cache
/// headers without issuing a second directory walk or `stat` pass.
///
/// # Errors
///
/// Returns [`MdtError`] if config loading, remote materialization, data file
/// reading, or I/O operations fail.
pub fn scan_project_for_check(
	root: &Path,
	validation: &ValidationOptions,
	remote_options: RemoteFetchOptions,
) -> MdtResult<CheckScanOutcome> {
	let Some((ctx, _retained, pending)) = scan_with_clean_fast_path(
		root,
		validation,
		remote_options,
		false,
		CacheWriteMode::Eager,
		false,
	)?
	else {
		return Ok(CheckScanOutcome::CleanHit);
	};

	// Only offer a stamp when the scan persisted a manifest for this exact
	// project key and generation, so stamping never resurrects a stale cache.
	let clean_check_stamp = match pending {
		Some((sig, CoreCacheState::SavedManifest(manifest))) => {
			Some(CleanCheckStamp { manifest, sig })
		}
		_ => None,
	};
	Ok(CheckScanOutcome::Scanned {
		context: Box::new(ctx),
		clean_check_stamp,
	})
}

/// Scan a project with config and explicit remote template fetch options,
/// returning both the [`ProjectContext`] and the in-memory
/// [`ProjectCacheInspection`] without re-reading the cache manifest.
///
/// When `load_data` is `false`, `[data]` sources are skipped. When
/// `write_cache` is `false`, the on-disk index cache is left untouched.
///
/// # Errors
///
/// Returns [`MdtError`] if config loading, remote materialization, data file
/// reading, or I/O operations fail.
pub(crate) fn scan_project_with_config_detailed(
	root: &Path,
	remote_options: RemoteFetchOptions,
	load_data: bool,
	write_cache: bool,
) -> MdtResult<(ProjectContext, ProjectCacheInspection)> {
	scan_project_with_config_inner(root, remote_options, load_data, write_cache, false)
		.map(|(ctx, inspection, _)| (ctx, inspection))
}

/// Scan a project with config and explicit remote template fetch options
/// (`--offline`, `--refresh`, `--frozen`).
///
/// # Errors
///
/// Returns [`MdtError`] if config loading, remote materialization, data file
/// reading, or I/O operations fail.
pub fn scan_project_with_config_and_remote_options(
	root: &Path,
	remote_options: RemoteFetchOptions,
) -> MdtResult<ProjectContext> {
	scan_project_with_config_detailed(root, remote_options, true, true).map(|(ctx, _)| ctx)
}

/// Scan a project with config for `mdt update`, skipping index-cache writes
/// and retaining raw contents plus file metadata for parsed local
/// consumer-bearing files so dirty files can be spliced and atomically
/// rewritten without re-reading or re-statting them from disk.
///
/// # Errors
///
/// Returns [`MdtError`] if config loading, remote materialization, data file
/// reading, or I/O operations fail.
pub fn scan_project_for_update(
	root: &Path,
	remote_options: RemoteFetchOptions,
) -> MdtResult<(ProjectContext, HashMap<PathBuf, RetainedFile>)> {
	scan_project_with_config_inner(root, remote_options, true, false, true)
		.map(|(ctx, _, retained)| (ctx, retained))
}

/// Fused single-walk scan for unscoped `mdt update`.
///
/// Under [`ComparisonMode::Strict`](crate::config::ComparisonMode::Strict)
/// (the default) with no formatters, remote namespaces, or script data
/// sources, returns [`UpdateScanOutcome::CleanHit`] when every scanned file,
/// `[data]` file, config setting, and [`ValidationOptions`] flag matches a
/// previously verified clean state. Under `ComparisonMode::Lenient`, never
/// short-circuits because lenient `mdt check` can pass while `mdt update`
/// still normalizes whitespace inside consumer blocks.
///
/// On a cache miss, skips eager index-cache writes so mutating updates pay
/// zero wasted cache I/O, and returns a [`CleanUpdateStamp`] that callers can
/// pass to [`record_clean_update`] when the update turns out to be a clean
/// no-op.
///
/// # Errors
///
/// Returns [`MdtError`] if config loading, remote materialization, data file
/// reading, or I/O operations fail.
pub fn scan_project_for_update_checked(
	root: &Path,
	validation: &ValidationOptions,
	remote_options: RemoteFetchOptions,
	retain_consumers: bool,
) -> MdtResult<UpdateScanOutcome> {
	let Some((ctx, retained, pending)) = scan_with_clean_fast_path(
		root,
		validation,
		remote_options,
		true,
		CacheWriteMode::Deferred,
		retain_consumers,
	)?
	else {
		return Ok(UpdateScanOutcome::CleanHit);
	};

	let clean_update_stamp = pending.map(|(sig, state)| {
		CleanUpdateStamp {
			inner: Box::new(CleanUpdateStampInner { state, sig }),
		}
	});
	Ok(UpdateScanOutcome::Scanned {
		context: Box::new(ctx),
		retained,
		clean_update_stamp,
	})
}

/// Scan a project with config while skipping `[data]` loading (for read-only
/// inspection commands such as `mdt list` that do not render templates).
///
/// # Errors
///
/// Returns [`MdtError`] if config loading, remote materialization, or I/O
/// operations fail.
pub fn scan_project_for_list(
	root: &Path,
	remote_options: RemoteFetchOptions,
) -> MdtResult<ProjectContext> {
	scan_project_with_config_detailed(root, remote_options, false, true).map(|(ctx, _)| ctx)
}

fn config_disables_fast_clean_check(config: &MdtConfig) -> bool {
	!config.formatters.is_empty()
		|| config
			.templates
			.namespaces
			.values()
			.any(TemplateNamespaceSource::is_remote)
		|| config
			.data
			.values()
			.any(|source| matches!(source, DataSource::Script(_)))
}

/// Compute a deterministic 32-character hex SHA-256 prefix covering every
/// input outside scanned-file fingerprints that affects `mdt check`: the
/// project scan key hash, check/format/padding/include settings, file-based
/// `[data]` fingerprints, and CLI [`ValidationOptions`].
///
/// Only reads [`MdtConfig`] fields that are not moved by
/// [`ScanOptions::from_config_taking`]. Returns `None` if any `[data]` source
/// is a script or cannot be stat'd as a regular file on disk.
fn compute_clean_check_sig(
	root: &Path,
	project_key_hash: [u8; 16],
	config: Option<&MdtConfig>,
	validation: &ValidationOptions,
) -> Option<String> {
	let mut buf = Vec::with_capacity(128);
	buf.extend_from_slice(b"clean-check-v1\0");
	buf.extend_from_slice(&project_key_hash);

	let val_bits = u8::from(validation.ignore_unclosed_blocks)
		| (u8::from(validation.ignore_unused_blocks) << 1)
		| (u8::from(validation.ignore_invalid_names) << 2)
		| (u8::from(validation.ignore_invalid_transformers) << 3);
	buf.push(val_bits);

	if let Some(cfg) = config {
		buf.push(match cfg.check.comparison {
			crate::config::ComparisonMode::Strict => 0,
			crate::config::ComparisonMode::Lenient => 1,
		});

		let fmt_rules = cfg.format.resolved();
		buf.push(u8::from(fmt_rules.tables) | (u8::from(fmt_rules.trailing_whitespace) << 1));

		match &cfg.padding {
			None => buf.push(0),
			Some(padding) => {
				buf.push(1);
				match padding.before.line_count() {
					None => buf.push(0),
					Some(n) => {
						buf.push(1);
						buf.extend_from_slice(&n.to_le_bytes());
					}
				}
				match padding.after.line_count() {
					None => buf.push(0),
					Some(n) => {
						buf.push(1);
						buf.extend_from_slice(&n.to_le_bytes());
					}
				}
			}
		}

		buf.extend_from_slice(&(cfg.include.patterns.len() as u64).to_le_bytes());
		if !cfg.include.patterns.is_empty() {
			let mut patterns: Vec<&str> = cfg.include.patterns.iter().map(String::as_str).collect();
			crate::sort::sort_strs(&mut patterns);
			for pat in patterns {
				buf.extend_from_slice(&(pat.len() as u64).to_le_bytes());
				buf.extend_from_slice(pat.as_bytes());
			}
		}

		buf.extend_from_slice(&(cfg.data.len() as u64).to_le_bytes());
		for (namespace, source) in &cfg.data {
			let (rel_path, explicit_format) = match source {
				DataSource::Path(path) => (path.as_path(), None),
				DataSource::Typed(typed) => (typed.path.as_path(), Some(typed.format.as_str())),
				DataSource::Script(_) => return None,
			};
			let abs_path = root.join(rel_path);
			let Ok(meta) = std::fs::metadata(&abs_path) else {
				return None;
			};
			if !meta.is_file() {
				return None;
			}
			let fp = index_cache::build_file_fingerprint(&meta, None);
			buf.extend_from_slice(&(namespace.len() as u64).to_le_bytes());
			buf.extend_from_slice(namespace.as_bytes());
			let path_str = rel_path.to_string_lossy();
			buf.extend_from_slice(&(path_str.len() as u64).to_le_bytes());
			buf.extend_from_slice(path_str.as_bytes());
			match explicit_format {
				None => buf.push(0),
				Some(fmt_str) => {
					buf.push(1);
					buf.extend_from_slice(&(fmt_str.len() as u64).to_le_bytes());
					buf.extend_from_slice(fmt_str.as_bytes());
				}
			}
			buf.extend_from_slice(&fp.size.to_le_bytes());
			buf.extend_from_slice(&fp.modified_unix_ms.to_le_bytes());
			buf.extend_from_slice(&fp.changed_unix_ns.to_le_bytes());
		}
	} else {
		buf.push(0xff);
	}

	let digest = crate::remote::sha256_bytes(&buf);
	let mut prefix = [0u8; 16];
	prefix.copy_from_slice(&digest[..16]);
	Some(index_cache::encode_hex_16(prefix))
}

fn can_record_clean_check(ctx: &ProjectContext, validation: &ValidationOptions) -> bool {
	ctx.formatters.is_empty()
		&& !ctx
			.template_namespaces
			.values()
			.any(TemplateNamespaceSource::is_remote)
		&& !ctx
			.project
			.diagnostics
			.iter()
			.any(|diag| diag.is_error(validation) || !diag.is_ignored(validation))
}

/// Persist the pending clean-check signature from [`scan_project_for_check`]
/// onto `.mdt/cache/index-v2.json` with a single manifest write (no re-read,
/// `mdt.toml` re-parse, or `[data]` re-stat), so subsequent
/// [`scan_project_for_check`] calls can confirm an unchanged clean project
/// without decoding cached blocks, loading `[data]` files, or re-evaluating
/// consumers.
///
/// Callers must only invoke this when [`check_project`](crate::check_project)
/// succeeded (`result.is_ok()`) with no template warnings
/// (`!result.has_warnings()`). Skips stamping automatically when `stamp` is
/// `None` or visible scan diagnostics are present.
pub fn record_clean_check_sig(
	root: &Path,
	ctx: &ProjectContext,
	validation: &ValidationOptions,
	stamp: Option<CleanCheckStamp>,
) {
	let Some(CleanCheckStamp { mut manifest, sig }) = stamp else {
		return;
	};
	if !can_record_clean_check(ctx, validation)
		|| manifest.clean_check_sig.as_deref() == Some(sig.as_str())
	{
		return;
	}

	manifest.clean_check_sig = Some(sig);
	let _ = index_cache::save_manifest_only(root, &manifest);
}

/// Persist the pending clean-cache state from [`scan_project_for_update_checked`]
/// when an unscoped strict update wrote zero files and had zero render errors
/// and zero template warnings.
///
/// Reuses the scanned [`Project`] entries by value (zero string clones) when
/// writing the binary index cache, and automatically skips persistence when
/// `stamp` is `None`, orphan consumers exist, or visible scan diagnostics are
/// present.
pub fn record_clean_update(
	root: &Path,
	ctx: ProjectContext,
	validation: &ValidationOptions,
	stamp: Option<CleanUpdateStamp>,
) {
	let Some(stamp) = stamp else {
		return;
	};
	let CleanUpdateStampInner { state, sig } = *stamp.inner;
	let has_orphans = ctx.project.consumers.iter().any(|consumer| {
		consumer.block.r#type == BlockType::Consumer
			&& !ctx.project.providers.contains_key(&consumer.block.name)
	});
	if has_orphans || !can_record_clean_check(&ctx, validation) {
		return;
	}

	match state {
		CoreCacheState::SavedManifest(mut manifest)
		| CoreCacheState::DeferredManifest(mut manifest) => {
			if manifest.clean_check_sig.as_deref() == Some(sig.as_str()) {
				return;
			}
			manifest.clean_check_sig = Some(sig);
			let _ = index_cache::save_manifest_only(root, &manifest);
		}
		CoreCacheState::DeferredFull {
			key_hex,
			previous_telemetry,
			previous_generation,
			reused_files,
			reparsed_files,
			files,
		} => {
			let total_files = files.len();
			let mut entries: Vec<CachedFileEntry> = files
				.into_iter()
				.map(|(rel_key, fingerprint)| {
					CachedFileEntry {
						rel_key,
						fingerprint,
						data: index_cache::CachedFileData {
							providers: Vec::new(),
							consumers: Vec::new(),
							diagnostics: Vec::new(),
						},
					}
				})
				.collect();
			let lookup = |entries: &[CachedFileEntry], path: &Path| -> Option<usize> {
				let rel_key = index_cache::relative_file_key(root, path);
				entries
					.binary_search_by(|entry| entry.rel_key.as_str().cmp(rel_key.as_str()))
					.ok()
			};

			for (_, provider) in ctx.project.providers {
				if let Some(idx) = lookup(&entries, &provider.file) {
					entries[idx].data.providers.push(provider);
				}
			}
			let mut last_consumer_idx: Option<usize> = None;
			for consumer in ctx.project.consumers {
				let idx = match last_consumer_idx {
					Some(prev)
						if entries[prev]
							.data
							.consumers
							.last()
							.is_some_and(|c| c.file == consumer.file) =>
					{
						Some(prev)
					}
					_ => lookup(&entries, &consumer.file),
				};
				if let Some(idx) = idx {
					last_consumer_idx = Some(idx);
					entries[idx].data.consumers.push(consumer);
				}
			}
			for diag in ctx.project.diagnostics {
				if matches!(diag.kind, DiagnosticKind::UnusedProvider { .. }) {
					continue;
				}
				if let Some(idx) = lookup(&entries, &diag.file) {
					entries[idx].data.diagnostics.push(diag);
				}
			}
			for entry in &mut entries {
				if entry.data.providers.len() > 1 {
					crate::sort::sort_slice_by(&mut entry.data.providers, |a, b| {
						(a.block.opening.start.line, a.block.opening.start.column)
							.cmp(&(b.block.opening.start.line, b.block.opening.start.column))
					});
				}
			}

			let mut next_cache =
				ProjectIndexCache::new(key_hex, entries, previous_telemetry, previous_generation);
			next_cache.manifest.telemetry.record_scan(
				false,
				reused_files,
				reparsed_files,
				total_files,
			);
			next_cache.manifest.clean_check_sig = Some(sig);
			let _ = index_cache::save(root, &next_cache);
		}
	}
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

/// Compute the 16-byte binary project key digest and its 32-character
/// lowercase hex representation.
///
/// In-project files are keyed relative to `root`, so `root` is omitted unless
/// `[templates] paths` or `[templates.namespaces]` reference paths outside
/// `root`.
fn build_project_cache_key_parts(root: &Path, options: &ScanOptions) -> ([u8; 16], String) {
	let has_external_paths =
		if options.template_paths.is_empty() && options.template_namespaces.is_empty() {
			false
		} else {
			let norm_root = normalize_lexically(root);
			options
				.template_paths
				.iter()
				.any(|path| !normalize_lexically(&norm_root.join(path)).starts_with(&norm_root))
				|| options.template_namespaces.values().any(|source| {
					source.local_path().is_some_and(|path| {
						!normalize_lexically(&norm_root.join(path)).starts_with(&norm_root)
					})
				})
		};

	let mut key = String::with_capacity(128);
	key.push_str("index-v4");
	if has_external_paths {
		let _ = write!(key, "|root={}", root.display());
	}
	let _ = write!(
		key,
		"|max={}|disable_gitignore={}|markdown={:?}|exclude=",
		options.max_file_size, options.disable_gitignore, options.markdown_codeblocks,
	);

	if !options.exclude_patterns.is_empty() {
		let mut exclude_patterns: Vec<&str> = options
			.exclude_patterns
			.iter()
			.map(String::as_str)
			.collect();
		crate::sort::sort_strs(&mut exclude_patterns);
		for (idx, pattern) in exclude_patterns.iter().enumerate() {
			if idx > 0 {
				key.push('\u{1f}');
			}
			key.push_str(pattern);
		}
	}

	key.push_str("|templates=");
	if !options.template_paths.is_empty() {
		let mut template_paths: Vec<String> = options
			.template_paths
			.iter()
			.map(|path| path.to_string_lossy().replace('\\', "/"))
			.collect();
		crate::sort::sort_strings(&mut template_paths);
		for (idx, path) in template_paths.iter().enumerate() {
			if idx > 0 {
				key.push('\u{1f}');
			}
			key.push_str(path);
		}
	}

	key.push_str("|excluded_blocks=");
	if !options.excluded_blocks.is_empty() {
		let mut excluded_blocks: Vec<&str> =
			options.excluded_blocks.iter().map(String::as_str).collect();
		crate::sort::sort_strs(&mut excluded_blocks);
		for (idx, block) in excluded_blocks.iter().enumerate() {
			if idx > 0 {
				key.push('\u{1f}');
			}
			key.push_str(block);
		}
	}

	let _ = write!(key, "|cache_verify_hash={}", options.cache_verify_hash);

	if !options.template_namespaces.is_empty() {
		key.push_str("|namespaces=");
		for (idx, (ns, source)) in options.template_namespaces.iter().enumerate() {
			if idx > 0 {
				key.push('\u{1f}');
			}
			key.push_str(ns);
			key.push('=');
			key.push_str(&source.cache_key_fragment());
		}
	}

	index_cache::hash_project_key(&key)
}

pub(crate) fn build_project_cache_key(root: &Path, options: &ScanOptions) -> String {
	build_project_cache_key_parts(root, options).1
}

/// Return the absolute path to the current project's cache artifact.
pub fn project_cache_path(root: &Path) -> PathBuf {
	index_cache::cache_path(root)
}

fn empty_cache_inspection(root: &Path, hash_verification_enabled: bool) -> ProjectCacheInspection {
	ProjectCacheInspection {
		path: project_cache_path(root),
		artifact: ProjectCacheArtifactState {
			exists: false,
			readable: false,
			valid: false,
		},
		schema_version: None,
		compatibility: ProjectCacheCompatibilityState {
			schema_supported: false,
			project_key_matches: false,
			hash_verification_enabled,
		},
		telemetry: None,
	}
}

fn inspection_from_manifest(
	root: &Path,
	manifest: &index_cache::CacheManifest,
	expected_project_key: &str,
	hash_verification_enabled: bool,
) -> ProjectCacheInspection {
	let schema_supported = manifest.schema_version == index_cache::CACHE_SCHEMA_VERSION;
	let project_key_matches = manifest.project_key == expected_project_key;
	ProjectCacheInspection {
		path: project_cache_path(root),
		artifact: ProjectCacheArtifactState {
			exists: true,
			readable: true,
			valid: schema_supported,
		},
		schema_version: Some(manifest.schema_version),
		compatibility: ProjectCacheCompatibilityState {
			schema_supported,
			project_key_matches,
			hash_verification_enabled,
		},
		telemetry: Some(manifest.telemetry.clone().into()),
	}
}

/// Inspect the project's cache artifact without mutating it.
///
/// This is intended for diagnostics surfaces (`mdt info`, `mdt doctor`) that
/// need to report cache health and telemetry details.
pub fn inspect_project_cache(root: &Path, options: &ScanOptions) -> ProjectCacheInspection {
	let expected_project_key = build_project_cache_key(root, options);
	inspect_project_cache_with_key(root, options.cache_verify_hash, &expected_project_key)
}

fn inspect_project_cache_with_key(
	root: &Path,
	hash_verification_enabled: bool,
	expected_project_key: &str,
) -> ProjectCacheInspection {
	let path = project_cache_path(root);
	let mut inspection = empty_cache_inspection(root, hash_verification_enabled);
	inspection.artifact.exists = path.is_file();

	if !inspection.artifact.exists {
		return inspection;
	}

	let Ok(bytes) = std::fs::read(&path) else {
		return inspection;
	};
	inspection.artifact.readable = true;

	let Some(value) = index_cache::parse_json_bytes(&bytes) else {
		return inspection;
	};

	if let Some(manifest) = index_cache::CacheManifest::from_json_value(&value) {
		return inspection_from_manifest(
			root,
			&manifest,
			expected_project_key,
			hash_verification_enabled,
		);
	}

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

struct WalkedFile {
	path: PathBuf,
	metadata: Metadata,
	is_symlink: bool,
}

struct FingerprintedFile {
	rel_key: String,
	path: PathBuf,
	fingerprint: FileFingerprint,
	mode: Option<u32>,
	is_symlink: bool,
}

#[inline]
#[allow(clippy::unnecessary_wraps)]
fn metadata_mode(metadata: &Metadata) -> Option<u32> {
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt as _;

		Some(metadata.permissions().mode() & 0o7777)
	}
	#[cfg(not(unix))]
	{
		let _ = metadata;
		None
	}
}

#[cold]
#[inline(never)]
fn file_too_large_error(path: &Path, size: u64, limit: u64) -> MdtError {
	MdtError::FileTooLarge {
		path: path.display().to_string(),
		size,
		limit,
	}
}

fn collect_file_fingerprints(
	root: &Path,
	files: Vec<WalkedFile>,
	max_file_size: u64,
	verify_hash: bool,
) -> MdtResult<Vec<FingerprintedFile>> {
	let mut fingerprints = Vec::with_capacity(files.len());

	for walked in files {
		if walked.metadata.len() > max_file_size {
			return Err(file_too_large_error(
				&walked.path,
				walked.metadata.len(),
				max_file_size,
			));
		}

		let content_hash = if verify_hash {
			Some(hash_file_contents(&walked.path)?)
		} else {
			None
		};

		let rel_key = index_cache::relative_file_key(root, &walked.path);
		let fingerprint = index_cache::build_file_fingerprint(&walked.metadata, content_hash);
		let mode = metadata_mode(&walked.metadata);
		fingerprints.push(FingerprintedFile {
			rel_key,
			path: walked.path,
			fingerprint,
			mode,
			is_symlink: walked.is_symlink,
		});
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

const STACK_READ_BUF_LEN: usize = 8 * 1024;
const MAX_DIRECT_READ: usize = 16 * 1024 * 1024;

fn read_file_bytes<'a>(
	file: &Path,
	known_size: u64,
	stack_buf: &'a mut [u8],
	scratch: &'a mut Vec<u8>,
) -> std::io::Result<&'a [u8]> {
	let mut handle = File::open(file)?;

	if let Ok(expected_len) = usize::try_from(known_size) {
		if expected_len >= stack_buf.len() {
			// For files at or above the 8 KiB stack buffer, read straight into
			// the reusable per-worker scratch buffer sized to `expected_len + 1`
			// so a single `read()` syscall retrieves the whole file and detects
			// EOF immediately when `first == expected_len`.
			if expected_len < MAX_DIRECT_READ {
				let limit = expected_len + 1;
				if scratch.len() < limit {
					scratch.resize(limit, 0);
				}
				let first = loop {
					match handle.read(&mut scratch[..limit]) {
						Ok(n) => break n,
						Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
						Err(err) => return Err(err),
					}
				};
				return if first == 0 || first == expected_len {
					Ok(&scratch[..first])
				} else {
					scratch.truncate(first);
					handle.read_to_end(scratch)?;
					Ok(scratch.as_slice())
				};
			}

			scratch.clear();
			scratch.reserve(MAX_DIRECT_READ);
			handle.read_to_end(scratch)?;
			return Ok(scratch.as_slice());
		}

		if expected_len > 0 {
			// Request `expected_len + 1` bytes in a single `read()` syscall:
			// when the OS returns exactly `expected_len`, EOF has already been
			// reached so we skip the trailing zero-byte EOF `read()`.
			let limit = expected_len + 1;
			let first = loop {
				match handle.read(&mut stack_buf[..limit]) {
					Ok(n) => break n,
					Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
					Err(err) => return Err(err),
				}
			};

			if first == 0 || first == expected_len {
				return Ok(&stack_buf[..first]);
			}

			if first > expected_len {
				// File grew after `stat`; spill to `scratch` and read to EOF.
				scratch.clear();
				scratch.reserve(first.saturating_mul(2).min(MAX_DIRECT_READ));
				scratch.extend_from_slice(&stack_buf[..first]);
				loop {
					match handle.read(stack_buf) {
						Ok(0) => return Ok(scratch.as_slice()),
						Ok(n) => scratch.extend_from_slice(&stack_buf[..n]),
						Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
						Err(err) => return Err(err),
					}
				}
			}

			return read_remaining_into_buf(&mut handle, first, known_size, stack_buf, scratch);
		}
	}

	read_remaining_into_buf(&mut handle, 0, known_size, stack_buf, scratch)
}

fn read_remaining_into_buf<'a>(
	handle: &mut File,
	mut filled: usize,
	known_size: u64,
	stack_buf: &'a mut [u8],
	scratch: &'a mut Vec<u8>,
) -> std::io::Result<&'a [u8]> {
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

/// Resolved mount information for one `[templates.namespaces]` entry.
#[derive(Debug, Clone)]
struct ResolvedMount {
	namespace: String,
	target: PathBuf,
	is_file: bool,
	origin: TemplateOrigin,
}

/// Resolve the namespace mount and [`TemplateOrigin`] for a single file path.
///
/// `mounts` must be sorted longest-target-first so more specific nested mounts
/// take precedence over parent mounts.
fn resolve_file_mount<'a>(
	file: &Path,
	root: &Path,
	mounts: &'a [ResolvedMount],
) -> (Option<&'a str>, TemplateOrigin) {
	for mount in mounts {
		let matched = if mount.is_file {
			file == mount.target
		} else {
			file.starts_with(&mount.target)
		};
		if matched {
			return (Some(mount.namespace.as_str()), mount.origin);
		}
	}

	let origin = if file.starts_with(root) {
		TemplateOrigin::Local
	} else {
		TemplateOrigin::External
	};
	(None, origin)
}

/// Resolve which configured `[templates.namespaces]` mount (if any) owns
/// `file` under `root`. Used by `mdt_lsp` for incremental single-file edits.
#[must_use]
pub fn resolve_namespace_for_file(
	root: &Path,
	file: &Path,
	namespaces: &BTreeMap<String, TemplateNamespaceSource>,
) -> Option<(String, TemplateOrigin)> {
	if namespaces.is_empty() {
		return None;
	}

	let normalized_file = normalize_lexically(file);
	let mut best: Option<(&str, usize, TemplateOrigin)> = None;

	for (namespace, source) in namespaces {
		let Some(local_path) = source.local_path() else {
			continue;
		};
		let target = normalize_lexically(&root.join(local_path));
		let matched = if is_template_file(&target) {
			normalized_file == target
		} else {
			normalized_file.starts_with(&target)
		};
		if matched {
			let specificity = target.as_os_str().len();
			if best.is_none_or(|(_, prev_len, _)| specificity > prev_len) {
				let origin = if target.starts_with(root) {
					TemplateOrigin::Local
				} else {
					TemplateOrigin::External
				};
				best = Some((namespace.as_str(), specificity, origin));
			}
		}
	}

	best.map(|(ns, _, origin)| (ns.to_string(), origin))
}

fn qualify_block_name<'a>(namespace: Option<&str>, raw_name: &'a str) -> Cow<'a, str> {
	match namespace {
		Some(ns) => Cow::Owned(format!("{ns}.{raw_name}")),
		None => Cow::Borrowed(raw_name),
	}
}

struct ParseTask<'a> {
	path: &'a Path,
	size: u64,
	namespace: Option<&'a str>,
	origin: TemplateOrigin,
	mode: Option<u32>,
	is_symlink: bool,
}

#[cold]
#[inline(never)]
fn read_file_error(file: &Path, reason: &dyn std::fmt::Display) -> MdtError {
	MdtError::ReadFile {
		path: file.display().to_string(),
		reason: reason.to_string(),
	}
}

fn is_name_excluded(name: &str, excluded_blocks: &[String]) -> bool {
	excluded_blocks
		.iter()
		.any(|pattern| block_matches_pattern(name, pattern))
}

#[cold]
#[inline(never)]
fn is_parsed_block_excluded(
	block: &Block,
	effective_ns: Option<&str>,
	excluded_blocks: &[String],
) -> bool {
	let check_name = if block.r#type == BlockType::Provider {
		qualify_block_name(effective_ns, &block.name)
	} else {
		Cow::Borrowed(block.name.as_str())
	};
	is_name_excluded(&check_name, excluded_blocks)
}

#[cold]
#[inline(never)]
fn convert_parse_diagnostics(
	file: &Path,
	parse_diagnostics: Vec<ParseDiagnostic>,
	effective_ns: Option<&str>,
	excluded_blocks: &[String],
) -> Vec<ProjectDiagnostic> {
	let is_excluded_for_file = |raw_name: &str| {
		!excluded_blocks.is_empty()
			&& (is_name_excluded(raw_name, excluded_blocks)
				|| effective_ns.is_some_and(|ns| {
					is_name_excluded(&format!("{ns}.{raw_name}"), excluded_blocks)
				}))
	};

	parse_diagnostics
		.into_iter()
		.map(|diag| parse_diagnostic_to_project(file, diag))
		.filter(|diagnostic| {
			// `[exclude] blocks` removes a block from every check, including
			// the structural ones.
			match &diagnostic.kind {
				DiagnosticKind::UnclosedBlock { name }
				| DiagnosticKind::UnmatchedClosingTag { name }
				| DiagnosticKind::ProviderOutsideTemplate { name } => !is_excluded_for_file(name),
				DiagnosticKind::NestedBlock { outer, inner } => {
					!is_excluded_for_file(outer) && !is_excluded_for_file(inner)
				}
				_ => true,
			}
		})
		.collect()
}

#[cold]
#[inline(never)]
fn push_block_diagnostic(
	diagnostics: &mut Vec<ProjectDiagnostic>,
	file: &Path,
	start: crate::Point,
	kind: DiagnosticKind,
) {
	diagnostics.push(ProjectDiagnostic {
		file: file.to_path_buf(),
		kind,
		line: start.line,
		column: start.column,
	});
}

fn parse_file_for_scan(
	task: &ParseTask<'_>,
	options: &ScanOptions,
	retain_consumers: bool,
	stack_buf: &mut [u8],
	scratch: &mut Vec<u8>,
) -> MdtResult<ParsedFileResult> {
	let file = task.path;
	let known_size = task.size;
	let namespace = task.namespace;
	let origin = task.origin;
	let bytes = read_file_bytes(file, known_size, stack_buf, scratch)
		.map_err(|error| read_file_error(file, &error))?;
	// Every tag is an HTML comment, so a file without one has nothing to
	// parse. Checking the bytes first skips large tag-free docs cheaply and
	// never fails on tag-free files in other encodings (legacy C sources).
	let Some(first_open) = crate::lexer::find_comment_open(bytes) else {
		return Ok((
			index_cache::CachedFileData {
				providers: Vec::new(),
				consumers: Vec::new(),
				diagnostics: Vec::new(),
			},
			None,
		));
	};

	let raw_content = std::str::from_utf8(bytes).map_err(|error| read_file_error(file, &error))?;
	let content = normalize_line_endings_cow(raw_content);
	let (blocks, parse_diagnostics) = if is_markdown_file(file) {
		parse_with_diagnostics(&content)
	} else if matches!(content, Cow::Borrowed(_)) {
		crate::source_scanner::parse_source_with_diagnostics_from(
			&content,
			&options.markdown_codeblocks,
			first_open,
		)
	} else {
		parse_source_with_diagnostics(&content, &options.markdown_codeblocks)
	};

	let is_template = is_template_file(file);
	let effective_ns = if is_template { namespace } else { None };
	let mut diagnostics = if parse_diagnostics.is_empty() {
		Vec::new()
	} else {
		convert_parse_diagnostics(
			file,
			parse_diagnostics,
			effective_ns,
			&options.excluded_blocks,
		)
	};
	let has_excluded_blocks = !options.excluded_blocks.is_empty();
	let mut providers = Vec::with_capacity(if is_template { blocks.len() } else { 0 });
	let mut consumers = Vec::with_capacity(if !is_template && origin == TemplateOrigin::Local {
		blocks.len()
	} else {
		0
	});

	for block in blocks {
		if has_excluded_blocks
			&& is_parsed_block_excluded(&block, effective_ns, &options.excluded_blocks)
		{
			continue;
		}

		if !block.transformers.is_empty() {
			if let Err(MdtError::InvalidTransformerArgs {
				name,
				expected,
				got,
			}) = validate_transformers(&block.transformers)
			{
				push_block_diagnostic(
					&mut diagnostics,
					file,
					block.opening.start,
					DiagnosticKind::InvalidTransformerArgs {
						name,
						expected,
						got,
					},
				);
			}
		}

		match block.r#type {
			BlockType::Provider => {
				if !is_template {
					let start = block.opening.start;
					push_block_diagnostic(
						&mut diagnostics,
						file,
						start,
						DiagnosticKind::ProviderOutsideTemplate { name: block.name },
					);
					continue;
				}

				let block_content = extract_content_between_tags(&content, &block);
				providers.push(ProviderEntry {
					block,
					file: file.to_path_buf(),
					content: block_content,
					namespace: effective_ns.map(str::to_string),
					origin,
				});
			}
			BlockType::Consumer | BlockType::Inline => {
				// Only files inside the project root own consumers; external
				// shared directories and cached remote checkouts are read-only
				// provider libraries.
				if origin == TemplateOrigin::Local {
					let block_content = extract_content_between_tags(&content, &block);
					consumers.push(ConsumerEntry {
						block,
						file: file.to_path_buf(),
						content: block_content,
					});
				}
			}
		}
	}

	let retained = if retain_consumers && !consumers.is_empty() {
		Some(RetainedFile {
			content: raw_content.to_string(),
			mode: task.mode,
			is_symlink: task.is_symlink,
		})
	} else {
		None
	};

	Ok((
		index_cache::CachedFileData {
			providers,
			consumers,
			diagnostics,
		},
		retained,
	))
}

/// Parse `files` across the available cores, returning results in input
/// order. Small batches stay on the calling thread — worker startup costs
/// more than it saves — while larger batches dynamically claim small slices
/// via an atomic cursor, with the calling thread participating directly as
/// worker 0 and each worker reusing an 8 KiB stack buffer plus an on-demand
/// heap scratch buffer across files.
fn parse_files_parallel(
	files: &[ParseTask<'_>],
	options: &ScanOptions,
	retain_consumers: bool,
) -> Vec<MdtResult<ParsedFileResult>> {
	let worker_count = if files.len() < 12 {
		1
	} else {
		cached_parallelism().min(files.len() / 4)
	};

	if worker_count <= 1 {
		let mut stack_buf = [0u8; STACK_READ_BUF_LEN];
		let mut scratch = Vec::new();
		return files
			.iter()
			.map(|task| {
				parse_file_for_scan(
					task,
					options,
					retain_consumers,
					&mut stack_buf,
					&mut scratch,
				)
			})
			.collect();
	}

	let batch_size = (files.len() / (worker_count * 4)).clamp(1, 8);
	let cursor = AtomicUsize::new(0);
	let run_worker = || {
		let mut stack_buf = [0u8; STACK_READ_BUF_LEN];
		let mut scratch = Vec::new();
		let mut local = Vec::new();
		loop {
			let start = cursor.fetch_add(batch_size, Ordering::Relaxed);
			if start >= files.len() {
				break;
			}
			let end = (start + batch_size).min(files.len());
			for (offset, task) in files[start..end].iter().enumerate() {
				local.push((
					start + offset,
					parse_file_for_scan(
						task,
						options,
						retain_consumers,
						&mut stack_buf,
						&mut scratch,
					),
				));
			}
		}
		local
	};

	let mut ordered: Vec<Option<MdtResult<ParsedFileResult>>> =
		(0..files.len()).map(|_| None).collect();

	std::thread::scope(|scope| {
		let handles: Vec<_> = (1..worker_count).map(|_| scope.spawn(run_worker)).collect();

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

#[cold]
#[inline(never)]
fn duplicate_provider_error(
	root: &Path,
	name: String,
	first: &ProviderEntry,
	second: &ProviderEntry,
) -> MdtError {
	let location = |entry: &ProviderEntry| {
		format!(
			"{}:{}",
			relative_display_path(&entry.file, root),
			entry.block.opening.start.line
		)
	};
	MdtError::DuplicateProvider {
		name,
		first_file: location(first),
		second_file: location(second),
	}
}

pub(crate) fn insert_provider(
	providers: &mut HashMap<String, ProviderEntry>,
	root: &Path,
	provider: ProviderEntry,
) -> MdtResult<()> {
	let qualified_name = provider.qualified_name().into_owned();
	if let Some(existing) = providers.get(&qualified_name) {
		return Err(duplicate_provider_error(
			root,
			qualified_name,
			existing,
			&provider,
		));
	}

	providers.insert(qualified_name, provider);
	Ok(())
}

fn check_duplicate_providers(root: &Path, entries: &[CachedFileEntry]) -> MdtResult<()> {
	let mut seen: HashMap<Cow<'_, str>, &ProviderEntry> = HashMap::new();

	for entry in entries {
		for provider in &entry.data.providers {
			let qualified_name = provider.qualified_name();
			if let Some(existing) = seen.get(&qualified_name) {
				return Err(duplicate_provider_error(
					root,
					qualified_name.into_owned(),
					existing,
					provider,
				));
			}
			seen.insert(qualified_name, provider);
		}
	}

	Ok(())
}

fn build_project_from_entries_owned(
	root: &Path,
	entries: Vec<CachedFileEntry>,
	mut out_files: Option<&mut Vec<(String, FileFingerprint)>>,
) -> MdtResult<Project> {
	let total_consumers: usize = entries.iter().map(|e| e.data.consumers.len()).sum();
	let mut providers: HashMap<String, ProviderEntry> = HashMap::new();
	let mut consumers = Vec::with_capacity(total_consumers);
	let mut diagnostics = Vec::new();

	for entry in entries {
		diagnostics.extend(entry.data.diagnostics);

		for provider in entry.data.providers {
			insert_provider(&mut providers, root, provider)?;
		}

		// Only the project's own files are consumers: a shared `*.t.md` read
		// through `[templates] paths` or remote namespaces may contain
		// consumers of its own, and updating them would write outside the
		// project or into the cache.
		if !entry.data.consumers.is_empty() {
			let inside_root = !Path::new(&entry.rel_key).is_absolute()
				|| entry
					.data
					.consumers
					.first()
					.is_some_and(|c| c.file.starts_with(root));
			if inside_root {
				consumers.extend(entry.data.consumers);
			}
		}

		if let Some(files) = out_files.as_deref_mut() {
			files.push((entry.rel_key, entry.fingerprint));
		}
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

	// Track only local providers; providers shared from outside the project
	// (`[templates] paths`, external `[templates.namespaces]`, or remote
	// Git/URL libraries) are shared libraries where each project uses a subset.
	let mut remaining: HashMap<&str, &ProviderEntry> = HashMap::with_capacity(providers.len());
	for (name, entry) in providers {
		if entry.origin == TemplateOrigin::Local && entry.file.starts_with(root) {
			remaining.insert(name.as_str(), entry);
		}
	}

	if remaining.is_empty() {
		return;
	}

	for consumer in consumers {
		if consumer.block.r#type == BlockType::Consumer {
			remaining.remove(consumer.block.name.as_str());
			if remaining.is_empty() {
				return;
			}
		}
	}

	for (name, entry) in remaining {
		diagnostics.push(ProjectDiagnostic {
			file: entry.file.clone(),
			kind: DiagnosticKind::UnusedProvider {
				name: name.to_string(),
			},
			line: entry.block.opening.start.line,
			column: entry.block.opening.start.column,
		});
	}
}

/// Scan a directory with the given [`ScanOptions`].
///
/// # Errors
///
/// Returns [`MdtError`] if I/O operations fail, file reading fails, or duplicate providers are found.
pub fn scan_project_with_options(root: &Path, options: &ScanOptions) -> MdtResult<Project> {
	scan_project_with_options_detailed(root, options, true).map(|(project, _)| project)
}

/// Scan a directory with the given [`ScanOptions`], returning both the scanned
/// [`Project`] and an in-memory [`ProjectCacheInspection`] without re-reading
/// `.mdt/cache/index-v2.json`.
///
/// When `write_cache` is `false`, the on-disk index cache is left untouched.
///
/// # Errors
///
/// Returns [`MdtError`] if I/O operations fail, file reading fails, or
/// duplicate providers are found.
pub(crate) fn scan_project_with_options_detailed(
	root: &Path,
	options: &ScanOptions,
	write_cache: bool,
) -> MdtResult<(Project, ProjectCacheInspection)> {
	scan_project_with_options_inner(root, options, write_cache, false)
		.map(|(project, inspection, _)| (project, inspection))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CacheWriteMode {
	/// Leave the on-disk index cache untouched.
	Skip,
	/// Persist the index cache during scanning.
	Eager,
	/// Skip eager writes during scanning, capturing lightweight state so the
	/// caller can persist the cache if the command turns out to be a clean no-op.
	Deferred,
}

struct ScanCoreArgs<'a> {
	root: &'a Path,
	options: &'a ScanOptions,
	key_hash: [u8; 16],
	key_hex: &'a str,
	cache_write: CacheWriteMode,
	retain_consumers: bool,
	expected_clean_sig: Option<&'a str>,
}

fn collect_sorted_fingerprints(
	root: &Path,
	options: &ScanOptions,
) -> MdtResult<(Vec<FingerprintedFile>, Vec<ResolvedMount>)> {
	let (files, mounts) = collect_project_files(root, options)?;
	crate::mdt_debug!("collected files for scanning files={}", files.len());
	let mut collected = collect_file_fingerprints(
		root,
		files,
		options.max_file_size,
		options.cache_verify_hash,
	)?;
	// Guarantee strict `rel_key` order for the O(N) sorted two-pointer merge
	// (`sort_slice_by` returns early without allocating when already sorted).
	crate::sort::sort_slice_by(&mut collected, |a, b| a.rel_key.cmp(&b.rel_key));
	Ok((collected, mounts))
}

fn is_full_cache_hit(
	headers: &[index_cache::CachedFileHeader],
	collected: &[FingerprintedFile],
) -> bool {
	headers.len() == collected.len()
		&& headers.iter().zip(collected).all(|(header, file)| {
			header.fingerprint == file.fingerprint && header.rel_key == file.rel_key
		})
}

fn make_parse_task<'a>(
	entry: &'a FingerprintedFile,
	root: &Path,
	mounts: &'a [ResolvedMount],
) -> ParseTask<'a> {
	let path = entry.path.as_path();
	let (namespace, origin) = resolve_file_mount(path, root, mounts);
	ParseTask {
		path,
		size: entry.fingerprint.size,
		namespace,
		origin,
		mode: entry.mode,
		is_symlink: entry.is_symlink,
	}
}

#[inline(never)]
fn parse_selected_files(
	root: &Path,
	collected: &[FingerprintedFile],
	indices: Option<&[usize]>,
	mounts: &[ResolvedMount],
	options: &ScanOptions,
	retain_consumers: bool,
) -> MdtResult<(
	Vec<index_cache::CachedFileData>,
	HashMap<PathBuf, RetainedFile>,
)> {
	let tasks: Vec<ParseTask<'_>> = match indices {
		Some(indices) => {
			indices
				.iter()
				.map(|&idx| make_parse_task(&collected[idx], root, mounts))
				.collect()
		}
		None => {
			collected
				.iter()
				.map(|entry| make_parse_task(entry, root, mounts))
				.collect()
		}
	};
	let parse_results = parse_files_parallel(&tasks, options, retain_consumers);
	let mut parsed = Vec::with_capacity(tasks.len());
	let mut retained = HashMap::new();
	for (task, result) in tasks.iter().zip(parse_results) {
		let (data, retained_file) = result?;
		if let Some(retained_file) = retained_file {
			retained.insert(task.path.to_path_buf(), retained_file);
		}
		parsed.push(data);
	}
	Ok((parsed, retained))
}

#[inline(never)]
fn finalize_scanned_entries(
	args: &ScanCoreArgs<'_>,
	entries: Vec<CachedFileEntry>,
	previous_manifest: Option<index_cache::CacheManifest>,
	manifest_existed: bool,
	(reused_files, reparsed_files): (usize, usize),
	retained: HashMap<PathBuf, RetainedFile>,
) -> MdtResult<CoreScanResult> {
	let total_files = entries.len();
	let hash_verify = args.options.cache_verify_hash;

	if args.cache_write == CacheWriteMode::Eager {
		check_duplicate_providers(args.root, &entries)?;
		let (prev_telemetry, prev_generation) = match previous_manifest {
			Some(manifest) => (Some(manifest.telemetry), manifest.generation),
			None => (None, 0),
		};
		let mut next_cache = ProjectIndexCache::new(
			args.key_hex.to_string(),
			entries,
			prev_telemetry,
			prev_generation,
		);
		next_cache
			.manifest
			.telemetry
			.record_scan(false, reused_files, reparsed_files, total_files);
		let saved = index_cache::save(args.root, &next_cache);
		let project = build_project_from_entries_owned(args.root, next_cache.entries, None)?;
		if saved {
			let inspection = inspection_from_manifest(
				args.root,
				&next_cache.manifest,
				args.key_hex,
				hash_verify,
			);
			return Ok((
				(project, inspection, retained),
				Some(CoreCacheState::SavedManifest(next_cache.manifest)),
			));
		}
		let inspection = inspect_project_cache_with_key(args.root, hash_verify, args.key_hex);
		return Ok(((project, inspection, retained), None));
	}

	let mut captured_files = if args.cache_write == CacheWriteMode::Deferred {
		Some(Vec::with_capacity(total_files))
	} else {
		None
	};
	let project = build_project_from_entries_owned(args.root, entries, captured_files.as_mut())?;
	let (inspection, deferred_state) = match (previous_manifest, captured_files) {
		(Some(manifest), Some(files)) => {
			let inspection =
				inspection_from_manifest(args.root, &manifest, args.key_hex, hash_verify);
			let state = CoreCacheState::DeferredFull {
				key_hex: args.key_hex.to_string(),
				previous_telemetry: Some(manifest.telemetry),
				previous_generation: manifest.generation,
				reused_files,
				reparsed_files,
				files,
			};
			(inspection, Some(state))
		}
		(None, Some(files)) => {
			let inspection = if manifest_existed {
				inspect_project_cache_with_key(args.root, hash_verify, args.key_hex)
			} else {
				empty_cache_inspection(args.root, hash_verify)
			};
			let state = CoreCacheState::DeferredFull {
				key_hex: args.key_hex.to_string(),
				previous_telemetry: None,
				previous_generation: 0,
				reused_files,
				reparsed_files,
				files,
			};
			(inspection, Some(state))
		}
		(Some(manifest), None) => {
			(
				inspection_from_manifest(args.root, &manifest, args.key_hex, hash_verify),
				None,
			)
		}
		(None, None) => {
			let inspection = if manifest_existed {
				inspect_project_cache_with_key(args.root, hash_verify, args.key_hex)
			} else {
				empty_cache_inspection(args.root, hash_verify)
			};
			(inspection, None)
		}
	};
	Ok(((project, inspection, retained), deferred_state))
}

#[inline(never)]
fn try_incremental_reuse(
	args: &ScanCoreArgs<'_>,
	loaded: index_cache::LoadedIndexCache,
	collected: &mut [FingerprintedFile],
	mounts: &[ResolvedMount],
) -> MdtResult<Option<CoreScanResult>> {
	let total_files = collected.len();

	// Pass 1: find cache misses via zero-alloc O(N) sorted two-pointer merge.
	let mut miss_indices: Vec<usize> = Vec::new();
	let mut h_idx = 0usize;
	for (c_idx, file) in collected.iter().enumerate() {
		while h_idx < loaded.headers.len()
			&& loaded.headers[h_idx].rel_key.as_str() < file.rel_key.as_str()
		{
			h_idx += 1;
		}
		if h_idx < loaded.headers.len()
			&& loaded.headers[h_idx].rel_key.as_str() == file.rel_key.as_str()
		{
			let matched = loaded.headers[h_idx].fingerprint == file.fingerprint;
			h_idx += 1;
			if matched {
				continue;
			}
		}
		miss_indices.push(c_idx);
	}

	let reparsed_file_count = miss_indices.len();
	let reused_file_count = total_files - reparsed_file_count;

	let body = if reused_file_count > 0 {
		let Some(body) = loaded.decode_body() else {
			return Ok(None);
		};
		Some(body)
	} else {
		None
	};

	let (parsed_misses, retained) = if miss_indices.is_empty() {
		(Vec::new(), HashMap::new())
	} else {
		parse_selected_files(
			args.root,
			collected,
			Some(&miss_indices),
			mounts,
			args.options,
			args.retain_consumers,
		)?
	};

	// Pass 2: decode only the reused files from Section 2 and merge with
	// parsed misses in sorted `rel_key` order.
	let mut miss_iter = parsed_misses.into_iter();
	let mut next_entries = Vec::with_capacity(total_files);
	let mut decode_ok = true;
	let mut h_idx = 0usize;

	for file in &mut *collected {
		while h_idx < loaded.headers.len()
			&& loaded.headers[h_idx].rel_key.as_str() < file.rel_key.as_str()
		{
			h_idx += 1;
		}
		if h_idx < loaded.headers.len()
			&& loaded.headers[h_idx].rel_key.as_str() == file.rel_key.as_str()
		{
			let header = &loaded.headers[h_idx];
			h_idx += 1;
			if header.fingerprint == file.fingerprint {
				let Some(data) = body
					.as_ref()
					.and_then(|decoded| decoded.decode_entry_data(header, args.root))
				else {
					decode_ok = false;
					break;
				};
				next_entries.push(CachedFileEntry {
					rel_key: std::mem::take(&mut file.rel_key),
					fingerprint: file.fingerprint,
					data,
				});
				continue;
			}
		}
		let data = miss_iter
			.next()
			.unwrap_or_else(|| panic!("missing parsed result for cache miss"));
		next_entries.push(CachedFileEntry {
			rel_key: std::mem::take(&mut file.rel_key),
			fingerprint: file.fingerprint,
			data,
		});
	}

	if !decode_ok {
		// Corrupt binary body: restore taken keys before falling back to cold scan.
		for file in collected {
			if file.rel_key.is_empty() {
				file.rel_key = index_cache::relative_file_key(args.root, &file.path);
			}
		}
		return Ok(None);
	}

	drop(body);

	finalize_scanned_entries(
		args,
		next_entries,
		Some(loaded.manifest),
		true,
		(reused_file_count, reparsed_file_count),
		retained,
	)
	.map(Some)
}

fn scan_project_with_options_core(args: &ScanCoreArgs<'_>) -> MdtResult<Option<CoreScanResult>> {
	let (mut collected, mounts) = collect_sorted_fingerprints(args.root, args.options)?;
	let total_files = collected.len();
	let (loaded_cache, manifest_existed) =
		index_cache::load_headers(args.root, args.key_hex, args.key_hash);

	if let Some(mut loaded) = loaded_cache {
		if is_full_cache_hit(&loaded.headers, &collected) {
			if let Some(expected_sig) = args.expected_clean_sig {
				if loaded.manifest.clean_check_sig.as_deref() == Some(expected_sig) {
					loaded
						.manifest
						.telemetry
						.record_scan(true, total_files, 0, total_files);
					let _ = index_cache::save_manifest_only(args.root, &loaded.manifest);
					return Ok(None);
				}
			}

			if let Some(body) = loaded.decode_body() {
				if let Some(project_result) =
					body.decode_all_into_project(&loaded.headers, args.root)
				{
					let mut project = project_result?;
					add_unused_provider_diagnostics(
						args.root,
						&project.providers,
						&project.consumers,
						&mut project.diagnostics,
					);

					let hash_verify = args.options.cache_verify_hash;
					let (inspection, cache_state) = match args.cache_write {
						CacheWriteMode::Eager => {
							loaded.manifest.telemetry.record_scan(
								true,
								total_files,
								0,
								total_files,
							);
							if index_cache::save_manifest_only(args.root, &loaded.manifest) {
								let inspection = inspection_from_manifest(
									args.root,
									&loaded.manifest,
									args.key_hex,
									hash_verify,
								);
								(
									inspection,
									Some(CoreCacheState::SavedManifest(loaded.manifest)),
								)
							} else {
								let inspection = inspect_project_cache_with_key(
									args.root,
									hash_verify,
									args.key_hex,
								);
								(inspection, None)
							}
						}
						CacheWriteMode::Deferred => {
							loaded.manifest.telemetry.record_scan(
								true,
								total_files,
								0,
								total_files,
							);
							let inspection = inspection_from_manifest(
								args.root,
								&loaded.manifest,
								args.key_hex,
								hash_verify,
							);
							(
								inspection,
								Some(CoreCacheState::DeferredManifest(loaded.manifest)),
							)
						}
						CacheWriteMode::Skip => {
							let inspection = inspection_from_manifest(
								args.root,
								&loaded.manifest,
								args.key_hex,
								hash_verify,
							);
							(inspection, None)
						}
					};

					return Ok(Some(((project, inspection, HashMap::new()), cache_state)));
				}
			}
		} else if let Some(result) = try_incremental_reuse(args, loaded, &mut collected, &mounts)? {
			return Ok(Some(result));
		}
	}

	// Cold scan: no compatible cache exists (or cached binary body was corrupt).
	let (parsed, retained) = parse_selected_files(
		args.root,
		&collected,
		None,
		&mounts,
		args.options,
		args.retain_consumers,
	)?;
	let mut next_entries = Vec::with_capacity(total_files);
	for (entry, data) in collected.into_iter().zip(parsed) {
		next_entries.push(CachedFileEntry {
			rel_key: entry.rel_key,
			fingerprint: entry.fingerprint,
			data,
		});
	}

	finalize_scanned_entries(
		args,
		next_entries,
		None,
		manifest_existed,
		(0, total_files),
		retained,
	)
	.map(Some)
}

fn scan_project_with_options_inner(
	root: &Path,
	options: &ScanOptions,
	write_cache: bool,
	retain_consumers: bool,
) -> MdtResult<OptionsScanResult> {
	let (key_hash, key_hex) = build_project_cache_key_parts(root, options);
	let args = ScanCoreArgs {
		root,
		options,
		key_hash,
		key_hex: &key_hex,
		cache_write: if write_cache {
			CacheWriteMode::Eager
		} else {
			CacheWriteMode::Skip
		},
		retain_consumers,
		expected_clean_sig: None,
	};
	match scan_project_with_options_core(&args)? {
		Some((result, _cache_state)) => Ok(result),
		None => unreachable!("clean-check fast path requires an expected signature"),
	}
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

type CollectedProjectFiles = (Vec<WalkedFile>, Vec<ResolvedMount>);

struct ExtraWalkContext<'a> {
	root: &'a Path,
	exclude: &'a Gitignore,
	base_ignores: &'a IgnoreRoot,
	use_gitignore: bool,
	root_visited_dirs: &'a HashSet<VisitedDirKey>,
}

#[cold]
#[inline(never)]
fn templates_path_error(path: &Path) -> MdtError {
	MdtError::TemplatesPath {
		path: path.display().to_string(),
	}
}

#[cold]
#[inline(never)]
fn walk_extra_template_dirs(
	ctx: &ExtraWalkContext<'_>,
	template_paths: &[PathBuf],
	resolved_template_dirs: Vec<PathBuf>,
	root_walked_tracked: &[bool],
	files: &mut Vec<WalkedFile>,
	saw_symlink: &mut bool,
) -> MdtResult<()> {
	for (idx, (template_dir, dir)) in template_paths
		.iter()
		.zip(resolved_template_dirs)
		.enumerate()
	{
		// Already confirmed as an existing directory and traversed with the
		// exact same root ignore rules during the root walk; skip both the
		// redundant `statx` and the second walk.
		if root_walked_tracked.get(idx).copied().unwrap_or(false) {
			continue;
		}

		let dir_meta = match std::fs::metadata(&dir) {
			Ok(meta) if meta.is_dir() => meta,
			_ => return Err(templates_path_error(template_dir)),
		};

		// Secondary fallback (e.g. symlinked directory or non-normalized root)
		// for direct children of `root` already traversed during the root walk.
		if dir.parent() == Some(ctx.root)
			&& ctx
				.root_visited_dirs
				.contains(&visited_dir_key(&dir, &dir_meta))
		{
			continue;
		}

		let walk_config = WalkConfig {
			exclude: ctx.exclude,
			use_gitignore: ctx.use_gitignore,
			nested_gitignore: ctx.base_ignores.nested,
			accept: FileAcceptMode::TemplateOnly,
			include_root: None,
			tracked_dirs: &[],
			root_ignores: None,
		};
		let outcome = walk_tree(
			dir,
			dir_meta,
			ctx.base_ignores.chain.clone(),
			&walk_config,
			files,
		)?;
		*saw_symlink |= outcome.saw_symlink;
	}
	Ok(())
}

#[cold]
#[inline(never)]
fn collect_template_namespaces(
	ctx: &ExtraWalkContext<'_>,
	options: &ScanOptions,
	files: &mut Vec<WalkedFile>,
	saw_symlink: &mut bool,
) -> MdtResult<Vec<ResolvedMount>> {
	let mut mounts = Vec::with_capacity(options.template_namespaces.len());
	let materialized_remotes = materialize_remote_namespaces(
		ctx.root,
		&options.template_namespaces,
		options.remote_options,
	)?;

	for (namespace, source) in &options.template_namespaces {
		let (target, meta, origin) = if let Some(local_path) = source.local_path() {
			let target = normalize_lexically(&ctx.root.join(local_path));
			let Ok(meta) = std::fs::metadata(&target) else {
				return Err(MdtError::TemplateNamespacePath {
					namespace: namespace.clone(),
					path: local_path.display().to_string(),
					reason: "path does not exist".to_string(),
				});
			};
			if !(meta.is_dir() || (meta.is_file() && is_template_file(&target))) {
				return Err(MdtError::TemplateNamespacePath {
					namespace: namespace.clone(),
					path: local_path.display().to_string(),
					reason: "path must be a directory or a `*.t.md` file".to_string(),
				});
			}
			let origin = if target.starts_with(ctx.root) {
				TemplateOrigin::Local
			} else {
				TemplateOrigin::External
			};
			(target, meta, origin)
		} else if let Some(remote) = materialized_remotes.get(namespace) {
			let target = normalize_lexically(&remote.scan_path);
			let meta = std::fs::metadata(&target).map_err(|err| {
				MdtError::RemoteTemplate {
					namespace: namespace.clone(),
					location: source.display_location(),
					reason: format!("cached template path is unreadable: {err}"),
				}
			})?;
			(target, meta, TemplateOrigin::Remote)
		} else {
			continue;
		};

		let is_file = meta.is_file();
		mounts.push(ResolvedMount {
			namespace: namespace.clone(),
			target: target.clone(),
			is_file,
			origin,
		});

		if is_file {
			let is_symlink = std::fs::symlink_metadata(&target)
				.is_ok_and(|link_meta| link_meta.file_type().is_symlink());
			if is_symlink {
				*saw_symlink = true;
			}
			files.push(WalkedFile {
				path: target,
				metadata: meta,
				is_symlink,
			});
			continue;
		}

		// Skip re-walking local directories already traversed by the root walk.
		if origin == TemplateOrigin::Local
			&& ctx
				.root_visited_dirs
				.contains(&visited_dir_key(&target, &meta))
		{
			continue;
		}

		if origin == TemplateOrigin::Remote {
			// Remote checkouts live under `.mdt/cache/templates/`, which
			// is typically gitignored by the consuming project. Walk them
			// with clean ignore rules so `.mdt/` in `.gitignore` never
			// suppresses cached remote providers.
			let empty_exclude = GitignoreBuilder::new(&target).build();
			let walk_config = WalkConfig {
				exclude: &empty_exclude,
				use_gitignore: false,
				nested_gitignore: false,
				accept: FileAcceptMode::TemplateOnly,
				include_root: None,
				tracked_dirs: &[],
				root_ignores: None,
			};
			let outcome = walk_tree(target, meta, None, &walk_config, files)?;
			*saw_symlink |= outcome.saw_symlink;
		} else {
			let walk_config = WalkConfig {
				exclude: ctx.exclude,
				use_gitignore: ctx.use_gitignore,
				nested_gitignore: ctx.base_ignores.nested,
				accept: FileAcceptMode::TemplateOnly,
				include_root: None,
				tracked_dirs: &[],
				root_ignores: None,
			};
			let outcome = walk_tree(
				target,
				meta,
				ctx.base_ignores.chain.clone(),
				&walk_config,
				files,
			)?;
			*saw_symlink |= outcome.saw_symlink;
		}
	}

	// Sort mounts longest-path-first so more specific nested mounts take
	// precedence over parent mounts (e.g. `.templates/cli` over `.templates`).
	crate::sort::sort_slice_by(&mut mounts, |a, b| {
		b.target
			.as_os_str()
			.len()
			.cmp(&a.target.as_os_str().len())
			.then_with(|| a.namespace.cmp(&b.namespace))
	});

	Ok(mounts)
}

#[cold]
#[inline(never)]
fn dedup_symlinked_files(files: &mut Vec<WalkedFile>) {
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt;

		let mut seen_inodes: HashSet<(u64, u64)> = HashSet::with_capacity(files.len());
		files.retain(|file| seen_inodes.insert((file.metadata.dev(), file.metadata.ino())));
	}
	#[cfg(not(unix))]
	{
		let mut canonical_files = HashSet::with_capacity(files.len());
		files.retain(|file| {
			canonical_files.insert(
				file.path
					.canonicalize()
					.unwrap_or_else(|_| file.path.clone()),
			)
		});
	}
}

#[inline]
fn strip_root_bytes<'a>(
	path: &'a Path,
	root_bytes: &[u8],
	root_ends_sep: bool,
) -> Option<&'a [u8]> {
	let bytes = path.as_os_str().as_encoded_bytes();
	if !bytes.starts_with(root_bytes) {
		return None;
	}
	if root_ends_sep {
		Some(&bytes[root_bytes.len()..])
	} else if bytes
		.get(root_bytes.len())
		.is_some_and(|&b| b == b'/' || b == b'\\')
	{
		Some(&bytes[root_bytes.len() + 1..])
	} else {
		None
	}
}

/// Collect every file the scan should parse: markdown and supported source
/// files, `*.t.md` files from `[templates] paths` and `[templates.namespaces]`
/// (local, external, and remote), and files matching `[include] patterns`.
/// Each file appears once, even when reachable through several symlinks, and
/// is paired with its [`Metadata`] so fingerprinting avoids a second `stat`
/// syscall per file.
fn collect_project_files(root: &Path, options: &ScanOptions) -> MdtResult<CollectedProjectFiles> {
	let exclude = build_exclude_matcher(root, &options.exclude_patterns)?;
	let use_gitignore = !options.disable_gitignore;
	let base_ignores = IgnoreRoot::for_root(root, use_gitignore);
	let mut files = Vec::new();
	let mut saw_symlink = false;
	let mut root_visited_dirs = HashSet::new();
	let mut root_walked_tracked = Vec::new();

	// Pre-normalize `[templates] paths` so the root walk can mark any
	// in-project template directory (such as `.templates`) as already walked
	// without issuing a redundant `statx` or second `walk_tree` pass.
	let resolved_template_dirs: Vec<PathBuf> = options
		.template_paths
		.iter()
		.map(|template_dir| normalize_lexically(&root.join(template_dir)))
		.collect();

	let include_root = (!options.include_set.is_empty()).then_some((root, &options.include_set));

	if let Ok(root_meta) = std::fs::metadata(root) {
		if root_meta.is_dir() {
			let walk_config = WalkConfig {
				exclude: &exclude,
				use_gitignore,
				nested_gitignore: base_ignores.nested,
				accept: FileAcceptMode::Scannable,
				include_root,
				tracked_dirs: &resolved_template_dirs,
				root_ignores: base_ignores.chain.as_ref(),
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
			root_walked_tracked = outcome.walked_tracked;
		}
	}

	let root_file_count = files.len();
	let extra_ctx = ExtraWalkContext {
		root,
		exclude: &exclude,
		base_ignores: &base_ignores,
		use_gitignore,
		root_visited_dirs: &root_visited_dirs,
	};

	if (0..options.template_paths.len())
		.any(|idx| !root_walked_tracked.get(idx).copied().unwrap_or(false))
	{
		walk_extra_template_dirs(
			&extra_ctx,
			&options.template_paths,
			resolved_template_dirs,
			&root_walked_tracked,
			&mut files,
			&mut saw_symlink,
		)?;
	}

	let mounts = if options.template_namespaces.is_empty() {
		Vec::new()
	} else {
		collect_template_namespaces(&extra_ctx, options, &mut files, &mut saw_symlink)?
	};

	let used_extra_walks = files.len() > root_file_count;

	// Sort comparing only the suffix after `root` to avoid re-comparing the
	// shared root prefix on every comparison. Only deduplicate by path when
	// extra walks (`[templates] paths` / namespaces) appended entries, and only
	// deduplicate by inode/canonical path when a walk encountered a symlink.
	let root_bytes = root.as_os_str().as_encoded_bytes();
	let root_ends_sep = root_bytes.last().is_some_and(|&b| b == b'/' || b == b'\\');
	crate::sort::sort_slice_by(&mut files, |a, b| {
		let ka = strip_root_bytes(&a.path, root_bytes, root_ends_sep)
			.unwrap_or_else(|| a.path.as_os_str().as_encoded_bytes());
		let kb = strip_root_bytes(&b.path, root_bytes, root_ends_sep)
			.unwrap_or_else(|| b.path.as_os_str().as_encoded_bytes());
		ka.cmp(kb)
	});
	if used_extra_walks {
		files.dedup_by(|a, b| a.path == b.path);
	}

	if saw_symlink {
		dedup_symlinked_files(&mut files);
	}

	Ok((files, mounts))
}

/// Persistent linked list of active `.gitignore` matchers from innermost to
/// outermost so parallel directory walks share parent rules via `Arc::clone`
/// in O(1) without cloning any matcher tables.
struct IgnoreChain {
	matcher: Gitignore,
	parent: Option<Arc<IgnoreChain>>,
}

impl IgnoreChain {
	fn push_file(parent: Option<Arc<Self>>, dir: &Path, file: &Path) -> Option<Arc<Self>> {
		let Ok(content) = std::fs::read_to_string(file) else {
			return parent;
		};

		let mut builder = GitignoreBuilder::new(dir);
		let mut has_rules = false;
		for line in content.lines() {
			let trimmed = line
				.strip_suffix('\r')
				.unwrap_or(line)
				.trim_end_matches(' ');
			if trimmed.is_empty() || trimmed.starts_with('#') {
				continue;
			}
			// A malformed line only disables that line, as in git.
			if builder.add_line(line).is_ok() {
				has_rules = true;
			}
		}

		if !has_rules {
			return parent;
		}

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

#[derive(Clone, Copy)]
enum FileAcceptMode {
	Scannable,
	TemplateOnly,
}

struct WalkConfig<'a> {
	exclude: &'a Gitignore,
	use_gitignore: bool,
	nested_gitignore: bool,
	accept: FileAcceptMode,
	include_root: Option<(&'a Path, &'a GlobSet)>,
	tracked_dirs: &'a [PathBuf],
	root_ignores: Option<&'a Arc<IgnoreChain>>,
}

impl WalkConfig<'_> {
	/// Fast pre-`PathBuf` filter on a regular file's `OsStr` name.
	///
	/// Returns `Some(true)` if definitely accepted, `Some(false)` if definitely
	/// rejected (skipping `entry.path()` allocation), or `None` when an
	/// `[include] patterns` glob check against the relative path is required.
	#[inline]
	fn pre_accept_file_name(&self, name: &OsStr) -> Option<bool> {
		let path = Path::new(name);
		match self.accept {
			FileAcceptMode::Scannable => {
				if is_scannable_file(path) {
					Some(true)
				} else if self.include_root.is_none() {
					Some(false)
				} else {
					None
				}
			}
			FileAcceptMode::TemplateOnly => Some(is_template_file(path)),
		}
	}

	#[inline]
	fn accepts_path(&self, path: &Path) -> bool {
		match self.accept {
			FileAcceptMode::Scannable => {
				is_scannable_file(path)
					|| self.include_root.is_some_and(|(root, include_set)| {
						path.strip_prefix(root)
							.is_ok_and(|relative| include_set.is_match(relative))
					})
			}
			FileAcceptMode::TemplateOnly => is_template_file(path),
		}
	}
}

#[inline]
fn same_ignore_chain(a: Option<&Arc<IgnoreChain>>, b: Option<&Arc<IgnoreChain>>) -> bool {
	match (a, b) {
		(None, None) => true,
		(Some(lhs), Some(rhs)) => Arc::ptr_eq(lhs, rhs),
		_ => false,
	}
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
	walked_tracked: Vec<bool>,
}

struct SharedWalkState {
	visited_dirs: Mutex<HashSet<VisitedDirKey>>,
	saw_symlink: AtomicBool,
	walked_tracked: Vec<AtomicBool>,
	error: Mutex<Option<MdtError>>,
	aborted: AtomicBool,
}

struct WorkQueue {
	tasks: Vec<DirTask>,
	active: usize,
}

/// Cached worker cap so `available_parallelism()` doesn't re-read Linux cgroup
/// quota files on every directory walk or parse batch.
pub(crate) fn cached_parallelism() -> usize {
	static PARALLELISM: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
	*PARALLELISM.get_or_init(|| {
		std::thread::available_parallelism()
			.map_or(1, std::num::NonZeroUsize::get)
			.min(8)
	})
}

/// Walk a directory tree using mdt's scanning rules (hidden dirs except
/// `.templates`, `node_modules`, and `target` skipped; gitignore and `[exclude]`
/// applied; sub-projects with their own mdt config skipped; cycle-safe via
/// `(dev, ino)`).
///
/// Small and medium trees stay completely single-threaded (avoiding OS thread
/// spawn, `available_parallelism` cgroup queries, and condvar synchronization
/// overhead). Once traversal discovers a wide pending directory frontier on a
/// multi-core machine, remaining directories fan out across cores with the
/// calling thread participating as worker 0.
fn walk_tree(
	root_dir: PathBuf,
	root_meta: Metadata,
	root_ignores: Option<Arc<IgnoreChain>>,
	config: &WalkConfig<'_>,
	files: &mut Vec<WalkedFile>,
) -> MdtResult<WalkOutcome> {
	const INLINE_DIR_LIMIT: usize = 4;
	const PARALLEL_MIN_PENDING: usize = 24;

	let shared = SharedWalkState {
		visited_dirs: Mutex::new(HashSet::new()),
		saw_symlink: AtomicBool::new(false),
		walked_tracked: (0..config.tracked_dirs.len())
			.map(|_| AtomicBool::new(false))
			.collect(),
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

	// Walk shallow trees inline without touching thread-spawning or condvar
	// state, only fanning out when a genuinely wide directory tree appears.
	let mut walked_inline = 1usize;
	while !pending.is_empty()
		&& pending.len() < PARALLEL_MIN_PENDING
		&& walked_inline < INLINE_DIR_LIMIT
	{
		if let Some(task) = pending.pop() {
			walk_single_dir(task, config, &shared, files, &mut pending)?;
			walked_inline += 1;
		}
	}

	let worker_count = if pending.len() >= PARALLEL_MIN_PENDING {
		let max_parallel = cached_parallelism().saturating_sub(1);
		if max_parallel <= 1 {
			1
		} else {
			(pending.len() / 8).clamp(1, max_parallel)
		}
	} else {
		1
	};

	if worker_count <= 1 {
		while let Some(task) = pending.pop() {
			walk_single_dir(task, config, &shared, files, &mut pending)?;
		}
	} else {
		walk_tree_parallel(pending, worker_count, config, &shared, files)?;
	}

	Ok(WalkOutcome {
		saw_symlink: shared.saw_symlink.load(Ordering::Relaxed),
		visited_dirs: shared
			.visited_dirs
			.into_inner()
			.unwrap_or_else(std::sync::PoisonError::into_inner),
		walked_tracked: shared
			.walked_tracked
			.into_iter()
			.map(AtomicBool::into_inner)
			.collect(),
	})
}

#[inline(never)]
fn walk_tree_parallel(
	pending: Vec<DirTask>,
	worker_count: usize,
	config: &WalkConfig<'_>,
	shared: &SharedWalkState,
	files: &mut Vec<WalkedFile>,
) -> MdtResult<()> {
	let queue = Mutex::new(WorkQueue {
		tasks: pending,
		active: 0,
	});
	let cvar = Condvar::new();

	let run_worker = || -> Vec<WalkedFile> {
		let mut local_files = Vec::new();
		let mut local_subdirs = Vec::new();
		loop {
			let task = {
				let mut q = queue
					.lock()
					.unwrap_or_else(std::sync::PoisonError::into_inner);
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

			let res = walk_single_dir(task, config, shared, &mut local_files, &mut local_subdirs);

			let mut q = queue
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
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
				let added = local_subdirs.len();
				q.tasks.append(&mut local_subdirs);
				if added == 1 {
					cvar.notify_one();
				} else {
					cvar.notify_all();
				}
			} else if q.tasks.is_empty() && q.active == 0 {
				cvar.notify_all();
			}
		}
		local_files
	};

	std::thread::scope(|scope| {
		let handles: Vec<_> = (1..worker_count).map(|_| scope.spawn(run_worker)).collect();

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
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.take()
	{
		return Err(err);
	}
	Ok(())
}

#[inline]
fn is_path_ignored(
	ignores: Option<&Arc<IgnoreChain>>,
	exclude: &Gitignore,
	path: &Path,
	is_dir: bool,
) -> bool {
	IgnoreChain::is_ignored(ignores, path, is_dir) || exclude.matched(path, is_dir).is_ignore()
}

#[cold]
#[inline(never)]
fn unvisit_dir(shared: &SharedWalkState, dir: &Path, meta: &Metadata) {
	let mut visited = shared
		.visited_dirs
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	visited.remove(&visited_dir_key(dir, meta));
}

#[cold]
#[inline(never)]
fn is_subproject_config_entry(entry: &std::fs::DirEntry, name: &str) -> bool {
	match name {
		"mdt.toml" | ".mdt.toml" => {
			match entry.file_type() {
				Ok(ft) if ft.is_file() => true,
				Ok(ft) if ft.is_symlink() => {
					std::fs::metadata(entry.path()).is_ok_and(|m| m.is_file())
				}
				Ok(_) => false,
				Err(_) => entry.path().is_file(),
			}
		}
		".config" => entry.path().join("mdt.toml").is_file(),
		_ => false,
	}
}

#[cold]
#[inline(never)]
fn handle_other_dir_entry(
	path: PathBuf,
	file_type: Option<std::fs::FileType>,
	ignores: Option<&Arc<IgnoreChain>>,
	config: &WalkConfig<'_>,
	shared: &SharedWalkState,
	out_files: &mut Vec<WalkedFile>,
	out_subdirs: &mut Vec<DirTask>,
) {
	let is_symlink = match file_type {
		Some(ft) => ft.is_symlink(),
		None => {
			std::fs::symlink_metadata(&path)
				.is_ok_and(|link_meta| link_meta.file_type().is_symlink())
		}
	};
	if is_symlink {
		shared.saw_symlink.store(true, Ordering::Relaxed);
	}
	let Ok(metadata) = std::fs::metadata(&path) else {
		return;
	};
	let is_dir = metadata.is_dir();

	if is_path_ignored(ignores, config.exclude, &path, is_dir) {
		return;
	}

	if is_dir {
		out_subdirs.push(DirTask {
			dir: path,
			meta: metadata,
			is_subdir: true,
			ignores: ignores.cloned(),
		});
	} else if metadata.is_file() && config.accepts_path(&path) {
		out_files.push(WalkedFile {
			path,
			metadata,
			is_symlink,
		});
	}
}

fn walk_single_dir(
	task: DirTask,
	config: &WalkConfig<'_>,
	shared: &SharedWalkState,
	out_files: &mut Vec<WalkedFile>,
	out_subdirs: &mut Vec<DirTask>,
) -> MdtResult<()> {
	let dir_key = visited_dir_key(&task.dir, &task.meta);
	{
		let mut visited = shared
			.visited_dirs
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		if !visited.insert(dir_key) {
			return Ok(());
		}
	}

	// Read directory entries once, inspecting names in memory to detect
	// sub-project configs (`mdt.toml`, `.mdt.toml`, `.config/mdt.toml`) and
	// nested `.gitignore` files without issuing extra `statx` calls per
	// directory, and rejecting non-scannable regular files before allocating
	// a `PathBuf` via `entry.path()`.
	let mut entries = Vec::new();
	let mut has_gitignore = false;
	let check_gitignore = task.is_subdir && config.use_gitignore && config.nested_gitignore;

	for entry in std::fs::read_dir(&task.dir)? {
		let entry = entry?;
		let file_name = entry.file_name();
		let name_str = file_name.to_str();

		if task.is_subdir
			&& name_str.is_some_and(|name| {
				matches!(name, "mdt.toml" | ".mdt.toml" | ".config")
					&& is_subproject_config_entry(&entry, name)
			}) {
			unvisit_dir(shared, &task.dir, &task.meta);
			return Ok(());
		}

		if check_gitignore && name_str == Some(".gitignore") {
			has_gitignore = true;
		}

		if name_str.is_some_and(is_ignored_directory_name) {
			continue;
		}

		let file_type = entry.file_type();
		let pre_accepted = match &file_type {
			Ok(ft) if ft.is_file() => {
				match config.pre_accept_file_name(&file_name) {
					Some(true) => true,
					Some(false) => continue,
					None => false,
				}
			}
			_ => false,
		};

		entries.push((entry, file_type, pre_accepted));
	}

	if !config.tracked_dirs.is_empty()
		&& same_ignore_chain(task.ignores.as_ref(), config.root_ignores)
	{
		for (idx, tracked) in config.tracked_dirs.iter().enumerate() {
			if *tracked == task.dir {
				shared.walked_tracked[idx].store(true, Ordering::Relaxed);
			}
		}
	}

	let ignores = if has_gitignore {
		IgnoreChain::push_file(task.ignores, &task.dir, &task.dir.join(".gitignore"))
	} else {
		task.ignores
	};

	for (entry, file_type, pre_accepted) in entries {
		let path = entry.path();

		match file_type {
			Ok(ft) if ft.is_file() => {
				// Reject non-scannable regular files before touching
				// ignore rules or issuing a `statx` syscall.
				if !pre_accepted && !config.accepts_path(&path) {
					continue;
				}
				if is_path_ignored(ignores.as_ref(), config.exclude, &path, false) {
					continue;
				}
				if let Ok(metadata) = entry.metadata() {
					out_files.push(WalkedFile {
						path,
						metadata,
						is_symlink: false,
					});
				}
			}
			Ok(ft) if ft.is_dir() => {
				if is_path_ignored(ignores.as_ref(), config.exclude, &path, true) {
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
				handle_other_dir_entry(
					path,
					other.ok(),
					ignores.as_ref(),
					config,
					shared,
					out_files,
					out_subdirs,
				);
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

	crate::mdt_debug!("found missing providers missing={}", missing.len());
	missing
}

/// Compute the Levenshtein edit distance between two strings (by Unicode
/// scalar value).
pub fn levenshtein_distance(a: &str, b: &str) -> usize {
	if a == b {
		return 0;
	}

	let a_len = a.chars().count();
	let b_len = b.chars().count();

	if a_len == 0 {
		return b_len;
	}

	if b_len == 0 {
		return a_len;
	}

	let (a, b, b_len) = if a_len < b_len {
		(b, a, a_len)
	} else {
		(a, b, b_len)
	};

	const STACK_MAX: usize = 64;
	if b_len <= STACK_MAX {
		let mut stack_row = [0usize; STACK_MAX + 1];
		levenshtein_with_row(a, b, &mut stack_row[..=b_len])
	} else {
		let mut heap_row = vec![0usize; b_len + 1];
		levenshtein_with_row(a, b, &mut heap_row)
	}
}

fn levenshtein_with_row(a: &str, b: &str, row: &mut [usize]) -> usize {
	for (j, slot) in row.iter_mut().enumerate() {
		*slot = j;
	}

	for (i, a_char) in a.chars().enumerate() {
		let mut prev_diag = row[0];
		row[0] = i + 1;

		for (j, b_char) in b.chars().enumerate() {
			let old_above = row[j + 1];
			let cost = usize::from(a_char != b_char);
			row[j + 1] = (old_above + 1).min(row[j] + 1).min(prev_diag + cost);
			prev_diag = old_above;
		}
	}

	row[row.len() - 1]
}

/// Suggest up to three similar provider names for a missing consumer reference.
///
/// Matches exact leaf names first (for example `{=install}` when `cli.install`
/// and `lsp.install` exist), then close full-name and leaf-name spellings.
pub fn suggest_similar_provider_names<'a>(
	name: &str,
	provider_names: impl IntoIterator<Item = &'a str>,
) -> Vec<&'a str> {
	let mut iter = provider_names.into_iter();
	suggest_similar_inner(name, &mut iter)
}

#[cold]
#[inline(never)]
fn suggest_similar_inner<'a>(
	name: &str,
	provider_names: &mut dyn Iterator<Item = &'a str>,
) -> Vec<&'a str> {
	let max_distance = (name.chars().count() / 2).max(2);
	let query_leaf = split_qualified_name(name).1;
	let mut candidates: Vec<(&'a str, usize, usize)> = provider_names
		.filter_map(|provider_name| {
			if provider_name == name {
				return None;
			}
			let full_distance = levenshtein_distance(name, provider_name);
			let provider_leaf = split_qualified_name(provider_name).1;
			if provider_leaf == query_leaf {
				return Some((provider_name, 0, full_distance));
			}
			let leaf_distance = levenshtein_distance(query_leaf, provider_leaf);
			let best = full_distance.min(leaf_distance);
			if best <= max_distance && best > 0 {
				Some((provider_name, best, full_distance))
			} else {
				None
			}
		})
		.collect();
	crate::sort::sort_slice_by(&mut candidates, |a, b| {
		a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)).then_with(|| {
			if a.1 == 0 {
				a.0.cmp(b.0)
			} else {
				std::cmp::Ordering::Equal
			}
		})
	});
	candidates.truncate(3);
	candidates
		.into_iter()
		.map(|(provider_name, ..)| provider_name)
		.collect()
}

/// Validate that all consumer blocks have matching providers.
pub fn validate_project(project: &Project) -> MdtResult<()> {
	let missing = find_missing_providers(project);

	if let Some(name) = missing.into_iter().next() {
		return Err(MdtError::MissingProvider(name));
	}

	crate::mdt_debug!("project validation passed");
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn scan_project_for_update_retains_local_consumers_without_writing_cache() -> MdtResult<()> {
		let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
		let templates_dir = tmp.path().join(".templates");
		std::fs::create_dir_all(&templates_dir).unwrap_or_else(|e| panic!("mkdir: {e}"));
		let template_path = templates_dir.join("greeting.t.md");
		let readme_path = tmp.path().join("README.md");
		let plain_path = tmp.path().join("notes.md");

		std::fs::write(
			&template_path,
			concat!(
				"<!-- {",
				"@greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n"
			),
		)
		.unwrap_or_else(|e| panic!("write template: {e}"));
		let readme_raw = "<!-- {=greeting} -->

Hello from mdt!

<!-- {/greeting} -->\n";
		std::fs::write(&readme_path, readme_raw).unwrap_or_else(|e| panic!("write readme: {e}"));
		std::fs::write(&plain_path, "# Just plain markdown\n")
			.unwrap_or_else(|e| panic!("write plain: {e}"));

		let (ctx, retained) = scan_project_for_update(tmp.path(), RemoteFetchOptions::default())?;
		assert_eq!(ctx.project.providers.len(), 1);
		assert_eq!(ctx.project.consumers.len(), 1);
		assert!(
			!index_cache::cache_path(tmp.path()).exists(),
			"scan_project_for_update must not write index cache"
		);
		assert!(
			!retained.contains_key(&template_path),
			"pure template file must not be retained"
		);
		assert!(
			!retained.contains_key(&plain_path),
			"tag-free file must not be retained"
		);

		let retained_readme = retained
			.get(&readme_path)
			.unwrap_or_else(|| panic!("expected README.md to be retained"));
		assert_eq!(retained_readme.content, readme_raw);
		assert!(!retained_readme.is_symlink);
		#[cfg(unix)]
		assert!(retained_readme.mode.is_some());

		Ok(())
	}

	#[test]
	fn read_file_bytes_handles_small_and_large_files_with_reused_scratch() {
		let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
		let small_path = tmp.path().join("small.md");
		let large_a_path = tmp.path().join("large_a.md");
		let large_b_path = tmp.path().join("large_b.md");

		let small_content = "hello world";
		let first_large_content = "a".repeat(26_000);
		let second_large_content = "b".repeat(12_000);

		std::fs::write(&small_path, small_content).unwrap_or_else(|e| panic!("write small: {e}"));
		std::fs::write(&large_a_path, &first_large_content)
			.unwrap_or_else(|e| panic!("write large_a: {e}"));
		std::fs::write(&large_b_path, &second_large_content)
			.unwrap_or_else(|e| panic!("write large_b: {e}"));

		let mut stack_buf = [0u8; STACK_READ_BUF_LEN];
		let mut scratch = Vec::new();

		let got_small = read_file_bytes(
			&small_path,
			small_content.len() as u64,
			&mut stack_buf,
			&mut scratch,
		)
		.unwrap_or_else(|e| panic!("read small: {e}"));
		assert_eq!(got_small, small_content.as_bytes());
		assert_eq!(scratch.capacity(), 0, "small file must stay on stack");

		let got_a = read_file_bytes(
			&large_a_path,
			first_large_content.len() as u64,
			&mut stack_buf,
			&mut scratch,
		)
		.unwrap_or_else(|e| panic!("read large_a: {e}"));
		assert_eq!(got_a, first_large_content.as_bytes());

		let got_b = read_file_bytes(
			&large_b_path,
			second_large_content.len() as u64,
			&mut stack_buf,
			&mut scratch,
		)
		.unwrap_or_else(|e| panic!("read large_b: {e}"));
		assert_eq!(got_b, second_large_content.as_bytes());
	}

	#[test]
	fn scan_project_for_check_clean_hit_incremental_reuse_and_invalidation() -> MdtResult<()> {
		let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
		let templates_dir = tmp.path().join(".templates");
		std::fs::create_dir_all(&templates_dir).unwrap_or_else(|e| panic!("mkdir: {e}"));
		let config_path = tmp.path().join("mdt.toml");
		let data_path = tmp.path().join("pkg.json");
		let template_path = templates_dir.join("ver.t.md");
		let readme_path = tmp.path().join("README.md");
		let docs_path = tmp.path().join("DOCS.md");

		std::fs::write(
			&config_path,
			"[data]\npkg = \"pkg.json\"\n\n[templates]\npaths = [\".templates\"]\n",
		)
		.unwrap_or_else(|e| panic!("write config: {e}"));
		std::fs::write(&data_path, r#"{"version":"1.0.0"}"#)
			.unwrap_or_else(|e| panic!("write data: {e}"));
		std::fs::write(
			&template_path,
			concat!(
				"<!-- {",
				"@ver} -->\n\n{{ pkg.version }}\n\n<!-- {/ver} -->\n",
			),
		)
		.unwrap_or_else(|e| panic!("write template: {e}"));
		std::fs::write(
			&readme_path,
			concat!("<!-- {", "=ver} -->\n\n1.0.0\n\n<!-- {/ver} -->\n"),
		)
		.unwrap_or_else(|e| panic!("write readme: {e}"));
		std::fs::write(&docs_path, "# Unchanged docs\n")
			.unwrap_or_else(|e| panic!("write docs: {e}"));

		let validation = ValidationOptions::default();
		let remote = RemoteFetchOptions::default();

		// 1. Cold scan -> Scanned with a pending clean-check stamp, then stamp it.
		let outcome = scan_project_for_check(tmp.path(), &validation, remote)?;
		let (ctx, sig) = match outcome {
			CheckScanOutcome::Scanned {
				context,
				clean_check_stamp,
			} => (context, clean_check_stamp),
			CheckScanOutcome::CleanHit => panic!("cold scan must not return CleanHit"),
		};
		assert!(sig.is_some());
		assert_eq!(ctx.project.providers.len(), 1);
		assert_eq!(ctx.project.consumers.len(), 1);
		assert_eq!(ctx.data["pkg"]["version"], "1.0.0");
		record_clean_check_sig(tmp.path(), &ctx, &validation, sig);

		// 2. Warm clean -> CleanHit with bumped full_project_hit telemetry.
		assert!(matches!(
			scan_project_for_check(tmp.path(), &validation, remote)?,
			CheckScanOutcome::CleanHit
		));
		let manifest = index_cache::load_manifest(tmp.path())
			.unwrap_or_else(|| panic!("expected manifest after CleanHit"));
		assert_eq!(manifest.telemetry.scan_count, 2);
		assert_eq!(manifest.telemetry.full_project_hit_count, 1);

		// 3. Edit 1 file -> single-walk incremental reuse (reused == N - 1, reparsed == 1).
		std::fs::write(&docs_path, "# Updated docs content\n")
			.unwrap_or_else(|e| panic!("update docs: {e}"));
		let outcome = scan_project_for_check(tmp.path(), &validation, remote)?;
		let (ctx, sig) = match outcome {
			CheckScanOutcome::Scanned {
				context,
				clean_check_stamp,
			} => (context, clean_check_stamp),
			CheckScanOutcome::CleanHit => panic!("edited file must invalidate CleanHit"),
		};
		let manifest = index_cache::load_manifest(tmp.path())
			.unwrap_or_else(|| panic!("expected manifest after incremental scan"));
		assert_eq!(manifest.telemetry.scan_count, 3);
		let last_scan = manifest
			.telemetry
			.last_scan
			.as_ref()
			.unwrap_or_else(|| panic!("expected last_scan telemetry"));
		assert!(!last_scan.full_project_hit);
		assert_eq!(last_scan.total_files, 3);
		assert_eq!(last_scan.reused_files, 2);
		assert_eq!(last_scan.reparsed_files, 1);

		record_clean_check_sig(tmp.path(), &ctx, &validation, sig);
		assert!(matches!(
			scan_project_for_check(tmp.path(), &validation, remote)?,
			CheckScanOutcome::CleanHit
		));

		// 4. Validation flag change -> invalidates CleanHit while reusing cached blocks.
		let other_validation = ValidationOptions {
			ignore_unused_blocks: true,
			..ValidationOptions::default()
		};
		assert!(matches!(
			scan_project_for_check(tmp.path(), &other_validation, remote)?,
			CheckScanOutcome::Scanned { .. }
		));

		// 5. [data] file change -> invalidates CleanHit and loads updated data.
		std::fs::write(&data_path, r#"{"version":"2.0.0-rc.1"}"#)
			.unwrap_or_else(|e| panic!("update data: {e}"));
		let outcome = scan_project_for_check(tmp.path(), &validation, remote)?;
		let (ctx, sig) = match outcome {
			CheckScanOutcome::Scanned {
				context,
				clean_check_stamp,
			} => (context, clean_check_stamp),
			CheckScanOutcome::CleanHit => panic!("changed [data] file must invalidate CleanHit"),
		};
		assert_eq!(ctx.data["pkg"]["version"], "2.0.0-rc.1");
		record_clean_check_sig(tmp.path(), &ctx, &validation, sig);
		assert!(matches!(
			scan_project_for_check(tmp.path(), &validation, remote)?,
			CheckScanOutcome::CleanHit
		));

		// 6. Config [padding] change -> invalidates CleanHit.
		std::fs::write(
			&config_path,
			"[data]\npkg = \"pkg.json\"\n\n[templates]\npaths = \
			 [\".templates\"]\n\n[padding]\nbefore = 1\n",
		)
		.unwrap_or_else(|e| panic!("update config: {e}"));
		assert!(matches!(
			scan_project_for_check(tmp.path(), &validation, remote)?,
			CheckScanOutcome::Scanned { .. }
		));

		// 7. Visible diagnostic (unused provider) must prevent stamping unless
		// silenced by `--ignore-unused-blocks`.
		std::fs::write(
			&template_path,
			concat!(
				"<!-- {",
				"@ver} -->\n\n{{ pkg.version }}\n\n<!-- {/ver} -->\n\n",
				"<!-- {",
				"@unused} -->\n\nUnused\n\n<!-- {/unused} -->\n",
			),
		)
		.unwrap_or_else(|e| panic!("update template: {e}"));
		let scan_for = |validation: &ValidationOptions| -> MdtResult<_> {
			match scan_project_for_check(tmp.path(), validation, remote)? {
				CheckScanOutcome::Scanned {
					context,
					clean_check_stamp,
				} => Ok((context, clean_check_stamp)),
				CheckScanOutcome::CleanHit => panic!("expected Scanned outcome"),
			}
		};
		let (ctx, stamp) = scan_for(&validation)?;
		assert!(stamp.is_some());
		record_clean_check_sig(tmp.path(), &ctx, &validation, stamp);
		// `scan_for` panics on `CleanHit`, proving the diagnostic blocked stamping.
		let (_, stamp) = scan_for(&validation)?;
		assert!(stamp.is_some(), "unstamped scan must still offer a stamp");

		let (ctx, stamp) = scan_for(&other_validation)?;
		record_clean_check_sig(tmp.path(), &ctx, &other_validation, stamp);
		assert!(matches!(
			scan_project_for_check(tmp.path(), &other_validation, remote)?,
			CheckScanOutcome::CleanHit
		));
		assert!(matches!(
			scan_project_for_check(tmp.path(), &validation, remote)?,
			CheckScanOutcome::Scanned { .. }
		));

		Ok(())
	}

	#[test]
	fn scan_project_for_update_checked_clean_hit_deferred_cache_and_lenient_safety() -> MdtResult<()>
	{
		let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
		let templates_dir = tmp.path().join(".templates");
		std::fs::create_dir_all(&templates_dir).unwrap_or_else(|e| panic!("mkdir: {e}"));
		let config_path = tmp.path().join("mdt.toml");
		let data_path = tmp.path().join("pkg.json");
		let template_path = templates_dir.join("main.t.md");
		let doc_path = tmp.path().join("README.md");

		std::fs::write(
			&config_path,
			"[data]\npkg = \"pkg.json\"\n\n[templates]\npaths = [\".templates\"]\n",
		)
		.unwrap_or_else(|e| panic!("write config: {e}"));
		std::fs::write(&data_path, r#"{"version":"1.0.0"}"#)
			.unwrap_or_else(|e| panic!("write data: {e}"));
		std::fs::write(
			&template_path,
			concat!(
				"<!-- {",
				"@ver} -->\n\n{{ pkg.version }}\n\n<!-- {/ver} -->\n"
			),
		)
		.unwrap_or_else(|e| panic!("write template: {e}"));
		std::fs::write(
			&doc_path,
			concat!("<!-- {", "=ver} -->\n\n1.0.0\n\n<!-- {/ver} -->\n"),
		)
		.unwrap_or_else(|e| panic!("write doc: {e}"));

		let validation = ValidationOptions::default();
		let remote = RemoteFetchOptions::default();

		// 1. Cold clean update skips eager cache writes, retains consumer contents,
		//    and returns a deferred stamp.
		let (ctx, retained, stamp) =
			match scan_project_for_update_checked(tmp.path(), &validation, remote, true)? {
				UpdateScanOutcome::Scanned {
					context,
					retained,
					clean_update_stamp,
				} => (*context, retained, clean_update_stamp),
				UpdateScanOutcome::CleanHit => panic!("cold update must not return CleanHit"),
			};
		assert!(
			!project_cache_path(tmp.path()).exists(),
			"update scan must not write cache before confirming no files change"
		);
		assert!(retained.contains_key(&doc_path));
		assert!(stamp.is_some());

		// 2. Recording a clean no-op update persists the cache and enables immediate
		//    CleanHit for both subsequent updates and checks.
		record_clean_update(tmp.path(), ctx, &validation, stamp);
		assert!(project_cache_path(tmp.path()).exists());
		assert!(matches!(
			scan_project_for_update_checked(tmp.path(), &validation, remote, true)?,
			UpdateScanOutcome::CleanHit
		));
		assert!(matches!(
			scan_project_for_check(tmp.path(), &validation, remote)?,
			CheckScanOutcome::CleanHit
		));

		// 3. Editing the consumer invalidates CleanHit.
		std::fs::write(
			&doc_path,
			concat!("<!-- {", "=ver} -->\n\nold\n\n<!-- {/ver} -->\n"),
		)
		.unwrap_or_else(|e| panic!("edit doc: {e}"));
		assert!(matches!(
			scan_project_for_update_checked(tmp.path(), &validation, remote, true)?,
			UpdateScanOutcome::Scanned { .. }
		));

		// 4. Lenient comparison: `mdt check` can pass and stamp `clean_check_sig`
		//    when whitespace differs, so `mdt update` MUST NOT take `CleanHit`.
		std::fs::write(
			&config_path,
			"[data]\npkg = \"pkg.json\"\n\n[templates]\npaths = \
			 [\".templates\"]\n\n[check]\ncomparison = \"lenient\"\n",
		)
		.unwrap_or_else(|e| panic!("write lenient config: {e}"));
		std::fs::write(
			&doc_path,
			concat!("<!-- {", "=ver} -->\n\n\n1.0.0   \n\n<!-- {/ver} -->\n"),
		)
		.unwrap_or_else(|e| panic!("write lenient doc: {e}"));
		let (check_ctx, check_stamp) =
			match scan_project_for_check(tmp.path(), &validation, remote)? {
				CheckScanOutcome::Scanned {
					context,
					clean_check_stamp,
				} => (context, clean_check_stamp),
				CheckScanOutcome::CleanHit => panic!("lenient config change must invalidate cache"),
			};
		let check_res = crate::check_project(&check_ctx)?;
		assert!(check_res.is_ok(), "lenient check should pass");
		record_clean_check_sig(tmp.path(), &check_ctx, &validation, check_stamp);
		assert!(matches!(
			scan_project_for_check(tmp.path(), &validation, remote)?,
			CheckScanOutcome::CleanHit
		));
		let update_outcome =
			scan_project_for_update_checked(tmp.path(), &validation, remote, true)?;
		match update_outcome {
			UpdateScanOutcome::Scanned {
				clean_update_stamp, ..
			} => {
				assert!(
					clean_update_stamp.is_none(),
					"lenient mode must not produce a clean update stamp"
				);
			}
			UpdateScanOutcome::CleanHit => {
				panic!("lenient mode must never short-circuit mdt update")
			}
		}

		// 5. Orphan consumers must block clean update stamping under strict mode.
		std::fs::write(
			&config_path,
			"[data]\npkg = \"pkg.json\"\n\n[templates]\npaths = [\".templates\"]\n",
		)
		.unwrap_or_else(|e| panic!("restore strict config: {e}"));
		std::fs::write(
			&doc_path,
			concat!(
				"<!-- {",
				"=ver} -->\n\n1.0.0\n\n<!-- {/ver} -->\n",
				"<!-- {",
				"=missing} -->\n\n<!-- {/missing} -->\n",
			),
		)
		.unwrap_or_else(|e| panic!("write orphan doc: {e}"));
		let (ctx, stamp) =
			match scan_project_for_update_checked(tmp.path(), &validation, remote, true)? {
				UpdateScanOutcome::Scanned {
					context,
					clean_update_stamp,
					..
				} => (*context, clean_update_stamp),
				UpdateScanOutcome::CleanHit => panic!("orphan edit must invalidate CleanHit"),
			};
		record_clean_update(tmp.path(), ctx, &validation, stamp);
		assert!(matches!(
			scan_project_for_update_checked(tmp.path(), &validation, remote, true)?,
			UpdateScanOutcome::Scanned { .. }
		));

		Ok(())
	}
}
