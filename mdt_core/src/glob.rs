//! Zero-regex glob and `.gitignore` matcher replacing `globset` and `ignore`.
//!
//! Supports full glob syntax (`*`, `?`, `**`, `[abc]`/`[!abc]`/`[^abc]`/`[a-z]`,
//! `{a,b}` nested alternations, and `\x` escapes) as well as Git's `.gitignore`
//! precedence, negation (`!`), directory-only markers (trailing `/`), and
//! anchoring rules — with zero regex compilation overhead and guaranteed
//! polynomial matching time (no exponential backtracking).

use std::borrow::Cow;
use std::fmt;
use std::path::Path;
use std::path::PathBuf;

/// Error returned when a glob or `.gitignore` pattern has invalid syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobError {
	message: Cow<'static, str>,
}

impl GlobError {
	const fn static_msg(message: &'static str) -> Self {
		Self {
			message: Cow::Borrowed(message),
		}
	}

	fn owned_msg(message: String) -> Self {
		Self {
			message: Cow::Owned(message),
		}
	}
}

impl fmt::Display for GlobError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.message)
	}
}

impl std::error::Error for GlobError {}

/// A single compiled glob pattern.
#[derive(Debug, Clone)]
pub struct Glob {
	matcher: GlobMatcher,
}

impl Glob {
	/// Compile a glob pattern matching `globset::Glob::new` semantics
	/// (`literal_separator = false`, where `**/` matches zero or more
	/// directories and `*`/`?` match any character).
	pub fn new(pattern: &str) -> Result<Self, GlobError> {
		let matcher = GlobMatcher::compile(pattern, false)?;
		Ok(Self { matcher })
	}

	/// Compile a glob pattern with `literal_separator = true` (as in
	/// `.gitignore`, where `*` and `?` do not cross `/`).
	pub(crate) fn new_literal_separator(pattern: &str) -> Result<Self, GlobError> {
		let matcher = GlobMatcher::compile(pattern, true)?;
		Ok(Self { matcher })
	}

	/// Convert this glob into its compiled matcher.
	#[must_use]
	pub fn compile_matcher(&self) -> GlobMatcher {
		self.matcher.clone()
	}

	/// Consume this glob and return its compiled matcher without cloning.
	#[must_use]
	pub fn into_matcher(self) -> GlobMatcher {
		self.matcher
	}
}

/// Compiled fast glob matcher.
#[derive(Debug, Clone)]
pub struct GlobMatcher {
	branches: GlobBranches,
}

/// Single-branch inline storage avoids an extra heap allocation for the
/// overwhelming majority of globs that contain no brace alternations.
#[derive(Debug, Clone)]
enum GlobBranches {
	Single(CompiledBranch),
	Many(Box<[CompiledBranch]>),
}

/// Matching constraint on the middle span of a [`CompiledBranch::PrefixStarSuffix`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MiddleMode {
	/// Any bytes allowed (from `**`, `/**/`, or `*` with `literal_separator = false`).
	Any,
	/// Middle span must contain no `/` (from `*` with `literal_separator = true`).
	NoSlash,
	/// Middle span must be empty or end with `/` (from `/**/` followed directly by a literal).
	EmptyOrTrailingSlash,
}

/// Per-branch compiled representation so brace alternations like `**/*.{md,rs,ts}`
/// get zero-allocation fast-path matching on every branch.
#[derive(Debug, Clone)]
enum CompiledBranch {
	/// Exact path match (`foo/bar.md`).
	Exact(Box<str>),
	/// Matches any path ending with `suffix` (`**/*.md`, `*.md` with `literal_separator = false`).
	Suffix(Box<str>),
	/// Matches any path ending with `suffix` and containing no `/` before it
	/// (`*.md` with `literal_separator = true`).
	BasenameSuffix(Box<str>),
	/// Matches any path starting with `prefix` (`docs/**`, `dir/*` with `literal_separator = false`).
	Prefix(Box<str>),
	/// Matches any path starting with `prefix` and containing no `/` after it
	/// (`foo*`, `.env.*`, `dir/*` with `literal_separator = true`).
	BasenamePrefix(Box<str>),
	/// Matches `path == s` or `path` ending with `/s` (`**/foo.md`, `**/dist`).
	DirSuffix(Box<str>),
	/// Matches any path containing `needle` (`*foo*`); when `forbid_sep` is true,
	/// also requires that `path` contains no `/`.
	Substring { needle: Box<str>, forbid_sep: bool },
	/// Matches `prefix + middle + suffix`, stored concatenated in `text` and split
	/// at `prefix_len` (`docs/**/*.md`, `src/**/*.rs`, `dir/*.md`, `docs/**/foo.md`).
	PrefixStarSuffix {
		text: Box<str>,
		prefix_len: u32,
		mode: MiddleMode,
	},
	/// General Thompson NFA fallback, allocated only when no fast path applies.
	Nfa(Box<CompiledNfa>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CharClass {
	negated: bool,
	ranges: Box<[(char, char)]>,
}

impl CharClass {
	#[inline]
	fn matches(&self, c: char) -> bool {
		let in_range = self.ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&c));
		in_range != self.negated
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
	/// Coalesced run of one or more literal characters.
	Literals(Box<str>),
	AnyChar,
	/// Single `*` (respects `literal_separator`).
	Star,
	/// `**` crossing path separators.
	DoubleStar,
	/// `**/` matching empty prefix OR `anything/`.
	DoubleStarSlash,
	/// `/**` matching `/` followed by zero or more characters.
	SlashDoubleStar,
	/// `/**/` matching `/` OR `/anything/`.
	SlashDoubleStarSlash,
	/// Character class `[...]`.
	Class(Box<CharClass>),
}

/// Compact Thompson NFA state.
#[derive(Debug, Clone)]
enum NfaState {
	/// Match a single exact character (`i -> i + 1`).
	Char(char),
	/// Match any single character (except `/` when `literal_separator` is true) (`i -> i + 1`).
	AnyChar,
	/// Match a character class (except `/` when `literal_separator` is true) (`i -> i + 1`).
	Class(Box<CharClass>),
	/// `*`: epsilon `i -> i + 1`; on non-`/` (or any char if `!literal_separator`) `i -> i`.
	Star,
	/// `**`: epsilon `i -> i + 1`; on any char `i -> i`.
	DoubleStar,
	/// Entry state of `**/`: epsilon `i -> i + 2`; on any char `i -> i + 1`,
	/// and additionally on `/` `i -> i + 2`.
	DoubleStarSlashEntry,
	/// Loop state of `**/`: on any char `i -> i`, and additionally on `/` `i -> i + 1`.
	DoubleStarSlashLoop,
}

#[derive(Debug, Clone)]
struct CompiledNfa {
	/// Required literal prefix stripped before running the NFA.
	prefix: Box<str>,
	/// Required literal suffix stripped before running the NFA.
	suffix: Box<str>,
	/// Flat NFA states; state `states.len()` is the accepting state.
	states: Box<[NfaState]>,
	/// Bitmask of states with epsilon transition `i -> i + 1` (valid when `states.len() <= 63`).
	eps1_mask: u64,
	/// Bitmask of states with epsilon transition `i -> i + 2` (valid when `states.len() <= 63`).
	eps2_mask: u64,
	literal_separator: bool,
}

impl GlobMatcher {
	fn compile(pattern: &str, literal_separator: bool) -> Result<Self, GlobError> {
		if memchr::memchr2(b'{', b'}', pattern.as_bytes()).is_none() {
			let branch = compile_branch(pattern, literal_separator)?;
			return Ok(Self {
				branches: GlobBranches::Single(branch),
			});
		}

		let expanded = expand_braces(pattern)?;
		if expanded.len() == 1 {
			let branch = compile_branch(&expanded[0], literal_separator)?;
			return Ok(Self {
				branches: GlobBranches::Single(branch),
			});
		}

		let mut branches = Vec::with_capacity(expanded.len());
		for alt in &expanded {
			branches.push(compile_branch(alt, literal_separator)?);
		}
		Ok(Self {
			branches: GlobBranches::Many(branches.into_boxed_slice()),
		})
	}

	/// Test whether a forward-slash-normalized relative path string matches.
	#[must_use]
	pub fn is_match_str(&self, path: &str) -> bool {
		match &self.branches {
			GlobBranches::Single(branch) => branch.is_match(path),
			GlobBranches::Many(branches) => branches.iter().any(|b| b.is_match(path)),
		}
	}

	/// Test whether a [`Path`] matches this glob.
	#[must_use]
	pub fn is_match(&self, path: impl AsRef<Path>) -> bool {
		let path = path.as_ref();
		let cow = normalize_path_cow(path);
		self.is_match_str(&cow)
	}
}

impl CompiledBranch {
	#[inline]
	fn is_match(&self, path: &str) -> bool {
		match self {
			Self::Exact(lit) => path == &**lit,
			Self::Suffix(suffix) => path.ends_with(&**suffix),
			Self::BasenameSuffix(suffix) => {
				path.strip_suffix(&**suffix)
					.is_some_and(|prefix| memchr::memchr(b'/', prefix.as_bytes()).is_none())
			}
			Self::Prefix(prefix) => path.starts_with(&**prefix),
			Self::BasenamePrefix(prefix) => {
				path.strip_prefix(&**prefix)
					.is_some_and(|rest| memchr::memchr(b'/', rest.as_bytes()).is_none())
			}
			Self::DirSuffix(suffix) => {
				path.strip_suffix(&**suffix)
					.is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
			}
			Self::Substring { needle, forbid_sep } => {
				if *forbid_sep && memchr::memchr(b'/', path.as_bytes()).is_some() {
					return false;
				}
				contains_bytes(path.as_bytes(), needle.as_bytes())
			}
			Self::PrefixStarSuffix {
				text,
				prefix_len,
				mode,
			} => {
				let split = *prefix_len as usize;
				let prefix = &text[..split];
				let suffix = &text[split..];
				if path.len() < text.len() || !path.starts_with(prefix) || !path.ends_with(suffix) {
					return false;
				}
				let middle = &path[split..path.len() - suffix.len()];
				match mode {
					MiddleMode::Any => true,
					MiddleMode::NoSlash => memchr::memchr(b'/', middle.as_bytes()).is_none(),
					MiddleMode::EmptyOrTrailingSlash => middle.is_empty() || middle.ends_with('/'),
				}
			}
			Self::Nfa(nfa) => nfa.is_match(path),
		}
	}
}

#[inline]
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
	let Some((&first, rest)) = needle.split_first() else {
		return true;
	};
	let Some(max_start) = haystack.len().checked_sub(needle.len()) else {
		return false;
	};
	let search_end = max_start + 1;
	let mut pos = 0;
	while let Some(rel) = memchr::memchr(first, &haystack[pos..search_end]) {
		let start = pos + rel;
		if &haystack[start + 1..start + needle.len()] == rest {
			return true;
		}
		pos = start + 1;
	}
	false
}

fn compile_branch(pattern: &str, literal_separator: bool) -> Result<CompiledBranch, GlobError> {
	let tokens = parse_tokens(pattern)?;
	Ok(detect_branch(tokens, literal_separator))
}

fn make_prefix_star_suffix(
	prefix: &str,
	add_slash: bool,
	suffix: &str,
	mode: MiddleMode,
) -> Option<CompiledBranch> {
	let extra = usize::from(add_slash);
	let prefix_len = u32::try_from(prefix.len().checked_add(extra)?).ok()?;
	let mut text = String::with_capacity(prefix.len() + extra + suffix.len());
	text.push_str(prefix);
	if add_slash {
		text.push('/');
	}
	text.push_str(suffix);
	Some(CompiledBranch::PrefixStarSuffix {
		text: text.into_boxed_str(),
		prefix_len,
		mode,
	})
}

fn detect_branch(mut tokens: Vec<Token>, literal_separator: bool) -> CompiledBranch {
	match tokens.as_mut_slice() {
		// Pure literals (including empty pattern `""`).
		[] => return CompiledBranch::Exact(Box::from("")),
		[Token::Literals(lit)] => return CompiledBranch::Exact(std::mem::take(lit)),

		// Universal wildcards (`**`, `*`, `**/*`).
		[Token::DoubleStar] | [Token::DoubleStarSlash, Token::Star] => {
			return CompiledBranch::Suffix(Box::from(""));
		}
		[Token::Star] => {
			return if literal_separator {
				CompiledBranch::BasenameSuffix(Box::from(""))
			} else {
				CompiledBranch::Suffix(Box::from(""))
			};
		}

		// Suffix patterns (`**suffix`, `*.ext`, `**/*.ext`).
		[Token::DoubleStar, Token::Literals(suffix)]
		| [Token::DoubleStarSlash, Token::Star, Token::Literals(suffix)] => {
			return CompiledBranch::Suffix(std::mem::take(suffix));
		}
		[Token::Star, Token::Literals(suffix)] => {
			let suffix = std::mem::take(suffix);
			return if literal_separator {
				CompiledBranch::BasenameSuffix(suffix)
			} else {
				CompiledBranch::Suffix(suffix)
			};
		}

		// Directory-boundary suffix patterns (`**/`, `**/foo.md`, `**/dist`).
		[Token::DoubleStarSlash] => {
			return CompiledBranch::DirSuffix(Box::from(""));
		}
		[Token::DoubleStarSlash, Token::Literals(suffix)] => {
			return CompiledBranch::DirSuffix(std::mem::take(suffix));
		}

		// Prefix patterns (`/**`, `/**/*`, `dir/**`, `dir/**/*`, `prefix**`, `foo*`, `dir/*`).
		[Token::SlashDoubleStar] | [Token::SlashDoubleStarSlash, Token::Star] => {
			return CompiledBranch::Prefix(Box::from("/"));
		}
		[Token::Literals(prefix), Token::SlashDoubleStar]
		| [
			Token::Literals(prefix),
			Token::SlashDoubleStarSlash,
			Token::Star,
		] => {
			let mut with_slash = String::with_capacity(prefix.len() + 1);
			with_slash.push_str(prefix);
			with_slash.push('/');
			return CompiledBranch::Prefix(with_slash.into_boxed_str());
		}
		[Token::Literals(prefix), Token::DoubleStar] => {
			return CompiledBranch::Prefix(std::mem::take(prefix));
		}
		[Token::Literals(prefix), Token::Star] => {
			let prefix = std::mem::take(prefix);
			return if literal_separator {
				CompiledBranch::BasenamePrefix(prefix)
			} else {
				CompiledBranch::Prefix(prefix)
			};
		}

		// Substring patterns (`*foo*`, `**foo**`, `**/*foo*`).
		[Token::DoubleStar, Token::Literals(sub), Token::DoubleStar] => {
			return CompiledBranch::Substring {
				needle: std::mem::take(sub),
				forbid_sep: false,
			};
		}
		[Token::Star, Token::Literals(sub), Token::Star] => {
			if !literal_separator {
				return CompiledBranch::Substring {
					needle: std::mem::take(sub),
					forbid_sep: false,
				};
			}
			if !sub.contains('/') {
				return CompiledBranch::Substring {
					needle: std::mem::take(sub),
					forbid_sep: true,
				};
			}
		}
		[
			Token::DoubleStarSlash,
			Token::Star,
			Token::Literals(sub),
			Token::Star,
		] => {
			if !literal_separator {
				return CompiledBranch::Substring {
					needle: std::mem::take(sub),
					forbid_sep: false,
				};
			}
		}

		// Prefix + wildcard + suffix (`dir/*.md`, `docs/**/*.md`, `docs/**/foo.md`, `a**b`).
		[
			Token::Literals(prefix),
			Token::Star,
			Token::Literals(suffix),
		] => {
			let mode = if literal_separator {
				MiddleMode::NoSlash
			} else {
				MiddleMode::Any
			};
			if let Some(branch) = make_prefix_star_suffix(prefix, false, suffix, mode) {
				return branch;
			}
		}
		[
			Token::Literals(prefix),
			Token::DoubleStar,
			Token::Literals(suffix),
		] => {
			if let Some(branch) = make_prefix_star_suffix(prefix, false, suffix, MiddleMode::Any) {
				return branch;
			}
		}
		[
			Token::Literals(prefix),
			Token::SlashDoubleStarSlash,
			Token::Star,
			Token::Literals(suffix),
		] => {
			if let Some(branch) = make_prefix_star_suffix(prefix, true, suffix, MiddleMode::Any) {
				return branch;
			}
		}
		[
			Token::Literals(prefix),
			Token::SlashDoubleStarSlash,
			Token::Literals(suffix),
		] => {
			if let Some(branch) =
				make_prefix_star_suffix(prefix, true, suffix, MiddleMode::EmptyOrTrailingSlash)
			{
				return branch;
			}
		}
		[Token::Literals(prefix), Token::SlashDoubleStarSlash] => {
			if let Some(branch) =
				make_prefix_star_suffix(prefix, true, "", MiddleMode::EmptyOrTrailingSlash)
			{
				return branch;
			}
		}
		[Token::SlashDoubleStarSlash] => {
			if let Some(branch) =
				make_prefix_star_suffix("/", false, "", MiddleMode::EmptyOrTrailingSlash)
			{
				return branch;
			}
		}
		[Token::SlashDoubleStarSlash, Token::Literals(suffix)] => {
			if let Some(branch) =
				make_prefix_star_suffix("/", false, suffix, MiddleMode::EmptyOrTrailingSlash)
			{
				return branch;
			}
		}
		[
			Token::SlashDoubleStarSlash,
			Token::Star,
			Token::Literals(suffix),
		] => {
			if let Some(branch) = make_prefix_star_suffix("/", false, suffix, MiddleMode::Any) {
				return branch;
			}
		}

		_ => {}
	}

	CompiledBranch::Nfa(Box::new(CompiledNfa::from_tokens(
		tokens,
		literal_separator,
	)))
}

/// Expand `{a,b,c}` brace alternations with validation of unmatched braces.
fn expand_braces(pattern: &str) -> Result<Vec<String>, GlobError> {
	const MAX_EXPANSIONS: usize = 256;

	let chars: Vec<char> = pattern.chars().collect();
	let mut idx = 0;
	let results = expand_braces_inner(&chars, &mut idx, false, MAX_EXPANSIONS)?;
	if idx != chars.len() {
		return Err(GlobError::static_msg("unmatched '}' in glob pattern"));
	}
	Ok(results)
}

fn expand_braces_inner(
	chars: &[char],
	idx: &mut usize,
	stop_at_brace_or_comma: bool,
	limit: usize,
) -> Result<Vec<String>, GlobError> {
	let mut acc = vec![String::new()];
	let mut in_class = false;

	while *idx < chars.len() {
		let ch = chars[*idx];
		if ch == '\\' {
			// Preserve escape sequence verbatim for `parse_tokens`.
			for s in &mut acc {
				s.push('\\');
			}
			*idx += 1;
			if *idx < chars.len() {
				let escaped = chars[*idx];
				for s in &mut acc {
					s.push(escaped);
				}
				*idx += 1;
			}
			continue;
		}

		if in_class {
			if ch == ']' {
				in_class = false;
			}
			for s in &mut acc {
				s.push(ch);
			}
			*idx += 1;
			continue;
		}

		if ch == '[' {
			in_class = true;
			for s in &mut acc {
				s.push(ch);
			}
			*idx += 1;
			// Handle `[!...]` or `[]...]` where `]` immediately after `[` is literal.
			if *idx < chars.len() && (chars[*idx] == '!' || chars[*idx] == '^') {
				let bang = chars[*idx];
				for s in &mut acc {
					s.push(bang);
				}
				*idx += 1;
			}
			if *idx < chars.len() && chars[*idx] == ']' {
				for s in &mut acc {
					s.push(']');
				}
				*idx += 1;
			}
			continue;
		}

		if stop_at_brace_or_comma && (ch == ',' || ch == '}') {
			break;
		}

		if ch == '}' {
			return Err(GlobError::static_msg("unmatched '}' in glob pattern"));
		}

		if ch == '{' {
			*idx += 1;
			let mut alternatives = Vec::new();
			loop {
				let branch = expand_braces_inner(chars, idx, true, limit)?;
				alternatives.extend(branch);
				if *idx >= chars.len() {
					return Err(GlobError::static_msg("unclosed '{' in glob pattern"));
				}
				match chars[*idx] {
					',' => {
						*idx += 1;
					}
					'}' => {
						*idx += 1;
						break;
					}
					_ => return Err(GlobError::static_msg("unexpected character in brace group")),
				}
			}

			if acc.len().saturating_mul(alternatives.len()) > limit {
				return Err(GlobError::static_msg("brace expansion exceeds limit"));
			}

			let mut next = Vec::with_capacity(acc.len() * alternatives.len());
			for prefix in &acc {
				for alt in &alternatives {
					let mut combined = String::with_capacity(prefix.len() + alt.len());
					combined.push_str(prefix);
					combined.push_str(alt);
					next.push(combined);
				}
			}
			acc = next;
			continue;
		}

		for s in &mut acc {
			s.push(ch);
		}
		*idx += 1;
	}

	Ok(acc)
}

#[inline]
fn next_char(s: &str, byte_idx: usize) -> Option<(char, usize)> {
	let ch = s.get(byte_idx..)?.chars().next()?;
	Some((ch, byte_idx + ch.len_utf8()))
}

#[inline]
fn flush_literals(lit_buf: &mut String, tokens: &mut Vec<Token>) {
	if !lit_buf.is_empty() {
		tokens.push(Token::Literals(std::mem::take(lit_buf).into_boxed_str()));
	}
}

fn parse_tokens(pattern: &str) -> Result<Vec<Token>, GlobError> {
	let bytes = pattern.as_bytes();
	let mut tokens = Vec::new();
	let mut lit_buf = String::new();
	let mut i = 0usize;

	while i < bytes.len() {
		match bytes[i] {
			b'\\' => {
				i += 1;
				let Some((escaped, next)) = next_char(pattern, i) else {
					return Err(GlobError::static_msg("trailing backslash in glob pattern"));
				};
				lit_buf.push(escaped);
				i = next;
			}
			b'?' => {
				flush_literals(&mut lit_buf, &mut tokens);
				tokens.push(Token::AnyChar);
				i += 1;
			}
			b'*' => {
				if i + 1 < bytes.len() && bytes[i + 1] == b'*' {
					// Collapse consecutive `*` runs (`***` -> `**`).
					let mut end = i + 2;
					while end < bytes.len() && bytes[end] == b'*' {
						end += 1;
					}
					let preceded_by_slash = lit_buf.ends_with('/');
					let followed_by_slash = end < bytes.len() && bytes[end] == b'/';
					let at_start = tokens.is_empty() && lit_buf.is_empty();

					if preceded_by_slash && followed_by_slash {
						lit_buf.pop();
						flush_literals(&mut lit_buf, &mut tokens);
						tokens.push(Token::SlashDoubleStarSlash);
						i = end + 1;
					} else if preceded_by_slash && end == bytes.len() {
						lit_buf.pop();
						flush_literals(&mut lit_buf, &mut tokens);
						tokens.push(Token::SlashDoubleStar);
						i = end;
					} else if at_start && followed_by_slash {
						tokens.push(Token::DoubleStarSlash);
						i = end + 1;
					} else {
						flush_literals(&mut lit_buf, &mut tokens);
						tokens.push(Token::DoubleStar);
						i = end;
					}
				} else {
					flush_literals(&mut lit_buf, &mut tokens);
					if tokens.last() != Some(&Token::Star) {
						tokens.push(Token::Star);
					}
					i += 1;
				}
			}
			b'[' => {
				flush_literals(&mut lit_buf, &mut tokens);
				let (class, next_i) = parse_char_class(pattern, i)?;
				tokens.push(Token::Class(Box::new(class)));
				i = next_i;
			}
			b if b.is_ascii() => {
				lit_buf.push(b as char);
				i += 1;
			}
			_ => {
				let Some((ch, next)) = next_char(pattern, i) else {
					break;
				};
				lit_buf.push(ch);
				i = next;
			}
		}
	}

	flush_literals(&mut lit_buf, &mut tokens);
	Ok(tokens)
}

fn parse_class_char(pattern: &str, i: &mut usize) -> Result<char, GlobError> {
	let bytes = pattern.as_bytes();
	if *i < bytes.len() && bytes[*i] == b'\\' {
		*i += 1;
	}
	let Some((ch, next)) = next_char(pattern, *i) else {
		return Err(GlobError::static_msg(
			"unclosed character class '[' in glob pattern",
		));
	};
	*i = next;
	Ok(ch)
}

fn parse_char_class(pattern: &str, start: usize) -> Result<(CharClass, usize), GlobError> {
	let bytes = pattern.as_bytes();
	let mut i = start + 1;
	if i >= bytes.len() {
		return Err(GlobError::static_msg(
			"unclosed character class '[' in glob pattern",
		));
	}

	let negated = if bytes[i] == b'!' || bytes[i] == b'^' {
		i += 1;
		true
	} else {
		false
	};

	let mut ranges = Vec::new();
	let mut first = true;

	while i < bytes.len() {
		if bytes[i] == b']' && !first {
			return Ok((
				CharClass {
					negated,
					ranges: ranges.into_boxed_slice(),
				},
				i + 1,
			));
		}
		first = false;

		let ch = parse_class_char(pattern, &mut i)?;

		if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] != b']' {
			i += 1;
			let end_ch = parse_class_char(pattern, &mut i)?;
			if ch > end_ch {
				return Err(GlobError::owned_msg(format!(
					"invalid character range `{ch}-{end_ch}` in glob pattern"
				)));
			}
			ranges.push((ch, end_ch));
		} else {
			ranges.push((ch, ch));
		}
	}

	Err(GlobError::static_msg(
		"unclosed character class '[' in glob pattern",
	))
}

impl CompiledNfa {
	fn from_tokens(mut tokens: Vec<Token>, literal_separator: bool) -> Self {
		let mut start = 0usize;
		let mut end = tokens.len();

		// Strip leading and trailing literal runs so non-matching paths fail
		// immediately in O(1) before entering the NFA, and the remaining middle
		// state count stays tiny (almost always <= 63 states -> single `u64`).
		let prefix = match tokens.get_mut(start) {
			Some(Token::Literals(lit)) => {
				start += 1;
				std::mem::take(lit)
			}
			_ => Box::from(""),
		};
		let suffix = if start < end {
			match tokens.get_mut(end - 1) {
				Some(Token::Literals(lit)) => {
					end -= 1;
					std::mem::take(lit)
				}
				_ => Box::from(""),
			}
		} else {
			Box::from("")
		};

		let mut states = Vec::new();
		for token in tokens.drain(start..end) {
			match token {
				Token::Literals(lit) => {
					for ch in lit.chars() {
						states.push(NfaState::Char(ch));
					}
				}
				Token::AnyChar => states.push(NfaState::AnyChar),
				Token::Class(class) => states.push(NfaState::Class(class)),
				Token::Star => states.push(NfaState::Star),
				Token::DoubleStar => states.push(NfaState::DoubleStar),
				Token::DoubleStarSlash => {
					states.push(NfaState::DoubleStarSlashEntry);
					states.push(NfaState::DoubleStarSlashLoop);
				}
				Token::SlashDoubleStar => {
					states.push(NfaState::Char('/'));
					states.push(NfaState::DoubleStar);
				}
				Token::SlashDoubleStarSlash => {
					states.push(NfaState::Char('/'));
					states.push(NfaState::DoubleStarSlashEntry);
					states.push(NfaState::DoubleStarSlashLoop);
				}
			}
		}

		let mut eps1_mask = 0u64;
		let mut eps2_mask = 0u64;
		if states.len() <= 63 {
			for (i, state) in states.iter().enumerate() {
				match state {
					NfaState::Star | NfaState::DoubleStar => eps1_mask |= 1u64 << i,
					NfaState::DoubleStarSlashEntry => eps2_mask |= 1u64 << i,
					_ => {}
				}
			}
		}

		Self {
			prefix,
			suffix,
			states: states.into_boxed_slice(),
			eps1_mask,
			eps2_mask,
			literal_separator,
		}
	}

	fn is_match(&self, path: &str) -> bool {
		let Some(rest) = path.strip_prefix(&*self.prefix) else {
			return false;
		};
		let Some(middle) = rest.strip_suffix(&*self.suffix) else {
			return false;
		};

		if self.states.len() <= 63 {
			match_nfa_u64(
				&self.states,
				self.eps1_mask,
				self.eps2_mask,
				middle,
				self.literal_separator,
			)
		} else {
			match_nfa_bitset(&self.states, middle, self.literal_separator)
		}
	}
}

#[inline]
fn epsilon_closure_u64(mut mask: u64, eps1_mask: u64, eps2_mask: u64) -> u64 {
	loop {
		let next = mask | ((mask & eps1_mask) << 1) | ((mask & eps2_mask) << 2);
		if next == mask {
			return mask;
		}
		mask = next;
	}
}

#[inline]
fn step_nfa_state(
	state: &NfaState,
	i: usize,
	c: char,
	literal_separator: bool,
	mut mark: impl FnMut(usize),
) {
	match state {
		NfaState::Char(expected) => {
			if c == *expected {
				mark(i + 1);
			}
		}
		NfaState::AnyChar => {
			if !literal_separator || c != '/' {
				mark(i + 1);
			}
		}
		NfaState::Class(class) => {
			if (!literal_separator || c != '/') && class.matches(c) {
				mark(i + 1);
			}
		}
		NfaState::Star => {
			if !literal_separator || c != '/' {
				mark(i);
			}
		}
		NfaState::DoubleStar => mark(i),
		NfaState::DoubleStarSlashEntry => {
			mark(i + 1);
			if c == '/' {
				mark(i + 2);
			}
		}
		NfaState::DoubleStarSlashLoop => {
			mark(i);
			if c == '/' {
				mark(i + 1);
			}
		}
	}
}

/// Zero-allocation stack-register Thompson NFA for patterns with `<= 63` states.
fn match_nfa_u64(
	states: &[NfaState],
	eps1_mask: u64,
	eps2_mask: u64,
	text: &str,
	literal_separator: bool,
) -> bool {
	let accept_mask = 1u64 << states.len();
	let mut mask = epsilon_closure_u64(1u64, eps1_mask, eps2_mask);

	for c in text.chars() {
		let mut next = 0u64;
		let mut active = mask & !accept_mask;
		while active != 0 {
			let i = active.trailing_zeros() as usize;
			active &= active - 1;
			step_nfa_state(&states[i], i, c, literal_separator, |dst| {
				next |= 1u64 << dst;
			});
		}
		if next == 0 {
			return false;
		}
		mask = epsilon_closure_u64(next, eps1_mask, eps2_mask);
	}

	(mask & accept_mask) != 0
}

#[inline]
fn bitset_set(bits: &mut [u64], idx: usize) {
	bits[idx / 64] |= 1u64 << (idx % 64);
}

#[inline]
fn bitset_get(bits: &[u64], idx: usize) -> bool {
	(bits[idx / 64] & (1u64 << (idx % 64))) != 0
}

fn epsilon_closure_bitset(bits: &mut [u64], states: &[NfaState]) {
	// Every epsilon edge strictly increases the state index (`i -> i + 1` or
	// `i -> i + 2`), so a single forward pass computes the transitive closure.
	for (i, state) in states.iter().enumerate() {
		if bitset_get(bits, i) {
			match state {
				NfaState::Star | NfaState::DoubleStar => bitset_set(bits, i + 1),
				NfaState::DoubleStarSlashEntry => bitset_set(bits, i + 2),
				_ => {}
			}
		}
	}
}

/// Bitset-backed Thompson NFA fallback for unusually long patterns (`>= 64` states).
fn match_nfa_bitset(states: &[NfaState], text: &str, literal_separator: bool) -> bool {
	let accept = states.len();
	let words = (accept + 1).div_ceil(64);
	let mut curr = vec![0u64; words];
	let mut next = vec![0u64; words];
	bitset_set(&mut curr, 0);
	epsilon_closure_bitset(&mut curr, states);

	for c in text.chars() {
		next.fill(0);
		let mut any_set = false;
		for (word_idx, &word_val) in curr.iter().enumerate() {
			let mut w = word_val;
			let base = word_idx * 64;
			while w != 0 {
				let bit = w.trailing_zeros() as usize;
				w &= w - 1;
				let i = base + bit;
				if i >= accept {
					continue;
				}
				step_nfa_state(&states[i], i, c, literal_separator, |dst| {
					bitset_set(&mut next, dst);
					any_set = true;
				});
			}
		}
		if !any_set {
			return false;
		}
		epsilon_closure_bitset(&mut next, states);
		std::mem::swap(&mut curr, &mut next);
	}

	bitset_get(&curr, accept)
}

/// A set of compiled globs that matches if any contained glob matches.
#[derive(Debug, Clone, Default)]
pub struct GlobSet {
	matchers: Vec<GlobMatcher>,
}

impl GlobSet {
	/// Create an empty `GlobSet` that matches nothing.
	#[must_use]
	pub fn empty() -> Self {
		Self {
			matchers: Vec::new(),
		}
	}

	/// Return `true` if this set contains no globs.
	#[must_use]
	pub fn is_empty(&self) -> bool {
		self.matchers.is_empty()
	}

	/// Return `true` if any glob in this set matches the forward-slash-normalized
	/// relative path string `path`.
	#[must_use]
	pub fn is_match_str(&self, path: &str) -> bool {
		self.matchers.iter().any(|m| m.is_match_str(path))
	}

	/// Return `true` if any glob in this set matches `path`.
	#[must_use]
	pub fn is_match(&self, path: impl AsRef<Path>) -> bool {
		if self.matchers.is_empty() {
			return false;
		}
		let cow = normalize_path_cow(path.as_ref());
		self.is_match_str(&cow)
	}
}

/// Builder for [`GlobSet`].
#[derive(Debug, Clone, Default)]
pub struct GlobSetBuilder {
	matchers: Vec<GlobMatcher>,
}

impl GlobSetBuilder {
	/// Create a new empty builder.
	#[must_use]
	pub fn new() -> Self {
		Self {
			matchers: Vec::new(),
		}
	}

	/// Add a compiled [`Glob`] to the set.
	pub fn add(&mut self, glob: Glob) -> &mut Self {
		self.matchers.push(glob.matcher);
		self
	}

	/// Finish building the [`GlobSet`].
	pub fn build(&self) -> Result<GlobSet, GlobError> {
		Ok(GlobSet {
			matchers: self.matchers.clone(),
		})
	}
}

/// Result of matching a path against a [`Gitignore`] rule list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IgnoreMatch {
	None,
	Ignore,
	Whitelist,
}

impl IgnoreMatch {
	pub(crate) fn is_ignore(self) -> bool {
		matches!(self, Self::Ignore)
	}
}

#[derive(Debug, Clone)]
struct GitignoreRule {
	matcher: GlobMatcher,
	negated: bool,
	dir_only: bool,
	anchored: bool,
}

/// Compiled `.gitignore` matcher rooted at a directory.
#[derive(Debug, Clone)]
pub(crate) struct Gitignore {
	root: PathBuf,
	rules: Vec<GitignoreRule>,
	/// `true` if at least one rule can match non-directory paths.
	has_file_rules: bool,
}

impl Gitignore {
	/// Match `path` (which should lie under `self.root`) against this rule set.
	/// Last matching rule wins, matching Git's precedence rules.
	pub(crate) fn matched(&self, path: &Path, is_dir: bool) -> IgnoreMatch {
		if self.rules.is_empty() || (!is_dir && !self.has_file_rules) {
			return IgnoreMatch::None;
		}
		let Ok(rel) = path.strip_prefix(&self.root) else {
			return IgnoreMatch::None;
		};
		let rel_cow = normalize_path_cow(rel);
		let rel_str = rel_cow.trim_start_matches('/');
		if rel_str.is_empty() {
			return IgnoreMatch::None;
		}
		let basename = match memchr::memrchr(b'/', rel_str.as_bytes()) {
			Some(pos) => &rel_str[pos + 1..],
			None => rel_str,
		};

		for rule in self.rules.iter().rev() {
			if rule.dir_only && !is_dir {
				continue;
			}
			let target = if rule.anchored { rel_str } else { basename };
			if rule.matcher.is_match_str(target) {
				return if rule.negated {
					IgnoreMatch::Whitelist
				} else {
					IgnoreMatch::Ignore
				};
			}
		}

		IgnoreMatch::None
	}
}

/// Builder for [`Gitignore`].
pub(crate) struct GitignoreBuilder {
	root: PathBuf,
	rules: Vec<GitignoreRule>,
}

impl GitignoreBuilder {
	pub(crate) fn new(root: impl Into<PathBuf>) -> Self {
		Self {
			root: root.into(),
			rules: Vec::new(),
		}
	}

	/// Parse and add a single `.gitignore`-syntax line, returning an error if the
	/// glob syntax is invalid.
	pub(crate) fn add_line(&mut self, line: &str) -> Result<(), GlobError> {
		let line = line.strip_suffix('\r').unwrap_or(line);
		let trimmed = trim_unescaped_trailing_spaces(line);
		if trimmed.is_empty() {
			return Ok(());
		}

		// Comments start with unescaped `#`.
		if trimmed.starts_with('#') {
			return Ok(());
		}

		let (negated, rest) = if let Some(after_bang) = trimmed.strip_prefix('!') {
			(true, after_bang)
		} else {
			(false, trimmed)
		};

		if rest.is_empty() {
			return Ok(());
		}

		// Unescape leading `\#` or `\!` into literal `#` or `!`.
		let rest = if rest.starts_with("\\#") || rest.starts_with("\\!") {
			&rest[1..]
		} else {
			rest
		};

		let (dir_only, rest) = if let Some(stripped) = rest.strip_suffix('/') {
			(true, stripped)
		} else {
			(false, rest)
		};

		if rest.is_empty() {
			return Ok(());
		}

		// A leading `/` or any internal `/` anchors the pattern to `root`.
		let (anchored, pat) = if let Some(stripped) = rest.strip_prefix('/') {
			(true, stripped)
		} else if memchr::memchr(b'/', rest.as_bytes()).is_some() {
			(true, rest)
		} else {
			(false, rest)
		};

		if pat.is_empty() {
			return Ok(());
		}

		let glob = Glob::new_literal_separator(pat)?;
		self.rules.push(GitignoreRule {
			matcher: glob.matcher,
			negated,
			dir_only,
			anchored,
		});
		Ok(())
	}

	pub(crate) fn build(self) -> Gitignore {
		let has_file_rules = self.rules.iter().any(|rule| !rule.dir_only);
		Gitignore {
			root: self.root,
			rules: self.rules,
			has_file_rules,
		}
	}
}

/// Strip unescaped trailing ASCII spaces (`' '`) while preserving `\ ` escapes.
fn trim_unescaped_trailing_spaces(line: &str) -> &str {
	let bytes = line.as_bytes();
	let mut end = bytes.len();
	while end > 0 && bytes[end - 1] == b' ' {
		// Count preceding backslashes.
		let mut backslashes = 0usize;
		let mut idx = end - 1;
		while idx > 0 && bytes[idx - 1] == b'\\' {
			backslashes += 1;
			idx -= 1;
		}
		if backslashes & 1 == 1 {
			// Escaped space; stop trimming.
			break;
		}
		end -= 1;
	}
	&line[..end]
}

fn normalize_path_cow(path: &Path) -> Cow<'_, str> {
	let cow = path.to_string_lossy();
	if memchr::memchr(b'\\', cow.as_bytes()).is_some() {
		Cow::Owned(cow.replace('\\', "/"))
	} else {
		cow
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn compile(pattern: &str) -> GlobMatcher {
		Glob::new(pattern)
			.unwrap_or_else(|e| panic!("failed to compile `{pattern}`: {e}"))
			.into_matcher()
	}

	fn compile_lit_sep(pattern: &str) -> GlobMatcher {
		Glob::new_literal_separator(pattern)
			.unwrap_or_else(|e| panic!("failed to compile `{pattern}`: {e}"))
			.into_matcher()
	}

	#[test]
	fn glob_matches_common_patterns() {
		let md = Glob::new("**/*.md")
			.unwrap_or_else(|e| panic!("{e}"))
			.compile_matcher();
		assert!(md.is_match("readme.md"));
		assert!(md.is_match("docs/guide.md"));
		assert!(md.is_match("a/b/c.md"));
		assert!(!md.is_match("src/lib.rs"));

		let generated = Glob::new("docs/generated/**")
			.unwrap_or_else(|e| panic!("{e}"))
			.compile_matcher();
		assert!(generated.is_match("docs/generated/readme.md"));
		assert!(generated.is_match("docs/generated/sub/a.md"));
		assert!(!generated.is_match("docs/manual.md"));

		let braces = Glob::new("src/*.{rs,ts}")
			.unwrap_or_else(|e| panic!("{e}"))
			.compile_matcher();
		assert!(braces.is_match("src/lib.rs"));
		assert!(braces.is_match("src/index.ts"));
		assert!(!braces.is_match("src/lib.py"));

		let class = Glob::new("file_[0-9].md")
			.unwrap_or_else(|e| panic!("{e}"))
			.compile_matcher();
		assert!(class.is_match("file_5.md"));
		assert!(!class.is_match("file_a.md"));
	}

	#[test]
	fn glob_fast_paths_cover_branches_and_edge_cases() {
		// Per-branch fast paths on brace alternation: no NFA allocated.
		let multi = compile("**/*.{md,rs,ts}");
		assert!(matches!(multi.branches, GlobBranches::Many(_)));
		if let GlobBranches::Many(branches) = &multi.branches {
			assert!(
				branches
					.iter()
					.all(|b| matches!(b, CompiledBranch::Suffix(_)))
			);
		}
		assert!(multi.is_match_str("readme.md"));
		assert!(multi.is_match_str("src/lib.rs"));
		assert!(multi.is_match_str("web/app/index.ts"));
		assert!(!multi.is_match_str("src/lib.py"));

		// DirSuffix: `**/foo.md` must respect directory boundary.
		let dir_suffix = compile("**/foo.md");
		assert!(matches!(
			dir_suffix.branches,
			GlobBranches::Single(CompiledBranch::DirSuffix(_))
		));
		assert!(dir_suffix.is_match_str("foo.md"));
		assert!(dir_suffix.is_match_str("a/foo.md"));
		assert!(dir_suffix.is_match_str("a/b/foo.md"));
		assert!(!dir_suffix.is_match_str("barfoo.md"));
		assert!(!dir_suffix.is_match_str("a/barfoo.md"));

		// PrefixStarSuffix: `docs/**/*.md` vs `docs/**/foo.md` vs `dir/*.md` (literal_sep).
		let docs_md = compile("docs/**/*.md");
		assert!(matches!(
			docs_md.branches,
			GlobBranches::Single(CompiledBranch::PrefixStarSuffix { .. })
		));
		assert!(docs_md.is_match_str("docs/guide.md"));
		assert!(docs_md.is_match_str("docs/a/b/guide.md"));
		assert!(!docs_md.is_match_str("docs.md"));
		assert!(!docs_md.is_match_str("other/guide.md"));

		let docs_exact = compile("docs/**/foo.md");
		assert!(docs_exact.is_match_str("docs/foo.md"));
		assert!(docs_exact.is_match_str("docs/a/b/foo.md"));
		assert!(!docs_exact.is_match_str("docs/barfoo.md"));
		assert!(!docs_exact.is_match_str("docs/a/barfoo.md"));

		let lit_dir = compile_lit_sep("dir/*.md");
		assert!(lit_dir.is_match_str("dir/a.md"));
		assert!(!lit_dir.is_match_str("dir/sub/a.md"));

		// Overlapping prefix/suffix check: `a*a` must not match `"a"`.
		let overlap = compile("a*a");
		assert!(!overlap.is_match_str("a"));
		assert!(overlap.is_match_str("aa"));
		assert!(overlap.is_match_str("axa"));

		// BasenamePrefix and Substring with literal_separator = true.
		let env_prefix = compile_lit_sep(".env.*");
		assert!(matches!(
			env_prefix.branches,
			GlobBranches::Single(CompiledBranch::BasenamePrefix(_))
		));
		assert!(env_prefix.is_match_str(".env.local"));
		assert!(!env_prefix.is_match_str(".env.dir/x"));

		let sub = compile("*foo*");
		assert!(matches!(
			sub.branches,
			GlobBranches::Single(CompiledBranch::Substring {
				forbid_sep: false,
				..
			})
		));
		assert!(sub.is_match_str("a/foo/b"));
		assert!(!sub.is_match_str("a/bar/b"));

		let lit_sub = compile_lit_sep("*foo*");
		assert!(lit_sub.is_match_str("xfooy"));
		assert!(!lit_sub.is_match_str("a/foo/b"));
	}

	#[test]
	fn glob_nfa_handles_unicode_classes_wildcards_and_long_patterns() {
		// `?` matches a single multi-byte UTF-8 character, not multiple bytes.
		let q = compile("file_?.md");
		assert!(q.is_match_str("file_a.md"));
		assert!(q.is_match_str("file_日.md"));
		assert!(!q.is_match_str("file_ab.md"));

		// Negated character class with literal_separator never matches `/`.
		let neg = compile_lit_sep("a[!x]b");
		assert!(neg.is_match_str("ayb"));
		assert!(!neg.is_match_str("axb"));
		assert!(!neg.is_match_str("a/b"));

		// `SlashDoubleStar` and `SlashDoubleStarSlash` inside NFA.
		let nfa_dir = compile("docs/[a-z]/**/file_[0-9].md");
		assert!(nfa_dir.is_match_str("docs/a/file_3.md"));
		assert!(nfa_dir.is_match_str("docs/z/x/y/file_9.md"));
		assert!(!nfa_dir.is_match_str("docs/a/xfile_3.md"));
		assert!(!nfa_dir.is_match_str("docs/1/file_3.md"));

		// Long pattern with >= 64 NFA states exercises the bitset fallback.
		let long_pat = "a?".repeat(40);
		let long_matcher = compile(&long_pat);
		let matching = "ab".repeat(40);
		let mismatching = format!("{}zb", "ab".repeat(39));
		assert!(long_matcher.is_match_str(&matching));
		assert!(!long_matcher.is_match_str(&mismatching));

		// GlobSet::is_match_str matches any added glob.
		let mut set_builder = GlobSetBuilder::new();
		set_builder.add(Glob::new("**/*.md").unwrap_or_else(|e| panic!("{e}")));
		set_builder.add(Glob::new("src/**/*.rs").unwrap_or_else(|e| panic!("{e}")));
		let set = set_builder.build().unwrap_or_else(|e| panic!("{e}"));
		assert!(set.is_match_str("docs/guide.md"));
		assert!(set.is_match_str("src/a/b.rs"));
		assert!(!set.is_match_str("tests/a.rs"));
	}

	#[test]
	fn glob_rejects_invalid_syntax() {
		assert!(Glob::new("src/[a").is_err());
		assert!(Glob::new("[").is_err());
		assert!(Glob::new("src/{a,b").is_err());
		assert!(Glob::new("src/a}").is_err());
		assert!(Glob::new("src/[z-a]").is_err());
	}

	#[test]
	fn gitignore_rules_precedence_and_anchoring() {
		let root = Path::new("/repo");
		let mut b = GitignoreBuilder::new(root);
		b.add_line("# comment").unwrap_or_else(|e| panic!("{e}"));
		b.add_line("*.log").unwrap_or_else(|e| panic!("{e}"));
		b.add_line("!important.log")
			.unwrap_or_else(|e| panic!("{e}"));
		b.add_line("dist/").unwrap_or_else(|e| panic!("{e}"));
		b.add_line("/root-only.md")
			.unwrap_or_else(|e| panic!("{e}"));
		b.add_line("docs/**/*.tmp")
			.unwrap_or_else(|e| panic!("{e}"));
		let gi = b.build();

		assert_eq!(
			gi.matched(Path::new("/repo/a.log"), false),
			IgnoreMatch::Ignore
		);
		assert_eq!(
			gi.matched(Path::new("/repo/sub/a.log"), false),
			IgnoreMatch::Ignore
		);
		assert_eq!(
			gi.matched(Path::new("/repo/sub/important.log"), false),
			IgnoreMatch::Whitelist
		);
		assert_eq!(
			gi.matched(Path::new("/repo/dist"), true),
			IgnoreMatch::Ignore
		);
		assert_eq!(
			gi.matched(Path::new("/repo/dist"), false),
			IgnoreMatch::None
		);
		assert_eq!(
			gi.matched(Path::new("/repo/root-only.md"), false),
			IgnoreMatch::Ignore
		);
		assert_eq!(
			gi.matched(Path::new("/repo/sub/root-only.md"), false),
			IgnoreMatch::None
		);
		assert_eq!(
			gi.matched(Path::new("/repo/docs/a.tmp"), false),
			IgnoreMatch::Ignore
		);
		assert_eq!(
			gi.matched(Path::new("/repo/docs/x/y/a.tmp"), false),
			IgnoreMatch::Ignore
		);

		// Dir-only gitignore skips file checks without matching.
		let mut dir_only = GitignoreBuilder::new(root);
		dir_only
			.add_line("node_modules/")
			.unwrap_or_else(|e| panic!("{e}"));
		let dir_gi = dir_only.build();
		assert_eq!(
			dir_gi.matched(Path::new("/repo/node_modules"), false),
			IgnoreMatch::None
		);
		assert_eq!(
			dir_gi.matched(Path::new("/repo/node_modules"), true),
			IgnoreMatch::Ignore
		);
	}

	#[test]
	fn contains_bytes_handles_boundaries_and_overlaps() {
		assert!(contains_bytes(b"", b""));
		assert!(contains_bytes(b"abc", b""));
		assert!(!contains_bytes(b"", b"a"));
		assert!(!contains_bytes(b"ab", b"abc"));
		assert!(contains_bytes(b"a", b"a"));
		assert!(!contains_bytes(b"a", b"b"));
		assert!(contains_bytes(b"abc", b"ab"));
		assert!(contains_bytes(b"abc", b"bc"));
		assert!(!contains_bytes(b"ab", b"ac"));
		assert!(contains_bytes(b"aaab", b"aab"));
		assert!(!contains_bytes(b"aaac", b"aab"));
	}
}
