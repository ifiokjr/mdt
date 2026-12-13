use super::MdtError;
use super::MdtResult;
use crate::Position;
use crate::lexer::ParsedTag;
use crate::lexer::TagParseOutcome;
use crate::lexer::parse_tag_comment;
use crate::markdown_scanner::scan_markdown_comments;

/// A diagnostic produced during parsing. These are issues that don't prevent
/// parsing from completing but indicate problems in the source content.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ParseDiagnostic {
	/// A block was opened but never closed.
	UnclosedBlock {
		name: String,
		line: usize,
		column: usize,
	},
	/// An unknown transformer name was encountered.
	UnknownTransformer {
		name: String,
		line: usize,
		column: usize,
	},
	/// A transformer received the wrong number of arguments.
	InvalidTransformerArgs {
		name: String,
		expected: String,
		got: usize,
		line: usize,
		column: usize,
	},
	/// A closing tag (`{/name}`) has no open block with the same name —
	/// usually a misspelled opening or closing tag.
	UnmatchedClosingTag {
		name: String,
		line: usize,
		column: usize,
	},
	/// An HTML comment that looks like an mdt tag (`{` followed by `@`, `=`,
	/// `~`, or `/`) but does not parse, so mdt ignores it — for example a
	/// space between `{` and the sigil, or a name containing `/`.
	InvalidTag {
		/// The comment text, shortened when long.
		tag: String,
		line: usize,
		column: usize,
	},
	/// A block opens inside another block. Inside a consumer or inline
	/// block, `mdt update` would destroy it; inside a provider, its tags
	/// would be copied into every consumer, where they nest.
	NestedBlock {
		/// The enclosing block.
		outer: String,
		/// The first block found inside it.
		inner: String,
		line: usize,
		column: usize,
	},
}

/// Parse markdown content and return all blocks (provider and consumer) found
/// within it.
pub fn parse(content: &str) -> MdtResult<Vec<Block>> {
	crate::mdt_debug!("parsing markdown content_len={}", content.len());
	let mut builder = BlockBuilder::new();
	scan_markdown_comments(content, |comment, position| {
		if let TagParseOutcome::Recognized(tag) = parse_tag_comment(comment, None) {
			builder.push_tag(tag, position);
		}
	});
	builder.finish_strict()
}

/// Parse markdown content and return blocks together with diagnostics.
/// Unlike [`parse`], this does not error on unclosed blocks — instead they
/// are collected as diagnostics.
pub fn parse_with_diagnostics(content: &str) -> (Vec<Block>, Vec<ParseDiagnostic>) {
	crate::mdt_debug!(
		"parsing markdown with diagnostics content_len={}",
		content.len()
	);
	let mut builder = DiagnosticBlockBuilder::new();
	let mut unknown_buf = Vec::new();
	scan_markdown_comments(content, |comment, position| {
		match parse_tag_comment(comment, Some(&mut unknown_buf)) {
			TagParseOutcome::Recognized(tag) => {
				for unknown_name in unknown_buf.drain(..) {
					builder.push_diagnostic(ParseDiagnostic::UnknownTransformer {
						name: unknown_name.to_string(),
						line: position.start.line,
						column: position.start.column,
					});
				}
				builder.push_tag(tag, position, None);
			}
			TagParseOutcome::InvalidTagLike => {
				builder.push_diagnostic(ParseDiagnostic::InvalidTag {
					tag: comment.chars().take(80).collect(),
					line: position.start.line,
					column: position.start.column,
				});
			}
			TagParseOutcome::NotATag => {}
		}
	});
	builder.finish()
}

/// Streaming block assembler for strict parsing (no diagnostics).
struct BlockBuilder {
	pending: Vec<BlockCreator>,
	blocks: Vec<Block>,
}

impl BlockBuilder {
	fn new() -> Self {
		Self {
			pending: Vec::new(),
			blocks: Vec::new(),
		}
	}

	fn push_tag(&mut self, tag: ParsedTag<'_>, position: Position) {
		match tag {
			ParsedTag::Open {
				r#type,
				name,
				transformers,
				arguments,
			} => {
				self.pending.push(BlockCreator {
					name: name.to_string(),
					r#type,
					opening: position,
					transformers,
					arguments,
					completed_before: 0,
				});
			}
			ParsedTag::Close { name } => {
				if let Some(idx) = self.pending.iter().rposition(|bc| bc.name == name) {
					let creator = self.pending.remove(idx);
					self.blocks.push(Block {
						name: creator.name,
						r#type: creator.r#type,
						opening: creator.opening,
						closing: position,
						transformers: creator.transformers,
						arguments: creator.arguments,
					});
				}
			}
		}
	}

	fn finish_strict(self) -> MdtResult<Vec<Block>> {
		if let Some(creator) = self.pending.into_iter().next() {
			return Err(MdtError::MissingClosingTag(creator.name));
		}
		Ok(self.blocks)
	}
}

/// Streaming block assembler collecting parse diagnostics in a single pass.
pub(crate) struct DiagnosticBlockBuilder {
	pending: Vec<BlockCreator>,
	blocks: Vec<Block>,
	diagnostics: Vec<ParseDiagnostic>,
}

impl DiagnosticBlockBuilder {
	pub(crate) fn new() -> Self {
		Self {
			pending: Vec::new(),
			blocks: Vec::new(),
			diagnostics: Vec::new(),
		}
	}

	pub(crate) fn push_diagnostic(&mut self, diagnostic: ParseDiagnostic) {
		self.diagnostics.push(diagnostic);
	}

	/// Push a parsed tag. When `source_for_quote_check` is `Some(source)` (used
	/// by source scanning for quoted closing tags in string literals / doc code
	/// spans), an unmatched closing tag inside quotes is ignored instead of
	/// recording [`ParseDiagnostic::UnmatchedClosingTag`].
	pub(crate) fn push_tag(
		&mut self,
		tag: ParsedTag<'_>,
		position: Position,
		source_for_quote_check: Option<&str>,
	) {
		match tag {
			ParsedTag::Open {
				r#type,
				name,
				transformers,
				arguments,
			} => {
				self.pending.push(BlockCreator {
					name: name.to_string(),
					r#type,
					opening: position,
					transformers,
					arguments,
					completed_before: self.blocks.len(),
				});
			}
			ParsedTag::Close { name } => {
				let Some(idx) = self.pending.iter().rposition(|bc| bc.name == name) else {
					let suppressed = source_for_quote_check.is_some_and(|source| {
						crate::source_scanner::is_quoted(source, position.start.offset)
					});
					if !suppressed {
						self.diagnostics.push(ParseDiagnostic::UnmatchedClosingTag {
							name: name.to_string(),
							line: position.start.line,
							column: position.start.column,
						});
					}
					return;
				};
				let creator = self.pending.remove(idx);
				let opened_inside =
					|opening: &Position| opening.start.offset > creator.opening.start.offset;
				let inner = self.pending[idx..]
					.iter()
					.map(|inner| (&inner.name, inner.opening))
					.chain(
						self.blocks[creator.completed_before..]
							.iter()
							.map(|inner| (&inner.name, inner.opening)),
					)
					.find(|(_, opening)| opened_inside(opening));
				if let Some((inner, inner_opening)) = inner {
					self.diagnostics.push(ParseDiagnostic::NestedBlock {
						outer: creator.name.clone(),
						inner: inner.clone(),
						line: inner_opening.start.line,
						column: inner_opening.start.column,
					});
				}

				self.blocks.push(Block {
					name: creator.name,
					r#type: creator.r#type,
					opening: creator.opening,
					closing: position,
					transformers: creator.transformers,
					arguments: creator.arguments,
				});
			}
		}
	}

	pub(crate) fn finish(mut self) -> (Vec<Block>, Vec<ParseDiagnostic>) {
		for creator in self.pending {
			self.diagnostics.push(ParseDiagnostic::UnclosedBlock {
				name: creator.name,
				line: creator.opening.start.line,
				column: creator.opening.start.column,
			});
		}

		(self.blocks, self.diagnostics)
	}
}

struct BlockCreator {
	name: String,
	r#type: BlockType,
	opening: Position,
	transformers: Vec<Transformer>,
	arguments: Vec<String>,
	completed_before: usize,
}

/// <!-- {=mdtBlockDocs|trim|linePrefix:"/// ":true} -->
/// A parsed template block: a provider, a consumer, or an inline block.
///
/// Providers are defined in `*.t.md` template files with `{@name}...{/name}` tags (wrapped in HTML comments). They supply content to every consumer with the same name.
///
/// Consumers appear in any scanned file with `{=name}...{/name}` tags (wrapped in HTML comments). `mdt update` replaces their content with the matching provider's content, after applying any transformers.
///
/// Each block tracks its [`name`](Block::name) for provider-consumer matching, its [`BlockType`], the [`Position`] of its opening and closing tags, and any [`Transformer`]s to apply during content injection.
/// <!-- {/mdtBlockDocs} -->
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
	/// The name of the block used for matching providers to consumers.
	pub name: String,
	/// Whether this is a provider or consumer block.
	pub r#type: BlockType,
	/// Position of the opening tag (e.g., `{@name}` or `{=name}`).
	pub opening: Position,
	/// Position of the closing tag (e.g., `{/name}`).
	pub closing: Position,
	/// Transformers to apply when injecting provider content into this
	/// consumer.
	pub transformers: Vec<Transformer>,
	/// Positional arguments on the block tag.
	/// For providers, these are parameter names (variable names).
	/// For consumers, these are argument values (string literals).
	pub arguments: Vec<String>,
}

impl Block {
	/// Return the dot-separated namespace prefix of this block's name, if any.
	///
	/// For example, `"cli.install"` returns `Some("cli")`, `"org.docs.api"`
	/// returns `Some("org.docs")`, and `"install"` returns `None`.
	#[must_use]
	#[inline]
	pub fn namespace(&self) -> Option<&str> {
		split_qualified_name(&self.name).0
	}

	/// Return the leaf (unqualified) block name after the final `.`, or the
	/// entire name when un-namespaced.
	#[must_use]
	#[inline]
	pub fn short_name(&self) -> &str {
		split_qualified_name(&self.name).1
	}
}

/// Split a qualified block name into `(namespace, short_name)`.
///
/// - `"cli.install"` → `(Some("cli"), "install")`
/// - `"org.docs.api"` → `(Some("org.docs"), "api")`
/// - `"install"` → `(None, "install")`
#[must_use]
#[inline]
pub fn split_qualified_name(name: &str) -> (Option<&str>, &str) {
	match name.rsplit_once('.') {
		Some((ns, leaf)) => (Some(ns), leaf),
		None => (None, name),
	}
}

/// Return `true` when `block_name` matches a block selector `pattern`.
///
/// Supported selector forms:
/// - Exact name: `"install"`, `"cli.install"`
/// - Namespace wildcard: `"cli.*"` matches `"cli.install"` and
///   `"cli.sub.install"`, but not `"cli2.install"` or `"cli"`
/// - Global wildcard: `"*"` matches every block name
#[must_use]
#[inline]
pub fn block_matches_pattern(block_name: &str, pattern: &str) -> bool {
	if pattern == "*" {
		return true;
	}
	if let Some(prefix) = pattern.strip_suffix(".*") {
		return block_name
			.strip_prefix(prefix)
			.is_some_and(|rest| rest.starts_with('.'));
	}
	block_name == pattern
}

/// Return `true` when `pattern` is a namespace wildcard (`"ns.*"` or `"*"`).
#[must_use]
#[inline]
pub fn is_block_wildcard(pattern: &str) -> bool {
	pattern == "*" || pattern.ends_with(".*")
}

/// <!-- {=mdtTransformerDocs|trim|linePrefix:"/// ":true} -->
/// A content transformer applied to provider content as it is injected into a consumer.
///
/// Transformers are written as pipe-delimited filters after the block name in a consumer tag:
///
/// ```markdown
/// <!-- {=blockName|trim|indent:"  "|linePrefix:"/// ":true} -->
/// ```
///
/// Transformers apply left to right. Each has a [`TransformerType`] and zero or more [`Argument`]s passed with colon-delimited syntax (for example `indent:"  "`).
///
/// Available transformers: `trim`, `trimStart`, `trimEnd`, `indent`, `prefix`, `suffix`, `linePrefix`, `lineSuffix`, `wrap`, `codeBlock`, `code`, `replace`, `if`.
/// <!-- {/mdtTransformerDocs} -->
#[derive(Debug, Clone, PartialEq)]
pub struct Transformer {
	/// The kind of transformation to apply (e.g., `Trim`, `Indent`,
	/// `LinePrefix`).
	pub r#type: TransformerType,
	/// Arguments passed to the transformer via colon-delimited syntax.
	pub args: Vec<Argument>,
}

/// <!-- {=mdtArgumentDocs|trim|linePrefix:"/// ":true} -->
/// An argument value passed to a [`Transformer`].
///
/// Arguments follow the transformer name with colon-delimited syntax:
///
/// ```markdown
/// <!-- {=block|replace:"old":"new"|indent:"  "} -->
/// ```
///
/// Three types are supported:
///
/// - **String**: quoted text, such as `"hello"` or `'hello'`. Only double-quoted strings decode escapes like `\n`.
/// - **Number**: an integer or float, such as `42` or `3.14`. Transformers that expect text use the number's text, so `indent:4` prepends `4`, not four spaces.
/// - **Boolean**: `true` or `false`.
/// <!-- {/mdtArgumentDocs} -->
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Argument {
	/// A quoted string value, e.g. `"hello"` or `'world'`.
	String(String),
	/// A numeric value (integer or float), e.g. `42` or `3.14`.
	Number(OrderedFloat),
	/// A boolean value: `true` or `false`.
	Boolean(bool),
}

/// Approximate `f64` equality using epsilon and ULP tolerance (matching
/// `float_cmp::approx_eq!`).
#[inline]
fn approx_eq_f64(a: f64, b: f64, ulps: i64) -> bool {
	if (a - b).abs() <= f64::EPSILON {
		return true;
	}
	if a.is_nan() || b.is_nan() || a.is_infinite() || b.is_infinite() {
		return false;
	}
	if a.is_sign_negative() != b.is_sign_negative() {
		return false;
	}
	let diff = (a.to_bits() as i64).wrapping_sub(b.to_bits() as i64).abs();
	diff <= ulps
}

/// A float wrapper that implements `Eq` via approximate comparison,
/// allowing `Argument` to derive `PartialEq` cleanly.
#[derive(Debug, Clone, Copy)]
pub struct OrderedFloat(pub f64);

impl PartialEq for OrderedFloat {
	fn eq(&self, other: &Self) -> bool {
		approx_eq_f64(self.0, other.0, 4)
	}
}

impl std::fmt::Display for OrderedFloat {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.0)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransformerType {
	/// Trim all whitespace from the start and end of the content.
	Trim,
	/// Trim all whitespace from the start of the content.
	TrimStart,
	/// Trim all whitespace from the end of the content.
	TrimEnd,
	/// Wrap the content in the given string.
	Wrap,
	/// Indent each line with the given string.
	Indent,
	/// Wrap the content in a codeblock with the provided language string.
	CodeBlock,
	/// Wrap the content with inline code `` `content` ``.
	Code,
	/// Replace all instances of the given string with the replacement string.
	Replace,
	/// Add a prefix string before the content.
	Prefix,
	/// Add a suffix string after the content.
	Suffix,
	/// Add a prefix string before each line.
	LinePrefix,
	/// Add a suffix string after each line.
	LineSuffix,
	/// Conditionally include content based on a data value.
	/// If the value at the given dot-separated path is truthy, the content is
	/// included unchanged. Otherwise, the content is replaced with an empty
	/// string.
	If,
}

impl TransformerType {
	/// The canonical camelCase name of every transformer, in documentation
	/// order. Each also accepts a `snake_case` alias (`trim_start`).
	pub const NAMES: [&'static str; 13] = [
		"trim",
		"trimStart",
		"trimEnd",
		"indent",
		"prefix",
		"suffix",
		"linePrefix",
		"lineSuffix",
		"wrap",
		"codeBlock",
		"code",
		"replace",
		"if",
	];
}

impl std::fmt::Display for TransformerType {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Trim => write!(f, "trim"),
			Self::TrimStart => write!(f, "trimStart"),
			Self::TrimEnd => write!(f, "trimEnd"),
			Self::Wrap => write!(f, "wrap"),
			Self::Indent => write!(f, "indent"),
			Self::CodeBlock => write!(f, "codeBlock"),
			Self::Code => write!(f, "code"),
			Self::Replace => write!(f, "replace"),
			Self::Prefix => write!(f, "prefix"),
			Self::Suffix => write!(f, "suffix"),
			Self::LinePrefix => write!(f, "linePrefix"),
			Self::LineSuffix => write!(f, "lineSuffix"),
			Self::If => write!(f, "if"),
		}
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BlockType {
	/// These are the blocks that are used to provide a value to any consumers.
	/// Their names can be referenced by consumers to hoist content. They should
	/// only exist within the confines of a `*.t.md` file.
	///
	/// ```md
	/// <!-- {@exampleProvider} -->
	/// <!-- {/exampleProvider} -->
	/// ```
	Provider,
	/// Consumers are blocks that have their content hoisted from a provider
	/// with the same name. They will be updated to the latest content whenever
	/// the `mdt` command is run.
	///
	/// ```md
	/// <!-- {=exampleConsumer} -->
	/// <!-- {/exampleConsumer} -->
	/// ```
	Consumer,
	/// Inline blocks render minijinja template content directly from the
	/// block's first positional argument (without resolving a provider).
	///
	/// ```md
	/// <!-- {~version:"{{ pkg.version }}"} -->0.0.0<!-- {/version} -->
	/// ```
	Inline,
}

impl std::fmt::Display for BlockType {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Provider => write!(f, "provider"),
			Self::Consumer => write!(f, "consumer"),
			Self::Inline => write!(f, "inline"),
		}
	}
}
