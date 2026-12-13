//! Project health checks shared by `mdt doctor` and the MCP `mdt_doctor` tool.
//!
//! [`doctor_report`] runs the same checks as `mdt doctor`: config discovery
//! and parsing, data sources, template layout, block structure (duplicate
//! providers, orphan consumers, unused providers, parser diagnostics),
//! consumer sync, and cache health. Rendering the report — styled text or
//! JSON — stays with the CLI; this module builds the data.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;

use crate::BlockType;
use crate::MdtConfig;
use crate::MdtError;
use crate::OrphanConsumer;
use crate::check_project;
use crate::project::ConsumerEntry;
use crate::project::DiagnosticKind;
use crate::project::Project;
use crate::project::ProjectCacheInspection;
use crate::project::ProjectContext;
use crate::project::ProviderEntry;
use crate::project::ScanOptions;
use crate::project::ValidationOptions;
use crate::project::inspect_project_cache;
use crate::project::relative_display_path;
use crate::project::scan_project_with_config_detailed;
use crate::project::scan_project_with_options;
use crate::project::suggest_similar_provider_names;
use crate::remote::RemoteFetchOptions;

/// Format a path for user-facing output.
///
/// Forward slashes are used on every platform so printed diagnostics and
/// JSON reports render identically across operating systems.
pub fn display_path(path: impl AsRef<Path>) -> String {
	display_path_inner(path.as_ref())
}

fn display_path_inner(path: &Path) -> String {
	let text = path.to_string_lossy();
	if text.contains('\\') {
		text.replace('\\', "/")
	} else {
		text.into_owned()
	}
}

/// Append a JSON-escaped quoted string to `out` without `serde`.
pub(crate) fn push_json_str(out: &mut String, s: &str) {
	out.push('"');
	for ch in s.chars() {
		match ch {
			'"' => out.push_str("\\\""),
			'\\' => out.push_str("\\\\"),
			'\x08' => out.push_str("\\b"),
			'\x0c' => out.push_str("\\f"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			c if (c as u32) < 0x20 => {
				let _ = write!(out, "\\u{:04x}", c as u32);
			}
			c => out.push(c),
		}
	}
	out.push('"');
}

/// Append a pre-formatted JSON key prefix followed by a JSON-escaped string value.
pub(crate) fn push_json_kv_str(out: &mut String, prefix: &str, value: &str) {
	out.push_str(prefix);
	push_json_str(out, value);
}

/// Build a [`serde_json::Value::Object`] from `(key, value)` pairs without
/// repeating `String::from` / `Map::insert` boilerplate at every call site.
pub(crate) fn json_object(entries: &mut [(&str, serde_json::Value)]) -> serde_json::Value {
	let mut map = serde_json::Map::with_capacity(entries.len());
	for (key, value) in entries {
		map.insert((*key).to_string(), std::mem::take(value));
	}
	serde_json::Value::Object(map)
}

/// The outcome of a doctor check.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum DoctorStatus {
	Pass,
	Warn,
	Fail,
	Skip,
}

impl DoctorStatus {
	/// The fixed-width uppercase tag shown in text output (`PASS`, `WARN`,
	/// `FAIL`, `SKIP`).
	pub fn tag(self) -> &'static str {
		match self {
			Self::Pass => "PASS",
			Self::Warn => "WARN",
			Self::Fail => "FAIL",
			Self::Skip => "SKIP",
		}
	}

	/// The lowercase JSON status string (`"pass"`, `"warn"`, `"fail"`, `"skip"`).
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Pass => "pass",
			Self::Warn => "warn",
			Self::Fail => "fail",
			Self::Skip => "skip",
		}
	}

	/// Convert this status into a JSON string value.
	pub fn to_json_value(self) -> serde_json::Value {
		serde_json::Value::String(self.as_str().to_string())
	}
}

/// One health check: what was inspected, how it ended, and how to fix it.
#[derive(Debug)]
pub struct DoctorCheck {
	pub id: &'static str,
	pub title: &'static str,
	pub status: DoctorStatus,
	pub message: String,
	pub hint: Option<String>,
}

impl DoctorCheck {
	/// Convert this check into a JSON object matching the `mdt doctor --format json` schema.
	pub fn to_json_value(&self) -> serde_json::Value {
		json_object(&mut [
			("id", serde_json::Value::String(self.id.to_string())),
			("title", serde_json::Value::String(self.title.to_string())),
			("status", self.status.to_json_value()),
			("message", serde_json::Value::String(self.message.clone())),
			(
				"hint",
				self.hint.as_ref().map_or(serde_json::Value::Null, |h| {
					serde_json::Value::String(h.clone())
				}),
			),
		])
	}
}

/// How many checks ended in each status.
#[derive(Debug, Default)]
pub struct DoctorSummary {
	pub pass: usize,
	pub warn: usize,
	pub fail: usize,
	pub skip: usize,
}

impl DoctorSummary {
	/// Convert this summary into a JSON object matching the `mdt doctor --format json` schema.
	pub fn to_json_value(&self) -> serde_json::Value {
		json_object(&mut [
			("pass", serde_json::Value::from(self.pass)),
			("warn", serde_json::Value::from(self.warn)),
			("fail", serde_json::Value::from(self.fail)),
			("skip", serde_json::Value::from(self.skip)),
		])
	}
}

/// The full `mdt doctor` outcome.
#[derive(Debug)]
pub struct DoctorReport {
	pub ok: bool,
	pub summary: DoctorSummary,
	pub checks: Vec<DoctorCheck>,
}

impl DoctorReport {
	/// Convert this report into a JSON value matching the `mdt doctor --format json` schema.
	pub fn to_json_value(&self) -> serde_json::Value {
		json_object(&mut [
			("ok", serde_json::Value::Bool(self.ok)),
			("summary", self.summary.to_json_value()),
			(
				"checks",
				serde_json::Value::Array(
					self.checks.iter().map(DoctorCheck::to_json_value).collect(),
				),
			),
		])
	}

	/// Render this report as 2-space pretty-printed JSON in canonical struct
	/// field order (`ok`, `summary`, `checks`).
	pub fn to_json_pretty(&self) -> String {
		let mut out = String::with_capacity(256 + self.checks.len() * 192);
		out.push_str("{\n  \"ok\": ");
		out.push_str(if self.ok { "true" } else { "false" });
		let _ = write!(
			out,
			",\n  \"summary\": {{\n    \"pass\": {},\n    \"warn\": {},\n    \"fail\": {},\n    \
			 \"skip\": {}\n  }},\n  \"checks\": [",
			self.summary.pass, self.summary.warn, self.summary.fail, self.summary.skip
		);

		if self.checks.is_empty() {
			out.push_str("]\n}");
			return out;
		}

		for (idx, check) in self.checks.iter().enumerate() {
			if idx > 0 {
				out.push(',');
			}
			push_json_kv_str(&mut out, "\n    {\n      \"id\": ", check.id);
			push_json_kv_str(&mut out, ",\n      \"title\": ", check.title);
			push_json_kv_str(&mut out, ",\n      \"status\": ", check.status.as_str());
			push_json_kv_str(&mut out, ",\n      \"message\": ", &check.message);
			out.push_str(",\n      \"hint\": ");
			match &check.hint {
				Some(hint) => push_json_str(&mut out, hint),
				None => out.push_str("null"),
			}
			out.push_str("\n    }");
		}

		out.push_str("\n  ]\n}");
		out
	}
}

/// Append one check to `checks`.
pub fn add_doctor_check(
	checks: &mut Vec<DoctorCheck>,
	id: &'static str,
	title: &'static str,
	status: DoctorStatus,
	message: impl Into<String>,
	hint: Option<String>,
) {
	push_doctor_check(checks, id, title, status, message.into(), hint);
}

fn push_doctor_check(
	checks: &mut Vec<DoctorCheck>,
	id: &'static str,
	title: &'static str,
	status: DoctorStatus,
	message: String,
	hint: Option<String>,
) {
	checks.push(DoctorCheck {
		id,
		title,
		status,
		message,
		hint,
	});
}

fn push_check(
	checks: &mut Vec<DoctorCheck>,
	id: &'static str,
	title: &'static str,
	status: DoctorStatus,
	message: Cow<'_, str>,
	hint: Option<&str>,
) {
	push_doctor_check(
		checks,
		id,
		title,
		status,
		message.into_owned(),
		hint.map(str::to_string),
	);
}

/// True when `path` starts with the canonical `.templates` directory.
pub fn is_canonical_template_dir(path: &Path) -> bool {
	path.components()
		.next()
		.is_some_and(|component| component.as_os_str() == ".templates")
}

/// `numerator / denominator` as a percentage with one decimal, or `n/a` when
/// `denominator` is zero.
pub fn ratio_percent_string(numerator: u64, denominator: u64) -> String {
	if denominator == 0 {
		return "n/a".to_string();
	}

	let ratio = (numerator as f64 / denominator as f64) * 100.0;
	let tenths = round_tenths_half_even(ratio);
	format!("{}.{}%", tenths / 10, tenths % 10)
}

/// `round_half_even(x * 10)` evaluated on the exact binary value of the
/// finite, non-negative `x`, i.e. exactly the digits `format!("{x:.1}")`
/// prints, computed with integer math so the exact-precision float
/// formatter (`float_to_decimal_common_exact`) is never linked.
fn round_tenths_half_even(x: f64) -> u128 {
	let bits = x.to_bits();
	let exp_bits = ((bits >> 52) & 0x7ff) as i32;
	let fraction = bits & ((1u64 << 52) - 1);
	let (mantissa, exp) = if exp_bits == 0 {
		(fraction, -1074)
	} else {
		(fraction | (1u64 << 52), exp_bits - 1075)
	};
	// `x * 10 == scaled * 2^exp` exactly; `scaled < 2^57`.
	let scaled = u128::from(mantissa) * 10;
	if exp >= 0 {
		// Ratios of `u64` values stay far below `2^128 / 2^57`.
		return scaled << exp.unsigned_abs().min(70);
	}
	let shift = exp.unsigned_abs();
	if shift > 64 {
		// `scaled / 2^shift < 2^-7`, which rounds to zero.
		return 0;
	}
	let quotient = scaled >> shift;
	let remainder = scaled & ((1u128 << shift) - 1);
	let half = 1u128 << (shift - 1);
	if remainder > half || (remainder == half && quotient & 1 == 1) {
		quotient + 1
	} else {
		quotient
	}
}

fn cache_hash_mode_hint_str(hash_verification_enabled: bool) -> &'static str {
	if hash_verification_enabled {
		"unset `MDT_CACHE_VERIFY_HASH` to compare performance if cache reparses look too high"
	} else {
		"set `MDT_CACHE_VERIFY_HASH=1` to validate cache keys with content hashes while \
		 troubleshooting"
	}
}

/// The troubleshooting hint about `MDT_CACHE_VERIFY_HASH`, whatever its
/// current mode.
pub fn cache_hash_mode_hint(hash_verification_enabled: bool) -> String {
	cache_hash_mode_hint_str(hash_verification_enabled).to_string()
}

/// Consumer blocks whose name matches no provider.
#[allow(clippy::implicit_hasher)]
pub fn count_orphan_consumers(
	providers: &HashMap<String, ProviderEntry>,
	consumers: &[ConsumerEntry],
) -> usize {
	consumers
		.iter()
		.filter(|consumer| consumer.block.r#type == BlockType::Consumer)
		.filter(|consumer| !providers.contains_key(&consumer.block.name))
		.count()
}

/// Providers no consumer block references.
#[allow(clippy::implicit_hasher)]
pub fn count_unused_providers(
	providers: &HashMap<String, ProviderEntry>,
	consumers: &[ConsumerEntry],
) -> usize {
	let referenced: HashSet<&str> = consumers
		.iter()
		.filter(|consumer| consumer.block.r#type == BlockType::Consumer)
		.map(|consumer| consumer.block.name.as_str())
		.collect();
	providers
		.keys()
		.filter(|name| !referenced.contains(name.as_str()))
		.count()
}

/// Describe a consumer whose name matches no provider.
pub fn orphan_description(block_name: &str, location: &str, suggestions: &[String]) -> String {
	let hint = suggestions
		.first()
		.map_or_else(String::new, |name| format!(" (did you mean `{name}`?)"));
	format!("consumer `{block_name}` at {location} has no provider{hint}")
}

/// Render errors in file and position order, so output is stable.
pub fn sorted_render_errors<'a>(
	result: &'a crate::CheckResult,
	root: &Path,
) -> Vec<&'a crate::RenderError> {
	let errors = &result.render_errors;
	// Compute each display path once instead of twice per comparison.
	let rels: Vec<String> = errors
		.iter()
		.map(|error| relative_display_path(&error.file, root))
		.collect();
	let order = crate::sort::sort_indices(errors.len(), &mut |a, b| {
		let (ea, eb) = (&errors[a], &errors[b]);
		rels[a].cmp(&rels[b]).then_with(|| {
			(ea.line, ea.column, ea.block_name.as_str()).cmp(&(
				eb.line,
				eb.column,
				eb.block_name.as_str(),
			))
		})
	});
	order.into_iter().map(|idx| &errors[idx]).collect()
}

/// How to fix a diagnostic, shown as miette help text.
pub fn diagnostic_help(kind: &DiagnosticKind) -> String {
	match kind {
		DiagnosticKind::UnclosedBlock { name } => {
			format!(
				"add `<!-- {{/{name}}} -->` to close this block, or, if a nearby closing tag has \
				 a different name, fix the misspelled tag so the names match"
			)
		}
		DiagnosticKind::UnknownTransformer { .. } => {
			format!(
				"available transformers: {}",
				crate::TransformerType::NAMES.join(", ")
			)
		}
		DiagnosticKind::InvalidTransformerArgs { .. } => {
			"check the transformer documentation for the correct number of arguments".to_string()
		}
		DiagnosticKind::UnusedProvider { name } => {
			format!(
				"add a consumer block `<!-- {{={name}}} -->...<!-- {{/{name}}} -->`, remove the \
				 unused provider, or pass `--ignore-unused-blocks`"
			)
		}
		DiagnosticKind::UnmatchedClosingTag { name } => {
			format!(
				"if an opening tag nearby is misspelled, rename one of the two tags so they \
				 match; otherwise remove `<!-- {{/{name}}} -->`"
			)
		}
		DiagnosticKind::InvalidTag { .. } => {
			"write the sigil directly after `{` (`{@name}`, `{=name}`, `{~name}`, `{/name}`) and \
			 use a name matching `[A-Za-z_][A-Za-z0-9_-]*`; pass `--ignore-invalid-names` to skip \
			 this check"
				.to_string()
		}
		DiagnosticKind::NestedBlock { outer, inner } => {
			format!(
				"move `{inner}` outside `{outer}`: `mdt update` replaces everything between a \
				 consumer's tags, and a provider's tags would be copied into every consumer"
			)
		}
		DiagnosticKind::ProviderOutsideTemplate { name } => {
			format!(
				"move this block into a `*.t.md` template file, or reference an existing provider \
				 here with `<!-- {{={name}}} -->`"
			)
		}
	}
}

/// Run every `mdt doctor` check against `root` and build the report.
///
/// `options` mirrors the CLI's `--ignore-*` flags for the checks that classify
/// parser diagnostics. The report is data only; rendering it is up to the
/// caller.
pub fn doctor_report(root: &Path, options: &ValidationOptions) -> DoctorReport {
	doctor_report_with_remote_options(root, options, RemoteFetchOptions::default())
}

/// Run every `mdt doctor` check against `root` with explicit remote fetch
/// options (`--offline`, `--refresh`, `--frozen`).
pub fn doctor_report_with_remote_options(
	root: &Path,
	options: &ValidationOptions,
	remote_options: RemoteFetchOptions,
) -> DoctorReport {
	let mut checks = Vec::with_capacity(12);

	let config_path = MdtConfig::resolve_path(root);
	let (config, config_error) = match &config_path {
		Some(path) => {
			match MdtConfig::load_from_file(root, path) {
				Ok(config) => (Some(config), None),
				Err(error) => (None, Some(error)),
			}
		}
		None => (None, None),
	};

	let loaded_data = add_config_and_data_checks(
		&mut checks,
		root,
		config_path.as_deref(),
		config.as_ref(),
		config_error.as_ref(),
	);

	let template_paths: &[PathBuf] = config
		.as_ref()
		.map_or(&[], |cfg| cfg.templates.paths.as_slice());
	add_template_layout_check(&mut checks, root, template_paths);

	let mut scan_options = ScanOptions::from_config(config.as_ref());
	scan_options.remote_options = remote_options;
	// Block checks scan without loading `[data]`, so a broken data file does
	// not hide unrelated block problems. When config parsed cleanly, reuse the
	// cache inspection returned alongside the scan to avoid reading the index
	// cache manifest twice.
	let (scan_result, cache_inspection) = if config_error.is_none() {
		match scan_project_with_config_detailed(root, remote_options, false, true) {
			Ok((ctx, cache)) => (Ok(ctx.project), Some(cache)),
			Err(error) => (Err(error), None),
		}
	} else {
		(scan_project_with_options(root, &scan_options), None)
	};

	let sync_check_result = match scan_result {
		Ok(project) => {
			if let Some(cfg) = config.as_ref() {
				add_remote_templates_check(&mut checks, root, cfg);
			}

			match (config_error, loaded_data) {
				(None, Ok(data)) => {
					let ctx = ProjectContext::from_parts(root.to_path_buf(), project, data, config);
					let check_res = check_project(&ctx).map_err(|e| e.to_string());
					let precomputed_orphans = check_res.as_ref().ok().map(|r| r.orphans.as_slice());
					add_block_checks(
						&mut checks,
						&ctx.project,
						root,
						options,
						precomputed_orphans,
					);
					check_res
				}
				(Some(err), _) => {
					add_block_checks(&mut checks, &project, root, options, None);
					Err(err.to_string())
				}
				(None, Err(err)) => {
					add_block_checks(&mut checks, &project, root, options, None);
					Err(err)
				}
			}
		}
		Err(error) => {
			let err_text = add_scan_failure_checks(&mut checks, error);
			Err(config_error.map_or(err_text, |err| err.to_string()))
		}
	};

	add_sync_check(&mut checks, root, sync_check_result);

	let cache = cache_inspection.unwrap_or_else(|| inspect_project_cache(root, &scan_options));
	add_cache_checks(&mut checks, &cache);

	let mut summary = DoctorSummary::default();
	for check in &checks {
		match check.status {
			DoctorStatus::Pass => summary.pass += 1,
			DoctorStatus::Warn => summary.warn += 1,
			DoctorStatus::Fail => summary.fail += 1,
			DoctorStatus::Skip => summary.skip += 1,
		}
	}

	DoctorReport {
		ok: summary.fail == 0,
		summary,
		checks,
	}
}

fn add_config_and_data_checks(
	checks: &mut Vec<DoctorCheck>,
	root: &Path,
	config_path: Option<&Path>,
	config: Option<&MdtConfig>,
	config_error: Option<&MdtError>,
) -> Result<HashMap<String, serde_json::Value>, String> {
	let (status, message, hint) = match config_path {
		Some(path) => {
			(
				DoctorStatus::Pass,
				Cow::Owned(format!("resolved config at {}", display_path(path))),
				None,
			)
		}
		None => {
			(
				DoctorStatus::Warn,
				Cow::Borrowed("no config file found (using defaults)"),
				Some(
					"create `mdt.toml`, `.mdt.toml`, or `.config/mdt.toml` to define data and \
					 scan rules",
				),
			)
		}
	};
	push_check(
		checks,
		"config_discovery",
		"Config Discovery",
		status,
		message,
		hint,
	);

	if let Some(error) = config_error {
		push_check(
			checks,
			"config_parse",
			"Config Parse",
			DoctorStatus::Fail,
			Cow::Owned(format!("failed to parse config: {error}")),
			Some("fix TOML syntax and section structure in the discovered config file"),
		);
	}

	let (status, message, hint, result) = match config {
		Some(config) if config.data.is_empty() => {
			(
				DoctorStatus::Pass,
				Cow::Borrowed("no data namespaces configured"),
				None,
				Ok(HashMap::new()),
			)
		}
		Some(config) => {
			match config.load_data(root) {
				Ok(loaded_data) => {
					let count = loaded_data.len();
					(
						DoctorStatus::Pass,
						Cow::Owned(format!("loaded {count} namespace(s) successfully")),
						None,
						Ok(loaded_data),
					)
				}
				Err(error) => {
					let err_text = error.to_string();
					(
						DoctorStatus::Fail,
						Cow::Owned(format!(
							"failed to load configured data sources: {err_text}"
						)),
						Some(
							"verify data file paths, script commands, formats, and parse validity \
							 for each [data] namespace",
						),
						Err(err_text),
					)
				}
			}
		}
		None => {
			(
				DoctorStatus::Skip,
				Cow::Borrowed("skipped because no valid config was loaded"),
				Some("add a config file to enable explicit data source validation"),
				Ok(HashMap::new()),
			)
		}
	};
	push_check(
		checks,
		"data_sources",
		"Data Sources",
		status,
		message,
		hint,
	);
	result
}

fn add_template_layout_check(
	checks: &mut Vec<DoctorCheck>,
	root: &Path,
	template_paths: &[PathBuf],
) {
	let (status, message, hint) = if template_paths
		.iter()
		.any(|path| is_canonical_template_dir(path))
	{
		(
			DoctorStatus::Pass,
			Cow::Borrowed("using canonical `.templates/` layout"),
			None,
		)
	} else if root.join(".templates").is_dir() {
		(
			DoctorStatus::Pass,
			Cow::Borrowed("found `.templates/` directory"),
			None,
		)
	} else if !template_paths.is_empty() {
		let configured = template_paths
			.iter()
			.map(display_path)
			.collect::<Vec<_>>()
			.join(", ");
		(
			DoctorStatus::Warn,
			Cow::Owned(format!("configured template directories: {configured}")),
			Some("prefer `.templates/` as the canonical location for template files"),
		)
	} else if root.join("templates").is_dir() {
		(
			DoctorStatus::Warn,
			Cow::Borrowed("using legacy `templates/` directory"),
			Some("consider moving templates to `.templates/` for consistency"),
		)
	} else {
		(
			DoctorStatus::Pass,
			Cow::Borrowed("using default template discovery (`*.t.md`)"),
			None,
		)
	};
	push_check(
		checks,
		"template_layout",
		"Template Layout",
		status,
		message,
		hint,
	);
}

fn add_remote_templates_check(checks: &mut Vec<DoctorCheck>, root: &Path, cfg: &MdtConfig) {
	let remote_namespaces: Vec<_> = cfg
		.templates
		.namespaces
		.iter()
		.filter(|(_, src)| src.is_remote())
		.collect();
	if remote_namespaces.is_empty() {
		return;
	}

	let locked = crate::remote::load_lockfile(root).ok().flatten();
	let unlocked: Vec<&str> = remote_namespaces
		.iter()
		.filter_map(|(ns, src)| {
			let pinned_in_config = match src {
				crate::config::TemplateNamespaceSource::Git(g) => g.rev.is_some(),
				crate::config::TemplateNamespaceSource::Url(u) => u.sha256.is_some(),
				_ => true,
			};
			let pinned_in_lock = locked
				.as_ref()
				.is_some_and(|l| l.namespaces.contains_key(ns.as_str()));
			(!pinned_in_config && !pinned_in_lock).then_some(ns.as_str())
		})
		.collect();

	let (status, message, hint) = if unlocked.is_empty() {
		(
			DoctorStatus::Pass,
			Cow::Owned(format!(
				"{} remote template namespace(s) cached and pinned",
				remote_namespaces.len()
			)),
			None,
		)
	} else {
		(
			DoctorStatus::Warn,
			Cow::Owned(format!(
				"{} remote template namespace(s) cached, {} unpinned: {}",
				remote_namespaces.len(),
				unlocked.len(),
				unlocked.join(", ")
			)),
			Some(
				"run `mdt fetch` to pin resolved commits/checksums in `mdt.lock`, or set \
				 `rev`/`sha256` in mdt.toml",
			),
		)
	};
	push_check(
		checks,
		"remote_templates",
		"Remote Templates",
		status,
		message,
		hint,
	);
}

#[cold]
#[inline(never)]
fn add_scan_failure_checks(checks: &mut Vec<DoctorCheck>, error: MdtError) -> String {
	let err_text = error.to_string();
	let (id, title, message, hint) = match error {
		MdtError::DuplicateProvider {
			name,
			first_file,
			second_file,
		} => {
			(
				"duplicate_providers",
				"Duplicate Providers",
				format!("provider `{name}` is declared in `{first_file}` and `{second_file}`"),
				"rename one provider to a unique name or mount its directory under \
				 `[templates.namespaces]` in mdt.toml",
			)
		}
		other => {
			(
				"project_scan",
				"Project Scan",
				format!("project scan failed: {other}"),
				"fix scan/config errors first, then rerun `mdt doctor`",
			)
		}
	};
	push_check(
		checks,
		id,
		title,
		DoctorStatus::Fail,
		Cow::Owned(message),
		Some(hint),
	);

	for (skip_id, skip_title) in [
		("orphan_consumers", "Orphan Consumers"),
		("unused_providers", "Unused Providers"),
		("parser_diagnostics", "Parser Diagnostics"),
	] {
		push_check(
			checks,
			skip_id,
			skip_title,
			DoctorStatus::Skip,
			Cow::Borrowed("skipped because project scan did not complete"),
			None,
		);
	}

	err_text
}

fn add_cache_checks(checks: &mut Vec<DoctorCheck>, cache: &ProjectCacheInspection) {
	let (status, message, hint) = if !cache.artifact.exists {
		(
			DoctorStatus::Warn,
			Cow::Owned(format!(
				"cache artifact not found at {}",
				display_path(&cache.path)
			)),
			Some("run `mdt check` or `mdt info` to trigger a scan and write the cache artifact"),
		)
	} else if !cache.artifact.readable {
		(
			DoctorStatus::Fail,
			Cow::Owned(format!(
				"cache artifact exists but is not readable: {}",
				display_path(&cache.path)
			)),
			Some("verify filesystem permissions for `.mdt/cache/`"),
		)
	} else if !cache.artifact.valid {
		let msg = match cache.schema_version {
			Some(version) => {
				Cow::Owned(format!(
					"cache artifact is invalid for current schema (found version {version})"
				))
			}
			None => {
				Cow::Borrowed(
					"cache artifact is invalid for current schema (found version unknown)",
				)
			}
		};
		(
			DoctorStatus::Fail,
			msg,
			Some(
				"remove `.mdt/cache/index-v2.json` and rerun `mdt check` to rebuild clean cache \
				 metadata",
			),
		)
	} else if !cache.compatibility.project_key_matches {
		(
			DoctorStatus::Warn,
			Cow::Borrowed("cache artifact is readable but keyed for different scan options"),
			Some(
				"this is normal after config changes; rerun scans with stable options to rebuild \
				 cache history",
			),
		)
	} else {
		(
			DoctorStatus::Pass,
			Cow::Owned(format!(
				"cache artifact is readable and valid at {}",
				display_path(&cache.path)
			)),
			None,
		)
	};
	push_check(
		checks,
		"cache_artifact",
		"Cache Artifact",
		status,
		message,
		hint,
	);

	let hash_hint = cache_hash_mode_hint_str(cache.compatibility.hash_verification_enabled);
	let hash_mode_message = if cache.compatibility.hash_verification_enabled {
		"content-hash verification enabled (`MDT_CACHE_VERIFY_HASH` set)"
	} else {
		"content-hash verification disabled (mtime + size fingerprints only)"
	};
	push_check(
		checks,
		"cache_hash_mode",
		"Cache Hash Mode",
		DoctorStatus::Pass,
		Cow::Borrowed(hash_mode_message),
		Some(hash_hint),
	);

	let (status, message, hint) = match &cache.telemetry {
		None => {
			(
				DoctorStatus::Skip,
				Cow::Borrowed("cache telemetry unavailable"),
				Some(
					"ensure cache artifact is valid, then run `mdt info` or `mdt check` a few \
					 times to gather telemetry",
				),
			)
		}
		Some(telemetry) => {
			let total_files = telemetry
				.reused_file_count_total
				.saturating_add(telemetry.reparsed_file_count_total);
			if telemetry.scan_count < 3 || total_files == 0 {
				(
					DoctorStatus::Skip,
					Cow::Borrowed(
						"insufficient history for trend analysis (need at least 3 scans)",
					),
					None,
				)
			} else if telemetry.reparsed_file_count_total
				> telemetry.reused_file_count_total.saturating_mul(3)
			{
				let reparse_rate =
					ratio_percent_string(telemetry.reparsed_file_count_total, total_files);
				(
					DoctorStatus::Warn,
					Cow::Owned(format!(
						"high reparse trend: {} reparsed vs {} reused ({reparse_rate} reparsed)",
						telemetry.reparsed_file_count_total, telemetry.reused_file_count_total
					)),
					Some(hash_hint),
				)
			} else {
				let reuse_rate =
					ratio_percent_string(telemetry.reused_file_count_total, total_files);
				(
					DoctorStatus::Pass,
					Cow::Owned(format!(
						"healthy cache trend: {} reused vs {} reparsed ({reuse_rate} reused)",
						telemetry.reused_file_count_total, telemetry.reparsed_file_count_total
					)),
					None,
				)
			}
		}
	};
	push_check(
		checks,
		"cache_efficiency",
		"Cache Efficiency",
		status,
		message,
		hint,
	);
}

type OrphanSummaryItem<'a> = (&'a Path, usize, usize, &'a str, Option<&'a [String]>);

/// Keep up to 5 smallest orphans in stable `(file, line)` order without
/// allocating or sorting the full orphan list.
fn push_top_orphan<'a>(top: &mut Vec<OrphanSummaryItem<'a>>, entry: OrphanSummaryItem<'a>) {
	let pos = top
		.iter()
		.take_while(|item| (item.0, item.1) <= (entry.0, entry.1))
		.count();
	if pos < 5 {
		top.insert(pos, entry);
		top.truncate(5);
	}
}

/// Checks that only need the scanned blocks: provider uniqueness, orphan
/// consumers, unused providers, and parser diagnostics.
///
/// Runs a single pass over `project.consumers` to compute unused provider
/// counts (and orphan consumers when `precomputed_orphans` is `None`).
fn add_block_checks(
	checks: &mut Vec<DoctorCheck>,
	project: &Project,
	root: &Path,
	options: &ValidationOptions,
	precomputed_orphans: Option<&[OrphanConsumer]>,
) {
	push_check(
		checks,
		"duplicate_providers",
		"Duplicate Providers",
		DoctorStatus::Pass,
		Cow::Borrowed("provider names are unique"),
		None,
	);

	let mut referenced_providers: HashSet<&str> = HashSet::with_capacity(project.providers.len());
	let mut orphan_total = 0usize;
	let mut top_orphans: Vec<OrphanSummaryItem<'_>> = Vec::new();
	for consumer in &project.consumers {
		if consumer.block.r#type != BlockType::Consumer {
			continue;
		}
		let name = consumer.block.name.as_str();
		if project.providers.contains_key(name) {
			referenced_providers.insert(name);
		} else if precomputed_orphans.is_none() {
			orphan_total += 1;
			let start = &consumer.block.opening.start;
			push_top_orphan(
				&mut top_orphans,
				(
					consumer.file.as_path(),
					start.line,
					start.column,
					name,
					None,
				),
			);
		}
	}

	if let Some(orphans) = precomputed_orphans {
		orphan_total = orphans.len();
		for orphan in orphans {
			push_top_orphan(
				&mut top_orphans,
				(
					orphan.file.as_path(),
					orphan.line,
					orphan.column,
					orphan.block_name.as_str(),
					Some(orphan.suggestions.as_slice()),
				),
			);
		}
	}

	let (status, message, hint) = if orphan_total == 0 {
		(
			DoctorStatus::Pass,
			Cow::Borrowed("every consumer block has a provider"),
			None,
		)
	} else {
		let described: Vec<String> = top_orphans
			.into_iter()
			.map(
				|(file, line, column, block_name, precomputed_suggestions)| {
					let location = format!("{}:{line}:{column}", relative_display_path(file, root));
					if let Some(suggestions) = precomputed_suggestions {
						orphan_description(block_name, &location, suggestions)
					} else {
						let suggestions: Vec<String> = suggest_similar_provider_names(
							block_name,
							project.providers.keys().map(String::as_str),
						)
						.into_iter()
						.map(str::to_string)
						.collect();
						orphan_description(block_name, &location, &suggestions)
					}
				},
			)
			.collect();
		let more = orphan_total.saturating_sub(described.len());
		let mut msg = format!(
			"{orphan_total} consumer block(s) have no provider: {}",
			described.join("; ")
		);
		if more > 0 {
			let _ = write!(msg, "; and {more} more");
		}
		let hint = if project.providers.is_empty() {
			"no providers were found at all: mdt only reads providers from `*.t.md` files, so \
			 check that your template files end in `.t.md`"
		} else {
			"rename the consumers to match a provider, or define the providers in `*.t.md` files"
		};
		(DoctorStatus::Fail, Cow::Owned(msg), Some(hint))
	};
	push_check(
		checks,
		"orphan_consumers",
		"Orphan Consumers",
		status,
		message,
		hint,
	);

	let unused_provider_count = project
		.providers
		.len()
		.saturating_sub(referenced_providers.len());

	let (status, message, hint) = if unused_provider_count == 0 {
		(
			DoctorStatus::Pass,
			Cow::Borrowed("all providers have at least one consumer"),
			None,
		)
	} else {
		(
			DoctorStatus::Warn,
			Cow::Owned(format!(
				"found {unused_provider_count} unused provider block(s)"
			)),
			Some("reuse existing providers from consumer blocks or remove dead templates"),
		)
	};
	push_check(
		checks,
		"unused_providers",
		"Unused Providers",
		status,
		message,
		hint,
	);

	// Unused providers have their own check above. Find counts and the first
	// error (or first warning if there are no errors) in one pass.
	let mut errors = 0usize;
	let mut warnings = 0usize;
	let mut first_error = None;
	let mut first_warning = None;
	for diag in &project.diagnostics {
		if matches!(diag.kind, DiagnosticKind::UnusedProvider { .. }) || diag.is_ignored(options) {
			continue;
		}
		if diag.is_error(options) {
			errors += 1;
			if first_error.is_none() {
				first_error = Some(diag);
			}
		} else {
			warnings += 1;
			if first_warning.is_none() {
				first_warning = Some(diag);
			}
		}
	}

	let Some(first) = first_error.or(first_warning) else {
		push_check(
			checks,
			"parser_diagnostics",
			"Parser Diagnostics",
			DoctorStatus::Pass,
			Cow::Borrowed("no parser diagnostics found"),
			None,
		);
		return;
	};

	let status = if errors > 0 {
		DoctorStatus::Fail
	} else {
		DoctorStatus::Warn
	};
	let help = diagnostic_help(&first.kind);
	push_doctor_check(
		checks,
		"parser_diagnostics",
		"Parser Diagnostics",
		status,
		format!(
			"{errors} error(s), {warnings} warning(s); first: {}:{}:{} {}",
			relative_display_path(&first.file, root),
			first.line,
			first.column,
			first.message()
		),
		Some(format!("{help}. Run `mdt check` to see every diagnostic")),
	);
}

/// Report render errors and sync status from the project check result.
fn add_sync_check(
	checks: &mut Vec<DoctorCheck>,
	root: &Path,
	result: Result<crate::CheckResult, String>,
) {
	let (status, message, hint) = match result {
		Err(error) => {
			(
				DoctorStatus::Skip,
				Cow::Owned(format!(
					"skipped because the project could not be rendered: {error}"
				)),
				None,
			)
		}
		Ok(result) => {
			if let Some(error) = sorted_render_errors(&result, root).first() {
				(
					DoctorStatus::Fail,
					Cow::Owned(format!(
						"{} render error(s); first: block `{}` at {}:{}:{}: {}",
						result.render_errors.len(),
						error.block_name,
						relative_display_path(&error.file, root),
						error.line,
						error.column,
						error.message
					)),
					Some("fix the provider template, then run `mdt update`"),
				)
			} else if !result.stale.is_empty() || !result.stale_files.is_empty() {
				(
					DoctorStatus::Warn,
					Cow::Owned(format!(
						"{} stale consumer block(s), {} stale formatted file(s)",
						result.stale.len(),
						result.stale_files.len()
					)),
					Some("run `mdt update`, then `mdt check`"),
				)
			} else {
				(
					DoctorStatus::Pass,
					Cow::Borrowed("every linked consumer renders and is up to date"),
					None,
				)
			}
		}
	};
	push_check(
		checks,
		"consumer_sync",
		"Consumer Sync",
		status,
		message,
		hint,
	);
}
