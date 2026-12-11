use serde::Deserialize;
use serde::Serialize;
use tracing::debug;
use tracing::instrument;

use super::MdtError;
use super::MdtResult;
use crate::Position;
use crate::lexer::ParsedTag;
use crate::lexer::TagParseOutcome;
use crate::lexer::parse_tag_comment;
use crate::markdown_scanner::HtmlNode;
use crate::markdown_scanner::scan_markdown_comments;
use crate::patterns::with_pattern_set;
use crate::tokens::Token;
use crate::tokens::TokenGroup;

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
#[instrument(skip(content))]
pub fn parse(content: impl AsRef<str>) -> MdtResult<Vec<Block>> {
	let content = content.as_ref();
	debug!(content_len = content.len(), "parsing markdown");
	let mut builder = BlockBuilder::new();
	scan_markdown_comments(content, |comment, position| {
		if let TagParseOutcome::Recognized { tag, .. } = parse_tag_comment(comment, position, false)
		{
			builder.push_tag(tag);
		}
	});
	builder.finish_strict()
}

/// Parse markdown content and return blocks together with diagnostics.
/// Unlike `parse()`, this does not error on unclosed blocks — instead they
/// are collected as diagnostics.
#[instrument(skip(content))]
pub fn parse_with_diagnostics(
	content: impl AsRef<str>,
) -> MdtResult<(Vec<Block>, Vec<ParseDiagnostic>)> {
	let content = content.as_ref();
	debug!(
		content_len = content.len(),
		"parsing markdown with diagnostics"
	);
	let mut builder = DiagnosticBlockBuilder::new();
	scan_markdown_comments(content, |comment, position| {
		match parse_tag_comment(comment, position, true) {
			TagParseOutcome::Recognized {
				tag,
				unknown_transformers,
			} => {
				for unknown_name in unknown_transformers {
					builder.push_diagnostic(ParseDiagnostic::UnknownTransformer {
						name: unknown_name,
						line: position.start.line,
						column: position.start.column,
					});
				}
				builder.push_tag(tag, None);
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
	Ok(builder.finish())
}

/// Streaming block assembler for strict/lenient parsing (no diagnostics).
pub(crate) struct BlockBuilder {
	pending: Vec<BlockCreator>,
	blocks: Vec<Block>,
}

impl BlockBuilder {
	pub(crate) fn new() -> Self {
		Self {
			pending: Vec::new(),
			blocks: Vec::new(),
		}
	}

	pub(crate) fn push_tag(&mut self, tag: ParsedTag) {
		match tag {
			ParsedTag::Provider {
				name,
				transformers,
				arguments,
				position,
			} => {
				self.pending.push(BlockCreator {
					name,
					r#type: BlockType::Provider,
					opening: position,
					transformers,
					arguments,
				});
			}
			ParsedTag::Consumer {
				name,
				transformers,
				arguments,
				position,
			} => {
				self.pending.push(BlockCreator {
					name,
					r#type: BlockType::Consumer,
					opening: position,
					transformers,
					arguments,
				});
			}
			ParsedTag::Inline {
				name,
				transformers,
				arguments,
				position,
			} => {
				self.pending.push(BlockCreator {
					name,
					r#type: BlockType::Inline,
					opening: position,
					transformers,
					arguments,
				});
			}
			ParsedTag::Close { name, position } => {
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

	pub(crate) fn finish_strict(self) -> MdtResult<Vec<Block>> {
		if let Some(creator) = self.pending.into_iter().next() {
			return Err(MdtError::MissingClosingTag(creator.name));
		}
		Ok(self.blocks)
	}

	pub(crate) fn finish_lenient(self) -> Vec<Block> {
		self.blocks
	}
}

/// Streaming block assembler collecting parse diagnostics in a single pass.
pub(crate) struct DiagnosticBlockBuilder {
	pending: Vec<BlockCreator>,
	blocks: Vec<Block>,
	diagnostics: Vec<ParseDiagnostic>,
	completed_before: Vec<usize>,
}

impl DiagnosticBlockBuilder {
	pub(crate) fn new() -> Self {
		Self {
			pending: Vec::new(),
			blocks: Vec::new(),
			diagnostics: Vec::new(),
			completed_before: Vec::new(),
		}
	}

	pub(crate) fn push_diagnostic(&mut self, diagnostic: ParseDiagnostic) {
		self.diagnostics.push(diagnostic);
	}

	/// Push a parsed tag. When `skip_unmatched_close` returns `true` for a
	/// closing tag's byte offset (used by source scanning for quoted closing
	/// tags in string literals / doc code spans), no `UnmatchedClosingTag`
	/// diagnostic is recorded.
	pub(crate) fn push_tag(
		&mut self,
		tag: ParsedTag,
		skip_unmatched_close: Option<&dyn Fn(usize) -> bool>,
	) {
		let pending_before = self.pending.len();

		match tag {
			ParsedTag::Provider {
				name,
				transformers,
				arguments,
				position,
			} => {
				self.pending.push(BlockCreator {
					name,
					r#type: BlockType::Provider,
					opening: position,
					transformers,
					arguments,
				});
			}
			ParsedTag::Consumer {
				name,
				transformers,
				arguments,
				position,
			} => {
				self.pending.push(BlockCreator {
					name,
					r#type: BlockType::Consumer,
					opening: position,
					transformers,
					arguments,
				});
			}
			ParsedTag::Inline {
				name,
				transformers,
				arguments,
				position,
			} => {
				self.pending.push(BlockCreator {
					name,
					r#type: BlockType::Inline,
					opening: position,
					transformers,
					arguments,
				});
			}
			ParsedTag::Close { name, position } => {
				let Some(idx) = self.pending.iter().rposition(|bc| bc.name == name) else {
					let suppressed =
						skip_unmatched_close.is_some_and(|pred| pred(position.start.offset));
					if !suppressed {
						self.diagnostics.push(ParseDiagnostic::UnmatchedClosingTag {
							name,
							line: position.start.line,
							column: position.start.column,
						});
					}
					return;
				};
				let first_inner_completed = self.completed_before.remove(idx);
				let creator = self.pending.remove(idx);
				let opened_inside =
					|opening: &Position| opening.start.offset > creator.opening.start.offset;
				let inner = self.pending[idx..]
					.iter()
					.map(|inner| (&inner.name, inner.opening))
					.chain(
						self.blocks[first_inner_completed..]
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

		if self.pending.len() > pending_before {
			self.completed_before.push(self.blocks.len());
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

/// Build blocks from already-tokenized groups. This is the shared logic used
/// by both markdown parsing and source file scanning.
pub fn build_blocks_from_groups(token_groups: &[TokenGroup]) -> MdtResult<Vec<Block>> {
	build_blocks_inner(token_groups, false)
}

/// Like `build_blocks_from_groups`, but silently discards unclosed blocks
/// instead of returning an error. Used for source files where HTML comments
/// may appear in string literals without matching close tags.
pub fn build_blocks_from_groups_lenient(token_groups: &[TokenGroup]) -> MdtResult<Vec<Block>> {
	build_blocks_inner(token_groups, true)
}

/// Build blocks from token groups, collecting diagnostics instead of
/// hard-erroring. Unknown transformers and unclosed blocks are reported
/// as diagnostics rather than causing parse failure.
#[allow(clippy::unnecessary_wraps)]
pub fn build_blocks_from_groups_with_diagnostics(
	token_groups: &[TokenGroup],
) -> MdtResult<(Vec<Block>, Vec<ParseDiagnostic>)> {
	let mut builder = DiagnosticBlockBuilder::new();

	for group in token_groups {
		let kind = classify_group_with_diagnostics(group, &mut builder.diagnostics);
		match kind {
			GroupKind::Provider {
				name,
				transformers,
				arguments,
			} => {
				builder.push_tag(
					ParsedTag::Provider {
						name,
						transformers,
						arguments,
						position: group.position,
					},
					None,
				);
			}
			GroupKind::Consumer {
				name,
				transformers,
				arguments,
			} => {
				builder.push_tag(
					ParsedTag::Consumer {
						name,
						transformers,
						arguments,
						position: group.position,
					},
					None,
				);
			}
			GroupKind::Inline {
				name,
				transformers,
				arguments,
			} => {
				builder.push_tag(
					ParsedTag::Inline {
						name,
						transformers,
						arguments,
						position: group.position,
					},
					None,
				);
			}
			GroupKind::Close { name } => {
				builder.push_tag(
					ParsedTag::Close {
						name,
						position: group.position,
					},
					None,
				);
			}
			GroupKind::Unknown => {}
		}
	}

	Ok(builder.finish())
}

fn build_blocks_inner(token_groups: &[TokenGroup], lenient: bool) -> MdtResult<Vec<Block>> {
	let mut builder = BlockBuilder::new();

	for group in token_groups {
		match classify_group(group) {
			GroupKind::Provider {
				name,
				transformers,
				arguments,
			} => {
				builder.push_tag(ParsedTag::Provider {
					name,
					transformers,
					arguments,
					position: group.position,
				});
			}
			GroupKind::Consumer {
				name,
				transformers,
				arguments,
			} => {
				builder.push_tag(ParsedTag::Consumer {
					name,
					transformers,
					arguments,
					position: group.position,
				});
			}
			GroupKind::Inline {
				name,
				transformers,
				arguments,
			} => {
				builder.push_tag(ParsedTag::Inline {
					name,
					transformers,
					arguments,
					position: group.position,
				});
			}
			GroupKind::Close { name } => {
				builder.push_tag(ParsedTag::Close {
					name,
					position: group.position,
				});
			}
			GroupKind::Unknown => {}
		}
	}

	if lenient {
		Ok(builder.finish_lenient())
	} else {
		builder.finish_strict()
	}
}

/// Extract HTML comment nodes from markdown content, ignoring code blocks and
/// inline code spans.
#[allow(clippy::unnecessary_wraps)]
pub fn get_html_nodes(content: impl AsRef<str>) -> MdtResult<Vec<HtmlNode>> {
	let content = content.as_ref();
	let mut html_nodes = Vec::new();
	scan_markdown_comments(content, |slice, position| {
		html_nodes.push(HtmlNode {
			value: slice.to_string(),
			position: Some(position),
		});
	});

	Ok(html_nodes)
}

enum GroupKind {
	Provider {
		name: String,
		transformers: Vec<Transformer>,
		arguments: Vec<String>,
	},
	Consumer {
		name: String,
		transformers: Vec<Transformer>,
		arguments: Vec<String>,
	},
	Inline {
		name: String,
		transformers: Vec<Transformer>,
		arguments: Vec<String>,
	},
	Close {
		name: String,
	},
	Unknown,
}

/// Classify a token group as a provider, consumer, close tag, or unknown.
fn classify_group(group: &TokenGroup) -> GroupKind {
	with_pattern_set(|set| {
		if group.matches_pattern(set.provider()).unwrap_or(false) {
			let (name, transformers, arguments) =
				extract_name_transformers_and_arguments(group, &Token::ProviderTag);
			return GroupKind::Provider {
				name,
				transformers,
				arguments,
			};
		}

		if group.matches_pattern(set.consumer()).unwrap_or(false) {
			let (name, transformers, arguments) =
				extract_name_transformers_and_arguments(group, &Token::ConsumerTag);
			return GroupKind::Consumer {
				name,
				transformers,
				arguments,
			};
		}

		if group.matches_pattern(set.inline()).unwrap_or(false) {
			let (name, transformers, arguments) =
				extract_name_transformers_and_arguments(group, &Token::InlineTag);
			return GroupKind::Inline {
				name,
				transformers,
				arguments,
			};
		}

		if group.matches_pattern(set.closing()).unwrap_or(false) {
			let name = extract_close_name(group);
			return GroupKind::Close { name };
		}

		GroupKind::Unknown
	})
}

/// Like `classify_group` but also collects diagnostics for unknown
/// transformers.
fn classify_group_with_diagnostics(
	group: &TokenGroup,
	diagnostics: &mut Vec<ParseDiagnostic>,
) -> GroupKind {
	with_pattern_set(|set| {
		if group.matches_pattern(set.provider()).unwrap_or(false) {
			let (name, transformers, arguments, unknown) =
				extract_name_transformers_arguments_with_diagnostics(group, &Token::ProviderTag);
			for unknown_name in unknown {
				diagnostics.push(ParseDiagnostic::UnknownTransformer {
					name: unknown_name,
					line: group.position.start.line,
					column: group.position.start.column,
				});
			}
			return GroupKind::Provider {
				name,
				transformers,
				arguments,
			};
		}

		if group.matches_pattern(set.consumer()).unwrap_or(false) {
			let (name, transformers, arguments, unknown) =
				extract_name_transformers_arguments_with_diagnostics(group, &Token::ConsumerTag);
			for unknown_name in unknown {
				diagnostics.push(ParseDiagnostic::UnknownTransformer {
					name: unknown_name,
					line: group.position.start.line,
					column: group.position.start.column,
				});
			}
			return GroupKind::Consumer {
				name,
				transformers,
				arguments,
			};
		}

		if group.matches_pattern(set.inline()).unwrap_or(false) {
			let (name, transformers, arguments, unknown) =
				extract_name_transformers_arguments_with_diagnostics(group, &Token::InlineTag);
			for unknown_name in unknown {
				diagnostics.push(ParseDiagnostic::UnknownTransformer {
					name: unknown_name,
					line: group.position.start.line,
					column: group.position.start.column,
				});
			}
			return GroupKind::Inline {
				name,
				transformers,
				arguments,
			};
		}

		if group.matches_pattern(set.closing()).unwrap_or(false) {
			let name = extract_close_name(group);
			return GroupKind::Close { name };
		}

		GroupKind::Unknown
	})
}

/// Extract the block name, positional arguments, and transformers from a
/// provider or consumer token group.
///
/// Arguments appear as `:STRING` sequences between the block name and the
/// first `|` pipe. Transformers appear after pipes.
fn extract_name_transformers_and_arguments(
	group: &TokenGroup,
	tag_token: &Token,
) -> (String, Vec<Transformer>, Vec<String>) {
	let mut name = String::new();
	let mut transformers = Vec::new();
	let mut arguments = Vec::new();
	let mut found_tag = false;
	let mut found_name = false;
	let mut in_transformers = false;

	let mut iter = group.tokens.iter().peekable();

	while let Some(token) = iter.next() {
		if !found_tag {
			if token.same_type(tag_token) {
				found_tag = true;
			}

			continue;
		}

		if !found_name {
			if let Token::Ident(ident) = token {
				name.clone_from(ident);
				found_name = true;
			}

			continue;
		}

		if !in_transformers {
			match token {
				Token::ArgumentDelimiter => {
					// Skip whitespace before the string value.
					while let Some(Token::Whitespace(_) | Token::Newline) = iter.peek() {
						iter.next();
					}
					if let Some(Token::String(s, _)) = iter.next() {
						arguments.push(s.clone());
					}

					continue;
				}
				Token::Pipe => {
					in_transformers = true;
					if let Some(transformer) = parse_transformer(&mut iter) {
						transformers.push(transformer);
					}

					continue;
				}
				_ => continue,
			}
		}

		if matches!(token, Token::Pipe) {
			if let Some(transformer) = parse_transformer(&mut iter) {
				transformers.push(transformer);
			}
		}
	}

	(name, transformers, arguments)
}

/// Like `extract_name_transformers_and_arguments` but also collects unknown
/// transformer names for diagnostics.
fn extract_name_transformers_arguments_with_diagnostics(
	group: &TokenGroup,
	tag_token: &Token,
) -> (String, Vec<Transformer>, Vec<String>, Vec<String>) {
	let mut name = String::new();
	let mut transformers = Vec::new();
	let mut arguments = Vec::new();
	let mut unknown_transformers = Vec::new();
	let mut found_tag = false;
	let mut found_name = false;
	let mut in_transformers = false;

	let mut iter = group.tokens.iter().peekable();

	while let Some(token) = iter.next() {
		if !found_tag {
			if token.same_type(tag_token) {
				found_tag = true;
			}

			continue;
		}

		if !found_name {
			if let Token::Ident(ident) = token {
				name.clone_from(ident);
				found_name = true;
			}

			continue;
		}

		if !in_transformers {
			match token {
				Token::ArgumentDelimiter => {
					while let Some(Token::Whitespace(_) | Token::Newline) = iter.peek() {
						iter.next();
					}
					if let Some(Token::String(s, _)) = iter.next() {
						arguments.push(s.clone());
					}

					continue;
				}
				Token::Pipe => {
					in_transformers = true;
					match parse_transformer_with_unknown(&mut iter) {
						TransformerParseResult::Ok(transformer) => {
							transformers.push(transformer);
						}
						TransformerParseResult::Unknown(unknown_name) => {
							unknown_transformers.push(unknown_name);
						}
						TransformerParseResult::NoIdent => {}
					}

					continue;
				}
				_ => continue,
			}
		}

		if matches!(token, Token::Pipe) {
			match parse_transformer_with_unknown(&mut iter) {
				TransformerParseResult::Ok(transformer) => transformers.push(transformer),
				TransformerParseResult::Unknown(unknown_name) => {
					unknown_transformers.push(unknown_name);
				}
				TransformerParseResult::NoIdent => {}
			}
		}
	}

	(name, transformers, arguments, unknown_transformers)
}

/// Result of attempting to parse a transformer from the token stream.
enum TransformerParseResult {
	/// Successfully parsed a known transformer.
	Ok(Transformer),
	/// Found an identifier but it wasn't a known transformer name.
	Unknown(String),
	/// No identifier found after pipe.
	NoIdent,
}

/// Parse a transformer, returning information about unknown transformer names.
fn parse_transformer_with_unknown(
	iter: &mut std::iter::Peekable<std::slice::Iter<'_, Token>>,
) -> TransformerParseResult {
	// Skip whitespace
	while let Some(Token::Whitespace(_) | Token::Newline) = iter.peek() {
		iter.next();
	}

	let transformer_name = match iter.next() {
		Some(Token::Ident(name)) => name.clone(),
		_ => return TransformerParseResult::NoIdent,
	};

	let transformer_type = match transformer_name.as_str() {
		"trim" => TransformerType::Trim,
		"trimStart" | "trim_start" => TransformerType::TrimStart,
		"trimEnd" | "trim_end" => TransformerType::TrimEnd,
		"wrap" => TransformerType::Wrap,
		"indent" => TransformerType::Indent,
		"codeblock" | "codeBlock" | "code_block" => TransformerType::CodeBlock,
		"code" => TransformerType::Code,
		"replace" => TransformerType::Replace,
		"prefix" => TransformerType::Prefix,
		"suffix" => TransformerType::Suffix,
		"linePrefix" | "line_prefix" => TransformerType::LinePrefix,
		"lineSuffix" | "line_suffix" => TransformerType::LineSuffix,
		"if" => TransformerType::If,
		_ => return TransformerParseResult::Unknown(transformer_name),
	};

	let args = parse_transformer_args(iter);

	TransformerParseResult::Ok(Transformer {
		r#type: transformer_type,
		args,
	})
}

/// Parse a single transformer from the token stream (after the pipe).
fn parse_transformer(
	iter: &mut std::iter::Peekable<std::slice::Iter<'_, Token>>,
) -> Option<Transformer> {
	match parse_transformer_with_unknown(iter) {
		TransformerParseResult::Ok(transformer) => Some(transformer),
		TransformerParseResult::Unknown(_) | TransformerParseResult::NoIdent => None,
	}
}

/// Parse transformer arguments (`:value` pairs) from the token stream.
fn parse_transformer_args(
	iter: &mut std::iter::Peekable<std::slice::Iter<'_, Token>>,
) -> Vec<Argument> {
	let mut args = Vec::new();

	loop {
		// Skip whitespace
		while let Some(Token::Whitespace(_) | Token::Newline) = iter.peek() {
			iter.next();
		}

		match iter.peek() {
			Some(Token::ArgumentDelimiter) => {
				iter.next(); // consume ':'

				// Skip whitespace
				while let Some(Token::Whitespace(_) | Token::Newline) = iter.peek() {
					iter.next();
				}

				match iter.next() {
					Some(Token::String(s, _)) => args.push(Argument::String(s.clone())),
					Some(Token::Int(n)) => {
						args.push(Argument::Number(OrderedFloat(*n as f64)));
					}
					Some(Token::Float(n)) => {
						args.push(Argument::Number(OrderedFloat(*n)));
					}

					Some(Token::Ident(s)) if s == "true" => args.push(Argument::Boolean(true)),

					Some(Token::Ident(s)) if s == "false" => args.push(Argument::Boolean(false)),
					_ => break,
				}
			}
			_ => break,
		}
	}

	args
}

/// Extract the block name from a close tag token group.
fn extract_close_name(group: &TokenGroup) -> String {
	for token in &group.tokens {
		if let Token::CloseTag = token {
			// The name is the next Ident token after CloseTag
			let mut found_close = false;

			for t in &group.tokens {
				if found_close {
					if let Token::Ident(name) = t {
						return name.clone();
					}
				}

				if matches!(t, Token::CloseTag) {
					found_close = true;
				}
			}
		}
	}

	String::new()
}

struct BlockCreator {
	name: String,
	r#type: BlockType,
	opening: Position,
	transformers: Vec<Transformer>,
	arguments: Vec<String>,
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Argument {
	/// A quoted string value, e.g. `"hello"` or `'world'`.
	String(String),
	/// A numeric value (integer or float), e.g. `42` or `3.14`.
	Number(OrderedFloat),
	/// A boolean value: `true` or `false`.
	Boolean(bool),
}

/// A float wrapper that implements `Eq` via approximate comparison,
/// allowing `Argument` to derive `PartialEq` cleanly.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct OrderedFloat(pub f64);

impl PartialEq for OrderedFloat {
	fn eq(&self, other: &Self) -> bool {
		crate::tokens::approx_eq_f64(self.0, other.0, 4)
	}
}

impl std::fmt::Display for OrderedFloat {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.0)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
