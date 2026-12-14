//! Project inspection shared by `mdt info` and the MCP `mdt_info` tool.
//!
//! [`info_report`] gathers the same structured snapshot `mdt info` prints:
//! resolved paths, block counts, configured `[data]` namespaces, template
//! directories and files, diagnostic totals, and index cache telemetry.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;

use crate::BlockType;
use crate::DataSource;
use crate::MdtConfig;
use crate::MdtError;
use crate::config::TemplateNamespaceSource;
use crate::doctor::display_path;
use crate::doctor::json_object;
use crate::doctor::push_json_kv_str;
use crate::doctor::push_json_str;
use crate::doctor::ratio_percent_string;
use crate::project::Project;
use crate::project::ProjectCacheInspection;
use crate::project::ScanOptions;
use crate::project::ValidationOptions;
use crate::project::relative_display_path;
use crate::project::scan_project_with_options_detailed;
use crate::remote::RemoteFetchOptions;
use crate::remote::inspect_remote_namespace_with_snapshot;
use crate::remote::load_remote_cache_snapshot;

/// Normalize a directory path as a hint string with forward slashes and a
/// trailing `/`.
pub fn normalize_dir_hint(path: &Path) -> String {
	let mut normalized = display_path(path);
	let trimmed_len = normalized.trim_end_matches('/').len();
	if trimmed_len == 0 {
		"./".to_string()
	} else {
		normalized.truncate(trimmed_len);
		normalized.push('/');
		normalized
	}
}

/// Canonical template directory hints (`.templates/`, `templates/`,
/// `docs/templates/`, `shared/templates/`) merged with any configured template directories.
pub fn template_directory_hints(template_dirs: &[PathBuf]) -> Vec<String> {
	let mut hints = Vec::with_capacity(4 + template_dirs.len());
	hints.extend([
		".templates/".to_string(),
		"templates/".to_string(),
		"docs/templates/".to_string(),
		"shared/templates/".to_string(),
	]);

	for dir in template_dirs {
		hints.push(normalize_dir_hint(dir));
	}

	crate::sort::sort_strings(&mut hints);
	hints.dedup();
	hints
}

/// Project root and resolved config path section of [`InfoReport`].
#[derive(Debug)]
pub struct InfoProjectSection {
	pub root: String,
	pub resolved_config: String,
}

/// Block counts section of [`InfoReport`].
#[derive(Debug)]
pub struct InfoBlocksSection {
	pub providers: usize,
	pub consumers: usize,
	pub orphan_consumers: usize,
	pub unused_providers: usize,
}

/// One `[data]` entry in [`InfoDataSection`].
#[derive(Debug)]
pub struct InfoDataSourceSection {
	pub namespace: String,
	pub location: String,
	pub kind: String,
	pub format: String,
	pub explicit_format: bool,
}

/// Configured `[data]` namespaces section of [`InfoReport`].
#[derive(Debug)]
pub struct InfoDataSection {
	pub namespace_count: usize,
	pub namespaces: Vec<InfoDataSourceSection>,
}

/// Configured template directories, hints, and discovered `*.t.md` files.
#[derive(Debug)]
pub struct InfoTemplatesSection {
	pub file_count: usize,
	pub configured_dirs: Vec<String>,
	pub canonical_hints: Vec<String>,
	pub discovered_files: Vec<String>,
	pub namespaces: Vec<InfoTemplateNamespaceSection>,
}

/// One `[templates.namespaces]` entry in [`InfoTemplatesSection`].
#[derive(Debug)]
pub struct InfoTemplateNamespaceSection {
	pub namespace: String,
	pub kind: String,
	pub location: String,
	pub cached: Option<bool>,
	pub resolved_rev: Option<String>,
	pub sha256: Option<String>,
}

/// Parser diagnostics and missing provider summary.
#[derive(Debug)]
pub struct InfoDiagnosticsSection {
	pub total: usize,
	pub errors: usize,
	pub warnings: usize,
	pub missing_provider_count: usize,
	pub missing_provider_names: Vec<String>,
}

/// Metrics for the most recent scan recorded in the cache artifact.
#[derive(Debug)]
pub struct InfoCacheLastScanSection {
	pub timestamp_unix_ms: u64,
	pub full_project_hit: bool,
	pub reused_files: u64,
	pub reparsed_files: u64,
	pub total_files: u64,
}

/// Readability and schema validity of the cache artifact.
#[derive(Debug)]
pub struct InfoCacheArtifactStateSection {
	pub exists: bool,
	pub readable: bool,
	pub valid: bool,
}

/// Compatibility of the cache artifact with the current scan configuration.
#[derive(Debug)]
pub struct InfoCacheCompatibilityStateSection {
	pub schema_supported: bool,
	pub project_key_matches: bool,
	pub hash_verification_enabled: bool,
}

/// Cache artifact state and cumulative reuse telemetry.
#[derive(Debug)]
pub struct InfoCacheSection {
	pub path: String,
	pub artifact: InfoCacheArtifactStateSection,
	pub schema_version: Option<u32>,
	pub compatibility: InfoCacheCompatibilityStateSection,
	pub scan_count: u64,
	pub full_project_hit_count: u64,
	pub full_project_hit_rate: String,
	pub reused_file_count_total: u64,
	pub reparsed_file_count_total: u64,
	pub file_reuse_rate: String,
	pub last_scan: Option<InfoCacheLastScanSection>,
}

/// The full `mdt info` snapshot.
#[derive(Debug)]
pub struct InfoReport {
	pub project: InfoProjectSection,
	pub blocks: InfoBlocksSection,
	pub data: InfoDataSection,
	pub templates: InfoTemplatesSection,
	pub diagnostics: InfoDiagnosticsSection,
	pub cache: InfoCacheSection,
}

impl InfoReport {
	/// Convert this report into a [`serde_json::Value`] matching the
	/// `mdt info --format json` schema (with `cache.artifact` and
	/// `cache.compatibility` flattened into `cache`).
	pub fn to_json_value(&self) -> serde_json::Value {
		let project = json_object(&mut [
			("root", serde_json::Value::String(self.project.root.clone())),
			(
				"resolved_config",
				serde_json::Value::String(self.project.resolved_config.clone()),
			),
		]);

		let blocks = json_object(&mut [
			("providers", serde_json::Value::from(self.blocks.providers)),
			("consumers", serde_json::Value::from(self.blocks.consumers)),
			(
				"orphan_consumers",
				serde_json::Value::from(self.blocks.orphan_consumers),
			),
			(
				"unused_providers",
				serde_json::Value::from(self.blocks.unused_providers),
			),
		]);

		let data_namespaces = self
			.data
			.namespaces
			.iter()
			.map(|source| {
				json_object(&mut [
					(
						"namespace",
						serde_json::Value::String(source.namespace.clone()),
					),
					(
						"location",
						serde_json::Value::String(source.location.clone()),
					),
					("kind", serde_json::Value::String(source.kind.clone())),
					("format", serde_json::Value::String(source.format.clone())),
					(
						"explicit_format",
						serde_json::Value::Bool(source.explicit_format),
					),
				])
			})
			.collect();
		let data = json_object(&mut [
			(
				"namespace_count",
				serde_json::Value::from(self.data.namespace_count),
			),
			("namespaces", serde_json::Value::Array(data_namespaces)),
		]);

		let mut templates = json_object(&mut [
			(
				"file_count",
				serde_json::Value::from(self.templates.file_count),
			),
			(
				"configured_dirs",
				string_vec_to_json(&self.templates.configured_dirs),
			),
			(
				"canonical_hints",
				string_vec_to_json(&self.templates.canonical_hints),
			),
			(
				"discovered_files",
				string_vec_to_json(&self.templates.discovered_files),
			),
		]);
		if !self.templates.namespaces.is_empty() {
			let ns_values = self
				.templates
				.namespaces
				.iter()
				.map(|ns| {
					let mut val = json_object(&mut [
						("namespace", serde_json::Value::String(ns.namespace.clone())),
						("kind", serde_json::Value::String(ns.kind.clone())),
						("location", serde_json::Value::String(ns.location.clone())),
					]);
					if let serde_json::Value::Object(m) = &mut val {
						if let Some(cached) = ns.cached {
							m.insert("cached".to_string(), serde_json::Value::Bool(cached));
						}
						if let Some(rev) = &ns.resolved_rev {
							m.insert(
								"resolved_rev".to_string(),
								serde_json::Value::String(rev.clone()),
							);
						}
						if let Some(sha) = &ns.sha256 {
							m.insert("sha256".to_string(), serde_json::Value::String(sha.clone()));
						}
					}
					val
				})
				.collect();
			if let serde_json::Value::Object(m) = &mut templates {
				m.insert(
					"namespaces".to_string(),
					serde_json::Value::Array(ns_values),
				);
			}
		}

		let diagnostics = json_object(&mut [
			("total", serde_json::Value::from(self.diagnostics.total)),
			("errors", serde_json::Value::from(self.diagnostics.errors)),
			(
				"warnings",
				serde_json::Value::from(self.diagnostics.warnings),
			),
			(
				"missing_provider_count",
				serde_json::Value::from(self.diagnostics.missing_provider_count),
			),
			(
				"missing_provider_names",
				string_vec_to_json(&self.diagnostics.missing_provider_names),
			),
		]);

		let last_scan = match &self.cache.last_scan {
			Some(scan) => {
				json_object(&mut [
					(
						"timestamp_unix_ms",
						serde_json::Value::from(scan.timestamp_unix_ms),
					),
					(
						"full_project_hit",
						serde_json::Value::Bool(scan.full_project_hit),
					),
					("reused_files", serde_json::Value::from(scan.reused_files)),
					(
						"reparsed_files",
						serde_json::Value::from(scan.reparsed_files),
					),
					("total_files", serde_json::Value::from(scan.total_files)),
				])
			}
			None => serde_json::Value::Null,
		};

		let cache = json_object(&mut [
			("path", serde_json::Value::String(self.cache.path.clone())),
			(
				"exists",
				serde_json::Value::Bool(self.cache.artifact.exists),
			),
			(
				"readable",
				serde_json::Value::Bool(self.cache.artifact.readable),
			),
			("valid", serde_json::Value::Bool(self.cache.artifact.valid)),
			(
				"schema_version",
				self.cache
					.schema_version
					.map_or(serde_json::Value::Null, serde_json::Value::from),
			),
			(
				"schema_supported",
				serde_json::Value::Bool(self.cache.compatibility.schema_supported),
			),
			(
				"project_key_matches",
				serde_json::Value::Bool(self.cache.compatibility.project_key_matches),
			),
			(
				"hash_verification_enabled",
				serde_json::Value::Bool(self.cache.compatibility.hash_verification_enabled),
			),
			("scan_count", serde_json::Value::from(self.cache.scan_count)),
			(
				"full_project_hit_count",
				serde_json::Value::from(self.cache.full_project_hit_count),
			),
			(
				"full_project_hit_rate",
				serde_json::Value::String(self.cache.full_project_hit_rate.clone()),
			),
			(
				"reused_file_count_total",
				serde_json::Value::from(self.cache.reused_file_count_total),
			),
			(
				"reparsed_file_count_total",
				serde_json::Value::from(self.cache.reparsed_file_count_total),
			),
			(
				"file_reuse_rate",
				serde_json::Value::String(self.cache.file_reuse_rate.clone()),
			),
			("last_scan", last_scan),
		]);

		json_object(&mut [
			("project", project),
			("blocks", blocks),
			("data", data),
			("templates", templates),
			("diagnostics", diagnostics),
			("cache", cache),
		])
	}

	/// Render this report as 2-space pretty-printed JSON in canonical struct
	/// field order (`project`, `blocks`, `data`, `templates`, `diagnostics`,
	/// `cache`), matching the `mdt info --format json` output schema verbatim.
	pub fn to_json_pretty(&self) -> String {
		let mut out = String::with_capacity(1024);

		// project
		push_json_kv_str(
			&mut out,
			"{\n  \"project\": {\n    \"root\": ",
			&self.project.root,
		);
		push_json_kv_str(
			&mut out,
			",\n    \"resolved_config\": ",
			&self.project.resolved_config,
		);
		out.push_str("\n  },");

		// blocks
		let _ = write!(
			out,
			"\n  \"blocks\": {{\n    \"providers\": {},\n    \"consumers\": {},\n    \
			 \"orphan_consumers\": {},\n    \"unused_providers\": {}\n  }},",
			self.blocks.providers,
			self.blocks.consumers,
			self.blocks.orphan_consumers,
			self.blocks.unused_providers,
		);

		// data
		let _ = write!(
			out,
			"\n  \"data\": {{\n    \"namespace_count\": {},\n    \"namespaces\": [",
			self.data.namespace_count
		);
		if self.data.namespaces.is_empty() {
			out.push_str("]\n  },");
		} else {
			for (idx, source) in self.data.namespaces.iter().enumerate() {
				if idx > 0 {
					out.push(',');
				}
				push_json_kv_str(
					&mut out,
					"\n      {\n        \"namespace\": ",
					&source.namespace,
				);
				push_json_kv_str(&mut out, ",\n        \"location\": ", &source.location);
				push_json_kv_str(&mut out, ",\n        \"kind\": ", &source.kind);
				push_json_kv_str(&mut out, ",\n        \"format\": ", &source.format);
				out.push_str(",\n        \"explicit_format\": ");
				out.push_str(if source.explicit_format {
					"true"
				} else {
					"false"
				});
				out.push_str("\n      }");
			}
			out.push_str("\n    ]\n  },");
		}

		// templates
		let _ = write!(
			out,
			"\n  \"templates\": {{\n    \"file_count\": {},\n    \"configured_dirs\": ",
			self.templates.file_count
		);
		push_json_string_array(&mut out, &self.templates.configured_dirs);
		out.push_str(",\n    \"canonical_hints\": ");
		push_json_string_array(&mut out, &self.templates.canonical_hints);
		out.push_str(",\n    \"discovered_files\": ");
		push_json_string_array(&mut out, &self.templates.discovered_files);
		if !self.templates.namespaces.is_empty() {
			out.push_str(",\n    \"namespaces\": [");
			for (idx, ns) in self.templates.namespaces.iter().enumerate() {
				if idx > 0 {
					out.push(',');
				}
				push_json_kv_str(
					&mut out,
					"\n      {\n        \"namespace\": ",
					&ns.namespace,
				);
				push_json_kv_str(&mut out, ",\n        \"kind\": ", &ns.kind);
				push_json_kv_str(&mut out, ",\n        \"location\": ", &ns.location);
				if let Some(cached) = ns.cached {
					out.push_str(",\n        \"cached\": ");
					out.push_str(if cached { "true" } else { "false" });
				}
				if let Some(rev) = &ns.resolved_rev {
					push_json_kv_str(&mut out, ",\n        \"resolved_rev\": ", rev);
				}
				if let Some(sha) = &ns.sha256 {
					push_json_kv_str(&mut out, ",\n        \"sha256\": ", sha);
				}
				out.push_str("\n      }");
			}
			out.push_str("\n    ]");
		}
		out.push_str("\n  },");

		// diagnostics
		let _ = write!(
			out,
			"\n  \"diagnostics\": {{\n    \"total\": {},\n    \"errors\": {},\n    \"warnings\": \
			 {},\n    \"missing_provider_count\": {},\n    \"missing_provider_names\": ",
			self.diagnostics.total,
			self.diagnostics.errors,
			self.diagnostics.warnings,
			self.diagnostics.missing_provider_count,
		);
		push_json_string_array(&mut out, &self.diagnostics.missing_provider_names);
		out.push_str("\n  },");

		// cache
		push_json_kv_str(
			&mut out,
			"\n  \"cache\": {\n    \"path\": ",
			&self.cache.path,
		);
		let _ = write!(
			out,
			",\n    \"exists\": {},\n    \"readable\": {},\n    \"valid\": {},\n    \
			 \"schema_version\": ",
			self.cache.artifact.exists, self.cache.artifact.readable, self.cache.artifact.valid,
		);
		match self.cache.schema_version {
			Some(v) => {
				let _ = write!(out, "{v}");
			}
			None => out.push_str("null"),
		}
		let _ = write!(
			out,
			",\n    \"schema_supported\": {},\n    \"project_key_matches\": {},\n    \
			 \"hash_verification_enabled\": {},\n    \"scan_count\": {},\n    \
			 \"full_project_hit_count\": {},\n    \"full_project_hit_rate\": ",
			self.cache.compatibility.schema_supported,
			self.cache.compatibility.project_key_matches,
			self.cache.compatibility.hash_verification_enabled,
			self.cache.scan_count,
			self.cache.full_project_hit_count,
		);
		push_json_str(&mut out, &self.cache.full_project_hit_rate);
		let _ = write!(
			out,
			",\n    \"reused_file_count_total\": {},\n    \"reparsed_file_count_total\": {},\n    \
			 \"file_reuse_rate\": ",
			self.cache.reused_file_count_total, self.cache.reparsed_file_count_total,
		);
		push_json_str(&mut out, &self.cache.file_reuse_rate);
		out.push_str(",\n    \"last_scan\": ");
		match &self.cache.last_scan {
			Some(scan) => {
				let _ = write!(
					out,
					"{{\n      \"timestamp_unix_ms\": {},\n      \"full_project_hit\": {},\n      \
					 \"reused_files\": {},\n      \"reparsed_files\": {},\n      \"total_files\": \
					 {}\n    }}",
					scan.timestamp_unix_ms,
					scan.full_project_hit,
					scan.reused_files,
					scan.reparsed_files,
					scan.total_files,
				);
			}
			None => out.push_str("null"),
		}
		out.push_str("\n  }\n}");
		out
	}
}

fn string_vec_to_json(items: &[String]) -> serde_json::Value {
	serde_json::Value::Array(
		items
			.iter()
			.map(|s| serde_json::Value::String(s.clone()))
			.collect(),
	)
}

fn push_json_string_array(out: &mut String, items: &[String]) {
	if items.is_empty() {
		out.push_str("[]");
		return;
	}
	out.push('[');
	for (idx, item) in items.iter().enumerate() {
		if idx > 0 {
			out.push(',');
		}
		out.push_str("\n      ");
		push_json_str(out, item);
	}
	out.push_str("\n    ]");
}

fn resolve_data_source_info(namespace: String, source: &DataSource) -> InfoDataSourceSection {
	let (location, kind, inferred_path) = match source {
		DataSource::Path(path) => (display_path(path), "file".to_string(), Some(path.as_path())),
		DataSource::Typed(typed) => {
			(
				display_path(&typed.path),
				"file".to_string(),
				Some(typed.path.as_path()),
			)
		}
		DataSource::Script(script) => {
			let kind = if script.watch.is_empty() {
				"script".to_string()
			} else {
				format!("script (watch: {})", script.watch.len())
			};
			(format!("script: {}", script.command), kind, None)
		}
	};

	let (format, explicit_format) = if let Some(explicit) = source
		.format()
		.map(str::trim)
		.filter(|value| !value.is_empty())
	{
		(explicit.to_ascii_lowercase(), true)
	} else if let Some(path) = inferred_path {
		let inferred = path
			.extension()
			.and_then(|ext| ext.to_str())
			.unwrap_or("unknown")
			.to_ascii_lowercase();
		(inferred, false)
	} else {
		("text".to_string(), false)
	};

	InfoDataSourceSection {
		namespace,
		location,
		kind,
		format,
		explicit_format,
	}
}

fn summarize_blocks_and_diagnostics(
	project: &Project,
	options: &ValidationOptions,
) -> (InfoBlocksSection, InfoDiagnosticsSection) {
	// Single pass over consumers to compute orphan count, unused provider
	// count, and deduplicated sorted missing provider names.
	let mut orphan_consumer_count = 0usize;
	let mut referenced_providers: HashSet<&str> = HashSet::with_capacity(project.providers.len());
	let mut missing_provider_names: Vec<&str> = Vec::new();

	for consumer in &project.consumers {
		if consumer.block.r#type != BlockType::Consumer {
			continue;
		}
		let name = consumer.block.name.as_str();
		if project.providers.contains_key(name) {
			referenced_providers.insert(name);
		} else {
			orphan_consumer_count += 1;
			missing_provider_names.push(name);
		}
	}

	let unused_provider_count = project
		.providers
		.len()
		.saturating_sub(referenced_providers.len());
	crate::sort::sort_strs(&mut missing_provider_names);
	missing_provider_names.dedup();
	let missing_providers: Vec<String> = missing_provider_names
		.into_iter()
		.map(str::to_string)
		.collect();

	let mut diagnostic_total = 0usize;
	let mut diagnostic_errors = 0usize;
	let mut diagnostic_warnings = 0usize;
	for diag in &project.diagnostics {
		if diag.is_ignored(options) {
			continue;
		}
		diagnostic_total += 1;
		if diag.is_error(options) {
			diagnostic_errors += 1;
		} else {
			diagnostic_warnings += 1;
		}
	}

	(
		InfoBlocksSection {
			providers: project.providers.len(),
			consumers: project.consumers.len(),
			orphan_consumers: orphan_consumer_count,
			unused_providers: unused_provider_count,
		},
		InfoDiagnosticsSection {
			total: diagnostic_total,
			errors: diagnostic_errors,
			warnings: diagnostic_warnings,
			missing_provider_count: missing_providers.len(),
			missing_provider_names: missing_providers,
		},
	)
}

fn summarize_config_sections(
	root: &Path,
	config: Option<&MdtConfig>,
) -> (
	InfoDataSection,
	Vec<String>,
	Vec<String>,
	Vec<InfoTemplateNamespaceSection>,
) {
	let Some(cfg) = config else {
		return (
			InfoDataSection {
				namespace_count: 0,
				namespaces: Vec::new(),
			},
			Vec::new(),
			template_directory_hints(&[]),
			Vec::new(),
		);
	};

	// `cfg.data` is a `BTreeMap`, so entries are already sorted by namespace.
	let data_sources: Vec<InfoDataSourceSection> = cfg
		.data
		.iter()
		.map(|(ns, src)| resolve_data_source_info(ns.clone(), src))
		.collect();

	let mut configured_dirs: Vec<String> = cfg.templates.paths.iter().map(display_path).collect();
	crate::sort::sort_strings(&mut configured_dirs);

	let template_hints = template_directory_hints(&cfg.templates.paths);

	let remote_snapshot = cfg
		.templates
		.namespaces
		.values()
		.any(TemplateNamespaceSource::is_remote)
		.then(|| load_remote_cache_snapshot(root));
	let template_namespaces: Vec<InfoTemplateNamespaceSection> = cfg
		.templates
		.namespaces
		.iter()
		.map(|(ns, src)| {
			let (cached, resolved_rev, sha256) = match (src.is_remote(), remote_snapshot.as_ref()) {
				(true, Some(snap)) => {
					let status = inspect_remote_namespace_with_snapshot(snap, ns, src);
					(Some(status.cached), status.resolved_rev, status.sha256)
				}
				_ => (None, None, None),
			};
			InfoTemplateNamespaceSection {
				namespace: ns.clone(),
				kind: src.kind_label().to_string(),
				location: src.display_location(),
				cached,
				resolved_rev,
				sha256,
			}
		})
		.collect();

	(
		InfoDataSection {
			namespace_count: data_sources.len(),
			namespaces: data_sources,
		},
		configured_dirs,
		template_hints,
		template_namespaces,
	)
}

fn summarize_cache_section(cache: &ProjectCacheInspection) -> InfoCacheSection {
	let (
		scan_count,
		full_project_hit_count,
		reused_file_count_total,
		reparsed_file_count_total,
		last_scan,
	) = match &cache.telemetry {
		Some(telemetry) => {
			(
				telemetry.scan_count,
				telemetry.full_project_hit_count,
				telemetry.reused_file_count_total,
				telemetry.reparsed_file_count_total,
				telemetry.last_scan.as_ref().map(|last| {
					InfoCacheLastScanSection {
						timestamp_unix_ms: last.timestamp_unix_ms,
						full_project_hit: last.full_project_hit,
						reused_files: last.reused_files,
						reparsed_files: last.reparsed_files,
						total_files: last.total_files,
					}
				}),
			)
		}
		None => (0, 0, 0, 0, None),
	};

	InfoCacheSection {
		path: display_path(&cache.path),
		artifact: InfoCacheArtifactStateSection {
			exists: cache.artifact.exists,
			readable: cache.artifact.readable,
			valid: cache.artifact.valid,
		},
		schema_version: cache.schema_version,
		compatibility: InfoCacheCompatibilityStateSection {
			schema_supported: cache.compatibility.schema_supported,
			project_key_matches: cache.compatibility.project_key_matches,
			hash_verification_enabled: cache.compatibility.hash_verification_enabled,
		},
		scan_count,
		full_project_hit_count,
		full_project_hit_rate: ratio_percent_string(full_project_hit_count, scan_count),
		reused_file_count_total,
		reparsed_file_count_total,
		file_reuse_rate: ratio_percent_string(
			reused_file_count_total,
			reused_file_count_total.saturating_add(reparsed_file_count_total),
		),
		last_scan,
	}
}

/// Inspect the project at `root` and return the structured [`InfoReport`].
///
/// # Errors
///
/// Returns [`MdtError`] if config loading or project scanning fails (for
/// example, invalid TOML or duplicate providers).
pub fn info_report(root: &Path, options: &ValidationOptions) -> Result<InfoReport, MdtError> {
	info_report_with_remote_options(root, options, RemoteFetchOptions::default())
}

/// Inspect the project at `root` using explicit [`RemoteFetchOptions`]
/// (`--offline`, `--refresh`, `--frozen`).
///
/// # Errors
///
/// Returns [`MdtError`] if config loading, remote template resolution, or
/// project scanning fails.
pub fn info_report_with_remote_options(
	root: &Path,
	options: &ValidationOptions,
	remote_options: RemoteFetchOptions,
) -> Result<InfoReport, MdtError> {
	let config_path = MdtConfig::resolve_path(root);
	let loaded_config = match &config_path {
		Some(path) => Some(MdtConfig::load_from_file(root, path)?),
		None => None,
	};

	let mut scan_options = ScanOptions::from_config(loaded_config.as_ref());
	scan_options.remote_options = remote_options;
	let (project, cache_inspection) =
		scan_project_with_options_detailed(root, &scan_options, true)?;

	let (blocks, diagnostics) = summarize_blocks_and_diagnostics(&project, options);

	let mut discovered_template_files: Vec<String> = project
		.providers
		.values()
		.map(|provider| relative_display_path(&provider.file, root))
		.collect();
	crate::sort::sort_strings(&mut discovered_template_files);
	discovered_template_files.dedup();

	let (data, configured_dirs, canonical_hints, template_namespaces) =
		summarize_config_sections(root, loaded_config.as_ref());

	let resolved_config = config_path
		.as_ref()
		.map_or_else(|| "none".to_string(), display_path);

	Ok(InfoReport {
		project: InfoProjectSection {
			root: display_path(root),
			resolved_config,
		},
		blocks,
		data,
		templates: InfoTemplatesSection {
			file_count: discovered_template_files.len(),
			configured_dirs,
			canonical_hints,
			discovered_files: discovered_template_files,
			namespaces: template_namespaces,
		},
		diagnostics,
		cache: summarize_cache_section(&cache_inspection),
	})
}
