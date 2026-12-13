//! Project inspection shared by `mdt info` and the MCP `mdt_info` tool.
//!
//! [`info_report`] gathers the same structured snapshot `mdt info` prints:
//! resolved paths, block counts, configured `[data]` namespaces, template
//! directories and files, diagnostic totals, and index cache telemetry.

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;

use crate::BlockType;
use crate::MdtConfig;
use crate::MdtError;
use crate::doctor::display_path;
use crate::doctor::push_json_str;
use crate::doctor::ratio_percent_string;
use crate::project::ValidationOptions;
use crate::project::relative_display_path;
use crate::project::scan_project_with_config_detailed;
use crate::remote::RemoteFetchOptions;
use crate::remote::inspect_remote_namespace_with_snapshot;
use crate::remote::load_remote_cache_snapshot;

/// Normalize a directory path as a hint string with forward slashes and a
/// trailing `/`.
pub fn normalize_dir_hint(path: &Path) -> String {
	let normalized = display_path(path);
	let trimmed = normalized.trim_end_matches('/');
	if trimmed.is_empty() {
		"./".to_string()
	} else {
		format!("{trimmed}/")
	}
}

/// Canonical template directory hints (`.templates/`, `templates/`,
/// `docs/templates/`, `shared/templates/`) merged with any configured template directories.
pub fn template_directory_hints(template_dirs: &[PathBuf]) -> Vec<String> {
	let mut hints = BTreeSet::from([
		".templates/".to_string(),
		"templates/".to_string(),
		"docs/templates/".to_string(),
		"shared/templates/".to_string(),
	]);

	for dir in template_dirs {
		hints.insert(normalize_dir_hint(dir));
	}

	hints.into_iter().collect()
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
		let mut project = serde_json::Map::with_capacity(2);
		project.insert(
			"root".to_string(),
			serde_json::Value::String(self.project.root.clone()),
		);
		project.insert(
			"resolved_config".to_string(),
			serde_json::Value::String(self.project.resolved_config.clone()),
		);

		let mut blocks = serde_json::Map::with_capacity(4);
		blocks.insert(
			"providers".to_string(),
			serde_json::Value::from(self.blocks.providers),
		);
		blocks.insert(
			"consumers".to_string(),
			serde_json::Value::from(self.blocks.consumers),
		);
		blocks.insert(
			"orphan_consumers".to_string(),
			serde_json::Value::from(self.blocks.orphan_consumers),
		);
		blocks.insert(
			"unused_providers".to_string(),
			serde_json::Value::from(self.blocks.unused_providers),
		);

		let data_namespaces = self
			.data
			.namespaces
			.iter()
			.map(|source| {
				let mut m = serde_json::Map::with_capacity(5);
				m.insert(
					"namespace".to_string(),
					serde_json::Value::String(source.namespace.clone()),
				);
				m.insert(
					"location".to_string(),
					serde_json::Value::String(source.location.clone()),
				);
				m.insert(
					"kind".to_string(),
					serde_json::Value::String(source.kind.clone()),
				);
				m.insert(
					"format".to_string(),
					serde_json::Value::String(source.format.clone()),
				);
				m.insert(
					"explicit_format".to_string(),
					serde_json::Value::Bool(source.explicit_format),
				);
				serde_json::Value::Object(m)
			})
			.collect();
		let mut data = serde_json::Map::with_capacity(2);
		data.insert(
			"namespace_count".to_string(),
			serde_json::Value::from(self.data.namespace_count),
		);
		data.insert(
			"namespaces".to_string(),
			serde_json::Value::Array(data_namespaces),
		);

		let mut templates = serde_json::Map::with_capacity(5);
		templates.insert(
			"file_count".to_string(),
			serde_json::Value::from(self.templates.file_count),
		);
		templates.insert(
			"configured_dirs".to_string(),
			string_vec_to_json(&self.templates.configured_dirs),
		);
		templates.insert(
			"canonical_hints".to_string(),
			string_vec_to_json(&self.templates.canonical_hints),
		);
		templates.insert(
			"discovered_files".to_string(),
			string_vec_to_json(&self.templates.discovered_files),
		);
		if !self.templates.namespaces.is_empty() {
			let ns_values = self
				.templates
				.namespaces
				.iter()
				.map(|ns| {
					let mut m = serde_json::Map::with_capacity(6);
					m.insert(
						"namespace".to_string(),
						serde_json::Value::String(ns.namespace.clone()),
					);
					m.insert(
						"kind".to_string(),
						serde_json::Value::String(ns.kind.clone()),
					);
					m.insert(
						"location".to_string(),
						serde_json::Value::String(ns.location.clone()),
					);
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
					serde_json::Value::Object(m)
				})
				.collect();
			templates.insert(
				"namespaces".to_string(),
				serde_json::Value::Array(ns_values),
			);
		}

		let mut diagnostics = serde_json::Map::with_capacity(5);
		diagnostics.insert(
			"total".to_string(),
			serde_json::Value::from(self.diagnostics.total),
		);
		diagnostics.insert(
			"errors".to_string(),
			serde_json::Value::from(self.diagnostics.errors),
		);
		diagnostics.insert(
			"warnings".to_string(),
			serde_json::Value::from(self.diagnostics.warnings),
		);
		diagnostics.insert(
			"missing_provider_count".to_string(),
			serde_json::Value::from(self.diagnostics.missing_provider_count),
		);
		diagnostics.insert(
			"missing_provider_names".to_string(),
			string_vec_to_json(&self.diagnostics.missing_provider_names),
		);

		let last_scan = match &self.cache.last_scan {
			Some(scan) => {
				let mut m = serde_json::Map::with_capacity(5);
				m.insert(
					"timestamp_unix_ms".to_string(),
					serde_json::Value::from(scan.timestamp_unix_ms),
				);
				m.insert(
					"full_project_hit".to_string(),
					serde_json::Value::Bool(scan.full_project_hit),
				);
				m.insert(
					"reused_files".to_string(),
					serde_json::Value::from(scan.reused_files),
				);
				m.insert(
					"reparsed_files".to_string(),
					serde_json::Value::from(scan.reparsed_files),
				);
				m.insert(
					"total_files".to_string(),
					serde_json::Value::from(scan.total_files),
				);
				serde_json::Value::Object(m)
			}
			None => serde_json::Value::Null,
		};

		let mut cache = serde_json::Map::with_capacity(15);
		cache.insert(
			"path".to_string(),
			serde_json::Value::String(self.cache.path.clone()),
		);
		cache.insert(
			"exists".to_string(),
			serde_json::Value::Bool(self.cache.artifact.exists),
		);
		cache.insert(
			"readable".to_string(),
			serde_json::Value::Bool(self.cache.artifact.readable),
		);
		cache.insert(
			"valid".to_string(),
			serde_json::Value::Bool(self.cache.artifact.valid),
		);
		cache.insert(
			"schema_version".to_string(),
			self.cache
				.schema_version
				.map_or(serde_json::Value::Null, serde_json::Value::from),
		);
		cache.insert(
			"schema_supported".to_string(),
			serde_json::Value::Bool(self.cache.compatibility.schema_supported),
		);
		cache.insert(
			"project_key_matches".to_string(),
			serde_json::Value::Bool(self.cache.compatibility.project_key_matches),
		);
		cache.insert(
			"hash_verification_enabled".to_string(),
			serde_json::Value::Bool(self.cache.compatibility.hash_verification_enabled),
		);
		cache.insert(
			"scan_count".to_string(),
			serde_json::Value::from(self.cache.scan_count),
		);
		cache.insert(
			"full_project_hit_count".to_string(),
			serde_json::Value::from(self.cache.full_project_hit_count),
		);
		cache.insert(
			"full_project_hit_rate".to_string(),
			serde_json::Value::String(self.cache.full_project_hit_rate.clone()),
		);
		cache.insert(
			"reused_file_count_total".to_string(),
			serde_json::Value::from(self.cache.reused_file_count_total),
		);
		cache.insert(
			"reparsed_file_count_total".to_string(),
			serde_json::Value::from(self.cache.reparsed_file_count_total),
		);
		cache.insert(
			"file_reuse_rate".to_string(),
			serde_json::Value::String(self.cache.file_reuse_rate.clone()),
		);
		cache.insert("last_scan".to_string(), last_scan);

		let mut root = serde_json::Map::with_capacity(6);
		root.insert("project".to_string(), serde_json::Value::Object(project));
		root.insert("blocks".to_string(), serde_json::Value::Object(blocks));
		root.insert("data".to_string(), serde_json::Value::Object(data));
		root.insert(
			"templates".to_string(),
			serde_json::Value::Object(templates),
		);
		root.insert(
			"diagnostics".to_string(),
			serde_json::Value::Object(diagnostics),
		);
		root.insert("cache".to_string(), serde_json::Value::Object(cache));
		serde_json::Value::Object(root)
	}

	/// Render this report as 2-space pretty-printed JSON in canonical struct
	/// field order (`project`, `blocks`, `data`, `templates`, `diagnostics`,
	/// `cache`), matching the `mdt info --format json` output schema verbatim.
	pub fn to_json_pretty(&self) -> String {
		let mut out = String::with_capacity(1024);

		// project
		out.push_str("{\n  \"project\": {\n    \"root\": ");
		push_json_str(&mut out, &self.project.root);
		out.push_str(",\n    \"resolved_config\": ");
		push_json_str(&mut out, &self.project.resolved_config);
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
				out.push_str("\n      {\n        \"namespace\": ");
				push_json_str(&mut out, &source.namespace);
				out.push_str(",\n        \"location\": ");
				push_json_str(&mut out, &source.location);
				out.push_str(",\n        \"kind\": ");
				push_json_str(&mut out, &source.kind);
				out.push_str(",\n        \"format\": ");
				push_json_str(&mut out, &source.format);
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
				out.push_str("\n      {\n        \"namespace\": ");
				push_json_str(&mut out, &ns.namespace);
				out.push_str(",\n        \"kind\": ");
				push_json_str(&mut out, &ns.kind);
				out.push_str(",\n        \"location\": ");
				push_json_str(&mut out, &ns.location);
				if let Some(cached) = ns.cached {
					out.push_str(",\n        \"cached\": ");
					out.push_str(if cached { "true" } else { "false" });
				}
				if let Some(rev) = &ns.resolved_rev {
					out.push_str(",\n        \"resolved_rev\": ");
					push_json_str(&mut out, rev);
				}
				if let Some(sha) = &ns.sha256 {
					out.push_str(",\n        \"sha256\": ");
					push_json_str(&mut out, sha);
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
		out.push_str("\n  \"cache\": {\n    \"path\": ");
		push_json_str(&mut out, &self.cache.path);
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

fn resolve_data_source_info(
	namespace: String,
	source: &crate::DataSource,
) -> InfoDataSourceSection {
	let (format, explicit_format) = if let Some(explicit) = source
		.format()
		.map(str::trim)
		.filter(|value| !value.is_empty())
	{
		(explicit.to_ascii_lowercase(), true)
	} else {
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
	};

	let (location, kind) = match source {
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
	};

	InfoDataSourceSection {
		namespace,
		location,
		kind,
		format,
		explicit_format,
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

	let (ctx, cache_inspection) =
		scan_project_with_config_detailed(root, remote_options, false, true)?;
	let project = ctx.project;

	// Single pass over consumers to compute orphan count, unused provider
	// count, and deduplicated sorted missing provider names.
	let mut orphan_consumer_count = 0usize;
	let mut referenced_providers: HashSet<&str> = HashSet::with_capacity(project.providers.len());
	let mut missing_provider_set: BTreeSet<&str> = BTreeSet::new();

	for consumer in &project.consumers {
		if consumer.block.r#type != BlockType::Consumer {
			continue;
		}
		let name = consumer.block.name.as_str();
		if project.providers.contains_key(name) {
			referenced_providers.insert(name);
		} else {
			orphan_consumer_count += 1;
			missing_provider_set.insert(name);
		}
	}

	let unused_provider_count = project
		.providers
		.len()
		.saturating_sub(referenced_providers.len());
	let missing_providers: Vec<String> = missing_provider_set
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

	let mut template_files: BTreeSet<String> = BTreeSet::new();
	for provider in project.providers.values() {
		template_files.insert(relative_display_path(&provider.file, root));
	}
	let discovered_template_files: Vec<String> = template_files.into_iter().collect();

	let (data_sources, configured_template_dirs, template_hints, template_namespaces) =
		if let Some(cfg) = &loaded_config {
			let mut data_sources: Vec<InfoDataSourceSection> = cfg
				.data
				.iter()
				.map(|(ns, src)| resolve_data_source_info(ns.clone(), src))
				.collect();
			data_sources.sort_by(|a, b| a.namespace.cmp(&b.namespace));

			let mut configured_dirs: Vec<String> =
				cfg.templates.paths.iter().map(display_path).collect();
			configured_dirs.sort();

			let template_hints = template_directory_hints(&cfg.templates.paths);

			let remote_snapshot = cfg
				.templates
				.namespaces
				.values()
				.any(crate::config::TemplateNamespaceSource::is_remote)
				.then(|| load_remote_cache_snapshot(root));
			let template_namespaces: Vec<InfoTemplateNamespaceSection> = cfg
				.templates
				.namespaces
				.iter()
				.map(|(ns, src)| {
					let (cached, resolved_rev, sha256) = if src.is_remote() {
						let status = remote_snapshot
							.as_ref()
							.map(|snap| inspect_remote_namespace_with_snapshot(snap, ns, src));
						(
							status.as_ref().map(|s| s.cached),
							status.as_ref().and_then(|s| s.resolved_rev.clone()),
							status.as_ref().and_then(|s| s.sha256.clone()),
						)
					} else {
						(None, None, None)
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
				data_sources,
				configured_dirs,
				template_hints,
				template_namespaces,
			)
		} else {
			(
				Vec::new(),
				Vec::new(),
				template_directory_hints(&[]),
				Vec::new(),
			)
		};

	let resolved_config_display = config_path
		.as_ref()
		.map_or_else(|| "none".to_string(), display_path);

	let (
		scan_count,
		full_project_hit_count,
		reused_file_count_total,
		reparsed_file_count_total,
		last_scan,
	) = match &cache_inspection.telemetry {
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
	let full_project_hit_rate = ratio_percent_string(full_project_hit_count, scan_count);
	let file_reuse_rate = ratio_percent_string(
		reused_file_count_total,
		reused_file_count_total.saturating_add(reparsed_file_count_total),
	);

	Ok(InfoReport {
		project: InfoProjectSection {
			root: display_path(root),
			resolved_config: resolved_config_display,
		},
		blocks: InfoBlocksSection {
			providers: project.providers.len(),
			consumers: project.consumers.len(),
			orphan_consumers: orphan_consumer_count,
			unused_providers: unused_provider_count,
		},
		data: InfoDataSection {
			namespace_count: data_sources.len(),
			namespaces: data_sources,
		},
		templates: InfoTemplatesSection {
			file_count: discovered_template_files.len(),
			configured_dirs: configured_template_dirs,
			canonical_hints: template_hints,
			discovered_files: discovered_template_files,
			namespaces: template_namespaces,
		},
		diagnostics: InfoDiagnosticsSection {
			total: diagnostic_total,
			errors: diagnostic_errors,
			warnings: diagnostic_warnings,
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
