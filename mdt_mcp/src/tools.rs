//! Tool implementations.
//!
//! Each function runs against a project root that has already been confined to
//! the server root, and builds the tool's JSON payload. Failures that stop a
//! tool from doing its job are returned as [`ToolError`]s and become `isError`
//! results.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt::Write as _;
use std::path::Path;

use mdt_core::BlockType;
use mdt_core::ConsumerEvaluator;
use mdt_core::ExpectedContent;
use mdt_core::MdtError;
use mdt_core::UpdateScope;
use mdt_core::check_project;
use mdt_core::compute_updates;
use mdt_core::content_matches;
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
use mdt_core::sort::sort_indices;
use mdt_core::sort::sort_strings;
use mdt_core::write_updates;
use serde_json::Value;

use crate::protocol::CallToolResult;
use crate::response::ConsumerStatus;
use crate::response::ConsumerStatuses;
use crate::response::JsonObj;
use crate::response::ToolError;
use crate::response::consumer_info_obj;
use crate::response::diagnostics_json;
use crate::response::render_errors_json;
use crate::response::render_failure_message;
use crate::response::sort_by_location;
use crate::response::str_slice_value;
use crate::response::string_slice_value;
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

	let mut stale_entries = Vec::with_capacity(result.stale.len());
	for entry in &result.stale {
		stale_entries.push((relative_display_path(&entry.file, root), entry));
	}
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
	let mut stale = Vec::with_capacity(stale_order.len());
	for idx in stale_order {
		let (file, entry) = &stale_entries[idx];
		let mut obj = JsonObj::new();
		obj.block_location(&entry.block_name, file, entry.line, entry.column);
		stale.push(obj.build());
	}

	let mut stale_files = Vec::with_capacity(result.stale_files.len());
	for entry in &result.stale_files {
		stale_files.push(relative_display_path(&entry.file, root));
	}
	sort_strings(&mut stale_files);

	let mut orphans = Vec::with_capacity(result.orphans.len());
	for orphan in &result.orphans {
		let mut obj = JsonObj::new();
		obj.str("block_name", &orphan.block_name)
			.rel_location(&orphan.file, root, orphan.line, orphan.column)
			.string_slice("suggestions", &orphan.suggestions);
		orphans.push(obj.build());
	}

	let render_errors = render_errors_json(&result.render_errors, root);
	let mut missing_provider_names = ctx.find_missing_providers();
	sort_strings(&mut missing_provider_names);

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

	let mut obj = JsonObj::tool_response(ok, "check", summary);
	obj.values("stale", stale)
		.strings("stale_files", stale_files)
		.values("render_errors", render_errors)
		.values("orphans", orphans)
		.values("diagnostics", diagnostics)
		.values("warnings", template_warnings_json(&result.warnings, root))
		.strings("missing_provider_names", missing_provider_names);
	Ok(obj.finish_tool())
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

	let mut obj = JsonObj::from_json_str(&report.to_json_pretty());
	if let Some(counts) = obj.remove("summary") {
		obj.set("counts", counts);
	}
	obj.bool("ok", report.ok)
		.str("action", "doctor")
		.string("summary", summary);
	obj.finish_tool()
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

	let mut obj = JsonObj::from_json_str(&report.to_json_pretty());
	obj.bool("ok", true)
		.str("action", "info")
		.string("summary", summary);
	Ok(obj.finish_tool())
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
				let suggestions = suggest_similar_provider_names(
					name,
					ctx.project.providers.keys().map(String::as_str),
				);
				return Err(ToolError::new(
					BLOCK_NOT_FOUND,
					format!("No block named `{name}` found in the project."),
				)
				.with_detail("block_names", string_slice_value(block_names))
				.with_detail("suggestions", str_slice_value(&suggestions)));
			}
		}

		UpdateScope::all().with_blocks(block_names.iter().cloned())
	};

	let updates = compute_updates(&ctx, &scope)?;

	if !dry_run && !updates.updated_files.is_empty() {
		write_updates(&updates)?;
	}

	let mut updated_files = Vec::with_capacity(updates.updated_files.len());
	for path in updates.updated_files.keys() {
		updated_files.push(relative_display_path(path, root));
	}
	sort_strings(&mut updated_files);
	let render_errors = render_errors_json(&updates.render_errors, root);
	let mut missing_provider_names = ctx.find_missing_providers();
	sort_strings(&mut missing_provider_names);

	let outcome = if updated_files.is_empty() {
		"All consumer blocks are already up to date. No changes needed.".to_string()
	} else {
		let prefix = if dry_run { "Dry run: would " } else { "" };
		let files = updated_files.len();
		if updates.updated_count == 0 {
			let verb = if dry_run { "normalize" } else { "Normalized" };
			format!("{prefix}{verb} {files} file(s) via formatter integration.")
		} else {
			let verb = if dry_run { "update" } else { "Updated" };
			format!(
				"{prefix}{verb} {} block(s) in {files} file(s).",
				updates.updated_count
			)
		}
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

	let mut obj = JsonObj::tool_response(render_errors.is_empty(), "update", summary);
	obj.bool("dry_run", dry_run)
		.set("block_names", scoped_block_names)
		.usize("updated_count", updates.updated_count)
		.strings("updated_files", updated_files)
		.values("render_errors", render_errors)
		.values("diagnostics", diagnostics)
		.values("warnings", template_warnings_json(&updates.warnings, root))
		.strings("missing_provider_names", missing_provider_names);
	Ok(obj.finish_tool())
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

	let mut provider_entries = Vec::with_capacity(ctx.project.providers.len());
	for (name, provider) in &ctx.project.providers {
		provider_entries.push((name.as_str(), provider));
	}
	let provider_order = sort_indices(provider_entries.len(), &mut |a, b| {
		provider_entries[a].0.cmp(provider_entries[b].0)
	});

	let mut providers = Vec::with_capacity(provider_order.len());
	for idx in provider_order {
		let (name, provider) = provider_entries[idx];
		let count = consumers_by_name.get(name).map_or(0, Vec::len);
		let mut obj = provider_base_obj(name, provider, count, root);
		obj.opt_str("content", include_content.then(|| provider.content.trim()));
		providers.push(obj.build());
	}

	let mut consumer_refs = Vec::with_capacity(ctx.project.consumers.len());
	for consumer in &ctx.project.consumers {
		consumer_refs.push(consumer);
	}
	let consumer_entries = sort_by_location(&consumer_refs);
	let mut stale_count = 0usize;
	let mut consumers = Vec::with_capacity(consumer_entries.len());
	for consumer in consumer_entries {
		let (status, render_error) = statuses.of(consumer);
		if status == ConsumerStatus::Stale {
			stale_count += 1;
		}
		consumers.push(consumer_info_obj(consumer, root, status, render_error).build());
	}

	let counts = format!(
		"{} provider(s), {} consumer(s), {stale_count} stale.",
		providers.len(),
		consumers.len()
	);

	let summary = match diagnostic_errors {
		0 => counts,
		errors => format!("{counts} {errors} validation error(s)."),
	};

	let mut obj = JsonObj::tool_response(diagnostic_errors == 0, "list", summary);
	obj.values("providers", providers)
		.values("consumers", consumers)
		.values("diagnostics", diagnostics);
	Ok(obj.finish_tool())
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

	let mut ranked = Vec::new();
	for (name, provider) in &ctx.project.providers {
		let name_match = query
			.block_name
			.and_then(|block_name| match_name(block_name, name));
		let content_match = query
			.content
			.is_some_and(|content| content_contains(&provider.content, content));
		let (match_kind, distance) = match (name_match, content_match) {
			(Some(NameMatch { kind, distance }), _) => (Some(kind), Some(distance)),
			(None, true) => (Some(MatchKind::Content), None),
			(None, false) if has_query => continue,
			(None, false) => (None, None),
		};

		let consumers = consumers_by_name
			.get(name.as_str())
			.map_or(&[][..], Vec::as_slice);
		ranked.push((
			match_kind,
			distance,
			Reverse(consumers.len()),
			name.as_str(),
			provider,
			consumers,
		));
	}

	let mut order = sort_indices(ranked.len(), &mut |a, b| {
		(ranked[a].0, ranked[a].1, ranked[a].2, ranked[a].3).cmp(&(
			ranked[b].0,
			ranked[b].1,
			ranked[b].2,
			ranked[b].3,
		))
	});
	order.truncate(query.limit);

	let mut candidates = Vec::with_capacity(order.len());
	for idx in order {
		let (match_kind, distance, _, name, provider, consumers) = ranked[idx];
		let mut obj = JsonObj::new();
		obj.str("name", name)
			.string("file", relative_display_path(&provider.file, root))
			.usize("consumer_count", consumers.len())
			.strings(
				"markdown_files",
				unique_display_paths(consumers, true, root),
			)
			.strings("code_files", unique_display_paths(consumers, false, root))
			.null_or_str("match", match_kind.map(MatchKind::as_str))
			.null_or_usize("distance", distance);
		candidates.push(obj.build());
	}

	let summary = match (has_query, candidates.len()) {
		(false, count) => format!("{count} provider(s), most consumed first."),
		(true, 0) => "No existing provider matches; create a new provider.".to_string(),
		(true, count) => format!("Found {count} matching provider(s), best match first."),
	};

	let mut obj = JsonObj::tool_response(true, "find_reuse", summary);
	obj.null_or_str("query", query.block_name)
		.null_or_str("content_query", query.content)
		.str(
			"guidance",
			"Prefer reusing an existing provider when semantics match. Candidates show where \
			 blocks are already consumed in markdown and source files.",
		)
		.values("candidates", candidates)
		.str_slice(
			"next_steps",
			&[
				"If a candidate already matches your intent, reuse that block name in new \
				 consumers.",
				"If no candidate fits, create a new provider in .templates/ (or another \
				 configured template path).",
			],
		);
	Ok(obj.finish_tool())
}

/// The sorted, deduplicated files of `consumers` matching `markdown`, relative
/// to `root`.
#[inline(never)]
fn unique_display_paths(consumers: &[&ConsumerEntry], markdown: bool, root: &Path) -> Vec<String> {
	let mut paths = Vec::new();
	for consumer in consumers {
		if is_markdown_path(&consumer.file) == markdown {
			paths.push(relative_display_path(&consumer.file, root));
		}
	}
	sort_strings(&mut paths);
	paths.dedup();
	paths
}

// ---------------------------------------------------------------------------
// mdt_get_block and mdt_preview
// ---------------------------------------------------------------------------
#[inline(never)]
fn provider_base_obj(
	name: &str,
	provider: &ProviderEntry,
	consumer_count: usize,
	root: &Path,
) -> JsonObj {
	let mut obj = JsonObj::new();
	obj.str("name", name)
		.rel_location(
			&provider.file,
			root,
			provider.block.opening.start.line,
			provider.block.opening.start.column,
		)
		.usize("consumer_count", consumer_count)
		.opt_str("namespace", provider.namespace.as_deref())
		.opt_str("origin", template_origin_label(provider.origin));
	obj
}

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

	let mut obj = provider_base_obj(qualified_name, provider, consumer_count, root);
	obj.string_slice("parameters", &provider.block.arguments)
		.str("raw_content", &provider.content)
		.null_or_string("rendered_with_project_data", rendered_with_project_data)
		.opt_str("render_error", render_error.as_deref());

	(obj.build(), render_error)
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

pub(crate) fn get_block(root: &Path, block_name: &str) -> Result<CallToolResult, ToolError> {
	inspect_block(root, block_name, false)
}

pub(crate) fn preview(root: &Path, block_name: &str) -> Result<CallToolResult, ToolError> {
	inspect_block(root, block_name, true)
}

#[inline(never)]
fn inspect_block(
	root: &Path,
	block_name: &str,
	is_preview: bool,
) -> Result<CallToolResult, ToolError> {
	let ctx = scan_project_with_config(root)?;
	let provider = ctx.project.providers.get(block_name);

	if is_preview && provider.is_none() {
		return Err(ToolError::new(
			PROVIDER_NOT_FOUND,
			format!("No provider named `{block_name}` found."),
		)
		.with_detail("block_name", Value::String(block_name.to_string())));
	}

	let mut matching = Vec::new();
	for consumer in &ctx.project.consumers {
		if consumer.block.name == block_name
			&& (!is_preview || consumer.block.r#type == BlockType::Consumer)
		{
			matching.push(consumer);
		}
	}

	if !is_preview && provider.is_none() && matching.is_empty() {
		return Err(ToolError::new(
			BLOCK_NOT_FOUND,
			format!("No block named `{block_name}` found in the project."),
		)
		.with_detail("block_name", Value::String(block_name.to_string())));
	}

	let blocks = sort_by_location(&matching);
	let consumer_count = blocks
		.iter()
		.filter(|consumer| consumer.block.r#type == BlockType::Consumer)
		.count();

	let mut evaluator = ConsumerEvaluator::new(&ctx);
	let mut sources: HashMap<&Path, String> = HashMap::new();
	let mut statuses = Vec::with_capacity(blocks.len());
	let mut consumers = Vec::with_capacity(blocks.len());

	for consumer in blocks {
		let (status, render_error, rendered_content) =
			evaluate_consumer(&ctx, &mut evaluator, &mut sources, consumer, root)?;
		statuses.push(status);
		let mut entry = consumer_info_obj(consumer, root, status, render_error.as_deref());
		entry.str("current_content", &consumer.content);
		if is_preview {
			entry.null_or_string("rendered_content", rendered_content);
		}
		consumers.push(entry.build());
	}

	let (provider_value, provider_error) = match provider {
		Some(provider) => build_provider_detail(&ctx, block_name, provider, consumer_count, root),
		None => (Value::Null, None),
	};
	let (ok, summary) = block_summary(
		block_name,
		provider.is_some(),
		provider_error.as_deref(),
		&statuses,
	);

	let action = if is_preview { "preview" } else { "get_block" };
	let mut obj = JsonObj::tool_response(ok, action, summary);
	obj.str("block_name", block_name)
		.set("provider", provider_value)
		.values("consumers", consumers);
	Ok(obj.finish_tool())
}

/// Whether a block renders cleanly for every consumer, and a summary
/// describing it.
fn block_summary(
	block_name: &str,
	has_provider: bool,
	provider_error: Option<&str>,
	statuses: &[ConsumerStatus],
) -> (bool, String) {
	let count =
		|target: ConsumerStatus| statuses.iter().filter(|status| **status == target).count();
	let render_errors = count(ConsumerStatus::RenderError);
	let orphans = count(ConsumerStatus::Orphan);

	let mut summary = if has_provider {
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
	};

	if let Some(error) = provider_error {
		let _ = write!(summary, " The provider fails to render: {error}");
	}

	if render_errors > 0 {
		let _ = write!(
			summary,
			" {render_errors} consumer block(s) fail to render."
		);
	}

	let ok = provider_error.is_none() && render_errors == 0 && orphans == 0;
	(ok, summary)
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
fn status_file_obj(status: &str, file: Option<&Path>, root: &Path) -> Value {
	let mut obj = JsonObj::new();
	obj.str("status", status);
	if let Some(file) = file {
		obj.string("file", relative_display_path(file, root));
	}
	obj.build()
}

/// Initialize `root` with [`init_project`], the implementation behind
/// `mdt init`. Paths in the payload are relative to `root`; `root` itself is
/// shown relative to the server root `base`.
#[inline(never)]
pub(crate) fn init(base: &Path, root: &Path) -> Result<CallToolResult, ToolError> {
	let report = init_project(root)?;
	let rel = |path: &Path| relative_display_path(path, root);

	let (config_status, config_file) = match &report.config {
		ConfigOutcome::Created(file) => ("created", Some(file.as_path())),
		ConfigOutcome::Exists(file) => ("exists", Some(file.as_path())),
		// `ConfigOutcome` is non-exhaustive.
		_ => ("unknown", None),
	};
	let config = status_file_obj(config_status, config_file, root);

	let mut sample_obj = JsonObj::new();
	match &report.sample {
		SampleOutcome::CreatedWithReadme { template, readme }
		| SampleOutcome::CreatedWithoutConsumer { template, readme } => {
			let status = if matches!(report.sample, SampleOutcome::CreatedWithReadme { .. }) {
				"created_with_readme"
			} else {
				"created_without_consumer"
			};
			sample_obj
				.str("status", status)
				.string("template", rel(template))
				.string("readme", rel(readme));
		}
		SampleOutcome::TemplateExists { template } => {
			sample_obj
				.str("status", "template_exists")
				.string("template", rel(template));
		}
		SampleOutcome::ProvidersExist { count } => {
			sample_obj
				.str("status", "providers_exist")
				.usize("provider_count", *count);
		}
		// `SampleOutcome` is non-exhaustive.
		_ => {
			sample_obj.str("status", "unknown");
		}
	}

	let (gi_status, gi_file) = match &report.gitignore {
		GitignoreOutcome::Updated(file) => ("updated", Some(file.as_path())),
		GitignoreOutcome::Created(file) => ("created", Some(file.as_path())),
		GitignoreOutcome::AlreadyIgnored(file) => ("already_ignored", Some(file.as_path())),
		GitignoreOutcome::NotApplicable => ("not_applicable", None),
		// `GitignoreOutcome` is non-exhaustive.
		_ => ("unknown", None),
	};
	let gitignore = status_file_obj(gi_status, gi_file, root);

	let mut written_files = Vec::new();
	for path in report.written_files() {
		written_files.push(rel(path));
	}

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

	let mut obj = JsonObj::tool_response(true, "init", summary);
	obj.string("root", root_display)
		.bool("created_root", report.created_root)
		.set("config", config)
		.set("sample", sample_obj.build())
		.set("gitignore", gitignore)
		.strings("written_files", written_files)
		.strings("next_steps", init_next_steps(&report, root));
	Ok(obj.finish_tool())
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
	let mut out = String::new();
	for &(count, label) in counts {
		if count > 0 {
			if !out.is_empty() {
				out.push_str(", ");
			}
			let _ = write!(out, "{count} {label}");
		}
	}
	out
}
