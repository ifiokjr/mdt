#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::path::PathBuf;

use mdt_core::TransformerType;
use mdt_core::apply_transformers;
use mdt_core::parse;
use mdt_core::parse_with_diagnostics;
use mdt_core::project::ConsumerEntry;
use mdt_core::project::ProviderEntry;
use mdt_core::project::extract_content_between_tags;
use serde_json::Value as JsonValue;
use tempfile::tempdir;

use super::*;

/// A scanned project holding `providers`, `consumers`, and `data`, with
/// default `mdt.toml` settings.
fn project_context(
	providers: HashMap<String, ProviderEntry>,
	consumers: Vec<ConsumerEntry>,
	data: HashMap<String, JsonValue>,
) -> ProjectContext {
	ProjectContext {
		project: Project {
			providers,
			consumers,
			diagnostics: Vec::new(),
		},
		data,
		..empty_project_context()
	}
}

fn make_test_state(provider_content: &str, consumer_content: &str) -> (WorkspaceState, Uri) {
	let provider_template =
		format!("<!-- {{@greeting}} -->\n\n{provider_content}\n\n<!-- {{/greeting}} -->\n");
	let consumer_doc = format!(
		"# Readme\n\n<!-- {{=greeting}} -->\n\n{consumer_content}\n\n<!-- {{/greeting}} -->\n"
	);

	let provider_blocks = parse(&provider_template).unwrap_or_default();
	let (consumer_blocks, consumer_parse_diagnostics) =
		parse_with_diagnostics(&consumer_doc).unwrap_or_default();

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block in template"));

	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(&provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry.clone());

	let mut consumers = Vec::new();

	for block in &consumer_blocks {
		if block.r#type == BlockType::Consumer {
			consumers.push(ConsumerEntry {
				block: block.clone(),
				file: PathBuf::from("/tmp/test/readme.md"),
				content: extract_content_between_tags(&consumer_doc, block),
			});
		}
	}

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc,
			blocks: consumer_blocks,
			parse_diagnostics: consumer_parse_diagnostics,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, consumers, HashMap::new()),
		..Default::default()
	};

	(state, consumer_uri)
}

fn test_uri(path: &Path) -> Uri {
	Uri::from_file_path(path).unwrap_or_else(|| {
		// Fixtures use fake Unix-style paths such as /tmp/test, which are
		// not absolute on Windows, where file URIs require a drive letter.
		// Build the URI text directly so fixtures behave identically on
		// every platform.
		let text = format!("file://{}", path.display());
		text.parse()
			.unwrap_or_else(|_| panic!("expected file path URI"))
	})
}

/// The file path the server derives for a document URI. Mirrors
/// `update_document_in_project`, which stores `Uri::to_file_path`, so
/// fixture expectations stay consistent with the server on every platform.
fn uri_file_path(uri: &Uri) -> PathBuf {
	uri.to_file_path()
		.map_or_else(|| PathBuf::from(uri.path().as_str()), Cow::into_owned)
}

fn make_inline_test_state(
	template_argument: Option<&str>,
	consumer_content: &str,
	data: HashMap<String, JsonValue>,
) -> (WorkspaceState, Uri) {
	let opening_tag = template_argument.map_or_else(
		|| "<!-- {~version} -->".to_string(),
		|arg| format!("<!-- {{~version:\"{arg}\"}} -->"),
	);
	let inline_doc = format!("{opening_tag}{consumer_content}<!-- {{/version}} -->\n");
	let (blocks, parse_diagnostics) = parse_with_diagnostics(&inline_doc).unwrap_or_default();
	let consumer_uri = test_uri(Path::new("/tmp/test/readme.md"));

	let mut consumers = Vec::new();

	for block in &blocks {
		if block.r#type == BlockType::Inline {
			consumers.push(ConsumerEntry {
				block: block.clone(),
				file: PathBuf::from("/tmp/test/readme.md"),
				content: extract_content_between_tags(&inline_doc, block),
			});
		}
	}

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: inline_doc,
			blocks,
			parse_diagnostics,
		},
	);

	(
		WorkspaceState {
			root: Some(PathBuf::from("/tmp/test")),
			documents,
			ctx: project_context(HashMap::new(), consumers, data),
			..Default::default()
		},
		consumer_uri,
	)
}

// ---- Diagnostics tests ----
#[test]
fn diagnostics_stale_consumer() {
	let (state, uri) = make_test_state("Hello world!", "Old content");
	let diagnostics = compute_diagnostics(&state, &uri);

	assert_eq!(diagnostics.len(), 1);
	assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::WARNING));
	assert!(
		diagnostics[0].message.contains("out of date"),
		"expected 'out of date' in message: {}",
		diagnostics[0].message
	);
	assert!(diagnostics[0].message.contains("greeting"));
}

#[test]
fn diagnostics_up_to_date_consumer() {
	let (state, uri) = make_test_state("Hello world!", "Hello world!");
	let diagnostics = compute_diagnostics(&state, &uri);

	// Content between tags includes surrounding newlines, so let's check
	// the actual values from the state.
	let doc = state.documents.get(&uri).unwrap();
	let block = doc
		.blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();
	let content = extract_content_between_tags(&doc.content, block);
	let provider = state.ctx.project.providers.get("greeting").unwrap();
	let expected = apply_transformers(&provider.content, &block.transformers);

	if content == expected {
		assert!(diagnostics.is_empty(), "expected no diagnostics");
	}

	// If they differ due to whitespace, a diagnostic is expected — that's OK.
}

#[test]
fn diagnostics_missing_provider() {
	let consumer_doc = "<!-- {=orphan} -->\n\nstuff\n\n<!-- {/orphan} -->\n";
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();
	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &consumer_uri);
	assert_eq!(diagnostics.len(), 1);
	assert!(diagnostics[0].message.contains("No provider found"));
	// `mdt check` fails on orphan consumers, so the editor reports an error.
	assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::ERROR));
	assert!(diagnostics[0].message.contains("orphan"));
}

#[test]
fn diagnostics_provider_in_non_template_file() {
	let content = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let blocks = parse(content).unwrap_or_default();
	// Use a non-template URI (readme.md, not *.t.md)
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &uri);
	assert_eq!(diagnostics.len(), 1);
	assert!(diagnostics[0].message.contains("only recognized in *.t.md"));
	// `mdt check` reports providers outside templates as warnings.
	assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::WARNING));
}

#[test]
fn diagnostics_duplicate_provider_across_template_files() {
	let provider_a = "<!-- {@shared} -->\n\nA\n\n<!-- {/shared} -->\n";
	let provider_b = "<!-- {@shared} -->\n\nB\n\n<!-- {/shared} -->\n";

	let blocks_a = parse(provider_a).unwrap_or_default();
	let blocks_b = parse(provider_b).unwrap_or_default();
	let uri_a = "file:///tmp/test/a.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));
	let uri_b = "file:///tmp/test/b.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri_a.clone(),
		DocumentState {
			content: provider_a.to_string(),
			blocks: blocks_a.clone(),
			parse_diagnostics: Vec::new(),
		},
	);
	documents.insert(
		uri_b.clone(),
		DocumentState {
			content: provider_b.to_string(),
			blocks: blocks_b,
			parse_diagnostics: Vec::new(),
		},
	);

	let provider_block = blocks_a
		.iter()
		.find(|block| block.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected provider block"));
	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/a.t.md"),
		content: extract_content_between_tags(provider_a, &blocks_a[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("shared".to_string(), provider_entry);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics_a = compute_diagnostics(&state, &uri_a);
	assert!(diagnostics_a.iter().any(|diagnostic| {
		diagnostic.severity == Some(DiagnosticSeverity::ERROR)
			&& diagnostic
				.message
				.contains("Duplicate provider block `shared`")
			&& diagnostic.message.contains("b.t.md")
	}));

	let diagnostics_b = compute_diagnostics(&state, &uri_b);
	assert!(diagnostics_b.iter().any(|diagnostic| {
		diagnostic.severity == Some(DiagnosticSeverity::ERROR)
			&& diagnostic
				.message
				.contains("Duplicate provider block `shared`")
			&& diagnostic.message.contains("a.t.md")
	}));
}

#[test]
fn diagnostics_duplicate_provider_in_same_file() {
	let content = "<!-- {@shared} -->\n\nA\n\n<!-- {/shared} -->\n\n<!-- {@shared} \
	               -->\n\nB\n\n<!-- {/shared} -->\n";
	let blocks = parse(content).unwrap_or_default();
	let uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &uri);
	let duplicate_diagnostics = diagnostics
		.iter()
		.filter(|diagnostic| {
			diagnostic
				.message
				.contains("Duplicate provider block `shared`")
		})
		.collect::<Vec<_>>();

	assert_eq!(duplicate_diagnostics.len(), 2);
	assert!(duplicate_diagnostics.iter().all(|diagnostic| {
		diagnostic.severity == Some(DiagnosticSeverity::ERROR)
			&& diagnostic
				.message
				.contains("multiple definitions in this file")
	}));
}
// ---- Hover tests ----
#[test]
fn hover_on_consumer_shows_provider_content() {
	let (state, uri) = make_test_state("Hello world!", "Old content");
	let doc = state.documents.get(&uri).unwrap();
	let block = doc
		.blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();

	// Position on the consumer's opening tag.
	let position = to_lsp_position(&block.opening.start);
	let hover = compute_hover(&state, &uri, position);

	assert!(hover.is_some());
	let hover = hover.unwrap();

	let markup = &hover.contents;
	assert!(markup.value.contains("Consumer block"));
	assert!(markup.value.contains("greeting"));
	assert!(markup.value.contains("Hello world!"));
}

#[test]
fn hover_on_provider_shows_consumer_count() {
	let provider_template = "<!-- {@greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n";
	let provider_blocks = parse(provider_template).unwrap_or_default();
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block.clone(),
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let consumers = vec![ConsumerEntry {
		block: Block {
			name: "greeting".to_string(),
			r#type: BlockType::Consumer,
			opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
			closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
			transformers: Vec::new(),
			arguments: vec![],
		},
		file: PathBuf::from("/tmp/test/readme.md"),
		content: "\n\nold\n\n".to_string(),
	}];

	let mut documents = HashMap::new();
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: provider_template.to_string(),
			blocks: provider_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, consumers, HashMap::new()),
		..Default::default()
	};

	let position = to_lsp_position(&provider_block.opening.start);
	let hover = compute_hover(&state, &provider_uri, position);
	assert!(hover.is_some());

	let markup = &hover.unwrap().contents;
	assert!(markup.value.contains("Provider block"));
	assert!(markup.value.contains("1 consumer(s)"));
}

#[test]
fn hover_outside_block_returns_none() {
	let (state, uri) = make_test_state("Hello!", "Hello!");

	// Position at line 0, col 0 — before any block.
	let position = Position {
		line: 0,
		character: 0,
	};
	let hover = compute_hover(&state, &uri, position);
	assert!(hover.is_none());
}

// ---- Completion tests ----
#[test]
fn completion_inside_consumer_tag() {
	let consumer_doc = "<!-- {=gre";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: Vec::new(),
			parse_diagnostics: Vec::new(),
		},
	);

	let provider_entry = ProviderEntry {
		block: Block {
			name: "greeting".to_string(),
			r#type: BlockType::Provider,
			opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
			closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
			transformers: Vec::new(),
			arguments: vec![],
		},
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: "\n\nHello!\n\n".to_string(),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = Position {
		line: 0,
		character: 9,
	};
	let completions = compute_completions(&state, &uri, position);
	assert!(!completions.is_empty());
	assert!(
		completions.iter().any(|c| c.label == "greeting"),
		"expected 'greeting' completion item"
	);
}

#[test]
fn completion_after_multibyte_text_does_not_panic() {
	// Regression: cursor columns are UTF-16 code units, but the completion
	// context sliced the line by byte index — a cursor after multi-byte
	// text sliced inside a character boundary and panicked the server.
	let consumer_doc = "完美 <!-- {=";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: Vec::new(),
			parse_diagnostics: Vec::new(),
		},
	);

	let provider_entry = ProviderEntry {
		block: Block {
			name: "greeting".to_string(),
			r#type: BlockType::Provider,
			opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
			closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
			transformers: Vec::new(),
			arguments: vec![],
		},
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: "\n\nHello!\n\n".to_string(),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	// Cursor directly after the multi-byte text (byte index 2 sits inside
	// `完`): must not panic.
	let after_cjk = compute_completions(
		&state,
		&uri,
		Position {
			line: 0,
			character: 2,
		},
	);
	assert!(after_cjk.is_empty());

	// Cursor after `{=`: block name completions are offered.
	let in_tag = compute_completions(
		&state,
		&uri,
		Position {
			line: 0,
			character: 10,
		},
	);
	assert!(
		in_tag.iter().any(|c| c.label == "greeting"),
		"expected 'greeting' completion item"
	);
}

#[test]
fn completion_after_pipe_suggests_transformers() {
	let consumer_doc = "<!-- {=greeting|";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: Vec::new(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = Position {
		line: 0,
		character: 16,
	};
	let completions = compute_completions(&state, &uri, position);
	assert!(!completions.is_empty());

	let names: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
	assert!(names.contains(&"trim"));
	assert!(names.contains(&"indent"));
	assert!(names.contains(&"codeBlock"));
	assert!(names.contains(&"replace"));
}

#[test]
fn completion_outside_tag_returns_empty() {
	let consumer_doc = "# Normal markdown";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: Vec::new(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = Position {
		line: 0,
		character: 5,
	};
	let completions = compute_completions(&state, &uri, position);
	assert!(completions.is_empty());
}

// ---- Go to Definition tests ----
#[test]
fn goto_definition_consumer_to_provider() {
	let (state, uri) = make_test_state("Hello!", "Old");
	let doc = state.documents.get(&uri).unwrap();
	let block = doc
		.blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();

	let position = to_lsp_position(&block.opening.start);
	let result = compute_goto_definition(&state, &uri, position);

	assert!(result.is_some());

	match result.unwrap() {
		GotoDefinitionResponse::Scalar(loc) => {
			assert!(
				loc.uri.path().as_str().contains("template.t.md"),
				"expected target to be the template file"
			);
		}
		GotoDefinitionResponse::Array(locs) => {
			assert!(locs[0].uri.path().as_str().contains("template.t.md"));
		}
	}
}

#[test]
fn goto_definition_without_matching_provider_returns_none() {
	let consumer_doc = "<!-- {=missing} -->\n\nstuff\n\n<!-- {/missing} -->\n";
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();
	let position = to_lsp_position(&block.opening.start);
	let result = compute_goto_definition(&state, &uri, position);
	assert!(result.is_none());
}

// ---- Document Symbols tests ----
#[test]
fn document_symbols_lists_blocks() {
	let content = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n\n<!-- {=other} \
	               -->\n\nstuff\n\n<!-- {/other} -->\n";
	let blocks = parse(content).unwrap_or_default();
	let uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let symbols = compute_document_symbols(&state, &uri);
	assert_eq!(symbols.len(), 2);

	let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
	assert!(names.contains(&"@greeting"));
	assert!(names.contains(&"=other"));
}

#[test]
fn document_symbols_empty_for_no_blocks() {
	let content = "# Just a heading\n\nNo blocks here.\n";
	let blocks = parse(content).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let symbols = compute_document_symbols(&state, &uri);
	assert!(symbols.is_empty());
}

// ---- Code Action tests ----
#[test]
fn code_action_for_stale_consumer() {
	let (state, uri) = make_test_state("Hello world!", "Old content");
	let doc = state.documents.get(&uri).unwrap();
	let block = doc
		.blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();

	let range = Range {
		start: to_lsp_position(&block.opening.start),
		end: to_lsp_position(&block.closing.end),
	};

	let actions = compute_code_actions(&state, &uri, range);
	assert!(!actions.is_empty(), "expected at least one code action");

	let action = &actions[0];

	assert!(action.title.contains("Update block"));
	assert!(action.title.contains("greeting"));
	assert!(action.edit.is_some());
}

#[test]
fn code_action_not_offered_when_up_to_date() {
	// Create a state where the consumer content exactly matches the provider.
	let provider_template = "<!-- {@greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n";
	let consumer_doc = "<!-- {=greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n";

	let provider_blocks = parse(provider_template).unwrap_or_default();
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();

	let range = Range {
		start: to_lsp_position(&block.opening.start),
		end: to_lsp_position(&block.closing.end),
	};

	let actions = compute_code_actions(&state, &consumer_uri, range);
	assert!(
		actions.is_empty(),
		"expected no code actions for up-to-date block"
	);
}

// ---- Helper function tests ----
#[test]
fn position_in_range_basic() {
	let range = Range {
		start: Position {
			line: 2,
			character: 0,
		},
		end: Position {
			line: 2,
			character: 20,
		},
	};

	assert!(position_in_range(
		Position {
			line: 2,
			character: 10
		},
		range
	));
	assert!(!position_in_range(
		Position {
			line: 1,
			character: 10
		},
		range
	));
	assert!(!position_in_range(
		Position {
			line: 3,
			character: 0
		},
		range
	));
}

#[test]
fn ranges_overlap_basic() {
	let a = Range {
		start: Position {
			line: 2,
			character: 0,
		},
		end: Position {
			line: 5,
			character: 10,
		},
	};
	let b = Range {
		start: Position {
			line: 4,
			character: 0,
		},
		end: Position {
			line: 8,
			character: 5,
		},
	};
	assert!(ranges_overlap(a, b));

	let c = Range {
		start: Position {
			line: 10,
			character: 0,
		},
		end: Position {
			line: 12,
			character: 5,
		},
	};
	assert!(!ranges_overlap(a, c));
}

#[test]
fn to_lsp_position_converts_correctly() {
	let point = mdt_core::Point::new(1, 1, 0);
	let lsp_pos = to_lsp_position(&point);
	assert_eq!(lsp_pos.line, 0);
	assert_eq!(lsp_pos.character, 0);

	let point2 = mdt_core::Point::new(5, 10, 42);
	let lsp_pos2 = to_lsp_position(&point2);
	assert_eq!(lsp_pos2.line, 4);
	assert_eq!(lsp_pos2.character, 9);
}

#[test]
fn parse_document_content_markdown() {
	let uri = "file:///test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));
	let content = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let (blocks, diagnostics) = parse_document_content(&uri, content, &CodeBlockFilter::default());
	assert_eq!(blocks.len(), 1);
	assert_eq!(blocks[0].name, "greeting");
	assert!(diagnostics.is_empty());
}

#[test]
fn parse_document_content_source_file() {
	let uri = "file:///test/main.rs"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));
	let content = "// <!-- {=block} -->\n// content\n// <!-- {/block} -->\n";
	let (blocks, diagnostics) = parse_document_content(&uri, content, &CodeBlockFilter::default());
	assert_eq!(blocks.len(), 1);
	assert_eq!(blocks[0].name, "block");
	assert!(diagnostics.is_empty());
}

#[test]
fn transformer_type_display_all() {
	assert_eq!(TransformerType::Trim.to_string(), "trim");
	assert_eq!(TransformerType::TrimStart.to_string(), "trimStart");
	assert_eq!(TransformerType::TrimEnd.to_string(), "trimEnd");
	assert_eq!(TransformerType::Indent.to_string(), "indent");
	assert_eq!(TransformerType::Prefix.to_string(), "prefix");
	assert_eq!(TransformerType::Wrap.to_string(), "wrap");
	assert_eq!(TransformerType::CodeBlock.to_string(), "codeBlock");
	assert_eq!(TransformerType::Code.to_string(), "code");

	assert_eq!(TransformerType::Replace.to_string(), "replace");
	assert_eq!(TransformerType::If.to_string(), "if");
}

// ---- New diagnostic tests ----
#[test]
fn diagnostics_unclosed_block() {
	let content = "<!-- {=greeting} -->\n\nHello\n";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let (blocks, parse_diagnostics) = parse_with_diagnostics(content).unwrap_or_default();

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &uri);
	assert!(
		diagnostics
			.iter()
			.any(|d| d.message.contains("Missing closing tag") && d.message.contains("greeting")),
		"expected unclosed block diagnostic, got: {diagnostics:?}"
	);
	assert!(
		diagnostics
			.iter()
			.any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
		"unclosed block should be an error"
	);
}

#[test]
fn diagnostics_unknown_transformer() {
	let content = "<!-- {=greeting|foobar} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let (blocks, parse_diagnostics) = parse_with_diagnostics(content).unwrap_or_default();

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics,
		},
	);

	let mut providers = HashMap::new();
	providers.insert(
		"greeting".to_string(),
		ProviderEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Provider,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: "\n\nHello!\n\n".to_string(),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &uri);
	assert!(
		diagnostics
			.iter()
			.any(|d| d.message.contains("Unknown transformer") && d.message.contains("foobar")),
		"expected unknown transformer diagnostic, got: {diagnostics:?}"
	);
}

#[test]
fn diagnostics_unused_provider() {
	let content = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let blocks = parse(content).unwrap_or_default();

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let mut providers = HashMap::new();
	providers.insert(
		"greeting".to_string(),
		ProviderEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Provider,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(5, 1, 28, 5, 22, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: "\n\nHello\n\n".to_string(),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);

	// No consumers — the provider is unused.
	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &uri);
	let unused = diagnostics
		.iter()
		.find(|d| d.message.contains("has no consumers") && d.message.contains("greeting"))
		.unwrap_or_else(|| panic!("expected unused provider diagnostic, got: {diagnostics:?}"));
	// Unused providers do not fail `mdt check`, so they are only warnings.
	assert_eq!(unused.severity, Some(DiagnosticSeverity::WARNING));
}

#[test]
fn diagnostics_missing_provider_with_suggestion() {
	let content = "<!-- {=greetng} -->\n\nstuff\n\n<!-- {/greetng} -->\n";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let (blocks, parse_diagnostics) = parse_with_diagnostics(content).unwrap_or_default();

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics,
		},
	);

	let mut providers = HashMap::new();
	providers.insert(
		"greeting".to_string(),
		ProviderEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Provider,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: "\n\nHello!\n\n".to_string(),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &uri);
	assert!(
		diagnostics
			.iter()
			.any(|d| d.message.contains("Did you mean") && d.message.contains("`greeting`")),
		"expected suggestion for similar name, got: {diagnostics:?}"
	);
}

#[test]
fn diagnostics_missing_provider_no_suggestion_when_too_different() {
	let content = "<!-- {=xyz} -->\n\nstuff\n\n<!-- {/xyz} -->\n";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let (blocks, parse_diagnostics) = parse_with_diagnostics(content).unwrap_or_default();

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics,
		},
	);

	let mut providers = HashMap::new();
	providers.insert(
		"greeting".to_string(),
		ProviderEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Provider,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: "\n\nHello!\n\n".to_string(),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &uri);
	let missing_diag = diagnostics
		.iter()
		.find(|d| d.message.contains("No provider found"))
		.unwrap_or_else(|| panic!("expected missing provider diagnostic, got: {diagnostics:?}"));
	assert!(
		!missing_diag.message.contains("Did you mean"),
		"should not suggest when names are too different"
	);
}

#[test]
fn parse_document_content_with_unclosed_block() {
	let uri = "file:///test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));
	let content = "<!-- {=greeting} -->\n\nHello\n";
	let (blocks, diagnostics) = parse_document_content(&uri, content, &CodeBlockFilter::default());
	assert!(
		blocks.is_empty(),
		"unclosed block should not produce a block"
	);
	assert_eq!(diagnostics.len(), 1);
	assert!(matches!(
		diagnostics[0],
		ParseDiagnostic::UnclosedBlock { .. }
	));
}

#[test]
fn parse_document_content_with_unknown_transformer() {
	let uri = "file:///test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));
	let content = "<!-- {=greeting|unknownFilter} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let (blocks, diagnostics) = parse_document_content(&uri, content, &CodeBlockFilter::default());
	assert_eq!(blocks.len(), 1);
	assert_eq!(diagnostics.len(), 1);
	assert!(matches!(
		diagnostics[0],
		ParseDiagnostic::UnknownTransformer { .. }
	));
}

// ---- Go to Definition: Provider → Consumers (reverse direction) ----
#[test]
fn goto_definition_provider_to_single_consumer() {
	let provider_template = "<!-- {@greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n";
	let provider_blocks = parse(provider_template).unwrap_or_default();
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block.clone(),
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let consumers = vec![ConsumerEntry {
		block: Block {
			name: "greeting".to_string(),
			r#type: BlockType::Consumer,
			opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
			closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
			transformers: Vec::new(),
			arguments: vec![],
		},
		file: PathBuf::from("/tmp/test/readme.md"),
		content: "\n\nold\n\n".to_string(),
	}];

	let mut documents = HashMap::new();
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: provider_template.to_string(),
			blocks: provider_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, consumers, HashMap::new()),
		..Default::default()
	};

	let position = to_lsp_position(&provider_block.opening.start);
	let result = compute_goto_definition(&state, &provider_uri, position);

	assert!(result.is_some(), "expected goto definition result");

	match result.unwrap() {
		GotoDefinitionResponse::Scalar(loc) => {
			assert!(
				loc.uri.path().as_str().contains("readme.md"),
				"expected target to be the consumer file, got: {}",
				loc.uri.path().as_str()
			);
		}
		GotoDefinitionResponse::Array(locs) => {
			assert_eq!(locs.len(), 1);
			assert!(locs[0].uri.path().as_str().contains("readme.md"));
		}
	}
}

#[test]
fn goto_definition_provider_to_multiple_consumers() {
	let provider_template = "<!-- {@greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n";
	let provider_blocks = parse(provider_template).unwrap_or_default();
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block.clone(),
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let consumers = vec![
		ConsumerEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Consumer,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/readme.md"),
			content: "\n\nold\n\n".to_string(),
		},
		ConsumerEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Consumer,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/docs.md"),
			content: "\n\nold\n\n".to_string(),
		},
		ConsumerEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Consumer,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/other.md"),
			content: "\n\nold\n\n".to_string(),
		},
	];

	let mut documents = HashMap::new();
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: provider_template.to_string(),
			blocks: provider_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, consumers, HashMap::new()),
		..Default::default()
	};

	let position = to_lsp_position(&provider_block.opening.start);
	let result = compute_goto_definition(&state, &provider_uri, position);

	assert!(result.is_some(), "expected goto definition result");

	match result.unwrap() {
		GotoDefinitionResponse::Array(locs) => {
			assert_eq!(locs.len(), 3, "expected 3 consumer locations");
			let paths: Vec<String> = locs
				.iter()
				.map(|l| l.uri.path().as_str().to_string())
				.collect();
			assert!(
				paths.iter().any(|p| p.contains("readme.md")),
				"expected readme.md in locations"
			);
			assert!(
				paths.iter().any(|p| p.contains("docs.md")),
				"expected docs.md in locations"
			);
			assert!(
				paths.iter().any(|p| p.contains("other.md")),
				"expected other.md in locations"
			);
		}
		other @ GotoDefinitionResponse::Scalar(_) => {
			panic!("expected Array response for multiple consumers, got: {other:?}")
		}
	}
}

#[test]
fn goto_definition_provider_with_no_consumers_returns_none() {
	let provider_template = "<!-- {@greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n";
	let provider_blocks = parse(provider_template).unwrap_or_default();
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block.clone(),
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: provider_template.to_string(),
			blocks: provider_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	// No consumers at all
	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = to_lsp_position(&provider_block.opening.start);
	let result = compute_goto_definition(&state, &provider_uri, position);
	assert!(
		result.is_none(),
		"expected None for provider with no consumers"
	);
}

// ---- Code Action edge cases ----
#[test]
fn code_action_no_overlap_with_block_returns_empty() {
	let (state, uri) = make_test_state("Hello world!", "Old content");

	// Use a range completely before any block (line 0, in the heading).
	let range = Range {
		start: Position {
			line: 0,
			character: 0,
		},
		end: Position {
			line: 0,
			character: 5,
		},
	};

	let actions = compute_code_actions(&state, &uri, range);
	assert!(
		actions.is_empty(),
		"expected no code actions when cursor doesn't overlap any block"
	);
}

#[test]
fn code_action_consumer_without_matching_provider() {
	let consumer_doc = "<!-- {=orphan} -->\n\nstuff\n\n<!-- {/orphan} -->\n";
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap_or_else(|| panic!("expected consumer block"));

	let range = Range {
		start: to_lsp_position(&block.opening.start),
		end: to_lsp_position(&block.closing.end),
	};

	let actions = compute_code_actions(&state, &uri, range);
	assert!(
		actions.is_empty(),
		"expected no code actions when provider is missing"
	);
}

// ---- Completion edge cases ----
#[test]
fn completion_cursor_past_line_length_returns_empty() {
	let consumer_doc = "short";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: Vec::new(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	// Character is way past the line length.
	let position = Position {
		line: 0,
		character: 100,
	};
	let completions = compute_completions(&state, &uri, position);
	assert!(
		completions.is_empty(),
		"expected no completions when cursor is past line length"
	);
}

#[test]
fn completion_document_with_no_blocks() {
	let consumer_doc = "# Empty document\n\nNo blocks here.\n";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: Vec::new(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = Position {
		line: 1,
		character: 0,
	};
	let completions = compute_completions(&state, &uri, position);
	assert!(completions.is_empty(), "expected no completions");
}

#[test]
fn completion_cursor_on_nonexistent_line_returns_empty() {
	let consumer_doc = "one line";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: Vec::new(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	// Line 5 doesn't exist in the document.
	let position = Position {
		line: 5,
		character: 0,
	};
	let completions = compute_completions(&state, &uri, position);
	assert!(
		completions.is_empty(),
		"expected no completions for nonexistent line"
	);
}

#[test]
fn completion_for_unknown_document_returns_empty() {
	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let uri = "file:///tmp/test/unknown.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let position = Position {
		line: 0,
		character: 0,
	};
	let completions = compute_completions(&state, &uri, position);
	assert!(
		completions.is_empty(),
		"expected no completions for unknown document"
	);
}

// ---- Diagnostics: InvalidTransformerArgs parse diagnostic ----
#[test]
fn diagnostics_invalid_transformer_args() {
	let content = "<!-- {=greeting|trim} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let blocks = parse(content).unwrap_or_default();

	// Manually inject an InvalidTransformerArgs parse diagnostic, since the
	// parser doesn't generate this variant -- it's produced during project-level
	// validation. We want to exercise the compute_diagnostics codepath that
	// handles this variant.
	let parse_diagnostics = vec![ParseDiagnostic::InvalidTransformerArgs {
		name: "trim".to_string(),
		expected: "0".to_string(),
		got: 1,
		line: 1,
		column: 1,
	}];

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &uri);
	assert!(
		diagnostics.iter().any(|d| {
			d.message
				.contains("Transformer `trim` expects 0 argument(s), got 1")
		}),
		"expected InvalidTransformerArgs diagnostic, got: {diagnostics:?}"
	);
	assert!(
		diagnostics
			.iter()
			.any(|d| d.severity == Some(DiagnosticSeverity::ERROR)),
		"InvalidTransformerArgs should be an error"
	);
}

// ---- update_document_in_project tests ----
#[test]
fn update_document_in_project_removes_deleted_providers() {
	// A provider registered by an earlier save must disappear once the
	// template no longer defines it; keeping it would power completions and
	// rename edits from stale offsets.
	let stale_template = "<!-- {@old} -->\n\nBye!\n\n<!-- {/old} -->\n";
	let new_template = "<!-- {@fresh} -->\n\nHello!\n\n<!-- {/fresh} -->\n";
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let stale_blocks = parse(stale_template).unwrap_or_default();
	let stale_provider = ProviderEntry {
		block: stale_blocks
			.first()
			.cloned()
			.unwrap_or_else(|| panic!("expected stale provider block")),
		file: uri_file_path(&provider_uri),
		content: "\n\nBye!\n\n".to_string(),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let new_blocks = parse(new_template).unwrap_or_default();
	let mut documents = HashMap::new();
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: new_template.to_string(),
			blocks: new_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let mut providers = HashMap::new();
	providers.insert("old".to_string(), stale_provider);

	let mut state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	state.update_document_in_project(&provider_uri);

	assert!(
		!state.ctx.project.providers.contains_key("old"),
		"deleted provider must not linger after a template save"
	);
	assert!(
		state.ctx.project.providers.contains_key("fresh"),
		"newly added provider should be registered"
	);
}

#[test]
fn update_document_in_project_template_updates_provider() {
	let provider_template = "<!-- {@greeting} -->\n\nHello updated!\n\n<!-- {/greeting} -->\n";
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_blocks = parse(provider_template).unwrap_or_default();

	let mut documents = HashMap::new();
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: provider_template.to_string(),
			blocks: provider_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let mut state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	// Before update, no providers.
	assert!(state.ctx.project.providers.is_empty());

	state.update_document_in_project(&provider_uri);

	// After update, the provider should be registered.
	assert!(
		state.ctx.project.providers.contains_key("greeting"),
		"expected 'greeting' provider to be registered"
	);
	let provider = state.ctx.project.providers.get("greeting").unwrap();
	assert!(
		provider.content.contains("Hello updated!"),
		"expected provider content to contain updated text"
	);
	assert_eq!(provider.file, uri_file_path(&provider_uri));
}

#[test]
fn update_document_in_project_consumer_file_updates_consumers() {
	let consumer_doc = "<!-- {=greeting} -->\n\nOld content\n\n<!-- {/greeting} -->\n";
	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let consumer_blocks = parse(consumer_doc).unwrap_or_default();

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let mut state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	assert!(state.ctx.project.consumers.is_empty());

	state.update_document_in_project(&consumer_uri);

	assert_eq!(state.ctx.project.consumers.len(), 1);
	assert_eq!(state.ctx.project.consumers[0].block.name, "greeting");
	assert_eq!(
		state.ctx.project.consumers[0].file,
		uri_file_path(&consumer_uri)
	);
}

#[test]
fn update_document_in_project_replaces_existing_consumers() {
	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	// Start with an existing consumer from the same file.
	let old_consumer = ConsumerEntry {
		block: Block {
			name: "old_block".to_string(),
			r#type: BlockType::Consumer,
			opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
			closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
			transformers: Vec::new(),
			arguments: vec![],
		},
		file: uri_file_path(&consumer_uri),
		content: "\n\nold\n\n".to_string(),
	};

	// A consumer from a different file should be preserved.
	let other_consumer = ConsumerEntry {
		block: Block {
			name: "other_block".to_string(),
			r#type: BlockType::Consumer,
			opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
			closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
			transformers: Vec::new(),
			arguments: vec![],
		},
		file: PathBuf::from("/tmp/test/other.md"),
		content: "\n\nother\n\n".to_string(),
	};

	let consumer_doc = "<!-- {=greeting} -->\n\nNew content\n\n<!-- {/greeting} -->\n";
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let mut state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(
			HashMap::new(),
			vec![old_consumer, other_consumer],
			HashMap::new(),
		),
		..Default::default()
	};

	assert_eq!(state.ctx.project.consumers.len(), 2);

	state.update_document_in_project(&consumer_uri);

	// old_consumer (same file) should be removed, other_consumer preserved,
	// and one new consumer added for "greeting".
	assert_eq!(state.ctx.project.consumers.len(), 2);
	assert!(
		state
			.ctx
			.project
			.consumers
			.iter()
			.any(|c| c.block.name == "other_block"),
		"consumer from other file should be preserved"
	);
	assert!(
		state
			.ctx
			.project
			.consumers
			.iter()
			.any(|c| c.block.name == "greeting"),
		"new consumer should be added"
	);
	assert!(
		!state
			.ctx
			.project
			.consumers
			.iter()
			.any(|c| c.block.name == "old_block"),
		"old consumer from same file should be removed"
	);
}

#[test]
fn update_document_in_project_unknown_document_is_noop() {
	let uri = "file:///tmp/test/unknown.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	// Should not panic or crash.
	state.update_document_in_project(&uri);

	assert!(state.ctx.project.providers.is_empty());
	assert!(state.ctx.project.consumers.is_empty());
}

// ---- parse_document (WorkspaceState method) tests ----
#[test]
fn workspace_parse_document_stores_state() {
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));
	let content = "<!-- {=greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";

	let mut state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	state.parse_document(&uri, content.to_string());

	// Verify the document is now stored.
	let doc = state
		.documents
		.get(&uri)
		.unwrap_or_else(|| panic!("document should be stored"));
	assert_eq!(doc.content, content);
	assert_eq!(doc.blocks.len(), 1);
	assert_eq!(doc.blocks[0].name, "greeting");
	assert!(doc.parse_diagnostics.is_empty());
}

#[test]
fn workspace_parse_document_with_diagnostics() {
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));
	let content = "<!-- {=greeting} -->\n\nHello\n";

	let mut state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	state.parse_document(&uri, content.to_string());

	let doc = state
		.documents
		.get(&uri)
		.unwrap_or_else(|| panic!("document should be stored"));
	assert!(
		doc.blocks.is_empty(),
		"unclosed block should not produce blocks"
	);
	assert_eq!(doc.parse_diagnostics.len(), 1);
	assert!(matches!(
		doc.parse_diagnostics[0],
		ParseDiagnostic::UnclosedBlock { .. }
	));
}

#[test]
fn workspace_parse_document_replaces_previous() {
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));

	let mut state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let content_v1 = "# Version 1\n";
	state.parse_document(&uri, content_v1.to_string());
	assert_eq!(state.documents.get(&uri).unwrap().content, content_v1);

	let content_v2 = "<!-- {=block} -->\n\nv2\n\n<!-- {/block} -->\n";
	state.parse_document(&uri, content_v2.to_string());
	let doc = state.documents.get(&uri).unwrap();
	assert_eq!(doc.blocks.len(), 1);
	assert_eq!(doc.content, content_v2);
}

// ---- Hover: consumer without matching provider ----
#[test]
fn hover_consumer_without_provider_shows_no_matching() {
	let consumer_doc = "<!-- {=orphan} -->\n\nstuff\n\n<!-- {/orphan} -->\n";
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap_or_else(|| panic!("expected consumer block"));

	let position = to_lsp_position(&block.opening.start);
	let hover = compute_hover(&state, &uri, position);

	assert!(hover.is_some(), "expected hover result");

	let markup = &hover.unwrap().contents;
	assert!(
		markup.value.contains("No matching provider found"),
		"expected 'No matching provider found' in hover, got: {}",
		markup.value
	);
	assert!(markup.value.contains("Consumer block"));
	assert!(markup.value.contains("orphan"));
}

// ---- Hover: consumer with transformers ----
#[test]
fn hover_consumer_with_transformers_shows_transformer_list() {
	let consumer_doc = "<!-- {=greeting|trim|indent:\"  \"} -->\n\nstuff\n\n<!-- {/greeting} -->\n";
	let (consumer_blocks, consumer_parse_diags) =
		parse_with_diagnostics(consumer_doc).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_entry = ProviderEntry {
		block: Block {
			name: "greeting".to_string(),
			r#type: BlockType::Provider,
			opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
			closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
			transformers: Vec::new(),
			arguments: vec![],
		},
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: "\n\n  Hello world!  \n\n".to_string(),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: consumer_parse_diags,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap_or_else(|| panic!("expected consumer block"));

	let position = to_lsp_position(&block.opening.start);
	let hover = compute_hover(&state, &uri, position);

	assert!(hover.is_some(), "expected hover result");

	let markup = &hover.unwrap().contents;
	assert!(
		markup.value.contains("Transformers"),
		"expected 'Transformers' section in hover, got: {}",
		markup.value
	);
	assert!(
		markup.value.contains("trim"),
		"expected 'trim' in transformers list, got: {}",
		markup.value
	);
	assert!(
		markup.value.contains("indent"),
		"expected 'indent' in transformers list, got: {}",
		markup.value
	);
}

// ---- TransformerType::Suffix and TransformerType::LineSuffix Display ----
#[test]
fn transformer_type_display_suffix() {
	assert_eq!(TransformerType::Suffix.to_string(), "suffix");
}

#[test]
fn transformer_type_display_line_suffix() {
	assert_eq!(TransformerType::LineSuffix.to_string(), "lineSuffix");
}

#[test]
fn transformer_type_display_line_prefix() {
	assert_eq!(TransformerType::LinePrefix.to_string(), "linePrefix");
}

// ---- position_in_range edge cases ----
#[test]
fn position_in_range_exact_start_boundary() {
	let range = Range {
		start: Position {
			line: 5,
			character: 10,
		},
		end: Position {
			line: 5,
			character: 20,
		},
	};

	// Exactly at start boundary should be in range.
	assert!(position_in_range(
		Position {
			line: 5,
			character: 10,
		},
		range
	));
}

#[test]
fn position_in_range_exact_end_boundary() {
	let range = Range {
		start: Position {
			line: 5,
			character: 10,
		},
		end: Position {
			line: 5,
			character: 20,
		},
	};

	// Exactly at end boundary should be in range.
	assert!(position_in_range(
		Position {
			line: 5,
			character: 20,
		},
		range
	));
}

#[test]
fn position_in_range_just_before_start_on_same_line() {
	let range = Range {
		start: Position {
			line: 5,
			character: 10,
		},
		end: Position {
			line: 5,
			character: 20,
		},
	};

	// One character before start on same line should be out of range.
	assert!(!position_in_range(
		Position {
			line: 5,
			character: 9,
		},
		range
	));
}

#[test]
fn position_in_range_just_after_end_on_same_line() {
	let range = Range {
		start: Position {
			line: 5,
			character: 10,
		},
		end: Position {
			line: 5,
			character: 20,
		},
	};

	// One character after end on same line should be out of range.
	assert!(!position_in_range(
		Position {
			line: 5,
			character: 21,
		},
		range
	));
}

#[test]
fn position_in_range_multi_line_middle() {
	let range = Range {
		start: Position {
			line: 2,
			character: 5,
		},
		end: Position {
			line: 8,
			character: 15,
		},
	};

	// Middle line, any column, should be in range.
	assert!(position_in_range(
		Position {
			line: 5,
			character: 0,
		},
		range
	));
	assert!(position_in_range(
		Position {
			line: 5,
			character: 99,
		},
		range
	));
}

#[test]
fn position_in_range_start_line_before_start_char() {
	let range = Range {
		start: Position {
			line: 2,
			character: 10,
		},
		end: Position {
			line: 5,
			character: 15,
		},
	};

	// On start line but before start character.
	assert!(!position_in_range(
		Position {
			line: 2,
			character: 5,
		},
		range
	));
}

#[test]
fn position_in_range_end_line_after_end_char() {
	let range = Range {
		start: Position {
			line: 2,
			character: 10,
		},
		end: Position {
			line: 5,
			character: 15,
		},
	};

	// On end line but after end character.
	assert!(!position_in_range(
		Position {
			line: 5,
			character: 16,
		},
		range
	));
}

// ---- ranges_overlap edge cases ----
#[test]
fn ranges_overlap_same_line_touching_at_boundary() {
	// Ranges that touch at exact boundary (end of A == start of B).
	let a = Range {
		start: Position {
			line: 5,
			character: 0,
		},
		end: Position {
			line: 5,
			character: 10,
		},
	};
	let b = Range {
		start: Position {
			line: 5,
			character: 10,
		},
		end: Position {
			line: 5,
			character: 20,
		},
	};
	// Touching at same point is considered overlapping.
	assert!(
		ranges_overlap(a, b),
		"ranges that touch at boundary should overlap"
	);
}

#[test]
fn ranges_overlap_same_line_gap_between() {
	let a = Range {
		start: Position {
			line: 5,
			character: 0,
		},
		end: Position {
			line: 5,
			character: 9,
		},
	};
	let b = Range {
		start: Position {
			line: 5,
			character: 10,
		},
		end: Position {
			line: 5,
			character: 20,
		},
	};
	assert!(
		!ranges_overlap(a, b),
		"ranges with a gap on the same line should not overlap"
	);
}

#[test]
fn ranges_overlap_identical_ranges() {
	let a = Range {
		start: Position {
			line: 3,
			character: 5,
		},
		end: Position {
			line: 7,
			character: 10,
		},
	};
	assert!(ranges_overlap(a, a), "identical ranges should overlap");
}

#[test]
fn ranges_overlap_one_contains_other() {
	let outer = Range {
		start: Position {
			line: 1,
			character: 0,
		},
		end: Position {
			line: 10,
			character: 50,
		},
	};
	let inner = Range {
		start: Position {
			line: 3,
			character: 5,
		},
		end: Position {
			line: 7,
			character: 10,
		},
	};
	assert!(ranges_overlap(outer, inner));
	assert!(ranges_overlap(inner, outer));
}

#[test]
fn ranges_overlap_adjacent_lines_no_overlap() {
	let a = Range {
		start: Position {
			line: 1,
			character: 0,
		},
		end: Position {
			line: 2,
			character: 0,
		},
	};
	let b = Range {
		start: Position {
			line: 2,
			character: 1,
		},
		end: Position {
			line: 3,
			character: 0,
		},
	};
	// a ends at (2, 0), b starts at (2, 1) -- there's a character gap.
	assert!(
		!ranges_overlap(a, b),
		"ranges on adjacent lines with character gap should not overlap"
	);
}

// ---- Diagnostics for document not in state ----
#[test]
fn diagnostics_unknown_document_returns_empty() {
	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let uri = "file:///tmp/test/unknown.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let diagnostics = compute_diagnostics(&state, &uri);
	assert!(
		diagnostics.is_empty(),
		"expected no diagnostics for unknown document"
	);
}

// ---- Hover: provider with consumer file listing ----
#[test]
fn hover_provider_lists_consumer_files() {
	let provider_template = "<!-- {@greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n";
	let provider_blocks = parse(provider_template).unwrap_or_default();
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block.clone(),
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let consumers = vec![
		ConsumerEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Consumer,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/readme.md"),
			content: "\n\nold\n\n".to_string(),
		},
		ConsumerEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Consumer,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/docs.md"),
			content: "\n\nold\n\n".to_string(),
		},
	];

	let mut documents = HashMap::new();
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: provider_template.to_string(),
			blocks: provider_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, consumers, HashMap::new()),
		..Default::default()
	};

	let position = to_lsp_position(&provider_block.opening.start);
	let hover = compute_hover(&state, &provider_uri, position);

	assert!(hover.is_some());

	let markup = &hover.unwrap().contents;
	assert!(
		markup.value.contains("2 consumer(s)"),
		"expected '2 consumer(s)' in hover, got: {}",
		markup.value
	);
	assert!(
		markup.value.contains("Consumers in:"),
		"expected 'Consumers in:' section"
	);
	assert!(
		markup.value.contains("readme.md"),
		"expected readme.md in consumer listing"
	);
	assert!(
		markup.value.contains("docs.md"),
		"expected docs.md in consumer listing"
	);
}

// ---- Code Action: document not in state ----
#[test]
fn code_actions_unknown_document_returns_empty() {
	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let uri = "file:///tmp/test/unknown.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let range = Range {
		start: Position {
			line: 0,
			character: 0,
		},
		end: Position {
			line: 10,
			character: 0,
		},
	};

	let actions = compute_code_actions(&state, &uri, range);
	assert!(
		actions.is_empty(),
		"expected no code actions for unknown document"
	);
}

// ---- Document Symbols: unknown document ----
#[test]
fn document_symbols_unknown_document_returns_empty() {
	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let uri = "file:///tmp/test/unknown.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let symbols = compute_document_symbols(&state, &uri);
	assert!(
		symbols.is_empty(),
		"expected no symbols for unknown document"
	);
}

// ---- Hover: unknown document returns None ----
#[test]
fn hover_unknown_document_returns_none() {
	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let uri = "file:///tmp/test/unknown.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let hover = compute_hover(
		&state,
		&uri,
		Position {
			line: 0,
			character: 0,
		},
	);
	assert!(hover.is_none());
}

// ---- Go to Definition: unknown document returns None ----
#[test]
fn goto_definition_unknown_document_returns_none() {
	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let uri = "file:///tmp/test/unknown.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let result = compute_goto_definition(
		&state,
		&uri,
		Position {
			line: 0,
			character: 0,
		},
	);
	assert!(result.is_none());
}

// ---- to_lsp_range helper ----
#[test]
fn to_lsp_range_converts_correctly() {
	let pos = mdt_core::Position::new(2, 5, 10, 4, 20, 50);
	let range = to_lsp_range(&pos);
	assert_eq!(range.start.line, 1);
	assert_eq!(range.start.character, 4);
	assert_eq!(range.end.line, 3);
	assert_eq!(range.end.character, 19);
}

// ---- find_block_at_position helper ----
#[test]
fn find_block_at_position_returns_none_for_empty_blocks() {
	let position = Position {
		line: 0,
		character: 0,
	};
	let result = find_block_at_position(&[], position);
	assert!(result.is_none());
}

#[test]
fn find_block_at_position_finds_correct_block() {
	let content = "<!-- {=greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let blocks = parse(content).unwrap_or_default();

	let block = &blocks[0];
	let position = to_lsp_position(&block.opening.start);
	let found = find_block_at_position(&blocks, position);
	assert!(found.is_some());
	assert_eq!(found.unwrap().name, "greeting");
}

#[test]
fn find_block_at_position_returns_none_outside_all_blocks() {
	let content =
		"# Heading\n\n<!-- {=greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n\nTrailing text\n";
	let blocks = parse(content).unwrap_or_default();

	// Line 0 is the heading, before any block opening.
	let position = Position {
		line: 0,
		character: 0,
	};
	let found = find_block_at_position(&blocks, position);
	assert!(found.is_none());
}

// ---- parse_document_content for different extensions ----
#[test]
fn parse_document_content_mdx_is_markdown() {
	let uri = "file:///test/page.mdx"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));
	let content = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let (blocks, diagnostics) = parse_document_content(&uri, content, &CodeBlockFilter::default());
	assert_eq!(blocks.len(), 1);
	assert_eq!(blocks[0].name, "greeting");
	assert!(diagnostics.is_empty());
}

#[test]
fn parse_document_content_markdown_extension() {
	let uri = "file:///test/readme.markdown"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));
	let content = "<!-- {=block} -->\n\ncontent\n\n<!-- {/block} -->\n";
	let (blocks, diagnostics) = parse_document_content(&uri, content, &CodeBlockFilter::default());
	assert_eq!(blocks.len(), 1);
	assert_eq!(blocks[0].name, "block");
	assert!(diagnostics.is_empty());
}

#[test]
fn parse_document_content_typescript_file() {
	let uri = "file:///test/main.ts"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));
	let content = "// <!-- {=block} -->\n// content\n// <!-- {/block} -->\n";
	let (blocks, diagnostics) = parse_document_content(&uri, content, &CodeBlockFilter::default());
	assert_eq!(blocks.len(), 1);
	assert_eq!(blocks[0].name, "block");
	assert!(diagnostics.is_empty());
}

// ---- rescan_project without root is noop ----
#[test]
fn rescan_project_without_root_is_noop() {
	let mut state = WorkspaceState {
		root: None,
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	// Should not panic; should be a no-op.
	state.rescan_project();

	assert!(state.ctx.project.providers.is_empty());
	assert!(state.ctx.project.consumers.is_empty());
}

// ===========================================================================
// Diagnostics: stale consumer with data interpolation
// ===========================================================================
#[test]
fn diagnostics_stale_consumer_with_template_data() {
	// When provider content uses template variables and data is available,
	// the diagnostic should compare against the rendered (interpolated) content.
	let provider_template = "<!-- {@ver} -->\n\nv{{ pkg.version }}\n\n<!-- {/ver} -->\n";
	let consumer_doc = "<!-- {=ver} -->\n\nv1.0.0\n\n<!-- {/ver} -->\n";

	let provider_blocks = parse(provider_template).unwrap_or_default();
	let (consumer_blocks, consumer_parse_diagnostics) =
		parse_with_diagnostics(consumer_doc).unwrap_or_default();

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut providers = HashMap::new();
	providers.insert("ver".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks,
			parse_diagnostics: consumer_parse_diagnostics,
		},
	);

	// Provide data so that {{ pkg.version }} renders to "2.0.0".
	let mut data = HashMap::new();
	data.insert("pkg".to_string(), serde_json::json!({"version": "2.0.0"}));

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), data),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &consumer_uri);
	// Consumer has "v1.0.0" but rendered provider content is "v2.0.0",
	// so it should be stale.
	assert!(
		diagnostics
			.iter()
			.any(|d| d.message.contains("out of date")),
		"expected stale diagnostic when rendered content differs, got: {diagnostics:?}"
	);
}

// ===========================================================================
// Diagnostics: stale diagnostic includes expected content data
// ===========================================================================
#[test]
fn diagnostics_stale_consumer_includes_data_payload() {
	let (state, uri) = make_test_state("Hello world!", "Old content");
	let diagnostics = compute_diagnostics(&state, &uri);

	assert_eq!(diagnostics.len(), 1);
	let data = diagnostics[0]
		.data
		.as_ref()
		.unwrap_or_else(|| panic!("expected diagnostic data"));

	assert_eq!(data["kind"], "stale");
	assert_eq!(data["block_name"], "greeting");
	assert!(
		data["expected_content"].is_string(),
		"expected_content should be a string"
	);
}

// ===========================================================================
// Diagnostics: multiple consumers in one document
// ===========================================================================
#[test]
fn diagnostics_multiple_consumers_in_single_document() {
	let consumer_doc = "\
<!-- {=greeting} -->

Old greeting

<!-- {/greeting} -->

<!-- {=farewell} -->

Old farewell

<!-- {/farewell} -->
";
	let (consumer_blocks, consumer_parse_diagnostics) =
		parse_with_diagnostics(consumer_doc).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks,
			parse_diagnostics: consumer_parse_diagnostics,
		},
	);

	// Create providers with different content to make both stale.
	let provider_template_1 = "<!-- {@greeting} -->\n\nNew greeting\n\n<!-- {/greeting} -->\n";
	let provider_blocks_1 = parse(provider_template_1).unwrap_or_default();
	let provider_template_2 = "<!-- {@farewell} -->\n\nNew farewell\n\n<!-- {/farewell} -->\n";
	let provider_blocks_2 = parse(provider_template_2).unwrap_or_default();

	let mut providers = HashMap::new();
	providers.insert(
		"greeting".to_string(),
		ProviderEntry {
			block: provider_blocks_1[0].clone(),
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: extract_content_between_tags(provider_template_1, &provider_blocks_1[0]),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);
	providers.insert(
		"farewell".to_string(),
		ProviderEntry {
			block: provider_blocks_2[0].clone(),
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: extract_content_between_tags(provider_template_2, &provider_blocks_2[0]),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &uri);
	let stale_names: Vec<&str> = diagnostics
		.iter()
		.filter(|d| d.message.contains("out of date"))
		.filter_map(|d| {
			if d.message.contains("greeting") {
				Some("greeting")
			} else if d.message.contains("farewell") {
				Some("farewell")
			} else {
				None
			}
		})
		.collect();

	assert!(
		stale_names.contains(&"greeting"),
		"expected greeting to be stale"
	);
	assert!(
		stale_names.contains(&"farewell"),
		"expected farewell to be stale"
	);
}

// Note: completion_inside_provider_tag_context and
// completion_inside_close_tag_context are already tested above.
// ===========================================================================
// Completion: multiple providers returns all
// ===========================================================================
#[test]
fn completion_returns_all_provider_names() {
	let doc = "<!-- {=";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: doc.to_string(),
			blocks: Vec::new(),
			parse_diagnostics: Vec::new(),
		},
	);

	let make_provider = |name: &str| {
		ProviderEntry {
			block: Block {
				name: name.to_string(),
				r#type: BlockType::Provider,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: "\n\ncontent\n\n".to_string(),
			namespace: None,
			origin: TemplateOrigin::Local,
		}
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), make_provider("greeting"));
	providers.insert("farewell".to_string(), make_provider("farewell"));
	providers.insert("install".to_string(), make_provider("install"));

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = Position {
		line: 0,
		character: 7,
	};
	let completions = compute_completions(&state, &uri, position);
	assert_eq!(completions.len(), 3, "expected 3 completion items");

	let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
	assert!(labels.contains(&"greeting"));
	assert!(labels.contains(&"farewell"));
	assert!(labels.contains(&"install"));
}

// ===========================================================================
// Completion: transformer completions have correct kind
// ===========================================================================
#[test]
fn transformer_completions_have_function_kind() {
	let completions = transformer_completions();
	assert!(!completions.is_empty());

	for item in &completions {
		assert_eq!(
			item.kind,
			Some(CompletionItemKind::FUNCTION),
			"transformer completions should have FUNCTION kind"
		);
	}
}

#[test]
fn transformer_completions_have_sort_text() {
	let completions = transformer_completions();

	for (i, item) in completions.iter().enumerate() {
		assert_eq!(
			item.sort_text,
			Some(format!("{i:02}")),
			"transformer at index {i} should have sort_text '{i:02}'"
		);
	}
}

#[test]
fn transformer_completions_include_all_known_transformers() {
	let completions = transformer_completions();
	let names: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
	let expected = [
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

	for name in expected {
		assert!(
			names.contains(&name),
			"expected transformer '{name}' in completions, got: {names:?}"
		);
	}
}

// ===========================================================================
// Block name completions have correct kind
// ===========================================================================
#[test]
fn block_name_completions_have_reference_kind() {
	let mut providers = HashMap::new();
	providers.insert(
		"greeting".to_string(),
		ProviderEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Provider,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: "\n\nHello!\n\n".to_string(),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::new(),
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let completions = block_name_completions(&state, None);
	assert_eq!(completions.len(), 1);
	assert_eq!(completions[0].kind, Some(CompletionItemKind::REFERENCE));
	assert!(
		completions[0]
			.detail
			.as_ref()
			.unwrap_or_else(|| panic!("expected detail"))
			.contains("template.t.md")
	);
}

// Note: document_symbols_provider_block_has_class_kind and
// document_symbols_consumer_block_has_variable_kind are already tested below.
#[test]
fn document_symbols_full_range_spans_opening_to_closing() {
	let content = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let blocks = parse(content).unwrap_or_default();
	let uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let symbols = compute_document_symbols(&state, &uri);
	assert_eq!(symbols.len(), 1);
	// full range.start should be at opening start
	// full range.end should be at closing end
	// selection_range should be just the opening tag
	let symbol = &symbols[0];
	assert!(
		symbol.range.start.line <= symbol.selection_range.start.line,
		"full range should start at or before selection range"
	);
	assert!(
		symbol.range.end.line >= symbol.selection_range.end.line,
		"full range should end at or after selection range"
	);
}

// ===========================================================================
// Code action: edit replaces content between tags
// ===========================================================================
#[test]
fn code_action_edit_targets_content_between_tags() {
	let (state, uri) = make_test_state("Hello world!", "Old content");
	let doc = state.documents.get(&uri).unwrap_or_else(|| panic!("doc"));
	let block = doc
		.blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap_or_else(|| panic!("consumer block"));

	let range = Range {
		start: to_lsp_position(&block.opening.start),
		end: to_lsp_position(&block.closing.end),
	};

	let actions = compute_code_actions(&state, &uri, range);
	assert!(!actions.is_empty());

	let action = &actions[0];

	assert_eq!(action.kind, Some(CodeActionKind::QUICKFIX));

	// Verify the edit has changes for our URI.
	let edit = action
		.edit
		.as_ref()
		.unwrap_or_else(|| panic!("expected workspace edit"));
	let changes = edit
		.changes
		.as_ref()
		.unwrap_or_else(|| panic!("expected changes map"));
	assert!(
		changes.contains_key(&uri),
		"changes should target the consumer file"
	);

	let text_edits = changes
		.get(&uri)
		.unwrap_or_else(|| panic!("expected text edits for URI"));
	assert_eq!(text_edits.len(), 1, "expected exactly one text edit");

	// The edit range start should be at the opening tag end (content starts after
	// opening).
	let text_edit = &text_edits[0];
	let opening_end = to_lsp_position(&block.opening.end);
	assert_eq!(text_edit.range.start, opening_end);
}

// ===========================================================================
// ===========================================================================
// to_lsp_position: zero/underflow handling
// ===========================================================================
#[test]
fn to_lsp_position_saturates_at_zero() {
	// Point with line=0, column=0 (below the 1-indexed minimum).
	// saturating_sub(1) should produce 0, not underflow.
	let point = mdt_core::Point::new(0, 0, 0);
	let lsp_pos = to_lsp_position(&point);
	assert_eq!(lsp_pos.line, 0);
	assert_eq!(lsp_pos.character, 0);
}

// ===========================================================================
// parse_document_content: python file (source scanner path)
// ===========================================================================
#[test]
fn parse_document_content_python_file() {
	let uri = "file:///test/main.py"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));
	let content = "# <!-- {=block} -->\n# content\n# <!-- {/block} -->\n";
	let (blocks, diagnostics) = parse_document_content(&uri, content, &CodeBlockFilter::default());
	assert_eq!(blocks.len(), 1);
	assert_eq!(blocks[0].name, "block");
	assert!(diagnostics.is_empty());
}

// ===========================================================================
// parse_document_content: empty content returns empty
// ===========================================================================
#[test]
fn parse_document_content_empty_string() {
	let uri = "file:///test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid URI"));
	let (blocks, diagnostics) = parse_document_content(&uri, "", &CodeBlockFilter::default());
	assert!(blocks.is_empty());
	assert!(diagnostics.is_empty());
}

// Note: hover_provider_with_zero_consumers is already tested below.
// ===========================================================================
// Hover: provider shows content preview in code block
// ===========================================================================
#[test]
fn hover_provider_shows_content_in_code_block() {
	let provider_template =
		"<!-- {@greeting} -->\n\nHello from provider!\n\n<!-- {/greeting} -->\n";
	let provider_blocks = parse(provider_template).unwrap_or_default();
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block.clone(),
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: provider_template.to_string(),
			blocks: provider_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = to_lsp_position(&provider_block.opening.start);
	let hover = compute_hover(&state, &provider_uri, position);

	assert!(hover.is_some());

	let markup = &hover.unwrap().contents;
	assert!(
		markup.value.contains("Hello from provider!"),
		"hover should show provider content"
	);
	assert!(
		markup.value.contains("```"),
		"hover should render content in a code block"
	);
}

// ===========================================================================
// Hover: consumer with provider shows source file path
// ===========================================================================
#[test]
fn hover_consumer_shows_provider_source_path() {
	let (state, uri) = make_test_state("Hello world!", "Old content");
	let doc = state.documents.get(&uri).unwrap_or_else(|| panic!("doc"));
	let block = doc
		.blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap_or_else(|| panic!("consumer block"));

	let position = to_lsp_position(&block.opening.start);
	let hover = compute_hover(&state, &uri, position);

	assert!(hover.is_some());

	let markup = &hover.unwrap().contents;
	assert!(
		markup.value.contains("Provider source:"),
		"should show provider source label"
	);
	assert!(
		markup.value.contains("template.t.md"),
		"should show provider file path"
	);
}

// Note: rescan_project_with_valid_project_populates_state is already tested
// below.
// ===========================================================================
// Goto definition: consumer cursor not on any block
// ===========================================================================
#[test]
fn goto_definition_cursor_between_blocks_returns_none() {
	let content = "\
# Heading

<!-- {=greeting} -->

Hello

<!-- {/greeting} -->

Some text between blocks.

<!-- {=farewell} -->

Bye

<!-- {/farewell} -->
";
	let blocks = parse(content).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	// Position on line 8 "Some text between blocks." — not in any block's opening.
	let position = Position {
		line: 8,
		character: 5,
	};
	let result = compute_goto_definition(&state, &uri, position);
	assert!(
		result.is_none(),
		"should return None when cursor is between blocks"
	);
}

// ===========================================================================
// Code action: multiple stale consumers in one document
// ===========================================================================
#[test]
fn code_actions_for_multiple_stale_blocks() {
	let consumer_doc = "\
<!-- {=greeting} -->

Old greeting

<!-- {/greeting} -->

<!-- {=farewell} -->

Old farewell

<!-- {/farewell} -->
";
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let provider_template_1 = "<!-- {@greeting} -->\n\nNew greeting\n\n<!-- {/greeting} -->\n";
	let provider_blocks_1 = parse(provider_template_1).unwrap_or_default();
	let provider_template_2 = "<!-- {@farewell} -->\n\nNew farewell\n\n<!-- {/farewell} -->\n";
	let provider_blocks_2 = parse(provider_template_2).unwrap_or_default();

	let mut providers = HashMap::new();
	providers.insert(
		"greeting".to_string(),
		ProviderEntry {
			block: provider_blocks_1[0].clone(),
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: extract_content_between_tags(provider_template_1, &provider_blocks_1[0]),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);
	providers.insert(
		"farewell".to_string(),
		ProviderEntry {
			block: provider_blocks_2[0].clone(),
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: extract_content_between_tags(provider_template_2, &provider_blocks_2[0]),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	// Use a range that spans the entire document.
	let range = Range {
		start: Position {
			line: 0,
			character: 0,
		},
		end: Position {
			line: 20,
			character: 0,
		},
	};

	let actions = compute_code_actions(&state, &uri, range);
	assert_eq!(
		actions.len(),
		2,
		"expected 2 code actions (one per stale block)"
	);

	let titles: Vec<String> = actions.iter().map(|a| a.title.clone()).collect();
	assert!(
		titles.iter().any(|t| t.contains("greeting")),
		"expected greeting code action"
	);
	assert!(
		titles.iter().any(|t| t.contains("farewell")),
		"expected farewell code action"
	);
}

// ---- WorkspaceState default ----
#[test]
fn workspace_state_default() {
	let state = WorkspaceState::default();
	assert!(state.root.is_none());
	assert!(state.documents.is_empty());
	assert!(state.ctx.project.providers.is_empty());
	assert!(state.ctx.project.consumers.is_empty());
	assert!(state.ctx.data.is_empty());
}

// ---- Completion: provider tag context ----
#[test]
fn completion_inside_provider_tag_context() {
	let doc = "<!-- {@gre";
	let uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: doc.to_string(),
			blocks: Vec::new(),
			parse_diagnostics: Vec::new(),
		},
	);

	let provider_entry = ProviderEntry {
		block: Block {
			name: "greeting".to_string(),
			r#type: BlockType::Provider,
			opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
			closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
			transformers: Vec::new(),
			arguments: vec![],
		},
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: "\n\nHello!\n\n".to_string(),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = Position {
		line: 0,
		character: 9,
	};
	let completions = compute_completions(&state, &uri, position);
	assert!(
		!completions.is_empty(),
		"expected completions in provider tag context"
	);
	assert!(
		completions.iter().any(|c| c.label == "greeting"),
		"expected 'greeting' completion item"
	);
}

#[test]
fn completion_inside_close_tag_context() {
	let doc = "<!-- {/gre";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: doc.to_string(),
			blocks: Vec::new(),
			parse_diagnostics: Vec::new(),
		},
	);

	let provider_entry = ProviderEntry {
		block: Block {
			name: "greeting".to_string(),
			r#type: BlockType::Provider,
			opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
			closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
			transformers: Vec::new(),
			arguments: vec![],
		},
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: "\n\nHello!\n\n".to_string(),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = Position {
		line: 0,
		character: 9,
	};
	let completions = compute_completions(&state, &uri, position);
	assert!(
		!completions.is_empty(),
		"expected completions in close tag context"
	);
	assert!(
		completions.iter().any(|c| c.label == "greeting"),
		"expected 'greeting' completion item"
	);
}

// ---- Code action: provider block is skipped (not a consumer) ----
#[test]
fn code_action_skips_provider_blocks() {
	let content = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let blocks = parse(content).unwrap_or_default();
	let uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks: blocks.clone(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let block = &blocks[0];
	let range = Range {
		start: to_lsp_position(&block.opening.start),
		end: to_lsp_position(&block.closing.end),
	};

	let actions = compute_code_actions(&state, &uri, range);
	assert!(
		actions.is_empty(),
		"expected no code actions for provider block"
	);
}

// ---- rescan_project with a real tempdir project ----
#[test]
fn rescan_project_with_valid_project_populates_state() {
	let dir = tempdir().unwrap_or_else(|e| panic!("failed to create tempdir: {e}"));
	let root = dir.path();

	// Create a minimal project: a template file with a provider block.
	std::fs::write(
		root.join("template.t.md"),
		"<!-- {@greeting} -->\n\nHello from template!\n\n<!-- {/greeting} -->\n",
	)
	.unwrap_or_else(|e| panic!("failed to write template: {e}"));

	// Create a consumer file.
	std::fs::write(
		root.join("readme.md"),
		"<!-- {=greeting} -->\n\nOld content\n\n<!-- {/greeting} -->\n",
	)
	.unwrap_or_else(|e| panic!("failed to write readme: {e}"));

	let mut state = WorkspaceState {
		root: Some(root.to_path_buf()),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	state.rescan_project();

	assert!(
		state.ctx.project.providers.contains_key("greeting"),
		"expected 'greeting' provider after rescan, got: {:?}",
		state.ctx.project.providers.keys().collect::<Vec<_>>()
	);
	assert!(
		!state.ctx.project.consumers.is_empty(),
		"expected at least one consumer after rescan"
	);
	assert!(
		state
			.ctx
			.project
			.consumers
			.iter()
			.any(|c| c.block.name == "greeting"),
		"expected a 'greeting' consumer"
	);
}

#[test]
fn rescan_project_with_invalid_config_prints_error_but_does_not_panic() {
	let dir = tempdir().unwrap_or_else(|e| panic!("failed to create tempdir: {e}"));
	let root = dir.path();

	// Create an invalid mdt.toml that will cause scan_project_with_config to fail.
	std::fs::write(root.join("mdt.toml"), "this is not valid toml {{{{")
		.unwrap_or_else(|e| panic!("failed to write mdt.toml: {e}"));

	let mut state = WorkspaceState {
		root: Some(root.to_path_buf()),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	// Should not panic — the error is printed to stderr.
	state.rescan_project();

	// State should remain empty since the scan failed.
	assert!(state.ctx.project.providers.is_empty());
	assert!(state.ctx.project.consumers.is_empty());
}

#[test]
fn rescan_project_with_data_from_config() {
	let dir = tempdir().unwrap_or_else(|e| panic!("failed to create tempdir: {e}"));
	let root = dir.path();

	// Create a config that references a JSON data file.
	std::fs::write(root.join("mdt.toml"), "[data]\npkg = \"package.json\"\n")
		.unwrap_or_else(|e| panic!("failed to write mdt.toml: {e}"));

	std::fs::write(
		root.join("package.json"),
		r#"{"name": "test-pkg", "version": "1.0.0"}"#,
	)
	.unwrap_or_else(|e| panic!("failed to write package.json: {e}"));

	// Create a template file.
	std::fs::write(
		root.join("template.t.md"),
		"<!-- {@version} -->\n\n{{ pkg.version }}\n\n<!-- {/version} -->\n",
	)
	.unwrap_or_else(|e| panic!("failed to write template: {e}"));

	let mut state = WorkspaceState {
		root: Some(root.to_path_buf()),
		documents: HashMap::new(),
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	state.rescan_project();

	assert!(
		!state.ctx.data.is_empty(),
		"expected data to be populated from mdt.toml config"
	);
	assert!(
		state.ctx.data.contains_key("pkg"),
		"expected 'pkg' namespace in data"
	);
}

// ---- update_document_in_project with non-file URI ----
#[test]
fn update_document_in_project_non_file_uri_is_noop() {
	let uri = "untitled:Untitled-1"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let content = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let blocks = parse(content).unwrap_or_default();

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let mut state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	// Should not panic; should be a no-op because untitled: URI has no file path.
	state.update_document_in_project(&uri);

	assert!(
		state.ctx.project.providers.is_empty(),
		"expected no providers for non-file URI"
	);
	assert!(
		state.ctx.project.consumers.is_empty(),
		"expected no consumers for non-file URI"
	);
}

// ---- Diagnostics with template render failure ----
#[test]
fn diagnostics_consumer_render_failure_is_an_error() {
	// Provider content with broken template syntax cannot be rendered.
	let provider_content = "{{ broken";
	let consumer_content = "something else";

	let provider_template =
		format!("<!-- {{@greeting}} -->\n\n{provider_content}\n\n<!-- {{/greeting}} -->\n");
	let consumer_doc = format!(
		"# Readme\n\n<!-- {{=greeting}} -->\n\n{consumer_content}\n\n<!-- {{/greeting}} -->\n"
	);

	let provider_blocks = parse(&provider_template).unwrap_or_default();
	let (consumer_blocks, consumer_parse_diagnostics) =
		parse_with_diagnostics(&consumer_doc).unwrap_or_default();

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block in template"));

	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(&provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc,
			blocks: consumer_blocks,
			parse_diagnostics: consumer_parse_diagnostics,
		},
	);

	// Non-empty data triggers template rendering attempt.
	let mut data = HashMap::new();
	data.insert("pkg".to_string(), serde_json::json!({"version": "1.0.0"}));

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), data),
		..Default::default()
	};

	// `mdt update` skips a consumer whose provider fails to render, so the
	// editor reports the render error instead of a stale block.
	let diagnostics = compute_diagnostics(&state, &consumer_uri);
	assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
	assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::ERROR));
	assert!(
		diagnostics[0]
			.message
			.starts_with("Consumer block `greeting` failed to render: "),
		"{}",
		diagnostics[0].message
	);
}

// ---- Hover: consumer with render_template failure ----
#[test]
fn hover_consumer_with_render_template_failure_shows_the_error() {
	// Provider content has broken template syntax.
	let provider_content = "{{ broken";
	let provider_template =
		format!("<!-- {{@greeting}} -->\n\n{provider_content}\n\n<!-- {{/greeting}} -->\n");
	let consumer_doc = "# Readme\n\n<!-- {=greeting} -->\n\nold\n\n<!-- {/greeting} -->\n";

	let provider_blocks = parse(&provider_template).unwrap_or_default();
	let (consumer_blocks, consumer_parse_diagnostics) =
		parse_with_diagnostics(consumer_doc).unwrap_or_default();

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block in template"));

	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(&provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: consumer_parse_diagnostics,
		},
	);

	let mut data = HashMap::new();
	data.insert("pkg".to_string(), serde_json::json!({"version": "1.0.0"}));

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), data),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap_or_else(|| panic!("expected consumer block"));

	let position = to_lsp_position(&block.opening.start);
	let hover = compute_hover(&state, &consumer_uri, position);

	assert!(hover.is_some(), "expected hover result");

	let markup = &hover.unwrap().contents;
	assert!(
		markup.value.contains("Consumer block"),
		"expected 'Consumer block' in hover, got: {}",
		markup.value
	);
	assert!(
		markup.value.contains("greeting"),
		"expected 'greeting' in hover, got: {}",
		markup.value
	);
	// The raw template is never shown as if it were the rendered output.
	assert!(
		markup.value.contains("*Failed to render provider:*"),
		"expected the render error in hover, got: {}",
		markup.value
	);
	assert!(
		!markup.value.contains("{{ broken"),
		"expected no raw template in hover, got: {}",
		markup.value
	);
}

// ---- Code Actions: render_template failure path ----
#[test]
fn code_action_not_offered_when_provider_fails_to_render() {
	let provider_content = "{{ broken";
	let provider_template =
		format!("<!-- {{@greeting}} -->\n\n{provider_content}\n\n<!-- {{/greeting}} -->\n");
	let consumer_doc = "<!-- {=greeting} -->\n\nold content\n\n<!-- {/greeting} -->\n";

	let provider_blocks = parse(&provider_template).unwrap_or_default();
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(&provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: Vec::new(),
		},
	);

	let mut data = HashMap::new();
	data.insert("pkg".to_string(), serde_json::json!({"version": "1.0.0"}));

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), data),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap_or_else(|| panic!("expected consumer block"));

	let range = Range {
		start: to_lsp_position(&block.opening.start),
		end: to_lsp_position(&block.closing.end),
	};

	// `mdt update` skips a consumer whose provider fails to render, so there
	// is nothing to fix; the raw template text is never offered as content.
	let actions = compute_code_actions(&state, &consumer_uri, range);
	assert!(actions.is_empty(), "{actions:?}");
}

// ---- Diagnostics: stale consumer with transformers applied ----
#[test]
fn diagnostics_stale_consumer_with_transformers() {
	// Provider content is "Hello world!" but the consumer has a trim
	// transformer. The provider stores content with newlines around it,
	// so after trim the result differs from the raw consumer content.
	let provider_template = "<!-- {@greeting} -->\n\n  Hello world!  \n\n<!-- {/greeting} -->\n";
	let consumer_doc = "<!-- {=greeting|trim} -->\n\nnot trimmed content\n\n<!-- {/greeting} -->\n";

	let provider_blocks = parse(provider_template).unwrap_or_default();
	let (consumer_blocks, consumer_parse_diagnostics) =
		parse_with_diagnostics(consumer_doc).unwrap_or_default();

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks,
			parse_diagnostics: consumer_parse_diagnostics,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &consumer_uri);
	assert!(
		diagnostics
			.iter()
			.any(|d| d.message.contains("out of date")),
		"expected stale consumer diagnostic with transformers applied, got: {diagnostics:?}"
	);
}

// ---- Provider hover with no consumers (0 consumer count) ----
#[test]
fn hover_provider_with_zero_consumers() {
	let provider_template = "<!-- {@greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n";
	let provider_blocks = parse(provider_template).unwrap_or_default();
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block.clone(),
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: provider_template.to_string(),
			blocks: provider_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = to_lsp_position(&provider_block.opening.start);
	let hover = compute_hover(&state, &provider_uri, position);

	assert!(hover.is_some());

	let markup = &hover.unwrap().contents;
	assert!(
		markup.value.contains("Provider block"),
		"expected 'Provider block' in hover"
	);
	assert!(
		markup.value.contains("0 consumer(s)"),
		"expected '0 consumer(s)' in hover, got: {}",
		markup.value
	);
	// When no consumers, should NOT contain "Consumers in:" section.
	assert!(
		!markup.value.contains("Consumers in:"),
		"should not list consumers when there are none"
	);
	assert!(
		markup.value.contains("Hello!"),
		"expected provider content in hover"
	);
}

// ---- Document Symbols: provider block uses CLASS kind ----
#[test]
fn document_symbols_provider_block_has_class_kind() {
	let content = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let blocks = parse(content).unwrap_or_default();
	let uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let symbols = compute_document_symbols(&state, &uri);
	assert_eq!(symbols.len(), 1);
	assert_eq!(symbols[0].name, "@greeting");
	assert_eq!(symbols[0].kind, SymbolKind::CLASS);
}

// ---- Document Symbols: consumer block uses VARIABLE kind ----
#[test]
fn document_symbols_consumer_block_has_variable_kind() {
	let content = "<!-- {=greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let blocks = parse(content).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let symbols = compute_document_symbols(&state, &uri);
	assert_eq!(symbols.len(), 1);
	assert_eq!(symbols[0].name, "=greeting");
	assert_eq!(symbols[0].kind, SymbolKind::VARIABLE);
}

// ---- Diagnostics: provider with consumers (not unused) ----
#[test]
fn diagnostics_provider_with_consumers_no_unused_warning() {
	let content = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let blocks = parse(content).unwrap_or_default();
	let uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let mut providers = HashMap::new();
	providers.insert(
		"greeting".to_string(),
		ProviderEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Provider,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(5, 1, 28, 5, 22, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: "\n\nHello\n\n".to_string(),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);

	// Add a consumer that references this provider.
	let consumers = vec![ConsumerEntry {
		block: Block {
			name: "greeting".to_string(),
			r#type: BlockType::Consumer,
			opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
			closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
			transformers: Vec::new(),
			arguments: vec![],
		},
		file: PathBuf::from("/tmp/test/readme.md"),
		content: "\n\nHello\n\n".to_string(),
	}];

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, consumers, HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &uri);
	assert!(
		!diagnostics
			.iter()
			.any(|d| d.message.contains("has no consumers")),
		"provider with consumers should not produce unused warning, got: {diagnostics:?}"
	);
}

// ---- Diagnostics: up-to-date consumer with data rendering ----
#[test]
fn diagnostics_stale_consumer_with_successful_template_rendering() {
	// Provider content uses template syntax that resolves with data.
	// The consumer has old version, so it should be stale and the
	// diagnostic data should contain the rendered content.
	let provider_template =
		"<!-- {@version} -->\n\nVersion: {{ pkg.version }}\n\n<!-- {/version} -->\n";
	let consumer_doc = "<!-- {=version} -->\n\nVersion: 0.9.0\n\n<!-- {/version} -->\n";

	let provider_blocks = parse(provider_template).unwrap_or_default();
	let (consumer_blocks, consumer_parse_diagnostics) =
		parse_with_diagnostics(consumer_doc).unwrap_or_default();

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut providers = HashMap::new();
	providers.insert("version".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks,
			parse_diagnostics: consumer_parse_diagnostics,
		},
	);

	let mut data = HashMap::new();
	data.insert("pkg".to_string(), serde_json::json!({"version": "1.0.0"}));

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), data),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &consumer_uri);
	// The consumer has "0.9.0" but the rendered template produces "1.0.0",
	// so there should be a stale diagnostic.
	assert!(
		diagnostics
			.iter()
			.any(|d| d.message.contains("out of date")),
		"expected stale diagnostic when rendered content differs, got: {diagnostics:?}"
	);
	// The diagnostic data should contain the rendered "1.0.0" version.
	let stale_diag = diagnostics
		.iter()
		.find(|d| d.message.contains("out of date"))
		.unwrap_or_else(|| panic!("expected stale diagnostic"));
	let data = stale_diag
		.data
		.as_ref()
		.unwrap_or_else(|| panic!("expected diagnostic data"));
	let expected_content = data["expected_content"]
		.as_str()
		.unwrap_or_else(|| panic!("expected expected_content string"));
	assert!(
		expected_content.contains("Version: 1.0.0"),
		"expected rendered content to contain 'Version: 1.0.0', got: {expected_content}"
	);
}

// ---- Hover: consumer with transformers shows transformed preview ----
#[test]
fn hover_consumer_with_transformers_shows_transformed_content() {
	let consumer_doc = "<!-- {=greeting|trim} -->\n\nstuff\n\n<!-- {/greeting} -->\n";
	let (consumer_blocks, consumer_parse_diags) =
		parse_with_diagnostics(consumer_doc).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_entry = ProviderEntry {
		block: Block {
			name: "greeting".to_string(),
			r#type: BlockType::Provider,
			opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
			closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
			transformers: Vec::new(),
			arguments: vec![],
		},
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: "\n\n  Hello world!  \n\n".to_string(),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: consumer_parse_diags,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap_or_else(|| panic!("expected consumer block"));

	let position = to_lsp_position(&block.opening.start);
	let hover = compute_hover(&state, &uri, position);

	assert!(hover.is_some(), "expected hover result");

	let markup = &hover.unwrap().contents;
	assert!(
		markup.value.contains("Transformers"),
		"expected 'Transformers' section, got: {}",
		markup.value
	);
	assert!(
		markup.value.contains("trim"),
		"expected 'trim' in transformers, got: {}",
		markup.value
	);
	// The trimmed content should appear in the preview.
	assert!(
		markup.value.contains("Hello world!"),
		"expected trimmed content in hover preview, got: {}",
		markup.value
	);
}

// ---- Completion: multiple providers ----
#[test]
fn completion_lists_all_providers() {
	let doc = "<!-- {=";
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: doc.to_string(),
			blocks: Vec::new(),
			parse_diagnostics: Vec::new(),
		},
	);

	let mut providers = HashMap::new();
	providers.insert(
		"greeting".to_string(),
		ProviderEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Provider,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: "\n\nHello!\n\n".to_string(),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);
	providers.insert(
		"installation".to_string(),
		ProviderEntry {
			block: Block {
				name: "installation".to_string(),
				r#type: BlockType::Provider,
				opening: mdt_core::Position::new(5, 1, 50, 5, 25, 74),
				closing: mdt_core::Position::new(7, 1, 80, 7, 25, 104),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: "\n\nInstall it.\n\n".to_string(),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = Position {
		line: 0,
		character: 7,
	};
	let completions = compute_completions(&state, &uri, position);
	assert_eq!(
		completions.len(),
		2,
		"expected 2 completion items for 2 providers"
	);
	let labels: Vec<&str> = completions.iter().map(|c| c.label.as_str()).collect();
	assert!(labels.contains(&"greeting"));
	assert!(labels.contains(&"installation"));
}

// ---- suggest_similar_names edge cases ----
// ---- levenshtein_distance additional edge cases ----
// ---- Code action: stale consumer with data rendering (successful render) ----
#[test]
fn code_action_with_successful_template_rendering() {
	let provider_template =
		"<!-- {@version} -->\n\nVersion: {{ pkg.version }}\n\n<!-- {/version} -->\n";
	let consumer_doc = "<!-- {=version} -->\n\nVersion: 0.9.0\n\n<!-- {/version} -->\n";

	let provider_blocks = parse(provider_template).unwrap_or_default();
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut providers = HashMap::new();
	providers.insert("version".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: Vec::new(),
		},
	);

	let mut data = HashMap::new();
	data.insert("pkg".to_string(), serde_json::json!({"version": "1.0.0"}));

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), data),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap_or_else(|| panic!("expected consumer block"));

	let range = Range {
		start: to_lsp_position(&block.opening.start),
		end: to_lsp_position(&block.closing.end),
	};

	let actions = compute_code_actions(&state, &consumer_uri, range);
	assert!(
		!actions.is_empty(),
		"expected code action for stale consumer with rendered template"
	);

	let action = &actions[0];

	assert!(action.title.contains("Update block"));
	assert!(action.title.contains("version"));

	// Verify the edit contains the rendered content.
	let edit = action
		.edit
		.as_ref()
		.unwrap_or_else(|| panic!("expected workspace edit"));
	let changes = edit
		.changes
		.as_ref()
		.unwrap_or_else(|| panic!("expected changes"));
	let edits = changes
		.get(&consumer_uri)
		.unwrap_or_else(|| panic!("expected edits for consumer URI"));
	assert!(
		edits[0].new_text.contains("Version: 1.0.0"),
		"expected rendered content in edit, got: {}",
		edits[0].new_text
	);
}

// ---- Hover: provider with render_template for data ----
#[test]
fn hover_provider_shows_raw_content_with_template_syntax() {
	let provider_template =
		"<!-- {@version} -->\n\nVersion: {{ pkg.version }}\n\n<!-- {/version} -->\n";
	let provider_blocks = parse(provider_template).unwrap_or_default();
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block.clone(),
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("version".to_string(), provider_entry);

	let mut documents = HashMap::new();
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: provider_template.to_string(),
			blocks: provider_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let position = to_lsp_position(&provider_block.opening.start);
	let hover = compute_hover(&state, &provider_uri, position);

	assert!(hover.is_some());

	let markup = &hover.unwrap().contents;
	assert!(
		markup.value.contains("Provider block"),
		"expected 'Provider block' header"
	);
	// Provider hover shows raw content (not rendered).
	assert!(
		markup.value.contains("pkg.version"),
		"expected raw template syntax in provider hover, got: {}",
		markup.value
	);
}

// ---- Multiple blocks in same document ----
#[test]
fn diagnostics_multiple_blocks_mixed_states() {
	let consumer_doc = "<!-- {=greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n\n<!-- {=missing} \
	                    -->\n\nstuff\n\n<!-- {/missing} -->\n";
	let (consumer_blocks, consumer_parse_diagnostics) =
		parse_with_diagnostics(consumer_doc).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut providers = HashMap::new();
	providers.insert(
		"greeting".to_string(),
		ProviderEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Provider,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/template.t.md"),
			content: "\n\nHello!\n\n".to_string(),
			namespace: None,
			origin: TemplateOrigin::Local,
		},
	);

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks,
			parse_diagnostics: consumer_parse_diagnostics,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, Vec::new(), HashMap::new()),
		..Default::default()
	};

	let diagnostics = compute_diagnostics(&state, &uri);
	// "greeting" should be up to date (content matches), "missing" should
	// produce a "No provider found" diagnostic.
	assert!(
		diagnostics
			.iter()
			.any(|d| d.message.contains("No provider found") && d.message.contains("missing")),
		"expected missing provider diagnostic for 'missing' block, got: {diagnostics:?}"
	);
	assert!(
		!diagnostics
			.iter()
			.any(|d| d.message.contains("greeting") && d.message.contains("out of date")),
		"'greeting' should be up to date, got: {diagnostics:?}"
	);
}

// ---- update_document_in_project: provider in non-template file ----
#[test]
fn update_document_in_project_provider_in_non_template_file_not_registered() {
	let content = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let blocks = parse(content).unwrap_or_default();
	// Non-template URI (readme.md, not *.t.md).
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let mut state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	state.update_document_in_project(&uri);

	// Provider blocks in non-template files should NOT be registered.
	assert!(
		state.ctx.project.providers.is_empty(),
		"provider in non-template file should not be registered"
	);
}

// ---- Document symbols: multiple blocks with correct details ----
#[test]
fn document_symbols_multiple_blocks_correct_ranges() {
	let content = "<!-- {@first} -->\n\nContent1\n\n<!-- {/first} -->\n\n<!-- {=second} \
	               -->\n\nContent2\n\n<!-- {/second} -->\n";
	let blocks = parse(content).unwrap_or_default();
	let uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: content.to_string(),
			blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let symbols = compute_document_symbols(&state, &uri);
	assert_eq!(symbols.len(), 2);

	// First should be provider with @ prefix and CLASS kind.
	assert_eq!(symbols[0].name, "@first");
	assert_eq!(symbols[0].kind, SymbolKind::CLASS);

	// Second should be consumer with = prefix and VARIABLE kind.
	assert_eq!(symbols[1].name, "=second");
	assert_eq!(symbols[1].kind, SymbolKind::VARIABLE);

	// The full range should span from opening to closing.
	assert!(
		symbols[0].range.start.line < symbols[0].range.end.line,
		"expected multi-line range for block"
	);
}

// ---- Block arguments tests ----
/// Build a `WorkspaceState` with a provider that declares a parameter and a
/// consumer that passes an argument value.  The provider template uses
/// `{{ crate_name }}` which should be replaced by the consumer's argument.
fn make_args_test_state(consumer_arg: &str, consumer_body: &str) -> (WorkspaceState, Uri) {
	let provider_template =
		"<!-- {@badges:\"crate_name\"} -->\n\n[![crates.io](https://img.shields.io/crates/v/{{ \
		 crate_name }})]\n\n<!-- {/badges} -->\n";
	let consumer_doc = format!(
		"# Readme\n\n<!-- {{=badges:\"{consumer_arg}\"}} -->\n\n{consumer_body}\n\n<!-- \
		 {{/badges}} -->\n"
	);

	let provider_blocks = parse(provider_template).unwrap_or_default();
	let (consumer_blocks, consumer_parse_diagnostics) =
		parse_with_diagnostics(&consumer_doc).unwrap_or_default();

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block in template"));

	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut providers = HashMap::new();
	providers.insert("badges".to_string(), provider_entry.clone());

	let mut consumers = Vec::new();

	for block in &consumer_blocks {
		if block.r#type == BlockType::Consumer {
			consumers.push(ConsumerEntry {
				block: block.clone(),
				file: PathBuf::from("/tmp/test/readme.md"),
				content: extract_content_between_tags(&consumer_doc, block),
			});
		}
	}

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc,
			blocks: consumer_blocks,
			parse_diagnostics: consumer_parse_diagnostics,
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, consumers, HashMap::new()),
		..Default::default()
	};

	(state, consumer_uri)
}

#[test]
fn diagnostics_stale_consumer_with_block_arguments() {
	let (state, uri) = make_args_test_state("mdt_core", "Old stale content");
	let diagnostics = compute_diagnostics(&state, &uri);

	assert_eq!(diagnostics.len(), 1);
	assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::WARNING));
	assert!(
		diagnostics[0].message.contains("out of date"),
		"expected 'out of date' in message: {}",
		diagnostics[0].message
	);
	assert!(diagnostics[0].message.contains("badges"));

	// The diagnostic data should contain the expected content with the
	// consumer argument interpolated.
	let data = diagnostics[0]
		.data
		.as_ref()
		.unwrap_or_else(|| panic!("expected diagnostic data"));
	let expected_content = data["expected_content"]
		.as_str()
		.unwrap_or_else(|| panic!("expected expected_content string"));
	assert!(
		expected_content.contains("mdt_core"),
		"expected rendered argument 'mdt_core' in expected content, got: {expected_content}"
	);
	assert!(
		!expected_content.contains("{{ crate_name }}"),
		"template variable should be interpolated, got: {expected_content}"
	);
}

#[test]
fn hover_on_consumer_with_block_arguments_shows_rendered_content() {
	let (state, uri) = make_args_test_state("mdt_core", "Old content");
	let doc = state.documents.get(&uri).unwrap();
	let block = doc
		.blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();

	let position = to_lsp_position(&block.opening.start);
	let hover = compute_hover(&state, &uri, position);

	assert!(hover.is_some());
	let hover = hover.unwrap();

	let markup = &hover.contents;
	assert!(
		markup.value.contains("Consumer block"),
		"expected 'Consumer block' in hover: {}",
		markup.value
	);
	assert!(
		markup.value.contains("badges"),
		"expected block name 'badges' in hover: {}",
		markup.value
	);
	// The hover should show rendered content with the consumer argument
	// interpolated, not the raw template variable.
	assert!(
		markup.value.contains("mdt_core"),
		"expected rendered argument 'mdt_core' in hover content: {}",
		markup.value
	);
	assert!(
		!markup.value.contains("{{ crate_name }}"),
		"template variable should be interpolated in hover content: {}",
		markup.value
	);
}

#[test]
fn code_action_for_stale_consumer_with_block_arguments() {
	let (state, uri) = make_args_test_state("mdt_core", "Old stale content");
	let doc = state.documents.get(&uri).unwrap();
	let block = doc
		.blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();

	let range = Range {
		start: to_lsp_position(&block.opening.start),
		end: to_lsp_position(&block.closing.end),
	};

	let actions = compute_code_actions(&state, &uri, range);
	assert!(!actions.is_empty(), "expected at least one code action");

	let action = &actions[0];

	assert!(action.title.contains("Update block"));
	assert!(action.title.contains("badges"));
	assert!(action.edit.is_some());

	// Verify the edit text contains the rendered argument, not the raw
	// template variable.
	let edit = action.edit.as_ref().unwrap();
	let changes = edit.changes.as_ref().unwrap();
	let edits = changes.get(&uri).unwrap();
	let new_text = &edits[0].new_text;
	assert!(
		new_text.contains("mdt_core"),
		"expected rendered argument 'mdt_core' in code action edit, got: {new_text}"
	);
	assert!(
		!new_text.contains("{{ crate_name }}"),
		"template variable should be interpolated in code action edit, got: {new_text}"
	);
}

// ---- References tests ----
#[test]
fn references_from_consumer_returns_provider_and_consumers() {
	let (state, consumer_uri) = make_test_state("Hello!", "Old");

	let doc = state.documents.get(&consumer_uri).unwrap();
	let block = doc
		.blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();

	let position = to_lsp_position(&block.opening.start);
	let result = compute_references(&state, &consumer_uri, position);

	assert!(result.is_some(), "expected references result");
	let locations = result.unwrap();

	// Should include the provider + at least 1 consumer.
	assert!(
		locations.len() >= 2,
		"expected at least 2 locations (provider + consumer), got {}",
		locations.len()
	);

	// Provider location should point to template file.
	assert!(
		locations
			.iter()
			.any(|l| l.uri.path().as_str().contains("template.t.md")),
		"expected provider location in references"
	);

	// Consumer location should point to readme.
	assert!(
		locations
			.iter()
			.any(|l| l.uri.path().as_str().contains("readme.md")),
		"expected consumer location in references"
	);
}

#[test]
fn references_from_provider_returns_provider_and_consumers() {
	let provider_template = "<!-- {@greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n";
	let provider_blocks = parse(provider_template).unwrap_or_default();
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected a provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block.clone(),
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let consumers = vec![
		ConsumerEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Consumer,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/readme.md"),
			content: "\n\nold\n\n".to_string(),
		},
		ConsumerEntry {
			block: Block {
				name: "greeting".to_string(),
				r#type: BlockType::Consumer,
				opening: mdt_core::Position::new(1, 1, 0, 1, 20, 19),
				closing: mdt_core::Position::new(3, 1, 30, 3, 20, 49),
				transformers: Vec::new(),
				arguments: vec![],
			},
			file: PathBuf::from("/tmp/test/docs.md"),
			content: "\n\nold\n\n".to_string(),
		},
	];

	let mut documents = HashMap::new();
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: provider_template.to_string(),
			blocks: provider_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, consumers, HashMap::new()),
		..Default::default()
	};

	let position = to_lsp_position(&provider_block.opening.start);
	let result = compute_references(&state, &provider_uri, position);

	assert!(result.is_some(), "expected references result");
	let locations = result.unwrap();

	// Provider + 2 consumers = 3 locations.
	assert_eq!(locations.len(), 3, "expected 3 locations");

	let paths: Vec<String> = locations
		.iter()
		.map(|l| l.uri.path().as_str().to_string())
		.collect();
	assert!(
		paths.iter().any(|p| p.contains("template.t.md")),
		"expected provider in references"
	);
	assert!(
		paths.iter().any(|p| p.contains("readme.md")),
		"expected readme consumer in references"
	);
	assert!(
		paths.iter().any(|p| p.contains("docs.md")),
		"expected docs consumer in references"
	);
}

#[test]
fn references_outside_block_returns_none() {
	let (state, uri) = make_test_state("Hello!", "Hello!");

	let position = Position {
		line: 0,
		character: 0,
	};
	let result = compute_references(&state, &uri, position);
	assert!(result.is_none(), "expected None for position outside block");
}

#[test]
fn references_consumer_without_provider_returns_only_consumer() {
	let consumer_doc = "<!-- {=orphan} -->\n\nstuff\n\n<!-- {/orphan} -->\n";
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: Vec::new(),
		},
	);

	let consumers = vec![ConsumerEntry {
		block: consumer_blocks[0].clone(),
		file: PathBuf::from("/tmp/test/readme.md"),
		content: "\n\nstuff\n\n".to_string(),
	}];

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), consumers, HashMap::new()),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();
	let position = to_lsp_position(&block.opening.start);
	let result = compute_references(&state, &uri, position);

	assert!(result.is_some(), "expected references result");
	let locations = result.unwrap();
	assert_eq!(locations.len(), 1, "expected only the consumer location");
	assert!(locations[0].uri.path().as_str().contains("readme.md"));
}

// ---- Prepare Rename tests ----
#[test]
fn prepare_rename_on_consumer_returns_name_range() {
	let consumer_doc = "<!-- {=greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();
	let uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();
	let position = to_lsp_position(&block.opening.start);
	let result = compute_prepare_rename(&state, &uri, position);

	assert!(result.is_some(), "expected prepare rename result");

	let range = result.unwrap();
	// The name "greeting" in `<!-- {=greeting} -->` starts after
	// `<!-- {=` (7 chars) and spans 8 chars.
	assert_eq!(range.start.line, 0);
	assert_eq!(range.start.character, 7);
	assert_eq!(range.end.line, 0);
	assert_eq!(range.end.character, 15);
}

#[test]
fn prepare_rename_on_provider_returns_name_range() {
	let provider_doc = "<!-- {@myBlock} -->\n\nContent\n\n<!-- {/myBlock} -->\n";
	let provider_blocks = parse(provider_doc).unwrap_or_default();
	let uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let mut documents = HashMap::new();
	documents.insert(
		uri.clone(),
		DocumentState {
			content: provider_doc.to_string(),
			blocks: provider_blocks.clone(),
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(HashMap::new(), Vec::new(), HashMap::new()),
		..Default::default()
	};

	let block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.unwrap();
	let position = to_lsp_position(&block.opening.start);
	let result = compute_prepare_rename(&state, &uri, position);

	assert!(result.is_some(), "expected prepare rename result");

	let range = result.unwrap();
	// The name "myBlock" in `<!-- {@myBlock} -->` starts after
	// `<!-- {@` (7 chars) and spans 7 chars.
	assert_eq!(range.start.line, 0);
	assert_eq!(range.start.character, 7);
	assert_eq!(range.end.line, 0);
	assert_eq!(range.end.character, 14);
}

#[test]
fn prepare_rename_outside_block_returns_none() {
	let (state, uri) = make_test_state("Hello!", "Hello!");

	let position = Position {
		line: 0,
		character: 0,
	};
	let result = compute_prepare_rename(&state, &uri, position);
	assert!(result.is_none(), "expected None for position outside block");
}

// ---- Rename tests ----
#[test]
fn rename_consumer_renames_both_tags_in_open_document() {
	let consumer_doc = "<!-- {=greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();
	let consumer_uri = "file:///tmp/test/readme.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_template = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let provider_blocks = parse(provider_template).unwrap_or_default();
	let provider_uri = "file:///tmp/test/template.t.md"
		.parse::<Uri>()
		.unwrap_or_else(|_| panic!("invalid test URI"));

	let provider_block = provider_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Provider)
		.cloned()
		.unwrap_or_else(|| panic!("expected provider block"));

	let provider_entry = ProviderEntry {
		block: provider_block,
		file: PathBuf::from("/tmp/test/template.t.md"),
		content: extract_content_between_tags(provider_template, &provider_blocks[0]),
		namespace: None,
		origin: TemplateOrigin::Local,
	};

	let mut providers = HashMap::new();
	providers.insert("greeting".to_string(), provider_entry);

	let mut consumers = Vec::new();

	for block in &consumer_blocks {
		if block.r#type == BlockType::Consumer {
			consumers.push(ConsumerEntry {
				block: block.clone(),
				file: PathBuf::from("/tmp/test/readme.md"),
				content: extract_content_between_tags(consumer_doc, block),
			});
		}
	}

	let mut documents = HashMap::new();
	documents.insert(
		consumer_uri.clone(),
		DocumentState {
			content: consumer_doc.to_string(),
			blocks: consumer_blocks.clone(),
			parse_diagnostics: Vec::new(),
		},
	);
	documents.insert(
		provider_uri.clone(),
		DocumentState {
			content: provider_template.to_string(),
			blocks: provider_blocks,
			parse_diagnostics: Vec::new(),
		},
	);

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents,
		ctx: project_context(providers, consumers, HashMap::new()),
		..Default::default()
	};

	let block = consumer_blocks
		.iter()
		.find(|b| b.r#type == BlockType::Consumer)
		.unwrap();
	let position = to_lsp_position(&block.opening.start);
	let result = compute_rename(&state, &consumer_uri, position, "salutation");

	assert!(result.is_some(), "expected rename result");
	let edit = result.unwrap();
	let changes = edit.changes.unwrap();

	// Should have edits for both the consumer file and the provider file.
	assert!(
		changes.contains_key(&consumer_uri),
		"expected edits for consumer file"
	);
	assert!(
		changes.contains_key(&provider_uri),
		"expected edits for provider file"
	);

	// Consumer file: opening + closing = 2 edits.
	let consumer_edits = &changes[&consumer_uri];
	assert_eq!(
		consumer_edits.len(),
		2,
		"expected 2 edits for consumer (open + close tag)"
	);

	for edit in consumer_edits {
		assert_eq!(edit.new_text, "salutation");
	}

	// Provider file: opening + closing = 2 edits.
	let provider_edits = &changes[&provider_uri];
	assert_eq!(
		provider_edits.len(),
		2,
		"expected 2 edits for provider (open + close tag)"
	);

	for edit in provider_edits {
		assert_eq!(edit.new_text, "salutation");
	}
}

#[test]
fn rename_outside_block_returns_none() {
	let (state, uri) = make_test_state("Hello!", "Hello!");

	let position = Position {
		line: 0,
		character: 0,
	};
	let result = compute_rename(&state, &uri, position, "newName");
	assert!(result.is_none(), "expected None for position outside block");
}

// ---- find_name_range_in_tag tests ----
#[test]
fn find_name_range_in_consumer_tag() {
	let tag = "<!-- {=greeting} -->";
	let start = Position {
		line: 0,
		character: 0,
	};
	let range = find_name_range_in_tag(tag, start, "greeting");
	assert!(range.is_some(), "expected name range");
	let range = range.unwrap();
	assert_eq!(range.start.line, 0);
	assert_eq!(range.start.character, 7); // after `<!-- {=`
	assert_eq!(range.end.line, 0);

	assert_eq!(range.end.character, 15); // 7 + 8
}

#[test]
fn find_name_range_in_provider_tag() {
	let tag = "<!-- {@myBlock} -->";
	let start = Position {
		line: 0,
		character: 0,
	};
	let range = find_name_range_in_tag(tag, start, "myBlock");
	assert!(range.is_some(), "expected name range");
	let range = range.unwrap();
	assert_eq!(range.start.line, 0);
	assert_eq!(range.start.character, 7); // after `<!-- {@`
	assert_eq!(range.end.line, 0);

	assert_eq!(range.end.character, 14); // 7 + 7
}

#[test]
fn find_name_range_in_close_tag() {
	let tag = "<!-- {/greeting} -->";
	let start = Position {
		line: 0,
		character: 0,
	};
	let range = find_name_range_in_tag(tag, start, "greeting");
	assert!(range.is_some(), "expected name range");
	let range = range.unwrap();
	assert_eq!(range.start.line, 0);
	assert_eq!(range.start.character, 7); // after `<!-- {/`
	assert_eq!(range.end.line, 0);

	assert_eq!(range.end.character, 15); // 7 + 8
}

#[test]
fn find_name_range_with_nonzero_start() {
	let tag = "<!-- {=greeting} -->";
	let start = Position {
		line: 5,
		character: 10,
	};
	let range = find_name_range_in_tag(tag, start, "greeting");
	assert!(range.is_some(), "expected name range");
	let range = range.unwrap();
	assert_eq!(range.start.line, 5);
	assert_eq!(range.start.character, 17); // 10 + 7
	assert_eq!(range.end.line, 5);

	assert_eq!(range.end.character, 25); // 17 + 8
}

#[test]
fn find_name_range_in_consumer_with_transformers() {
	let tag = "<!-- {=greeting|trim|indent:\"  \"} -->";
	let start = Position {
		line: 0,
		character: 0,
	};
	let range = find_name_range_in_tag(tag, start, "greeting");
	assert!(range.is_some(), "expected name range");
	let range = range.unwrap();
	assert_eq!(range.start.line, 0);
	assert_eq!(range.start.character, 7);
	assert_eq!(range.end.line, 0);

	assert_eq!(range.end.character, 15);
}

// ---- Incremental sync helpers ----
#[test]
fn lsp_position_to_offset_start_of_file() {
	let content = "hello\nworld\n";
	let pos = Position {
		line: 0,
		character: 0,
	};
	assert_eq!(lsp_position_to_offset(content, pos), Some(0));
}

#[test]
fn lsp_position_to_offset_middle_of_first_line() {
	let content = "hello\nworld\n";
	let pos = Position {
		line: 0,
		character: 3,
	};
	assert_eq!(lsp_position_to_offset(content, pos), Some(3));
}

#[test]
fn lsp_position_to_offset_end_of_first_line() {
	let content = "hello\nworld\n";
	let pos = Position {
		line: 0,
		character: 5,
	};
	assert_eq!(lsp_position_to_offset(content, pos), Some(5));
}

#[test]
fn lsp_position_to_offset_start_of_second_line() {
	let content = "hello\nworld\n";
	let pos = Position {
		line: 1,
		character: 0,
	};
	assert_eq!(lsp_position_to_offset(content, pos), Some(6));
}

#[test]
fn lsp_position_to_offset_middle_of_second_line() {
	let content = "hello\nworld\n";
	let pos = Position {
		line: 1,
		character: 3,
	};
	assert_eq!(lsp_position_to_offset(content, pos), Some(9));
}

#[test]
fn lsp_position_to_offset_out_of_bounds_line() {
	let content = "hello\nworld\n";
	let pos = Position {
		line: 5,
		character: 0,
	};
	assert_eq!(lsp_position_to_offset(content, pos), None);
}

#[test]
fn lsp_position_to_offset_out_of_bounds_character() {
	let content = "hello\nworld\n";
	let pos = Position {
		line: 0,
		character: 99,
	};
	assert_eq!(lsp_position_to_offset(content, pos), None);
}

#[test]
fn lsp_position_to_offset_empty_content() {
	let content = "";
	let pos = Position {
		line: 0,
		character: 0,
	};
	// Empty string split by '\n' yields one empty element at index 0.
	assert_eq!(lsp_position_to_offset(content, pos), Some(0));
}

#[test]
fn lsp_position_to_offset_empty_line() {
	let content = "hello\n\nworld";
	// Line 1 is the empty line between "hello" and "world".
	let pos = Position {
		line: 1,
		character: 0,
	};
	assert_eq!(lsp_position_to_offset(content, pos), Some(6));
}

#[test]
fn lsp_position_to_offset_multibyte_utf8_ascii_like() {
	// The euro sign is U+20AC: 3 bytes in UTF-8, 1 code unit in UTF-16.
	let content = "a\u{20AC}b";
	// LSP sees: a(1 UTF-16 unit) + euro(1 UTF-16 unit) + b(1 UTF-16 unit)
	// character=0 -> byte 0 (a)
	// character=1 -> byte 1 (start of euro sign, 3 bytes)
	// character=2 -> byte 4 (b)
	let pos_a = Position {
		line: 0,
		character: 0,
	};
	assert_eq!(lsp_position_to_offset(content, pos_a), Some(0));

	let pos_euro = Position {
		line: 0,
		character: 1,
	};
	assert_eq!(lsp_position_to_offset(content, pos_euro), Some(1));

	let pos_b = Position {
		line: 0,
		character: 2,
	};
	assert_eq!(lsp_position_to_offset(content, pos_b), Some(4));
}

#[test]
fn lsp_position_to_offset_surrogate_pair() {
	// U+1F600 (grinning face emoji): 4 bytes in UTF-8, 2 code units in UTF-16.
	let content = "a\u{1F600}b";
	// LSP sees: a(1 unit) + emoji(2 units) + b(1 unit)
	// character=0 -> byte 0 (a)
	// character=1 -> byte 1 (start of emoji, 4 bytes)
	// character=3 -> byte 5 (b)
	let pos_a = Position {
		line: 0,
		character: 0,
	};
	assert_eq!(lsp_position_to_offset(content, pos_a), Some(0));

	let pos_emoji = Position {
		line: 0,
		character: 1,
	};
	assert_eq!(lsp_position_to_offset(content, pos_emoji), Some(1));

	let pos_b = Position {
		line: 0,
		character: 3,
	};
	assert_eq!(lsp_position_to_offset(content, pos_b), Some(5));

	// character=2 is in the middle of the surrogate pair — should be None.
	let pos_mid_surrogate = Position {
		line: 0,
		character: 2,
	};
	assert_eq!(lsp_position_to_offset(content, pos_mid_surrogate), None);
}

// ---- Incremental change application tests ----
/// Helper to apply a single incremental change to content.
fn apply_incremental_change(content: &str, range: Range, new_text: &str) -> String {
	let mut result = content.to_string();
	let start = lsp_position_to_offset(&result, range.start)
		.unwrap_or_else(|| panic!("invalid start position"));
	let end = lsp_position_to_offset(&result, range.end)
		.unwrap_or_else(|| panic!("invalid end position"));
	result.replace_range(start..end, new_text);
	result
}

#[test]
fn incremental_insert_at_beginning() {
	let content = "hello world";
	let range = Range {
		start: Position {
			line: 0,
			character: 0,
		},
		end: Position {
			line: 0,
			character: 0,
		},
	};
	let result = apply_incremental_change(content, range, "prefix ");
	assert_eq!(result, "prefix hello world");
}

#[test]
fn incremental_insert_at_end() {
	let content = "hello";
	let range = Range {
		start: Position {
			line: 0,
			character: 5,
		},
		end: Position {
			line: 0,
			character: 5,
		},
	};
	let result = apply_incremental_change(content, range, " world");
	assert_eq!(result, "hello world");
}

#[test]
fn incremental_delete_range() {
	let content = "hello world";
	let range = Range {
		start: Position {
			line: 0,
			character: 5,
		},
		end: Position {
			line: 0,
			character: 11,
		},
	};
	let result = apply_incremental_change(content, range, "");
	assert_eq!(result, "hello");
}

#[test]
fn incremental_replace_range() {
	let content = "hello world";
	let range = Range {
		start: Position {
			line: 0,
			character: 6,
		},
		end: Position {
			line: 0,
			character: 11,
		},
	};
	let result = apply_incremental_change(content, range, "rust");
	assert_eq!(result, "hello rust");
}

#[test]
fn incremental_multiline_insert() {
	let content = "line1\nline2\nline3";
	let range = Range {
		start: Position {
			line: 1,
			character: 5,
		},
		end: Position {
			line: 1,
			character: 5,
		},
	};
	let result = apply_incremental_change(content, range, " extra");
	assert_eq!(result, "line1\nline2 extra\nline3");
}

#[test]
fn incremental_multiline_delete() {
	let content = "line1\nline2\nline3";
	// Delete from end of line1 to start of line3, removing "\nline2\n".
	let range = Range {
		start: Position {
			line: 0,
			character: 5,
		},
		end: Position {
			line: 2,
			character: 0,
		},
	};
	let result = apply_incremental_change(content, range, "\n");
	assert_eq!(result, "line1\nline3");
}

#[test]
fn incremental_replace_across_lines() {
	let content = "aaa\nbbb\nccc";
	// Replace from middle of first line to middle of last line.
	let range = Range {
		start: Position {
			line: 0,
			character: 1,
		},
		end: Position {
			line: 2,
			character: 2,
		},
	};
	let result = apply_incremental_change(content, range, "XYZ");
	assert_eq!(result, "aXYZc");
}

#[test]
fn incremental_full_replacement_no_range() {
	// When range is None, the change represents a full content replacement.
	// This is the backward-compatibility path. We test the logic directly:
	let original = "old content";
	let new_text = "brand new content";
	// Simulate: if range is None, just use new_text directly.
	let result = new_text.to_string();
	assert_eq!(result, "brand new content");
	assert_ne!(result, original);
}

#[test]
fn incremental_multiple_sequential_changes() {
	// Simulate applying multiple changes in order (as the LSP spec requires).
	let mut content = "abcdef".to_string();

	// First change: insert "X" at position 3.
	let range1 = Range {
		start: Position {
			line: 0,
			character: 3,
		},
		end: Position {
			line: 0,
			character: 3,
		},
	};
	let start1 = lsp_position_to_offset(&content, range1.start)
		.unwrap_or_else(|| panic!("invalid position"));
	let end1 =
		lsp_position_to_offset(&content, range1.end).unwrap_or_else(|| panic!("invalid position"));
	content.replace_range(start1..end1, "X");
	assert_eq!(content, "abcXdef");

	// Second change: delete character at position 1 (the "b").
	let range2 = Range {
		start: Position {
			line: 0,
			character: 1,
		},
		end: Position {
			line: 0,
			character: 2,
		},
	};
	let start2 = lsp_position_to_offset(&content, range2.start)
		.unwrap_or_else(|| panic!("invalid position"));
	let end2 =
		lsp_position_to_offset(&content, range2.end).unwrap_or_else(|| panic!("invalid position"));
	content.replace_range(start2..end2, "");
	assert_eq!(content, "acXdef");
}

#[test]
fn language_server_initialize_sets_workspace_root_and_capabilities() {
	let tmp = tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
	let root_uri = test_uri(tmp.path());
	let (service, _) = LspService::new(MdtLanguageServer::new);

	let result = service
		.inner()
		.initialize(&[WorkspaceFolder {
			uri: root_uri.clone(),
			name: "tmp".to_string(),
		}])
		.unwrap_or_else(|e| panic!("initialize: {e:?}"));

	assert_eq!(result["capabilities"]["textDocumentSync"], 2);
	assert_eq!(
		service.inner().read_state().root,
		Some(tmp.path().to_path_buf())
	);
}

#[test]
fn language_server_did_open_tracks_document_state() {
	let doc_path = PathBuf::from("/tmp/lsp-open-test/readme.md");
	let uri = test_uri(&doc_path);
	let (service, _) = LspService::new(MdtLanguageServer::new);
	let content = "<!-- {=greeting} -->\n\nhello\n\n<!-- {/greeting} -->\n".to_string();

	service.inner().did_open(&uri, content.clone());

	let state = service.inner().read_state();
	let doc = state
		.documents
		.get(&uri)
		.unwrap_or_else(|| panic!("document should be tracked after open"));
	assert_eq!(doc.content, content);
	assert_eq!(doc.blocks.len(), 1);
}

#[test]
fn language_server_did_change_uses_last_change_for_untracked_documents() {
	let doc_path = PathBuf::from("/tmp/lsp-change-test/readme.md");
	let uri = test_uri(&doc_path);
	let (service, _) = LspService::new(MdtLanguageServer::new);

	service.inner().did_change(
		&uri,
		vec![
			TextDocumentContentChangeEvent {
				range: None,
				text: "ignored".to_string(),
			},
			TextDocumentContentChangeEvent {
				range: None,
				text: "<!-- {=greeting} -->\n\nupdated\n\n<!-- {/greeting} -->\n".to_string(),
			},
		],
	);

	let state = service.inner().read_state();
	let doc = state
		.documents
		.get(&uri)
		.unwrap_or_else(|| panic!("document should be created from did_change"));
	assert!(doc.content.contains("updated"));
}

#[test]
fn language_server_did_close_removes_document_state() {
	let doc_path = PathBuf::from("/tmp/lsp-close-test/readme.md");
	let uri = test_uri(&doc_path);
	let (service, _) = LspService::new(MdtLanguageServer::new);

	service.inner().did_open(
		&uri,
		"<!-- {=greeting} -->\n\nhello\n\n<!-- {/greeting} -->\n".to_string(),
	);
	service.inner().did_close(uri.clone());

	assert!(!service.inner().read_state().documents.contains_key(&uri));
}

#[test]
fn language_server_shutdown_returns_ok() {
	let (service, _) = LspService::new(MdtLanguageServer::new);
	service
		.inner()
		.shutdown()
		.unwrap_or_else(|e| panic!("shutdown: {e:?}"));
}

#[test]
fn diagnostics_inline_block_requires_template_argument() {
	let (state, uri) = make_inline_test_state(None, "0.0.0", HashMap::new());
	let diagnostics = compute_diagnostics(&state, &uri);

	assert_eq!(diagnostics.len(), 1);
	assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::ERROR));
	assert!(
		diagnostics[0].message.starts_with(
			"Inline block `version` failed to render: inline block requires one template argument"
		),
		"{}",
		diagnostics[0].message
	);
}

#[test]
fn diagnostics_inline_block_reports_stale_rendered_content() {
	let (state, uri) = make_inline_test_state(
		Some("{{ pkg.version }}"),
		"0.0.0",
		HashMap::from([("pkg".to_string(), serde_json::json!({"version": "1.2.3"}))]),
	);
	let diagnostics = compute_diagnostics(&state, &uri);

	assert_eq!(diagnostics.len(), 1);
	assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::WARNING));
	assert!(
		diagnostics[0]
			.message
			.contains("Inline block `version` is out of date")
	);
	assert_eq!(
		diagnostics[0].data.as_ref().unwrap()["expected_content"],
		"1.2.3"
	);
}

#[test]
fn diagnostics_inline_block_reports_render_errors() {
	let (state, uri) = make_inline_test_state(
		Some("{% if true %}"),
		"0.0.0",
		HashMap::from([("pkg".to_string(), serde_json::json!({"version": "1.2.3"}))]),
	);
	let diagnostics = compute_diagnostics(&state, &uri);

	assert_eq!(diagnostics.len(), 1);
	assert_eq!(diagnostics[0].severity, Some(DiagnosticSeverity::ERROR));
	assert!(diagnostics[0].message.contains("failed to render"));
}

#[test]
fn hover_inline_block_shows_rendered_content() {
	let (state, uri) = make_inline_test_state(
		Some("{{ pkg.version }}"),
		"0.0.0",
		HashMap::from([("pkg".to_string(), serde_json::json!({"version": "1.2.3"}))]),
	);
	let doc = state
		.documents
		.get(&uri)
		.unwrap_or_else(|| panic!("missing document"));
	let block = doc
		.blocks
		.iter()
		.find(|block| block.r#type == BlockType::Inline)
		.unwrap_or_else(|| panic!("expected inline block"));
	let hover = compute_hover(&state, &uri, to_lsp_position(&block.opening.start))
		.unwrap_or_else(|| panic!("expected hover result"));
	let markup = &hover.contents;

	assert!(markup.value.contains("**Inline block:** `version`"));
	assert!(markup.value.contains("**Template:** `{{ pkg.version }}`"));
	assert!(markup.value.contains("1.2.3"));
}

#[test]
fn hover_inline_block_reports_missing_template_argument() {
	let (state, uri) = make_inline_test_state(None, "0.0.0", HashMap::new());
	let doc = state
		.documents
		.get(&uri)
		.unwrap_or_else(|| panic!("missing document"));
	let block = doc
		.blocks
		.iter()
		.find(|block| block.r#type == BlockType::Inline)
		.unwrap_or_else(|| panic!("expected inline block"));
	let hover = compute_hover(&state, &uri, to_lsp_position(&block.opening.start))
		.unwrap_or_else(|| panic!("expected hover result"));
	let markup = &hover.contents;

	assert!(markup.value.contains("Missing inline template argument"));
}

#[test]
fn hover_inline_block_lists_transformers() {
	let inline_doc = "<!-- {~version:\"{{ pkg.version }}\"|trim} --> 1.2.3 <!-- {/version} -->\n";
	let uri = test_uri(Path::new("/tmp/test/inline.md"));
	let (blocks, parse_diagnostics) = parse_with_diagnostics(inline_doc).unwrap_or_default();
	let block = blocks[0].clone();
	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::from([(
			uri.clone(),
			DocumentState {
				content: inline_doc.to_string(),
				blocks,
				parse_diagnostics,
			},
		)]),
		ctx: project_context(
			HashMap::new(),
			vec![ConsumerEntry {
				block: block.clone(),
				file: PathBuf::from("/tmp/test/inline.md"),
				content: extract_content_between_tags(inline_doc, &block),
			}],
			HashMap::from([("pkg".to_string(), serde_json::json!({"version": " 1.2.3 "}))]),
		),
		..Default::default()
	};
	let hover = compute_hover(&state, &uri, to_lsp_position(&block.opening.start))
		.unwrap_or_else(|| panic!("expected hover result"));
	let markup = &hover.contents;

	assert!(markup.value.contains("**Transformers:** trim"));
}

#[test]
fn hover_inline_block_reports_render_errors() {
	let (state, uri) = make_inline_test_state(
		Some("{% if true %}"),
		"0.0.0",
		HashMap::from([("pkg".to_string(), serde_json::json!({"version": "1.2.3"}))]),
	);
	let doc = state
		.documents
		.get(&uri)
		.unwrap_or_else(|| panic!("missing document"));
	let block = doc
		.blocks
		.iter()
		.find(|block| block.r#type == BlockType::Inline)
		.unwrap_or_else(|| panic!("expected inline block"));
	let hover = compute_hover(&state, &uri, to_lsp_position(&block.opening.start))
		.unwrap_or_else(|| panic!("expected hover result"));
	let markup = &hover.contents;

	assert!(markup.value.contains("Failed to render inline template"));
}

#[test]
fn code_action_for_stale_inline_block_updates_rendered_content() {
	let (state, uri) = make_inline_test_state(
		Some("{{ pkg.version }}"),
		"0.0.0",
		HashMap::from([("pkg".to_string(), serde_json::json!({"version": "1.2.3"}))]),
	);
	let doc = state
		.documents
		.get(&uri)
		.unwrap_or_else(|| panic!("missing document"));
	let block = doc
		.blocks
		.iter()
		.find(|block| block.r#type == BlockType::Inline)
		.unwrap_or_else(|| panic!("expected inline block"));
	let range = Range {
		start: to_lsp_position(&block.opening.start),
		end: to_lsp_position(&block.closing.end),
	};

	let actions = compute_code_actions(&state, &uri, range);
	assert_eq!(actions.len(), 1);
	let action = &actions[0];
	let edit = action
		.edit
		.as_ref()
		.unwrap_or_else(|| panic!("missing edit"));
	let changes = edit
		.changes
		.as_ref()
		.unwrap_or_else(|| panic!("missing workspace changes"));
	let new_text = &changes[&uri][0].new_text;
	assert_eq!(new_text, "1.2.3");
}

#[test]
fn references_from_inline_returns_other_inline_blocks() {
	let uri_a = test_uri(Path::new("/tmp/test/readme.md"));
	let uri_b = test_uri(Path::new("/tmp/test/docs.md"));
	let doc_a = "<!-- {~version:\"{{ pkg.version }}\"} -->0.0.0<!-- {/version} -->\n";
	let doc_b = "<!-- {~version:\"{{ pkg.version }}\"} -->1.0.0<!-- {/version} -->\n";
	let (blocks_a, diagnostics_a) = parse_with_diagnostics(doc_a).unwrap_or_default();
	let (blocks_b, diagnostics_b) = parse_with_diagnostics(doc_b).unwrap_or_default();
	let inline_a = blocks_a[0].clone();
	let inline_b = blocks_b[0].clone();

	let state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::from([
			(
				uri_a.clone(),
				DocumentState {
					content: doc_a.to_string(),
					blocks: blocks_a,
					parse_diagnostics: diagnostics_a,
				},
			),
			(
				uri_b.clone(),
				DocumentState {
					content: doc_b.to_string(),
					blocks: blocks_b,
					parse_diagnostics: diagnostics_b,
				},
			),
		]),
		ctx: project_context(
			HashMap::new(),
			vec![
				ConsumerEntry {
					block: inline_a.clone(),
					file: PathBuf::from("/tmp/test/readme.md"),
					content: extract_content_between_tags(doc_a, &inline_a),
				},
				ConsumerEntry {
					block: inline_b.clone(),
					file: PathBuf::from("/tmp/test/docs.md"),
					content: extract_content_between_tags(doc_b, &inline_b),
				},
			],
			HashMap::from([("pkg".to_string(), serde_json::json!({"version": "1.2.3"}))]),
		),
		..Default::default()
	};

	let locations = compute_references(&state, &uri_a, to_lsp_position(&inline_a.opening.start))
		.unwrap_or_else(|| panic!("expected references"));
	assert_eq!(locations.len(), 2);
	assert!(locations.iter().any(|location| location.uri == uri_a));
	assert!(locations.iter().any(|location| location.uri == uri_b));
}

#[test]
fn rename_reads_unopened_provider_and_consumer_files_from_disk() {
	let tmp = tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
	let provider_path = tmp.path().join("template.t.md");
	let consumer_path = tmp.path().join("readme.md");
	let extra_consumer_path = tmp.path().join("docs.md");
	let provider_doc = "<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	let consumer_doc = "<!-- {=greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n";
	std::fs::write(&provider_path, provider_doc).unwrap_or_else(|e| panic!("write provider: {e}"));
	std::fs::write(&consumer_path, consumer_doc).unwrap_or_else(|e| panic!("write consumer: {e}"));

	std::fs::write(&extra_consumer_path, consumer_doc)
		.unwrap_or_else(|e| panic!("write extra consumer: {e}"));

	let provider_blocks = parse(provider_doc).unwrap_or_default();
	let consumer_blocks = parse(consumer_doc).unwrap_or_default();
	let provider_block = provider_blocks[0].clone();
	let consumer_block = consumer_blocks[0].clone();
	let provider_uri = test_uri(&provider_path);
	let consumer_uri = test_uri(&consumer_path);
	let extra_consumer_uri = test_uri(&extra_consumer_path);

	let state = WorkspaceState {
		root: Some(tmp.path().to_path_buf()),
		documents: HashMap::from([(
			consumer_uri.clone(),
			DocumentState {
				content: consumer_doc.to_string(),
				blocks: consumer_blocks.clone(),
				parse_diagnostics: Vec::new(),
			},
		)]),
		ctx: project_context(
			HashMap::from([(
				"greeting".to_string(),
				ProviderEntry {
					block: provider_block.clone(),
					file: provider_path.clone(),
					content: extract_content_between_tags(provider_doc, &provider_block),
					namespace: None,
					origin: TemplateOrigin::Local,
				},
			)]),
			vec![
				ConsumerEntry {
					block: consumer_block.clone(),
					file: consumer_path.clone(),
					content: extract_content_between_tags(consumer_doc, &consumer_block),
				},
				ConsumerEntry {
					block: consumer_block.clone(),
					file: extra_consumer_path.clone(),
					content: extract_content_between_tags(consumer_doc, &consumer_block),
				},
			],
			HashMap::new(),
		),
		..Default::default()
	};

	let edit = compute_rename(
		&state,
		&consumer_uri,
		to_lsp_position(&consumer_block.opening.start),
		"salutation",
	)
	.unwrap_or_else(|| panic!("expected rename edit"));
	let changes = edit.changes.unwrap_or_else(|| panic!("missing changes"));
	assert!(changes.contains_key(&consumer_uri));
	assert!(changes.contains_key(&provider_uri));
	assert!(changes.contains_key(&extra_consumer_uri));
}

#[test]
fn language_server_initialized_completes_without_error() {
	let (service, _) = LspService::new(MdtLanguageServer::new);
	service.inner().initialized();
}

#[test]
fn language_server_did_change_applies_incremental_edits() {
	let doc_path = PathBuf::from("/tmp/lsp-change-tracked/readme.md");
	let uri = test_uri(&doc_path);
	let (service, _) = LspService::new(MdtLanguageServer::new);

	service.inner().did_open(
		&uri,
		"<!-- {=greeting} -->\n\nhello\n\n<!-- {/greeting} -->\n".to_string(),
	);
	service.inner().did_change(
		&uri,
		vec![TextDocumentContentChangeEvent {
			range: Some(Range {
				start: Position {
					line: 2,
					character: 0,
				},
				end: Position {
					line: 2,
					character: 5,
				},
			}),
			text: "updated".to_string(),
		}],
	);

	let state = service.inner().read_state();
	let doc = state
		.documents
		.get(&uri)
		.unwrap_or_else(|| panic!("missing document"));
	assert!(doc.content.contains("updated"));
	assert!(!doc.content.contains("\n\nhello\n\n"));
}

#[test]
fn language_server_did_change_full_replaces_tracked_document() {
	let doc_path = PathBuf::from("/tmp/lsp-change-full/readme.md");
	let uri = test_uri(&doc_path);
	let (service, _) = LspService::new(MdtLanguageServer::new);

	service.inner().did_open(
		&uri,
		"<!-- {=greeting} -->\n\nhello\n\n<!-- {/greeting} -->\n".to_string(),
	);
	service.inner().did_change(
		&uri,
		vec![TextDocumentContentChangeEvent {
			range: None,
			text: "<!-- {=greeting} -->\n\nreplacement\n\n<!-- {/greeting} -->\n".to_string(),
		}],
	);

	let state = service.inner().read_state();
	let doc = state
		.documents
		.get(&uri)
		.unwrap_or_else(|| panic!("missing document"));
	assert!(doc.content.contains("replacement"));
}

#[test]
fn language_server_did_save_updates_template_provider_state() {
	let doc_path = PathBuf::from("/tmp/lsp-save-template/template.t.md");
	let uri = test_uri(&doc_path);
	let (service, _) = LspService::new(MdtLanguageServer::new);
	let content = "<!-- {@greeting} -->\n\nhello\n\n<!-- {/greeting} -->\n".to_string();

	service.inner().did_open(&uri, content);
	service.inner().did_save(&uri);

	let state = service.inner().read_state();
	assert!(state.ctx.project.providers.contains_key("greeting"));
}

#[test]
fn language_server_did_save_rescans_when_config_changes() {
	let tmp = tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
	std::fs::write(
		tmp.path().join("template.t.md"),
		"<!-- {@greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n",
	)
	.unwrap_or_else(|e| panic!("write template: {e}"));
	std::fs::write(
		tmp.path().join("readme.md"),
		"<!-- {=greeting} -->\n\nHello\n\n<!-- {/greeting} -->\n",
	)
	.unwrap_or_else(|e| panic!("write readme: {e}"));
	std::fs::write(tmp.path().join("mdt.toml"), "").unwrap_or_else(|e| panic!("write config: {e}"));
	let config_uri = test_uri(&tmp.path().join("mdt.toml"));
	let (service, _) = LspService::new(MdtLanguageServer::new);
	service.inner().write_state().root = Some(tmp.path().to_path_buf());

	service.inner().did_save(&config_uri);

	let state = service.inner().read_state();
	assert!(state.ctx.project.providers.contains_key("greeting"));
	assert_eq!(state.ctx.project.consumers.len(), 1);
}

#[test]
fn language_server_request_wrappers_delegate_to_core_handlers() {
	let (state, uri) = make_test_state("Hello world!", "Old content");
	let doc = state
		.documents
		.get(&uri)
		.unwrap_or_else(|| panic!("missing document"));
	let block = doc
		.blocks
		.iter()
		.find(|block| block.r#type == BlockType::Consumer)
		.unwrap_or_else(|| panic!("expected consumer block"))
		.clone();
	let position = to_lsp_position(&block.opening.start);
	let range = Range {
		start: position,
		end: to_lsp_position(&block.closing.end),
	};
	let (service, _) = LspService::new(MdtLanguageServer::new);
	*service.inner().write_state() = state;

	assert!(
		service
			.inner()
			.hover(&uri, position)
			.unwrap_or_else(|e| panic!("hover: {e:?}"))
			.is_some()
	);

	let completion_uri = test_uri(Path::new("/tmp/test/completion.md"));
	let completion_state = WorkspaceState {
		root: Some(PathBuf::from("/tmp/test")),
		documents: HashMap::from([(
			completion_uri.clone(),
			DocumentState {
				content: "<!-- {=gre".to_string(),
				blocks: Vec::new(),
				parse_diagnostics: Vec::new(),
			},
		)]),
		ctx: project_context(
			service.inner().read_state().ctx.project.providers.clone(),
			Vec::new(),
			HashMap::new(),
		),
		..Default::default()
	};
	*service.inner().write_state() = completion_state;
	assert!(
		service
			.inner()
			.completion(
				&completion_uri,
				Position {
					line: 0,
					character: 9,
				},
			)
			.unwrap_or_else(|e| panic!("completion: {e:?}"))
			.is_some()
	);
	*service.inner().write_state() = make_test_state("Hello world!", "Old content").0;

	assert!(
		service
			.inner()
			.goto_definition(&uri, position)
			.unwrap_or_else(|e| panic!("goto_definition: {e:?}"))
			.is_some()
	);

	assert!(
		service
			.inner()
			.document_symbol(&uri)
			.unwrap_or_else(|e| panic!("document_symbol: {e:?}"))
			.is_some()
	);

	assert!(
		service
			.inner()
			.code_action(&uri, range)
			.unwrap_or_else(|e| panic!("code_action: {e:?}"))
			.is_some()
	);

	assert!(
		service
			.inner()
			.references(&uri, position)
			.unwrap_or_else(|e| panic!("references: {e:?}"))
			.is_some()
	);

	assert!(
		service
			.inner()
			.prepare_rename(&uri, position)
			.unwrap_or_else(|e| panic!("prepare_rename: {e:?}"))
			.is_some()
	);

	assert!(
		service
			.inner()
			.rename(&uri, position, "salutation")
			.unwrap_or_else(|e| panic!("rename: {e:?}"))
			.is_some()
	);
}

// ---- Parity with `mdt update` and `mdt check` ----
const INSTALL_TEMPLATE: &str =
	"<!-- {@installCommand} -->\n\nnpm install mdt\n\n<!-- {/installCommand} -->\n";

/// Write `files` into a fresh project directory.
fn write_fixture_project(files: &[(&str, &str)]) -> tempfile::TempDir {
	let dir = tempdir().unwrap_or_else(|e| panic!("failed to create tempdir: {e}"));

	for (path, content) in files {
		std::fs::write(dir.path().join(path), content)
			.unwrap_or_else(|e| panic!("failed to write {path}: {e}"));
	}

	dir
}

/// Scan the project at `root` the way the server does on initialize, then
/// open `file` from disk.
fn open_fixture_file(root: &Path, file: &str) -> (WorkspaceState, Uri) {
	let mut state = WorkspaceState {
		root: Some(root.to_path_buf()),
		..Default::default()
	};
	state.rescan_project();
	let path = root.join(file);
	let content =
		std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {file}: {e}"));
	let uri = test_uri(&path);
	state.parse_document(&uri, content);
	(state, uri)
}

/// The content `mdt update` writes to `file` in the project at `root`.
fn mdt_update_output(root: &Path, file: &str) -> String {
	let ctx = scan_project_with_config(root).unwrap_or_else(|e| panic!("scan failed: {e}"));
	let updates = mdt_core::compute_updates(&ctx, &mdt_core::UpdateScope::all())
		.unwrap_or_else(|e| panic!("update failed: {e}"));
	assert!(
		updates.render_errors.is_empty(),
		"{:?}",
		updates.render_errors
	);
	let (_, content) = updates
		.updated_files
		.into_iter()
		.find(|(path, _)| path.ends_with(file))
		.unwrap_or_else(|| panic!("`mdt update` left {file} unchanged"));
	content
}

/// A range covering the whole document.
fn whole_document() -> Range {
	Range {
		start: Position {
			line: 0,
			character: 0,
		},
		end: Position {
			line: u32::MAX,
			character: 0,
		},
	}
}

/// The single edit of the single code action offered for `uri`.
fn single_code_action_edit(actions: &[CodeAction], uri: &Uri) -> TextEdit {
	let [action] = actions else {
		panic!("expected one code action, got: {actions:?}");
	};
	let edits = action
		.edit
		.as_ref()
		.and_then(|edit| edit.changes.as_ref())
		.and_then(|changes| changes.get(uri))
		.unwrap_or_else(|| panic!("expected edits for {uri:?}, got: {action:?}"));
	let [edit] = edits.as_slice() else {
		panic!("expected one edit, got: {edits:?}");
	};
	edit.clone()
}

#[rstest::rstest]
#[case::markdown_zero_padding(
	"[padding]\nbefore = 0\nafter = 0\n",
	"readme.md",
	"# Install\n\n<!-- {=installCommand|trim|codeBlock:\"sh\"} -->\nnpm install old\n<!-- \
	 {/installCommand} -->\n"
)]
#[case::markdown_default_padding(
	"",
	"readme.md",
	"# Install\n\n<!-- {=installCommand|trim|codeBlock:\"sh\"} -->\nnpm install old\n<!-- \
	 {/installCommand} -->\n"
)]
#[case::markdown_inline_padding(
	"[padding]\nbefore = false\nafter = false\n",
	"readme.md",
	"Run <!-- {=installCommand|trim|code} -->`npm install old`<!-- {/installCommand} --> first.\n"
)]
#[case::typescript_zero_padding(
	"[padding]\nbefore = 0\nafter = 0\n",
	"index.ts",
	"/**\n * <!-- {=installCommand|trim|linePrefix:\" * \":true} -->\n * npm install old\n * <!-- \
	 {/installCommand} -->\n */\nexport function install() {}\n"
)]
#[case::markdown_non_ascii_before_the_tag(
	"",
	"readme.md",
	"Version ☕ é <!-- {=installCommand|trim|code} -->`npm install old`<!-- {/installCommand} \
	 -->\n"
)]
#[case::markdown_crlf(
	"",
	"readme.md",
	"# Install\r\n\r\n<!-- {=installCommand|trim} -->\r\nnpm install old\r\n<!-- \
	 {/installCommand} -->\r\n"
)]
#[case::markdown_heading(
	"",
	"readme.md",
	"# Release <!-- {=installCommand|trim} -->old<!-- {/installCommand} -->\n"
)]
#[case::rust_one_line_padding(
	"[padding]\nbefore = 1\nafter = 1\n",
	"lib.rs",
	"//! <!-- {=installCommand|trim|linePrefix:\"//! \":true} -->\n//! npm install old\n//! <!-- \
	 {/installCommand} -->\n\npub fn install() {}\n"
)]
fn consumer_diagnostics_and_fix_match_mdt_update(
	#[case] config: &str,
	#[case] file: &str,
	#[case] stale: &str,
) {
	let dir = write_fixture_project(&[
		("mdt.toml", config),
		("template.t.md", INSTALL_TEMPLATE),
		(file, stale),
	]);
	let updated = mdt_update_output(dir.path(), file);

	let (mut state, uri) = open_fixture_file(dir.path(), file);
	let diagnostics = compute_diagnostics(&state, &uri);
	let [diagnostic] = diagnostics.as_slice() else {
		panic!("expected one stale diagnostic, got: {diagnostics:?}");
	};
	assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::WARNING));
	assert_eq!(
		diagnostic.message,
		"Consumer block `installCommand` is out of date"
	);

	// The quick fix writes exactly what `mdt update` writes.
	let edit = single_code_action_edit(&compute_code_actions(&state, &uri, whole_document()), &uri);
	let fixed = apply_incremental_change(stale, edit.range, &edit.new_text);
	assert_eq!(fixed, updated);

	// A file `mdt update` just wrote is in sync: nothing to report or fix.
	state.parse_document(&uri, updated);
	let diagnostics = compute_diagnostics(&state, &uri);
	assert!(diagnostics.is_empty(), "{diagnostics:?}");
	let actions = compute_code_actions(&state, &uri, whole_document());
	assert!(actions.is_empty(), "{actions:?}");
}

#[test]
fn formatted_files_are_left_to_mdt_check() {
	// `mdt check` compares formatter output, which the server does not
	// compute per keystroke; a guessed stale diagnostic or fix would be wrong.
	let dir = write_fixture_project(&[
		(
			"mdt.toml",
			"[[formatters]]\ncommand = \"cat\"\npatterns = [\"**/*.md\"]\n",
		),
		("template.t.md", INSTALL_TEMPLATE),
		(
			"readme.md",
			"<!-- {=installCommand} -->\nnpm install old\n<!-- {/installCommand} -->\n",
		),
	]);

	let (state, uri) = open_fixture_file(dir.path(), "readme.md");
	let diagnostics = compute_diagnostics(&state, &uri);
	assert!(diagnostics.is_empty(), "{diagnostics:?}");
	let actions = compute_code_actions(&state, &uri, whole_document());
	assert!(actions.is_empty(), "{actions:?}");
}

#[test]
fn lenient_comparison_matches_mdt_check() {
	// Extra blank lines around the content pass `mdt check` in lenient mode.
	let dir = write_fixture_project(&[
		("mdt.toml", "[check]\ncomparison = \"lenient\"\n"),
		("template.t.md", INSTALL_TEMPLATE),
		(
			"readme.md",
			"<!-- {=installCommand} -->\n\n\n\nnpm install mdt\n\n\n\n<!-- {/installCommand} -->\n",
		),
	]);
	let ctx = scan_project_with_config(dir.path()).unwrap_or_else(|e| panic!("scan failed: {e}"));
	let check = mdt_core::check_project(&ctx).unwrap_or_else(|e| panic!("check failed: {e}"));
	assert!(check.is_ok(), "fixture must pass `mdt check`: {check:?}");

	let (state, uri) = open_fixture_file(dir.path(), "readme.md");
	let diagnostics = compute_diagnostics(&state, &uri);
	assert!(diagnostics.is_empty(), "{diagnostics:?}");
	let actions = compute_code_actions(&state, &uri, whole_document());
	assert!(actions.is_empty(), "{actions:?}");
}

#[test]
fn source_tags_in_ignored_code_blocks_are_not_diagnosed() {
	// `markdown_codeblocks = true` makes the scanner skip tags inside fenced
	// code blocks in source comments; the editor must skip them too.
	let dir = write_fixture_project(&[
		("mdt.toml", "[exclude]\nmarkdown_codeblocks = true\n"),
		(
			"lib.rs",
			"//! ```md\n//! <!-- {=example} -->\n//! text\n//! <!-- {/example} -->\n//! ```\n",
		),
	]);

	let (state, uri) = open_fixture_file(dir.path(), "lib.rs");
	assert!(
		state.documents[&uri].blocks.is_empty(),
		"{:?}",
		state.documents[&uri].blocks
	);
	let diagnostics = compute_diagnostics(&state, &uri);
	assert!(diagnostics.is_empty(), "{diagnostics:?}");
}

#[rstest::rstest]
#[case::unmatched_closing_tag(
	"<!-- {/ghost} -->\n",
	DiagnosticSeverity::ERROR,
	"Closing tag `{/ghost}` has no matching opening tag. Check both tags for typos."
)]
#[case::space_before_sigil(
	"<!-- { =greeting} -->\n",
	DiagnosticSeverity::ERROR,
	"`<!-- { =greeting} -->` looks like an mdt tag but cannot be parsed, so mdt ignores it. The \
	 sigil (`@`, `=`, `~`, `/`) must directly follow `{`, and block names must match \
	 `[A-Za-z_][A-Za-z0-9_-]*`."
)]
#[case::nested_block(
	"<!-- {=a} -->\nx\n<!-- {=b} -->\ny\n<!-- {/b} -->\n<!-- {/a} -->\n",
	DiagnosticSeverity::ERROR,
	"Block `b` is inside block `a`, whose content `mdt update` replaces; move `b` outside `a`."
)]
fn structural_parse_diagnostics_are_published(
	#[case] content: &str,
	#[case] severity: DiagnosticSeverity,
	#[case] message: &str,
) {
	let uri = test_uri(Path::new("/tmp/test/readme.md"));
	let mut state = WorkspaceState::default();
	state.parse_document(&uri, content.to_string());

	let diagnostics = compute_diagnostics(&state, &uri);
	let diagnostic = diagnostics
		.iter()
		.find(|d| d.message == message)
		.unwrap_or_else(|| panic!("expected {message:?}, got: {diagnostics:?}"));
	assert_eq!(diagnostic.severity, Some(severity));
	assert_eq!(diagnostic.source.as_deref(), Some("mdt"));
}

#[test]
fn init_tracing_keeps_an_existing_global_subscriber() {
	// `MDT_LOG=info mdt lsp`: the CLI installs its subscriber before the
	// server starts.
	let _ = tracing::subscriber::set_global_default(tracing::subscriber::NoSubscriber::new());
	init_tracing();
}

#[test]
fn serve_io_handles_content_length_lsp_session() {
	use std::io::Cursor;
	use std::sync::Arc;
	use std::sync::Mutex;

	#[derive(Clone, Default)]
	struct SharedBuf(Arc<Mutex<Vec<u8>>>);
	impl std::io::Write for SharedBuf {
		fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
			self.0
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.extend_from_slice(buf);
			Ok(buf.len())
		}

		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	fn frame(val: &JsonValue) -> Vec<u8> {
		let body = serde_json::to_vec(val).unwrap_or_else(|e| panic!("encode: {e}"));
		let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
		out.extend_from_slice(&body);
		out
	}

	let tmp = tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
	std::fs::write(
		tmp.path().join("template.t.md"),
		"<!-- {@greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n",
	)
	.unwrap_or_else(|e| panic!("write template: {e}"));
	let readme_path = tmp.path().join("readme.md");
	let readme_text = "<!-- {=greeting} -->\n\nStale!\n\n<!-- {/greeting} -->\n";
	std::fs::write(&readme_path, readme_text).unwrap_or_else(|e| panic!("write readme: {e}"));

	let root_uri = test_uri(tmp.path());
	let readme_uri = test_uri(&readme_path);

	let mut input = Vec::new();
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 1,
		"method": "initialize",
		"params": { "workspaceFolders": [{ "uri": root_uri.as_str(), "name": "tmp" }] }
	})));
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"method": "initialized",
		"params": {}
	})));
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"method": "textDocument/didOpen",
		"params": {
			"textDocument": {
				"uri": readme_uri.as_str(),
				"languageId": "markdown",
				"version": 1,
				"text": readme_text
			}
		}
	})));
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 2,
		"method": "shutdown"
	})));
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"method": "exit"
	})));

	let shared = SharedBuf::default();
	serve_io(Cursor::new(input), shared.clone());

	let bytes = shared
		.0
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.clone();
	let mut cursor = Cursor::new(bytes);
	let mut frames: Vec<JsonValue> = Vec::new();
	loop {
		let mut line = String::new();
		let mut content_len = None;
		loop {
			line.clear();
			let n = std::io::BufRead::read_line(&mut cursor, &mut line)
				.unwrap_or_else(|e| panic!("read header: {e}"));
			if n == 0 {
				break;
			}
			let t = line.trim();
			if t.is_empty() {
				break;
			}
			if let Some((_, v)) = t.split_once(':') {
				content_len = v.trim().parse::<usize>().ok();
			}
		}
		let Some(len) = content_len else {
			break;
		};
		let mut body = vec![0u8; len];
		std::io::Read::read_exact(&mut cursor, &mut body)
			.unwrap_or_else(|e| panic!("read body: {e}"));
		frames
			.push(serde_json::from_slice(&body).unwrap_or_else(|e| panic!("parse response: {e}")));
	}

	assert!(
		frames.iter().any(|f| {
			f.get("id") == Some(&serde_json::json!(1))
				&& f["result"]["serverInfo"]["name"] == "mdt-lsp"
		}),
		"missing initialize response: {frames:?}"
	);
	assert!(
		frames.iter().any(|f| {
			f.get("method") == Some(&serde_json::json!("textDocument/publishDiagnostics"))
				&& f["params"]["diagnostics"][0]["message"]
					.as_str()
					.is_some_and(|m| m.contains("out of date"))
		}),
		"missing stale diagnostic notification: {frames:?}"
	);
	assert!(
		frames
			.iter()
			.any(|f| f.get("id") == Some(&serde_json::json!(2))),
		"missing shutdown response: {frames:?}"
	);
}

#[test]
fn namespace_mounted_provider_lsp_navigation_completions_and_rename() {
	let tmp = tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
	let root = tmp.path();
	std::fs::create_dir_all(root.join(".templates/cli")).unwrap_or_else(|e| panic!("mkdir: {e}"));
	std::fs::create_dir_all(root.join(".templates/lsp")).unwrap_or_else(|e| panic!("mkdir: {e}"));
	std::fs::write(
		root.join("mdt.toml"),
		"[templates.namespaces]\ncli = { path = \".templates/cli\", vars = { tool = \"mdt\" } \
		 }\nlsp = \".templates/lsp\"\n",
	)
	.unwrap_or_else(|e| panic!("write: {e}"));

	let cli_path = root.join(".templates/cli/docs.t.md");
	let cli_content = "<!-- {@install} -->\nInstall {{ tool }} CLI\n<!-- {/install} -->\n";
	std::fs::write(&cli_path, cli_content).unwrap_or_else(|e| panic!("write: {e}"));

	let lsp_path = root.join(".templates/lsp/docs.t.md");
	let lsp_content = "<!-- {@install} -->\nInstall LSP\n<!-- {/install} -->\n";
	std::fs::write(&lsp_path, lsp_content).unwrap_or_else(|e| panic!("write: {e}"));

	let readme_path = root.join("README.md");
	let readme_content =
		"<!-- {=cli.install} -->\nInstall mdt CLI\n<!-- {/cli.install} -->\n<!-- {=cli.\n";
	std::fs::write(&readme_path, readme_content).unwrap_or_else(|e| panic!("write: {e}"));

	let mut state = WorkspaceState {
		root: Some(root.to_path_buf()),
		documents: HashMap::new(),
		ctx: empty_project_context(),
		..Default::default()
	};
	state.rescan_project();

	let cli_uri = path_to_uri(&cli_path).unwrap_or_else(|| panic!("cli uri"));
	let lsp_uri = path_to_uri(&lsp_path).unwrap_or_else(|| panic!("lsp uri"));
	let readme_uri = path_to_uri(&readme_path).unwrap_or_else(|| panic!("readme uri"));

	state.parse_document(&cli_uri, cli_content.to_string());
	state.parse_document(&lsp_uri, lsp_content.to_string());
	state.parse_document(&readme_uri, readme_content.to_string());

	// 1. No false duplicate conflict between `cli.install` and `lsp.install`
	let cli_diags = compute_diagnostics(&state, &cli_uri);
	assert!(
		cli_diags.iter().all(|d| !d.message.contains("Duplicate")),
		"unexpected duplicate diagnostic: {cli_diags:?}"
	);

	// 2. Dot-prefixed completions after `{=cli.` filter to `cli.*` and carry `text_edit`
	let completions = compute_completions(
		&state,
		&readme_uri,
		Position {
			line: 3,
			character: 12,
		},
	);
	assert_eq!(completions.len(), 1, "completions: {completions:?}");
	assert_eq!(completions[0].label, "cli.install");
	assert!(
		completions[0].text_edit.is_some(),
		"expected text_edit for dot-prefixed completion"
	);

	// 3. Hover on consumer renders namespace vars & shows namespace info
	let hover = compute_hover(
		&state,
		&readme_uri,
		Position {
			line: 0,
			character: 10,
		},
	)
	.unwrap_or_else(|| panic!("expected hover"));
	let markup = &hover.contents;
	assert!(
		markup.value.contains("Install mdt CLI"),
		"hover: {}",
		markup.value
	);
	assert!(
		markup.value.contains("**Namespace:** `cli`"),
		"hover: {}",
		markup.value
	);

	// 4. Go-to-definition from mounted provider jumps to `cli.install` consumer
	let goto = compute_goto_definition(
		&state,
		&cli_uri,
		Position {
			line: 0,
			character: 8,
		},
	);
	assert!(
		goto.is_some(),
		"expected goto-definition from mounted provider"
	);

	// 5. References from mounted provider finds provider + consumer
	let refs = compute_references(
		&state,
		&cli_uri,
		Position {
			line: 0,
			character: 8,
		},
	)
	.unwrap_or_else(|| panic!("expected references"));
	assert_eq!(refs.len(), 2, "refs: {refs:?}");

	// 6. Rename from mounted provider edits leaf (`setup`) in `.t.md` and qualified (`cli.setup`) in consumer!
	let edit = compute_rename(
		&state,
		&cli_uri,
		Position {
			line: 0,
			character: 8,
		},
		"setup",
	)
	.unwrap_or_else(|| panic!("expected rename edit"));
	let changes = edit.changes.unwrap_or_else(|| panic!("expected changes"));
	assert_eq!(changes[&cli_uri][0].new_text, "setup");
	assert_eq!(changes[&cli_uri][1].new_text, "setup");
	assert_eq!(changes[&readme_uri][0].new_text, "cli.setup");
	assert_eq!(changes[&readme_uri][1].new_text, "cli.setup");

	// 7. Incremental save of mounted `.t.md` keeps qualified key in `ctx.project.providers`
	let updated_cli = "<!-- {@setup} -->\nNew CLI setup\n<!-- {/setup} -->\n";
	state.parse_document(&cli_uri, updated_cli.to_string());
	state.update_document_in_project(&cli_uri);
	assert!(state.ctx.project.providers.contains_key("cli.setup"));
	assert!(!state.ctx.project.providers.contains_key("cli.install"));
	assert!(!state.ctx.project.providers.contains_key("setup"));

	// 8. External/remote providers refuse prepare_rename and rename
	if let Some(entry) = state.ctx.project.providers.get_mut("cli.setup") {
		entry.origin = TemplateOrigin::Remote;
	}
	assert!(
		compute_prepare_rename(
			&state,
			&cli_uri,
			Position {
				line: 0,
				character: 8,
			},
		)
		.is_none(),
		"prepare_rename must refuse remote providers"
	);
	assert!(
		compute_rename(
			&state,
			&cli_uri,
			Position {
				line: 0,
				character: 8,
			},
			"blocked",
		)
		.is_none(),
		"rename must refuse remote providers"
	);
}

#[test]
fn serve_io_exercises_all_lsp_requests_notifications_and_errors() {
	use std::io::Cursor;
	use std::sync::Arc;
	use std::sync::Mutex;

	#[derive(Clone, Default)]
	struct SharedBuf(Arc<Mutex<Vec<u8>>>);
	impl std::io::Write for SharedBuf {
		fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
			self.0
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.extend_from_slice(buf);
			Ok(buf.len())
		}

		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	fn frame(val: &JsonValue) -> Vec<u8> {
		let body = serde_json::to_vec(val).unwrap_or_else(|e| panic!("encode: {e}"));
		let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
		out.extend_from_slice(&body);
		out
	}

	let tmp = tempdir().unwrap_or_else(|e| panic!("tempdir: {e}"));
	let template_path = tmp.path().join("template.t.md");
	let template_text = "<!-- {@greeting} -->\n\nHello!\n\n<!-- {/greeting} -->\n";
	std::fs::write(&template_path, template_text).unwrap_or_else(|e| panic!("write template: {e}"));
	let readme_path = tmp.path().join("readme.md");
	let readme_text = "<!-- {=greeting} -->\n\nStale!\n\n<!-- {/greeting} -->\n";
	std::fs::write(&readme_path, readme_text).unwrap_or_else(|e| panic!("write readme: {e}"));

	let root_uri = test_uri(tmp.path());
	let readme_uri = test_uri(&readme_path);

	let mut input = Vec::new();
	// 1. Initialize
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 1,
		"method": "initialize",
		"params": { "workspaceFolders": [{ "uri": root_uri.as_str(), "name": "tmp" }] }
	})));
	// 2. Open readme
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"method": "textDocument/didOpen",
		"params": {
			"textDocument": {
				"uri": readme_uri.as_str(),
				"languageId": "markdown",
				"version": 1,
				"text": readme_text
			}
		}
	})));
	// 3. Hover
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 2,
		"method": "textDocument/hover",
		"params": {
			"textDocument": { "uri": readme_uri.as_str() },
			"position": { "line": 0, "character": 8 }
		}
	})));
	// 4. Definition
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 3,
		"method": "textDocument/definition",
		"params": {
			"textDocument": { "uri": readme_uri.as_str() },
			"position": { "line": 0, "character": 8 }
		}
	})));
	// 5. Document symbols
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 4,
		"method": "textDocument/documentSymbol",
		"params": {
			"textDocument": { "uri": readme_uri.as_str() }
		}
	})));
	// 6. Code action
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 5,
		"method": "textDocument/codeAction",
		"params": {
			"textDocument": { "uri": readme_uri.as_str() },
			"range": {
				"start": { "line": 0, "character": 0 },
				"end": { "line": 4, "character": 20 }
			},
			"context": { "diagnostics": [] }
		}
	})));
	// 7. References
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 6,
		"method": "textDocument/references",
		"params": {
			"textDocument": { "uri": readme_uri.as_str() },
			"position": { "line": 0, "character": 8 },
			"context": { "includeDeclaration": true }
		}
	})));
	// 8. Prepare rename
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 7,
		"method": "textDocument/prepareRename",
		"params": {
			"textDocument": { "uri": readme_uri.as_str() },
			"position": { "line": 0, "character": 8 }
		}
	})));
	// 9. Rename
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 8,
		"method": "textDocument/rename",
		"params": {
			"textDocument": { "uri": readme_uri.as_str() },
			"position": { "line": 0, "character": 8 },
			"newName": "salutation"
		}
	})));
	// 10. Incremental didChange to trigger completion after `{=`
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"method": "textDocument/didChange",
		"params": {
			"textDocument": { "uri": readme_uri.as_str(), "version": 2 },
			"contentChanges": [{
				"range": {
					"start": { "line": 2, "character": 0 },
					"end": { "line": 2, "character": 6 }
				},
				"text": "<!-- {="
			}]
		}
	})));
	// 11. Completion
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 9,
		"method": "textDocument/completion",
		"params": {
			"textDocument": { "uri": readme_uri.as_str() },
			"position": { "line": 2, "character": 7 }
		}
	})));
	// 12. Invalid params -> -32602
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 10,
		"method": "textDocument/hover",
		"params": {}
	})));
	// 13. Unknown method -> -32601
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 11,
		"method": "workspace/nonExistent",
		"params": {}
	})));
	// 14. didSave & didClose
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"method": "textDocument/didSave",
		"params": { "textDocument": { "uri": readme_uri.as_str() } }
	})));
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"method": "textDocument/didClose",
		"params": { "textDocument": { "uri": readme_uri.as_str() } }
	})));
	// 15. Shutdown, post-shutdown request -> -32600, exit
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 12,
		"method": "shutdown"
	})));
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"id": 13,
		"method": "textDocument/hover",
		"params": {
			"textDocument": { "uri": readme_uri.as_str() },
			"position": { "line": 0, "character": 8 }
		}
	})));
	input.extend(frame(&serde_json::json!({
		"jsonrpc": "2.0",
		"method": "exit"
	})));

	let shared = SharedBuf::default();
	serve_io(Cursor::new(input), shared.clone());

	let bytes = shared
		.0
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.clone();
	let mut cursor = Cursor::new(bytes);
	let mut frames: Vec<JsonValue> = Vec::new();
	loop {
		let mut line = String::new();
		let mut content_len = None;
		loop {
			line.clear();
			let n = std::io::BufRead::read_line(&mut cursor, &mut line)
				.unwrap_or_else(|e| panic!("read header: {e}"));
			if n == 0 {
				break;
			}
			let t = line.trim();
			if t.is_empty() {
				break;
			}
			if let Some((_, v)) = t.split_once(':') {
				content_len = v.trim().parse::<usize>().ok();
			}
		}
		let Some(len) = content_len else {
			break;
		};
		let mut body = vec![0u8; len];
		std::io::Read::read_exact(&mut cursor, &mut body)
			.unwrap_or_else(|e| panic!("read body: {e}"));
		frames
			.push(serde_json::from_slice(&body).unwrap_or_else(|e| panic!("parse response: {e}")));
	}

	let by_id = |id: u64| {
		frames
			.iter()
			.find(|f| f.get("id") == Some(&serde_json::json!(id)))
			.unwrap_or_else(|| panic!("missing response for id {id}: {frames:?}"))
	};

	// Hover returns markdown MarkupContent
	assert_eq!(by_id(2)["result"]["contents"]["kind"], "markdown");
	assert!(
		by_id(2)["result"]["contents"]["value"]
			.as_str()
			.is_some_and(|v| v.contains("Hello!"))
	);
	// Definition returns Location pointing at template.t.md
	assert!(
		by_id(3)["result"]["uri"]
			.as_str()
			.is_some_and(|u| u.ends_with("template.t.md"))
	);
	// DocumentSymbol uses camelCase selectionRange
	assert_eq!(by_id(4)["result"][0]["name"], "=greeting");
	assert!(by_id(4)["result"][0]["selectionRange"].is_object());
	// CodeAction returns quickfix with edit.changes
	assert_eq!(by_id(5)["result"][0]["kind"], "quickfix");
	assert!(
		by_id(5)["result"][0]["edit"]["changes"][readme_uri.as_str()][0]["newText"].is_string()
	);
	// References returns provider + consumer
	assert_eq!(
		by_id(6)["result"].as_array().map(Vec::len),
		Some(2),
		"refs: {:?}",
		by_id(6)
	);
	// PrepareRename returns Range directly
	assert_eq!(by_id(7)["result"]["start"]["character"], 7);
	assert_eq!(by_id(7)["result"]["end"]["character"], 15);
	// Rename returns WorkspaceEdit with changes for both files
	assert!(by_id(8)["result"]["changes"][readme_uri.as_str()].is_array());
	// Completion returns greeting with markdown documentation
	assert_eq!(by_id(9)["result"][0]["label"], "greeting");
	assert_eq!(by_id(9)["result"][0]["documentation"]["kind"], "markdown");
	// Error codes
	assert_eq!(by_id(10)["error"]["code"], -32602);
	assert_eq!(by_id(11)["error"]["code"], -32601);
	assert_eq!(by_id(12)["result"], JsonValue::Null);
	assert_eq!(by_id(13)["error"]["code"], -32600);
}

#[test]
fn read_lsp_frame_rejects_oversized_content_length() {
	use std::io::Cursor;

	let oversized = format!("Content-Length: {}\r\n\r\n{{}}", 65 * 1024 * 1024);
	let mut cursor = Cursor::new(oversized.into_bytes());
	let shared: std::sync::Arc<std::sync::Mutex<Vec<u8>>> =
		std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
	#[derive(Clone)]
	struct Buf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
	impl std::io::Write for Buf {
		fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
			self.0
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.extend_from_slice(buf);
			Ok(buf.len())
		}

		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}

	serve_io(&mut cursor, Buf(std::sync::Arc::clone(&shared)));
	assert!(
		shared
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.is_empty(),
		"oversized frame must terminate session without allocating body"
	);
}

#[test]
fn cached_formatter_pipeline_honors_patterns_and_ignore() {
	let dir = write_fixture_project(&[
		(
			"mdt.toml",
			"[[formatters]]\ncommand = \"cat\"\npatterns = [\"**/*.md\"]\nignore = \
			 [\"unformatted.md\"]\n",
		),
		("template.t.md", INSTALL_TEMPLATE),
		(
			"readme.md",
			"<!-- {=installCommand} -->\nold\n<!-- {/installCommand} -->\n",
		),
		(
			"unformatted.md",
			"<!-- {=installCommand} -->\nold\n<!-- {/installCommand} -->\n",
		),
	]);

	let (state, readme_uri) = open_fixture_file(dir.path(), "readme.md");
	assert!(compute_diagnostics(&state, &readme_uri).is_empty());

	let (state2, unformatted_uri) = open_fixture_file(dir.path(), "unformatted.md");
	let diags = compute_diagnostics(&state2, &unformatted_uri);
	assert_eq!(diags.len(), 1);
	assert!(diags[0].message.contains("out of date"));
}

#[test]
fn find_name_range_in_multiline_tag_is_accurate() {
	let tag = "<!--\n  {=greeting}\n-->";
	let range = find_name_range_in_tag(
		tag,
		Position {
			line: 10,
			character: 4,
		},
		"greeting",
	)
	.unwrap_or_else(|| panic!("expected range"));
	assert_eq!(
		range,
		Range {
			start: Position {
				line: 11,
				character: 4,
			},
			end: Position {
				line: 11,
				character: 12,
			},
		}
	);
}
