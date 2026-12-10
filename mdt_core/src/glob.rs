//! Zero-regex glob and `.gitignore` matcher replacing `globset` and `ignore`.
//!
//! Supports full glob syntax (`*`, `?`, `**`, `[abc]`/`[!abc]`/`[^abc]`/`[a-z]`,
//! `{a,b}` nested alternations, and `\x` escapes) as well as Git's `.gitignore`
//! precedence, negation (`!`), directory-only markers (trailing `/`), and
//! anchoring rules — with zero regex compilation overhead and guaranteed
//! polynomial matching time (no exponential backtracking).

use std::fmt;
use std::path::Path;
use std::path::PathBuf;

/// Error returned when a glob or `.gitignore` pattern has invalid syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobError {
	message: String,
}

impl GlobError {
	fn new(message: impl Into<String>) -> Self {
		Self {
			message: message.into(),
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
}

/// Compiled fast glob matcher.
#[derive(Debug, Clone)]
pub struct GlobMatcher {
	fast: FastGlob,
	literal_separator: bool,
	/// Brace-expanded alternative token sequences (usually length 1).
	branches: Vec<Vec<Token>>,
}

#[derive(Debug, Clone)]
enum FastGlob {
	None,
	Exact(String),
	/// Matches any path ending with `suffix` (e.g. `**/*.md` or `*.md` with
	/// `literal_separator = false`).
	Suffix(String),
	/// Matches any path ending with `suffix` and containing no `/` before it
	/// (e.g. `*.md` with `literal_separator = true`).
	BasenameSuffix(String),
	/// Matches any path starting with `prefix` (e.g. `docs/generated/**`).
	Prefix(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
	Literal(char),
	AnyChar,
	/// Single `*` (respects `literal_separator`).
	Star,
	/// `**` crossing path separators.
	DoubleStar,
	/// `**/` matching empty prefix OR `anything/`.
	DoubleStarSlash,
	/// `/**` matching `/` followed by anything (zero or more chars).
	SlashDoubleStar,
	/// `/**/` matching `/` OR `/anything/`.
	SlashDoubleStarSlash,
	/// Character class `[...]`.
	Class {
		negated: bool,
		ranges: Vec<(char, char)>,
	},
}

impl GlobMatcher {
	fn compile(pattern: &str, literal_separator: bool) -> Result<Self, GlobError> {
		let expanded = expand_braces(pattern)?;
		let mut branches = Vec::with_capacity(expanded.len());
		for alt in &expanded {
			branches.push(parse_tokens(alt)?);
		}

		let fast = if branches.len() == 1 {
			detect_fast_path(&branches[0], literal_separator)
		} else {
			FastGlob::None
		};

		Ok(Self {
			fast,
			literal_separator,
			branches,
		})
	}

	/// Test whether a forward-slash-normalized relative path string matches.
	#[must_use]
	pub fn is_match_str(&self, path: &str) -> bool {
		match &self.fast {
			FastGlob::Exact(lit) => return path == lit,
			FastGlob::Suffix(suffix) => return path.ends_with(suffix.as_str()),
			FastGlob::BasenameSuffix(suffix) => {
				return path.ends_with(suffix.as_str())
					&& !path[..path.len() - suffix.len()].contains('/');
			}
			FastGlob::Prefix(prefix) => return path.starts_with(prefix.as_str()),
			FastGlob::None => {}
		}

		self.branches
			.iter()
			.any(|tokens| match_tokens(tokens, path, self.literal_separator))
	}

	/// Test whether a [`Path`] matches this glob.
	#[must_use]
	pub fn is_match(&self, path: impl AsRef<Path>) -> bool {
		let path = path.as_ref();
		let cow = normalize_path_cow(path);
		self.is_match_str(&cow)
	}
}

fn detect_fast_path(tokens: &[Token], literal_separator: bool) -> FastGlob {
	// Pure literals.
	if tokens.iter().all(|t| matches!(t, Token::Literal(_))) {
		let lit: String = tokens
			.iter()
			.map(|t| {
				match t {
					Token::Literal(c) => *c,
					_ => unreachable!(),
				}
			})
			.collect();
		return FastGlob::Exact(lit);
	}

	// `**/*.ext` or `*.ext` (with literal suffix).
	if let Some((first, rest)) = tokens.split_first() {
		if rest.iter().all(|t| matches!(t, Token::Literal(_))) {
			let suffix: String = rest
				.iter()
				.map(|t| {
					match t {
						Token::Literal(c) => *c,
						_ => unreachable!(),
					}
				})
				.collect();
			match first {
				Token::DoubleStar => return FastGlob::Suffix(suffix),
				Token::Star if !literal_separator => return FastGlob::Suffix(suffix),
				Token::Star if literal_separator && !suffix.contains('/') => {
					return FastGlob::BasenameSuffix(suffix);
				}
				Token::DoubleStarSlash if !suffix.contains('/') => {
					// `**/foo.md` matches `foo.md` or `.../foo.md`, NOT `barfoo.md`!
					return FastGlob::None;
				}
				_ => {}
			}
		}
	}

	// `**/*.ext`: `[DoubleStarSlash, Star, Literal...]` where suffix has no `/`.
	if tokens.len() >= 2
		&& tokens[0] == Token::DoubleStarSlash
		&& tokens[1] == Token::Star
		&& tokens[2..].iter().all(|t| matches!(t, Token::Literal(_)))
	{
		let suffix: String = tokens[2..]
			.iter()
			.map(|t| {
				match t {
					Token::Literal(c) => *c,
					_ => unreachable!(),
				}
			})
			.collect();
		if !suffix.contains('/') {
			return FastGlob::Suffix(suffix);
		}
	}

	// `prefix/**` -> `[Literal..., SlashDoubleStar]`
	if let Some((Token::SlashDoubleStar, init)) = tokens.split_last() {
		if init.iter().all(|t| matches!(t, Token::Literal(_))) {
			let mut prefix: String = init
				.iter()
				.map(|t| {
					match t {
						Token::Literal(c) => *c,
						_ => unreachable!(),
					}
				})
				.collect();
			prefix.push('/');
			return FastGlob::Prefix(prefix);
		}
	}

	FastGlob::None
}

/// Expand `{a,b,c}` brace alternations with validation of unmatched braces.
fn expand_braces(pattern: &str) -> Result<Vec<String>, GlobError> {
	const MAX_EXPANSIONS: usize = 256;

	// Quick scan: if no `{` or `}`, return pattern as-is (avoiding allocations).
	let bytes = pattern.as_bytes();
	if !bytes.contains(&b'{') && !bytes.contains(&b'}') {
		return Ok(vec![pattern.to_string()]);
	}

	let chars: Vec<char> = pattern.chars().collect();
	let mut idx = 0;
	let results = expand_braces_inner(&chars, &mut idx, false, MAX_EXPANSIONS)?;
	if idx != chars.len() {
		return Err(GlobError::new("unmatched '}' in glob pattern"));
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
			return Err(GlobError::new("unmatched '}' in glob pattern"));
		}

		if ch == '{' {
			*idx += 1;
			let mut alternatives = Vec::new();
			loop {
				let branch = expand_braces_inner(chars, idx, true, limit)?;
				alternatives.extend(branch);
				if *idx >= chars.len() {
					return Err(GlobError::new("unclosed '{' in glob pattern"));
				}
				match chars[*idx] {
					',' => {
						*idx += 1;
					}
					'}' => {
						*idx += 1;
						break;
					}
					_ => return Err(GlobError::new("unexpected character in brace group")),
				}
			}

			if acc.len().saturating_mul(alternatives.len()) > limit {
				return Err(GlobError::new("brace expansion exceeds limit"));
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

fn parse_tokens(pattern: &str) -> Result<Vec<Token>, GlobError> {
	let chars: Vec<char> = pattern.chars().collect();
	let mut tokens = Vec::with_capacity(chars.len());
	let mut i = 0;

	while i < chars.len() {
		match chars[i] {
			'\\' => {
				i += 1;
				if i >= chars.len() {
					return Err(GlobError::new("trailing backslash in glob pattern"));
				}
				tokens.push(Token::Literal(chars[i]));
				i += 1;
			}
			'?' => {
				tokens.push(Token::AnyChar);
				i += 1;
			}
			'*' => {
				if i + 1 < chars.len() && chars[i + 1] == '*' {
					// Collapse consecutive `*` runs (`***` -> `**`).
					let mut end = i + 2;
					while end < chars.len() && chars[end] == '*' {
						end += 1;
					}
					let preceded_by_slash = tokens.last() == Some(&Token::Literal('/'));
					let followed_by_slash = end < chars.len() && chars[end] == '/';

					if preceded_by_slash && followed_by_slash {
						tokens.pop();
						tokens.push(Token::SlashDoubleStarSlash);
						i = end + 1;
					} else if preceded_by_slash && end == chars.len() {
						tokens.pop();
						tokens.push(Token::SlashDoubleStar);
						i = end;
					} else if tokens.is_empty() && followed_by_slash {
						tokens.push(Token::DoubleStarSlash);
						i = end + 1;
					} else {
						tokens.push(Token::DoubleStar);
						i = end;
					}
				} else {
					if tokens.last() != Some(&Token::Star) {
						tokens.push(Token::Star);
					}
					i += 1;
				}
			}
			'[' => {
				let (class_tok, next_i) = parse_char_class(&chars, i)?;
				tokens.push(class_tok);
				i = next_i;
			}
			ch => {
				tokens.push(Token::Literal(ch));
				i += 1;
			}
		}
	}

	Ok(tokens)
}

fn parse_char_class(chars: &[char], start: usize) -> Result<(Token, usize), GlobError> {
	let mut i = start + 1;
	if i >= chars.len() {
		return Err(GlobError::new(
			"unclosed character class '[' in glob pattern",
		));
	}

	let negated = if chars[i] == '!' || chars[i] == '^' {
		i += 1;
		true
	} else {
		false
	};

	let mut ranges = Vec::new();
	let mut first = true;

	while i < chars.len() {
		if chars[i] == ']' && !first {
			return Ok((Token::Class { negated, ranges }, i + 1));
		}
		first = false;

		let ch = if chars[i] == '\\' {
			i += 1;
			if i >= chars.len() {
				return Err(GlobError::new(
					"unclosed character class '[' in glob pattern",
				));
			}
			chars[i]
		} else {
			chars[i]
		};
		i += 1;

		if i + 1 < chars.len() && chars[i] == '-' && chars[i + 1] != ']' {
			i += 1;
			let end_ch = if chars[i] == '\\' {
				i += 1;
				if i >= chars.len() {
					return Err(GlobError::new(
						"unclosed character class '[' in glob pattern",
					));
				}
				chars[i]
			} else {
				chars[i]
			};
			i += 1;
			if ch > end_ch {
				return Err(GlobError::new(format!(
					"invalid character range `{ch}-{end_ch}` in glob pattern"
				)));
			}
			ranges.push((ch, end_ch));
		} else {
			ranges.push((ch, ch));
		}
	}

	Err(GlobError::new(
		"unclosed character class '[' in glob pattern",
	))
}

/// Polynomial-time dynamic-programming glob matcher over character slices.
fn match_tokens(tokens: &[Token], text: &str, literal_separator: bool) -> bool {
	// Most paths are pure ASCII; iterate over chars directly with a tiny DP
	// row over `text_chars` (len + 1) to avoid any exponential blowup.
	let text_chars: Vec<char> = text.chars().collect();
	let text_len = text_chars.len();

	let mut dp = vec![false; text_len + 1];
	let mut next = vec![false; text_len + 1];
	dp[0] = true;

	for token in tokens {
		next.fill(false);
		match token {
			Token::Literal(expected) => {
				for j in 0..text_len {
					if dp[j] && text_chars[j] == *expected {
						next[j + 1] = true;
					}
				}
			}
			Token::AnyChar => {
				for j in 0..text_len {
					if dp[j] && (!literal_separator || text_chars[j] != '/') {
						next[j + 1] = true;
					}
				}
			}
			Token::Class { negated, ranges } => {
				for j in 0..text_len {
					if dp[j] {
						let c = text_chars[j];
						if literal_separator && c == '/' {
							continue;
						}
						let in_range = ranges.iter().any(|&(lo, hi)| c >= lo && c <= hi);
						if in_range != *negated {
							next[j + 1] = true;
						}
					}
				}
			}
			Token::Star => {
				let mut reachable = false;
				for j in 0..=text_len {
					if dp[j] {
						reachable = true;
					}
					if reachable {
						next[j] = true;
					}
					if j < text_len && literal_separator && text_chars[j] == '/' {
						reachable = false;
					}
				}
			}
			Token::DoubleStar => {
				let mut reachable = false;
				for j in 0..=text_len {
					if dp[j] {
						reachable = true;
					}
					if reachable {
						next[j] = true;
					}
				}
			}
			Token::DoubleStarSlash => {
				// Matches empty prefix (0 chars) OR any prefix ending with `/`.
				let mut seen = false;
				for j in 0..=text_len {
					if dp[j] {
						next[j] = true;
						seen = true;
					}
					if seen && j < text_len && text_chars[j] == '/' {
						next[j + 1] = true;
					}
				}
			}
			Token::SlashDoubleStar => {
				// Matches `/` followed by zero or more characters.
				let mut active = false;
				for j in 0..=text_len {
					if active {
						next[j] = true;
					}
					if j < text_len && dp[j] && text_chars[j] == '/' {
						next[j + 1] = true;
						active = true;
					}
				}
			}
			Token::SlashDoubleStarSlash => {
				// Matches `/` OR `/anything/` (at least one `/` consumed, ends at `/`).
				let mut saw_slash = false;
				for j in 0..text_len {
					if dp[j] && text_chars[j] == '/' {
						next[j + 1] = true;
						saw_slash = true;
					} else if saw_slash && text_chars[j] == '/' {
						next[j + 1] = true;
					}
				}
			}
		}
		std::mem::swap(&mut dp, &mut next);
	}

	dp[text_len]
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

	/// Return `true` if any glob in this set matches `path`.
	#[must_use]
	pub fn is_match(&self, path: impl AsRef<Path>) -> bool {
		if self.matchers.is_empty() {
			return false;
		}
		let cow = normalize_path_cow(path.as_ref());
		self.matchers.iter().any(|m| m.is_match_str(&cow))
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
}

impl Gitignore {
	/// Match `path` (which should lie under `self.root`) against this rule set.
	/// Last matching rule wins, matching Git's precedence rules.
	pub(crate) fn matched(&self, path: &Path, is_dir: bool) -> IgnoreMatch {
		if self.rules.is_empty() {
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
		let basename = rel_str.rsplit('/').next().unwrap_or(rel_str);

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

	/// Parse and add all lines from a `.gitignore` file, skipping malformed lines
	/// (matching Git's lenient behavior for `.gitignore` files).
	pub(crate) fn add(&mut self, path: &Path) {
		let Ok(content) = std::fs::read_to_string(path) else {
			return;
		};
		for line in content.lines() {
			let _ = self.add_line(line);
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
		} else if rest.contains('/') {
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
		Gitignore {
			root: self.root,
			rules: self.rules,
		}
	}
}

/// Strip unescaped trailing ASCII spaces (`' '`) while preserving `\ ` escapes.
fn trim_unescaped_trailing_spaces(line: &str) -> &str {
	let bytes = line.as_bytes();
	let mut end = bytes.len();
	while end > 0 && bytes[end - 1] == b' ' {
		// Count preceding backslashes.
		let mut backslashes = 0;
		let mut idx = end - 1;
		while idx > 0 && bytes[idx - 1] == b'\\' {
			backslashes += 1;
			idx -= 1;
		}
		if backslashes % 2 == 1 {
			// Escaped space; stop trimming.
			break;
		}
		end -= 1;
	}
	&line[..end]
}

fn normalize_path_cow(path: &Path) -> std::borrow::Cow<'_, str> {
	let cow = path.to_string_lossy();
	if cow.contains('\\') {
		std::borrow::Cow::Owned(cow.replace('\\', "/"))
	} else {
		cow
	}
}

#[cfg(test)]
mod tests {
	use super::*;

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
	}
}
