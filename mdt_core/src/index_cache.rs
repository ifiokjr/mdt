use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::Metadata;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::Argument;
use crate::Block;
use crate::BlockType;
use crate::MdtResult;
use crate::OrderedFloat;
use crate::Point;
use crate::Position;
use crate::Transformer;
use crate::TransformerType;
use crate::project::ConsumerEntry;
use crate::project::DiagnosticKind;
use crate::project::Project;
use crate::project::ProjectDiagnostic;
use crate::project::ProviderEntry;
use crate::project::TemplateOrigin;
use crate::project::insert_provider;

pub(crate) const CACHE_SCHEMA_VERSION: u32 = 3;
const MANIFEST_FILE_NAME: &str = "index-v2.json";
const BINARY_INDEX_FILE_NAME: &str = "index-v3.bin";
const BINARY_MAGIC: &[u8; 4] = b"MDTC";
const BINARY_FORMAT_VERSION: u32 = 8;
const BINARY_HEADER_LEN: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileFingerprint {
	pub size: u64,
	pub modified_unix_ms: u64,
	/// Inode change time in nanoseconds (Unix only; `0` elsewhere). Tools
	/// such as `cp -p`, `rsync -t`, and `touch -r` restore the modification
	/// time after an edit, but cannot restore the change time.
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

/// Lightweight entry decoded from Section 1 of `index-v3.bin` without touching
/// the string pool, transformer pool, or block payloads.
#[derive(Debug, Clone)]
pub(crate) struct CachedFileHeader {
	pub rel_key: String,
	pub fingerprint: FileFingerprint,
	pub flags: u8,
	pub payload_offset: usize,
	pub payload_len: usize,
}

/// Loaded manifest and Section 1 fingerprint table backed by the raw
/// `index-v3.bin` buffer, enabling zero-allocation fingerprint verification
/// and selective or direct-to-[`Project`] decoding of Section 2.
#[derive(Debug)]
pub(crate) struct LoadedIndexCache {
	pub manifest: CacheManifest,
	pub headers: Vec<CachedFileHeader>,
	bin_bytes: Vec<u8>,
	body_offset: usize,
	total_payload_bytes: usize,
}

/// Decoded Section 2 string and transformer pools paired with the raw
/// concatenated per-file payload slice.
pub(crate) struct DecodedCacheBody<'a> {
	pool: Vec<&'a str>,
	transformers: Vec<Vec<Transformer>>,
	payloads: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct LastScanTelemetry {
	pub timestamp_unix_ms: u64,
	pub full_project_hit: bool,
	pub reused_files: u64,
	pub reparsed_files: u64,
	pub total_files: u64,
}

impl LastScanTelemetry {
	fn from_json_value(value: &Value) -> Option<Self> {
		let obj = value.as_object()?;
		Some(Self {
			timestamp_unix_ms: obj.get("timestamp_unix_ms")?.as_u64()?,
			full_project_hit: obj.get("full_project_hit")?.as_bool()?,
			reused_files: obj.get("reused_files")?.as_u64()?,
			reparsed_files: obj.get("reparsed_files")?.as_u64()?,
			total_files: obj.get("total_files")?.as_u64()?,
		})
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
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

	fn from_json_value(value: &Value) -> Option<Self> {
		let obj = value.as_object()?;
		let scan_count = obj.get("scan_count")?.as_u64()?;
		let full_project_hit_count = obj.get("full_project_hit_count")?.as_u64()?;
		let reused_file_count_total = obj
			.get("reused_file_count_total")
			.or_else(|| obj.get("reused_files_total"))?
			.as_u64()?;
		let reparsed_file_count_total = obj
			.get("reparsed_file_count_total")
			.or_else(|| obj.get("reparsed_files_total"))?
			.as_u64()?;
		let last_scan = match obj.get("last_scan") {
			None | Some(Value::Null) => None,
			Some(v) => Some(LastScanTelemetry::from_json_value(v)?),
		};
		Some(Self {
			scan_count,
			full_project_hit_count,
			reused_file_count_total,
			reparsed_file_count_total,
			last_scan,
		})
	}
}

/// Lightweight JSON manifest stored at `.mdt/cache/index-v2.json`.
///
/// Keeping metadata and scan telemetry separate from the bulk binary file index
/// (`.mdt/cache/index-v3.bin`) means warm cache hits only rewrite a compact
/// JSON manifest instead of re-serializing cached blocks, and
/// `inspect_project_cache` reads only the tiny manifest.
#[derive(Debug, Clone)]
pub(crate) struct CacheManifest {
	pub schema_version: u32,
	pub project_key: String,
	pub generation: u64,
	pub telemetry: CacheTelemetry,
	/// Optional 32-character hex SHA-256 signature recorded after a clean
	/// `mdt check` with zero visible diagnostics or template warnings, so
	/// subsequent checks can short-circuit when all scanned files, `[data]`
	/// files, config settings, and validation flags match.
	pub clean_check_sig: Option<String>,
}

impl CacheManifest {
	pub(crate) fn from_json_value(value: &Value) -> Option<Self> {
		let obj = value.as_object()?;
		let schema_version = u32::try_from(obj.get("schema_version")?.as_u64()?).ok()?;
		let project_key = obj.get("project_key")?.as_str()?.to_string();
		let generation = match obj.get("generation") {
			Some(v) => v.as_u64()?,
			None => 0,
		};
		let telemetry = match obj.get("telemetry") {
			Some(v) => CacheTelemetry::from_json_value(v)?,
			None => CacheTelemetry::default(),
		};
		let clean_check_sig = match obj.get("clean_check_sig") {
			None | Some(Value::Null) => None,
			Some(v) => Some(v.as_str()?.to_string()),
		};
		Some(Self {
			schema_version,
			project_key,
			generation,
			telemetry,
			clean_check_sig,
		})
	}

	pub(crate) fn to_json_string(&self) -> String {
		let mut out = String::with_capacity(384);
		let _ = write!(
			out,
			"{{\"schema_version\":{},\"project_key\":\"",
			self.schema_version
		);
		push_json_escaped(&mut out, &self.project_key);
		let _ = write!(
			out,
			"\",\"generation\":{},\"telemetry\":{{\"scan_count\":{},\"full_project_hit_count\":\
			 {},\"reused_file_count_total\":{},\"reparsed_file_count_total\":{},\"last_scan\":",
			self.generation,
			self.telemetry.scan_count,
			self.telemetry.full_project_hit_count,
			self.telemetry.reused_file_count_total,
			self.telemetry.reparsed_file_count_total,
		);
		match &self.telemetry.last_scan {
			Some(last) => {
				let _ = write!(
					out,
					"{{\"timestamp_unix_ms\":{},\"full_project_hit\":{},\"reused_files\":{},\
					 \"reparsed_files\":{},\"total_files\":{}}}",
					last.timestamp_unix_ms,
					last.full_project_hit,
					last.reused_files,
					last.reparsed_files,
					last.total_files,
				);
			}
			None => out.push_str("null"),
		}
		out.push('}');
		if let Some(sig) = &self.clean_check_sig {
			out.push_str(",\"clean_check_sig\":\"");
			push_json_escaped(&mut out, sig);
			out.push('"');
		}
		out.push('}');
		out
	}
}

fn push_json_escaped(out: &mut String, value: &str) {
	if value.bytes().all(|b| b >= 0x20 && b != b'"' && b != b'\\') {
		out.push_str(value);
		return;
	}

	for ch in value.chars() {
		match ch {
			'"' => out.push_str("\\\""),
			'\\' => out.push_str("\\\\"),
			'\n' => out.push_str("\\n"),
			'\r' => out.push_str("\\r"),
			'\t' => out.push_str("\\t"),
			'\u{08}' => out.push_str("\\b"),
			'\u{0c}' => out.push_str("\\f"),
			c if (c as u32) < 0x20 => {
				let _ = write!(out, "\\u{:04x}", c as u32);
			}
			c => out.push(c),
		}
	}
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
				clean_check_sig: None,
			},
			entries,
		}
	}
}

/// Hash a canonical project cache key into its 16-byte binary digest and
/// matching 32-character lowercase hex string.
pub(crate) fn hash_project_key(raw_key: &str) -> ([u8; 16], String) {
	let full = crate::remote::sha256_bytes(raw_key.as_bytes());
	let mut digest = [0u8; 16];
	digest.copy_from_slice(&full[..16]);
	(digest, encode_hex_16(digest))
}

pub(crate) fn encode_hex_16(bytes: [u8; 16]) -> String {
	const HEX: &[u8; 16] = b"0123456789abcdef";
	let mut out = String::with_capacity(32);
	for byte in bytes {
		out.push(HEX[(byte >> 4) as usize] as char);
		out.push(HEX[(byte & 0x0f) as usize] as char);
	}
	out
}

fn project_key_hash_from_str(project_key: &str) -> [u8; 16] {
	if let Some(decoded) = decode_hex_16(project_key) {
		return decoded;
	}
	let full = crate::remote::sha256_bytes(project_key.as_bytes());
	let mut digest = [0u8; 16];
	digest.copy_from_slice(&full[..16]);
	digest
}

fn decode_hex_16(hex: &str) -> Option<[u8; 16]> {
	let bytes = hex.as_bytes();
	if bytes.len() != 32 {
		return None;
	}
	let mut out = [0u8; 16];
	for (i, chunk) in bytes.chunks_exact(2).enumerate() {
		let hi = hex_nibble(chunk[0])?;
		let lo = hex_nibble(chunk[1])?;
		out[i] = (hi << 4) | lo;
	}
	Some(out)
}

#[inline]
fn hex_nibble(byte: u8) -> Option<u8> {
	match byte {
		b'0'..=b'9' => Some(byte - b'0'),
		b'a'..=b'f' => Some(byte - b'a' + 10),
		b'A'..=b'F' => Some(byte - b'A' + 10),
		_ => None,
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

/// Parse a UTF-8 JSON byte slice via [`serde_json::from_str`] so the binary
/// links only `StrRead` instead of a duplicate `SliceRead` deserializer.
pub(crate) fn parse_json_bytes(bytes: &[u8]) -> Option<Value> {
	std::str::from_utf8(bytes)
		.ok()
		.and_then(|text| serde_json::from_str::<Value>(text).ok())
}

/// Read `index-v2.json` and Section 1 of `index-v3.bin` (fingerprint table
/// only), validating schema version, generation, and 16-byte project key hash
/// without decoding any pools or block payloads.
///
/// The returned `bool` reports whether `index-v2.json` existed on disk so
/// callers with `write_cache = false` can construct cache inspection metadata
/// without issuing a second `stat`/`read`.
pub(crate) fn load_headers(
	root: &Path,
	project_key_hex: &str,
	project_key_hash: [u8; 16],
) -> (Option<LoadedIndexCache>, bool) {
	let manifest_bytes = match std::fs::read(cache_path(root)) {
		Ok(bytes) => bytes,
		Err(err) if err.kind() == ErrorKind::NotFound => return (None, false),
		Err(_) => return (None, true),
	};

	let Some(manifest) =
		parse_json_bytes(&manifest_bytes).and_then(|v| CacheManifest::from_json_value(&v))
	else {
		return (None, true);
	};

	if manifest.schema_version != CACHE_SCHEMA_VERSION || manifest.project_key != project_key_hex {
		return (None, true);
	}

	let Ok(bin_bytes) = std::fs::read(binary_cache_path(root)) else {
		return (None, true);
	};

	let Some((headers, body_offset, total_payload_bytes)) =
		decode_binary_headers(&bin_bytes, project_key_hash, manifest.generation)
	else {
		return (None, true);
	};

	(
		Some(LoadedIndexCache {
			manifest,
			headers,
			bin_bytes,
			body_offset,
			total_payload_bytes,
		}),
		true,
	)
}

/// Read and parse `.mdt/cache/index-v2.json` without reading `index-v3.bin`.
pub(crate) fn load_manifest(root: &Path) -> Option<CacheManifest> {
	let manifest_bytes = std::fs::read(cache_path(root)).ok()?;
	let value = parse_json_bytes(&manifest_bytes)?;
	CacheManifest::from_json_value(&value)
}

/// Read `.mdt/cache/index-v3.bin` and decode only Section 1 (file headers and
/// fingerprints), dropping the raw buffer immediately without decoding
/// Section 2 string/transformer pools or block payloads.
pub(crate) fn load_binary_headers(
	root: &Path,
	project_key_hash: [u8; 16],
	generation: u64,
) -> Option<Vec<CachedFileHeader>> {
	let bin_bytes = std::fs::read(binary_cache_path(root)).ok()?;
	let (headers, _, _) = decode_binary_headers(&bin_bytes, project_key_hash, generation)?;
	Some(headers)
}

#[cfg(test)]
pub(crate) fn load(root: &Path, project_key: &str) -> Option<ProjectIndexCache> {
	let key_hash = project_key_hash_from_str(project_key);
	let (Some(loaded), _) = load_headers(root, project_key, key_hash) else {
		return None;
	};
	let body = loaded.decode_body()?;
	let mut entries = Vec::with_capacity(loaded.headers.len());
	for header in &loaded.headers {
		let data = body.decode_entry_data(header, root)?;
		entries.push(CachedFileEntry {
			rel_key: header.rel_key.clone(),
			fingerprint: header.fingerprint,
			data,
		});
	}

	Some(ProjectIndexCache {
		manifest: loaded.manifest,
		entries,
	})
}

pub(crate) fn save_manifest_only(root: &Path, manifest: &CacheManifest) -> bool {
	let manifest_path = cache_path(root);
	let payload = manifest.to_json_string();
	write_direct(&manifest_path, payload.as_bytes())
}

pub(crate) fn save(root: &Path, cache: &ProjectIndexCache) -> bool {
	let key_hash = project_key_hash_from_str(&cache.manifest.project_key);
	let bin_payload = encode_binary_index(key_hash, cache.manifest.generation, &cache.entries);
	let bin_path = binary_cache_path(root);
	if crate::remote::write_file_atomic(&bin_path, &bin_payload).is_err() {
		return false;
	}

	let manifest_path = cache_path(root);
	let manifest_payload = cache.manifest.to_json_string();
	write_direct(&manifest_path, manifest_payload.as_bytes())
}

fn write_direct(target: &Path, payload: &[u8]) -> bool {
	match std::fs::write(target, payload) {
		Ok(()) => true,
		Err(err) if err.kind() == ErrorKind::NotFound => {
			let Some(parent) = target.parent() else {
				return false;
			};
			std::fs::create_dir_all(parent).is_ok() && std::fs::write(target, payload).is_ok()
		}
		Err(_) => false,
	}
}

// ---------------------------------------------------------------------------
// Compact two-section binary index v8 encoder / decoder
// ---------------------------------------------------------------------------

const FLAG_HAS_HASH: u8 = 1 << 0;
const FLAG_HAS_PROVIDERS: u8 = 1 << 1;
const FLAG_HAS_CONSUMERS: u8 = 1 << 2;
const FLAG_HAS_DIAGNOSTICS: u8 = 1 << 3;
const FLAG_PROVIDER_META: u8 = 1 << 4;
const FLAG_HAS_ANY_PAYLOAD: u8 = FLAG_HAS_PROVIDERS | FLAG_HAS_CONSUMERS | FLAG_HAS_DIAGNOSTICS;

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

/// Deduplicated pool of pre-encoded transformer pipelines.
struct TransformerPool {
	pipelines: Vec<Vec<u8>>,
	index: HashMap<Vec<u8>, u64>,
	scratch: Vec<u8>,
}

impl TransformerPool {
	fn new() -> Self {
		Self {
			pipelines: Vec::new(),
			index: HashMap::new(),
			scratch: Vec::new(),
		}
	}

	fn intern<'a>(&mut self, transformers: &'a [Transformer], strings: &mut StringPool<'a>) -> u64 {
		self.scratch.clear();
		write_varint(&mut self.scratch, transformers.len() as u64);
		for t in transformers {
			self.scratch.push(encode_transformer_type(t.r#type));
			write_varint(&mut self.scratch, t.args.len() as u64);
			for arg in &t.args {
				match arg {
					Argument::String(s) => {
						self.scratch.push(0);
						let id = strings.intern(s);
						write_varint(&mut self.scratch, id);
					}
					Argument::Number(n) => {
						self.scratch.push(1);
						self.scratch.extend_from_slice(&n.0.to_bits().to_le_bytes());
					}
					Argument::Boolean(b) => {
						self.scratch.push(2);
						self.scratch.push(u8::from(*b));
					}
				}
			}
		}

		if let Some(&id) = self.index.get(self.scratch.as_slice()) {
			return id;
		}
		let id = self.pipelines.len() as u64;
		let owned = self.scratch.clone();
		self.pipelines.push(owned.clone());
		self.index.insert(owned, id);
		id
	}
}

struct EncodePools<'a> {
	strings: StringPool<'a>,
	transformers: TransformerPool,
}

impl EncodePools<'_> {
	fn new() -> Self {
		Self {
			strings: StringPool::new(),
			transformers: TransformerPool::new(),
		}
	}
}

#[inline]
fn encode_transformer_type(kind: TransformerType) -> u8 {
	match kind {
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
	}
}

#[inline]
fn decode_transformer_type(byte: u8) -> Option<TransformerType> {
	match byte {
		0 => Some(TransformerType::Trim),
		1 => Some(TransformerType::TrimStart),
		2 => Some(TransformerType::TrimEnd),
		3 => Some(TransformerType::Wrap),
		4 => Some(TransformerType::Indent),
		5 => Some(TransformerType::CodeBlock),
		6 => Some(TransformerType::Code),
		7 => Some(TransformerType::Replace),
		8 => Some(TransformerType::Prefix),
		9 => Some(TransformerType::Suffix),
		10 => Some(TransformerType::LinePrefix),
		11 => Some(TransformerType::LineSuffix),
		12 => Some(TransformerType::If),
		_ => None,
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

#[derive(Default)]
struct BlockCursor {
	line: usize,
	offset: usize,
}

#[inline]
fn write_wrapping_delta(buf: &mut Vec<u8>, prev: usize, curr: usize) {
	write_varint(buf, (curr as u64).wrapping_sub(prev as u64));
}

#[inline]
fn read_wrapping_delta(cur: &mut Cursor<'_>, prev: usize) -> Option<usize> {
	let delta = cur.read_varint()?;
	usize::try_from((prev as u64).wrapping_add(delta)).ok()
}

fn encode_binary_index(
	project_key_hash: [u8; 16],
	generation: u64,
	entries: &[CachedFileEntry],
) -> Vec<u8> {
	let mut pools = EncodePools::new();
	let mut section1 = Vec::with_capacity(entries.len().saturating_mul(20).max(64));
	let mut payloads = Vec::with_capacity(entries.len().saturating_mul(16).max(64));
	write_varint(&mut section1, entries.len() as u64);

	let mut prev_key = "";
	let mut prev_modified_ms = 0u64;
	let mut prev_changed_ns = 0u64;

	for entry in entries {
		let prefix_len = common_utf8_prefix_len(prev_key, &entry.rel_key);
		write_varint(&mut section1, prefix_len as u64);
		write_str(&mut section1, &entry.rel_key[prefix_len..]);
		prev_key = &entry.rel_key;

		write_varint(&mut section1, entry.fingerprint.size);
		write_zigzag_delta(
			&mut section1,
			prev_modified_ms,
			entry.fingerprint.modified_unix_ms,
		);
		prev_modified_ms = entry.fingerprint.modified_unix_ms;
		write_zigzag_delta(
			&mut section1,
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
		section1.push(flags);

		if let Some(hash) = entry.fingerprint.content_hash {
			section1.extend_from_slice(&hash.to_le_bytes());
		}

		if (flags & FLAG_HAS_ANY_PAYLOAD) == 0 {
			continue;
		}

		let payload_start = payloads.len();

		if (flags & FLAG_HAS_PROVIDERS) != 0 {
			let has_meta = (flags & FLAG_PROVIDER_META) != 0;
			write_varint(&mut payloads, entry.data.providers.len() as u64);
			let mut prev = BlockCursor::default();
			for provider in &entry.data.providers {
				let id = pools.strings.intern(&provider.content);
				write_varint(&mut payloads, id);
				write_block(
					&mut payloads,
					&provider.block,
					&provider.content,
					true,
					&mut prev,
					&mut pools,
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
					payloads.push(origin_bits | ns_bit);
					if let Some(ns) = &provider.namespace {
						let ns_id = pools.strings.intern(ns);
						write_varint(&mut payloads, ns_id);
					}
				}
			}
		}

		if (flags & FLAG_HAS_CONSUMERS) != 0 {
			write_varint(&mut payloads, entry.data.consumers.len() as u64);
			let mut prev = BlockCursor::default();
			for consumer in &entry.data.consumers {
				let id = pools.strings.intern(&consumer.content);
				write_varint(&mut payloads, id);
				write_block(
					&mut payloads,
					&consumer.block,
					&consumer.content,
					false,
					&mut prev,
					&mut pools,
				);
			}
		}

		if (flags & FLAG_HAS_DIAGNOSTICS) != 0 {
			write_varint(&mut payloads, entry.data.diagnostics.len() as u64);
			for diag in &entry.data.diagnostics {
				write_diagnostic(&mut payloads, diag);
			}
		}

		let payload_len = payloads.len() - payload_start;
		write_varint(&mut section1, payload_len as u64);
	}

	let string_pool_bytes: usize = pools.strings.strings.iter().map(|s| s.len() + 2).sum();
	let transformer_pool_bytes: usize = pools.transformers.pipelines.iter().map(Vec::len).sum();
	let body_offset = (BINARY_HEADER_LEN + section1.len()) as u64;

	let mut buf = Vec::with_capacity(
		BINARY_HEADER_LEN
			+ section1.len()
			+ string_pool_bytes
			+ transformer_pool_bytes
			+ payloads.len()
			+ 16,
	);
	buf.extend_from_slice(BINARY_MAGIC);
	buf.extend_from_slice(&BINARY_FORMAT_VERSION.to_le_bytes());
	buf.extend_from_slice(&generation.to_le_bytes());
	buf.extend_from_slice(&project_key_hash);
	buf.extend_from_slice(&body_offset.to_le_bytes());
	buf.extend_from_slice(&section1);

	write_varint(&mut buf, pools.strings.strings.len() as u64);
	for s in &pools.strings.strings {
		write_str(&mut buf, s);
	}

	write_varint(&mut buf, pools.transformers.pipelines.len() as u64);
	for pipeline in &pools.transformers.pipelines {
		buf.extend_from_slice(pipeline);
	}

	buf.extend_from_slice(&payloads);
	buf
}

fn decode_binary_headers(
	bytes: &[u8],
	expected_project_key_hash: [u8; 16],
	expected_generation: u64,
) -> Option<(Vec<CachedFileHeader>, usize, usize)> {
	if bytes.len() < BINARY_HEADER_LEN {
		return None;
	}
	let mut header_cur = Cursor::new(bytes.get(..BINARY_HEADER_LEN)?);
	if header_cur.read_exact::<4>()? != *BINARY_MAGIC {
		return None;
	}
	let version = u32::from_le_bytes(header_cur.read_exact::<4>()?);
	if version != BINARY_FORMAT_VERSION {
		return None;
	}
	let generation = u64::from_le_bytes(header_cur.read_exact::<8>()?);
	if generation != expected_generation {
		return None;
	}
	let key_hash = header_cur.read_exact::<16>()?;
	if key_hash != expected_project_key_hash {
		return None;
	}
	let body_offset = usize::try_from(u64::from_le_bytes(header_cur.read_exact::<8>()?)).ok()?;
	if body_offset < BINARY_HEADER_LEN || body_offset > bytes.len() {
		return None;
	}

	let mut cur = Cursor::new(bytes.get(BINARY_HEADER_LEN..body_offset)?);
	let count = usize::try_from(cur.read_varint()?).ok()?;
	let mut headers: Vec<CachedFileHeader> = Vec::with_capacity(count.min(65_536));
	let mut prev_modified_ms = 0u64;
	let mut prev_changed_ns = 0u64;
	let mut running_payload_offset = 0usize;

	for _ in 0..count {
		let prefix_len = usize::try_from(cur.read_varint()?).ok()?;
		let suffix = cur.read_str()?;
		let rel_key = if prefix_len == 0 {
			suffix.to_string()
		} else {
			let prev = headers.last()?.rel_key.as_str();
			let prefix = prev.get(..prefix_len)?;
			let mut key = String::with_capacity(prefix.len() + suffix.len());
			key.push_str(prefix);
			key.push_str(suffix);
			key
		};

		if headers
			.last()
			.is_some_and(|prev| rel_key.as_str() <= prev.rel_key.as_str())
		{
			return None;
		}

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

		let (payload_offset, payload_len) = if (flags & FLAG_HAS_ANY_PAYLOAD) != 0 {
			let len = usize::try_from(cur.read_varint()?).ok()?;
			let offset = running_payload_offset;
			running_payload_offset = running_payload_offset.checked_add(len)?;
			(offset, len)
		} else {
			(running_payload_offset, 0)
		};

		headers.push(CachedFileHeader {
			rel_key,
			fingerprint: FileFingerprint {
				size,
				modified_unix_ms,
				changed_unix_ns,
				content_hash,
			},
			flags,
			payload_offset,
			payload_len,
		});
	}

	if !cur.is_empty() || running_payload_offset > bytes.len() - body_offset {
		return None;
	}

	Some((headers, body_offset, running_payload_offset))
}

impl LoadedIndexCache {
	/// Decode Section 2's string pool and transformer pipeline pool once so
	/// payloads can be decoded either in full (100% cache hit) or selectively
	/// (partial/incremental reuse).
	pub(crate) fn decode_body(&self) -> Option<DecodedCacheBody<'_>> {
		let mut cur = Cursor::new(self.bin_bytes.get(self.body_offset..)?);

		let pool_len = usize::try_from(cur.read_varint()?).ok()?;
		let mut pool: Vec<&str> = Vec::with_capacity(pool_len.min(65_536));
		for _ in 0..pool_len {
			pool.push(cur.read_str()?);
		}

		let pipeline_count = usize::try_from(cur.read_varint()?).ok()?;
		let mut transformers: Vec<Vec<Transformer>> = Vec::with_capacity(pipeline_count.min(4096));
		for _ in 0..pipeline_count {
			let t_len = usize::try_from(cur.read_varint()?).ok()?;
			let mut pipeline = Vec::with_capacity(t_len.min(64));
			for _ in 0..t_len {
				let t_type = decode_transformer_type(cur.read_u8()?)?;
				let a_len = usize::try_from(cur.read_varint()?).ok()?;
				let mut args = Vec::with_capacity(a_len.min(16));
				for _ in 0..a_len {
					let arg = match cur.read_u8()? {
						0 => Argument::String(read_pooled_str(&mut cur, &pool)?.to_string()),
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
				pipeline.push(Transformer {
					r#type: t_type,
					args,
				});
			}
			transformers.push(pipeline);
		}

		let payloads = cur.remaining();
		if payloads.len() != self.total_payload_bytes {
			return None;
		}

		Some(DecodedCacheBody {
			pool,
			transformers,
			payloads,
		})
	}
}

enum ProviderTarget<'a> {
	Map(&'a mut HashMap<String, ProviderEntry>),
	Vec(&'a mut Vec<ProviderEntry>),
}

struct PayloadTarget<'a> {
	providers: ProviderTarget<'a>,
	consumers: &'a mut Vec<ConsumerEntry>,
	diagnostics: &'a mut Vec<ProjectDiagnostic>,
	filter_consumers_to_root: bool,
}

impl DecodedCacheBody<'_> {
	#[inline(never)]
	fn decode_file_payload(
		&self,
		header: &CachedFileHeader,
		root: &Path,
		target: &mut PayloadTarget<'_>,
	) -> Option<MdtResult<()>> {
		if header.payload_len == 0 {
			return Some(Ok(()));
		}

		let end = header.payload_offset.checked_add(header.payload_len)?;
		let mut cur = Cursor::new(self.payloads.get(header.payload_offset..end)?);
		let flags = header.flags;
		let has_prov = (flags & FLAG_HAS_PROVIDERS) != 0;
		let has_cons = (flags & FLAG_HAS_CONSUMERS) != 0;
		let has_diag = (flags & FLAG_HAS_DIAGNOSTICS) != 0;
		let mut file_path = Some(path_from_rel_key(root, &header.rel_key));

		if has_prov {
			let has_meta = (flags & FLAG_PROVIDER_META) != 0;
			let n = usize::try_from(cur.read_varint()?).ok()?;
			if let ProviderTarget::Vec(vec) = &mut target.providers {
				vec.reserve(n.min(4096));
			}
			let last_section = !has_cons && !has_diag;
			let mut prev = BlockCursor::default();
			for idx in 0..n {
				let content_str = read_pooled_str(&mut cur, &self.pool)?;
				let block = read_block(&mut cur, content_str, true, &mut prev, self)?;
				let (namespace, origin) = if has_meta {
					read_provider_meta(&mut cur, &self.pool)?
				} else {
					(None, TemplateOrigin::Local)
				};
				let file = take_or_clone_path(&mut file_path, last_section && idx + 1 == n)?;
				let entry = ProviderEntry {
					block,
					file,
					content: content_str.to_string(),
					namespace,
					origin,
				};
				match &mut target.providers {
					ProviderTarget::Map(map) => {
						if let Err(err) = insert_provider(map, root, entry) {
							return Some(Err(err));
						}
					}
					ProviderTarget::Vec(vec) => vec.push(entry),
				}
			}
		}

		if has_cons {
			let n = usize::try_from(cur.read_varint()?).ok()?;
			let include_consumers = !target.filter_consumers_to_root
				|| !Path::new(&header.rel_key).is_absolute()
				|| file_path.as_ref().is_some_and(|p| p.starts_with(root));
			if include_consumers {
				target.consumers.reserve(n.min(4096));
			}
			let last_section = !has_diag;
			let mut prev = BlockCursor::default();
			for idx in 0..n {
				let content_str = read_pooled_str(&mut cur, &self.pool)?;
				let block = read_block(&mut cur, content_str, false, &mut prev, self)?;
				if include_consumers {
					let file = take_or_clone_path(&mut file_path, last_section && idx + 1 == n)?;
					target.consumers.push(ConsumerEntry {
						block,
						file,
						content: content_str.to_string(),
					});
				}
			}
		}

		if has_diag {
			let n = usize::try_from(cur.read_varint()?).ok()?;
			target.diagnostics.reserve(n.min(4096));
			for idx in 0..n {
				let file = take_or_clone_path(&mut file_path, idx + 1 == n)?;
				target.diagnostics.push(read_diagnostic(&mut cur, file)?);
			}
		}

		if !cur.is_empty() {
			return None;
		}

		Some(Ok(()))
	}

	/// Decode all files on a 100% cache hit directly into a [`Project`] without
	/// constructing intermediate per-file entry vectors.
	pub(crate) fn decode_all_into_project(
		&self,
		headers: &[CachedFileHeader],
		root: &Path,
	) -> Option<MdtResult<Project>> {
		let mut providers: HashMap<String, ProviderEntry> = HashMap::new();
		let mut consumers: Vec<ConsumerEntry> = Vec::with_capacity(headers.len());
		let mut diagnostics: Vec<ProjectDiagnostic> = Vec::new();
		let mut target = PayloadTarget {
			providers: ProviderTarget::Map(&mut providers),
			consumers: &mut consumers,
			diagnostics: &mut diagnostics,
			filter_consumers_to_root: true,
		};

		for header in headers {
			if let Err(err) = self.decode_file_payload(header, root, &mut target)? {
				return Some(Err(err));
			}
		}

		Some(Ok(Project {
			providers,
			consumers,
			diagnostics,
		}))
	}

	/// Decode a single reused file's payload from Section 2 without touching
	/// any modified or deleted file entries.
	pub(crate) fn decode_entry_data(
		&self,
		header: &CachedFileHeader,
		root: &Path,
	) -> Option<CachedFileData> {
		let mut providers = Vec::new();
		let mut consumers = Vec::new();
		let mut diagnostics = Vec::new();
		let mut target = PayloadTarget {
			providers: ProviderTarget::Vec(&mut providers),
			consumers: &mut consumers,
			diagnostics: &mut diagnostics,
			filter_consumers_to_root: false,
		};

		self.decode_file_payload(header, root, &mut target)?.ok()?;

		Some(CachedFileData {
			providers,
			consumers,
			diagnostics,
		})
	}
}

#[inline]
fn take_or_clone_path(slot: &mut Option<PathBuf>, is_last: bool) -> Option<PathBuf> {
	if is_last {
		slot.take()
	} else {
		slot.clone()
	}
}

#[cold]
#[inline(never)]
fn read_provider_meta(
	cur: &mut Cursor<'_>,
	pool: &[&str],
) -> Option<(Option<String>, TemplateOrigin)> {
	let meta_byte = cur.read_u8()?;
	let origin = match meta_byte & 0b11 {
		0 => TemplateOrigin::Local,
		1 => TemplateOrigin::External,
		2 => TemplateOrigin::Remote,
		_ => return None,
	};
	let namespace = if (meta_byte & 4) != 0 {
		Some(read_pooled_str(cur, pool)?.to_string())
	} else {
		None
	};
	Some((namespace, origin))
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

const BLOCK_FLAG_INLINE: u8 = 1 << 0;
const BLOCK_FLAG_DEFAULT_OPEN_LEN: u8 = 1 << 1;
const BLOCK_FLAG_HAS_TRANSFORMERS: u8 = 1 << 2;
const BLOCK_FLAG_HAS_ARGUMENTS: u8 = 1 << 3;
const BLOCK_FLAG_SINGLE_LINE: u8 = 1 << 4;
const BLOCK_FLAG_CLOSE_MATCHES_CONTENT: u8 = 1 << 5;
const BLOCK_FLAG_BOTH_COL_ONE: u8 = 1 << 6;
const BLOCK_FLAG_DEFAULT_CLOSE_LEN: u8 = 1 << 7;
/// Byte length of the literal framing around `name` in standard opening and
/// closing mdt tags (12 bytes plus `name.len()`).
const DEFAULT_TAG_OVERHEAD: usize = 12;

#[inline(never)]
fn write_block<'a>(
	buf: &mut Vec<u8>,
	block: &'a Block,
	content: &str,
	is_provider: bool,
	prev: &mut BlockCursor,
	pools: &mut EncodePools<'a>,
) {
	let name_id = pools.strings.intern(&block.name);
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

	let single_line = open_single_line && close_single_line;
	let close_matches_content =
		block.closing.start.offset == block.opening.end.offset.saturating_add(content.len())
			&& block.closing.start.line
				== block
					.opening
					.end
					.line
					.saturating_add(memchr::memchr_iter(b'\n', content.as_bytes()).count());
	let both_col_one = block.opening.start.column == 1 && block.closing.start.column == 1;
	let default_tag_len = DEFAULT_TAG_OVERHEAD.saturating_add(block.name.len());
	let default_open_len = open_off_len == default_tag_len;
	let default_close_len = close_off_len == default_tag_len;

	debug_assert_eq!(block.r#type == BlockType::Provider, is_provider);
	let mut bflags = 0u8;
	if !is_provider && block.r#type == BlockType::Inline {
		bflags |= BLOCK_FLAG_INLINE;
	}
	if default_open_len {
		bflags |= BLOCK_FLAG_DEFAULT_OPEN_LEN;
	}
	if !block.transformers.is_empty() {
		bflags |= BLOCK_FLAG_HAS_TRANSFORMERS;
	}
	if !block.arguments.is_empty() {
		bflags |= BLOCK_FLAG_HAS_ARGUMENTS;
	}
	if single_line {
		bflags |= BLOCK_FLAG_SINGLE_LINE;
	}
	if close_matches_content {
		bflags |= BLOCK_FLAG_CLOSE_MATCHES_CONTENT;
	}
	if both_col_one {
		bflags |= BLOCK_FLAG_BOTH_COL_ONE;
	}
	if default_close_len {
		bflags |= BLOCK_FLAG_DEFAULT_CLOSE_LEN;
	}
	buf.push(bflags);

	// Opening start (delta-encoded relative to previous block's closing end).
	write_wrapping_delta(buf, prev.line, block.opening.start.line);
	write_wrapping_delta(buf, prev.offset, block.opening.start.offset);
	if !both_col_one {
		write_varint(buf, block.opening.start.column as u64);
	}

	// Opening end.
	if !default_open_len {
		write_varint(buf, open_off_len as u64);
	}
	if !single_line {
		write_wrapping_delta(buf, block.opening.start.line, block.opening.end.line);
		write_varint(buf, block.opening.end.column as u64);
	}

	// Closing start.
	if !both_col_one {
		write_varint(buf, block.closing.start.column as u64);
	}
	if !close_matches_content {
		write_wrapping_delta(buf, block.opening.end.line, block.closing.start.line);
		write_wrapping_delta(buf, block.opening.end.offset, block.closing.start.offset);
	}

	// Closing end.
	if !default_close_len {
		write_varint(buf, close_off_len as u64);
	}
	if !single_line {
		write_wrapping_delta(buf, block.closing.start.line, block.closing.end.line);
		write_varint(buf, block.closing.end.column as u64);
	}

	prev.line = block.closing.end.line;
	prev.offset = block.closing.end.offset;

	if !block.transformers.is_empty() {
		let pipeline_id = pools
			.transformers
			.intern(&block.transformers, &mut pools.strings);
		write_varint(buf, pipeline_id);
	}

	if !block.arguments.is_empty() {
		write_varint(buf, block.arguments.len() as u64);
		for arg in &block.arguments {
			let id = pools.strings.intern(arg);
			write_varint(buf, id);
		}
	}
}

#[inline(never)]
fn read_block(
	cur: &mut Cursor<'_>,
	content: &str,
	is_provider: bool,
	prev: &mut BlockCursor,
	body: &DecodedCacheBody<'_>,
) -> Option<Block> {
	let name = read_pooled_str(cur, &body.pool)?.to_string();
	let bflags = cur.read_u8()?;
	let r#type = if is_provider {
		if (bflags & BLOCK_FLAG_INLINE) != 0 {
			return None;
		}
		BlockType::Provider
	} else if (bflags & BLOCK_FLAG_INLINE) != 0 {
		BlockType::Inline
	} else {
		BlockType::Consumer
	};
	let default_open_len = (bflags & BLOCK_FLAG_DEFAULT_OPEN_LEN) != 0;
	let single_line = (bflags & BLOCK_FLAG_SINGLE_LINE) != 0;
	let close_matches_content = (bflags & BLOCK_FLAG_CLOSE_MATCHES_CONTENT) != 0;
	let both_col_one = (bflags & BLOCK_FLAG_BOTH_COL_ONE) != 0;
	let default_close_len = (bflags & BLOCK_FLAG_DEFAULT_CLOSE_LEN) != 0;
	let default_tag_len = DEFAULT_TAG_OVERHEAD.checked_add(name.len())?;

	let open_start_line = read_wrapping_delta(cur, prev.line)?;
	let open_start_off = read_wrapping_delta(cur, prev.offset)?;
	let open_start_col = if both_col_one {
		1
	} else {
		usize::try_from(cur.read_varint()?).ok()?
	};

	let open_off_len = if default_open_len {
		default_tag_len
	} else {
		usize::try_from(cur.read_varint()?).ok()?
	};
	let open_end_off = open_start_off.checked_add(open_off_len)?;
	let (open_end_line, open_end_col) = if single_line {
		(open_start_line, open_start_col.checked_add(open_off_len)?)
	} else {
		let line = read_wrapping_delta(cur, open_start_line)?;
		let col = usize::try_from(cur.read_varint()?).ok()?;
		(line, col)
	};

	let close_start_col = if both_col_one {
		1
	} else {
		usize::try_from(cur.read_varint()?).ok()?
	};
	let (close_start_line, close_start_off) = if close_matches_content {
		let newlines = memchr::memchr_iter(b'\n', content.as_bytes()).count();
		(
			open_end_line.checked_add(newlines)?,
			open_end_off.checked_add(content.len())?,
		)
	} else {
		let line = read_wrapping_delta(cur, open_end_line)?;
		let off = read_wrapping_delta(cur, open_end_off)?;
		(line, off)
	};

	let close_off_len = if default_close_len {
		default_tag_len
	} else {
		usize::try_from(cur.read_varint()?).ok()?
	};
	let close_end_off = close_start_off.checked_add(close_off_len)?;
	let (close_end_line, close_end_col) = if single_line {
		(
			close_start_line,
			close_start_col.checked_add(close_off_len)?,
		)
	} else {
		let line = read_wrapping_delta(cur, close_start_line)?;
		let col = usize::try_from(cur.read_varint()?).ok()?;
		(line, col)
	};

	prev.line = close_end_line;
	prev.offset = close_end_off;

	let opening = Position::from_points(
		Point::new(open_start_line, open_start_col, open_start_off),
		Point::new(open_end_line, open_end_col, open_end_off),
	);
	let closing = Position::from_points(
		Point::new(close_start_line, close_start_col, close_start_off),
		Point::new(close_end_line, close_end_col, close_end_off),
	);

	let transformers = if (bflags & BLOCK_FLAG_HAS_TRANSFORMERS) != 0 {
		let pipeline_id = usize::try_from(cur.read_varint()?).ok()?;
		body.transformers.get(pipeline_id)?.clone()
	} else {
		Vec::new()
	};

	let arguments = if (bflags & BLOCK_FLAG_HAS_ARGUMENTS) != 0 {
		let arg_len = usize::try_from(cur.read_varint()?).ok()?;
		let mut vec = Vec::with_capacity(arg_len.min(64));
		for _ in 0..arg_len {
			vec.push(read_pooled_str(cur, &body.pool)?.to_string());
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

#[cold]
#[inline(never)]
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

#[cold]
#[inline(never)]
fn read_diagnostic(cur: &mut Cursor<'_>, file: PathBuf) -> Option<ProjectDiagnostic> {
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
		file,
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
	fn remaining(&self) -> &'a [u8] {
		&self.bytes[self.pos..]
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

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn binary_v8_roundtrips_all_block_variants_and_flag_combinations() {
		let root = Path::new("/tmp/mdt-v8-test");
		let (key_hash, key_hex) = hash_project_key("v8-roundtrip-key");

		// 1. Standard provider with default open/close len, col 1, matching content + newlines.
		let plain_provider_content = "\n\nHello v8\n\n".to_string();
		let plain_provider = ProviderEntry {
			block: Block {
				name: "alpha".to_string(),
				r#type: BlockType::Provider,
				opening: Position::new(1, 1, 0, 1, 18, 17), // 12 + 5 = 17
				closing: Position::new(5, 1, 29, 5, 18, 46), // 17 + 12 = 29, line 1 + 4 = 5
				transformers: Vec::new(),
				arguments: Vec::new(),
			},
			file: root.join(".templates/a.t.md"),
			content: plain_provider_content,
			namespace: None,
			origin: TemplateOrigin::Local,
		};

		// 2. Provider with mutated content (same length as span, different newline count!) + meta.
		let mutated_provider = ProviderEntry {
			block: Block {
				name: "beta".to_string(),
				r#type: BlockType::Provider,
				opening: Position::new(10, 1, 130, 10, 17, 146), // gap 84 bytes (> 63, < 128)
				closing: Position::new(14, 1, 158, 14, 17, 174), // span 12 bytes, 4 lines
				transformers: Vec::new(),
				arguments: vec!["arg1".to_string()],
			},
			file: root.join(".templates/a.t.md"),
			// 12 bytes, 0 newlines -> must NOT elide close line.
			content: "123456789012".to_string(),
			namespace: Some("docs".to_string()),
			origin: TemplateOrigin::External,
		};

		// 3. Plain, inline, and source-indented multi-line consumers with transformers.
		let plain_consumer = ConsumerEntry {
			block: Block {
				name: "alpha".to_string(),
				r#type: BlockType::Consumer,
				opening: Position::new(2, 1, 80, 2, 18, 97),
				closing: Position::new(4, 1, 107, 4, 18, 124),
				transformers: Vec::new(),
				arguments: Vec::new(),
			},
			file: root.join("src/lib.rs"),
			content: "\nHello v8\n".to_string(),
		};
		let inline_consumer = ConsumerEntry {
			block: Block {
				name: "inlineTag".to_string(),
				r#type: BlockType::Inline,
				opening: Position::new(6, 5, 140, 6, 26, 161), // 12 + 9 = 21
				closing: Position::new(6, 30, 165, 6, 51, 186),
				transformers: Vec::new(),
				arguments: Vec::new(),
			},
			file: root.join("src/lib.rs"),
			content: "body".to_string(),
		};
		let complex_consumer = ConsumerEntry {
			block: Block {
				name: "docs.beta".to_string(),
				r#type: BlockType::Consumer,
				opening: Position::new(10, 5, 220, 11, 10, 260), // multi-line opening tag
				closing: Position::new(15, 5, 290, 15, 26, 311),
				transformers: vec![Transformer {
					r#type: TransformerType::LinePrefix,
					args: vec![
						Argument::String("//! ".to_string()),
						Argument::Boolean(true),
					],
				}],
				arguments: vec!["x".to_string(), "y".to_string()],
			},
			file: root.join("src/lib.rs"),
			content: "custom content".to_string(),
		};

		let entries = vec![
			CachedFileEntry {
				rel_key: ".templates/a.t.md".to_string(),
				fingerprint: FileFingerprint {
					size: 200,
					modified_unix_ms: 1_700_000_000_000,
					changed_unix_ns: 1_700_000_000_000_000_000,
					content_hash: Some(0xdead_beef),
				},
				data: CachedFileData {
					providers: vec![plain_provider.clone(), mutated_provider.clone()],
					consumers: Vec::new(),
					diagnostics: Vec::new(),
				},
			},
			CachedFileEntry {
				rel_key: "src/lib.rs".to_string(),
				fingerprint: FileFingerprint {
					size: 400,
					modified_unix_ms: 1_700_000_000_500,
					changed_unix_ns: 1_700_000_000_500_000_000,
					content_hash: None,
				},
				data: CachedFileData {
					providers: Vec::new(),
					consumers: vec![
						plain_consumer.clone(),
						inline_consumer.clone(),
						complex_consumer.clone(),
					],
					diagnostics: vec![ProjectDiagnostic {
						file: root.join("src/lib.rs"),
						kind: DiagnosticKind::UnclosedBlock {
							name: "oops".to_string(),
						},
						line: 20,
						column: 3,
					}],
				},
			},
		];

		let bin_bytes = encode_binary_index(key_hash, 7, &entries);
		let (headers, body_offset, total_payload_bytes) =
			decode_binary_headers(&bin_bytes, key_hash, 7)
				.unwrap_or_else(|| panic!("expected valid v8 binary headers"));
		assert_eq!(headers.len(), 2);

		let loaded = LoadedIndexCache {
			manifest: CacheManifest {
				schema_version: CACHE_SCHEMA_VERSION,
				project_key: key_hex,
				generation: 7,
				telemetry: CacheTelemetry::default(),
				clean_check_sig: None,
			},
			headers,
			bin_bytes,
			body_offset,
			total_payload_bytes,
		};
		let body = loaded
			.decode_body()
			.unwrap_or_else(|| panic!("expected valid v8 body"));

		// Verify decode_entry_data (incremental reuse path).
		let decoded_tmpl = body
			.decode_entry_data(&loaded.headers[0], root)
			.unwrap_or_else(|| panic!("decode template entry"));
		assert_eq!(decoded_tmpl.providers.len(), 2);
		assert_eq!(decoded_tmpl.providers[0].block, plain_provider.block);
		assert_eq!(decoded_tmpl.providers[0].content, plain_provider.content);
		assert_eq!(decoded_tmpl.providers[0].namespace, None);
		assert_eq!(decoded_tmpl.providers[0].origin, TemplateOrigin::Local);
		assert_eq!(decoded_tmpl.providers[1].block, mutated_provider.block);
		assert_eq!(decoded_tmpl.providers[1].content, mutated_provider.content);
		assert_eq!(
			decoded_tmpl.providers[1].namespace.as_deref(),
			Some("docs")
		);
		assert_eq!(decoded_tmpl.providers[1].origin, TemplateOrigin::External);

		let decoded_src = body
			.decode_entry_data(&loaded.headers[1], root)
			.unwrap_or_else(|| panic!("decode src entry"));
		assert_eq!(decoded_src.consumers.len(), 3);
		assert_eq!(decoded_src.consumers[0].block, plain_consumer.block);
		assert_eq!(decoded_src.consumers[1].block, inline_consumer.block);
		assert_eq!(decoded_src.consumers[1].block.r#type, BlockType::Inline);
		assert_eq!(decoded_src.consumers[2].block, complex_consumer.block);
		assert_eq!(decoded_src.diagnostics.len(), 1);
		assert_eq!(decoded_src.diagnostics[0].line, 20);

		// Verify decode_all_into_project (full cache hit path).
		let project = body
			.decode_all_into_project(&loaded.headers, root)
			.unwrap_or_else(|| panic!("decode_all_into_project returned None"))
			.unwrap_or_else(|err| panic!("decode_all_into_project failed: {err}"));
		assert_eq!(project.providers.len(), 2);
		assert_eq!(project.providers["alpha"].block, plain_provider.block);
		assert_eq!(project.providers["docs.beta"].block, mutated_provider.block);
		assert_eq!(project.consumers.len(), 3);
		assert_eq!(project.consumers[0].block, plain_consumer.block);
		assert_eq!(project.consumers[1].block, inline_consumer.block);
		assert_eq!(project.consumers[2].block, complex_consumer.block);
		assert_eq!(project.diagnostics.len(), 1);

		// Single plain consumer file payload: 1 byte count + 5 bytes block = 6 bytes.
		let single = vec![CachedFileEntry {
			rel_key: "README.md".to_string(),
			fingerprint: FileFingerprint {
				size: 124,
				modified_unix_ms: 1_700_000_000_000,
				changed_unix_ns: 1_700_000_000_000_000_000,
				content_hash: None,
			},
			data: CachedFileData {
				providers: Vec::new(),
				consumers: vec![plain_consumer],
				diagnostics: Vec::new(),
			},
		}];
		let compact_bin = encode_binary_index(key_hash, 1, &single);
		let (compact_headers, _, compact_payload_bytes) =
			decode_binary_headers(&compact_bin, key_hash, 1)
				.unwrap_or_else(|| panic!("expected valid compact v8 headers"));
		assert_eq!(compact_headers.len(), 1);
		assert_eq!(compact_payload_bytes, 6);

		// Verify parse_json_bytes handles valid JSON and rejects invalid UTF-8 / JSON.
		assert!(parse_json_bytes(br#"{"ok":true}"#).is_some());
		assert!(parse_json_bytes(&[0xff, 0xfe]).is_none());
		assert!(parse_json_bytes(b"not-json").is_none());
	}
}
