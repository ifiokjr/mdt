//! The mdt agent skill, embedded so `mdt skill` works without the
//! `@m-d-t/skills` package installed and always matches this binary.
//!
//! The canonical files live in `packages/m-d-t__skills/skills/mdt/`. Cargo
//! only packages files inside the crate, so `mdt_cli/skill/` holds a copy
//! that the `skill` integration tests keep byte-identical to the canonical
//! files. After editing the skill, run `fix:skill` to refresh the copy.

use std::path::Path;
use std::path::PathBuf;

/// Directory name agents expect for this skill inside a skills directory.
pub(crate) const SKILL_DIR_NAME: &str = "mdt";

/// LZSS-compressed skill entrypoint (`SKILL.md`).
const SKILL_MD_LZSS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/skill.lzss"));

/// LZSS-compressed detailed reference (`REFERENCE.md`).
const REFERENCE_MD_LZSS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/reference.lzss"));

/// Every file in the skill, keyed by its file name.
const SKILL_FILES: [(&str, &[u8]); 2] = [
	("SKILL.md", SKILL_MD_LZSS),
	("REFERENCE.md", REFERENCE_MD_LZSS),
];

/// Decompress the embedded `SKILL.md` entrypoint.
pub(crate) fn skill_md() -> String {
	decompress_utf8(SKILL_MD_LZSS)
}

/// Decompress the embedded `REFERENCE.md` detailed reference.
pub(crate) fn reference_md() -> String {
	decompress_utf8(REFERENCE_MD_LZSS)
}

/// Write the skill to `<skills_dir>/mdt/`, replacing any previous copy of its
/// files, and return the paths that were written.
pub(crate) fn install(skills_dir: &Path) -> std::io::Result<Vec<PathBuf>> {
	let target = skills_dir.join(SKILL_DIR_NAME);
	std::fs::create_dir_all(&target)?;

	SKILL_FILES
		.iter()
		.map(|(name, compressed)| {
			let path = target.join(name);
			let contents = decompress_lzss(compressed);
			std::fs::write(&path, contents)?;
			Ok(path)
		})
		.collect()
}

fn decompress_utf8(data: &[u8]) -> String {
	String::from_utf8(decompress_lzss(data))
		.unwrap_or_else(|error| panic!("embedded skill markdown is not valid UTF-8: {error}"))
}

/// Decode an LZSS payload produced by `mdt_cli/build.rs`.
fn decompress_lzss(data: &[u8]) -> Vec<u8> {
	let expected_len = usize::try_from(u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
		.unwrap_or_else(|error| panic!("embedded skill length overflow: {error}"));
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
				let length = (b0 & 0x0F) + 3;
				let start = out.len() - distance;
				for offset in 0..length {
					let byte = out[start + offset];
					out.push(byte);
				}
			}
		}
	}

	out
}
