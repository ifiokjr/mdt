use std::collections::HashMap;
use std::fs::Metadata;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde::Serialize;

use crate::Argument;
use crate::Block;
use crate::BlockType;
use crate::OrderedFloat;
use crate::Point;
use crate::Position;
use crate::Transformer;
use crate::TransformerType;
use crate::project::ConsumerEntry;
use crate::project::DiagnosticKind;
use crate::project::ProjectDiagnostic;
use crate::project::ProviderEntry;
use crate::project::TemplateOrigin;

pub(crate) const CACHE_SCHEMA_VERSION: u32 = 3;
const MANIFEST_FILE_NAME: &str = "index-v2.json";
const BINARY_INDEX_FILE_NAME: &str = "index-v3.bin";
const BINARY_MAGIC: &[u8; 4] = b"MDTC";
const BINARY_FORMAT_VERSION: u32 = 6;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct FileFingerprint {
	pub size: u64,
	pub modified_unix_ms: u64,
	/// Inode change time in nanoseconds (Unix only; `0` elsewhere). Tools
	/// such as `cp -p`, `rsync -t`, and `touch -r` restore the modification
	/// time after an edit, but cannot restore the change time.
	#[serde(default)]
	pub changed_unix_ns: u64,
	pub content_hash: Option<u64>,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedFileData {
	pub providers: Vec<ProviderEntry>,
	pub consumers: Vec<ConsumerEntry>,
	pub diagnostics: Vec<ProjectDiagnostic>,
}

/// One scanned file's fingerprint and extracted blocks/diagnostics, stored
/// sorted by `rel_key` in the binary cache for O(N) linear comparisons and
/// merges without `BTreeMap` allocation overhead.
#[derive(Debug, Clone)]
pub(crate) struct CachedFileEntry {
	pub rel_key: String,
	pub fingerprint: FileFingerprint,
	pub data: CachedFileData,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub(crate) struct LastScanTelemetry {
	pub timestamp_unix_ms: u64,
	pub full_project_hit: bool,
	pub reused_files: u64,
	pub reparsed_files: u64,
	pub total_files: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub(crate) struct CacheTelemetry {
	pub scan_count: u64,
	pub full_project_hit_count: u64,
	pub reused_file_count_total: u64,
	pub reparsed_file_count_total: u64,
	pub last_scan: Option<LastScanTelemetry>,
}

impl CacheTelemetry {
	pub(crate) fn record_scan(
		&mut self,
		full_project_hit: bool,
		reused_files: usize,
		reparsed_files: usize,
		total_files: usize,
	) {
		let reused_files = u64::try_from(reused_files).unwrap_or(u64::MAX);
		let reparsed_files = u64::try_from(reparsed_files).unwrap_or(u64::MAX);
		let total_files = u64::try_from(total_files).unwrap_or(u64::MAX);

		self.scan_count = self.scan_count.saturating_add(1);

		if full_project_hit {
			self.full_project_hit_count = self.full_project_hit_count.saturating_add(1);
		}

		self.reused_file_count_total = self.reused_file_count_total.saturating_add(reused_files);
		self.reparsed_file_count_total = self
			.reparsed_file_count_total
			.saturating_add(reparsed_files);
		self.last_scan = Some(LastScanTelemetry {
			timestamp_unix_ms: now_unix_ms(),
			full_project_hit,
			reused_files,
			reparsed_files,
			total_files,
		});
	}
}

/// Lightweight JSON manifest stored at `.mdt/cache/index-v2.json` (~300 bytes).
///
/// Keeping metadata and scan telemetry separate from the bulk binary file index
/// (`.mdt/cache/index-v3.bin`) means warm cache hits only rewrite ~300 bytes of
/// JSON instead of re-serializing hundreds of kilobytes of cached blocks, and
/// `inspect_project_cache` reads only the tiny manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CacheManifest {
	pub schema_version: u32,
	pub project_key: String,
	#[serde(default)]
	pub generation: u64,
	#[serde(default)]
	pub telemetry: CacheTelemetry,
}

#[derive(Debug, Clone)]
pub(crate) struct ProjectIndexCache {
	pub manifest: CacheManifest,
	pub entries: Vec<CachedFileEntry>,
}

impl ProjectIndexCache {
	pub(crate) fn new(
		project_key: String,
		entries: Vec<CachedFileEntry>,
		previous_telemetry: Option<CacheTelemetry>,
		previous_generation: u64,
	) -> Self {
		let generation = previous_generation.wrapping_add(1).max(1);
		Self {
			manifest: CacheManifest {
				schema_version: CACHE_SCHEMA_VERSION,
				project_key,
				generation,
				telemetry: previous_telemetry.unwrap_or_default(),
			},
			entries,
		}
	}
}

fn now_unix_ms() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |duration| {
			duration.as_millis().try_into().unwrap_or(u64::MAX)
		})
}

pub(crate) fn cache_path(root: &Path) -> PathBuf {
	root.join(".mdt").join("cache").join(MANIFEST_FILE_NAME)
}

fn binary_cache_path(root: &Path) -> PathBuf {
	root.join(".mdt").join("cache").join(BINARY_INDEX_FILE_NAME)
}

pub(crate) fn relative_file_key(root: &Path, file: &Path) -> String {
	let stripped = file.strip_prefix(root).unwrap_or(file);
	let cow = stripped.to_string_lossy();
	if cow.contains('\\') {
		cow.replace('\\', "/")
	} else {
		cow.into_owned()
	}
}

fn path_from_rel_key(root: &Path, rel_key: &str) -> PathBuf {
	let p = Path::new(rel_key);
	if p.is_absolute() {
		p.to_path_buf()
	} else {
		root.join(p)
	}
}

pub(crate) fn build_file_fingerprint(
	metadata: &Metadata,
	content_hash: Option<u64>,
) -> FileFingerprint {
	let modified_unix_ms = metadata
		.modified()
		.ok()
		.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
		.and_then(|duration| duration.as_millis().try_into().ok())
		.unwrap_or(0);

	FileFingerprint {
		size: metadata.len(),
		modified_unix_ms,
		changed_unix_ns: changed_unix_ns(metadata),
		content_hash,
	}
}

/// The inode change time in nanoseconds since the Unix epoch, or `0` on
/// platforms without one.
pub(crate) fn changed_unix_ns(metadata: &Metadata) -> u64 {
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt;

		u64::try_from(metadata.ctime())
			.unwrap_or(0)
			.saturating_mul(1_000_000_000)
			.saturating_add(u64::try_from(metadata.ctime_nsec()).unwrap_or(0))
	}
	#[cfg(not(unix))]
	{
		let _ = metadata;
		0
	}
}

pub(crate) fn load_manifest(root: &Path) -> Option<CacheManifest> {
	let bytes = std::fs::read(cache_path(root)).ok()?;
	serde_json::from_slice(&bytes).ok()
}

pub(crate) fn load(root: &Path, project_key: &str) -> Option<ProjectIndexCache> {
	let manifest = load_manifest(root)?;

	if manifest.schema_version != CACHE_SCHEMA_VERSION || manifest.project_key != project_key {
		return None;
	}

	let bin_bytes = std::fs::read(binary_cache_path(root)).ok()?;
	let entries = decode_binary_index(&bin_bytes, root, project_key, manifest.generation)?;

	Some(ProjectIndexCache { manifest, entries })
}

pub(crate) fn save_manifest_only(root: &Path, manifest: &CacheManifest) {
	let manifest_path = cache_path(root);
	let Ok(payload) = serde_json::to_vec(manifest) else {
		return;
	};
	write_atomic(&manifest_path, "json", &payload, false);
}

pub(crate) fn save(root: &Path, cache: &ProjectIndexCache) {
	let manifest_path = cache_path(root);
	let Some(cache_dir) = manifest_path.parent() else {
		return;
	};

	if std::fs::create_dir_all(cache_dir).is_err() {
		return;
	}

	let bin_payload = encode_binary_index(
		&cache.manifest.project_key,
		cache.manifest.generation,
		&cache.entries,
	);
	let bin_path = binary_cache_path(root);
	if !write_atomic(&bin_path, "bin", &bin_payload, true) {
		return;
	}

	let Ok(manifest_payload) = serde_json::to_vec(&cache.manifest) else {
		return;
	};
	write_atomic(&manifest_path, "json", &manifest_payload, true);
}

fn write_atomic(target: &Path, ext_prefix: &str, payload: &[u8], dir_ensured: bool) -> bool {
	if !dir_ensured {
		if let Some(parent) = target.parent() {
			if !parent.exists() && std::fs::create_dir_all(parent).is_err() {
				return false;
			}
		}
	}

	let temp_path = target.with_extension(format!(
		"{ext_prefix}.tmp-{}-{}",
		std::process::id(),
		SystemTime::now()
			.duration_since(UNIX_EPOCH)
			.map_or(0, |duration| duration.as_nanos())
	));

	if std::fs::write(&temp_path, payload).is_err() {
		return false;
	}

	if std::fs::rename(&temp_path, target).is_err() {
		let _ = std::fs::remove_file(temp_path);
		return false;
	}

	true
}

// ---------------------------------------------------------------------------
// Compact binary index encoder / decoder
// ---------------------------------------------------------------------------

const FLAG_HAS_HASH: u8 = 1 << 0;
const FLAG_HAS_PROVIDERS: u8 = 1 << 1;
const FLAG_HAS_CONSUMERS: u8 = 1 << 2;
const FLAG_HAS_DIAGNOSTICS: u8 = 1 << 3;
const FLAG_PROVIDER_META: u8 = 1 << 4;

struct StringPool<'a> {
	strings: Vec<&'a str>,
	index: HashMap<&'a str, u64>,
}

impl<'a> StringPool<'a> {
	fn new() -> Self {
		Self {
			strings: Vec::new(),
			index: HashMap::new(),
		}
	}

	fn intern(&mut self, value: &'a str) -> u64 {
		if let Some(&id) = self.index.get(value) {
			return id;
		}
		let id = self.strings.len() as u64;
		self.strings.push(value);
		self.index.insert(value, id);
		id
	}
}

#[inline]
fn common_utf8_prefix_len(a: &str, b: &str) -> usize {
	let mut len = a
		.as_bytes()
		.iter()
		.zip(b.as_bytes())
		.take_while(|(x, y)| x == y)
		.count();
	while len > 0 && !b.is_char_boundary(len) {
		len -= 1;
	}
	len
}

#[inline]
fn write_zigzag_delta(buf: &mut Vec<u8>, prev: u64, curr: u64) {
	let delta = curr.wrapping_sub(prev) as i64;
	let encoded = ((delta << 1) ^ (delta >> 63)) as u64;
	write_varint(buf, encoded);
}

#[inline]
fn read_zigzag_delta(cur: &mut Cursor<'_>, prev: u64) -> Option<u64> {
	let encoded = cur.read_varint()?;
	let delta = ((encoded >> 1) as i64) ^ -((encoded & 1) as i64);
	Some(prev.wrapping_add(delta as u64))
}

fn encode_binary_index(project_key: &str, generation: u64, entries: &[CachedFileEntry]) -> Vec<u8> {
	let mut pool = StringPool::new();
	let mut body = Vec::with_capacity(entries.len().saturating_mul(24).max(128));
	write_varint(&mut body, entries.len() as u64);

	let mut prev_key = "";
	let mut prev_modified_ms = 0u64;
	let mut prev_changed_ns = 0u64;

	for entry in entries {
		let prefix_len = common_utf8_prefix_len(prev_key, &entry.rel_key);
		write_varint(&mut body, prefix_len as u64);
		write_str(&mut body, &entry.rel_key[prefix_len..]);
		prev_key = &entry.rel_key;

		write_varint(&mut body, entry.fingerprint.size);
		write_zigzag_delta(
			&mut body,
			prev_modified_ms,
			entry.fingerprint.modified_unix_ms,
		);
		prev_modified_ms = entry.fingerprint.modified_unix_ms;
		write_zigzag_delta(
			&mut body,
			prev_changed_ns,
			entry.fingerprint.changed_unix_ns,
		);
		prev_changed_ns = entry.fingerprint.changed_unix_ns;

		let mut flags = 0u8;
		if entry.fingerprint.content_hash.is_some() {
			flags |= FLAG_HAS_HASH;
		}
		if !entry.data.providers.is_empty() {
			flags |= FLAG_HAS_PROVIDERS;
			if entry
				.data
				.providers
				.iter()
				.any(|p| p.namespace.is_some() || p.origin != TemplateOrigin::Local)
			{
				flags |= FLAG_PROVIDER_META;
			}
		}
		if !entry.data.consumers.is_empty() {
			flags |= FLAG_HAS_CONSUMERS;
		}
		if !entry.data.diagnostics.is_empty() {
			flags |= FLAG_HAS_DIAGNOSTICS;
		}
		body.push(flags);

		if let Some(hash) = entry.fingerprint.content_hash {
			body.extend_from_slice(&hash.to_le_bytes());
		}

		if (flags & FLAG_HAS_PROVIDERS) != 0 {
			let has_meta = (flags & FLAG_PROVIDER_META) != 0;
			write_varint(&mut body, entry.data.providers.len() as u64);
			let mut prev_line = 0usize;
			let mut prev_off = 0usize;
			for provider in &entry.data.providers {
				let id = pool.intern(&provider.content);
				write_varint(&mut body, id);
				write_block(
					&mut body,
					&provider.block,
					provider.content.len(),
					&mut prev_line,
					&mut prev_off,
					&mut pool,
				);
				if has_meta {
					let origin_bits = match provider.origin {
						TemplateOrigin::Local => 0u8,
						TemplateOrigin::External => 1u8,
						TemplateOrigin::Remote => 2u8,
					};
					let ns_bit = if provider.namespace.is_some() {
						4u8
					} else {
						0u8
					};
					body.push(origin_bits | ns_bit);
					if let Some(ns) = &provider.namespace {
						let ns_id = pool.intern(ns);
						write_varint(&mut body, ns_id);
					}
				}
			}
		}

		if (flags & FLAG_HAS_CONSUMERS) != 0 {
			write_varint(&mut body, entry.data.consumers.len() as u64);
			let mut prev_line = 0usize;
			let mut prev_off = 0usize;
			for consumer in &entry.data.consumers {
				let id = pool.intern(&consumer.content);
				write_varint(&mut body, id);
				write_block(
					&mut body,
					&consumer.block,
					consumer.content.len(),
					&mut prev_line,
					&mut prev_off,
					&mut pool,
				);
			}
		}

		if (flags & FLAG_HAS_DIAGNOSTICS) != 0 {
			write_varint(&mut body, entry.data.diagnostics.len() as u64);
			for diag in &entry.data.diagnostics {
				write_diagnostic(&mut body, diag);
			}
		}
	}

	let pool_bytes: usize = pool.strings.iter().map(|s| s.len() + 2).sum();
	let mut buf = Vec::with_capacity(64 + project_key.len() + pool_bytes + body.len());
	buf.extend_from_slice(BINARY_MAGIC);
	buf.extend_from_slice(&BINARY_FORMAT_VERSION.to_le_bytes());
	buf.extend_from_slice(&generation.to_le_bytes());
	write_str(&mut buf, project_key);
	write_varint(&mut buf, pool.strings.len() as u64);
	for s in &pool.strings {
		write_str(&mut buf, s);
	}
	buf.extend_from_slice(&body);
	buf
}

fn decode_binary_index(
	bytes: &[u8],
	root: &Path,
	expected_project_key: &str,
	expected_generation: u64,
) -> Option<Vec<CachedFileEntry>> {
	let mut cur = Cursor::new(bytes);
	if cur.read_exact::<4>()? != *BINARY_MAGIC {
		return None;
	}
	let version = u32::from_le_bytes(cur.read_exact::<4>()?);
	if version != BINARY_FORMAT_VERSION {
		return None;
	}
	let generation = u64::from_le_bytes(cur.read_exact::<8>()?);
	if generation != expected_generation {
		return None;
	}
	let project_key = cur.read_str()?;
	if project_key != expected_project_key {
		return None;
	}

	let pool_len = usize::try_from(cur.read_varint()?).ok()?;
	let mut pool: Vec<&str> = Vec::with_capacity(pool_len.min(65_536));
	for _ in 0..pool_len {
		pool.push(cur.read_str()?);
	}

	let count = usize::try_from(cur.read_varint()?).ok()?;
	let mut entries: Vec<CachedFileEntry> = Vec::with_capacity(count.min(65_536));
	let mut prev_modified_ms = 0u64;
	let mut prev_changed_ns = 0u64;

	for _ in 0..count {
		let prefix_len = usize::try_from(cur.read_varint()?).ok()?;
		let suffix = cur.read_str()?;
		let rel_key = if prefix_len == 0 {
			suffix.to_string()
		} else {
			let prev = entries.last()?.rel_key.as_str();
			let prefix = prev.get(..prefix_len)?;
			let mut key = String::with_capacity(prefix.len() + suffix.len());
			key.push_str(prefix);
			key.push_str(suffix);
			key
		};

		let size = cur.read_varint()?;
		let modified_unix_ms = read_zigzag_delta(&mut cur, prev_modified_ms)?;
		prev_modified_ms = modified_unix_ms;
		let changed_unix_ns = read_zigzag_delta(&mut cur, prev_changed_ns)?;
		prev_changed_ns = changed_unix_ns;
		let flags = cur.read_u8()?;

		let content_hash = if (flags & FLAG_HAS_HASH) != 0 {
			Some(u64::from_le_bytes(cur.read_exact::<8>()?))
		} else {
			None
		};

		let has_any =
			(flags & (FLAG_HAS_PROVIDERS | FLAG_HAS_CONSUMERS | FLAG_HAS_DIAGNOSTICS)) != 0;
		let file_path = if has_any {
			Some(path_from_rel_key(root, &rel_key))
		} else {
			None
		};

		let providers = if (flags & FLAG_HAS_PROVIDERS) != 0 {
			let has_meta = (flags & FLAG_PROVIDER_META) != 0;
			let n = usize::try_from(cur.read_varint()?).ok()?;
			let path = file_path.as_ref()?;
			let mut vec = Vec::with_capacity(n.min(4096));
			let mut prev_line = 0usize;
			let mut prev_off = 0usize;
			for _ in 0..n {
				let content_str = read_pooled_str(&mut cur, &pool)?;
				let block = read_block(
					&mut cur,
					content_str.len(),
					&mut prev_line,
					&mut prev_off,
					&pool,
				)?;
				let (namespace, origin) = if has_meta {
					let meta_byte = cur.read_u8()?;
					let origin = match meta_byte & 0b11 {
						0 => TemplateOrigin::Local,
						1 => TemplateOrigin::External,
						2 => TemplateOrigin::Remote,
						_ => return None,
					};
					let namespace = if (meta_byte & 4) != 0 {
						Some(read_pooled_str(&mut cur, &pool)?.to_string())
					} else {
						None
					};
					(namespace, origin)
				} else {
					(None, TemplateOrigin::Local)
				};
				vec.push(ProviderEntry {
					block,
					file: path.clone(),
					content: content_str.to_string(),
					namespace,
					origin,
				});
			}
			vec
		} else {
			Vec::new()
		};

		let consumers = if (flags & FLAG_HAS_CONSUMERS) != 0 {
			let n = usize::try_from(cur.read_varint()?).ok()?;
			let path = file_path.as_ref()?;
			let mut vec = Vec::with_capacity(n.min(4096));
			let mut prev_line = 0usize;
			let mut prev_off = 0usize;
			for _ in 0..n {
				let content_str = read_pooled_str(&mut cur, &pool)?;
				let block = read_block(
					&mut cur,
					content_str.len(),
					&mut prev_line,
					&mut prev_off,
					&pool,
				)?;
				vec.push(ConsumerEntry {
					block,
					file: path.clone(),
					content: content_str.to_string(),
				});
			}
			vec
		} else {
			Vec::new()
		};

		let diagnostics = if (flags & FLAG_HAS_DIAGNOSTICS) != 0 {
			let n = usize::try_from(cur.read_varint()?).ok()?;
			let path = file_path.as_ref()?;
			let mut vec = Vec::with_capacity(n.min(4096));
			for _ in 0..n {
				vec.push(read_diagnostic(&mut cur, path)?);
			}
			vec
		} else {
			Vec::new()
		};

		entries.push(CachedFileEntry {
			rel_key,
			fingerprint: FileFingerprint {
				size,
				modified_unix_ms,
				changed_unix_ns,
				content_hash,
			},
			data: CachedFileData {
				providers,
				consumers,
				diagnostics,
			},
		});
	}

	if !cur.is_empty() {
		return None;
	}

	Some(entries)
}

#[inline]
fn read_pooled_str<'a>(cur: &mut Cursor<'_>, pool: &[&'a str]) -> Option<&'a str> {
	let id = usize::try_from(cur.read_varint()?).ok()?;
	pool.get(id).copied()
}

#[inline]
fn write_varint(buf: &mut Vec<u8>, v: u64) {
	if v < 0x80 {
		buf.push(v as u8);
	} else {
		write_varint_slow(buf, v);
	}
}

#[cold]
#[inline(never)]
fn write_varint_slow(buf: &mut Vec<u8>, mut v: u64) {
	while v >= 0x80 {
		buf.push((v as u8) | 0x80);
		v >>= 7;
	}
	buf.push(v as u8);
}

#[inline]
fn write_str(buf: &mut Vec<u8>, s: &str) {
	write_varint(buf, s.len() as u64);
	buf.extend_from_slice(s.as_bytes());
}

const BLOCK_FLAG_HAS_TRANSFORMERS: u8 = 1 << 2;
const BLOCK_FLAG_HAS_ARGUMENTS: u8 = 1 << 3;
const BLOCK_FLAG_OPEN_SINGLE_LINE: u8 = 1 << 4;
const BLOCK_FLAG_CLOSE_SINGLE_LINE: u8 = 1 << 5;
const BLOCK_FLAG_CLOSE_MATCHES_CONTENT: u8 = 1 << 6;
const BLOCK_FLAG_BOTH_COL_ONE: u8 = 1 << 7;

fn write_block<'a>(
	buf: &mut Vec<u8>,
	block: &'a Block,
	content_len: usize,
	prev_line: &mut usize,
	prev_off: &mut usize,
	pool: &mut StringPool<'a>,
) {
	let name_id = pool.intern(&block.name);
	write_varint(buf, name_id);

	let open_off_len = block
		.opening
		.end
		.offset
		.saturating_sub(block.opening.start.offset);
	let open_single_line = block.opening.end.line == block.opening.start.line
		&& block.opening.end.offset >= block.opening.start.offset
		&& block.opening.end.column == block.opening.start.column.saturating_add(open_off_len);

	let close_off_len = block
		.closing
		.end
		.offset
		.saturating_sub(block.closing.start.offset);
	let close_single_line = block.closing.end.line == block.closing.start.line
		&& block.closing.end.offset >= block.closing.start.offset
		&& block.closing.end.column == block.closing.start.column.saturating_add(close_off_len);

	let close_matches_content =
		block.closing.start.offset == block.opening.end.offset.saturating_add(content_len);
	let both_col_one = block.opening.start.column == 1 && block.closing.start.column == 1;

	let mut bflags = match block.r#type {
		BlockType::Provider => 0u8,
		BlockType::Consumer => 1u8,
		BlockType::Inline => 2u8,
	};
	if !block.transformers.is_empty() {
		bflags |= BLOCK_FLAG_HAS_TRANSFORMERS;
	}
	if !block.arguments.is_empty() {
		bflags |= BLOCK_FLAG_HAS_ARGUMENTS;
	}
	if open_single_line {
		bflags |= BLOCK_FLAG_OPEN_SINGLE_LINE;
	}
	if close_single_line {
		bflags |= BLOCK_FLAG_CLOSE_SINGLE_LINE;
	}
	if close_matches_content {
		bflags |= BLOCK_FLAG_CLOSE_MATCHES_CONTENT;
	}
	if both_col_one {
		bflags |= BLOCK_FLAG_BOTH_COL_ONE;
	}
	buf.push(bflags);

	// Opening start (delta-encoded relative to previous block in the file).
	write_zigzag_delta(buf, *prev_line as u64, block.opening.start.line as u64);
	write_zigzag_delta(buf, *prev_off as u64, block.opening.start.offset as u64);
	if !both_col_one {
		write_varint(buf, block.opening.start.column as u64);
	}

	// Opening end.
	write_varint(buf, open_off_len as u64);
	if !open_single_line {
		write_zigzag_delta(
			buf,
			block.opening.start.line as u64,
			block.opening.end.line as u64,
		);
		write_varint(buf, block.opening.end.column as u64);
	}

	// Closing start.
	write_zigzag_delta(
		buf,
		block.opening.end.line as u64,
		block.closing.start.line as u64,
	);
	if !both_col_one {
		write_varint(buf, block.closing.start.column as u64);
	}
	if !close_matches_content {
		write_zigzag_delta(
			buf,
			block.opening.end.offset as u64,
			block.closing.start.offset as u64,
		);
	}

	// Closing end.
	write_varint(buf, close_off_len as u64);
	if !close_single_line {
		write_zigzag_delta(
			buf,
			block.closing.start.line as u64,
			block.closing.end.line as u64,
		);
		write_varint(buf, block.closing.end.column as u64);
	}

	*prev_line = block.closing.end.line;
	*prev_off = block.closing.end.offset;

	if !block.transformers.is_empty() {
		write_varint(buf, block.transformers.len() as u64);
		for t in &block.transformers {
			buf.push(match t.r#type {
				TransformerType::Trim => 0,
				TransformerType::TrimStart => 1,
				TransformerType::TrimEnd => 2,
				TransformerType::Wrap => 3,
				TransformerType::Indent => 4,
				TransformerType::CodeBlock => 5,
				TransformerType::Code => 6,
				TransformerType::Replace => 7,
				TransformerType::Prefix => 8,
				TransformerType::Suffix => 9,
				TransformerType::LinePrefix => 10,
				TransformerType::LineSuffix => 11,
				TransformerType::If => 12,
			});
			write_varint(buf, t.args.len() as u64);
			for arg in &t.args {
				match arg {
					Argument::String(s) => {
						buf.push(0);
						let id = pool.intern(s);
						write_varint(buf, id);
					}
					Argument::Number(n) => {
						buf.push(1);
						buf.extend_from_slice(&n.0.to_bits().to_le_bytes());
					}
					Argument::Boolean(b) => {
						buf.push(2);
						buf.push(u8::from(*b));
					}
				}
			}
		}
	}

	if !block.arguments.is_empty() {
		write_varint(buf, block.arguments.len() as u64);
		for arg in &block.arguments {
			let id = pool.intern(arg);
			write_varint(buf, id);
		}
	}
}

fn read_block(
	cur: &mut Cursor<'_>,
	content_len: usize,
	prev_line: &mut usize,
	prev_off: &mut usize,
	pool: &[&str],
) -> Option<Block> {
	let name = read_pooled_str(cur, pool)?.to_string();
	let bflags = cur.read_u8()?;
	let r#type = match bflags & 0b11 {
		0 => BlockType::Provider,
		1 => BlockType::Consumer,
		2 => BlockType::Inline,
		_ => return None,
	};
	let both_col_one = (bflags & BLOCK_FLAG_BOTH_COL_ONE) != 0;

	let open_start_line = usize::try_from(read_zigzag_delta(cur, *prev_line as u64)?).ok()?;
	let open_start_off = usize::try_from(read_zigzag_delta(cur, *prev_off as u64)?).ok()?;
	let open_start_col = if both_col_one {
		1
	} else {
		usize::try_from(cur.read_varint()?).ok()?
	};

	let open_off_len = usize::try_from(cur.read_varint()?).ok()?;
	let open_end_off = open_start_off.checked_add(open_off_len)?;
	let (open_end_line, open_end_col) = if (bflags & BLOCK_FLAG_OPEN_SINGLE_LINE) != 0 {
		(open_start_line, open_start_col.checked_add(open_off_len)?)
	} else {
		let line = usize::try_from(read_zigzag_delta(cur, open_start_line as u64)?).ok()?;
		let col = usize::try_from(cur.read_varint()?).ok()?;
		(line, col)
	};

	let close_start_line = usize::try_from(read_zigzag_delta(cur, open_end_line as u64)?).ok()?;
	let close_start_col = if both_col_one {
		1
	} else {
		usize::try_from(cur.read_varint()?).ok()?
	};
	let close_start_off = if (bflags & BLOCK_FLAG_CLOSE_MATCHES_CONTENT) != 0 {
		open_end_off.checked_add(content_len)?
	} else {
		usize::try_from(read_zigzag_delta(cur, open_end_off as u64)?).ok()?
	};

	let close_off_len = usize::try_from(cur.read_varint()?).ok()?;
	let close_end_off = close_start_off.checked_add(close_off_len)?;
	let (close_end_line, close_end_col) = if (bflags & BLOCK_FLAG_CLOSE_SINGLE_LINE) != 0 {
		(
			close_start_line,
			close_start_col.checked_add(close_off_len)?,
		)
	} else {
		let line = usize::try_from(read_zigzag_delta(cur, close_start_line as u64)?).ok()?;
		let col = usize::try_from(cur.read_varint()?).ok()?;
		(line, col)
	};

	*prev_line = close_end_line;
	*prev_off = close_end_off;

	let opening = Position::from_points(
		Point::new(open_start_line, open_start_col, open_start_off),
		Point::new(open_end_line, open_end_col, open_end_off),
	);
	let closing = Position::from_points(
		Point::new(close_start_line, close_start_col, close_start_off),
		Point::new(close_end_line, close_end_col, close_end_off),
	);

	let transformers = if (bflags & BLOCK_FLAG_HAS_TRANSFORMERS) != 0 {
		let t_len = usize::try_from(cur.read_varint()?).ok()?;
		let mut vec = Vec::with_capacity(t_len.min(64));
		for _ in 0..t_len {
			let t_type = match cur.read_u8()? {
				0 => TransformerType::Trim,
				1 => TransformerType::TrimStart,
				2 => TransformerType::TrimEnd,
				3 => TransformerType::Wrap,
				4 => TransformerType::Indent,
				5 => TransformerType::CodeBlock,
				6 => TransformerType::Code,
				7 => TransformerType::Replace,
				8 => TransformerType::Prefix,
				9 => TransformerType::Suffix,
				10 => TransformerType::LinePrefix,
				11 => TransformerType::LineSuffix,
				12 => TransformerType::If,
				_ => return None,
			};
			let a_len = usize::try_from(cur.read_varint()?).ok()?;
			let mut args = Vec::with_capacity(a_len.min(16));
			for _ in 0..a_len {
				let arg = match cur.read_u8()? {
					0 => Argument::String(read_pooled_str(cur, pool)?.to_string()),
					1 => {
						Argument::Number(OrderedFloat(f64::from_bits(u64::from_le_bytes(
							cur.read_exact::<8>()?,
						))))
					}
					2 => Argument::Boolean(cur.read_u8()? != 0),
					_ => return None,
				};
				args.push(arg);
			}
			vec.push(Transformer {
				r#type: t_type,
				args,
			});
		}
		vec
	} else {
		Vec::new()
	};

	let arguments = if (bflags & BLOCK_FLAG_HAS_ARGUMENTS) != 0 {
		let arg_len = usize::try_from(cur.read_varint()?).ok()?;
		let mut vec = Vec::with_capacity(arg_len.min(64));
		for _ in 0..arg_len {
			vec.push(read_pooled_str(cur, pool)?.to_string());
		}
		vec
	} else {
		Vec::new()
	};

	Some(Block {
		name,
		r#type,
		opening,
		closing,
		transformers,
		arguments,
	})
}

fn write_diagnostic(buf: &mut Vec<u8>, diag: &ProjectDiagnostic) {
	write_varint(buf, diag.line as u64);
	write_varint(buf, diag.column as u64);
	match &diag.kind {
		DiagnosticKind::UnclosedBlock { name } => {
			buf.push(0);
			write_str(buf, name);
		}
		DiagnosticKind::UnknownTransformer { name } => {
			buf.push(1);
			write_str(buf, name);
		}
		DiagnosticKind::InvalidTransformerArgs {
			name,
			expected,
			got,
		} => {
			buf.push(2);
			write_str(buf, name);
			write_str(buf, expected);
			write_varint(buf, *got as u64);
		}
		DiagnosticKind::UnusedProvider { name } => {
			buf.push(3);
			write_str(buf, name);
		}
		DiagnosticKind::UnmatchedClosingTag { name } => {
			buf.push(4);
			write_str(buf, name);
		}
		DiagnosticKind::InvalidTag { tag } => {
			buf.push(5);
			write_str(buf, tag);
		}
		DiagnosticKind::NestedBlock { outer, inner } => {
			buf.push(6);
			write_str(buf, outer);
			write_str(buf, inner);
		}
		DiagnosticKind::ProviderOutsideTemplate { name } => {
			buf.push(7);
			write_str(buf, name);
		}
	}
}

fn read_diagnostic(cur: &mut Cursor<'_>, file: &Path) -> Option<ProjectDiagnostic> {
	let line = usize::try_from(cur.read_varint()?).ok()?;
	let column = usize::try_from(cur.read_varint()?).ok()?;
	let kind = match cur.read_u8()? {
		0 => {
			DiagnosticKind::UnclosedBlock {
				name: cur.read_str()?.to_string(),
			}
		}
		1 => {
			DiagnosticKind::UnknownTransformer {
				name: cur.read_str()?.to_string(),
			}
		}
		2 => {
			DiagnosticKind::InvalidTransformerArgs {
				name: cur.read_str()?.to_string(),
				expected: cur.read_str()?.to_string(),
				got: usize::try_from(cur.read_varint()?).ok()?,
			}
		}
		3 => {
			DiagnosticKind::UnusedProvider {
				name: cur.read_str()?.to_string(),
			}
		}
		4 => {
			DiagnosticKind::UnmatchedClosingTag {
				name: cur.read_str()?.to_string(),
			}
		}
		5 => {
			DiagnosticKind::InvalidTag {
				tag: cur.read_str()?.to_string(),
			}
		}
		6 => {
			DiagnosticKind::NestedBlock {
				outer: cur.read_str()?.to_string(),
				inner: cur.read_str()?.to_string(),
			}
		}
		7 => {
			DiagnosticKind::ProviderOutsideTemplate {
				name: cur.read_str()?.to_string(),
			}
		}
		_ => return None,
	};
	Some(ProjectDiagnostic {
		file: file.to_path_buf(),
		kind,
		line,
		column,
	})
}

struct Cursor<'a> {
	bytes: &'a [u8],
	pos: usize,
}

impl<'a> Cursor<'a> {
	#[inline]
	fn new(bytes: &'a [u8]) -> Self {
		Self { bytes, pos: 0 }
	}

	#[inline]
	fn is_empty(&self) -> bool {
		self.pos == self.bytes.len()
	}

	#[inline]
	fn read_u8(&mut self) -> Option<u8> {
		let &b = self.bytes.get(self.pos)?;
		self.pos += 1;
		Some(b)
	}

	#[inline]
	fn read_exact<const N: usize>(&mut self) -> Option<[u8; N]> {
		let end = self.pos.checked_add(N)?;
		let slice = self.bytes.get(self.pos..end)?;
		self.pos = end;
		slice.try_into().ok()
	}

	#[inline]
	fn read_varint(&mut self) -> Option<u64> {
		let first = self.read_u8()?;
		if first < 0x80 {
			return Some(u64::from(first));
		}
		self.read_varint_slow(first)
	}

	#[cold]
	#[inline(never)]
	fn read_varint_slow(&mut self, first: u8) -> Option<u64> {
		let mut out = u64::from(first & 0x7f);
		let mut shift = 7u32;
		loop {
			let b = self.read_u8()?;
			if shift == 63 && b > 1 {
				return None;
			}
			out |= u64::from(b & 0x7f) << shift;
			if (b & 0x80) == 0 {
				return Some(out);
			}
			shift += 7;
			if shift >= 64 {
				return None;
			}
		}
	}

	#[inline]
	fn read_str(&mut self) -> Option<&'a str> {
		let len = usize::try_from(self.read_varint()?).ok()?;
		let end = self.pos.checked_add(len)?;
		let slice = self.bytes.get(self.pos..end)?;
		self.pos = end;
		std::str::from_utf8(slice).ok()
	}
}
