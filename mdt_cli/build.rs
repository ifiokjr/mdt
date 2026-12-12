//! Build script that compresses the embedded `skill/*.md` markdown files with
//! a compact LZSS encoder so they shrink `.rodata` by >50% while decompressing
//! byte-for-byte identically at runtime.

use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

const WINDOW_SIZE: usize = 4096;
const WINDOW_MASK: usize = WINDOW_SIZE - 1;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 18;
const HASH_BITS: usize = 12;
const HASH_SIZE: usize = 1 << HASH_BITS;
const MAX_CHAIN_STEPS: usize = 128;
const NO_POS: u32 = u32::MAX;

fn main() {
	println!("cargo:rerun-if-changed=build.rs");
	println!("cargo:rerun-if-changed=skill/SKILL.md");
	println!("cargo:rerun-if-changed=skill/REFERENCE.md");

	let manifest_dir = PathBuf::from(
		env::var_os("CARGO_MANIFEST_DIR")
			.unwrap_or_else(|| panic!("CARGO_MANIFEST_DIR is not set")),
	);
	let out_dir = PathBuf::from(
		env::var_os("OUT_DIR").unwrap_or_else(|| panic!("OUT_DIR is not set")),
	);

	let files = [
		("skill/SKILL.md", "skill.lzss"),
		("skill/REFERENCE.md", "reference.lzss"),
	];

	for (src_rel, dst_name) in files {
		compress_file(&manifest_dir.join(src_rel), &out_dir.join(dst_name));
	}
}

fn compress_file(src: &Path, dst: &Path) {
	let raw = fs::read(src).unwrap_or_else(|error| panic!("read {}: {error}", src.display()));
	let compressed = compress_lzss(&raw);

	// Verify lossless round-trip at build time.
	let restored = decompress_lzss(&compressed);
	assert_eq!(
		restored,
		raw,
		"LZSS round-trip mismatch for {}",
		src.display()
	);

	fs::write(dst, &compressed)
		.unwrap_or_else(|error| panic!("write {}: {error}", dst.display()));
}

#[inline]
fn hash3(a: u8, b: u8, c: u8) -> usize {
	let v = (u32::from(a) << 16) | (u32::from(b) << 8) | u32::from(c);
	((v.wrapping_mul(0x1E35_A7BD)) >> (32 - HASH_BITS)) as usize
}

#[inline]
fn insert_hash(input: &[u8], pos: usize, head: &mut [u32], prev: &mut [u32]) {
	if pos + MIN_MATCH <= input.len() {
		let h = hash3(input[pos], input[pos + 1], input[pos + 2]);
		prev[pos & WINDOW_MASK] = head[h];
		head[h] = pos as u32;
	}
}

fn find_best_match(input: &[u8], pos: usize, head: &[u32], prev: &[u32]) -> (usize, usize) {
	let remaining = input.len() - pos;
	if remaining < MIN_MATCH {
		return (0, 0);
	}

	let max_len = remaining.min(MAX_MATCH);
	let h = hash3(input[pos], input[pos + 1], input[pos + 2]);
	let mut cand = head[h];
	let mut best_len = MIN_MATCH - 1;
	let mut best_dist = 0usize;
	let mut steps = 0usize;

	while cand != NO_POS && steps < MAX_CHAIN_STEPS {
		let cand_pos = cand as usize;
		let dist = pos - cand_pos;
		if dist == 0 || dist > WINDOW_SIZE {
			break;
		}

		// Quick reject on the byte that would extend `best_len`.
		if input[cand_pos + best_len] == input[pos + best_len] {
			let mut len = 0usize;
			while len < max_len && input[cand_pos + len] == input[pos + len] {
				len += 1;
			}
			if len > best_len {
				best_len = len;
				best_dist = dist;
				if best_len == max_len {
					break;
				}
			}
		}

		let next_cand = prev[cand_pos & WINDOW_MASK];
		if next_cand >= cand {
			break;
		}
		cand = next_cand;
		steps += 1;
	}

	if best_len >= MIN_MATCH {
		(best_dist, best_len)
	} else {
		(0, 0)
	}
}

fn compress_lzss(input: &[u8]) -> Vec<u8> {
	let raw_len = u32::try_from(input.len())
		.unwrap_or_else(|error| panic!("input exceeds u32::MAX bytes: {error}"));
	let mut out = Vec::with_capacity(input.len() / 2 + 16);
	out.extend_from_slice(&raw_len.to_le_bytes());

	let mut head = vec![NO_POS; HASH_SIZE];
	let mut prev = vec![NO_POS; WINDOW_SIZE];

	let mut group_flags: u8 = 0;
	let mut group_count: u8 = 0;
	let mut group_buf = [0u8; 16];
	let mut group_len = 0usize;

	let flush = |out: &mut Vec<u8>, flags: &mut u8, count: &mut u8, buf: &[u8], len: &mut usize| {
		if *count > 0 {
			out.push(*flags);
			out.extend_from_slice(&buf[..*len]);
			*flags = 0;
			*count = 0;
			*len = 0;
		}
	};

	let mut pos = 0usize;
	while pos < input.len() {
		let (dist, len) = find_best_match(input, pos, &head, &prev);
		insert_hash(input, pos, &mut head, &mut prev);

		let use_match = if len >= MIN_MATCH {
			// Lazy match: if pos + 1 has a strictly longer match (by >= 2), emit
			// a literal here and take the better match on the next step.
			if len < MAX_MATCH && pos + 1 + MIN_MATCH <= input.len() {
				let (_, next_len) = find_best_match(input, pos + 1, &head, &prev);
				next_len <= len + 1
			} else {
				true
			}
		} else {
			false
		};

		if use_match {
			let d = dist - 1;
			let l = len - MIN_MATCH;
			group_flags |= 1 << group_count;
			group_buf[group_len] = (((d >> 8) as u8) << 4) | (l as u8);
			group_buf[group_len + 1] = (d & 0xFF) as u8;
			group_len += 2;
			group_count += 1;

			for offset in 1..len {
				insert_hash(input, pos + offset, &mut head, &mut prev);
			}
			pos += len;
		} else {
			group_buf[group_len] = input[pos];
			group_len += 1;
			group_count += 1;
			pos += 1;
		}

		if group_count == 8 {
			flush(
				&mut out,
				&mut group_flags,
				&mut group_count,
				&group_buf,
				&mut group_len,
			);
		}
	}

	flush(
		&mut out,
		&mut group_flags,
		&mut group_count,
		&group_buf,
		&mut group_len,
	);

	out
}

fn decompress_lzss(data: &[u8]) -> Vec<u8> {
	assert!(data.len() >= 4, "truncated LZSS header");
	let expected_len = usize::try_from(u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
		.unwrap_or_else(|error| panic!("LZSS length overflow: {error}"));
	let mut out = Vec::with_capacity(expected_len);
	let mut cursor = 4usize;

	while out.len() < expected_len {
		let flags = data[cursor];
		cursor += 1;

		for bit in 0..8u8 {
			if out.len() >= expected_len {
				break;
			}
			if (flags & (1 << bit)) == 0 {
				out.push(data[cursor]);
				cursor += 1;
			} else {
				let b0 = usize::from(data[cursor]);
				let b1 = usize::from(data[cursor + 1]);
				cursor += 2;
				let distance = (((b0 >> 4) << 8) | b1) + 1;
				let length = (b0 & 0x0F) + MIN_MATCH;
				let start = out.len() - distance;
				for offset in 0..length {
					let byte = out[start + offset];
					out.push(byte);
				}
			}
		}
	}

	assert_eq!(out.len(), expected_len, "LZSS decompressed length mismatch");
	assert_eq!(cursor, data.len(), "LZSS trailing compressed bytes");
	out
}
