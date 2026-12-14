# Changelog

All notable changes to this project will be documented in this file.

This changelog is managed by [monochange](https://github.com/ifiokjr/monochange).

## [0.9.11](https://github.com/ifiokjr/mdt/releases/tag/v0.9.11) (2026-12-14)

### 🚀 Feature

#### Add config-mapped template namespaces (`[templates.namespaces]`), dot-separated qualified block names, remote Git/HTTP(S) template sources with `mdt.lock` pinning, and significant core performance and binary-size improvements:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #279](https://github.com/ifiokjr/mdt/pull/279)

- **Dot-separated qualified block names**: support `ident ('.' ident)*` block names (e.g. `cli.install`, `org.badges.crate`) and namespace wildcards (`cli.*`, `*`) in `[exclude] blocks`, `mdt update --block`, and MCP `mdt_update`, while keeping 100% backwards compatibility for existing global templates.
- **Config-mapped template namespaces (`[templates.namespaces]`)**: mount local directories or `*.t.md` files (shorthand or table form), external directories, Git repositories (`git`, `rev`/`tag`/`branch`, `path`), and HTTP(S) `*.t.md` URLs (`url`, `sha256`), with full minijinja templating via namespace-scoped `vars` (`[data]` < `vars` < block args) and optional `data` allowlists.
- **Remote caching, lockfile, and CLI commands**: add `mdt fetch [--frozen]`, global `--offline`, `mdt update --refresh`, `mdt list --namespace <PREFIX>`, namespace/remote reporting in `mdt info` and `mdt doctor`, leaf-aware orphan suggestions, and local caching under `.mdt/cache/templates/` with `mdt.lock` verification.
- **LSP & MCP namespace support**: incremental mount resolution, `.` completion trigger with `text_edit`, namespace-aware hover/go-to-definition/references, safe leaf-only mounted rename (blocking read-only external/remote renames), and namespace/origin metadata and leaf-aware `mdt_find_reuse` in `mdt_mcp`.
- **Performance & footprint**: direct `toml::Value` config parsing, SIMD multi-line markdown scanning jumps, balanced parallel file parsing and directory-partitioned parallel writes, zero-clone cold/incremental cache assembly, bit-packed binary cache v6 (-42% cache size), and balanced `-Oz` + `-O3` (`memchr`) release profile (reducing stripped binary size by ~250 KiB while speeding up every benchmark scenario).

#### Replace heavy CLI/core dependencies with zero-dependency implementations, remove all proc-macros from runtime crates, upgrade cache to v7, and fuse update/info/doctor scans:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #287](https://github.com/ifiokjr/mdt/pull/287)

- **Zero-dependency replacements**: replaced `clap`/`clap_complete` (table-driven CLI parser + shell completion generator), `notify` (polling watcher), `supports-color` (TTY/env detection), `toml` (TOML 1.0 parser), `globset` (linear-time glob NFA), `miette`/`thiserror` (lightweight error formatting), and `tracing`/`tracing-subscriber` (`MDT_LOG` stderr logger).
- **Zero proc-macros**: removed `serde` derives across `mdt_core` and `mdt_cli`, compressing embedded agent skill docs with LZSS at build time (`mdt_cli/build.rs`).
- **Core runtime**: purged the legacy token pipeline, upgraded binary cache to v7, added simple interpolation fast path, fused update pipeline, and single-pass `info`/`doctor`/`init`.
- **Breaking changes**: `mdt_core` public types no longer derive `serde::Serialize`/`Deserialize` or `miette::Diagnostic`; `parse_with_diagnostics` is now infallible.

#### Replace `minijinja` and `unicode-width` with built-in zero-dependency implementations, upgrade binary cache to v8, unify single-walk clean check, add parallel atomic writes, and eliminate sort/float monomorphization bloat:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #286](https://github.com/ifiokjr/mdt/pull/286)

- **Built-in template engine & UAX #11 width**: replaced `minijinja` with `mdt_core::template` (Jinja-compatible) and `unicode-width` with a compact UAX #11 width table, bringing normal external runtime crates down to 5 (`memchr`, `serde_json`, `itoa`, `serde_core`, `zmij`) and cutting the stripped `mdt` binary by 47% overall (2.60 MiB → 1.38 MiB; gzipped 1.19 MiB → 701.7 KiB).
- **Runtime & cache v8**: upgraded binary index cache to v8 (6-byte plain block payloads, −24% cache size), replaced `try_fast_clean_check`/`record_clean_check` with single-walk `scan_project_for_check` (`CheckScanOutcome`, `CleanCheckStamp`) and `record_clean_check_sig`, added `scan_project_for_update` (`RetainedFile`), and parallelized atomic file writes (−64.7% `update_stale` latency).
- **Codegen compaction**: added `mdt_core::sort` non-generic stable sort helpers across workspace crates (−62.1 KiB) and dropped `{:.1}` float-exact formatting in `template.rs` and `doctor.rs`.
- **Docs & skills**: updated documentation, templates, snapshots, and agent skill files to reflect the built-in template engine and `MDT_LOG` logger.

### 🐛 Fixed

#### Speed up warm `mdt update`, `mdt info`, and `mdt doctor` runs:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #292](https://github.com/ifiokjr/mdt/pull/292)

- **Warm `mdt update` fast path (`mdt_core`, `mdt_cli`)**: unscoped strict `mdt update` now short-circuits on matching `clean_check_sig` without decoding cached blocks, loading `[data]`, or evaluating consumers, and defers index-cache persistence so mutating updates pay zero wasted cache I/O while clean no-op updates warm the cache for subsequent `update` and `check` runs. Under `comparison = "lenient"`, `mdt update` never short-circuits.
- **Single config load for `info` and `doctor` (`mdt_core`)**: reuse the already-loaded `MdtConfig` and `ScanOptions` via `scan_project_with_options_detailed` instead of resolving and parsing `mdt.toml` twice per invocation.
- **Buffered stdout (`mdt_cli`)**: buffer `mdt info` and `mdt doctor` text output into a single `write_all` call instead of issuing dozens of unbuffered `println!` syscalls.

## [0.9.10](https://github.com/ifiokjr/mdt/releases/tag/v0.9.10) (2026-12-10)

### 📝 Changed

#### Replace `miette/fancy`, `similar`, `globset`, `ignore`, `tracing-subscriber`, `kdl`, `serde-saphyr`, `serde_ini`, and `toml/display` with lean zero-regex and native implementations:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #268](https://github.com/ifiokjr/mdt/pull/268)

- `mdt_core::glob`: zero-regex glob and `.gitignore` matcher (`ScanOptions::include_set` now uses `mdt_core::glob::GlobSet`).
- `mdt_core::logging`: lightweight `MDT_LOG` tracing subscriber shared across `mdt_cli`, `mdt_lsp`, and `mdt_mcp`.
- `mdt_core::data_parsers`: native INI, KDL v2, and YAML 1.2 parsers (eliminating `encoding_rs` and its `deny.toml` license exception).
- `mdt_cli`: lean 80-column diagnostic renderer and Myers line diff replacing `miette/fancy` and `similar`.

### 🐛 Fixed

- **Replace full CommonMark AST parsing and `logos`/`snailquote` lexing with a single-pass SIMD markdown scanner and direct tag parser, add a split JSON manifest + compact LEB128 binary index cache (`index-v3.bin`) with zero-read warm checks, deduplicate project root/config/cache loading across `info`, `doctor`, and CLI commands, and reuse `minijinja` rendering state across consumers.** _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #271](https://github.com/ifiokjr/mdt/pull/271)

#### Replace `rmcp`, `schemars`, `chrono`, `uuid`, `tower-lsp-server`, `tokio`, and `owo-colors` with lean native stdio servers, optimize parallel scanning and binary cache v4, and tune the release profile:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #269](https://github.com/ifiokjr/mdt/pull/269)

- `mdt_mcp`: native JSON-RPC 2.0 stdio transport (`mdt_mcp::protocol`), zero-allocation reuse matching, and removal of the `RUSTSEC-2026-0543` (`chrono`) advisory ignore from `deny.toml`.
- `mdt_lsp`: native Content-Length LSP 3.17 stdio server (`mdt_lsp::protocol`), shared `mdt_core::ConsumerEvaluator` across document blocks, and keystroke hot-path fixes.
- `mdt_core`: parallel work-stealing directory walker, 16 KiB stack read fast-path avoiding redundant `statx`/`lseek` syscalls, prefix/zigzag-delta/string-pooled binary cache v4, and trimmed `minijinja` features.
- `mdt_cli` & workspace profile: drop `owo-colors`, fast-path `--version`/`-V`, and adopt a hybrid release profile (`opt-level = "z"`, `lto = "fat"`, `panic = "abort"`, with `mdt_core` and `memchr` at `opt-level = 3`), bringing the stripped `mdt` binary from 12.01 MiB to 2.84 MiB (1.30 MiB gzip).

## [0.9.9](https://github.com/ifiokjr/mdt/releases/tag/v0.9.9) (2026-11-18)

### 📝 Changed

- **Render templates with minijinja 3.** Trailing newlines still stay in the rendered block: that setting now lives on `SyntaxConfig` instead of `Environment`. Data contexts are passed through `Value::from(Serde(..))`, which needs minijinja's `serde` feature. Edge cases that minijinja changed to match Jinja2 (negative floor division, half-to-even `round`, and `title` after an apostrophe) follow the new engine. mdt does not set a fuel limit, so the new fuel accounting does not stop rendering. _Owner:_ [@dependabot](https://github.com/apps/dependabot) · _Review:_ [PR #248](https://github.com/ifiokjr/mdt/pull/248) · _Related issues:_ [#83](https://github.com/ifiokjr/mdt/issues/83)

### 🐛 Fixed

- **`mdt check` no longer fails with `mdt::unmatched_closing_tag` when a source file mentions a closing tag inside a single-quoted string on the same line, such as Python or JavaScript `'<!-- {/name} -->'`.** Double quotes and backticks were already ignored. A real unmatched closing tag outside a quote is still reported. _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #247](https://github.com/ifiokjr/mdt/pull/247)

## [0.9.8](https://github.com/ifiokjr/mdt/releases/tag/v0.9.8) (2026-10-27)

### 🚀 Feature

#### [format] preset and trailing-whitespace rule

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #218](https://github.com/ifiokjr/mdt/pull/218)

`[format]` grows from the single `tables` switch to a small rule set with a named preset:

- `preset = "dprint-markdown"` turns on every rule mdt implements — today `tables` and the new `trailing_whitespace` — so one line replaces the `[[formatters]]` subprocess pipeline for the common case. An explicit rule key overrides the preset for that rule alone.
- `trailing_whitespace = true` trims trailing whitespace from every line of block content, outside fenced code blocks, in providers and consumers alike. This is the classic strict-check divergence: formatters trim trailing spaces, so `mdt check` failed forever on files a formatter touched inside a block. With the rule on, mdt and the formatter agree byte-for-byte.

Like `tables`, the new rule runs inside block boundaries only, before transformers and padding, is idempotent, and `mdt update` rewrites provider blocks in `*.t.md` files that need it. The repo's own `mdt.toml` now uses the preset (dogfooding).

#### Add `[format] tables` — mdt's internal GFM table alignment.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #214](https://github.com/ifiokjr/mdt/pull/214)

When enabled, `mdt update` aligns table columns inside block content using the same rules as dprint's markdown plugin (column width = widest cell by display width with CJK counting double, delimiter row fills the width, alignment colons preserved), applied before transformers and padding. Provider blocks in `*.t.md` files are rewritten to the aligned form too, so templates and formatter-owned output files carry identical table bytes and neither side needs to be excluded from a formatter. `mdt check` reports unaligned provider tables as stale.

The normalizer is conservative: fenced code blocks, rows with more cells than the header, pipes inside code spans, and tables glued to prose are left untouched. Off by default; formatting never runs outside block boundaries.

#### Remove dead shims ahead of 1.0

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #212](https://github.com/ifiokjr/mdt/pull/212)

- `MdtError::SymlinkCycle` is gone. It was documented as "no longer returned" — scanning visits each directory once, so symlink aliases and cycles are skipped — and nothing constructed it.
- The `From<MdtError> for std::io::Error` impl ("for test compatibility") is removed; the one CLI test that relied on it now panics with the parse error instead.
- The LSP server no longer falls back to the deprecated `root_uri` in `initialize`. Clients that send only `root_uri` (no `workspace_folders`) get working-directory root discovery instead.
- The docs workspace crate is renamed `monochange_book` → `mdt_book` (scaffolding inherited from an unrelated project), and the `docs/agents/README.md` structure stub is deleted — `AGENTS.md` already links the real pages.

Not removed, deliberately: `LEGACY_TEMPLATE_PATHS` in `init`. Testing showed it is a robustness guard, not a compat shim — the existence check runs before any scan, so `mdt init` still succeeds on half-configured projects (invalid `mdt.toml`, or a `template.t.md` without parseable tags) instead of failing or writing a duplicate sample.

#### Add mdt_doctor and mdt_info MCP tools

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #215](https://github.com/ifiokjr/mdt/pull/215)

The MCP server can now self-diagnose, exactly like the CLI. The doctor and info report building moved from `mdt_cli` into `mdt_core`, so both surfaces share one implementation and the CLI output is unchanged:

- `mdt_core::doctor` runs the same health checks as `mdt doctor` (config discovery and parsing, data sources, template layout, duplicate providers, orphan consumers, unused providers, parser diagnostics, consumer sync, cache artifact, hash mode, and efficiency) and returns a serializable `DoctorReport`.
- `mdt_core::info` builds the same report as `mdt info` (`InfoReport`) with block counts, data namespaces, template directories and files, diagnostic totals, and cache state.
- New `mdt_doctor` tool: read-only health checks with `counts` (`pass`/`warn`/`fail`/`skip`) and `checks` (each with `id`, `status`, `message`, and a fix `hint`); accepts the `ignore_*` options like `mdt_check`. A broken config is reported as a failing check, not a tool error.
- New `mdt_info` tool: read-only project inspection with the report sections (`project`, `blocks`, `data`, `templates`, `diagnostics`, `cache`) flattened at the top level.

#### Scoped update operations

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #217](https://github.com/ifiokjr/mdt/pull/217)

`mdt update` can now sync a subset of the project instead of everything, for focused edits and agent workflows:

- `mdt update --block <NAME>` (repeatable) updates only consumers of the named blocks. An unknown name exits 2 with the closest existing block names.
- `mdt update --file <PATH>` (repeatable) updates only consumers in the given files. Paths resolve against the current directory and must stay inside the project root; a path matching no scanned file with consumers is an error.
- The MCP `mdt_update` tool accepts `block_names` for the same block scoping; an unknown name is an `isError` result with code `mdt::block_not_found` and suggested provider names. `dry_run` keeps its meaning.
- Output states the scope (`scoped to 1 block(s): intro`), and counts plus file lists cover only the scoped work.

Design notes:

- The scan stays whole-project (cheap, cached), so missing-provider and orphan semantics are unchanged; only the write is scoped.
- Validation still gates project-wide, exactly like `mdt update` — any validation error refuses the scoped write.
- Render failures in out-of-scope consumers never block a scoped run; in-scope failures are still reported and counted. `[[formatters]]` only run for files the scope touches.
- `--watch` composes with scoping and re-runs the same scope; `--block` and `--file` combine as an intersection.
- `mdt_core` exposes this as `UpdateScope` (`compute_updates(&ctx, &scope)`), with `UpdateScope::all()` matching the previous behavior.

#### Parse inline-block transformers inside GFM table cells

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #216](https://github.com/ifiokjr/mdt/pull/216)

GFM splits table rows on `|` before inline content is parsed, so an inline tag with a transformer chain (`<!-- {~name:"{{ pkg.version }}"|code} -->`) was cut into text fragments that never reached mdt, and its closing tag became a `mdt::unmatched_closing_tag` error. mdt now scans each table row's raw text before that split:

- Inline blocks inside table cells keep their full transformer chain; the rendered value is written back with only that value changing, preserving the rest of the row byte-for-byte.
- Pipes inside a quoted template argument (`{~name:"a|b"}`) also stay part of the tag in table cells.
- A second `mdt check` after `mdt update` is clean, and `mdt update` is idempotent.
- Escaped pipes (`\|`) and other cell text keep behaving exactly as GFM defines; behavior outside tables is unchanged.
- One caveat: a markdown formatter that rewrites tables and does not know mdt tags (such as dprint formatting fenced `markdown` blocks) can still split such a row on the pipe — keep examples in `text` fences.

#### One padding default: omitted keys mean 0

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #213](https://github.com/ifiokjr/mdt/pull/213)

`[padding]` had two defaults: an absent section meant `before = 0, after = 0`, but a present section with an omitted key defaulted to `1` (one blank line). `[padding]` with only `after = 2` silently meant `before = 1, after = 2` — the most-documented confusion point in mdt's config.

Now an omitted key behaves exactly like an absent section: content on the next line, no blank lines. Padding applies only when configured; write `before = 1` / `after = 1` explicitly when you want blank lines.

Configs that relied on the implicit `1` (a bare `[padding]` section, or a section listing only one key) must now state the values. The annotated `mdt.toml`, the configuration guide, and the agent skill are updated to the new rule.

### 🐛 Fixed

- **Consumer files are written atomically and update watch logs to stderr.** write_updates now writes each updated file to a hidden sibling temporary file and renames it over the original, so an interrupted update can never leave a truncated consumer file. Original file permissions are preserved, new files are still created, and symlinked destinations write through to the resolved file. update --watch status messages moved from stdout to stderr, matching check --watch, so piped update output stays machine-readable. _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #235](https://github.com/ifiokjr/mdt/pull/235)

<details>
<summary><strong>⚡ Performance</strong></summary>

#### Cold scans parse files across every available core and release binaries shrink

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #237](https://github.com/ifiokjr/mdt/pull/237)

scan_project_with_options now parses cache misses with scoped worker threads (one contiguous chunk per core, single-threaded for small batches) while keeping cache reuse, merge order, and the first-error-in-file-order semantics byte-identical to the sequential path. A determinism test cold-scans a 24-file project twice and asserts identical results.

The release profile gains thin LTO, one codegen unit, and symbol stripping, so the published CLI binaries are smaller and marginally faster.

The benchmark workload now generates Rust source files with comment consumers alongside the markdown modules, so every CI benchmark scenario (cold and warm check, diff, update, list, info) also exercises the source-comment scanner hot path.

</details>

## [0.9.7](https://github.com/ifiokjr/mdt/releases/tag/v0.9.7) (2026-10-23)

### 🐛 Fixed

- **Parse YAML data files with serde-saphyr.** `[data]` files with a `.yaml` or `.yml` extension are now parsed with [`serde-saphyr`](https://crates.io/crates/serde-saphyr) instead of `serde_yaml_ng`. `serde_yaml_ng` depends on `unsafe-libyaml`, which is unmaintained ([RUSTSEC-2024-0449](https://rustsec.org/advisories/RUSTSEC-2024-0449)) and failed the `cargo-deny` advisories check. The new parser is written in safe Rust and deserializes into the same `serde_json::Value`, so templates see the same data. No configuration change is needed. _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #225](https://github.com/ifiokjr/mdt/pull/225)

## [0.9.6](https://github.com/ifiokjr/mdt/releases/tag/v0.9.6) (2026-10-07)

### 🚀 Feature

- **Add `FormatterRuleSet` for precompiled formatter globs.** `FormatterRuleSet::compile` turns a formatter's `patterns` or `ignore` list into reusable glob matchers with gitignore-style ordered `!` negation semantics, and `FormatterConfig::matches_file` keeps its behavior. Check and update runs compile the rules once per run instead of recompiling every glob for every scanned file. _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #194](https://github.com/ifiokjr/mdt/pull/194)
- **Support hyphenated block names and Dart source files.** Block names may now contain hyphens (`install-command`), matching kebab-case conventions; previously such tags failed tokenization and were silently ignored — they never appeared in `mdt list` or `mdt check`. `.dart` files are now scanned for consumer and inline blocks by default, like other supported source languages, so Dart doc comments can be synchronized from shared providers. Use `[include] patterns` to opt unlisted extensions in on older versions. _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #198](https://github.com/ifiokjr/mdt/pull/198)

#### Add `init::init_project`, the shared implementation behind `mdt init` and `mdt_init`

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #201](https://github.com/ifiokjr/mdt/pull/201)

`mdt_core::init::init_project(root)` adds only what a project is missing and reports what it did through `InitReport` (`SampleOutcome`, `ConfigOutcome`, `GitignoreOutcome`):

- writes the annotated starter `mdt.toml` unless `mdt.toml`, `.mdt.toml`, or `.config/mdt.toml` exists;
- writes a sample `greeting` provider to `.templates/template.t.md` unless a sample template or any provider already exists, so it never introduces a duplicate provider into a project that uses mdt without a config;
- writes `readme.md` with the sample consumer already synced through the engine (so an existing `[padding]` is honoured) when the project has no README of any case or extension, and never modifies an existing README;
- adds `.mdt/` to `.gitignore` in git repositories so the local cache is not committed;
- creates the root directory when it does not exist.

The CLI and the MCP server both call it, so they produce the same files and always leave the project passing `mdt check`.

### 📝 Changed

#### Catch silent failures: orphan consumers fail checks, malformed tags are reported, unknown config keys are rejected

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #201](https://github.com/ifiokjr/mdt/pull/201)

Several mistakes used to pass `mdt check` silently. They are now reported, and the severities match how much damage each one can do.

- **Orphan consumers fail the check.** `CheckResult` gains `orphans`: consumers whose name matches no provider, each with a location and `suggestions` of similar provider names. `CheckResult::is_ok()` is false while any exist. A misspelled `<!-- {=featrues} -->` used to leave the docs silently unsynced while CI stayed green.
- **Unused providers are warnings, not errors.** `ProjectDiagnostic::is_error` no longer treats a provider without consumers as an error, so adding a provider before wiring its consumers (or running `mdt init` in a repository that already has a README) no longer blocks `check`, `update`, and `list`. The new `ProjectDiagnostic::is_ignored` reports whether `--ignore-unused-blocks` (or another ignore flag) silences a diagnostic.
- **New diagnostics** (`DiagnosticKind` and `ParseDiagnostic` variants):
  - `NestedBlock` (error): a block that opens inside a consumer or inline block. `mdt update` replaced everything between the outer tags and silently destroyed the inner block.
  - `InvalidTag` (error, silenced by `ignore_invalid_names`): a markdown comment that looks like a tag — `{` followed by `@`, `=`, `~`, or `/` — but does not parse, such as `<!-- { @name } -->` or `<!-- {=my.block} -->`. These were silently ignored.
  - `UnmatchedClosingTag` (warning): a `{/name}` with no open block of that name, usually the other half of a misspelled tag.
  - `ProviderOutsideTemplate` (warning): a provider tag outside a `*.t.md` file, which mdt ignores.
- **Unknown `mdt.toml` keys are rejected.** Every config table now denies unknown fields, so `[paddding]` or `max_filesize` fails with the offending key and the config path instead of being ignored. Config parse errors name the config file.
- **The closing tag starts on its own line by default.** Without a `[padding]` section, the default is now `before = 0`, `after = 0`. The old `after = false` default glued the closing tag to the last content line, which broke every trimmed `codeBlock` consumer (`` ```<!-- {/x} --> `` is not a closing fence, so the fence swallowed the rest of the file) and dropped the comment prefix from source-file closing tags. Existing consumers in projects without `[padding]` will report stale once; run `mdt update`.
- **Text data drops one trailing newline**, as shell `$(...)` does. `release = { command = "cat VERSION", format = "text" }` now renders `1.2.3` rather than `1.2.3\n`, so inline values stay on one line.
- **TOML and KDL integers stay integers.** `port = 8080` renders as `8080`, not `8080.0`, and large integers keep full precision.

The index cache schema moves to version 3 so cached scans pick up the new diagnostics.

- **Unmatched closing tags are errors.** A `{/name}` with no open block is the other half of a misspelled or malformed opening tag, so that block silently stops syncing — in source-file comments nothing else reports it. `--ignore-unclosed-blocks` downgrades it like an unclosed block.
- **Unrendered data references warn.** In a project without `[data]`, providers are copied verbatim; a used provider containing namespaced variables such as `{{ pkg.version }}` now produces a `TemplateWarning` with `template_rendered: false`, instead of copying the braces silently (typically a sub-project reusing shared providers without declaring its own `[data]`).
- **Shared providers are never "unused".** Providers read from a `[templates] paths` directory outside the project are a shared library, so each project may use only some of them without warnings.
- `DiagnosticKind::code()` returns the stable `mdt::*` code for every diagnostic kind, and duplicate-provider errors name both definitions as project-relative `file:line`.
- **Blocks never nest.** `NestedBlock` now also covers blocks inside a provider: their tags would be copied into every consumer, where they nest. The error now appears at the provider instead of in every consumer.

### 🐛 Fixed

- **Feed formatter stdin from a dedicated thread.** Formatter commands received their full input through the pipe before stdout was drained. A formatter that fills its stdout pipe while mdt is still writing a large file deadlocked both processes. stdin is now written from a spawned thread while the main thread reads output, and a formatter that exits early is reported through its exit status instead of a broken-pipe I/O error. _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #194](https://github.com/ifiokjr/mdt/pull/194)

#### Fix scanning boundaries, symlinks, backtick-safe code transformers, and padding edge cases

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #201](https://github.com/ifiokjr/mdt/pull/201)

- A directory directly under the project root with its own `mdt.toml` is now treated as a separate project. Only directories two or more levels down were isolated, so `tools/mdt.toml` leaked its providers into the parent and caused duplicate-provider errors.
- Symlinked directories no longer abort the scan with a false "symlink cycle" error. Each directory is visited once by canonical path, so aliases (common in iOS `Pods/` and vendored trees) are scanned once, real cycles terminate, and the `[include]` walk no longer loops forever on a cycle. `MdtError::SymlinkCycle` is deprecated.
- `codeBlock` picks a fence longer than any backtick run in the content, and `code` picks a delimiter that does not occur in it, so a provider containing its own fence or inline code can no longer break the surrounding document.
- `replace` with an empty search string leaves content unchanged instead of inserting the replacement between every character.
- `[exclude] blocks` no longer makes `[[formatters]]` fail with "formatter pipeline changed the number of consumer blocks".
- A closing tag indented with whitespace only (in a list item or docstring) keeps its indentation.
- With `before` padding of 1 or more, the first blank-line comment prefix no longer lands on the opening tag's line when the content starts with a newline.
- `[include]` now honours `.gitignore` like the default scan does, and a file that cannot be read as UTF-8 text fails with `mdt::read_file` naming the file.
- `.mjs`, `.cjs`, `.mts`, `.cts`, `.cc`, `.cxx`, `.hh`, and `.hpp` files are scanned by default.
- `compute_updates` no longer aborts on the first provider that fails to render. `UpdateResult::render_errors` lists every consumer that was left untouched, with its location, and all other consumers are still updated. Render messages drop the internal template name and the duplicated "template rendering failed" prefix, and report the template line.
- The new `expected_consumer_content` function (and `ExpectedContent` enum) computes exactly what `mdt update` writes for one consumer. The CLI, MCP server, and language server share it.
- Repeated KDL nodes with the same name (`dep "a"`, `dep "b"`) collect into an array instead of the last one winning.
- The scan cache can no longer write to the wrong file. The project root is always made absolute and normalized (`resolve_root`), and the cache key includes it, so running `mdt update --path ..` from a subdirectory, or scanning a project that moved, rescans instead of reusing file paths recorded from another location. Previously this could splice provider content into an unrelated file.
- Edits that restore the modification time (`cp -p`, `rsync -t`, `touch -r`, archive extraction) are detected: file fingerprints include the inode change time on Unix.
- A script data source whose `watch` entries are not all existing files (a typo, a glob, or a directory) re-runs every time instead of serving cached output forever.
- Git ignore rules match git: nested `.gitignore` files, the ancestors' `.gitignore` files up to the repository root (so `mdt check --path packages/lib` skips the root's `dist/`), and `.git/info/exclude` all apply. Outside a git repository only the root `.gitignore` applies, as before.
- Symlinked files are scanned once (a symlinked `*.t.md` no longer causes a duplicate-provider error), and dangling symlinks are skipped instead of aborting the scan.
- `[templates] paths` adds only `*.t.md` files from each directory, uses the project's `[exclude]` and git ignore rules, and fails with `mdt::templates_path` when an entry is not a directory. A sub-project can point it at a shared template directory outside its root; files there are never treated as its consumers.
- `[exclude] blocks` also silences structural diagnostics (unclosed, unmatched, or nested tags) for the excluded names, and invalid `[include] patterns` globs are rejected when the config loads instead of being dropped.
- Files without any `<!--` are no longer parsed, which removes the dominant cost of scanning large tag-free markdown files.
- `TransformerType::NAMES` lists every transformer's canonical name, so help text can no longer drift from the implementation.
- `content_matches` is public, so tools compare consumer content exactly as `mdt check` does under `[check] comparison`.
- Consumers inside a shared `*.t.md` read through `[templates] paths` from outside the project are no longer treated as the project's consumers, so `mdt update --path <sub-project>` can never rewrite files outside that project.
- In markdown files, a closing tag only keeps indentation from its line: `#` (a heading) and `*` (a bullet) are no longer mistaken for comment prefixes and copied onto the closing tag's new line.
- In source files, closing-tag text inside a string literal or a backtick code span on its line (`"<!-- {/x} -->"`) is not reported as an unmatched closing tag.
- Files without `<!--` are skipped before decoding, so tag-free files in other encodings (such as Latin-1 C sources) no longer fail the scan.
- Nested `.gitignore` files apply only inside a git repository, as in git; outside one, only the project root's `.gitignore` applies.
- `init_project` adds `.mdt/` to `.gitignore` in any directory inside a git repository and reports `InitReport::enclosing_project` when it creates a config inside another mdt project. New `formatter_applies` reports whether a `[[formatters]]` entry formats a file.

<details>
<summary><strong>📖 Documentation</strong></summary>

#### Rewrite the documentation to match actual behavior

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #202](https://github.com/ifiokjr/mdt/pull/202)

An audit ran every documented command, flag, default, and example against the CLI. The docs site, crate readmes, the annotated `mdt.toml` that `mdt init` writes, and generated doc comments now match the implementation:

- `[include]` and `[templates] paths` are documented as additive (they were described as narrowing the scan), `[check] comparison = "lenient"` no longer claims to normalize tables or JSON, exclude negation examples work, and formatter patterns are documented as plain globs.
- Exit codes (`0`/`1`/`2`), the global `--ignore-*` flags, project-root discovery, `mdt skill`, per-client `mdt assist` output, the complete JSON payload, GitHub annotations, and every quoted command output are current.
- Source-file examples re-apply comment prefixes with `linePrefix:"...":true`, so copied examples compile.
- Terminology is provider/consumer throughout.
- Crate readme badges render again (link definitions were joined onto one line).
- Links that left the book now point at GitHub, and the Pi link points at pi.dev.

</details>

<details>
<summary><strong>⚡ Performance</strong></summary>

#### Cut repeated work in scan, parse, and render hot paths

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #194](https://github.com/ifiokjr/mdt/pull/194)

- The four grammar patterns used to classify token groups are now built once per thread instead of per HTML comment, eliminating hundreds of closure and string allocations for every comment scanned.
- Source-file comment extraction now locifies `<!--`/`-->` via `memchr` (SIMD) instead of a byte-window scan per offset — previously the dominant cost of scanning large non-markdown files.
- Provider templates without parameters render once per run instead of once per consumer, and the base data map is no longer deep-cloned per consumer.
- GFM parse options are constructed once per thread rather than per markdown file.
- Lenient comparisons skip whitespace normalization when bytes already match.
- The index cache artifact serializes as compact JSON instead of pretty JSON.
- File collection deduplication is set-based instead of a linear `contains` scan; comment extraction no longer over-allocates by file size.

</details>

<details>
<summary><strong>🔒 Security</strong></summary>

#### Stop `[[formatters]]` from passing file names through the shell

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #201](https://github.com/ifiokjr/mdt/pull/201)

`{{ filePath }}`, `{{ relativeFilePath }}`, and `{{ rootDirectory }}` in a formatter `command` used to be pasted into the `sh -c` (or `cmd /C`) command line as raw text. A file named `docs/a$(touch pwned).md` ran `touch pwned` during `mdt check` or `mdt update`, so a hostile file name in a pull request could execute code in CI.

The placeholders now render as references to environment variables that mdt sets for each formatter run (`MDT_FILE_PATH`, `MDT_RELATIVE_FILE_PATH`, `MDT_ROOT_DIRECTORY`), so the shell expands the path as data and never parses it. The documented form keeps working unchanged:

```toml
[[formatters]]
command = "dprint fmt --stdin \"{{ filePath }}\""
patterns = ["**/*.md"]
```

Keep placeholders in double quotes. A placeholder inside single quotes (`'{{ filePath }}'`) now reaches the formatter as the literal text `${MDT_FILE_PATH}`; switch those to double quotes.

</details>

## [0.9.5](https://github.com/ifiokjr/mdt/releases/tag/v0.9.5) (2026-09-20)

### Changed

- **No package-specific changes were recorded; `mdt_core` was updated to 0.9.5 as part of group `mdt`.**

## [0.9.4](https://github.com/ifiokjr/mdt/releases/tag/v0.9.4) (2026-09-16)

### Changed

- **No package-specific changes were recorded; `mdt_core` was updated to 0.9.4 as part of group `mdt`.**

## [0.9.3](https://github.com/ifiokjr/mdt/releases/tag/v0.9.3) (2026-09-16)

### Changed

- **No package-specific changes were recorded; `mdt_core` was updated to 0.9.3 as part of group `mdt`.**

## [0.9.2](https://github.com/ifiokjr/mdt/releases/tag/v0.9.2) (2026-09-07)

### 🐛 Fixed

#### Render paths with forward slashes on every platform

CLI diagnostics, JSON reports, and doctor messages now normalize path separators so output is identical across operating systems, keeping the Unix-recorded snapshot corpus valid on Windows. The LSP server also resolves file URIs for stored and synthetic paths consistently across platforms when computing goto definition, references, and duplicate provider diagnostics.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #172](https://github.com/ifiokjr/mdt/pull/172)

## [0.9.1](https://github.com/ifiokjr/mdt/releases/tag/v0.9.1) (2026-08-21)

<details>
<summary><strong>📖 Documentation</strong></summary>

#### Documentation rewrite

Rewrite documentation across the repo: tighten prose, drop AI-flavored phrasing, fix stale references (knope to monochange, version numbers, missing `mdt list` command, license badge typo), align the annotated config docs with the actual strict-default plus formatters setup, and add the missing `if` transformer docs. Template-driven content was updated in `.templates/` and synced via `mdt update`.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #167](https://github.com/ifiokjr/mdt/pull/167)

</details>

## [0.9.0](https://github.com/ifiokjr/mdt/releases/tag/v0.9.0) (2026-07-04)

### 💥 Breaking Change

#### Add formatter-aware full-file normalization

`mdt_core` now supports opt-in `[[formatters]]` configuration in `mdt.toml`. Matching formatter commands run against the entire updated target file in declaration order using stdin/stdout, enabling formatter-aware drift detection and update output.

This is a major release because public constructible structs such as `MdtConfig` and `ProjectContext` gained fields. Downstream crates that build these structs with literals must add the new fields or use defaults/builders where available.

```rust
let config = MdtConfig {
    formatters: Vec::new(),
    ..existing_config
};
```

Formatter failures now surface as dedicated diagnostics so callers can distinguish rendering problems from formatter command failures.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Tighten core error handling and API ergonomics

`mdt_core` now applies a set of Rust API and implementation best practices across error handling, allocation behavior, and public function documentation. The changes remove broad `AnyError` style aliases in favor of `MdtResult`, add `# Errors` documentation to result-returning public functions, mark useful return values with `#[must_use]`, and pre-allocate vectors in hot paths.

This is a major release because public aliases were removed and `render_template` now returns `Cow<'_, str>` to avoid allocations when no template syntax is present. Downstream callers may need to adjust type annotations or convert borrowed results when an owned `String` is required.

```rust
let rendered = render_template(template, &data)?;
let owned: String = rendered.into_owned();
```

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

### 🚀 Feature

#### Instrument core template processing with tracing

`mdt_core` now emits structured tracing spans and events around important template-processing boundaries. Public API entry points are annotated with `#[instrument]`, and the engine records `debug!`, `trace!`, and `warn!` events while loading projects, resolving providers, rendering consumers, and reporting notable processing states.

This makes failures and performance issues easier to diagnose from CLI, LSP, and MCP callers without changing the core API or the rendered markdown output.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Add lenient block comparison to configuration

`mdt_core` now supports `[check] comparison = "lenient"` for whitespace-tolerant block comparison. In lenient mode, the engine normalizes blank-line counts and trailing whitespace before comparing expected and actual consumer content.

This reduces false-positive stale-block reports after external formatter rewrites. Update operations remain exact and continue to write the rendered provider output byte-for-byte.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

### 🐛 Fixed

#### Extract shared app-surface helpers into core

`mdt_core` now exposes shared helpers for project-root resolution, relative path display, and similar-name scoring. These utilities centralize behavior that was previously reimplemented by multiple application surfaces.

The extraction keeps user-facing behavior stable while making CLI, LSP, and MCP code easier to maintain consistently.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Add package repository metadata

Cargo and npm package manifests now include package-specific repository URLs. This keeps package metadata aligned with monochange manifest linting and points registry users directly to each package's source directory.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #153](https://github.com/ifiokjr/mdt/pull/153)

#### Update logos and remove the empty skip regex

`logos` has been updated to 0.16.1. The tokenizer no longer uses the `#[logos(skip r"")]` attribute because the newer release rejects empty regular expressions that can match the empty string.

This keeps the lexer compatible with the current `logos` API without changing tokenization behavior for valid input.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

## 0.5.0 (2026-02-25)

### Breaking Changes

#### Add positional block arguments to provider and consumer tags.

Provider blocks can now declare named parameters using `:"param_name"` syntax after the block name. Consumer blocks pass string values as positional arguments in the same position. The provider's parameter names become template variables that are interpolated with the consumer's argument values during rendering.

**Syntax:**

```markdown
<!-- Provider declares a parameter -->
<!-- {@badges:"crate_name"} -->

[![crates.io](https://img.shields.io/crates/v/{{ crate_name }})]

<!-- {/badges} -->

<!-- Consumer passes a value -->
<!-- {=badges:"mdt_core"} -->
<!-- {/badges} -->

<!-- Another consumer with different value -->
<!-- {=badges:"mdt_cli"} -->
<!-- {/badges} -->
```

Arguments work alongside existing features:

- Multiple arguments: `<!-- {@tmpl:"a":"b":"c"} -->`
- With transformers: `<!-- {=badges:"mdt_core"|trim} -->`
- With data interpolation: `{{ crate_name }}` and `{{ pkg.version }}` can coexist
- Single-quoted strings: `<!-- {@tmpl:'param'} -->`

Argument count mismatches between provider parameters and consumer arguments are reported as render errors during `check` and skipped during `update`.

This is a breaking change because the `Block` struct now includes an `arguments: Vec<String>` field.

#### Add validation warnings for undefined template variables in provider content, helping catch typos in data references.

**BREAKING:** `CheckResult`, `UpdateResult`, `StaleEntry`, `RenderError`, and `TemplateWarning` are now `#[non_exhaustive]`, preventing struct literal construction from outside the crate. `CheckResult` and `UpdateResult` have a new `warnings` field.

### Features

- Refactor `scan_project_with_options` to accept a `ScanOptions` struct instead of 8 individual parameters, improving API ergonomics and extensibility.

### Fixes

#### Fix clippy warnings across the workspace.

- Replace `map().unwrap_or()` with `map_or()` in `engine.rs`.
- Suppress `too_many_arguments` on `scan_project_with_options` (to be refactored separately).
- Suppress `only_used_in_recursion` on `walk_dir`'s `root` parameter.
- Suppress `variant_size_differences` on `PaddingValue` enum.
- Suppress `unused_assignments` from thiserror-generated code in `MdtError`.
- Suppress `struct_excessive_bools` on `MdtCli`.
- Fix redundant closures in `mdt_lsp` (`map(|p| p.into_owned())` to `map(Cow::into_owned)`).
- Suppress deprecated `root_uri` field usage in LSP (separate migration PR).
- Suppress `disallowed_methods` false positives from `tokio::test` macro in `mdt_mcp` tests.
- Fix `cmp_owned` warning in `mdt_mcp` tests.
- Fix unnecessary qualifications, single-char string patterns, doc comment backticks, `approx_constant` errors, and `float_cmp` warnings in `mdt_core` tests.

## 0.4.0 (2026-02-25)

### Breaking Changes

#### Large refactor of codebase

A large refactor of the codebase to make it easier to navigate and improve releases.

## 0.3.0 (2026-02-24)

### Breaking Changes

#### Add file ignore support with `.gitignore` integration.

**New `[ignore]` config section:** The `mdt.toml` configuration file now supports an `[ignore]` section with gitignore-style patterns for skipping files and directories during scanning. These patterns follow `.gitignore` syntax and are applied on top of any `.gitignore` rules.

```toml
[ignore]
patterns = ["build/", "dist/", "*.generated.md"]
```

**`.gitignore` integration:** By default, mdt now respects `.gitignore` files in the project root. Files that would be ignored by git are automatically skipped during scanning. This eliminates the need to manually exclude common build artifacts, dependencies, and other generated files.

**`disable_gitignore` setting:** A new top-level `disable_gitignore` boolean setting disables `.gitignore` integration when set to `true`. This is useful when working outside a git repository or when full control over file filtering is needed.

```toml
disable_gitignore = true

[ignore]
patterns = ["build/", "dist/"]
```

**Breaking change:** The `scan_project_with_options()` function signature now requires two additional parameters: `ignore_patterns: &[String]` and `disable_gitignore: bool`. The `MdtConfig` struct has two new fields: `ignore: IgnoreConfig` and `disable_gitignore: bool`.

#### Add `pad_blocks` configuration setting to prevent content mangling in source code comments.

When `pad_blocks = true` is set in `mdt.toml`, mdt ensures a newline always separates the opening tag from the content and the content from the closing tag. This prevents transformers like `trim` from causing content to merge directly into surrounding comment tags, which would break code structure in languages like Rust (`//!`, `///`), TypeScript (JSDoc), Python, Go, Java, C/C++, C#, Kotlin, and Swift.

The `pad_content_preserving_suffix` function preserves the trailing comment prefix from the original consumer content (e.g., `//!` before a closing tag) so that closing tags remain properly formatted after updates.

Also fixes a bug in the `Token::String` Display implementation where the `u8` delimiter byte was formatted as its numeric value (e.g., `34`) instead of the corresponding character (`"`), causing incorrect position offsets for blocks with string arguments.

#### Add comprehensive validation diagnostics with file location reporting.

**`mdt_core` changes:**

- Add `ProjectDiagnostic` and `DiagnosticKind` types for reporting validation issues during project scanning, including unclosed blocks, unknown transformers, invalid transformer arguments, and unused providers.
- Add `ValidationOptions` struct to control which diagnostics are treated as errors vs warnings.
- Add `parse_with_diagnostics()` function that collects parse issues as diagnostics instead of hard-erroring, enabling lenient parsing for editor tooling and better error reporting.
- Add `parse_source_with_diagnostics()` for source file scanning with diagnostic collection.
- Add `line` and `column` fields to `StaleEntry` for precise location reporting in check results.
- Project scanning now collects diagnostics for all validation issues and attaches file/line/column context.

**`mdt_cli` changes:**

- Add `--ignore-unclosed-blocks` flag to suppress unclosed block errors during validation.
- Add `--ignore-unused-blocks` flag to suppress warnings about providers with no consumers.
- Add `--ignore-invalid-names` flag to suppress invalid block name errors.
- Add `--ignore-invalid-transformers` flag to suppress unknown transformer and invalid argument errors.
- Error and check output now includes `file:line:column` location information.
- JSON check output now includes `line` and `column` fields in stale entries.
- GitHub Actions annotation format now includes `line` and `col` parameters.

### Features

#### Add comprehensive CLI integration tests using `insta-cmd` snapshot testing.

19 new integration tests covering `mdt check`, `mdt update`, and `mdt update --dry-run` across multiple scenarios:

- **pad_blocks with Rust doc comments**: Verifies `//!` and `///` doc comments are not mangled after update, with check/update/idempotency/diff snapshots.
- **pad_blocks with multiple languages**: Tests Rust, TypeScript (JSDoc), Python, and Go source files with data interpolation from `package.json`, ensuring all comment styles are preserved correctly.
- **Validation diagnostics**: Snapshots error output for unclosed blocks and verifies `--ignore-unclosed-blocks` bypasses the error.
- **includeEmpty on linePrefix**: Verifies the difference between `linePrefix` with and without `includeEmpty:true` — blank lines get the prefix when enabled.
- **TypeScript workspace**: Adds snapshot coverage for the existing fixture, including file content verification after update.

Also adds extra blank line padding in `pad_blocks` mode: when a comment prefix is present (e.g., `//!`, `///`, `*`), an additional blank line using that prefix is inserted between the opening tag and the content, and between the content and the closing tag.

Sorts file paths in `mdt update --dry-run` and `--verbose` output for deterministic ordering.

#### Add optional `includeEmpty` boolean argument to `indent`, `linePrefix`, and `lineSuffix` transformers.

Previously, these line-based transformers always skipped empty lines, leaving them completely blank. This caused problems in contexts like Rust doc comments (`//!`, `///`) where every line — including blank separator lines — must carry the comment prefix.

Now you can pass `true` as a second argument to include empty lines:

```markdown
<!-- {=docs|linePrefix:"/// ":true} -->
```

This produces correct Rust doc comments where empty lines get `///` instead of being left blank. The default behavior (skipping empty lines) is unchanged.

All three line-based transformers support this:

- `indent:"  ":true`
- `linePrefix:"// ":true`
- `lineSuffix:";":true`

### Documentation

#### Add comprehensive doc comments to `mdt_core` public API types and enrich CLI help text for all `mdt_cli` commands.

**mdt_core:**

- Expand crate-level documentation with processing pipeline diagram, module overview, key types reference, data interpolation guide, and quick start code example.
- Add struct/enum-level doc comments for `Block`, `Transformer`, and `Argument` explaining their role in the template system.
- Add field-level doc comments for `Block`, `Transformer`, `Argument`, and `StaleEntry` fields.
- Add doc comments for internal types `TokenGroup`, `DynamicRange`, and `GetDynamicRange` in the tokens module.
- Add provider blocks to `template.t.md` for `mdtCoreOverview`, `mdtBlockDocs`, `mdtTransformerDocs`, and `mdtArgumentDocs` for potential use by markdown consumers.

**mdt_cli:**

- Expand `Init` help with details about what file is created and no-op behavior.
- Expand `Check` help with CI usage guidance, `--diff` and `--format` tips.
- Expand `Update` help with template rendering flow, `--dry-run` and `--watch` details.
- Expand `List` help with output format description.
- Expand `Lsp` help with diagnostics and auto-completion features.
- Expand `Mcp` help with available tools description.
- Enrich `OutputFormat` variant docs and field-level docs for `Check` and `Update` args.

## 0.2.0 (2026-02-24)

### Breaking Changes

#### Rename the core library crate from `mdt` to `mdt_core` to resolve a crate name conflict on crates.io. The `mdt` name on crates.io is owned by a different project ("a markdown tool for writers").

This is a breaking change for any downstream code that depends on the `mdt` crate directly. All `use mdt::` imports must be updated to `use mdt_core::`.

The CLI binary name remains `mdt` (unchanged). The `mdt_cli`, `mdt_lsp`, and `mdt_mcp` crate names are also unchanged.

#### Migration

Replace all occurrences of `use mdt::` with `use mdt_core::` in your code, and update your `Cargo.toml` dependency from `mdt` to `mdt_core`.

## 0.1.0 (2026-02-24)

### Breaking Changes

- Bump up version

## 0.0.2 (2026-02-24)

### Features

- Refactored the internal lexer to use the `logos` crate for tokenization. This is an internal implementation change with no public API changes. The lexer now uses logos for efficient flat tokenization of HTML nodes, with a simplified state machine for context-dependent token processing.

### Fixes

- Add `cargo-deny` for automated security auditing, license compliance checking, and dependency ban enforcement. Integrates with CI via `EmbarkStudios/cargo-deny-action` and adds `deny:check` to the local `lint:all` workflow.
- Add comprehensive test coverage including insta snapshot tests for tokenizer and parser output, edge case tests for empty providers, long block names, multiple consumers, boolean arguments, mixed comment styles, and fuzz-style no-panic tests for robustness.
- Update workspace dependencies: replace archived `serde_yml` with maintained `serde_yaml_ng` fork, replace unmaintained `tower-lsp` with community fork `tower-lsp-server`, and update `cargo-nextest` to 0.9.129. Run `cargo update` for latest compatible versions of all dependencies.

## 0.0.1 (2026-02-20)

### Features

#### Comprehensive API completeness improvements across all crates.

**New transformers:** Added `suffix`, `linePrefix`, and `lineSuffix` transformers for more granular content manipulation. `linePrefix` and `lineSuffix` apply prefixes/suffixes to each non-empty line, while `suffix` appends to the entire content. All support both camelCase and snake_case names.

**Duplicate provider detection:** The project scanner now detects and reports duplicate provider block names across template files, with clear error messages indicating both file locations.

**Rich diagnostics:** All error types now include `#[help(...)]` attributes with actionable guidance. Added `UnknownTransformer` and `InvalidTransformerArgs` error variants for better error reporting.

**Transformer validation:** New `validate_transformers()` function checks argument counts against expected ranges for each transformer type.

**Block PartialEq:** `Block`, `Transformer`, and `Argument` types now derive `PartialEq` for easier testing and comparison. Introduced `OrderedFloat` wrapper for approximate float equality.

**CLI enhancements:**

- `mdt check --diff` shows a colorized unified diff of stale consumer blocks
- `mdt check --format json|github|text` supports machine-readable output formats including GitHub Actions annotations
- `mdt list` command displays all providers and consumers with relationship status and transformer info
- `mdt update --watch` watches for file changes and re-runs updates with 200ms debouncing
- Colored terminal output with `NO_COLOR` env var and `--no-color` flag support

**Config improvements:** Added `[include]` patterns and `[templates]` paths sections to `mdt.toml` for controlling which files are scanned and where template files are located.

**LSP incremental updates:** The language server now performs incremental document updates on save instead of full project rescans, with full rescans only when `mdt.toml` changes.

#### Improve API surface and update all dependencies to latest versions.

**API improvements:**

- Add `ProjectContext` struct to bundle `Project` and data together, replacing loose `(Project, HashMap)` tuple passing through the engine API.
- Add `Display` implementations for `TransformerType` and `BlockType`.
- Reduce public API surface: `lexer`, `tokens`, and `patterns` modules are now `pub(crate)` — internal implementation details are no longer leaked.
- Remove dead code: `Blocks` newtype wrapper, unused `mdt_lsp::error` module, unused `memchr`/`optional`/`optional_group`/`get_bounds_index` functions, and `doc-comment` dependency from `mdt` crate.

**CLI improvements:**

- Consolidate scan + verbose output + missing provider warnings into shared `scan_and_warn()` helper, reducing code duplication between `check` and `update` commands.

**Dependency updates:**

- Bump `float-cmp` 0.9 → 0.10, `rstest` 0.25 → 0.26, `toml` 0.8 → 1.0.
- Remove unused workspace dependencies: `logos`, `readonly`, `typed-builder`, `vfs`.
- Update cargo bin versions: `cargo-insta` 1.46.3, `cargo-llvm-cov` 0.8.4, `cargo-nextest` 0.9.127, `cargo-semver-checks` 0.46.0, `knope` 0.22.3.

#### Improve CLI output, performance, error handling, and test coverage.

**CLI improvements:** Verbose mode now shows provider details including names and file paths. Both `check` and `update` commands now warn about consumer blocks referencing non-existent providers. Improved help text with description and quick-start examples.

**Performance:** Optimized `Point::advance` with a new `advance_str` method that avoids allocating via `Display::to_string()` on the hot path. The lexer now uses `advance_start_str` for string-based position tracking. Engine `compute_updates` uses pre-allocated `String::with_capacity` instead of `format!` for content replacement, and avoids unnecessary equality comparison by tracking updates with a boolean flag.

**Exclude patterns:** Added `[exclude]` section to `mdt.toml` configuration with glob pattern support for skipping directories or files during scanning. Uses the `globset` crate for pattern matching.

**Error handling:** Replaced a `panic!` in the lexer with a graceful `break` when the context stack is unexpectedly empty. Added missing provider warnings to CLI output.

**Test coverage:** More than doubled the test count from 57 to 133 tests. New tests cover: all transformer types (trim, indent, prefix, wrap, codeBlock, code, replace), transformer chaining, edge cases (empty content, unicode, numeric arguments), engine operations (check, compute_updates, write_updates, idempotency, multiple consumers per file, missing providers), project scanning (hidden dirs, node_modules, exclude patterns, sub-project boundaries, source files), config loading (all formats, multiple namespaces, missing files, exclude patterns, `.yml` extension), template rendering (undefined variables, arrays, conditionals), source scanner (multiple blocks, Python comments, position tracking), error messages, and CLI integration tests (verbose output, warnings, multi-block updates, surrounding content preservation, data interpolation).

#### Add config file support (`mdt.toml`), minijinja template rendering, and source file scanning.

**Config file (`mdt.toml`):** Map data files to namespaces under `[data]`. Supports JSON, TOML, YAML, and KDL data sources.

**Template variables:** Provider blocks can use `{{ namespace.key }}` syntax (powered by minijinja) to interpolate data from configured files.

**Source file scanning:** Consumer blocks are now detected in source code comments (`.ts`, `.rs`, `.py`, `.go`, `.java`, etc.), not just markdown files.

#### mdt

Implement the core template management engine:

- **Parser**: Complete the `parse()` function that converts markdown content into structured `Block` types (provider and consumer) by wiring the lexer output through pattern matching into block construction. Extracts block names, types, and transformer/filter chains from token groups.
- **Project scanner** (`project` module): Walk a directory tree to discover `*.t.md` template definition files (providers) and other markdown files containing consumer blocks. Builds a map of provider name to content and collects all consumer entries with their file paths.
- **Content replacement engine** (`engine` module): Implement `check_project()` to verify all consumer blocks are up to date with their providers, and `compute_updates()` / `write_updates()` to replace stale consumer content. Supports all transformer types: `trim`, `trimStart`, `trimEnd`, `indent`, `prefix`, `wrap`, `codeBlock`, `code`, and `replace`.
- **New `Prefix` transformer type**: Added to support prefixing content with a string.
- **New error variants**: `MissingProvider` and `StaleConsumer` for better diagnostics.
- **Removed debug `println!`** from the lexer that was accidentally left in.

#### mdt_cli

Implement all three CLI commands with real functionality:

- **`mdt init`**: Creates a sample `template.t.md` file with a provider block and prints getting-started instructions. Skips if the file already exists.
- **`mdt check`**: Scans the project for provider and consumer blocks, verifies all consumers are up to date. Exits with non-zero status and prints diagnostics if any blocks are stale.
- **`mdt update`**: Scans the project and replaces stale consumer content with the latest provider content, applying any configured transformers. Supports `--dry-run` to preview changes without writing files.
- **Global options**: `--path` to specify the project root, `--verbose` for detailed output.

#### Add MCP server, security hardening, and quality improvements.

**MCP server (`mdt_mcp`):** New crate providing a Model Context Protocol server with 6 tools: `mdt_check`, `mdt_update`, `mdt_list`, `mdt_get_block`, `mdt_preview`, and `mdt_init`. The server communicates over stdin/stdout and can be launched via `mdt mcp`. Built on the `rmcp` SDK.

**Security hardening:**

- Add configurable file size limits (`max_file_size` in `mdt.toml`, default 10MB) to prevent denial-of-service from large files
- Add symlink cycle detection during directory walking to prevent infinite loops
- Normalize CRLF line endings (`\r\n` and `\r`) to LF (`\n`) on read for consistent cross-platform behavior
- Return proper errors for unconvertible float values (NaN, Infinity) in TOML and KDL data files instead of silently defaulting to 0

**Performance:**

- Optimize `offset_to_point` in the source scanner with a `LineTable` struct using binary search (O(log n) instead of O(n) per lookup)

**Quality:**

- Migrate LSP `DocumentSymbol` responses from deprecated `SymbolInformation` (flat) to hierarchical `DocumentSymbol` API
- Fix CLI exit codes: exit 1 for stale blocks (expected failure), exit 2 for actual errors

**Toolchain:**

- Bump `rust-toolchain.toml` from 1.87.0 to 1.88.0 (required by `rmcp` dependency)
