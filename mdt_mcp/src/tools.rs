//! Tool implementations.
//!
//! Each function runs against a project root that has already been confined to
//! the server root, and builds the tool's JSON payload. Failures that stop a
//! tool from doing its job are returned as [`ToolError`]s and become `isError`
//! results.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;

use mdt_core::BlockType;
use mdt_core::ConsumerEvaluator;
use mdt_core::ExpectedContent;
use mdt_core::MdtError;
use mdt_core::UpdateScope;
use mdt_core::check_project;
use mdt_core::compute_updates;
use mdt_core::content_matches;
use mdt_core::doctor::DoctorStatus;
use mdt_core::has_block_named;
use mdt_core::init::ConfigOutcome;
use mdt_core::init::GitignoreOutcome;
use mdt_core::init::InitReport;
use mdt_core::init::SAMPLE_BLOCK_NAME;
use mdt_core::init::SampleOutcome;
use mdt_core::init::init_project;
use mdt_core::project::ConsumerEntry;
use mdt_core::project::ProjectContext;
use mdt_core::project::ProviderEntry;
use mdt_core::project::TemplateOrigin;
use mdt_core::project::ValidationOptions;
use mdt_core::project::is_markdown_path;
use mdt_core::project::normalize_line_endings;
use mdt_core::project::relative_display_path;
use mdt_core::project::scan_project_with_config;
use mdt_core::project::suggest_similar_provider_names;
use mdt_core::render_provider_for_context;
use mdt_core::write_updates;
use serde_json::Value;

use crate::protocol::CallToolResult;
use crate::response::ConsumerStatus;
use crate::response::ConsumerStatuses;
use crate::response::JsonObj;
use crate::response::ToolError;
use crate::response::check_render_errors_json;
use crate::response::consumer_info_obj;
use crate::response::diagnostics_json;
use crate::response::json_result;
use crate::response::render_failure_message;
use crate::response::slice_render_errors_json;
use crate::response::sort_by_location;
use crate::response::sort_indices;
use crate::response::string_slice_value;
use crate::response::strings_value;
use crate::response::template_warnings_json;
use crate::reuse::MatchKind;
use crate::reuse::NameMatch;
use crate::reuse::content_contains;
use crate::reuse::match_name;

const VALIDATION_FAILED: &str = "mdt::validation";
const BLOCK_NOT_FOUND: &str = "mdt::block_not_found";
const PROVIDER_NOT_FOUND: &str = "mdt::provider_not_found";

// ---------------------------------------------------------------------------
// mdt_check
// ---------------------------------------------------------------------------
#[inline(never)]
pub(crate) fn check(root: &Path, options: &ValidationOptions) -> Result<CallToolResult, ToolError> {
	let ctx = scan_project_with_config(root)?;
	let result = check_project(&ctx)?;
	let (diagnostics, diagnostic_errors) = diagnostics_json(&ctx, root, options);

	let stale_entries: Vec<_> = result
		.stale
		.iter()
		.map(|entry| (relative_display_path(&entry.file, root), entry))
		.collect();
	let stale_order = sort_indices(stale_entries.len(), &mut |a, b| {
		(
			&stale_entries[a].0,
			stale_entries[a].1.line,
			stale_entries[a].1.column,
		)
			.cmp(&(
				&stale_entries[b].0,
				stale_entries[b].1.line,
				stale_entries[b].1.column,
			))
	});
	let stale: Vec<Value> = stale_order
		.into_iter()
		.map(|idx| {
			let (file, entry) = &stale_entries[idx];
			JsonObj::with_capacity(4)
				.str("block_name", &entry.block_name)
				.str("file", file)
				.usize("line", entry.line)
				.usize("column", entry.column)
				.build()
		})
		.collect();

	let mut stale_files: Vec<_> = result
		.stale_files
		.iter()
		.map(|entry| relative_display_path(&entry.file, root))
		.collect();
	stale_files.sort();

	let orphans: Vec<Value> = result
		.orphans
		.iter()
		.map(|orphan| {
			JsonObj::with_capacity(5)
				.str("block_name", &orphan.block_name)
				.string("file", relative_display_path(&orphan.file, root))
				.usize("line", orphan.line)
				.usize("column", orphan.column)
				.set("suggestions", string_slice_value(&orphan.suggestions))
				.build()
		})
		.collect();

	let render_errors = check_render_errors_json(&result, root);
	let mut missing_provider_names = ctx.find_missing_providers();
	missing_provider_names.sort();

	let ok = result.is_ok() && diagnostic_errors == 0;
	let summary = if ok {
		"All consumer blocks are up to date.".to_string()
	} else {
		let problems = count_phrases(&[
			(diagnostic_errors, "validation error(s)"),
			(render_errors.len(), "render error(s)"),
			(stale.len(), "stale consumer block(s)"),
			(stale_files.len(), "stale formatter-normalized file(s)"),
			(
				orphans.len(),
				"orphan consumer(s) with no matching provider",
			),
		]);
		format!("Check found {problems}.")
	};

	Ok(json_result(
		JsonObj::with_capacity(10)
			.bool("ok", ok)
			.str("action", "check")
			.string("summary", summary)
			.values("stale", stale)
			.strings("stale_files", stale_files)
			.values("render_errors", render_errors)
			.values("orphans", orphans)
			.values("diagnostics", diagnostics)
			.values("warnings", template_warnings_json(&result.warnings, root))
			.strings("missing_provider_names", missing_provider_names)
			.build(),
	))
}

// ---------------------------------------------------------------------------
// mdt_doctor
// ---------------------------------------------------------------------------
#[inline(never)]
pub(crate) fn doctor(root: &Path, options: &ValidationOptions) -> CallToolResult {
	let report = mdt_core::doctor::doctor_report(root, options);

	let summary = format!(
		"{} pass, {} warn, {} fail, {} skip",
		report.summary.pass, report.summary.warn, report.summary.fail, report.summary.skip
	);

	let counts = JsonObj::with_capacity(4)
		.usize("pass", report.summary.pass)
		.usize("warn", report.summary.warn)
		.usize("fail", report.summary.fail)
		.usize("skip", report.summary.skip)
		.build();

	let checks: Vec<Value> = report
		.checks
		.into_iter()
		.map(|check| {
			let status = match check.status {
				DoctorStatus::Pass => "pass",
				DoctorStatus::Warn => "warn",
				DoctorStatus::Fail => "fail",
				DoctorStatus::Skip => "skip",
			};
			JsonObj::with_capacity(5)
				.str("id", check.id)
				.str("title", check.title)
				.str("status", status)
				.string("message", check.message)
				.null_or_string("hint", check.hint)
				.build()
		})
		.collect();

	json_result(
		JsonObj::with_capacity(5)
			.bool("ok", report.ok)
			.str("action", "doctor")
			.string("summary", summary)
			.set("counts", counts)
			.values("checks", checks)
			.build(),
	)
}

// ---------------------------------------------------------------------------
// mdt_info
// ---------------------------------------------------------------------------
/// Inspect `root` with [`mdt_core::info::info_report`], the implementation
/// behind `mdt info`, placing the report sections at the top level next to
/// `ok`, `action`, and `summary`.
#[inline(never)]
pub(crate) fn info(root: &Path, options: &ValidationOptions) -> Result<CallToolResult, ToolError> {
	let report = mdt_core::info::info_report(root, options)?;

	let summary = format!(
		"{} provider(s), {} consumer(s), {} orphan consumer(s), {} unused provider(s).",
		report.blocks.providers,
		report.blocks.consumers,
		report.blocks.orphan_consumers,
		report.blocks.unused_providers
	);

	let project = JsonObj::with_capacity(2)
		.string("root", report.project.root)
		.string("resolved_config", report.project.resolved_config)
		.build();

	let blocks = JsonObj::with_capacity(4)
		.usize("providers", report.blocks.providers)
		.usize("consumers", report.blocks.consumers)
		.usize("orphan_consumers", report.blocks.orphan_consumers)
		.usize("unused_providers", report.blocks.unused_providers)
		.build();

	let data_namespaces: Vec<Value> = report
		.data
		.namespaces
		.into_iter()
		.map(|ns| {
			JsonObj::with_capacity(5)
				.string("namespace", ns.namespace)
				.string("location", ns.location)
				.string("kind", ns.kind)
				.string("format", ns.format)
				.bool("explicit_format", ns.explicit_format)
				.build()
		})
		.collect();
	let data = JsonObj::with_capacity(2)
		.usize("namespace_count", report.data.namespace_count)
		.values("namespaces", data_namespaces)
		.build();

	let mut templates_obj = JsonObj::with_capacity(5)
		.usize("file_count", report.templates.file_count)
		.strings("configured_dirs", report.templates.configured_dirs)
		.strings("canonical_hints", report.templates.canonical_hints)
		.strings("discovered_files", report.templates.discovered_files);
	if !report.templates.namespaces.is_empty() {
		let template_namespaces: Vec<Value> = report
			.templates
			.namespaces
			.into_iter()
			.map(|ns| {
				JsonObj::with_capacity(6)
					.string("namespace", ns.namespace)
					.string("kind", ns.kind)
					.string("location", ns.location)
					.opt_bool("cached", ns.cached)
					.opt_string("resolved_rev", ns.resolved_rev)
					.opt_string("sha256", ns.sha256)
					.build()
			})
			.collect();
		templates_obj = templates_obj.values("namespaces", template_namespaces);
	}

	let diagnostics = JsonObj::with_capacity(5)
		.usize("total", report.diagnostics.total)
		.usize("errors", report.diagnostics.errors)
		.usize("warnings", report.diagnostics.warnings)
		.usize(
			"missing_provider_count",
			report.diagnostics.missing_provider_count,
		)
		.strings(
			"missing_provider_names",
			report.diagnostics.missing_provider_names,
		)
		.build();

	let last_scan = match report.cache.last_scan {
		Some(scan) => {
			JsonObj::with_capacity(5)
				.u64("timestamp_unix_ms", scan.timestamp_unix_ms)
				.bool("full_project_hit", scan.full_project_hit)
				.u64("reused_files", scan.reused_files)
				.u64("reparsed_files", scan.reparsed_files)
				.u64("total_files", scan.total_files)
				.build()
		}
		None => Value::Null,
	};
	let cache = JsonObj::with_capacity(15)
		.string("path", report.cache.path)
		.bool("exists", report.cache.artifact.exists)
		.bool("readable", report.cache.artifact.readable)
		.bool("valid", report.cache.artifact.valid)
		.null_or_u32("schema_version", report.cache.schema_version)
		.bool(
			"schema_supported",
			report.cache.compatibility.schema_supported,
		)
		.bool(
			"project_key_matches",
			report.cache.compatibility.project_key_matches,
		)
		.bool(
			"hash_verification_enabled",
			report.cache.compatibility.hash_verification_enabled,
		)
		.u64("scan_count", report.cache.scan_count)
		.u64("full_project_hit_count", report.cache.full_project_hit_count)
		.string("full_project_hit_rate", report.cache.full_project_hit_rate)
		.u64(
			"reused_file_count_total",
			report.cache.reused_file_count_total,
		)
		.u64(
			"reparsed_file_count_total",
			report.cache.reparsed_file_count_total,
		)
		.string("file_reuse_rate", report.cache.file_reuse_rate)
		.set("last_scan", last_scan)
		.build();

	Ok(json_result(
		JsonObj::with_capacity(9)
			.bool("ok", true)
			.str("action", "info")
			.string("summary", summary)
			.set("project", project)
			.set("blocks", blocks)
			.set("data", data)
			.set("templates", templates_obj.build())
			.set("diagnostics", diagnostics)
			.set("cache", cache)
			.build(),
	))
}

// ---------------------------------------------------------------------------
// mdt_update
// ---------------------------------------------------------------------------
#[inline(never)]
pub(crate) fn update(
	root: &Path,
	options: &ValidationOptions,
	dry_run: bool,
	block_names: &[String],
) -> Result<CallToolResult, ToolError> {
	let ctx = scan_project_with_config(root)?;
	let (diagnostics, diagnostic_errors) = diagnostics_json(&ctx, root, options);

	// Like `mdt update`, validation errors stop the update before anything
	// is written — project-wide, even for a block-scoped run.
	if diagnostic_errors > 0 {
		return Err(ToolError::new(
			VALIDATION_FAILED,
			format!(
				"Update refused: fix {diagnostic_errors} validation error(s) first (or silence \
				 them with the matching `ignore_*` option). No files were written."
			),
		)
		.with_detail("dry_run", Value::Bool(dry_run))
		.with_detail("updated_count", Value::from(0usize))
		.with_detail("updated_files", Value::Array(Vec::new()))
		.with_detail("diagnostics", Value::Array(diagnostics)));
	}

	let scope = if block_names.is_empty() {
		UpdateScope::all()
	} else {
		for name in block_names {
			if !has_block_named(&ctx, name) {
				let suggestions: Vec<String> = suggest_similar_provider_names(
					name,
					ctx.project.providers.keys().map(String::as_str),
				)
				.into_iter()
				.map(str::to_string)
				.collect();
				return Err(ToolError::new(
					BLOCK_NOT_FOUND,
					format!("No block named `{name}` found in the project."),
				)
				.with_detail("block_names", string_slice_value(block_names))
				.with_detail("suggestions", strings_value(suggestions)));
			}
		}

		UpdateScope::all().with_blocks(block_names.iter().cloned())
	};

	let updates = compute_updates(&ctx, &scope)?;

	if !dry_run && !updates.updated_files.is_empty() {
		write_updates(&updates)?;
	}

	let mut updated_files: Vec<_> = updates
		.updated_files
		.keys()
		.map(|path| relative_display_path(path, root))
		.collect();
	updated_files.sort();
	let render_errors = slice_render_errors_json(&updates.render_errors, root);
	let mut missing_provider_names = ctx.find_missing_providers();
	missing_provider_names.sort();

	let outcome = match (updated_files.len(), updates.updated_count, dry_run) {
		(0, ..) => "All consumer blocks are already up to date. No changes needed.".to_string(),
		(files, 0, true) => {
			format!("Dry run: would normalize {files} file(s) via formatter integration.")
		}
		(files, 0, false) => format!("Normalized {files} file(s) via formatter integration."),
		(files, blocks, true) => {
			format!("Dry run: would update {blocks} block(s) in {files} file(s).")
		}
		(files, blocks, false) => format!("Updated {blocks} block(s) in {files} file(s)."),
	};

	let summary = match render_errors.len() {
		0 => outcome,
		failed => {
			format!(
				"{outcome} {failed} consumer block(s) failed to render and were left unchanged."
			)
		}
	};

	// `null` when the update is not scoped, so clients can tell "every block"
	// from "the empty set".
	let scoped_block_names = if block_names.is_empty() {
		Value::Null
	} else {
		string_slice_value(block_names)
	};

	Ok(json_result(
		JsonObj::with_capacity(11)
			.bool("ok", render_errors.is_empty())
			.str("action", "update")
			.bool("dry_run", dry_run)
			.set("block_names", scoped_block_names)
			.string("summary", summary)
			.usize("updated_count", updates.updated_count)
			.strings("updated_files", updated_files)
			.values("render_errors", render_errors)
			.values("diagnostics", diagnostics)
			.values("warnings", template_warnings_json(&updates.warnings, root))
			.strings("missing_provider_names", missing_provider_names)
			.build(),
	))
}

// ---------------------------------------------------------------------------
// mdt_list
// ---------------------------------------------------------------------------
#[inline(never)]
pub(crate) fn list(
	root: &Path,
	options: &ValidationOptions,
	include_content: bool,
) -> Result<CallToolResult, ToolError> {
	let ctx = scan_project_with_config(root)?;
	let statuses = ConsumerStatuses::new(&check_project(&ctx)?);
	let (diagnostics, diagnostic_errors) = diagnostics_json(&ctx, root, options);
	let consumers_by_name = consumers_by_provider_name(&ctx);

	let provider_entries: Vec<(&str, &ProviderEntry)> = ctx
		.project
		.providers
		.iter()
		.map(|(name, provider)| (name.as_str(), provider))
		.collect();
	let provider_order = sort_indices(provider_entries.len(), &mut |a, b| {
		provider_entries[a].0.cmp(provider_entries[b].0)
	});

	let providers: Vec<Value> = provider_order
		.into_iter()
		.map(|idx| {
			let (name, provider) = provider_entries[idx];
			JsonObj::with_capacity(8)
				.str("name", name)
				.string("file", relative_display_path(&provider.file, root))
				.usize("line", provider.block.opening.start.line)
				.usize("column", provider.block.opening.start.column)
				.usize(
					"consumer_count",
					consumers_by_name.get(name).map_or(0, Vec::len),
				)
				.opt_str("content", include_content.then(|| provider.content.trim()))
				.opt_str("namespace", provider.namespace.as_deref())
				.opt_str("origin", template_origin_label(provider.origin))
				.build()
		})
		.collect();

	let consumer_refs: Vec<_> = ctx.project.consumers.iter().collect();
	let consumer_entries = sort_by_location(&consumer_refs);
	let mut stale_count = 0usize;
	let consumers: Vec<Value> = consumer_entries
		.into_iter()
		.map(|consumer| {
			let (status, render_error) = statuses.of(consumer);
			if status == ConsumerStatus::Stale {
				stale_count += 1;
			}
			consumer_info_obj(consumer, root, status, render_error).build()
		})
		.collect();

	let counts = format!(
		"{} provider(s), {} consumer(s), {stale_count} stale.",
		providers.len(),
		consumers.len()
	);

	let summary = match diagnostic_errors {
		0 => counts,
		errors => format!("{counts} {errors} validation error(s)."),
	};

	Ok(json_result(
		JsonObj::with_capacity(6)
			.bool("ok", diagnostic_errors == 0)
			.str("action", "list")
			.string("summary", summary)
			.values("providers", providers)
			.values("consumers", consumers)
			.values("diagnostics", diagnostics)
			.build(),
	))
}

// ---------------------------------------------------------------------------
// mdt_find_reuse
// ---------------------------------------------------------------------------
/// What `mdt_find_reuse` searches for.
pub(crate) struct ReuseQuery<'a> {
	pub block_name: Option<&'a str>,
	pub content: Option<&'a str>,
	pub limit: usize,
}

#[inline(never)]
pub(crate) fn find_reuse(root: &Path, query: &ReuseQuery<'_>) -> Result<CallToolResult, ToolError> {
	let ctx = scan_project_with_config(root)?;
	let consumers_by_name = consumers_by_provider_name(&ctx);
	let has_query = query.block_name.is_some() || query.content.is_some();

	let ranked: Vec<_> = ctx
		.project
		.providers
		.iter()
		.filter_map(|(name, provider)| {
			let name_match = query
				.block_name
				.and_then(|block_name| match_name(block_name, name));
			let content_match = query
				.content
				.is_some_and(|content| content_contains(&provider.content, content));
			let (match_kind, distance) = match (name_match, content_match) {
				(Some(NameMatch { kind, distance }), _) => (Some(kind), Some(distance)),
				(None, true) => (Some(MatchKind::Content), None),
				(None, false) if has_query => return None,
				(None, false) => (None, None),
			};

			let consumers = consumers_by_name
				.get(name.as_str())
				.map_or(&[][..], Vec::as_slice);
			Some((
				match_kind,
				distance,
				Reverse(consumers.len()),
				name.as_str(),
				provider,
				consumers,
			))
		})
		.collect();

	let mut order = sort_indices(ranked.len(), &mut |a, b| {
		(ranked[a].0, ranked[a].1, ranked[a].2, ranked[a].3).cmp(&(
			ranked[b].0,
			ranked[b].1,
			ranked[b].2,
			ranked[b].3,
		))
	});
	order.truncate(query.limit);

	let candidates: Vec<Value> = order
		.into_iter()
		.map(|idx| {
			let (match_kind, distance, _, name, provider, consumers) = ranked[idx];
			JsonObj::with_capacity(7)
				.str("name", name)
				.string("file", relative_display_path(&provider.file, root))
				.usize("consumer_count", consumers.len())
				.strings(
					"markdown_files",
					unique_display_paths(
						consumers
							.iter()
							.copied()
							.filter(|consumer| is_markdown_path(&consumer.file)),
						root,
					),
				)
				.strings(
					"code_files",
					unique_display_paths(
						consumers
							.iter()
							.copied()
							.filter(|consumer| !is_markdown_path(&consumer.file)),
						root,
					),
				)
				.null_or_str("match", match_kind.map(MatchKind::as_str))
				.null_or_usize("distance", distance)
				.build()
		})
		.collect();

	let summary = match (has_query, candidates.len()) {
		(false, count) => format!("{count} provider(s), most consumed first."),
		(true, 0) => "No existing provider matches; create a new provider.".to_string(),
		(true, count) => format!("Found {count} matching provider(s), best match first."),
	};

	Ok(json_result(
		JsonObj::with_capacity(8)
			.bool("ok", true)
			.str("action", "find_reuse")
			.string("summary", summary)
			.null_or_str("query", query.block_name)
			.null_or_str("content_query", query.content)
			.str(
				"guidance",
				"Prefer reusing an existing provider when semantics match. Candidates show where \
				 blocks are already consumed in markdown and source files.",
			)
			.values("candidates", candidates)
			.values(
				"next_steps",
				vec![
					Value::String(
						"If a candidate already matches your intent, reuse that block name in new \
						 consumers."
							.to_string(),
					),
					Value::String(
						"If no candidate fits, create a new provider in .templates/ (or another \
						 configured template path)."
							.to_string(),
					),
				],
			)
			.build(),
	))
}

/// The sorted, deduplicated files of `consumers`, relative to `root`.
fn unique_display_paths<'a>(
	consumers: impl Iterator<Item = &'a ConsumerEntry>,
	root: &Path,
) -> Vec<String> {
	let mut paths: Vec<_> = consumers
		.map(|consumer| relative_display_path(&consumer.file, root))
		.collect();
	paths.sort();
	paths.dedup();
	paths
}

// ---------------------------------------------------------------------------
// mdt_get_block and mdt_preview
// ---------------------------------------------------------------------------
fn build_provider_detail(
	ctx: &ProjectContext,
	qualified_name: &str,
	provider: &ProviderEntry,
	consumer_count: usize,
	root: &Path,
) -> (Value, Option<String>) {
	let (rendered_with_project_data, render_error) =
		match render_provider_for_context(ctx, provider) {
			Ok(rendered) => (Some(rendered), None),
			Err(error) => (None, Some(render_failure_message(error))),
		};

	let value = JsonObj::with_capacity(11)
		.str("name", qualified_name)
		.string("file", relative_display_path(&provider.file, root))
		.usize("line", provider.block.opening.start.line)
		.usize("column", provider.block.opening.start.column)
		.set("parameters", string_slice_value(&provider.block.arguments))
		.usize("consumer_count", consumer_count)
		.str("raw_content", &provider.content)
		.null_or_string("rendered_with_project_data", rendered_with_project_data)
		.opt_str("render_error", render_error.as_deref())
		.opt_str("namespace", provider.namespace.as_deref())
		.opt_str("origin", template_origin_label(provider.origin))
		.build();

	(value, render_error)
}

/// Evaluate a single consumer's status and expected rendered content using a
/// shared [`ConsumerEvaluator`] and per-file source cache, avoiding both a
/// full-project check and per-consumer evaluator recreation.
fn evaluate_consumer<'a>(
	ctx: &ProjectContext,
	evaluator: &mut ConsumerEvaluator<'_>,
	sources: &mut HashMap<&'a Path, String>,
	consumer: &'a ConsumerEntry,
	root: &Path,
) -> Result<(ConsumerStatus, Option<String>, Option<String>), ToolError> {
	if consumer.block.r#type == BlockType::Consumer
		&& !ctx.project.providers.contains_key(&consumer.block.name)
	{
		return Ok((ConsumerStatus::Orphan, None, None));
	}

	let source = match sources.entry(consumer.file.as_path()) {
		Entry::Occupied(entry) => entry.into_mut(),
		Entry::Vacant(entry) => entry.insert(read_source(&consumer.file, root)?),
	};

	match evaluator.expected_content(consumer, source) {
		ExpectedContent::Rendered(expected) => {
			let status = if content_matches(&consumer.content, &expected, &ctx.comparison) {
				ConsumerStatus::Current
			} else {
				ConsumerStatus::Stale
			};
			Ok((status, None, Some(expected)))
		}
		ExpectedContent::RenderFailed(message) => {
			Ok((ConsumerStatus::RenderError, Some(message), None))
		}
		// `ExpectedContent::NoProvider` and future non-exhaustive variants.
		_ => Ok((ConsumerStatus::Orphan, None, None)),
	}
}

#[inline(never)]
pub(crate) fn get_block(root: &Path, block_name: &str) -> Result<CallToolResult, ToolError> {
	let ctx = scan_project_with_config(root)?;
	let provider = ctx.project.providers.get(block_name);
	let blocks: Vec<_> = ctx
		.project
		.consumers
		.iter()
		.filter(|consumer| consumer.block.name == block_name)
		.collect();

	if provider.is_none() && blocks.is_empty() {
		return Err(ToolError::new(
			BLOCK_NOT_FOUND,
			format!("No block named `{block_name}` found in the project."),
		)
		.with_detail("block_name", Value::String(block_name.to_string())));
	}

	let blocks = sort_by_location(&blocks);
	let consumer_count = blocks
		.iter()
		.filter(|consumer| consumer.block.r#type == BlockType::Consumer)
		.count();
	let (provider_value, provider_error) = match provider {
		Some(provider) => {
			let (value, error) =
				build_provider_detail(&ctx, block_name, provider, consumer_count, root);
			(value, error)
		}
		None => (Value::Null, None),
	};

	let mut evaluator = ConsumerEvaluator::new(&ctx);
	let mut sources: HashMap<&Path, String> = HashMap::new();
	let mut statuses = Vec::with_capacity(blocks.len());
	let mut consumers = Vec::with_capacity(blocks.len());

	for consumer in blocks {
		let (status, render_error, _) =
			evaluate_consumer(&ctx, &mut evaluator, &mut sources, consumer, root)?;
		statuses.push(status);
		consumers.push(
			consumer_info_obj(consumer, root, status, render_error.as_deref())
				.str("current_content", &consumer.content)
				.build(),
		);
	}

	let (ok, summary) = block_summary(
		block_name,
		provider.is_some(),
		provider_error.as_deref(),
		&statuses,
	);

	Ok(json_result(
		JsonObj::with_capacity(6)
			.bool("ok", ok)
			.str("action", "get_block")
			.string("summary", summary)
			.str("block_name", block_name)
			.set("provider", provider_value)
			.values("consumers", consumers)
			.build(),
	))
}

#[inline(never)]
pub(crate) fn preview(root: &Path, block_name: &str) -> Result<CallToolResult, ToolError> {
	let ctx = scan_project_with_config(root)?;
	let Some(provider) = ctx.project.providers.get(block_name) else {
		return Err(ToolError::new(
			PROVIDER_NOT_FOUND,
			format!("No provider named `{block_name}` found."),
		)
		.with_detail("block_name", Value::String(block_name.to_string())));
	};

	let consumers: Vec<_> = ctx
		.project
		.consumers
		.iter()
		.filter(|consumer| {
			consumer.block.r#type == BlockType::Consumer && consumer.block.name == block_name
		})
		.collect();
	let consumers = sort_by_location(&consumers);

	let mut evaluator = ConsumerEvaluator::new(&ctx);
	let mut sources: HashMap<&Path, String> = HashMap::new();
	let mut statuses = Vec::with_capacity(consumers.len());
	let mut previews = Vec::with_capacity(consumers.len());

	for consumer in consumers {
		let (status, render_error, rendered_content) =
			evaluate_consumer(&ctx, &mut evaluator, &mut sources, consumer, root)?;
		statuses.push(status);
		previews.push(
			consumer_info_obj(consumer, root, status, render_error.as_deref())
				.str("current_content", &consumer.content)
				.null_or_string("rendered_content", rendered_content)
				.build(),
		);
	}

	let (provider_value, provider_error) =
		build_provider_detail(&ctx, block_name, provider, previews.len(), root);
	let (ok, summary) = block_summary(block_name, true, provider_error.as_deref(), &statuses);

	Ok(json_result(
		JsonObj::with_capacity(6)
			.bool("ok", ok)
			.str("action", "preview")
			.string("summary", summary)
			.str("block_name", block_name)
			.set("provider", provider_value)
			.values("consumers", previews)
			.build(),
	))
}

/// Whether a block renders cleanly for every consumer, and a summary
/// describing it.
fn block_summary(
	block_name: &str,
	has_provider: bool,
	provider_error: Option<&str>,
	statuses: &[ConsumerStatus],
) -> (bool, String) {
	let count = |target: ConsumerStatus| {
		statuses
			.iter()
			.filter(|status| **status == target)
			.count()
	};
	let render_errors = count(ConsumerStatus::RenderError);
	let orphans = count(ConsumerStatus::Orphan);

	let mut sentences = vec![if has_provider {
		format!(
			"Provider `{block_name}` has {} consumer(s), {} stale.",
			statuses.len(),
			count(ConsumerStatus::Stale)
		)
	} else {
		format!(
			"No provider named `{block_name}`; {orphans} consumer(s) reference it and cannot be \
			 synced."
		)
	}];

	if let Some(error) = provider_error {
		sentences.push(format!("The provider fails to render: {error}"));
	}

	if render_errors > 0 {
		sentences.push(format!("{render_errors} consumer block(s) fail to render."));
	}

	let ok = provider_error.is_none() && render_errors == 0 && orphans == 0;
	(ok, sentences.join(" "))
}

fn read_source(file: &Path, root: &Path) -> Result<String, ToolError> {
	let content = std::fs::read_to_string(file).map_err(|error| {
		MdtError::ReadFile {
			path: relative_display_path(file, root),
			reason: error.to_string(),
		}
	})?;
	Ok(normalize_line_endings(&content))
}

// ---------------------------------------------------------------------------
// mdt_init
// ---------------------------------------------------------------------------
/// Initialize `root` with [`init_project`], the implementation behind
/// `mdt init`. Paths in the payload are relative to `root`; `root` itself is
/// shown relative to the server root `base`.
#[inline(never)]
pub(crate) fn init(base: &Path, root: &Path) -> Result<CallToolResult, ToolError> {
	let report = init_project(root)?;
	let rel = |path: &Path| relative_display_path(path, root);

	let config = match &report.config {
		ConfigOutcome::Created(file) => {
			JsonObj::with_capacity(2)
				.str("status", "created")
				.string("file", rel(file))
				.build()
		}
		ConfigOutcome::Exists(file) => {
			JsonObj::with_capacity(2)
				.str("status", "exists")
				.string("file", rel(file))
				.build()
		}
		// `ConfigOutcome` is non-exhaustive.
		_ => JsonObj::with_capacity(1).str("status", "unknown").build(),
	};

	let sample = match &report.sample {
		SampleOutcome::CreatedWithReadme { template, readme } => {
			JsonObj::with_capacity(3)
				.str("status", "created_with_readme")
				.string("template", rel(template))
				.string("readme", rel(readme))
				.build()
		}
		SampleOutcome::CreatedWithoutConsumer { template, readme } => {
			JsonObj::with_capacity(3)
				.str("status", "created_without_consumer")
				.string("template", rel(template))
				.string("readme", rel(readme))
				.build()
		}
		SampleOutcome::TemplateExists { template } => {
			JsonObj::with_capacity(2)
				.str("status", "template_exists")
				.string("template", rel(template))
				.build()
		}
		SampleOutcome::ProvidersExist { count } => {
			JsonObj::with_capacity(2)
				.str("status", "providers_exist")
				.usize("provider_count", *count)
				.build()
		}
		// `SampleOutcome` is non-exhaustive.
		_ => JsonObj::with_capacity(1).str("status", "unknown").build(),
	};

	let gitignore = match &report.gitignore {
		GitignoreOutcome::Updated(file) => {
			JsonObj::with_capacity(2)
				.str("status", "updated")
				.string("file", rel(file))
				.build()
		}
		GitignoreOutcome::Created(file) => {
			JsonObj::with_capacity(2)
				.str("status", "created")
				.string("file", rel(file))
				.build()
		}
		GitignoreOutcome::AlreadyIgnored(file) => {
			JsonObj::with_capacity(2)
				.str("status", "already_ignored")
				.string("file", rel(file))
				.build()
		}
		GitignoreOutcome::NotApplicable => {
			JsonObj::with_capacity(1)
				.str("status", "not_applicable")
				.build()
		}
		// `GitignoreOutcome` is non-exhaustive.
		_ => JsonObj::with_capacity(1).str("status", "unknown").build(),
	};

	let written_files: Vec<_> = report.written_files().into_iter().map(rel).collect();

	let root_display = match relative_display_path(root, base) {
		relative if relative.is_empty() => ".".to_string(),
		relative => relative,
	};
	let summary = if written_files.is_empty() {
		format!("mdt is already set up in `{root_display}`; nothing was written.")
	} else {
		format!(
			"Initialized mdt in `{root_display}`: wrote {}.",
			written_files.join(", ")
		)
	};

	Ok(json_result(
		JsonObj::with_capacity(10)
			.bool("ok", true)
			.str("action", "init")
			.string("summary", summary)
			.string("root", root_display)
			.bool("created_root", report.created_root)
			.set("config", config)
			.set("sample", sample)
			.set("gitignore", gitignore)
			.strings("written_files", written_files)
			.strings("next_steps", init_next_steps(&report, root))
			.build(),
	))
}

fn init_next_steps(report: &InitReport, root: &Path) -> Vec<String> {
	let rel = |path: &Path| relative_display_path(path, root);

	match &report.sample {
		SampleOutcome::CreatedWithReadme { template, readme } => {
			vec![
				format!("Open {} to see the synced sample block.", rel(readme)),
				format!("Edit {}, then run mdt_update.", rel(template)),
				"Run mdt_check (or `mdt check` in CI) to catch stale docs.".to_string(),
			]
		}
		SampleOutcome::CreatedWithoutConsumer { template, readme } => {
			// The tags are assembled at runtime: literal tag text in this file
			// would be scanned as a live block by the repository's own
			// `mdt check`.
			let name = SAMPLE_BLOCK_NAME;
			vec![
				format!(
					"Add a consumer to {}: <!-- {{={name}}} --> <!-- {{/{name}}} -->",
					rel(readme)
				),
				format!(
					"Run mdt_update to fill it in (until then mdt_check warns that `{name}` has \
					 no consumers)."
				),
				format!(
					"Replace the sample in {} with your own providers.",
					rel(template)
				),
			]
		}
		_ => {
			vec![
				"Run mdt_list to see the existing providers and consumers.".to_string(),
				"Run mdt_check to verify every consumer is in sync.".to_string(),
			]
		}
	}
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------
fn template_origin_label(origin: TemplateOrigin) -> Option<&'static str> {
	match origin {
		TemplateOrigin::Local => None,
		TemplateOrigin::External => Some("external"),
		TemplateOrigin::Remote => Some("remote"),
		// `TemplateOrigin` is non-exhaustive.
		_ => Some("unknown"),
	}
}

/// Consumer blocks (not inline blocks) grouped by the provider name they
/// reference.
fn consumers_by_provider_name(ctx: &ProjectContext) -> HashMap<&str, Vec<&ConsumerEntry>> {
	let mut grouped: HashMap<&str, Vec<&ConsumerEntry>> = HashMap::new();

	for consumer in &ctx.project.consumers {
		if consumer.block.r#type == BlockType::Consumer {
			grouped
				.entry(consumer.block.name.as_str())
				.or_default()
				.push(consumer);
		}
	}

	grouped
}

/// Join the non-zero counts as `"2 stale consumer block(s), 1 render
/// error(s)"`.
fn count_phrases(counts: &[(usize, &str)]) -> String {
	counts
		.iter()
		.filter(|(count, _)| *count > 0)
		.map(|(count, label)| format!("{count} {label}"))
		.collect::<Vec<_>>()
		.join(", ")
}
