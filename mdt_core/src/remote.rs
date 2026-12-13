//! Remote template namespace materialization (Git repositories and HTTP(S) URLs),
//! local cache management under `.mdt/cache/templates/`, optional `mdt.lock`
//! pinning, and pure-Rust SHA-256 verification.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::MdtConfig;
use crate::MdtError;
use crate::MdtResult;
use crate::config::GitTemplateSource;
use crate::config::TemplateNamespaceSource;
use crate::config::UrlTemplateSource;
use crate::config::map_into_vec;
use crate::project::is_template_file;
use crate::project::normalize_lexically;

const REMOTE_STATE_FILE_NAME: &str = "state-v1.cache";
const REMOTE_STATE_VERSION: u64 = 2;
const LOCKFILE_NAME: &str = "mdt.lock";
const LOCKFILE_VERSION: u32 = 1;

static ATOMIC_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options controlling how remote template namespaces are materialized.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RemoteFetchOptions {
	/// Never access the network; fail if a required remote template is not
	/// already present in `.mdt/cache/templates/`.
	pub offline: bool,
	/// Re-fetch remote sources even when a cached copy exists.
	pub refresh: bool,
	/// Require every remote namespace to match an existing `mdt.lock` entry
	/// (never update the lockfile or float to new upstream commits).
	pub frozen: bool,
}

/// A materialized remote namespace ready to be scanned by the project scanner.
#[derive(Debug, Clone)]
pub struct MaterializedRemote {
	/// Namespace key from `[templates.namespaces]`.
	pub namespace: String,
	/// Local cached directory or `*.t.md` file path to scan.
	pub scan_path: PathBuf,
	/// Resolved Git commit SHA (for Git sources).
	pub resolved_rev: Option<String>,
	/// Content SHA-256 hex digest (for URL sources).
	pub sha256: Option<String>,
	/// Whether this materialization reused the local cache without fetching.
	pub from_cache: bool,
}

/// Summary of one namespace fetched by [`fetch_remote_namespaces`].
#[derive(Debug, Clone)]
pub struct FetchedNamespaceReport {
	pub namespace: String,
	pub kind: String,
	pub source: String,
	pub resolved_rev: Option<String>,
	pub sha256: Option<String>,
	pub from_cache: bool,
	pub cache_path: String,
}

/// Result returned by [`fetch_remote_namespaces`].
#[derive(Debug, Clone)]
pub struct FetchReport {
	pub namespaces: Vec<FetchedNamespaceReport>,
	pub lockfile_updated: bool,
	pub lockfile_path: Option<String>,
}

fn push_opt_json_str(out: &mut String, val: Option<&str>) {
	match val {
		Some(s) => crate::doctor::push_json_str(out, s),
		None => out.push_str("null"),
	}
}

impl FetchReport {
	/// Render this report as pretty-printed JSON preserving declaration field order.
	pub fn to_json_pretty(&self) -> String {
		let mut out = String::with_capacity(128 + self.namespaces.len() * 192);
		out.push_str("{\n  \"namespaces\": [");
		if !self.namespaces.is_empty() {
			out.push('\n');
			for (idx, ns) in self.namespaces.iter().enumerate() {
				if idx > 0 {
					out.push_str(",\n");
				}
				out.push_str("    {\n      \"namespace\": ");
				crate::doctor::push_json_str(&mut out, &ns.namespace);
				out.push_str(",\n      \"kind\": ");
				crate::doctor::push_json_str(&mut out, &ns.kind);
				out.push_str(",\n      \"source\": ");
				crate::doctor::push_json_str(&mut out, &ns.source);
				out.push_str(",\n      \"resolved_rev\": ");
				push_opt_json_str(&mut out, ns.resolved_rev.as_deref());
				out.push_str(",\n      \"sha256\": ");
				push_opt_json_str(&mut out, ns.sha256.as_deref());
				let _ = write!(out, ",\n      \"from_cache\": {}", ns.from_cache);
				out.push_str(",\n      \"cache_path\": ");
				crate::doctor::push_json_str(&mut out, &ns.cache_path);
				out.push_str("\n    }");
			}
			out.push_str("\n  ");
		}
		let _ = write!(out, "],\n  \"lockfile_updated\": {}", self.lockfile_updated);
		out.push_str(",\n  \"lockfile_path\": ");
		push_opt_json_str(&mut out, self.lockfile_path.as_deref());
		out.push_str("\n}");
		out
	}
}

/// Read-only inspection of one cached remote namespace for `mdt info` / `mdt doctor`.
#[derive(Debug, Clone)]
pub struct RemoteCacheStatus {
	pub cached: bool,
	pub resolved_rev: Option<String>,
	pub sha256: Option<String>,
	pub locked_rev: Option<String>,
	pub locked_sha256: Option<String>,
}

/// Pinned remote template metadata persisted in `mdt.lock`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateLockfile {
	pub version: u32,
	pub namespaces: BTreeMap<String, LockedNamespace>,
}

/// One locked namespace entry in `mdt.lock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockedNamespace {
	pub kind: String,
	pub source: String,
	pub rev: Option<String>,
	pub sha256: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct RemoteStateCache {
	entries: Vec<(String, RemoteStateEntry)>,
}

impl RemoteStateCache {
	fn get(&self, key: &str) -> Option<&RemoteStateEntry> {
		self.entries
			.iter()
			.find(|entry| entry.0 == key)
			.map(|(_, v)| v)
	}

	fn insert(&mut self, key: String, entry: RemoteStateEntry) {
		if let Some(existing) = self.entries.iter_mut().find(|entry| entry.0 == key) {
			existing.1 = entry;
		} else {
			self.entries.push((key, entry));
			crate::sort::sort_slice_by(&mut self.entries, |a, b| a.0.cmp(&b.0));
		}
	}
}

#[derive(Debug, Clone)]
struct RemoteStateEntry {
	config_hash: String,
	local_path: PathBuf,
	resolved_rev: Option<String>,
	sha256: Option<String>,
}

/// Loaded snapshot of `.mdt/cache/templates/state-v1.cache` and `mdt.lock`
/// for inspecting multiple remote namespaces without repeating disk I/O.
#[derive(Debug, Clone, Default)]
pub(crate) struct RemoteCacheSnapshot {
	state: RemoteStateCache,
	lock: Option<TemplateLockfile>,
}

#[cold]
#[inline(never)]
fn remote_err(namespace: &str, location: &str, reason: &str) -> MdtError {
	MdtError::RemoteTemplate {
		namespace: namespace.to_string(),
		location: location.to_string(),
		reason: reason.to_string(),
	}
}

fn templates_cache_dir(root: &Path) -> PathBuf {
	root.join(".mdt").join("cache").join("templates")
}

fn state_cache_path(root: &Path) -> PathBuf {
	templates_cache_dir(root).join(REMOTE_STATE_FILE_NAME)
}

/// Path to `mdt.lock` at `root`.
#[must_use]
pub fn lockfile_path(root: &Path) -> PathBuf {
	root.join(LOCKFILE_NAME)
}

/// Load `mdt.lock` from `root`, returning `Ok(None)` when no lockfile exists.
#[cold]
#[inline(never)]
pub fn load_lockfile(root: &Path) -> MdtResult<Option<TemplateLockfile>> {
	let path = lockfile_path(root);
	if !path.is_file() {
		return Ok(None);
	}
	let raw = std::fs::read_to_string(&path)?;
	let lock = parse_lockfile(&raw).map_err(|reason| {
		MdtError::ConfigParse(format!("{}: invalid lockfile: {reason}", path.display()))
	})?;
	if lock.version != LOCKFILE_VERSION {
		return Err(MdtError::ConfigParse(format!(
			"{}: unsupported lockfile version {} (expected {LOCKFILE_VERSION})",
			path.display(),
			lock.version
		)));
	}
	Ok(Some(lock))
}

#[cold]
#[inline(never)]
fn parse_lockfile(raw: &str) -> Result<TemplateLockfile, String> {
	const NS_FIELDS: [&str; 4] = ["kind", "source", "rev", "sha256"];

	let Value::Object(root) = crate::data_parsers::parse_toml_str(raw)? else {
		return Err("expected top-level table".to_string());
	};

	let mut version: Option<u32> = None;
	let mut namespaces = BTreeMap::new();

	for (key, value) in map_into_vec(root) {
		match key.as_str() {
			"version" => {
				version = Some(
					value
						.as_u64()
						.and_then(|n| u32::try_from(n).ok())
						.ok_or_else(|| "invalid `version` field".to_string())?,
				);
			}
			"namespaces" => {
				let Value::Object(ns_table) = value else {
					return Err("expected table for `namespaces`".to_string());
				};
				for (ns, entry_val) in map_into_vec(ns_table) {
					let Value::Object(entry_map) = entry_val else {
						return Err(format!("expected table for namespace `{ns}`"));
					};
					let mut vals: [Option<String>; 4] = [None, None, None, None];
					for (field, field_val) in map_into_vec(entry_map) {
						let Value::String(s) = field_val else {
							return Err(format!(
								"expected string for `{field}` in namespace `{ns}`"
							));
						};
						let Some(idx) = NS_FIELDS.iter().position(|&name| name == field.as_str())
						else {
							return Err(format!("unknown field `{field}` in namespace `{ns}`"));
						};
						vals[idx] = Some(s);
					}
					let [kind, source, rev, sha256] = vals;
					let kind = kind.ok_or_else(|| format!("namespace `{ns}` missing `kind`"))?;
					let source =
						source.ok_or_else(|| format!("namespace `{ns}` missing `source`"))?;
					namespaces.insert(
						ns,
						LockedNamespace {
							kind,
							source,
							rev,
							sha256,
						},
					);
				}
			}
			other => return Err(format!("unknown top-level key `{other}`")),
		}
	}

	Ok(TemplateLockfile {
		version: version.ok_or_else(|| "missing `version` field".to_string())?,
		namespaces,
	})
}

/// Write `mdt.lock` deterministically and atomically.
#[cold]
#[inline(never)]
pub fn write_lockfile(root: &Path, lock: &TemplateLockfile) -> MdtResult<()> {
	let path = lockfile_path(root);
	let mut out = String::from(
		"# Generated by `mdt fetch`. Commit this file for reproducible remote templates.\nversion \
		 = 1\n",
	);

	for (namespace, entry) in &lock.namespaces {
		out.push('\n');
		if namespace.contains('.') {
			out.push_str("[namespaces.\"");
			push_escaped(&mut out, namespace);
			out.push_str("\"]\n");
		} else {
			out.push_str("[namespaces.");
			out.push_str(namespace);
			out.push_str("]\n");
		}
		push_toml_kv(&mut out, "kind", &entry.kind);
		push_toml_kv(&mut out, "source", &entry.source);
		if let Some(rev) = &entry.rev {
			push_toml_kv(&mut out, "rev", rev);
		}
		if let Some(sha) = &entry.sha256 {
			push_toml_kv(&mut out, "sha256", sha);
		}
	}

	write_file_atomic(&path, out.as_bytes())?;
	Ok(())
}

fn push_toml_kv(out: &mut String, key: &str, value: &str) {
	out.push_str(key);
	out.push_str(" = \"");
	push_escaped(out, value);
	out.push_str("\"\n");
}

fn push_escaped(out: &mut String, value: &str) {
	for ch in value.chars() {
		match ch {
			'\\' => out.push_str("\\\\"),
			'"' => out.push_str("\\\""),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			other => out.push(other),
		}
	}
}

fn json_opt_str(val: Value) -> Result<Option<String>, ()> {
	match val {
		Value::String(s) => Ok(Some(s)),
		Value::Null => Ok(None),
		_ => Err(()),
	}
}

fn parse_state_entry(val: Value) -> Option<RemoteStateEntry> {
	let Value::Array(fields) = val else {
		return None;
	};
	let mut iter = fields.into_iter();
	let Value::String(config_hash) = iter.next()? else {
		return None;
	};
	let Value::String(local_path) = iter.next()? else {
		return None;
	};
	let resolved_rev = json_opt_str(iter.next()?).ok()?;
	let sha256 = json_opt_str(iter.next()?).ok()?;
	if iter.next().is_some() {
		return None;
	}
	Some(RemoteStateEntry {
		config_hash,
		local_path: PathBuf::from(local_path),
		resolved_rev,
		sha256,
	})
}

#[cold]
#[inline(never)]
fn load_state_cache(root: &Path) -> RemoteStateCache {
	let Ok(text) = std::fs::read_to_string(state_cache_path(root)) else {
		return RemoteStateCache::default();
	};
	let Ok(Value::Object(root_obj)) = serde_json::from_str::<Value>(&text) else {
		return RemoteStateCache::default();
	};
	let mut version_ok = false;
	let mut raw_entries = None;
	for (k, v) in map_into_vec(root_obj) {
		match k.as_str() {
			"v" => version_ok = v.as_u64() == Some(REMOTE_STATE_VERSION),
			"entries" => raw_entries = Some(v),
			_ => {}
		}
	}
	if !version_ok {
		return RemoteStateCache::default();
	}
	let Some(Value::Object(entries_map)) = raw_entries else {
		return RemoteStateCache::default();
	};

	let mut entries = Vec::new();
	for (ns, val) in map_into_vec(entries_map) {
		if let Some(entry) = parse_state_entry(val) {
			entries.push((ns, entry));
		}
	}
	RemoteStateCache { entries }
}

#[cold]
#[inline(never)]
fn save_state_cache(root: &Path, cache: &RemoteStateCache) {
	let mut out = String::with_capacity(64 + cache.entries.len() * 128);
	let _ = write!(out, "{{\"v\":{REMOTE_STATE_VERSION},\"entries\":{{");
	for (i, (ns, entry)) in cache.entries.iter().enumerate() {
		if i > 0 {
			out.push(',');
		}
		crate::doctor::push_json_str(&mut out, ns);
		out.push_str(":[");
		crate::doctor::push_json_str(&mut out, &entry.config_hash);
		out.push(',');
		crate::doctor::push_json_str(&mut out, &entry.local_path.to_string_lossy());
		out.push(',');
		push_opt_json_str(&mut out, entry.resolved_rev.as_deref());
		out.push(',');
		push_opt_json_str(&mut out, entry.sha256.as_deref());
		out.push(']');
	}
	out.push_str("}}");
	let _ = write_file_atomic(&state_cache_path(root), out.as_bytes());
}

#[cold]
#[inline(never)]
pub(crate) fn write_file_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
	if let Some(parent) = path.parent() {
		if !parent.as_os_str().is_empty() {
			std::fs::create_dir_all(parent)?;
		}
	}
	let temp = path.with_extension(format!(
		"tmp-{}-{}-{}",
		std::process::id(),
		now_unix_nanos(),
		ATOMIC_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed),
	));
	std::fs::write(&temp, bytes)?;
	if let Err(err) = std::fs::rename(&temp, path) {
		let _ = std::fs::remove_file(&temp);
		return Err(err);
	}
	Ok(())
}

fn now_unix_nanos() -> u128 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |d| d.as_nanos())
}

/// Load the local remote-template cache state and `mdt.lock` once for batch
/// inspection via [`inspect_remote_namespace_with_snapshot`].
#[must_use]
#[cold]
#[inline(never)]
pub(crate) fn load_remote_cache_snapshot(root: &Path) -> RemoteCacheSnapshot {
	RemoteCacheSnapshot {
		state: load_state_cache(root),
		lock: load_lockfile(root).ok().flatten(),
	}
}

/// Inspect cached + locked status of one remote namespace against a preloaded
/// [`RemoteCacheSnapshot`].
#[must_use]
pub(crate) fn inspect_remote_namespace_with_snapshot(
	snapshot: &RemoteCacheSnapshot,
	namespace: &str,
	source: &TemplateNamespaceSource,
) -> RemoteCacheStatus {
	let locked = snapshot
		.lock
		.as_ref()
		.and_then(|l| l.namespaces.get(namespace))
		.filter(|entry| lock_matches_source(entry, source));

	let expected_hash = remote_config_hash(namespace, source);
	let cached_entry = snapshot
		.state
		.get(namespace)
		.filter(|entry| cache_entry_matches(entry, &expected_hash, locked));

	RemoteCacheStatus {
		cached: cached_entry.is_some(),
		resolved_rev: cached_entry.and_then(|e| e.resolved_rev.clone()),
		sha256: cached_entry.and_then(|e| e.sha256.clone()),
		locked_rev: locked.and_then(|l| l.rev.clone()),
		locked_sha256: locked.and_then(|l| l.sha256.clone()),
	}
}

/// Inspect cached + locked status of a single remote namespace without
/// performing any network operations.
#[must_use]
pub fn inspect_remote_namespace(
	root: &Path,
	namespace: &str,
	source: &TemplateNamespaceSource,
) -> RemoteCacheStatus {
	let snapshot = load_remote_cache_snapshot(root);
	inspect_remote_namespace_with_snapshot(&snapshot, namespace, source)
}

fn cache_entry_matches(
	entry: &RemoteStateEntry,
	config_hash: &str,
	locked: Option<&LockedNamespace>,
) -> bool {
	if entry.config_hash != config_hash || !entry.local_path.exists() {
		return false;
	}
	if let Some(lock) = locked {
		if let Some(rev) = lock.rev.as_deref() {
			if entry.resolved_rev.as_deref() != Some(rev) {
				return false;
			}
		}
		if let Some(sha) = lock.sha256.as_deref() {
			if !entry
				.sha256
				.as_deref()
				.is_some_and(|cached| cached.eq_ignore_ascii_case(sha))
			{
				return false;
			}
		}
	}
	true
}

/// Materialize all remote (`git` and `url`) entries in `namespaces` into
/// `.mdt/cache/templates/`. Returns an empty map immediately with zero disk
/// I/O when `namespaces` contains no remote sources.
#[cold]
#[inline(never)]
pub(crate) fn materialize_remote_namespaces(
	root: &Path,
	namespaces: &BTreeMap<String, TemplateNamespaceSource>,
	options: RemoteFetchOptions,
) -> MdtResult<BTreeMap<String, MaterializedRemote>> {
	if !namespaces.values().any(TemplateNamespaceSource::is_remote) {
		return Ok(BTreeMap::new());
	}

	let mut lock = load_lockfile(root)?;
	materialize_remote_namespaces_inner(root, namespaces, options, &mut lock, true)
}

#[cold]
#[inline(never)]
fn materialize_remote_namespaces_inner(
	root: &Path,
	namespaces: &BTreeMap<String, TemplateNamespaceSource>,
	options: RemoteFetchOptions,
	lock: &mut Option<TemplateLockfile>,
	write_lock_updates: bool,
) -> MdtResult<BTreeMap<String, MaterializedRemote>> {
	let mut lock_dirty = false;
	let mut state = load_state_cache(root);
	let mut state_dirty = false;
	let mut results = BTreeMap::new();

	for (namespace, source) in namespaces {
		if !source.is_remote() {
			continue;
		}

		let locked = lock
			.as_ref()
			.and_then(|l| l.namespaces.get(namespace))
			.filter(|entry| lock_matches_source(entry, source))
			.cloned();

		if options.frozen && locked.is_none() {
			return Err(remote_err(
				namespace,
				&source.display_location(),
				"missing or outdated entry in `mdt.lock` while `--frozen` is set; run `mdt fetch` \
				 to update `mdt.lock`",
			));
		}

		let effective_lock = if options.refresh && !options.frozen {
			None
		} else {
			locked.as_ref()
		};
		let config_hash = remote_config_hash(namespace, source);

		// Fast path: reuse cache when not refreshing (or when immutably pinned).
		let is_immutably_pinned = match source {
			TemplateNamespaceSource::Git(git) => git.rev.is_some() || effective_lock.is_some(),
			TemplateNamespaceSource::Url(url) => url.sha256.is_some() || effective_lock.is_some(),
			TemplateNamespaceSource::Path(_) | TemplateNamespaceSource::Local(_) => true,
		};
		if !options.refresh || is_immutably_pinned {
			if let Some(entry) = state
				.get(namespace)
				.filter(|e| cache_entry_matches(e, &config_hash, effective_lock))
			{
				// For URLs with a checksum, verify cached bytes still match on refresh.
				let checksum_ok = !options.refresh
					|| entry.sha256.as_deref().is_none_or(|expected| {
						std::fs::read(&entry.local_path)
							.is_ok_and(|bytes| sha256_hex(&bytes).eq_ignore_ascii_case(expected))
					});

				if checksum_ok {
					crate::mdt_debug!(
						"reusing cached remote template namespace namespace={namespace}"
					);
					results.insert(
						namespace.clone(),
						MaterializedRemote {
							namespace: namespace.clone(),
							scan_path: entry.local_path.clone(),
							resolved_rev: entry.resolved_rev.clone(),
							sha256: entry.sha256.clone(),
							from_cache: true,
						},
					);
					continue;
				}
			}
		}

		if options.offline {
			return Err(remote_err(
				namespace,
				&source.display_location(),
				"remote template is not cached and `--offline` was specified; run `mdt fetch` \
				 while online first",
			));
		}

		let materialized = match source {
			TemplateNamespaceSource::Git(git) => {
				fetch_git_namespace(root, namespace, git, effective_lock, &config_hash)?
			}
			TemplateNamespaceSource::Url(url) => {
				fetch_url_namespace(root, namespace, url, effective_lock, &config_hash)?
			}
			TemplateNamespaceSource::Path(_) | TemplateNamespaceSource::Local(_) => continue,
		};

		state.insert(
			namespace.clone(),
			RemoteStateEntry {
				config_hash,
				local_path: materialized.scan_path.clone(),
				resolved_rev: materialized.resolved_rev.clone(),
				sha256: materialized.sha256.clone(),
			},
		);
		state_dirty = true;

		// Keep an existing `mdt.lock` consistent when `--refresh` resolves a new revision.
		if write_lock_updates && options.refresh && !options.frozen {
			if let Some(existing_lock) = lock.as_mut() {
				existing_lock.namespaces.insert(
					namespace.clone(),
					LockedNamespace {
						kind: source.kind_label().to_string(),
						source: remote_source_id(source),
						rev: materialized.resolved_rev.clone(),
						sha256: materialized.sha256.clone(),
					},
				);
				lock_dirty = true;
			}
		}

		results.insert(namespace.clone(), materialized);
	}

	if state_dirty {
		save_state_cache(root, &state);
	}
	if lock_dirty {
		if let Some(updated_lock) = lock.as_ref() {
			write_lockfile(root, updated_lock)?;
		}
	}

	Ok(results)
}

/// Explicitly fetch / refresh all configured remote template namespaces and
/// (unless `options.frozen` is set) write/update `mdt.lock`.
#[cold]
#[inline(never)]
pub fn fetch_remote_namespaces(root: &Path, options: RemoteFetchOptions) -> MdtResult<FetchReport> {
	let Some(config) = MdtConfig::load(root)?.filter(|c| {
		c.templates
			.namespaces
			.values()
			.any(TemplateNamespaceSource::is_remote)
	}) else {
		return Ok(FetchReport {
			namespaces: Vec::new(),
			lockfile_updated: false,
			lockfile_path: None,
		});
	};

	let mut existing_lock = load_lockfile(root)?;
	let materialized = materialize_remote_namespaces_inner(
		root,
		&config.templates.namespaces,
		options,
		&mut existing_lock,
		false,
	)?;

	let mut next_lock = TemplateLockfile {
		version: LOCKFILE_VERSION,
		namespaces: BTreeMap::new(),
	};
	let mut reports = Vec::with_capacity(materialized.len());

	for (namespace, mat) in materialized {
		let source = &config.templates.namespaces[&namespace];
		let source_id = remote_source_id(source);

		next_lock.namespaces.insert(
			namespace.clone(),
			LockedNamespace {
				kind: source.kind_label().to_string(),
				source: source_id.clone(),
				rev: mat.resolved_rev.clone(),
				sha256: mat.sha256.clone(),
			},
		);

		reports.push(FetchedNamespaceReport {
			namespace,
			kind: source.kind_label().to_string(),
			source: source_id,
			resolved_rev: mat.resolved_rev,
			sha256: mat.sha256,
			from_cache: mat.from_cache,
			cache_path: crate::project::relative_display_path(&mat.scan_path, root),
		});
	}

	let lockfile_updated = if options.frozen || existing_lock.as_ref() == Some(&next_lock) {
		false
	} else {
		write_lockfile(root, &next_lock)?;
		true
	};

	Ok(FetchReport {
		namespaces: reports,
		lockfile_updated,
		lockfile_path: Some(LOCKFILE_NAME.to_string()),
	})
}

fn remote_source_id(source: &TemplateNamespaceSource) -> String {
	match source {
		TemplateNamespaceSource::Git(git) => git.git.clone(),
		TemplateNamespaceSource::Url(url) => url.url.clone(),
		TemplateNamespaceSource::Path(path) => path.display().to_string(),
		TemplateNamespaceSource::Local(local) => local.path.display().to_string(),
	}
}

fn lock_matches_source(entry: &LockedNamespace, source: &TemplateNamespaceSource) -> bool {
	match source {
		TemplateNamespaceSource::Git(git) => {
			entry.kind == "git"
				&& entry.source == git.git
				&& entry.rev.is_some()
				&& git
					.rev
					.as_deref()
					.is_none_or(|explicit| entry.rev.as_deref() == Some(explicit))
		}
		TemplateNamespaceSource::Url(url) => {
			entry.kind == "url"
				&& entry.source == url.url
				&& entry.sha256.is_some()
				&& url.sha256.as_deref().is_none_or(|explicit| {
					entry
						.sha256
						.as_deref()
						.is_some_and(|locked| locked.eq_ignore_ascii_case(explicit))
				})
		}
		TemplateNamespaceSource::Path(_) | TemplateNamespaceSource::Local(_) => false,
	}
}

fn remote_config_hash(namespace: &str, source: &TemplateNamespaceSource) -> String {
	let key = format!("{namespace}|{}", source.cache_key_fragment());
	sha256_hex(key.as_bytes())
}

fn resolve_git_repo_spec(root: &Path, raw: &str) -> String {
	// URLs (`https://`, `ssh://`, `file://`, `git://`) and SCP-style SSH
	// (`git@host:org/repo.git`) are passed verbatim to `git`. Relative local
	// paths (useful for tests and local mirrors) resolve against `root`.
	let is_url = raw.contains("://");
	let is_scp = !is_url
		&& raw.contains(':')
		&& !Path::new(raw).is_absolute()
		&& raw
			.split_once(':')
			.is_some_and(|(host, _)| !host.contains('/') && !host.contains('\\') && host.len() > 1);
	if is_url || is_scp || Path::new(raw).is_absolute() {
		raw.to_string()
	} else {
		normalize_lexically(&root.join(raw)).display().to_string()
	}
}

#[cold]
#[inline(never)]
fn run_remote_cmd(
	program: &str,
	dir: Option<&str>,
	args: &[&str],
	namespace: &str,
	location: &str,
) -> MdtResult<Vec<u8>> {
	let mut cmd = Command::new(program);
	if program == "git" {
		cmd.env("GIT_TERMINAL_PROMPT", "0");
	}
	if let Some(dir) = dir {
		cmd.args(["-C", dir]);
	}
	cmd.args(args);
	let output = cmd.output().map_err(|err| {
		remote_err(
			namespace,
			location,
			&format!("failed to execute `{program}`: {err}"),
		)
	})?;

	if !output.status.success() {
		let stderr = String::from_utf8_lossy(&output.stderr);
		let trimmed = stderr.trim();
		if trimmed.is_empty() {
			let reason = if program == "git" {
				format!("`git {}` exited with {}", args.join(" "), output.status)
			} else {
				format!("HTTP fetch failed with {}", output.status)
			};
			return Err(remote_err(namespace, location, &reason));
		}
		return Err(remote_err(namespace, location, trimmed));
	}

	Ok(output.stdout)
}

#[cold]
#[inline(never)]
fn run_git(
	dir: Option<&str>,
	args: &[&str],
	namespace: &str,
	source_display: &str,
) -> MdtResult<String> {
	let stdout = run_remote_cmd("git", dir, args, namespace, source_display)?;
	Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

#[cold]
#[inline(never)]
fn validate_git_subpath(
	tmp_dir: &Path,
	subpath: &Path,
	namespace: &str,
	source_display: &str,
) -> MdtResult<()> {
	let candidate = tmp_dir.join(subpath);
	let Ok(meta) = std::fs::metadata(&candidate) else {
		return Err(remote_err(
			namespace,
			source_display,
			&format!(
				"subpath `{}` does not exist in repository",
				subpath.display()
			),
		));
	};
	if !(meta.is_dir() || (meta.is_file() && is_template_file(&candidate))) {
		return Err(remote_err(
			namespace,
			source_display,
			&format!(
				"subpath `{}` must be a directory or `*.t.md` file",
				subpath.display()
			),
		));
	}
	if let (Ok(canon_root), Ok(canon_sub)) = (tmp_dir.canonicalize(), candidate.canonicalize()) {
		if !canon_sub.starts_with(&canon_root) {
			return Err(remote_err(
				namespace,
				source_display,
				&format!(
					"subpath `{}` escapes the repository root",
					subpath.display()
				),
			));
		}
	}
	Ok(())
}

#[cold]
#[inline(never)]
fn checkout_git_tmp(
	tmp_dir: &Path,
	dest_dir: &Path,
	repo_spec: &str,
	namespace: &str,
	git: &GitTemplateSource,
	locked: Option<&LockedNamespace>,
) -> MdtResult<String> {
	let tmp_str = tmp_dir.to_string_lossy().into_owned();
	let source_display = git.git.as_str();
	let target_rev = git
		.rev
		.as_deref()
		.or_else(|| locked.and_then(|l| l.rev.as_deref()));

	if let Some(rev) = target_rev {
		std::fs::create_dir_all(tmp_dir)?;
		run_git(
			None,
			&["init", "--quiet", &tmp_str],
			namespace,
			source_display,
		)?;
		run_git(
			Some(&tmp_str),
			&["remote", "add", "origin", "--", repo_spec],
			namespace,
			source_display,
		)?;
		// Try shallow direct-SHA fetch first; fall back to full fetch when
		// servers disallow unadvertised SHA depth-1 fetches.
		let checkout_target = if run_git(
			Some(&tmp_str),
			&["fetch", "--depth", "1", "--quiet", "origin", rev],
			namespace,
			source_display,
		)
		.is_ok()
		{
			"FETCH_HEAD"
		} else {
			run_git(
				Some(&tmp_str),
				&["fetch", "--quiet", "origin"],
				namespace,
				source_display,
			)?;
			rev
		};
		run_git(
			Some(&tmp_str),
			&["checkout", "--quiet", "--detach", checkout_target],
			namespace,
			source_display,
		)?;
	} else {
		let mut args = vec!["clone", "--depth", "1"];
		if let Some(ref_name) = git.tag.as_deref().or(git.branch.as_deref()) {
			args.extend(["--branch", ref_name, "--single-branch"]);
		}
		args.extend(["--quiet", "--", repo_spec, &tmp_str]);
		run_git(None, &args, namespace, source_display)?;
	}

	let resolved_rev = run_git(
		Some(&tmp_str),
		&["rev-parse", "HEAD"],
		namespace,
		source_display,
	)?;

	// Validate optional subpath inside the checkout and guard against symlink escape.
	if let Some(subpath) = &git.path {
		validate_git_subpath(tmp_dir, subpath, namespace, source_display)?;
	}

	// Drop `.git/` metadata to keep `.mdt/cache/templates/` compact.
	let git_dir = tmp_dir.join(".git");
	if git_dir.exists() {
		remove_dir_all_force(&git_dir);
	}

	if dest_dir.exists() {
		remove_dir_all_force(dest_dir);
	}
	std::fs::rename(tmp_dir, dest_dir)?;

	Ok(resolved_rev)
}

#[cold]
#[inline(never)]
fn fetch_git_namespace(
	root: &Path,
	namespace: &str,
	git: &GitTemplateSource,
	locked: Option<&LockedNamespace>,
	config_hash: &str,
) -> MdtResult<MaterializedRemote> {
	let cache_root = templates_cache_dir(root);
	std::fs::create_dir_all(&cache_root)?;

	let short_hash = &config_hash[..16];
	let dest_dir = cache_root.join(format!("git-{short_hash}"));
	let tmp_dir = cache_root.join(format!(
		".tmp-git-{short_hash}-{}-{}",
		std::process::id(),
		now_unix_nanos()
	));
	let repo_spec = resolve_git_repo_spec(root, git.git.trim());

	match checkout_git_tmp(&tmp_dir, &dest_dir, &repo_spec, namespace, git, locked) {
		Ok(resolved_rev) => {
			let scan_path = match &git.path {
				Some(subpath) => dest_dir.join(subpath),
				None => dest_dir,
			};
			Ok(MaterializedRemote {
				namespace: namespace.to_string(),
				scan_path,
				resolved_rev: Some(resolved_rev),
				sha256: None,
				from_cache: false,
			})
		}
		Err(err) => {
			remove_dir_all_force(&tmp_dir);
			Err(err)
		}
	}
}

/// Remove a directory tree, clearing read-only file attributes first if needed
/// (Git marks `.git/objects/` files read-only on Windows).
#[cold]
#[inline(never)]
fn remove_dir_all_force(path: &Path) {
	if std::fs::remove_dir_all(path).is_ok() {
		return;
	}
	clear_readonly_recursive(path);
	let _ = std::fs::remove_dir_all(path);
}

#[cold]
#[inline(never)]
fn clear_readonly_recursive(path: &Path) {
	if let Ok(meta) = std::fs::symlink_metadata(path) {
		let mut perms = meta.permissions();
		if perms.readonly() {
			#[allow(clippy::permissions_set_readonly_false)]
			perms.set_readonly(false);
			let _ = std::fs::set_permissions(path, perms);
		}
		if meta.is_dir() {
			if let Ok(entries) = std::fs::read_dir(path) {
				for entry in entries.flatten() {
					clear_readonly_recursive(&entry.path());
				}
			}
		}
	}
}

fn url_template_filename(url: &str) -> String {
	let without_query = url.split(['?', '#']).next().unwrap_or(url);
	let segment = without_query.rsplit('/').next().unwrap_or("template");
	let stem = segment
		.strip_suffix(".t.md")
		.or_else(|| segment.strip_suffix(".md"))
		.unwrap_or(segment);
	let clean: String = stem
		.chars()
		.filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
		.take(48)
		.collect();
	if clean.is_empty() {
		"template.t.md".to_string()
	} else {
		format!("{clean}.t.md")
	}
}

#[cold]
#[inline(never)]
fn fetch_url_namespace(
	root: &Path,
	namespace: &str,
	url_source: &UrlTemplateSource,
	locked: Option<&LockedNamespace>,
	config_hash: &str,
) -> MdtResult<MaterializedRemote> {
	let url = url_source.url.trim();
	let bytes = run_remote_cmd(
		"curl",
		None,
		&["-fsSL", "--max-time", "30", "--", url],
		namespace,
		url,
	)?;

	if std::str::from_utf8(&bytes).is_err() {
		return Err(remote_err(
			namespace,
			url,
			"downloaded template is not valid UTF-8 text",
		));
	}

	let actual_sha = sha256_hex(&bytes);
	let expected_sha = url_source
		.sha256
		.as_deref()
		.or_else(|| locked.and_then(|l| l.sha256.as_deref()));

	if let Some(expected) = expected_sha {
		if !actual_sha.eq_ignore_ascii_case(expected) {
			return Err(remote_err(
				namespace,
				url,
				&format!("SHA-256 mismatch: expected `{expected}`, got `{actual_sha}`"),
			));
		}
	}

	let short_hash = &config_hash[..16];
	let dir = templates_cache_dir(root).join(format!("url-{short_hash}"));
	let file_path = dir.join(url_template_filename(url));
	write_file_atomic(&file_path, &bytes)?;

	Ok(MaterializedRemote {
		namespace: namespace.to_string(),
		scan_path: file_path,
		resolved_rev: None,
		sha256: Some(actual_sha),
		from_cache: false,
	})
}

// ---------------------------------------------------------------------------
// Zero-dependency safe Rust SHA-256 (FIPS 180-4)
// ---------------------------------------------------------------------------

const SHA256_K: [u32; 64] = [
	0x428a_2f98,
	0x7137_4491,
	0xb5c0_fbcf,
	0xe9b5_dba5,
	0x3956_c25b,
	0x59f1_11f1,
	0x923f_82a4,
	0xab1c_5ed5,
	0xd807_aa98,
	0x1283_5b01,
	0x2431_85be,
	0x550c_7dc3,
	0x72be_5d74,
	0x80de_b1fe,
	0x9bdc_06a7,
	0xc19b_f174,
	0xe49b_69c1,
	0xefbe_4786,
	0x0fc1_9dc6,
	0x240c_a1cc,
	0x2de9_2c6f,
	0x4a74_84aa,
	0x5cb0_a9dc,
	0x76f9_88da,
	0x983e_5152,
	0xa831_c66d,
	0xb003_27c8,
	0xbf59_7fc7,
	0xc6e0_0bf3,
	0xd5a7_9147,
	0x06ca_6351,
	0x1429_2967,
	0x27b7_0a85,
	0x2e1b_2138,
	0x4d2c_6dfc,
	0x5338_0d13,
	0x650a_7354,
	0x766a_0abb,
	0x81c2_c92e,
	0x9272_2c85,
	0xa2bf_e8a1,
	0xa81a_664b,
	0xc24b_8b70,
	0xc76c_51a3,
	0xd192_e819,
	0xd699_0624,
	0xf40e_3585,
	0x106a_a070,
	0x19a4_c116,
	0x1e37_6c08,
	0x2748_774c,
	0x34b0_bcb5,
	0x391c_0cb3,
	0x4ed8_aa4a,
	0x5b9c_ca4f,
	0x682e_6ff3,
	0x748f_82ee,
	0x78a5_636f,
	0x84c8_7814,
	0x8cc7_0208,
	0x90be_fffa,
	0xa450_6ceb,
	0xbef9_a3f7,
	0xc671_78f2,
];

/// Compute the raw 32-byte SHA-256 digest of `data`.
#[must_use]
#[inline(never)]
pub(crate) fn sha256_bytes(data: &[u8]) -> [u8; 32] {
	let mut h: [u32; 8] = [
		0x6a09_e667,
		0xbb67_ae85,
		0x3c6e_f372,
		0xa54f_f53a,
		0x510e_527f,
		0x9b05_688c,
		0x1f83_d9ab,
		0x5be0_cd19,
	];

	let bit_len = (data.len() as u64).wrapping_mul(8);
	let mut chunks = data.chunks_exact(64);
	for chunk in &mut chunks {
		sha256_compress(&mut h, chunk);
	}

	let rem = chunks.remainder();
	let mut tail = [0u8; 128];
	tail[..rem.len()].copy_from_slice(rem);
	tail[rem.len()] = 0x80;

	let padded_len = if rem.len() < 56 { 64 } else { 128 };
	tail[padded_len - 8..padded_len].copy_from_slice(&bit_len.to_be_bytes());

	sha256_compress(&mut h, &tail[..64]);
	if padded_len == 128 {
		sha256_compress(&mut h, &tail[64..128]);
	}

	let mut out = [0u8; 32];
	for (i, word) in h.into_iter().enumerate() {
		out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
	}
	out
}

/// Compute the lowercase hex SHA-256 digest of `data`.
#[must_use]
#[cold]
#[inline(never)]
pub fn sha256_hex(data: &[u8]) -> String {
	const HEX: &[u8; 16] = b"0123456789abcdef";
	let digest = sha256_bytes(data);
	let mut out = String::with_capacity(64);
	for byte in digest {
		out.push(HEX[(byte >> 4) as usize] as char);
		out.push(HEX[(byte & 0x0f) as usize] as char);
	}
	out
}

#[inline(never)]
#[allow(clippy::many_single_char_names)]
fn sha256_compress(state: &mut [u32; 8], block: &[u8]) {
	let mut w = [0u32; 64];
	for (word, chunk) in w.iter_mut().zip(block.chunks_exact(4)).take(16) {
		*word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
	}
	for i in 16..64 {
		let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
		let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
		w[i] = w[i - 16]
			.wrapping_add(s0)
			.wrapping_add(w[i - 7])
			.wrapping_add(s1);
	}

	let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
	for i in 0..64 {
		let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
		let ch = (e & f) ^ ((!e) & g);
		let temp1 = h
			.wrapping_add(s1)
			.wrapping_add(ch)
			.wrapping_add(SHA256_K[i])
			.wrapping_add(w[i]);
		let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
		let maj = (a & b) ^ (a & c) ^ (b & c);
		let temp2 = s0.wrapping_add(maj);

		h = g;
		g = f;
		f = e;
		e = d.wrapping_add(temp1);
		d = c;
		c = b;
		b = a;
		a = temp1.wrapping_add(temp2);
	}

	state[0] = state[0].wrapping_add(a);
	state[1] = state[1].wrapping_add(b);
	state[2] = state[2].wrapping_add(c);
	state[3] = state[3].wrapping_add(d);
	state[4] = state[4].wrapping_add(e);
	state[5] = state[5].wrapping_add(f);
	state[6] = state[6].wrapping_add(g);
	state[7] = state[7].wrapping_add(h);
}
