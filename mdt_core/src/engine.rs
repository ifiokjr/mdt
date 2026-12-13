use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

use crate::Argument;
use crate::BlockType;
use crate::MdtError;
use crate::MdtResult;
use crate::Transformer;
use crate::TransformerType;
use crate::config::PaddingConfig;
use crate::parser::block_matches_pattern;
use crate::parser::is_block_wildcard;
use crate::parser::parse_with_diagnostics;
use crate::project::ConsumerEntry;
use crate::project::NamespaceRenderConfig;
use crate::project::ProjectContext;
use crate::project::ProviderEntry;
use crate::project::RetainedFile;
use crate::project::TemplateOrigin;
use crate::project::extract_content_between_tags;
use crate::project::is_markdown_path;
use crate::project::normalize_line_endings;
use crate::project::normalize_line_endings_cow;
use crate::project::restore_line_endings_cow;
use crate::project::suggest_similar_provider_names;
use crate::source_scanner::extract_comment_prefix;
use crate::source_scanner::extract_line_comment_prefix;
use crate::source_scanner::parse_source_with_diagnostics;
use crate::template::find_double_close_brace;
use crate::template::has_template_syntax;
use crate::template::is_simple_ident_segment;
use crate::template::render;
use crate::template::render_with_overlay;
use crate::template::undeclared_variables;

/// A warning about undefined template variables in a provider block.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TemplateWarning {
	/// Path to the file containing the provider block that uses the undefined
	/// variables.
	pub provider_file: PathBuf,
	/// Name of the provider block.
	pub block_name: String,
	/// The undefined variable references found in the template (e.g.,
	/// `["pkgg.version", "typo"]`).
	pub undefined_variables: Vec<String>,
	/// Whether the provider is rendered as a template at all. Providers are
	/// only rendered when `[data]` is configured (or the provider declares
	/// parameters); otherwise `{{ ... }}` is copied to consumers literally.
	pub template_rendered: bool,
}

/// Result of checking a project for stale consumers.
#[derive(Debug)]
#[non_exhaustive]
pub struct CheckResult {
	/// Consumer entries that are out of date.
	pub stale: Vec<StaleEntry>,
	/// Files whose formatter-normalized full-file output differs even though no
	/// individual consumer content changed.
	pub stale_files: Vec<StaleFileEntry>,
	/// Errors encountered while rendering templates. These are collected
	/// instead of aborting so that the check reports all problems at once.
	pub render_errors: Vec<RenderError>,
	/// Consumers whose block name matches no provider. `mdt update` cannot
	/// sync them, so they fail the check like stale consumers do.
	pub orphans: Vec<OrphanConsumer>,
	/// Warnings about undefined template variables in provider blocks.
	pub warnings: Vec<TemplateWarning>,
}

impl CheckResult {
	/// Returns true if every consumer is linked and up to date and no errors
	/// occurred.
	pub fn is_ok(&self) -> bool {
		self.stale.is_empty()
			&& self.stale_files.is_empty()
			&& self.render_errors.is_empty()
			&& self.orphans.is_empty()
	}

	/// Returns true if there are template render errors.
	pub fn has_errors(&self) -> bool {
		!self.render_errors.is_empty()
	}

	/// Returns true if there are warnings about undefined template variables.
	pub fn has_warnings(&self) -> bool {
		!self.warnings.is_empty()
	}
}

/// A template render error associated with a specific consumer block.
#[derive(Debug)]
#[non_exhaustive]
pub struct RenderError {
	/// Path to the file containing the consumer block.
	pub file: PathBuf,
	/// Name of the block whose template failed to render.
	pub block_name: String,
	/// The error message from the template engine.
	pub message: String,
	/// 1-indexed line number of the consumer's opening tag.
	pub line: usize,
	/// 1-indexed column number of the consumer's opening tag.
	pub column: usize,
}

/// A consumer block whose name matches no provider — usually a misspelled
/// name, or a provider defined outside a `*.t.md` file.
#[derive(Debug)]
#[non_exhaustive]
pub struct OrphanConsumer {
	/// Path to the file containing the consumer.
	pub file: PathBuf,
	/// The block name that matches no provider.
	pub block_name: String,
	/// 1-indexed line number of the consumer's opening tag.
	pub line: usize,
	/// 1-indexed column number of the consumer's opening tag.
	pub column: usize,
	/// Existing provider names close to `block_name`, best match first.
	pub suggestions: Vec<String>,
}

/// A consumer entry that is out of date.
#[derive(Debug)]
#[non_exhaustive]
pub struct StaleEntry {
	/// Path to the file containing the stale consumer.
	pub file: PathBuf,
	/// Name of the block that is out of date.
	pub block_name: String,
	/// The current content between the consumer's tags.
	pub current_content: String,
	/// The expected content after applying provider content and transformers.
	pub expected_content: String,
	/// 1-indexed line number of the consumer's opening tag.
	pub line: usize,
	/// 1-indexed column number of the consumer's opening tag.
	pub column: usize,
}

/// <!-- {=mdtFormatterOnlyStaleDocs|trim|linePrefix:"/// ":true} -->
/// With formatters configured, `mdt check` can also report **stale files**: files that contain a consumer and that the formatter would change, even though every consumer block is current. `mdt update` rewrites the whole file, so the drift can be anywhere in it, not only inside a block. Run `mdt update` to normalize them. JSON output and MCP responses list these files in `stale_files`, separate from stale consumers in `stale`.
/// <!-- {/mdtFormatterOnlyStaleDocs} -->
#[derive(Debug)]
#[non_exhaustive]
pub struct StaleFileEntry {
	/// Path to the stale file.
	pub file: PathBuf,
	/// The current full file content.
	pub current_content: String,
	/// The expected full file content after formatter normalization.
	pub expected_content: String,
}

/// Result of updating a project.
#[derive(Debug)]
#[non_exhaustive]
pub struct UpdateResult {
	/// Files that were modified and their new content.
	pub updated_files: HashMap<PathBuf, String>,
	/// Number of consumer blocks that were updated.
	pub updated_count: usize,
	/// Consumers left untouched because their provider failed to render.
	pub render_errors: Vec<RenderError>,
	/// Warnings about undefined template variables in provider blocks.
	pub warnings: Vec<TemplateWarning>,
}

/// Summary of an update applied directly to disk by [`compute_and_write_updates`].
#[derive(Debug)]
#[non_exhaustive]
pub struct UpdateSummary {
	/// Paths of files written to disk.
	pub updated_paths: Vec<PathBuf>,
	/// Number of consumer blocks that were updated.
	pub updated_count: usize,
	/// Consumers left untouched because their provider failed to render.
	pub render_errors: Vec<RenderError>,
	/// Warnings about undefined template variables in provider blocks.
	pub warnings: Vec<TemplateWarning>,
}

impl From<UpdateResult> for UpdateSummary {
	fn from(updates: UpdateResult) -> Self {
		Self {
			updated_paths: updates.updated_files.into_keys().collect(),
			updated_count: updates.updated_count,
			render_errors: updates.render_errors,
			warnings: updates.warnings,
		}
	}
}

/// Which consumer blocks a [`compute_updates`] run rewrites: every consumer,
/// or only those matching the given block names and files.
///
/// The scan stays whole-project — only the write is scoped — so missing
/// provider and orphan detection keep seeing the full project. A consumer is
/// rewritten only when it matches every dimension that is set: with both
/// `blocks` and `files`, the intersection is updated. `None` means no
/// restriction on that dimension; [`UpdateScope::all`] (and `Default`) selects
/// every consumer, exactly like an unscoped `mdt update`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct UpdateScope {
	/// Consumer block names to update. `None` updates every block name.
	pub blocks: Option<HashSet<String>>,
	/// Consumer file paths (absolute, as recorded by the scan) to update.
	/// `None` updates every file.
	pub files: Option<HashSet<PathBuf>>,
}

impl UpdateScope {
	/// A scope that updates every consumer, like an unscoped `mdt update`.
	pub fn all() -> Self {
		Self {
			blocks: None,
			files: None,
		}
	}

	/// Restrict this scope to consumers of the given block names.
	#[must_use]
	pub fn with_blocks<I: IntoIterator<Item = String>>(mut self, names: I) -> Self {
		self.blocks = Some(names.into_iter().collect());
		self
	}

	/// Restrict this scope to consumers in the given files.
	#[must_use]
	pub fn with_files<I: IntoIterator<Item = PathBuf>>(mut self, files: I) -> Self {
		self.files = Some(files.into_iter().collect());
		self
	}

	/// Whether `consumer` is selected: it must match every set dimension.
	fn matches(&self, consumer: &ConsumerEntry) -> bool {
		let block_ok = self.blocks.as_ref().is_none_or(|blocks| {
			blocks.contains(&consumer.block.name)
				|| blocks.iter().any(|pattern| {
					is_block_wildcard(pattern)
						&& block_matches_pattern(&consumer.block.name, pattern)
				})
		});
		block_ok
			&& self
				.files
				.as_ref()
				.is_none_or(|files| files.contains(&consumer.file))
	}
}

/// Whether `name` (an exact block name or a namespace wildcard such as
/// `"cli.*"`) matches at least one provider or consumer block in the project.
/// Inline blocks have no provider, so consumer names count too.
pub fn has_block_named(ctx: &ProjectContext, name: &str) -> bool {
	if is_block_wildcard(name) {
		ctx.project
			.providers
			.keys()
			.any(|provider_name| block_matches_pattern(provider_name, name))
			|| ctx
				.project
				.consumers
				.iter()
				.any(|consumer| block_matches_pattern(&consumer.block.name, name))
	} else {
		ctx.project.providers.contains_key(name)
			|| ctx
				.project
				.consumers
				.iter()
				.any(|consumer| consumer.block.name == name)
	}
}

/// Reject block names that select nothing. Each unknown name is reported with
/// the closest existing provider names so a typo is easy to fix.
fn validate_scope(ctx: &ProjectContext, scope: &UpdateScope) -> MdtResult<()> {
	let Some(blocks) = &scope.blocks else {
		return Ok(());
	};

	let unknown: Vec<&str> = blocks
		.iter()
		.map(String::as_str)
		.filter(|name| !has_block_named(ctx, name))
		.collect();

	if unknown.is_empty() {
		return Ok(());
	}

	let mut suggestions: Vec<String> = Vec::new();
	for name in &unknown {
		for suggestion in
			suggest_similar_provider_names(name, ctx.project.providers.keys().map(String::as_str))
		{
			let suggestion = suggestion.to_string();
			if !suggestions.contains(&suggestion) {
				suggestions.push(suggestion);
			}
		}
	}

	let mut help = if suggestions.is_empty() {
		String::new()
	} else {
		format!("did you mean: {}? ", suggestions.join(", "))
	};
	help.push_str("run `mdt list` to see every block name");

	Err(MdtError::UnknownBlock {
		names: unknown.join(", "),
		help,
	})
}

/// Render provider content through the template engine using the given data
/// context. If data is empty or the content has no template syntax, returns the
/// content unchanged.
#[allow(clippy::implicit_hasher)]
pub fn render_template(
	content: &str,
	data: &HashMap<String, serde_json::Value>,
) -> MdtResult<String> {
	crate::mdt_trace!(
		"rendering template content_len={} data_keys={}",
		content.len(),
		data.len()
	);

	if data.is_empty() || !has_template_syntax(content) {
		return Ok(content.to_string());
	}

	render(content, data)
}

/// Find template variables referenced in `content` that are not defined in
/// `data`. Returns the list of undefined variable names (with nested
/// attribute access like `"pkgg.version"`). This uses static analysis to detect
/// undeclared variables, so it does not depend on runtime control flow.
///
/// Returns an empty `Vec` when `data` is empty (no data configured means
/// template rendering is a no-op) or when the content has no template
/// syntax.
#[allow(clippy::implicit_hasher)]
pub fn find_undefined_variables(
	content: &str,
	data: &HashMap<String, serde_json::Value>,
) -> Vec<String> {
	if data.is_empty() || !has_template_syntax(content) {
		return Vec::new();
	}

	undeclared_variables(content)
		.unwrap_or_default()
		.into_iter()
		// A variable is truly undefined if its top-level namespace is not
		// present in the data context.
		.filter(|var| !data.contains_key(var.split('.').next().unwrap_or(var)))
		.collect()
}

/// Normalize content for lenient comparison by collapsing insignificant
/// whitespace. This makes `mdt check` tolerant of formatter rewrites that
/// only change blank lines, trailing spaces, or indentation alignment.
///
/// The normalization:
/// - trims each line of trailing whitespace
/// - collapses runs of blank lines into a single blank line
/// - trims leading/trailing blank lines from the whole string
pub fn normalize_whitespace(content: &str) -> String {
	let mut result = String::with_capacity(content.len());
	let mut prev_blank = false;

	for line in content.split('\n') {
		let trimmed = line.trim_end();
		let is_blank = trimmed.is_empty();

		if is_blank {
			if !prev_blank && !result.is_empty() {
				result.push('\n');
			}

			prev_blank = true;
		} else {
			if !result.is_empty() {
				result.push('\n');
			}

			result.push_str(trimmed);

			prev_blank = false;
		}
	}

	result
}

/// Whether a consumer's current content passes `mdt check` against the
/// expected content under the configured `[check] comparison` mode.
pub fn content_matches(
	actual: &str,
	expected: &str,
	comparison: &crate::config::ComparisonMode,
) -> bool {
	match comparison {
		crate::config::ComparisonMode::Strict => actual == expected,
		crate::config::ComparisonMode::Lenient => {
			// Most consumers are up to date; skip the normalizing allocations
			// whenever the byte-for-byte comparison already succeeds.
			actual == expected || normalize_whitespace(actual) == normalize_whitespace(expected)
		}
	}
}


/// Build a data context that merges base project data with block-specific
/// positional arguments. Returns `None` if the argument count doesn't match.
#[allow(clippy::implicit_hasher)]
pub fn build_render_context(
	base_data: &HashMap<String, serde_json::Value>,
	provider: &ProviderEntry,
	consumer: &ConsumerEntry,
) -> Option<HashMap<String, serde_json::Value>> {
	let param_count = provider.block.arguments.len();
	let arg_count = consumer.block.arguments.len();

	if param_count != arg_count && (param_count > 0 || arg_count > 0) {
		return None;
	}

	if provider.block.arguments.is_empty() {
		return Some(base_data.clone());
	}

	let mut data = base_data.clone();

	for (name, value) in provider
		.block
		.arguments
		.iter()
		.zip(consumer.block.arguments.iter())
	{
		data.insert(name.clone(), serde_json::Value::String(value.clone()));
	}
	Some(data)
}

/// Build the effective data map for a template namespace by applying its
/// optional `[data]` allowlist and overlaying its scoped `vars`.
pub(crate) fn effective_data_for_namespace(
	base_data: &HashMap<String, serde_json::Value>,
	ns_cfg: &NamespaceRenderConfig,
) -> HashMap<String, serde_json::Value> {
	let mut merged = match &ns_cfg.data_allowlist {
		Some(allowlist) => {
			let mut filtered = HashMap::with_capacity(allowlist.len() + ns_cfg.vars.len());
			for key in allowlist {
				if let Some(value) = base_data.get(key) {
					filtered.insert(key.clone(), value.clone());
				}
			}
			filtered
		}
		None => base_data.clone(),
	};
	for (key, value) in &ns_cfg.vars {
		merged.insert(key.clone(), value.clone());
	}
	merged
}

/// Render a non-parameterized provider block with `ctx`'s `[data]` and any
/// namespace-scoped `vars` / `data` allowlist.
pub fn render_provider_for_context(
	ctx: &ProjectContext,
	provider: &ProviderEntry,
) -> MdtResult<String> {
	if let Some(ns) = provider.namespace.as_deref() {
		if let Some(ns_cfg) = ctx.namespace_contexts.get(ns) {
			let scoped = effective_data_for_namespace(&ctx.data, ns_cfg);
			return render_template(&provider.content, &scoped);
		}
	}
	render_template(&provider.content, &ctx.data)
}

/// Entry stored per qualified provider bucket: `(closing_prefix, transformers, store_idx)`.
type PaddedConsumerEntry<'a> = (String, &'a [Transformer], usize);

/// Reference to rendered consumer content, either indexed into `RenderCache`'s
/// `padded_store` arena (zero clones for repeated non-parameterized consumers)
/// or owned (for parameterized and inline blocks).
enum ExpectedRef {
	Cached(usize),
	Owned(String),
}

impl ExpectedRef {
	#[inline]
	fn as_str<'a>(&'a self, store: &'a [String]) -> &'a str {
		match self {
			Self::Cached(idx) => store[*idx].as_str(),
			Self::Owned(s) => s.as_str(),
		}
	}
}

enum ExpectedEval {
	Rendered(ExpectedRef),
	NoProvider,
	RenderFailed(String),
}

/// Core rendering state split out from `padded_consumers` so a single hash-map
/// entry lookup on `padded_consumers` can hold its bucket mutably while
/// rendering on a cache miss.
struct RenderCore<'a> {
	data: &'a HashMap<String, serde_json::Value>,
	namespace_contexts: &'a HashMap<String, NamespaceRenderConfig>,
	format: crate::config::ResolvedFormatRules,
	padding: &'a PaddingConfig,
	/// Lazily built effective data map per namespace that has custom `vars` or
	/// a `data` allowlist.
	namespace_data: HashMap<&'a str, HashMap<String, serde_json::Value>>,
	/// Normalized rendered content per non-parameterized qualified provider name.
	normalized_providers: HashMap<&'a str, Result<String, String>>,
}

impl<'a> RenderCore<'a> {
	fn new(ctx: &'a ProjectContext) -> Self {
		Self {
			data: &ctx.data,
			namespace_contexts: &ctx.namespace_contexts,
			format: ctx.format,
			padding: effective_padding(ctx),
			namespace_data: HashMap::new(),
			normalized_providers: HashMap::new(),
		}
	}

	fn ensure_namespace_data(&mut self, namespace: &'a str) {
		if !self.namespace_data.contains_key(namespace) {
			if let Some(ns_cfg) = self.namespace_contexts.get(namespace) {
				let merged = effective_data_for_namespace(self.data, ns_cfg);
				self.namespace_data.insert(namespace, merged);
			}
		}
	}

	fn active_namespace(&self, provider: &'a ProviderEntry) -> Option<&'a str> {
		if self.namespace_contexts.is_empty() {
			return None;
		}
		provider
			.namespace
			.as_deref()
			.filter(|ns| self.namespace_contexts.contains_key(*ns))
	}

	fn render_for_provider(
		&mut self,
		content: &str,
		namespace: Option<&'a str>,
	) -> Result<String, String> {
		if !has_template_syntax(content) {
			return Ok(content.to_string());
		}
		if let Some(ns) = namespace {
			self.ensure_namespace_data(ns);
			let scoped_data = &self.namespace_data[ns];
			if scoped_data.is_empty() {
				return Ok(content.to_string());
			}
			return render(content, scoped_data).map_err(render_error_message);
		}
		self.render_with_base_data(content)
	}

	fn render_with_base_data(&self, content: &str) -> Result<String, String> {
		if self.data.is_empty() || !has_template_syntax(content) {
			return Ok(content.to_string());
		}
		render(content, self.data).map_err(render_error_message)
	}

	fn render_parameterized(
		&mut self,
		content: &str,
		namespace: Option<&'a str>,
		params: &[String],
		args: &[String],
	) -> Result<String, String> {
		if !has_template_syntax(content) {
			return Ok(content.to_string());
		}

		if let Some(ns) = namespace {
			self.ensure_namespace_data(ns);
		}
		let active_data = namespace
			.and_then(|ns| self.namespace_data.get(ns))
			.unwrap_or(self.data);

		if active_data.is_empty() && params.is_empty() {
			return Ok(content.to_string());
		}

		let overlay: Vec<(&str, &str)> = params
			.iter()
			.zip(args.iter())
			.map(|(k, v)| (k.as_str(), v.as_str()))
			.collect();
		render_with_overlay(content, active_data, &overlay).map_err(render_error_message)
	}

	fn render_non_parameterized_padded(
		&mut self,
		provider_name: &'a str,
		provider: &'a ProviderEntry,
		active_ns: Option<&'a str>,
		transformers: &[Transformer],
		closing_prefix: &str,
	) -> Result<String, String> {
		if !self.normalized_providers.contains_key(provider_name) {
			let rendered = self.render_for_provider(&provider.content, active_ns).map(|s| {
				match crate::format::normalize_cow(&s, self.format) {
					Cow::Borrowed(_) => s,
					Cow::Owned(norm) => norm,
				}
			});
			self.normalized_providers.insert(provider_name, rendered);
		}

		if let Some(ns) = active_ns {
			self.ensure_namespace_data(ns);
		}
		let active_data = active_ns
			.and_then(|ns| self.namespace_data.get(ns))
			.unwrap_or(self.data);

		let normalized = match &self.normalized_providers[provider_name] {
			Ok(s) => s.as_str(),
			Err(message) => return Err(message.clone()),
		};

		let transformed = apply_transformers_cow(normalized, transformers, Some(active_data), None);
		Ok(pad_content_with_config(
			&transformed,
			closing_prefix,
			self.padding,
		))
	}

	fn evaluate_parameterized_consumer(
		&mut self,
		provider: &'a ProviderEntry,
		consumer: &ConsumerEntry,
		active_ns: Option<&'a str>,
		closing_prefix: &str,
	) -> ExpectedContent {
		let params = &provider.block.arguments;
		let args = &consumer.block.arguments;

		let rendered = match self.render_parameterized(&provider.content, active_ns, params, args) {
			Ok(s) => s,
			Err(message) => return ExpectedContent::RenderFailed(message),
		};

		if let Some(ns) = active_ns {
			self.ensure_namespace_data(ns);
		}
		let active_data = active_ns
			.and_then(|ns| self.namespace_data.get(ns))
			.unwrap_or(self.data);

		let normalized = crate::format::normalize_cow(&rendered, self.format);
		let transformed = apply_transformers_cow(
			&normalized,
			&consumer.block.transformers,
			Some(active_data),
			Some((params, args)),
		);
		ExpectedContent::Rendered(pad_content_with_config(
			&transformed,
			closing_prefix,
			self.padding,
		))
	}

	fn evaluate_inline(&self, consumer: &ConsumerEntry) -> ExpectedContent {
		let Some(template) = consumer.block.arguments.first() else {
			return ExpectedContent::RenderFailed(
				"inline block requires one template argument, e.g. <!-- {~name:\"{{ \
				 pkg.version }}\"} -->"
					.to_string(),
			);
		};
		match self.render_with_base_data(template) {
			Ok(rendered) => {
				let transformed = apply_transformers_cow(
					&rendered,
					&consumer.block.transformers,
					Some(self.data),
					None,
				);
				ExpectedContent::Rendered(transformed.into_owned())
			}
			Err(message) => ExpectedContent::RenderFailed(message),
		}
	}
}

fn argument_mismatch_error(block_name: &str, param_count: usize, arg_count: usize) -> String {
	format!(
		"argument count mismatch: provider `{block_name}` declares {param_count} parameter(s), \
		 but consumer passes {arg_count}"
	)
}

/// Caches normalized provider renders and final transformed+padded consumer
/// outputs across a single check/update run.
struct RenderCache<'a> {
	core: RenderCore<'a>,
	/// Arena holding cached padded outputs so dirty edits can reference them by
	/// index without cloning per consumer.
	padded_store: Vec<String>,
	/// Final transformed + padded output indices for non-parameterized
	/// consumers, bucketed by qualified provider name and matched on
	/// `(closing_prefix, transformers)`.
	padded_consumers: HashMap<&'a str, Vec<PaddedConsumerEntry<'a>>>,
}

impl<'a> RenderCache<'a> {
	fn new(ctx: &'a ProjectContext) -> Self {
		Self {
			core: RenderCore::new(ctx),
			padded_store: Vec::new(),
			padded_consumers: HashMap::new(),
		}
	}

	/// Compute expected content for a project-owned `consumer`, returning an
	/// arena index (`ExpectedRef::Cached`) for non-parameterized consumers so
	/// callers can borrow `&str` without cloning across repeated occurrences.
	fn expected_content_ref(
		&mut self,
		ctx: &'a ProjectContext,
		consumer: &'a ConsumerEntry,
		closing_prefix: &str,
	) -> ExpectedEval {
		match consumer.block.r#type {
			BlockType::Consumer => {
				let Some((provider_key, provider)) =
					ctx.project.providers.get_key_value(&consumer.block.name)
				else {
					return ExpectedEval::NoProvider;
				};
				let param_count = provider.block.arguments.len();
				let arg_count = consumer.block.arguments.len();

				if param_count != arg_count && (param_count > 0 || arg_count > 0) {
					return ExpectedEval::RenderFailed(argument_mismatch_error(
						&consumer.block.name,
						param_count,
						arg_count,
					));
				}

				let active_ns = self.core.active_namespace(provider);

				if provider.block.arguments.is_empty() {
					let provider_name = provider_key.as_str();
					let transformers = consumer.block.transformers.as_slice();
					let bucket = self.padded_consumers.entry(provider_name).or_default();

					if let Some((_, _, idx)) = bucket
						.iter()
						.find(|(p, t, _)| p == closing_prefix && *t == transformers)
					{
						return ExpectedEval::Rendered(ExpectedRef::Cached(*idx));
					}

					let padded = match self.core.render_non_parameterized_padded(
						provider_name,
						provider,
						active_ns,
						transformers,
						closing_prefix,
					) {
						Ok(padded) => padded,
						Err(message) => return ExpectedEval::RenderFailed(message),
					};

					let idx = self.padded_store.len();
					self.padded_store.push(padded);
					bucket.push((closing_prefix.to_string(), transformers, idx));
					return ExpectedEval::Rendered(ExpectedRef::Cached(idx));
				}

				match self.core.evaluate_parameterized_consumer(
					provider,
					consumer,
					active_ns,
					closing_prefix,
				) {
					ExpectedContent::Rendered(s) => ExpectedEval::Rendered(ExpectedRef::Owned(s)),
					ExpectedContent::NoProvider => ExpectedEval::NoProvider,
					ExpectedContent::RenderFailed(msg) => ExpectedEval::RenderFailed(msg),
				}
			}
			BlockType::Inline => {
				match self.core.evaluate_inline(consumer) {
					ExpectedContent::Rendered(s) => ExpectedEval::Rendered(ExpectedRef::Owned(s)),
					ExpectedContent::NoProvider => ExpectedEval::NoProvider,
					ExpectedContent::RenderFailed(msg) => ExpectedEval::RenderFailed(msg),
				}
			}
			BlockType::Provider => ExpectedEval::NoProvider,
		}
	}

	/// Compute expected content for a temporary `ConsumerEntry` (whose lifetime
	/// may be shorter than `'a`), reusing `normalized_providers`.
	fn expected_content_owned(
		&mut self,
		ctx: &'a ProjectContext,
		consumer: &ConsumerEntry,
		closing_prefix: &str,
	) -> ExpectedContent {
		match consumer.block.r#type {
			BlockType::Consumer => {
				let Some((provider_key, provider)) =
					ctx.project.providers.get_key_value(&consumer.block.name)
				else {
					return ExpectedContent::NoProvider;
				};
				let param_count = provider.block.arguments.len();
				let arg_count = consumer.block.arguments.len();

				if param_count != arg_count && (param_count > 0 || arg_count > 0) {
					return ExpectedContent::RenderFailed(argument_mismatch_error(
						&consumer.block.name,
						param_count,
						arg_count,
					));
				}

				let active_ns = self.core.active_namespace(provider);

				if provider.block.arguments.is_empty() {
					let provider_name = provider_key.as_str();
					let transformers = consumer.block.transformers.as_slice();
					if let Some(bucket) = self.padded_consumers.get(provider_name) {
						if let Some((_, _, idx)) = bucket
							.iter()
							.find(|(p, t, _)| p == closing_prefix && *t == transformers)
						{
							return ExpectedContent::Rendered(self.padded_store[*idx].clone());
						}
					}
					match self.core.render_non_parameterized_padded(
						provider_name,
						provider,
						active_ns,
						transformers,
						closing_prefix,
					) {
						Ok(padded) => ExpectedContent::Rendered(padded),
						Err(message) => ExpectedContent::RenderFailed(message),
					}
				} else {
					self.core.evaluate_parameterized_consumer(
						provider,
						consumer,
						active_ns,
						closing_prefix,
					)
				}
			}
			BlockType::Inline => self.core.evaluate_inline(consumer),
			BlockType::Provider => ExpectedContent::NoProvider,
		}
	}
}

/// The content `mdt update` writes between one consumer's tags, before any
/// `[[formatters]]` run.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExpectedContent {
	/// The rendered, transformed, and padded content.
	Rendered(String),
	/// The block names no provider, so mdt leaves its content untouched.
	NoProvider,
	/// The provider template could not be rendered for this consumer; the
	/// message explains why.
	RenderFailed(String),
}

/// Reusable evaluator for computing expected consumer content across multiple
/// blocks in a document while caching rendered provider and namespace state.
pub struct ConsumerEvaluator<'a> {
	ctx: &'a ProjectContext,
	cache: RenderCache<'a>,
}

impl<'a> ConsumerEvaluator<'a> {
	/// Create a new evaluator bound to `ctx`.
	#[must_use]
	pub fn new(ctx: &'a ProjectContext) -> Self {
		Self {
			ctx,
			cache: RenderCache::new(ctx),
		}
	}

	/// Compute expected content for `consumer` in `source`, reusing compiled
	/// templates and cached renders across calls.
	pub fn expected_content(&mut self, consumer: &ConsumerEntry, source: &str) -> ExpectedContent {
		let prefix = closing_tag_prefix(consumer, source);
		self.cache
			.expected_content_owned(self.ctx, consumer, prefix)
	}
}

/// Compute what `mdt update` would write between `consumer`'s tags.
///
/// `source` is the current text of the consumer's file: the comment prefix
/// in front of the closing tag is re-applied after the configured padding.
/// The CLI, MCP server, and language server all report staleness through
/// this function, so they agree on data, transformers, and padding.
pub fn expected_consumer_content(
	ctx: &ProjectContext,
	consumer: &ConsumerEntry,
	source: &str,
) -> ExpectedContent {
	ConsumerEvaluator::new(ctx).expected_content(consumer, source)
}

/// Whether a `[[formatters]]` entry formats `file`. For such files the
/// content `mdt check` expects is only known after running the formatter.
pub fn formatter_applies(ctx: &ProjectContext, file: &Path) -> bool {
	!ctx.formatters.is_empty()
		&& !FormatterPipeline::compile(&ctx.formatters)
			.entries_for(&ctx.root, file)
			.is_empty()
}

/// The text in front of a consumer's closing tag that padding re-applies.
///
/// In source files that is the comment prefix (`//! `, ` * `). Markdown has
/// no comment prefixes — `#` starts a heading and `*` a list item — so only
/// indentation carries over there.
fn closing_tag_prefix<'a>(consumer: &ConsumerEntry, source: &'a str) -> &'a str {
	let prefix = extract_line_comment_prefix(source, consumer.block.closing.start.offset);

	if !prefix.trim().is_empty() && is_markdown_path(&consumer.file) {
		""
	} else {
		prefix
	}
}

/// Resolve the closing-tag prefix for `consumer` without touching disk
/// whenever possible.
///
/// Because `consumer.content` spans `opening.end.offset..closing.start.offset`,
/// any `\n` inside `consumer.content` guarantees that the closing tag's line
/// starts inside `consumer.content`, so the prefix can be extracted directly
/// from memory. Markdown single-line blocks and column-1 source blocks also
/// have a statically known empty prefix. Only single-line source blocks
/// preceded by a comment leader fall back to lazily reading `consumer.file`.
fn resolve_closing_prefix<'a>(
	consumer: &'a ConsumerEntry,
	file_cache: &'a mut HashMap<PathBuf, String>,
	retained: Option<&'a HashMap<PathBuf, RetainedFile>>,
) -> MdtResult<&'a str> {
	if consumer.block.r#type != BlockType::Consumer {
		return Ok("");
	}

	let offsets_match = consumer.content.len()
		== consumer
			.block
			.closing
			.start
			.offset
			.saturating_sub(consumer.block.opening.end.offset);

	if offsets_match {
		if let Some(nl) = memchr::memrchr(b'\n', consumer.content.as_bytes()) {
			if nl + 1 == consumer.content.len() {
				return Ok("");
			}
			let raw_prefix = extract_comment_prefix(&consumer.content[nl + 1..]);
			return Ok(
				if !raw_prefix.trim().is_empty() && is_markdown_path(&consumer.file) {
					""
				} else {
					raw_prefix
				},
			);
		}

		if is_markdown_path(&consumer.file) {
			return Ok("");
		}

		if consumer.block.opening.start.line == consumer.block.opening.end.line
			&& consumer.block.opening.start.column == 1
		{
			return Ok("");
		}
	}

	if let Some(ret) = retained.and_then(|map| map.get(&consumer.file)) {
		if !ret.content.contains('\r') {
			return Ok(closing_tag_prefix(consumer, &ret.content));
		}
		let source = file_cache
			.entry(consumer.file.clone())
			.or_insert_with(|| normalize_line_endings(&ret.content));
		return Ok(closing_tag_prefix(consumer, source));
	}

	let source = match file_cache.entry(consumer.file.clone()) {
		std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
		std::collections::hash_map::Entry::Vacant(entry) => {
			let raw = std::fs::read_to_string(&consumer.file)?;
			entry.insert(normalize_line_endings(&raw))
		}
	};
	Ok(closing_tag_prefix(consumer, source))
}

/// The template engine's explanation of a render failure, without the
/// generic "template rendering failed" prefix callers add themselves.
fn render_error_message(error: MdtError) -> String {
	match error {
		MdtError::TemplateRender(message) => message,
		other => other.to_string(),
	}
}

fn render_error(consumer: &ConsumerEntry, message: String) -> RenderError {
	RenderError {
		file: consumer.file.clone(),
		block_name: consumer.block.name.clone(),
		message,
		line: consumer.block.opening.start.line,
		column: consumer.block.opening.start.column,
	}
}

fn orphan_consumer(ctx: &ProjectContext, consumer: &ConsumerEntry) -> OrphanConsumer {
	OrphanConsumer {
		file: consumer.file.clone(),
		block_name: consumer.block.name.clone(),
		line: consumer.block.opening.start.line,
		column: consumer.block.opening.start.column,
		suggestions: suggest_similar_provider_names(
			&consumer.block.name,
			ctx.project.providers.keys().map(String::as_str),
		)
		.into_iter()
		.map(str::to_string)
		.collect(),
	}
}

fn stale_entry(consumer: &ConsumerEntry, expected_content: String) -> StaleEntry {
	StaleEntry {
		file: consumer.file.clone(),
		block_name: consumer.block.name.clone(),
		current_content: consumer.content.clone(),
		expected_content,
		line: consumer.block.opening.start.line,
		column: consumer.block.opening.start.column,
	}
}

/// Evaluated file state shared by the formatter-enabled `check_project` and
/// `compute_updates` paths.
struct FormattedFileEval<'a> {
	raw: String,
	original: String,
	candidate: String,
	ordered_consumers: Vec<&'a ConsumerEntry>,
	eligible: Vec<bool>,
	raw_expected: Vec<Option<ExpectedRef>>,
	formatter_commands: Vec<String>,
}

/// Evaluate all `consumers` in `file`, splice changes in a single forward pass,
/// and run any matching `[[formatters]]` entries.
#[cold]
#[inline(never)]
fn evaluate_and_format_file<'a>(
	ctx: &'a ProjectContext,
	formatter_pipeline: &FormatterPipeline,
	render_cache: &mut RenderCache<'a>,
	file: &'a Path,
	consumers: Vec<&'a ConsumerEntry>,
	render_errors: &mut Vec<RenderError>,
	mut orphans: Option<&mut Vec<OrphanConsumer>>,
) -> MdtResult<FormattedFileEval<'a>> {
	let raw = std::fs::read_to_string(file)?;
	let original = normalize_line_endings(&raw);
	let ordered_consumers = sort_consumers_in_file(consumers);
	let mut eligible = vec![false; ordered_consumers.len()];
	let mut raw_expected: Vec<Option<ExpectedRef>> =
		(0..ordered_consumers.len()).map(|_| None).collect();

	for (index, consumer) in ordered_consumers.iter().enumerate() {
		let prefix = closing_tag_prefix(consumer, &original);
		let expected = match render_cache.expected_content_ref(ctx, consumer, prefix) {
			ExpectedEval::Rendered(expected) => expected,
			ExpectedEval::NoProvider => {
				if let Some(orphans) = orphans.as_deref_mut() {
					orphans.push(orphan_consumer(ctx, consumer));
				}
				continue;
			}
			ExpectedEval::RenderFailed(message) => {
				crate::mdt_warn!(
					"template render failed file={} block={} error={message}",
					consumer.file.display(),
					consumer.block.name
				);
				render_errors.push(render_error(consumer, message));
				continue;
			}
		};

		eligible[index] = true;
		raw_expected[index] = Some(expected);
	}

	let mut edits: Vec<(usize, usize, &str)> = Vec::new();
	for (index, consumer) in ordered_consumers.iter().enumerate() {
		if let Some(expected_ref) = &raw_expected[index] {
			let expected_str = expected_ref.as_str(&render_cache.padded_store);
			if consumer.content != expected_str {
				edits.push((
					consumer.block.opening.end.offset,
					consumer.block.closing.start.offset,
					expected_str,
				));
			}
		}
	}

	let pre_format = if edits.is_empty() {
		Cow::Borrowed(original.as_str())
	} else {
		Cow::Owned(splice_ranges(&original, &mut edits).0)
	};

	let (candidate, formatter_commands) =
		apply_formatter_pipeline(formatter_pipeline, ctx, file, &pre_format)?;

	Ok(FormattedFileEval {
		raw,
		original,
		candidate,
		ordered_consumers,
		eligible,
		raw_expected,
		formatter_commands,
	})
}

/// Check whether all consumer blocks in the project are up to date.
/// Consumer blocks that reference non-existent providers are skipped here;
/// they are reported through [`ProjectContext::find_missing_providers`].
/// Template render errors are collected rather than aborting, so the check
/// reports all problems in a single pass.
pub fn check_project(ctx: &ProjectContext) -> MdtResult<CheckResult> {
	crate::mdt_debug!("checking project providers={} consumers={} has_formatters={}", ctx.project.providers.len(), ctx.project.consumers.len(), !ctx.formatters.is_empty());

	if ctx.formatters.is_empty() {
		return check_project_without_formatters(ctx);
	}

	let formatter_pipeline = FormatterPipeline::compile(&ctx.formatters);
	let mut render_cache = RenderCache::new(ctx);
	let mut stale = Vec::new();
	let mut stale_files = Vec::new();
	let mut render_errors = Vec::new();
	let mut orphans = Vec::new();
	let warnings = collect_template_warnings(ctx, &UpdateScope::all());
	crate::mdt_debug!("collected template warnings warnings={}", warnings.len());

	let consumers_by_file = group_consumers_by_file(&ctx.project.consumers);

	for (file, consumers) in consumers_by_file {
		crate::mdt_trace!("checking file file={} consumers={}", file.display(), consumers.len());
		let eval = evaluate_and_format_file(
			ctx,
			&formatter_pipeline,
			&mut render_cache,
			file,
			consumers,
			&mut render_errors,
			Some(&mut orphans),
		)?;

		if eval.formatter_commands.is_empty() {
			for (index, consumer) in eval.ordered_consumers.iter().enumerate() {
				let Some(expected_ref) = &eval.raw_expected[index] else {
					continue;
				};
				let expected_str = expected_ref.as_str(&render_cache.padded_store);
				if !content_matches(&consumer.content, expected_str, &ctx.comparison) {
					stale.push(stale_entry(consumer, expected_str.to_string()));
				}
			}
			continue;
		}

		if eval.candidate == eval.original {
			continue;
		}

		let final_contents = parse_candidate_consumer_contents(
			ctx,
			file,
			&eval.candidate,
			&eval.ordered_consumers,
			&eval.formatter_commands,
		)?;
		let mut file_stale_count = 0;

		for (index, consumer) in eval.ordered_consumers.iter().enumerate() {
			if !eval.eligible[index] {
				continue;
			}

			let expected = final_contents[index].clone();

			if !content_matches(&consumer.content, &expected, &ctx.comparison) {
				file_stale_count += 1;

				stale.push(stale_entry(consumer, expected));
			}
		}

		if file_stale_count == 0 {
			stale_files.push(StaleFileEntry {
				file: file.to_path_buf(),
				current_content: eval.original,
				expected_content: eval.candidate,
			});
		}
	}

	// Files are visited in hash order; report orphans in source order.
	orphans.sort_by(|a, b| (&a.file, a.line, a.column).cmp(&(&b.file, b.line, b.column)));

	check_provider_tables(ctx, &mut stale);

	crate::mdt_debug!("check complete stale={} stale_files={} render_errors={} orphans={}", stale.len(), stale_files.len(), render_errors.len(), orphans.len());

	Ok(CheckResult {
		stale,
		stale_files,
		render_errors,
		orphans,
		warnings,
	})
}

/// Compute the updated file contents for the consumer blocks `scope` selects.
///
/// Consumers whose provider fails to render are left untouched and reported
/// in [`UpdateResult::render_errors`]; every other in-scope consumer is still
/// updated. Render failures for out-of-scope consumers never reach this
/// function, so they neither block the scoped write nor appear in the result.
/// `[[formatters]]` run only for files the scope touches: a file enters the
/// pipeline when at least one of its consumers is in scope. Use
/// [`UpdateScope::all`] to update every consumer, like an unscoped
/// `mdt update`.
pub fn compute_updates(ctx: &ProjectContext, scope: &UpdateScope) -> MdtResult<UpdateResult> {
	crate::mdt_debug!("computing updates providers={} consumers={} has_formatters={}", ctx.project.providers.len(), ctx.project.consumers.len(), !ctx.formatters.is_empty());

	validate_scope(ctx, scope)?;

	if ctx.formatters.is_empty() {
		return compute_updates_without_formatters(ctx, scope);
	}

	let formatter_pipeline = FormatterPipeline::compile(&ctx.formatters);
	let mut render_cache = RenderCache::new(ctx);
	let mut file_contents: HashMap<PathBuf, String> = HashMap::new();
	let mut updated_count = 0;
	let mut render_errors = Vec::new();
	let warnings = collect_template_warnings(ctx, scope);
	let consumers_by_file = group_consumers_by_file(&ctx.project.consumers);

	for (file, consumers) in consumers_by_file {
		let scoped_consumers: Vec<&ConsumerEntry> = consumers
			.into_iter()
			.filter(|consumer| scope.matches(consumer))
			.collect();

		// Formatter normalization rewrites the whole file, so a scoped update
		// leaves files without a single in-scope consumer alone.
		if scoped_consumers.is_empty() {
			continue;
		}

		crate::mdt_trace!("processing file for updates file={}", file.display());
		let eval = evaluate_and_format_file(
			ctx,
			&formatter_pipeline,
			&mut render_cache,
			file,
			scoped_consumers,
			&mut render_errors,
			None,
		)?;

		if eval.candidate == eval.original {
			continue;
		}

		if eval.formatter_commands.is_empty() {
			updated_count += eval
				.ordered_consumers
				.iter()
				.enumerate()
				.filter(|(index, consumer)| {
					eval.raw_expected[*index].as_ref().is_some_and(|expected| {
						consumer.content != expected.as_str(&render_cache.padded_store)
					})
				})
				.count();
		} else {
			let final_contents = parse_candidate_consumer_contents(
				ctx,
				file,
				&eval.candidate,
				&eval.ordered_consumers,
				&eval.formatter_commands,
			)?;
			updated_count += eval
				.ordered_consumers
				.iter()
				.enumerate()
				.filter(|(index, consumer)| {
					eval.eligible[*index] && consumer.content != final_contents[*index]
				})
				.count();
		}

		let restored = match restore_line_endings_cow(&eval.candidate, &eval.raw) {
			Cow::Borrowed(_) => eval.candidate,
			Cow::Owned(restored) => restored,
		};
		file_contents.insert(file.to_path_buf(), restored);
	}

	crate::mdt_debug!("updates computed updated_files={} updated_count={updated_count}", file_contents.len());

	apply_provider_table_updates(ctx, &mut file_contents, &mut updated_count)?;

	Ok(UpdateResult {
		updated_files: file_contents,
		updated_count,
		render_errors,
		warnings,
	})
}

/// Compute and atomically write updates directly to disk without buffering all
/// modified file contents in memory.
///
/// When `[[formatters]]` is not configured, dirty files are grouped by parent
/// directory and each file is spliced and atomically written in a single
/// parallel pass (avoiding both a second worker pool and Linux parent-directory
/// `i_rwsem` contention). Falls back to [`compute_updates`] + [`write_updates`]
/// when `[[formatters]]` are configured.
pub fn compute_and_write_updates(
	ctx: &ProjectContext,
	scope: &UpdateScope,
) -> MdtResult<UpdateSummary> {
	compute_and_write_updates_with_sources(ctx, scope, &HashMap::new())
}

/// Like [`compute_and_write_updates`], reusing retained file contents and
/// filesystem metadata captured during scanning so dirty files are spliced and
/// atomically written without redundant `read_to_string` or `symlink_metadata`
/// syscalls.
#[allow(clippy::implicit_hasher)]
pub fn compute_and_write_updates_with_sources(
	ctx: &ProjectContext,
	scope: &UpdateScope,
	retained: &HashMap<PathBuf, RetainedFile>,
) -> MdtResult<UpdateSummary> {
	crate::mdt_debug!(
		"computing and writing updates providers={} consumers={} has_formatters={}",
		ctx.project.providers.len(),
		ctx.project.consumers.len(),
		!ctx.formatters.is_empty()
	);

	validate_scope(ctx, scope)?;

	if !ctx.formatters.is_empty() {
		let updates = compute_updates(ctx, scope)?;
		write_updates(&updates)?;
		return Ok(UpdateSummary {
			updated_paths: updates.updated_files.into_keys().collect(),
			updated_count: updates.updated_count,
			render_errors: updates.render_errors,
			warnings: updates.warnings,
		});
	}

	let (render_cache, dirty_by_file, render_errors, warnings) =
		collect_dirty_consumer_edits(ctx, scope, Some(retained))?;
	let padded_store = &render_cache.padded_store;
	let pid = std::process::id();
	let dirty_file_count = dirty_by_file.len();
	let mut updated_paths = Vec::with_capacity(dirty_file_count);
	let mut updated_count = 0usize;

	if dirty_file_count < 8 {
		for (file, pending_edits) in dirty_by_file {
			if let Some(count) =
				splice_and_write_file(file, &pending_edits, padded_store, retained, pid)?
			{
				updated_count += count;
				updated_paths.push(file.to_path_buf());
			}
		}
	} else {
		let mut by_dir: HashMap<&Path, Vec<DirtyFileEdits<'_>>> = HashMap::new();
		for (file, edits) in dirty_by_file {
			let parent = file.parent().unwrap_or_else(|| Path::new(""));
			by_dir.entry(parent).or_default().push((file, edits));
		}

		let workers = crate::project::cached_parallelism().min(by_dir.len());
		if workers <= 1 {
			for group in by_dir.into_values() {
				for (file, pending_edits) in group {
					if let Some(count) =
						splice_and_write_file(file, &pending_edits, padded_store, retained, pid)?
					{
						updated_count += count;
						updated_paths.push(file.to_path_buf());
					}
				}
			}
		} else {
			let mut groups: Vec<Vec<DirtyFileEdits<'_>>> = by_dir.into_values().collect();
			groups.sort_unstable_by_key(|group| Reverse(group.len()));
			let next_group = std::sync::atomic::AtomicUsize::new(0);
			let aborted = std::sync::atomic::AtomicBool::new(false);

			let results: Vec<MdtResult<(Vec<PathBuf>, usize)>> = std::thread::scope(|thread_scope| {
				let groups = &groups;
				let next_group = &next_group;
				let aborted = &aborted;

				let run_worker = || -> MdtResult<(Vec<PathBuf>, usize)> {
					let mut local_paths = Vec::new();
					let mut local_count = 0usize;
					loop {
						if aborted.load(std::sync::atomic::Ordering::Relaxed) {
							return Ok((local_paths, local_count));
						}
						let idx = next_group.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
						let Some(group) = groups.get(idx) else {
							return Ok((local_paths, local_count));
						};
						for (file, pending_edits) in group {
							match splice_and_write_file(
								file,
								pending_edits,
								padded_store,
								retained,
								pid,
							) {
								Ok(Some(count)) => {
									local_count += count;
									local_paths.push(file.to_path_buf());
								}
								Ok(None) => {}
								Err(err) => {
									aborted.store(true, std::sync::atomic::Ordering::Relaxed);
									return Err(err);
								}
							}
						}
					}
				};

				let handles: Vec<_> = (1..workers).map(|_| thread_scope.spawn(run_worker)).collect();
				let mut out = Vec::with_capacity(workers);
				out.push(run_worker());
				for handle in handles {
					out.push(
						handle
							.join()
							.unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
					);
				}
				out
			});

			for batch in results {
				let (paths, count) = batch?;
				updated_count += count;
				updated_paths.extend(paths);
			}
		}
	}

	if ctx.format.tables || ctx.format.trailing_whitespace {
		let mut provider_files: HashMap<PathBuf, String> = HashMap::new();
		apply_provider_table_updates(ctx, &mut provider_files, &mut updated_count)?;
		for (path, content) in provider_files {
			let (known_mode, known_not_symlink) = match retained.get(&path) {
				Some(ret) => (ret.mode, !ret.is_symlink),
				None => (None, false),
			};
			write_file_atomically_known(&path, &content, pid, known_mode, known_not_symlink)?;
			if !updated_paths.contains(&path) {
				updated_paths.push(path);
			}
		}
	}

	Ok(UpdateSummary {
		updated_paths,
		updated_count,
		render_errors,
		warnings,
	})
}

fn splice_and_write_file(
	file: &Path,
	pending_edits: &[(&ConsumerEntry, ExpectedRef)],
	padded_store: &[String],
	retained: &HashMap<PathBuf, RetainedFile>,
	pid: u32,
) -> MdtResult<Option<usize>> {
	let ret = retained.get(file);
	let Some((content, count)) = splice_file_updates_slice(file, pending_edits, padded_store, ret)?
	else {
		return Ok(None);
	};
	let (known_mode, known_not_symlink) = match ret {
		Some(ret) => (ret.mode, !ret.is_symlink),
		None => (None, false),
	};
	write_file_atomically_known(file, &content, pid, known_mode, known_not_symlink)?;
	Ok(Some(count))
}

fn check_project_without_formatters(ctx: &ProjectContext) -> MdtResult<CheckResult> {
	let mut stale = Vec::new();
	let mut render_errors = Vec::new();
	let mut orphans = Vec::new();

	// Lazily populated only for rare single-line commented source blocks where
	// the closing-tag prefix precedes the opening tag on the same line.
	let mut file_contents: HashMap<PathBuf, String> = HashMap::new();
	let mut render_cache = RenderCache::new(ctx);
	let warnings = collect_template_warnings(ctx, &UpdateScope::all());

	for consumer in &ctx.project.consumers {
		let prefix = resolve_closing_prefix(consumer, &mut file_contents, None)?;

		match render_cache.expected_content_ref(ctx, consumer, prefix) {
			ExpectedEval::Rendered(expected_ref) => {
				let expected_str = expected_ref.as_str(&render_cache.padded_store);
				if !content_matches(&consumer.content, expected_str, &ctx.comparison) {
					stale.push(stale_entry(consumer, expected_str.to_string()));
				}
			}
			ExpectedEval::NoProvider => orphans.push(orphan_consumer(ctx, consumer)),
			ExpectedEval::RenderFailed(message) => {
				render_errors.push(render_error(consumer, message));
			}
		}
	}

	check_provider_tables(ctx, &mut stale);

	Ok(CheckResult {
		stale,
		stale_files: Vec::new(),
		render_errors,
		orphans,
		warnings,
	})
}

/// Splice `(start, end, replacement)` byte ranges into `original` in a single
/// forward pass, returning the spliced text and number of applied ranges.
fn splice_ranges(original: &str, edits: &mut [(usize, usize, &str)]) -> (String, usize) {
	edits.sort_by_key(|&(start, _, _)| start);

	let delta_est: isize = edits
		.iter()
		.map(|&(start, end, replacement)| {
			replacement.len() as isize - end.saturating_sub(start) as isize
		})
		.sum();
	let cap = (original.len() as isize + delta_est).max(0) as usize;
	let mut out = String::with_capacity(cap);
	let mut cursor = 0usize;
	let mut applied = 0usize;

	for &(start, end, replacement) in edits.iter() {
		if start >= cursor && start <= end && end <= original.len() {
			out.push_str(&original[cursor..start]);
			out.push_str(replacement);
			cursor = end;
			applied += 1;
		}
	}

	if applied == 0 {
		return (String::new(), 0);
	}

	out.push_str(&original[cursor..]);
	(out, applied)
}

type DirtyFileEdits<'a> = (&'a Path, Vec<(&'a ConsumerEntry, ExpectedRef)>);

fn splice_file_updates_slice(
	file: &Path,
	pending_edits: &[(&ConsumerEntry, ExpectedRef)],
	padded_store: &[String],
	retained: Option<&RetainedFile>,
) -> MdtResult<Option<(String, usize)>> {
	let raw: Cow<'_, str> = match retained {
		Some(ret) => Cow::Borrowed(ret.content.as_str()),
		None => Cow::Owned(std::fs::read_to_string(file)?),
	};
	let original = normalize_line_endings_cow(&raw);
	let mut ranges: Vec<(usize, usize, &str)> = pending_edits
		.iter()
		.map(|(c, new_ref)| {
			(
				c.block.opening.end.offset,
				c.block.closing.start.offset,
				new_ref.as_str(padded_store),
			)
		})
		.collect();

	let (out, file_updated) = splice_ranges(&original, &mut ranges);
	if file_updated == 0 {
		return Ok(None);
	}

	let final_content = match restore_line_endings_cow(&out, &raw) {
		Cow::Borrowed(_) => out,
		Cow::Owned(restored) => restored,
	};
	Ok(Some((final_content, file_updated)))
}

type DirtyConsumerMap<'a> = HashMap<&'a Path, Vec<(&'a ConsumerEntry, ExpectedRef)>>;

fn collect_dirty_consumer_edits<'a>(
	ctx: &'a ProjectContext,
	scope: &UpdateScope,
	retained: Option<&HashMap<PathBuf, RetainedFile>>,
) -> MdtResult<(
	RenderCache<'a>,
	DirtyConsumerMap<'a>,
	Vec<RenderError>,
	Vec<TemplateWarning>,
)> {
	let mut render_errors = Vec::new();
	let mut render_cache = RenderCache::new(ctx);
	let warnings = collect_template_warnings(ctx, scope);
	let mut lazy_file_cache: HashMap<PathBuf, String> = HashMap::new();
	let mut dirty_by_file: DirtyConsumerMap<'a> = HashMap::new();

	for consumer in &ctx.project.consumers {
		if !scope.matches(consumer) {
			continue;
		}

		let prefix = resolve_closing_prefix(consumer, &mut lazy_file_cache, retained)?;

		let expected_ref = match render_cache.expected_content_ref(ctx, consumer, prefix) {
			ExpectedEval::Rendered(expected_ref) => expected_ref,
			ExpectedEval::NoProvider => continue,
			ExpectedEval::RenderFailed(message) => {
				render_errors.push(render_error(consumer, message));
				continue;
			}
		};

		// Clean consumers need zero disk reads and zero map/vec allocations.
		if consumer.content != expected_ref.as_str(&render_cache.padded_store) {
			dirty_by_file
				.entry(consumer.file.as_path())
				.or_default()
				.push((consumer, expected_ref));
		}
	}

	Ok((render_cache, dirty_by_file, render_errors, warnings))
}

fn compute_updates_without_formatters(
	ctx: &ProjectContext,
	scope: &UpdateScope,
) -> MdtResult<UpdateResult> {
	let mut file_contents: HashMap<PathBuf, String> = HashMap::new();
	let mut updated_count = 0;
	let (render_cache, dirty_by_file, render_errors, warnings) =
		collect_dirty_consumer_edits(ctx, scope, None)?;
	let padded_store = &render_cache.padded_store;

	let dirty_files: Vec<DirtyFileEdits<'_>> = dirty_by_file.into_iter().collect();

	let workers = if dirty_files.len() < 12 {
		1
	} else {
		crate::project::cached_parallelism().min(dirty_files.len() / 4)
	};

	if workers <= 1 {
		for (file, pending_edits) in dirty_files {
			if let Some((content, count)) =
				splice_file_updates_slice(file, &pending_edits, padded_store, None)?
			{
				updated_count += count;
				file_contents.insert(file.to_path_buf(), content);
			}
		}
	} else {
		let chunk_size = dirty_files.len().div_ceil(workers);
		let mut chunks: Vec<Vec<DirtyFileEdits<'_>>> = Vec::with_capacity(workers);
		let mut iter = dirty_files.into_iter();
		loop {
			let chunk: Vec<_> = iter.by_ref().take(chunk_size).collect();
			if chunk.is_empty() {
				break;
			}
			chunks.push(chunk);
		}

		let results: Vec<MdtResult<Vec<(PathBuf, String, usize)>>> =
			std::thread::scope(|thread_scope| {
				let mut iter = chunks.into_iter();
				let first = iter.next();
				let handles: Vec<_> = iter
					.map(|chunk| {
						thread_scope.spawn(move || {
							let mut out = Vec::with_capacity(chunk.len());
							for (file, edits) in chunk {
								if let Some((content, count)) =
									splice_file_updates_slice(file, &edits, padded_store, None)?
								{
									out.push((file.to_path_buf(), content, count));
								}
							}
							Ok(out)
						})
					})
					.collect();

				let mut all = Vec::with_capacity(handles.len() + 1);
				if let Some(chunk) = first {
					let res = (|| -> MdtResult<Vec<(PathBuf, String, usize)>> {
						let mut out = Vec::with_capacity(chunk.len());
						for (file, edits) in chunk {
							if let Some((content, count)) =
								splice_file_updates_slice(file, &edits, padded_store, None)?
							{
								out.push((file.to_path_buf(), content, count));
							}
						}
						Ok(out)
					})();
					all.push(res);
				}
				for handle in handles {
					all.push(
						handle
							.join()
							.unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
					);
				}
				all
			});

		for batch in results {
			for (path, content, count) in batch? {
				updated_count += count;
				file_contents.insert(path, content);
			}
		}
	}

	apply_provider_table_updates(ctx, &mut file_contents, &mut updated_count)?;

	Ok(UpdateResult {
		updated_files: file_contents,
		updated_count,
		render_errors,
		warnings,
	})
}

fn group_consumers_by_file(consumers: &[ConsumerEntry]) -> HashMap<&Path, Vec<&ConsumerEntry>> {
	let mut grouped: HashMap<&Path, Vec<&ConsumerEntry>> = HashMap::new();

	for consumer in consumers {
		grouped
			.entry(consumer.file.as_path())
			.or_default()
			.push(consumer);
	}

	grouped
}

fn sort_consumers_in_file(mut consumers: Vec<&ConsumerEntry>) -> Vec<&ConsumerEntry> {
	consumers.sort_by(|a, b| {
		a.block
			.opening
			.start
			.offset
			.cmp(&b.block.opening.start.offset)
	});
	consumers
}

/// Local providers whose content changes under `[format] tables` normalization,
/// paired with their qualified name and normalized content. External and remote
/// provider libraries are read-only and never rewritten.
fn unnormalized_providers(ctx: &ProjectContext) -> Vec<(&str, &ProviderEntry, String)> {
	if !ctx.format.tables && !ctx.format.trailing_whitespace {
		return Vec::new();
	}

	ctx.project
		.providers
		.iter()
		.filter(|(_, provider)| {
			provider.origin == TemplateOrigin::Local && provider.file.starts_with(&ctx.root)
		})
		.filter_map(|(qualified_name, provider)| {
			match crate::format::normalize_cow(&provider.content, ctx.format) {
				Cow::Owned(normalized) if normalized != provider.content => {
					Some((qualified_name.as_str(), provider, normalized))
				}
				Cow::Borrowed(_) | Cow::Owned(_) => None,
			}
		})
		.collect()
}

/// Staleness report for a provider block whose tables are not aligned.
fn provider_stale_entry(
	qualified_name: &str,
	provider: &ProviderEntry,
	expected_content: String,
) -> StaleEntry {
	StaleEntry {
		file: provider.file.clone(),
		block_name: qualified_name.to_string(),
		current_content: provider.content.clone(),
		expected_content,
		line: provider.block.opening.start.line,
		column: provider.block.opening.start.column,
	}
}

/// Report provider blocks whose tables are not aligned as stale.
fn check_provider_tables(ctx: &ProjectContext, stale: &mut Vec<StaleEntry>) {
	for (qualified_name, provider, normalized) in unnormalized_providers(ctx) {
		stale.push(provider_stale_entry(qualified_name, provider, normalized));
	}
}

/// Rewrite provider blocks whose tables are unaligned, so `*.t.md` files and
/// their consumers carry identical table bytes.
///
/// Splices run against a fresh parse of each file's current content — the
/// in-memory candidate when the consumer pass already rewrote the file, the
/// file on disk otherwise — because the formatter pipeline may have shifted
/// offsets after the scan.
#[cold]
#[inline(never)]
fn apply_provider_table_updates(
	ctx: &ProjectContext,
	file_contents: &mut HashMap<PathBuf, String>,
	updated_count: &mut usize,
) -> MdtResult<()> {
	let mut updates_by_file: HashMap<PathBuf, Vec<(&ProviderEntry, String)>> = HashMap::new();

	for (_, provider, normalized) in unnormalized_providers(ctx) {
		updates_by_file
			.entry(provider.file.clone())
			.or_default()
			.push((provider, normalized));
	}

	for (file, updates) in updates_by_file {
		let raw = std::fs::read_to_string(&file)?;
		let base = match file_contents.remove(&file) {
			Some(candidate) => normalize_line_endings(&candidate),
			None => normalize_line_endings(&raw),
		};
		let (blocks, _) = parse_with_diagnostics(&base);

		let mut ranges: Vec<(usize, usize, &str)> = updates
			.iter()
			.filter_map(|(provider, normalized)| {
				let block = blocks.iter().find(|block| {
					matches!(block.r#type, BlockType::Provider)
						&& block.name == provider.block.name
				})?;
				Some((
					block.opening.end.offset,
					block.closing.start.offset,
					normalized.as_str(),
				))
			})
			.collect();

		let (spliced, changed) = if ranges.is_empty() {
			(base, 0)
		} else {
			splice_ranges(&base, &mut ranges)
		};

		*updated_count += changed;
		let restored = match restore_line_endings_cow(&spliced, &raw) {
			Cow::Borrowed(_) => spliced,
			Cow::Owned(restored) => restored,
		};
		file_contents.insert(file, restored);
	}

	Ok(())
}

#[cold]
#[inline(never)]
fn apply_formatter_pipeline(
	pipeline: &FormatterPipeline,
	ctx: &ProjectContext,
	file: &Path,
	content: &str,
) -> MdtResult<(String, Vec<String>)> {
	let matching_entries = pipeline.entries_for(&ctx.root, file);
	let mut matching_commands = Vec::with_capacity(matching_entries.len());
	let mut current = content.to_string();

	for entry in matching_entries {
		matching_commands.push(entry.command.clone());
		current = run_formatter_command(ctx, file, entry, &current)?;
	}

	Ok((current, matching_commands))
}

/// Formatter pipeline with precompiled glob matchers and pre-interpolated
/// command templates, built once per check/update run so per-file routing does
/// not recompile patterns or re-parse templates for every scanned file.
struct FormatterPipeline {
	entries: Vec<FormatterPipelineEntry>,
}

struct FormatterPipelineEntry {
	command: String,
	interpolated: Result<String, String>,
	patterns: crate::config::FormatterRuleSet,
	ignore: crate::config::FormatterRuleSet,
}

impl FormatterPipeline {
	fn compile(formatters: &[crate::config::FormatterConfig]) -> Self {
		Self {
			entries: formatters
				.iter()
				.map(|formatter| {
					FormatterPipelineEntry {
						interpolated: interpolate_formatter_command(&formatter.command),
						command: formatter.command.clone(),
						patterns: crate::config::FormatterRuleSet::compile(&formatter.patterns),
						ignore: crate::config::FormatterRuleSet::compile(&formatter.ignore),
					}
				})
				.collect(),
		}
	}

	/// Returns the entries matching `file`, in declaration order.
	fn entries_for(&self, root: &Path, file: &Path) -> Vec<&FormatterPipelineEntry> {
		let relative = file.strip_prefix(root).unwrap_or(file);
		let key = relative.to_string_lossy().replace('\\', "/");

		self.entries
			.iter()
			.filter(|entry| entry.patterns.is_match(&key) && !entry.ignore.is_match(&key))
			.collect()
	}
}

/// Environment variables that carry the formatter template values.
///
/// `{{ filePath }}`, `{{ relativeFilePath }}`, and `{{ rootDirectory }}` render
/// as references to these variables rather than as the raw paths, so the
/// shell expands them as data. Pasting a path into `sh -c` would let a file
/// named ``a$(cmd).md`` run `cmd`.
const FORMATTER_FILE_PATH_ENV: &str = "MDT_FILE_PATH";
const FORMATTER_RELATIVE_FILE_PATH_ENV: &str = "MDT_RELATIVE_FILE_PATH";
const FORMATTER_ROOT_DIRECTORY_ENV: &str = "MDT_ROOT_DIRECTORY";

/// Reference an environment variable in the shell that runs formatter
/// commands (`sh` on Unix, `cmd` on Windows).
fn shell_variable_reference(name: &str) -> String {
	if cfg!(windows) {
		format!("%{name}%")
	} else {
		format!("${{{name}}}")
	}
}

#[cold]
#[inline(never)]
fn run_formatter_command(
	ctx: &ProjectContext,
	file: &Path,
	entry: &FormatterPipelineEntry,
	input: &str,
) -> MdtResult<String> {
	let relative_file = file.strip_prefix(&ctx.root).unwrap_or(file);
	let interpolated = match &entry.interpolated {
		Ok(interpolated) => interpolated.as_str(),
		Err(reason) => {
			return Err(MdtError::Formatter {
				file: relative_file.display().to_string(),
				command: entry.command.clone(),
				reason: reason.clone(),
			});
		}
	};
	let mut command_builder = if cfg!(windows) {
		let mut command_builder = Command::new("cmd");
		command_builder.arg("/C").arg(interpolated);
		command_builder
	} else {
		let mut command_builder = Command::new("sh");
		command_builder.arg("-c").arg(interpolated);
		command_builder
	};

	let mut child = command_builder
		.current_dir(&ctx.root)
		.env(FORMATTER_FILE_PATH_ENV, file)
		.env(FORMATTER_RELATIVE_FILE_PATH_ENV, relative_file)
		.env(FORMATTER_ROOT_DIRECTORY_ENV, &ctx.root)
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()?;

	// Feed stdin from a dedicated thread while the main thread drains stdout.
	// Writing all input before reading output can deadlock when the formatter
	// fills its stdout pipe while we are still writing a large file.
	let stdin = child.stdin.take();
	let output = std::thread::scope(|scope| {
		let writer = stdin.map(|mut stdin| {
			scope.spawn(move || {
				// A write error here (e.g. formatter exited early) surfaces as
				// a non-zero exit status below; dropping stdin closes the pipe
				// so formatters reading to EOF still terminate.
				let _ = stdin.write_all(input.as_bytes());
			})
		});

		let output = child.wait_with_output();

		if let Some(writer) = writer {
			let _ = writer.join();
		}

		output
	})?;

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
		return Err(MdtError::Formatter {
			file: relative_file.display().to_string(),
			command: interpolated.to_string(),
			reason,
		});
	}

	Ok(normalize_line_endings(&String::from_utf8_lossy(
		&output.stdout,
	)))
}

/// Directly substitute the three supported formatter placeholders
/// (`{{ filePath }}`, `{{ relativeFilePath }}`, `{{ rootDirectory }}`) with
/// shell environment-variable references.
fn interpolate_formatter_command(command: &str) -> Result<String, String> {
	if !has_template_syntax(command) {
		return Ok(command.to_string());
	}

	let bytes = command.as_bytes();
	let mut out = String::with_capacity(command.len() + 32);
	let mut last_literal = 0usize;
	let mut scan = 0usize;

	while let Some(rel) = memchr::memchr(b'{', &bytes[scan..]) {
		let idx = scan + rel;
		match bytes.get(idx + 1) {
			Some(b'%' | b'#') => {
				return Err("invalid formatter command template: unsupported template tag".to_string());
			}
			Some(b'{') => {
				let Some(close_idx) = find_double_close_brace(bytes, idx + 2) else {
					return Err(
						"invalid formatter command template: unclosed `{{` delimiter".to_string(),
					);
				};
				out.push_str(&command[last_literal..idx]);
				let inner = command[idx + 2..close_idx].trim();
				match inner {
					"filePath" => out.push_str(&shell_variable_reference(FORMATTER_FILE_PATH_ENV)),
					"relativeFilePath" => {
						out.push_str(&shell_variable_reference(FORMATTER_RELATIVE_FILE_PATH_ENV));
					}
					"rootDirectory" => {
						out.push_str(&shell_variable_reference(FORMATTER_ROOT_DIRECTORY_ENV));
					}
					other if is_simple_ident_segment(other) => {}
					other => {
						return Err(format!(
							"invalid formatter command template: unsupported expression `{other}`"
						));
					}
				}
				last_literal = close_idx + 2;
				scan = close_idx + 2;
			}
			_ => scan = idx + 1,
		}
	}

	out.push_str(&command[last_literal..]);
	Ok(out)
}

fn parse_candidate_consumer_contents(
	ctx: &ProjectContext,
	file: &Path,
	content: &str,
	consumers: &[&ConsumerEntry],
	formatter_commands: &[String],
) -> MdtResult<Vec<String>> {
	let expected_consumer_count = consumers.len();
	// Blocks named in `[exclude] blocks` are never scanned, so keep only the
	// names this file's scan produced when matching blocks back up.
	let managed_names: HashSet<&str> = consumers
		.iter()
		.map(|consumer| consumer.block.name.as_str())
		.collect();
	let normalized = normalize_line_endings(content);
	let (blocks, _) = if is_markdown_path(file) {
		parse_with_diagnostics(&normalized)
	} else {
		parse_source_with_diagnostics(&normalized, &ctx.markdown_codeblocks)
	};

	let consumer_contents: Vec<String> = blocks
		.into_iter()
		.filter(|block| {
			matches!(block.r#type, BlockType::Consumer | BlockType::Inline)
				&& managed_names.contains(block.name.as_str())
		})
		.map(|block| extract_content_between_tags(&normalized, &block))
		.collect();

	if consumer_contents.len() != expected_consumer_count {
		return Err(MdtError::Formatter {
			file: file
				.strip_prefix(&ctx.root)
				.unwrap_or(file)
				.display()
				.to_string(),
			command: formatter_commands.join(" && "),
			reason: format!(
				"formatter pipeline changed the number of consumer blocks from {} to {}",
				expected_consumer_count,
				consumer_contents.len()
			),
		});
	}

	Ok(consumer_contents)
}

/// Collect warnings about undefined template variables across provider blocks
/// that have at least one consumer in `scope`. Each provider is checked at
/// most once even if it has multiple consumers. Checks pass
/// [`UpdateScope::all`] so they keep reporting on the whole project.
fn collect_template_warnings(
	ctx: &ProjectContext,
	scope: &UpdateScope,
) -> Vec<TemplateWarning> {
	let provider_count = ctx.project.providers.len();
	if provider_count == 0 {
		return Vec::new();
	}

	let mut warnings = Vec::new();
	let mut checked_providers: HashSet<&str> = HashSet::with_capacity(provider_count);
	let mut checked_found = 0usize;

	// Only check providers that are actually referenced by consumers.
	for consumer in &ctx.project.consumers {
		if consumer.block.r#type != BlockType::Consumer || !scope.matches(consumer) {
			continue;
		}

		let name = consumer.block.name.as_str();

		if !checked_providers.insert(name) {
			continue;
		}

		let Some(provider) = ctx.project.providers.get(name) else {
			continue;
		};
		checked_found += 1;

		if !has_template_syntax(&provider.content) {
			if checked_found == provider_count {
				break;
			}
			continue;
		}

		let ns_cfg = provider
			.namespace
			.as_deref()
			.and_then(|ns| ctx.namespace_contexts.get(ns));
		let has_allowed_project_data = match ns_cfg.and_then(|cfg| cfg.data_allowlist.as_deref()) {
			Some(allowlist) => allowlist.iter().any(|key| ctx.data.contains_key(key)),
			None => !ctx.data.is_empty(),
		};
		let has_ns_vars = ns_cfg.is_some_and(|cfg| !cfg.vars.is_empty());
		let template_rendered =
			has_allowed_project_data || has_ns_vars || !provider.block.arguments.is_empty();

		let is_undefined = |var: &str| -> bool {
			if template_rendered {
				let root_var = var.split('.').next().unwrap_or(var);
				let in_ns_vars = ns_cfg.is_some_and(|cfg| cfg.vars.contains_key(root_var));
				let in_project_data = ctx.data.contains_key(root_var)
					&& ns_cfg
						.and_then(|cfg| cfg.data_allowlist.as_deref())
						.is_none_or(|allow| allow.iter().any(|key| key == root_var));
				let in_args = provider
					.block
					.arguments
					.iter()
					.any(|param| param == root_var);
				!in_ns_vars && !in_project_data && !in_args
			} else {
				var.contains('.')
			}
		};

		let undefined: Vec<String> = undeclared_variables(&provider.content)
			.unwrap_or_default()
			.into_iter()
			.filter(|var| is_undefined(var))
			.collect();

		if !undefined.is_empty() {
			warnings.push(TemplateWarning {
				provider_file: provider.file.clone(),
				block_name: name.to_string(),
				undefined_variables: undefined,
				template_rendered,
			});
		}

		if checked_found == provider_count {
			break;
		}
	}

	warnings
}

/// Write the updated contents back to disk.
///
/// When multiple directories have updated files, writes are partitioned by
/// parent directory across workers so distinct directories write concurrently
/// while files within the same directory remain strictly serialized (avoiding
/// parent directory inode `i_rwsem` contention on Linux).
pub fn write_updates(updates: &UpdateResult) -> MdtResult<()> {
	crate::mdt_debug!("write_updates file_count={}", updates.updated_files.len());
	let pid = std::process::id();
	if updates.updated_files.len() < 8 {
		for (path, content) in &updates.updated_files {
			crate::mdt_trace!("writing updated file path={}", path.display());
			write_file_atomically(path, content, pid)?;
		}
		return Ok(());
	}

	let mut by_dir: HashMap<&Path, Vec<(&Path, &str)>> = HashMap::new();
	for (path, content) in &updates.updated_files {
		let parent = path.parent().unwrap_or_else(|| Path::new(""));
		by_dir
			.entry(parent)
			.or_default()
			.push((path.as_path(), content.as_str()));
	}

	let workers = crate::project::cached_parallelism().min(by_dir.len());
	if workers <= 1 {
		for (path, content) in &updates.updated_files {
			crate::mdt_trace!("writing updated file path={}", path.display());
			write_file_atomically(path, content, pid)?;
		}
		return Ok(());
	}

	let mut groups: Vec<Vec<(&Path, &str)>> = by_dir.into_values().collect();
	groups.sort_unstable_by_key(|group| Reverse(group.len()));
	let next_group = std::sync::atomic::AtomicUsize::new(0);
	let aborted = std::sync::atomic::AtomicBool::new(false);

	let run_worker = || -> MdtResult<()> {
		loop {
			if aborted.load(std::sync::atomic::Ordering::Relaxed) {
				return Ok(());
			}
			let idx = next_group.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			let Some(group) = groups.get(idx) else {
				return Ok(());
			};
			for &(path, content) in group {
				crate::mdt_trace!("writing updated file path={}", path.display());
				if let Err(err) = write_file_atomically(path, content, pid) {
					aborted.store(true, std::sync::atomic::Ordering::Relaxed);
					return Err(err);
				}
			}
		}
	};

	let results: Vec<MdtResult<()>> = std::thread::scope(|scope| {
		let handles: Vec<_> = (1..workers).map(|_| scope.spawn(run_worker)).collect();
		let mut out = Vec::with_capacity(workers);
		out.push(run_worker());
		for handle in handles {
			out.push(
				handle
					.join()
					.unwrap_or_else(|payload| std::panic::resume_unwind(payload)),
			);
		}
		out
	});

	for result in results {
		result?;
	}

	Ok(())
}

/// Replace `path` with `content` without ever leaving a truncated file.
///
/// The content goes to a hidden sibling temporary file (named with the process
/// id so concurrent mdt runs cannot collide) which then atomically replaces
/// the original via rename. An interrupted update — a crash, a signal, a full
/// disk mid-write — leaves the original file untouched instead of a
/// half-written one; the rename itself is atomic on every supported platform.
/// A writer whose destination is a symlink writes through to the resolved
/// file, matching `fs::write` semantics.
fn write_file_atomically(path: &Path, content: &str, pid: u32) -> MdtResult<()> {
	write_file_atomically_known(path, content, pid, None, false)
}

/// Replace `path` with `content` atomically, skipping `symlink_metadata` when
/// the caller already knows `path` is not a symlink and provides its Unix mode.
fn write_file_atomically_known(
	path: &Path,
	content: &str,
	pid: u32,
	known_mode: Option<u32>,
	known_not_symlink: bool,
) -> MdtResult<()> {
	// One `lstat` decides the destination and preserves permissions: a
	// symlink writes through to the resolved file (matching `fs::write`), a
	// regular file reuses the same metadata for the permission carry-over,
	// and a missing path means a new file. When the caller already proved
	// `path` is not a symlink and supplied its permission mode from scanning,
	// skip the redundant `lstat` completely.
	#[cfg(unix)]
	let (destination, mode): (Cow<'_, Path>, Option<u32>) = if known_not_symlink
		&& known_mode.is_some()
	{
		(Cow::Borrowed(path), known_mode)
	} else {
		use std::os::unix::fs::PermissionsExt as _;

		match std::fs::symlink_metadata(path) {
			Ok(metadata) if metadata.file_type().is_symlink() => {
				let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
				let mode = std::fs::symlink_metadata(&resolved)
					.ok()
					.map(|m| m.permissions().mode());
				(Cow::Owned(resolved), mode)
			}
			Ok(metadata) => (Cow::Borrowed(path), Some(metadata.permissions().mode())),
			Err(_) => (Cow::Borrowed(path), None),
		}
	};

	#[cfg(not(unix))]
	let destination: Cow<'_, Path> = {
		let _ = known_mode;
		if known_not_symlink {
			Cow::Borrowed(path)
		} else {
			match std::fs::symlink_metadata(path) {
				Ok(metadata) if metadata.file_type().is_symlink() => {
					let resolved =
						std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
					Cow::Owned(resolved)
				}
				_ => Cow::Borrowed(path),
			}
		}
	};

	let file_name = destination
		.file_name()
		.unwrap_or_default()
		.to_string_lossy();
	let temporary = destination.with_file_name(format!(".{file_name}.{pid}.tmp"));

	// Created with the original's permission bits where the platform
	// supports it, so an executable or read-only file keeps its mode without
	// a second chmod round-trip.
	let write_result = (|| -> std::io::Result<()> {
		#[cfg(unix)]
		{
			use std::os::unix::fs::OpenOptionsExt as _;

			let mut options = std::fs::File::options();
			options.write(true).create(true).truncate(true);
			if let Some(mode) = mode {
				options.mode(mode & 0o7777);
			}
			let mut file = options.open(&temporary)?;
			file.write_all(content.as_bytes())
		}

		#[cfg(not(unix))]
		{
			std::fs::write(&temporary, content)
		}
	})();

	if let Err(error) = write_result {
		let _ = std::fs::remove_file(&temporary);
		return Err(error.into());
	}

	if let Err(error) = std::fs::rename(&temporary, &destination) {
		let _ = std::fs::remove_file(&temporary);
		return Err(error.into());
	}

	Ok(())
}

/// Apply a sequence of transformers to content.
pub fn apply_transformers(content: &str, transformers: &[Transformer]) -> String {
	apply_transformers_with_data(content, transformers, None)
}

/// Apply a sequence of transformers without cloning when the list is empty.
fn apply_transformers_cow<'a>(
	content: &'a str,
	transformers: &[Transformer],
	data: Option<&HashMap<String, serde_json::Value>>,
	overlay: Option<(&[String], &[String])>,
) -> Cow<'a, str> {
	if transformers.is_empty() {
		return Cow::Borrowed(content);
	}

	let mut current = Cow::Borrowed(content);

	for transformer in transformers {
		crate::mdt_trace!("applying transformer transformer={:?}", transformer.r#type);
		current = match current {
			Cow::Borrowed(s) => apply_transformer_cow(s, transformer, data, overlay),
			Cow::Owned(s) => {
				match apply_transformer_cow(&s, transformer, data, overlay) {
					Cow::Borrowed(sub) if sub.len() == s.len() => Cow::Owned(s),
					Cow::Borrowed(sub) => Cow::Owned(sub.to_string()),
					Cow::Owned(next) => Cow::Owned(next),
				}
			}
		};
	}

	current
}

/// Apply a sequence of transformers to content with an optional data context.
/// The data context is used by data-dependent transformers like `if`.
#[allow(clippy::implicit_hasher)]
pub fn apply_transformers_with_data(
	content: &str,
	transformers: &[Transformer],
	data: Option<&HashMap<String, serde_json::Value>>,
) -> String {
	crate::mdt_trace!("apply_transformers transformer_count={} has_data={}", transformers.len(), data.is_some());
	apply_transformers_cow(content, transformers, data, None).into_owned()
}

fn apply_transformer_cow<'a>(
	content: &'a str,
	transformer: &Transformer,
	data: Option<&HashMap<String, serde_json::Value>>,
	overlay: Option<(&[String], &[String])>,
) -> Cow<'a, str> {
	match transformer.r#type {
		TransformerType::Trim => Cow::Borrowed(content.trim()),
		TransformerType::TrimStart => Cow::Borrowed(content.trim_start()),
		TransformerType::TrimEnd => Cow::Borrowed(content.trim_end()),
		TransformerType::Indent => {
			let indent_str = get_string_arg(&transformer.args, 0).unwrap_or_default();
			let include_empty = get_bool_arg(&transformer.args, 1).unwrap_or(false);
			let line_est = memchr::memchr_iter(b'\n', content.as_bytes()).count() + 1;
			let mut out = String::with_capacity(content.len() + line_est * indent_str.len());
			for (i, line) in content.lines().enumerate() {
				if i > 0 {
					out.push('\n');
				}
				if !line.is_empty() || include_empty {
					out.push_str(&indent_str);
					out.push_str(line);
				}
			}
			Cow::Owned(out)
		}
		TransformerType::Prefix => {
			let prefix = get_string_arg(&transformer.args, 0).unwrap_or_default();
			if prefix.is_empty() {
				return Cow::Borrowed(content);
			}
			let mut out = String::with_capacity(prefix.len() + content.len());
			out.push_str(&prefix);
			out.push_str(content);
			Cow::Owned(out)
		}
		TransformerType::Wrap => {
			let wrapper = get_string_arg(&transformer.args, 0).unwrap_or_default();
			if wrapper.is_empty() {
				return Cow::Borrowed(content);
			}
			let mut out = String::with_capacity(wrapper.len() * 2 + content.len());
			out.push_str(&wrapper);
			out.push_str(content);
			out.push_str(&wrapper);
			Cow::Owned(out)
		}
		TransformerType::CodeBlock => {
			let lang = get_string_arg(&transformer.args, 0).unwrap_or_default();
			// A fence closes at the first backtick run at least as long as the
			// opener, so the fence must outrun any run inside the content.
			let fence_len = longest_backtick_run(content).max(2) + 1;
			let mut out = String::with_capacity(fence_len * 2 + lang.len() + content.len() + 2);
			for _ in 0..fence_len {
				out.push('`');
			}
			out.push_str(&lang);
			out.push('\n');
			out.push_str(content);
			out.push('\n');
			for _ in 0..fence_len {
				out.push('`');
			}
			Cow::Owned(out)
		}
		TransformerType::Code => {
			// CommonMark code spans close at the first backtick run of the same
			// length, and strip one space of padding when both ends have one.
			let delim_len = shortest_absent_backtick_run(content);
			let pad_space = content.starts_with('`') || content.ends_with('`');
			let mut out =
				String::with_capacity(delim_len * 2 + content.len() + usize::from(pad_space) * 2);
			for _ in 0..delim_len {
				out.push('`');
			}
			if pad_space {
				out.push(' ');
			}
			out.push_str(content);
			if pad_space {
				out.push(' ');
			}
			for _ in 0..delim_len {
				out.push('`');
			}
			Cow::Owned(out)
		}
		TransformerType::Replace => {
			let search = get_string_arg(&transformer.args, 0).unwrap_or_default();
			if search.is_empty() {
				// `str::replace` with an empty pattern inserts the replacement
				// between every character, which is never what a template means.
				return Cow::Borrowed(content);
			}

			let replacement = get_string_arg(&transformer.args, 1).unwrap_or_default();
			if !content.contains(search.as_ref()) {
				return Cow::Borrowed(content);
			}
			Cow::Owned(content.replace(search.as_ref(), replacement.as_ref()))
		}
		TransformerType::Suffix => {
			let suffix = get_string_arg(&transformer.args, 0).unwrap_or_default();
			if suffix.is_empty() {
				return Cow::Borrowed(content);
			}
			let mut out = String::with_capacity(content.len() + suffix.len());
			out.push_str(content);
			out.push_str(&suffix);
			Cow::Owned(out)
		}
		TransformerType::LinePrefix => {
			let prefix = get_string_arg(&transformer.args, 0).unwrap_or_default();
			let include_empty = get_bool_arg(&transformer.args, 1).unwrap_or(false);
			let trimmed_prefix = prefix.trim_end();
			let line_est = memchr::memchr_iter(b'\n', content.as_bytes()).count() + 1;
			let mut out = String::with_capacity(content.len() + line_est * prefix.len());
			for (i, line) in content.lines().enumerate() {
				if i > 0 {
					out.push('\n');
				}
				if line.is_empty() {
					if include_empty {
						out.push_str(trimmed_prefix);
					}
				} else {
					out.push_str(&prefix);
					out.push_str(line);
				}
			}
			Cow::Owned(out)
		}
		TransformerType::LineSuffix => {
			let suffix = get_string_arg(&transformer.args, 0).unwrap_or_default();
			let include_empty = get_bool_arg(&transformer.args, 1).unwrap_or(false);
			let trimmed_suffix = suffix.trim_start();
			let line_est = memchr::memchr_iter(b'\n', content.as_bytes()).count() + 1;
			let mut out = String::with_capacity(content.len() + line_est * suffix.len());
			for (i, line) in content.lines().enumerate() {
				if i > 0 {
					out.push('\n');
				}
				if line.is_empty() {
					if include_empty {
						out.push_str(trimmed_suffix);
					}
				} else {
					out.push_str(line);
					out.push_str(&suffix);
				}
			}
			Cow::Owned(out)
		}
		TransformerType::If => {
			let path = get_string_arg(&transformer.args, 0).unwrap_or_default();
			if is_data_path_truthy(data, overlay, &path) {
				Cow::Borrowed(content)
			} else {
				Cow::Borrowed("")
			}
		}
	}
}

/// Lengths of every run of consecutive backticks in `content`.
fn backtick_runs(content: &str) -> impl Iterator<Item = usize> + '_ {
	content
		.split(|character| character != '`')
		.map(str::len)
		.filter(|length| *length > 0)
}

fn longest_backtick_run(content: &str) -> usize {
	if memchr::memchr(b'`', content.as_bytes()).is_none() {
		return 0;
	}
	backtick_runs(content).max().unwrap_or(0)
}

/// The shortest backtick delimiter that does not appear as a run in
/// `content`, so a code span wrapping it cannot close early.
fn shortest_absent_backtick_run(content: &str) -> usize {
	if memchr::memchr(b'`', content.as_bytes()).is_none() {
		return 1;
	}

	let mut mask = 0u64;
	let mut overflow: Option<HashSet<usize>> = None;
	for len in backtick_runs(content) {
		if len <= 64 {
			mask |= 1u64 << (len - 1);
		} else {
			overflow.get_or_insert_with(HashSet::new).insert(len);
		}
	}
	if mask != u64::MAX {
		return (mask.trailing_ones() as usize) + 1;
	}
	let extra = overflow.unwrap_or_default();
	(65..=65 + extra.len())
		.find(|length| !extra.contains(length))
		.unwrap_or(65)
}

/// Look up a dot-separated path in the data context (plus optional parameter
/// overlay) and return whether the value is "truthy". A value is truthy if it
/// exists and is not `false`, `null`, `""`, or `0`.
fn is_data_path_truthy(
	data: Option<&HashMap<String, serde_json::Value>>,
	overlay: Option<(&[String], &[String])>,
	path: &str,
) -> bool {
	let mut parts = path.split('.');
	let Some(root) = parts.next() else {
		return false;
	};

	if let Some((params, args)) = overlay {
		if let Some((_, arg)) = params
			.iter()
			.zip(args.iter())
			.rfind(|(param, _)| param.as_str() == root)
		{
			return parts.next().is_none() && !arg.is_empty();
		}
	}

	let Some(data) = data else {
		return false;
	};

	let Some(mut current) = data.get(root) else {
		return false;
	};

	for part in parts {
		match current {
			serde_json::Value::Object(map) => {
				let Some(next) = map.get(part) else {
					return false;
				};
				current = next;
			}
			_ => return false,
		}
	}

	is_json_value_truthy(current)
}

/// Check whether a JSON value is truthy.
/// A value is falsy if it is `null`, `false`, `""`, `0`, or `0.0`.
/// Everything else (including non-empty arrays and objects) is truthy.
fn is_json_value_truthy(value: &serde_json::Value) -> bool {
	match value {
		serde_json::Value::Null => false,
		serde_json::Value::Bool(b) => *b,
		serde_json::Value::Number(n) => {
			// 0 and 0.0 are falsy
			if let Some(i) = n.as_i64() {
				i != 0
			} else if let Some(u) = n.as_u64() {
				u != 0
			} else if let Some(f) = n.as_f64() {
				f != 0.0
			} else {
				true
			}
		}
		serde_json::Value::String(s) => !s.is_empty(),
		serde_json::Value::Array(_) | serde_json::Value::Object(_) => true,
	}
}

/// Validate that all transformer arguments are well-formed. Returns an error
/// for the first invalid transformer found.
pub fn validate_transformers(transformers: &[Transformer]) -> MdtResult<()> {
	for t in transformers {
		let (min, max) = match t.r#type {
			TransformerType::Trim
			| TransformerType::TrimStart
			| TransformerType::TrimEnd
			| TransformerType::Code => (0, 0),
			TransformerType::Prefix
			| TransformerType::Suffix
			| TransformerType::Wrap
			| TransformerType::CodeBlock => (0, 1),
			TransformerType::Indent | TransformerType::LinePrefix | TransformerType::LineSuffix => {
				(0, 2)
			}
			TransformerType::Replace => (2, 2),
			TransformerType::If => (1, 1),
		};

		if t.args.len() < min || t.args.len() > max {
			let expected = if min == max {
				format!("{min}")
			} else {
				format!("{min}-{max}")
			};
			return Err(MdtError::InvalidTransformerArgs {
				name: t.r#type.to_string(),
				expected,
				got: t.args.len(),
			});
		}
	}

	Ok(())
}

/// Default padding applied when no `[padding]` section is configured.
///
/// Content starts on the line after the opening tag and the closing tag
/// starts on its own line. Keeping the closing tag off the last content line
/// matters: a trimmed `codeBlock` would otherwise glue the closing tag to its
/// closing fence, which then no longer closes the fence, and a source-file
/// closing tag would lose its comment prefix.
pub(crate) static DEFAULT_PADDING: PaddingConfig = PaddingConfig {
	before: crate::config::PaddingValue::Lines(0),
	after: crate::config::PaddingValue::Lines(0),
};

/// Return the effective padding configuration, defaulting to
/// [`DEFAULT_PADDING`] when no `[padding]` section is configured.
fn effective_padding(ctx: &ProjectContext) -> &PaddingConfig {
	ctx.padding.as_ref().unwrap_or(&DEFAULT_PADDING)
}

/// Pad content according to the padding configuration while preserving the
/// trailing line prefix from the original consumer content. When the closing
/// tag is preceded by a comment prefix (e.g., `//! ` or `/// `) that prefix
/// is part of the content range and must be preserved after replacement.
///
/// The `before` value controls blank lines between the opening tag and
/// content, and `after` controls blank lines between content and the closing
/// tag. Each value can be:
///
/// - `false` — No padding; content appears inline with the tag.
/// - `0` — Content on the very next line (one newline, no blank lines).
/// - `1` — One blank line between the tag and content.
/// - `2` — Two blank lines, and so on.
///
/// Padding adds to newlines the content already starts or ends with, so
/// untrimmed provider content keeps its own blank lines.
pub(crate) fn pad_content_with_config(
	new_content: &str,
	trailing_prefix: &str,
	padding: &PaddingConfig,
) -> String {
	// The trailing prefix is the comment prefix (e.g., `//! `) that precedes
	// the closing tag in the source file, extracted from the closing tag's
	// line. It is preserved after replacement so the closing tag stays inside
	// the comment. For markdown files it is at most indentation.
	// Trimmed prefix for blank padding lines — avoids trailing whitespace
	// on empty lines (e.g., "//! " becomes "//!").
	let blank_line_prefix = trailing_prefix.trim_end();

	let mut result = String::with_capacity(new_content.len() + trailing_prefix.len() * 4 + 8);

	// Before padding: lines between opening tag and content
	match padding.before.line_count() {
		None => {
			// false — content inline with opening tag
		}
		Some(0) => {
			// Content on the very next line
			if !new_content.starts_with('\n') {
				result.push('\n');
			}
		}
		Some(n) => {
			// N blank lines between opening tag and content. End the tag line
			// first — with the content's own leading newline when it has one —
			// so the first blank-line prefix never lands on the tag line.
			result.push('\n');
			for _ in 0..n {
				result.push_str(blank_line_prefix);
				result.push('\n');
			}
		}
	}

	let new_content = match padding.before.line_count() {
		Some(n) if n > 0 => new_content.strip_prefix('\n').unwrap_or(new_content),
		_ => new_content,
	};

	result.push_str(new_content);

	// After padding: lines between content and closing tag
	match padding.after.line_count() {
		None => {
			// false — closing tag inline with content
		}
		Some(0) => {
			// Closing tag on the very next line
			if !new_content.ends_with('\n') {
				result.push('\n');
			}

			result.push_str(trailing_prefix);
		}
		Some(n) => {
			if !new_content.ends_with('\n') {
				result.push('\n');
			}
			for _ in 0..n {
				result.push_str(blank_line_prefix);
				result.push('\n');
			}

			result.push_str(trailing_prefix);
		}
	}

	result
}

fn get_string_arg(args: &[Argument], index: usize) -> Option<Cow<'_, str>> {
	args.get(index).map(|arg| {
		match arg {
			Argument::String(s) => Cow::Borrowed(s.as_str()),
			Argument::Number(n) => Cow::Owned(n.to_string()),
			Argument::Boolean(b) => Cow::Borrowed(if *b { "true" } else { "false" }),
		}
	})
}

fn get_bool_arg(args: &[Argument], index: usize) -> Option<bool> {
	args.get(index).map(|arg| {
		match arg {
			Argument::Boolean(b) => *b,
			Argument::String(s) => s == "true",
			Argument::Number(n) => n.0 != 0.0,
		}
	})
}
