//! Project initialization shared by `mdt init` and the MCP `mdt_init` tool.
//!
//! [`init_project`] adds only what a project is missing: a sample provider,
//! an annotated `mdt.toml`, a synced sample consumer, and a `.gitignore`
//! entry for the local cache. It never overwrites existing files and always
//! leaves the project passing `mdt check`.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;

use crate::MdtConfig;
use crate::MdtResult;
use crate::UpdateScope;
use crate::compute_updates;
use crate::default_mdt_toml::DEFAULT_MDT_TOML;
use crate::engine::DEFAULT_PADDING;
use crate::engine::pad_content_with_config;
use crate::project::ProjectContext;
use crate::project::ScanOptions;
use crate::project::scan_project_with_options;
use crate::write_updates;

/// Name of the sample provider block written by [`init_project`].
pub const SAMPLE_BLOCK_NAME: &str = "greeting";

/// Where the sample provider is written, relative to the project root.
pub const SAMPLE_TEMPLATE_PATH: &str = ".templates/template.t.md";

const SAMPLE_PROVIDER_CONTENT: &str = "\n\nHello from mdt! This is a provider block.\n\n";
const CACHE_IGNORE_BLOCK: &str = "# mdt cache\n.mdt/\n";

/// Append an mdt tag for the sample block. Built at runtime so this source file
/// never contains a literal tag, which mdt would scan as a live block.
fn push_sample_tag(out: &mut String, sigil: char) {
	out.push_str("<!-- {");
	out.push(sigil);
	out.push_str(SAMPLE_BLOCK_NAME);
	out.push_str("} -->");
}

fn sample_provider() -> String {
	let mut out = String::with_capacity(96);
	push_sample_tag(&mut out, '@');
	out.push_str(SAMPLE_PROVIDER_CONTENT);
	push_sample_tag(&mut out, '/');
	out.push('\n');
	out
}

/// Build the initial `readme.md` with the sample consumer already padded using
/// `padding`, so initialization does not need a second full-project scan.
fn sample_readme(padding: &crate::config::PaddingConfig) -> String {
	let padded = pad_content_with_config(SAMPLE_PROVIDER_CONTENT, "", padding);
	let mut out = String::with_capacity(128 + padded.len());
	out.push_str("# My Project\n\nWelcome to my project.\n\n");
	push_sample_tag(&mut out, '=');
	out.push_str(&padded);
	push_sample_tag(&mut out, '/');
	out.push('\n');
	out
}

/// What [`init_project`] did about the sample provider.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SampleOutcome {
	/// Wrote the sample provider and a `readme.md` whose consumer is already
	/// in sync.
	CreatedWithReadme { template: PathBuf, readme: PathBuf },
	/// Wrote the sample provider. The project already has a README, which is
	/// left untouched, so the provider has no consumer yet.
	CreatedWithoutConsumer { template: PathBuf, readme: PathBuf },
	/// A sample template already exists; nothing was added.
	TemplateExists { template: PathBuf },
	/// The project already defines providers; adding a sample would only
	/// clutter it.
	ProvidersExist { count: usize },
}

/// What [`init_project`] did about the config file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigOutcome {
	/// Wrote the annotated starter `mdt.toml`.
	Created(PathBuf),
	/// A config file already exists (`mdt.toml`, `.mdt.toml`, or
	/// `.config/mdt.toml`) and was left untouched.
	Exists(PathBuf),
}

/// What [`init_project`] did about ignoring the `.mdt/` cache directory.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum GitignoreOutcome {
	/// Appended `.mdt/` to an existing `.gitignore`.
	Updated(PathBuf),
	/// Created `.gitignore` containing `.mdt/` in a git repository (or a
	/// directory inside one).
	Created(PathBuf),
	/// `.gitignore` already ignores `.mdt/`.
	AlreadyIgnored(PathBuf),
	/// Not a git repository and no `.gitignore` exists.
	NotApplicable,
}

/// Everything [`init_project`] did, for callers to report.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct InitReport {
	/// The project root, created when it did not exist.
	pub root: PathBuf,
	/// Whether the root directory itself was created.
	pub created_root: bool,
	pub sample: SampleOutcome,
	pub config: ConfigOutcome,
	pub gitignore: GitignoreOutcome,
	/// The root of an mdt project that encloses the new one, when this run
	/// created a config inside it. The enclosing project's scan now skips
	/// this directory, so its consumers need their own `mdt check`.
	pub enclosing_project: Option<PathBuf>,
}

impl InitReport {
	/// Every file this run created or modified, in the order they were
	/// written.
	pub fn written_files(&self) -> Vec<&Path> {
		let mut files: Vec<&Path> = Vec::new();

		if let ConfigOutcome::Created(config) = &self.config {
			files.push(config);
		}

		match &self.sample {
			SampleOutcome::CreatedWithReadme { template, readme } => {
				files.push(template);
				files.push(readme);
			}
			SampleOutcome::CreatedWithoutConsumer { template, .. } => files.push(template),
			SampleOutcome::TemplateExists { .. } | SampleOutcome::ProvidersExist { .. } => {}
		}

		if let GitignoreOutcome::Updated(path) | GitignoreOutcome::Created(path) = &self.gitignore {
			files.push(path);
		}

		files
	}
}

/// Initialize mdt in `root`, adding only what the project is missing.
///
/// - Creates `root` when it does not exist.
/// - Writes the annotated `mdt.toml` unless a config file already exists.
/// - Writes a sample `greeting` provider to [`SAMPLE_TEMPLATE_PATH`] unless
///   a sample template or any provider already exists. When the project has
///   no README, also writes `readme.md` with the sample consumer already
///   synced; an existing README is never modified.
/// - Adds `.mdt/` to `.gitignore` in git repositories so the local cache is
///   not committed.
///
/// # Errors
///
/// Returns an error when a file cannot be written or the existing project
/// cannot be scanned (for example, an invalid existing `mdt.toml`).
pub fn init_project(root: &Path) -> MdtResult<InitReport> {
	let created_root = !root.exists();
	std::fs::create_dir_all(root)?;
	let repository = find_ancestor(Some(root), None, |dir| dir.join(".git").exists());

	let (config, existing_config_path, enclosing_project) =
		if let Some(existing) = MdtConfig::resolve_path(root) {
			(
				ConfigOutcome::Exists(existing.clone()),
				Some(existing),
				None,
			)
		} else {
			let path = root.join("mdt.toml");
			std::fs::write(&path, DEFAULT_MDT_TOML)?;
			let enclosing = repository
				.and_then(|repo| {
					find_ancestor(root.parent(), Some(repo), |dir| {
						MdtConfig::resolve_path(dir).is_some()
					})
				})
				.map(Path::to_path_buf);
			(ConfigOutcome::Created(path), None, enclosing)
		};

	let sample = init_sample(root, existing_config_path.as_deref())?;
	let gitignore = ignore_cache_directory(root, repository.is_some())?;

	Ok(InitReport {
		root: root.to_path_buf(),
		created_root,
		sample,
		config,
		gitignore,
		enclosing_project,
	})
}

fn find_ancestor<'a>(
	mut current: Option<&'a Path>,
	stop_outside: Option<&Path>,
	predicate: fn(&Path) -> bool,
) -> Option<&'a Path> {
	while let Some(dir) = current {
		if let Some(boundary) = stop_outside {
			if !dir.starts_with(boundary) {
				break;
			}
		}
		if predicate(dir) {
			return Some(dir);
		}
		current = dir.parent();
	}
	None
}

fn init_sample(root: &Path, existing_config_path: Option<&Path>) -> MdtResult<SampleOutcome> {
	// Include legacy template locations from older mdt versions.
	for relative in [
		SAMPLE_TEMPLATE_PATH,
		"template.t.md",
		"templates/template.t.md",
	] {
		let template = root.join(relative);
		if template.exists() {
			return Ok(SampleOutcome::TemplateExists { template });
		}
	}

	// Only parse an existing config file; a freshly written `DEFAULT_MDT_TOML`
	// has every option commented out and uses default scan/padding settings.
	let loaded_config = match existing_config_path {
		Some(path) => Some(MdtConfig::load_from_file(root, path)?),
		None => None,
	};

	// Scan once without loading `[data]` files or running data scripts.
	let scan_options = ScanOptions::from_config(loaded_config.as_ref());
	let provider_count = scan_project_with_options(root, &scan_options)?
		.providers
		.len();

	if provider_count > 0 {
		return Ok(SampleOutcome::ProvidersExist {
			count: provider_count,
		});
	}

	let template = root.join(SAMPLE_TEMPLATE_PATH);
	if let Some(parent) = template.parent() {
		std::fs::create_dir_all(parent)?;
	}
	std::fs::write(&template, sample_provider())?;

	if let Some(readme) = find_readme(root)? {
		return Ok(SampleOutcome::CreatedWithoutConsumer { template, readme });
	}

	let padding = loaded_config
		.as_ref()
		.and_then(|cfg| cfg.padding.as_ref())
		.unwrap_or(&DEFAULT_PADDING);
	let readme = root.join("readme.md");
	std::fs::write(&readme, sample_readme(padding))?;

	// When an existing config defines `[[formatters]]`, run the formatter
	// pipeline on `readme.md` so `mdt check` passes out of the box.
	if loaded_config
		.as_ref()
		.is_some_and(|cfg| !cfg.formatters.is_empty())
	{
		sync_formatted_file(root, &readme, &scan_options, loaded_config)?;
	}

	Ok(SampleOutcome::CreatedWithReadme { template, readme })
}

/// Find an existing README of any case or extension (`README.md`,
/// `Readme.markdown`, `README.rst`, ...).
fn find_readme(root: &Path) -> MdtResult<Option<PathBuf>> {
	for entry in std::fs::read_dir(root)? {
		let entry = entry?;
		let is_readme = entry.file_name().to_str().is_some_and(|name| {
			name.as_bytes()
				.get(..6)
				.is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"readme"))
		});

		if is_readme && entry.file_type()?.is_file() {
			return Ok(Some(entry.path()));
		}
	}

	Ok(None)
}

/// Sync `file` through `[[formatters]]` without rewriting other files in an
/// existing project or loading `[data]`.
#[cold]
#[inline(never)]
fn sync_formatted_file(
	root: &Path,
	file: &Path,
	scan_options: &ScanOptions,
	config: Option<MdtConfig>,
) -> MdtResult<()> {
	let project = scan_project_with_options(root, scan_options)?;
	let ctx = ProjectContext::from_parts(root.to_path_buf(), project, HashMap::new(), config);
	let mut files = HashSet::with_capacity(1);
	files.insert(file.to_path_buf());
	let mut scope = UpdateScope::all();
	scope.files = Some(files);
	let updates = compute_updates(&ctx, &scope)?;
	write_updates(&updates)
}

fn ignore_cache_directory(root: &Path, in_repository: bool) -> MdtResult<GitignoreOutcome> {
	let path = root.join(".gitignore");

	match std::fs::read_to_string(&path) {
		Ok(mut content) => {
			let already_ignored = content
				.lines()
				.map(str::trim)
				.any(|line| matches!(line, ".mdt" | ".mdt/" | "/.mdt" | "/.mdt/"));

			if already_ignored {
				return Ok(GitignoreOutcome::AlreadyIgnored(path));
			}

			if !content.is_empty() && !content.ends_with('\n') {
				content.push('\n');
			}
			content.push('\n');
			content.push_str(CACHE_IGNORE_BLOCK);
			std::fs::write(&path, content)?;

			return Ok(GitignoreOutcome::Updated(path));
		}
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
		Err(error) => return Err(error.into()),
	}

	// Also in a subdirectory of a repository: git honours nested
	// `.gitignore` files.
	if in_repository {
		std::fs::write(&path, CACHE_IGNORE_BLOCK)?;

		return Ok(GitignoreOutcome::Created(path));
	}

	Ok(GitignoreOutcome::NotApplicable)
}
