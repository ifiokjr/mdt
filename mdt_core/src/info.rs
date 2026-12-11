//! Project inspection shared by `mdt info` and the MCP `mdt_info` tool.
//!
//! [`info_report`] gathers everything `mdt info` shows: the resolved project
//! root and config, block counts, data namespaces, template directories and
//! files, diagnostic totals, and cache state. Rendering the report — styled
//! text or JSON — stays with the CLI; this module builds the data.

use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;

use crate::MdtConfig;
use crate::MdtError;
use crate::doctor::count_orphan_consumers;
use crate::doctor::count_unused_providers;
use crate::doctor::display_path;
use crate::doctor::ratio_percent_string;
use crate::project::ScanOptions;
use crate::project::ValidationOptions;
use crate::project::find_missing_providers;
use crate::project::inspect_project_cache;
use crate::project::relative_display_path;
use crate::project::scan_project_with_options;
use crate::remote::RemoteFetchOptions;
use crate::remote::inspect_remote_namespace;

/// The config facts `mdt info` summarizes: where it was found, its data
/// namespaces, its configured template directories, and its template namespaces.
#[derive(Debug, Default)]
pub struct ConfigSummary {
	pub path: Option<PathBuf>,
	pub data_sources: Vec<DataSourceSummary>,
	pub template_dirs: Vec<PathBuf>,
	pub template_namespaces: Vec<TemplateNamespaceSummary>,
}

/// One `[templates.namespaces]` entry as `mdt info` describes it.
#[derive(Debug, Clone)]
pub struct TemplateNamespaceSummary {
	pub namespace: String,
	pub kind: String,
	pub location: String,
	pub cached: Option<bool>,
	pub resolved_rev: Option<String>,
	pub sha256: Option<String>,
}

/// One `[data]` namespace as `mdt info` describes it.
#[derive(Debug)]
pub struct DataSourceSummary {
	pub namespace: String,
	pub location: String,
	pub kind: String,
	pub format: String,
	pub explicit_format: bool,
}

/// A data source's effective format and whether it was set explicitly.
pub fn data_source_format(source: &crate::DataSource) -> (String, bool) {
	if let Some(explicit) = source
		.format()
		.map(str::trim)
		.filter(|value| !value.is_empty())
	{
		return (explicit.to_ascii_lowercase(), true);
	}

	let inferred = match source {
		crate::DataSource::Path(path) => {
			path.extension()
				.and_then(|ext| ext.to_str())
				.unwrap_or("unknown")
				.to_ascii_lowercase()
		}
		crate::DataSource::Typed(typed) => {
			typed
				.path
				.extension()
				.and_then(|ext| ext.to_str())
				.unwrap_or("unknown")
				.to_ascii_lowercase()
		}
		crate::DataSource::Script(_) => "text".to_string(),
	};

	(inferred, false)
}

/// A data source's display location and kind, such as a file path or a
/// `script:` command with its watch count.
pub fn data_source_summary_fields(source: &crate::DataSource) -> (String, String) {
	match source {
		crate::DataSource::Path(path) => (display_path(path), "file".to_string()),
		crate::DataSource::Typed(typed) => (display_path(&typed.path), "file".to_string()),
		crate::DataSource::Script(script) => {
			(
				format!("script: {}", script.command),
				if script.watch.is_empty() {
					"script".to_string()
				} else {
					format!("script (watch: {})", script.watch.len())
				},
			)
		}
	}
}

fn summarize_config(
	root: &Path,
	config_path: Option<PathBuf>,
	config: Option<&MdtConfig>,
) -> ConfigSummary {
	let Some(config) = config else {
		return ConfigSummary::default();
	};

	let mut data_sources: Vec<_> = config
		.data
		.iter()
		.map(|(namespace, source)| {
			let (format, explicit_format) = data_source_format(source);
			let (location, kind) = data_source_summary_fields(source);
			DataSourceSummary {
				namespace: namespace.clone(),
				location,
				kind,
				format,
				explicit_format,
			}
		})
		.collect();
	data_sources.sort_by(|a, b| {
		a.namespace
			.cmp(&b.namespace)
			.then_with(|| a.location.cmp(&b.location))
	});

	let mut template_dirs = config.templates.paths.clone();
	template_dirs.sort();
	template_dirs.dedup();

	let template_namespaces: Vec<_> = config
		.templates
		.namespaces
		.iter()
		.map(|(namespace, source)| {
			let (cached, resolved_rev, sha256) = if source.is_remote() {
				let status = inspect_remote_namespace(root, namespace, source);
				(Some(status.cached), status.resolved_rev, status.sha256)
			} else {
				(None, None, None)
			};
			TemplateNamespaceSummary {
				namespace: namespace.clone(),
				kind: source.kind_label().to_string(),
				location: source.display_location(),
				cached,
				resolved_rev,
				sha256,
			}
		})
		.collect();

	ConfigSummary {
		path: config_path,
		data_sources,
		template_dirs,
		template_namespaces,
	}
}

/// Load the config at `root` and summarize it for `mdt info`.
pub fn load_config_summary(root: &Path) -> Result<ConfigSummary, MdtError> {
	let loaded = MdtConfig::load_with_path(root)?;
	let (config_path, config) = match loaded {
		Some((path, config)) => (Some(path), Some(config)),
		None => (None, None),
	};
	Ok(summarize_config(root, config_path, config.as_ref()))
}

/// `path` with forward slashes and a trailing slash, for display.
pub fn normalize_dir_hint(path: &Path) -> String {
	let mut hint = display_path(path);

	if !hint.ends_with('/') {
		hint.push('/');
	}

	hint
}

/// The configured template directories plus mdt's canonical ones, sorted and
/// deduplicated.
pub fn template_directory_hints(template_dirs: &[PathBuf]) -> Vec<String> {
	let mut hints = BTreeSet::new();

	for dir in template_dirs {
		hints.insert(normalize_dir_hint(dir));
	}
	for canonical in [
		".templates/",
		"templates/",
		"docs/templates/",
		"shared/templates/",
	] {
		hints.insert(canonical.to_string());
	}
	hints.into_iter().collect()
}

#[derive(serde::Serialize)]
pub struct InfoProjectSection {
	pub root: String,
	pub resolved_config: String,
}

#[derive(serde::Serialize)]
pub struct InfoBlocksSection {
	pub providers: usize,
	pub consumers: usize,
	pub orphan_consumers: usize,
	pub unused_providers: usize,
}

#[derive(serde::Serialize)]
pub struct InfoDataSourceSection {
	pub namespace: String,
	pub location: String,
	pub kind: String,
	pub format: String,
	pub explicit_format: bool,
}

#[derive(serde::Serialize)]
pub struct InfoDataSection {
	pub namespace_count: usize,
	pub namespaces: Vec<InfoDataSourceSection>,
}

#[derive(serde::Serialize)]
pub struct InfoTemplateNamespaceSection {
	pub namespace: String,
	pub kind: String,
	pub location: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub cached: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub resolved_rev: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub sha256: Option<String>,
}

#[derive(serde::Serialize)]
pub struct InfoTemplatesSection {
	pub file_count: usize,
	pub configured_dirs: Vec<String>,
	pub canonical_hints: Vec<String>,
	pub discovered_files: Vec<String>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub namespaces: Vec<InfoTemplateNamespaceSection>,
}

#[derive(serde::Serialize)]
pub struct InfoDiagnosticsSection {
	pub total: usize,
	pub errors: usize,
	pub warnings: usize,
	pub missing_provider_count: usize,
	pub missing_provider_names: Vec<String>,
}

#[derive(serde::Serialize)]
pub struct InfoCacheLastScanSection {
	pub timestamp_unix_ms: u64,
	pub full_project_hit: bool,
	pub reused_files: u64,
	pub reparsed_files: u64,
	pub total_files: u64,
}

#[derive(serde::Serialize)]
pub struct InfoCacheArtifactStateSection {
	pub exists: bool,
	pub readable: bool,
	pub valid: bool,
}

#[derive(serde::Serialize)]
pub struct InfoCacheCompatibilityStateSection {
	pub schema_supported: bool,
	pub project_key_matches: bool,
	pub hash_verification_enabled: bool,
}

#[derive(serde::Serialize)]
pub struct InfoCacheSection {
	pub path: String,
	#[serde(flatten)]
	pub artifact: InfoCacheArtifactStateSection,
	pub schema_version: Option<u32>,
	#[serde(flatten)]
	pub compatibility: InfoCacheCompatibilityStateSection,
	pub scan_count: u64,
	pub full_project_hit_count: u64,
	pub full_project_hit_rate: String,
	pub reused_file_count_total: u64,
	pub reparsed_file_count_total: u64,
	pub file_reuse_rate: String,
	pub last_scan: Option<InfoCacheLastScanSection>,
}

/// Everything `mdt info` reports about a project, section by section.
#[derive(serde::Serialize)]
pub struct InfoReport {
	pub project: InfoProjectSection,
	pub blocks: InfoBlocksSection,
	pub data: InfoDataSection,
	pub templates: InfoTemplatesSection,
	pub diagnostics: InfoDiagnosticsSection,
	pub cache: InfoCacheSection,
}

/// Build the `mdt info` report for `root`.
///
/// `options` mirrors the CLI's `--ignore-*` flags for classifying
/// diagnostics as errors or warnings. Rendering the report is up to the
/// caller.
pub fn info_report(root: &Path, options: &ValidationOptions) -> Result<InfoReport, MdtError> {
	info_report_with_remote_options(root, options, RemoteFetchOptions::default())
}

/// Build the `mdt info` report for `root` with explicit remote fetch options.
pub fn info_report_with_remote_options(
	root: &Path,
	options: &ValidationOptions,
	remote_options: RemoteFetchOptions,
) -> Result<InfoReport, MdtError> {
	let loaded = MdtConfig::load_with_path(root)?;
	let (config_path, loaded_config) = match loaded {
		Some((path, config)) => (Some(path), Some(config)),
		None => (None, None),
	};
	let mut scan_options = ScanOptions::from_config(loaded_config.as_ref());
	scan_options.remote_options = remote_options;
	let project = scan_project_with_options(root, &scan_options)?;
	// Summarize config after scan so remote cache state reflects any fetch that
	// just ran.
	let config = summarize_config(root, config_path, loaded_config.as_ref());

	let provider_count = project.providers.len();
	let consumer_count = project.consumers.len();
	let orphan_consumer_count = count_orphan_consumers(&project.providers, &project.consumers);
	let unused_provider_count = count_unused_providers(&project.providers, &project.consumers);

	let template_files: Vec<String> = project
		.providers
		.values()
		.map(|entry| relative_display_path(&entry.file, root))
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect();

	let diagnostics_total = project.diagnostics.len();
	let diagnostics_errors = project
		.diagnostics
		.iter()
		.filter(|diag| diag.is_error(options))
		.count();
	let diagnostics_warnings = diagnostics_total.saturating_sub(diagnostics_errors);

	let mut missing_providers = find_missing_providers(&project);
	missing_providers.sort();

	let cache_inspection = inspect_project_cache(root, &scan_options);
	let telemetry = cache_inspection.telemetry.as_ref();
	let scan_count = telemetry.map_or(0, |metrics| metrics.scan_count);
	let full_project_hit_count = telemetry.map_or(0, |metrics| metrics.full_project_hit_count);
	let reused_file_count_total = telemetry.map_or(0, |metrics| metrics.reused_file_count_total);
	let reparsed_file_count_total =
		telemetry.map_or(0, |metrics| metrics.reparsed_file_count_total);
	let full_project_hit_rate = ratio_percent_string(full_project_hit_count, scan_count);

	let file_reuse_rate = ratio_percent_string(
		reused_file_count_total,
		reused_file_count_total.saturating_add(reparsed_file_count_total),
	);
	let last_scan = telemetry.and_then(|metrics| {
		metrics.last_scan.as_ref().map(|scan| {
			InfoCacheLastScanSection {
				timestamp_unix_ms: scan.timestamp_unix_ms,
				full_project_hit: scan.full_project_hit,
				reused_files: scan.reused_files,
				reparsed_files: scan.reparsed_files,
				total_files: scan.total_files,
			}
		})
	});

	let template_hints = template_directory_hints(&config.template_dirs);
	let configured_template_dirs: Vec<String> =
		config.template_dirs.iter().map(display_path).collect();
	let resolved_config = config
		.path
		.as_ref()
		.map_or_else(|| "none".to_string(), display_path);

	let data_sources: Vec<InfoDataSourceSection> = config
		.data_sources
		.iter()
		.map(|source| {
			InfoDataSourceSection {
				namespace: source.namespace.clone(),
				location: source.location.clone(),
				kind: source.kind.clone(),
				format: source.format.clone(),
				explicit_format: source.explicit_format,
			}
		})
		.collect();

	let template_namespaces: Vec<InfoTemplateNamespaceSection> = config
		.template_namespaces
		.iter()
		.map(|ns| {
			InfoTemplateNamespaceSection {
				namespace: ns.namespace.clone(),
				kind: ns.kind.clone(),
				location: ns.location.clone(),
				cached: ns.cached,
				resolved_rev: ns.resolved_rev.clone(),
				sha256: ns.sha256.clone(),
			}
		})
		.collect();

	Ok(InfoReport {
		project: InfoProjectSection {
			root: display_path(root),
			resolved_config,
		},
		blocks: InfoBlocksSection {
			providers: provider_count,
			consumers: consumer_count,
			orphan_consumers: orphan_consumer_count,
			unused_providers: unused_provider_count,
		},
		data: InfoDataSection {
			namespace_count: data_sources.len(),
			namespaces: data_sources,
		},
		templates: InfoTemplatesSection {
			file_count: template_files.len(),
			configured_dirs: configured_template_dirs,
			canonical_hints: template_hints,
			discovered_files: template_files,
			namespaces: template_namespaces,
		},
		diagnostics: InfoDiagnosticsSection {
			total: diagnostics_total,
			errors: diagnostics_errors,
			warnings: diagnostics_warnings,
			missing_provider_count: missing_providers.len(),
			missing_provider_names: missing_providers,
		},
		cache: InfoCacheSection {
			path: display_path(&cache_inspection.path),
			artifact: InfoCacheArtifactStateSection {
				exists: cache_inspection.artifact.exists,
				readable: cache_inspection.artifact.readable,
				valid: cache_inspection.artifact.valid,
			},
			schema_version: cache_inspection.schema_version,
			compatibility: InfoCacheCompatibilityStateSection {
				schema_supported: cache_inspection.compatibility.schema_supported,
				project_key_matches: cache_inspection.compatibility.project_key_matches,
				hash_verification_enabled: cache_inspection.compatibility.hash_verification_enabled,
			},
			scan_count,
			full_project_hit_count,
			full_project_hit_rate,
			reused_file_count_total,
			reparsed_file_count_total,
			file_reuse_rate,
			last_scan,
		},
	})
}
