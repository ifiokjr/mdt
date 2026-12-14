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

#### Eliminate `serde` derive bloat from `mdt_lsp` and `mdt_mcp`, fix streaming stdio and minify `@m-d-t/cli`, and shrink docs site assets:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #284](https://github.com/ifiokjr/mdt/pull/284)

- **LSP & MCP (`mdt_lsp`, `mdt_mcp`)**: replaced `serde::Serialize`/`Deserialize` derives with compact direct `serde_json::Value` builders and extractors to eliminate proc-macro monomorphization bloat.
- **npm CLI wrapper (`@m-d-t/cli`)**: switched launcher to direct streaming stdio without buffering and enabled minification (`tsdown.config.json`), reducing `bin/mdt.js` to 2.3 KB.
- **Docs site**: trimmed bundled site assets and fixed asset sizes.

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

## [0.9.10](https://github.com/ifiokjr/mdt/releases/tag/v0.9.10) (2026-12-10)

### 📝 Changed

#### Replace `rmcp`, `schemars`, `chrono`, `uuid`, `tower-lsp-server`, `tokio`, and `owo-colors` with lean native stdio servers, optimize parallel scanning and binary cache v4, and tune the release profile:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #269](https://github.com/ifiokjr/mdt/pull/269)

- `mdt_mcp`: native JSON-RPC 2.0 stdio transport (`mdt_mcp::protocol`), zero-allocation reuse matching, and removal of the `RUSTSEC-2026-0543` (`chrono`) advisory ignore from `deny.toml`.
- `mdt_lsp`: native Content-Length LSP 3.17 stdio server (`mdt_lsp::protocol`), shared `mdt_core::ConsumerEvaluator` across document blocks, and keystroke hot-path fixes.
- `mdt_core`: parallel work-stealing directory walker, 16 KiB stack read fast-path avoiding redundant `statx`/`lseek` syscalls, prefix/zigzag-delta/string-pooled binary cache v4, and trimmed `minijinja` features.
- `mdt_cli` & workspace profile: drop `owo-colors`, fast-path `--version`/`-V`, and adopt a hybrid release profile (`opt-level = "z"`, `lto = "fat"`, `panic = "abort"`, with `mdt_core` and `memchr` at `opt-level = 3`), bringing the stripped `mdt` binary from 12.01 MiB to 2.84 MiB (1.30 MiB gzip).

### 🐛 Fixed

#### Replace `miette/fancy`, `similar`, `globset`, `ignore`, `tracing-subscriber`, `kdl`, `serde-saphyr`, `serde_ini`, and `toml/display` with lean zero-regex and native implementations:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #268](https://github.com/ifiokjr/mdt/pull/268)

- `mdt_core::glob`: zero-regex glob and `.gitignore` matcher (`ScanOptions::include_set` now uses `mdt_core::glob::GlobSet`).
- `mdt_core::logging`: lightweight `MDT_LOG` tracing subscriber shared across `mdt_cli`, `mdt_lsp`, and `mdt_mcp`.
- `mdt_core::data_parsers`: native INI, KDL v2, and YAML 1.2 parsers (eliminating `encoding_rs` and its `deny.toml` license exception).
- `mdt_cli`: lean 80-column diagnostic renderer and Myers line diff replacing `miette/fancy` and `similar`.

## [0.9.9](https://github.com/ifiokjr/mdt/releases/tag/v0.9.9) (2026-11-18)

### Changed

- **No package-specific changes were recorded; `mdt_lsp` was updated to 0.9.9 as part of group `mdt`.**

## [0.9.8](https://github.com/ifiokjr/mdt/releases/tag/v0.9.8) (2026-10-27)

### 🚀 Feature

#### Remove dead shims ahead of 1.0

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #212](https://github.com/ifiokjr/mdt/pull/212)

- `MdtError::SymlinkCycle` is gone. It was documented as "no longer returned" — scanning visits each directory once, so symlink aliases and cycles are skipped — and nothing constructed it.
- The `From<MdtError> for std::io::Error` impl ("for test compatibility") is removed; the one CLI test that relied on it now panics with the parse error instead.
- The LSP server no longer falls back to the deprecated `root_uri` in `initialize`. Clients that send only `root_uri` (no `workspace_folders`) get working-directory root discovery instead.
- The docs workspace crate is renamed `monochange_book` → `mdt_book` (scaffolding inherited from an unrelated project), and the `docs/agents/README.md` structure stub is deleted — `AGENTS.md` already links the real pages.

Not removed, deliberately: `LEGACY_TEMPLATE_PATHS` in `init`. Testing showed it is a robustness guard, not a compat shim — the existence check runs before any scan, so `mdt init` still succeeds on half-configured projects (invalid `mdt.toml`, or a `template.t.md` without parseable tags) instead of failing or writing a duplicate sample.

## [0.9.7](https://github.com/ifiokjr/mdt/releases/tag/v0.9.7) (2026-10-23)

### Changed

- **No package-specific changes were recorded; `mdt_lsp` was updated to 0.9.7 as part of group `mdt`.**

## [0.9.6](https://github.com/ifiokjr/mdt/releases/tag/v0.9.6) (2026-10-07)

### 🐛 Fixed

#### Make editor diagnostics and quick fixes agree with `mdt check` and `mdt update`

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #201](https://github.com/ifiokjr/mdt/pull/201)

- Stale-block diagnostics, the "Update block" quick fix, and the hover preview now compute expected content through the same engine as `mdt update`, including `[padding]` and the closing tag's comment prefix. Files that `mdt update` just wrote are no longer reported as out of date, and the quick fix no longer glues content onto the tags (for example ``<!-- {=x} -->```sh`` or `* <!-- {=x} --> * text`).
- `[check] comparison = "lenient"` and `[exclude] markdown_codeblocks` are honoured, so blocks that pass `mdt check` or that the scanner ignores are not diagnosed.
- A provider that fails to render is reported as an error at the consumer instead of falling back to the raw template, and no quick fix offers to write the raw `{{ … }}` text.
- Consumers without a provider are errors (they fail `mdt check`), still with did-you-mean suggestions. Providers outside `*.t.md` files are warnings.
- New diagnostics for closing tags without an opening tag (warning), comments that look like tags but do not parse (error), and blocks nested inside a consumer or inline block (error).
- `MDT_LOG=info mdt lsp` no longer panics at startup: the server keeps a tracing subscriber the CLI already installed.
- The quick fix computes its edit range from byte offsets in the open document, so lines with non-ASCII text before a tag are no longer corrupted, and it writes CRLF into CRLF documents.
- Files formatted by a `[[formatters]]` entry get no stale diagnostics or quick fixes, because `mdt check` compares formatter output the server does not compute on every keystroke; run `mdt check` or `mdt update` for them.
- Markdown headings and bullets before a closing tag are no longer treated as comment prefixes.

#### Fix completion panics on multi-byte lines and stale providers

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #194](https://github.com/ifiokjr/mdt/pull/194)

- Completion context sliced the cursor line by byte index using a UTF-16 column, so a cursor after any multi-byte character panicked the whole language server. Columns are now converted to byte offsets (sharing the same conversion as the rest of the server), and incremental-change ranges that fail to map are logged instead of silently dropped.
- Rename/prepare-rename ranges measure tag prefixes and names in UTF-16 code units instead of bytes, so edits land correctly on non-ASCII documents.
- Saving a template file now removes that file's previous providers before re-adding the current ones — deleted or renamed providers no longer linger in completions, go-to-definition, and rename edits until the next full rescan.
- Project scans (on initialize and config saves) run on the blocking thread pool and apply their results under a short lock instead of blocking the async runtime while holding it.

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

## [0.9.5](https://github.com/ifiokjr/mdt/releases/tag/v0.9.5) (2026-09-20)

### Changed

- **No package-specific changes were recorded; `mdt_lsp` was updated to 0.9.5 as part of group `mdt`.**

## [0.9.4](https://github.com/ifiokjr/mdt/releases/tag/v0.9.4) (2026-09-16)

### Changed

- **No package-specific changes were recorded; `mdt_lsp` was updated to 0.9.4 as part of group `mdt`.**

## [0.9.3](https://github.com/ifiokjr/mdt/releases/tag/v0.9.3) (2026-09-16)

### Changed

- **No package-specific changes were recorded; `mdt_lsp` was updated to 0.9.3 as part of group `mdt`.**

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

### 🚀 Feature

#### Expose LSP diagnostics through MDT_LOG tracing

The language server now initializes `tracing-subscriber` with an `EnvFilter` sourced from `MDT_LOG`. Logs are written to stderr so tracing never interferes with the JSON-RPC protocol carried over stdio.

This gives editor integrations a safe opt-in diagnostics path for initialization, document updates, and template checks while preserving the default quiet behavior expected by LSP clients.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

### 🐛 Fixed

#### Reuse shared core helpers in the LSP server

The language server now uses shared `mdt_core` helpers for project-root resolution and relative path display. This keeps editor diagnostics aligned with the CLI and MCP surfaces without changing the LSP protocol behavior.

Centralizing this logic reduces the chance that path formatting or project discovery diverges across integrations.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Add package repository metadata

Cargo and npm package manifests now include package-specific repository URLs. This keeps package metadata aligned with monochange manifest linting and points registry users directly to each package's source directory.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #153](https://github.com/ifiokjr/mdt/pull/153)

## 0.4.1 (2026-02-25)

### Features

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

### Fixes

- Migrate from deprecated `root_uri` to `workspace_folders` in LSP initialization, with fallback to `root_uri` for older clients.

#### Expand test coverage for LSP and MCP server crates with tests for error handling, edge cases, and tool functionality.

#### `mdt_lsp`

- Test `compute_diagnostics` with template data interpolation, stale diagnostic payloads, and multiple consumers in a single document.
- Test `compute_completions` with multiple providers returning all names, and verify transformer completions include all known transformers with correct kinds and sort text.
- Test `block_name_completions` returns REFERENCE kind with file detail.
- Test `compute_document_symbols` full range spans opening to closing tag.
- Test `compute_code_actions` edit targets content between tags and multiple stale blocks produce separate actions.
- Test `levenshtein_distance` for single char, case sensitivity, and symmetry.
- Test `suggest_similar_names` for empty providers and max 3 results.
- Test `to_lsp_position` saturating subtraction at zero.
- Test `parse_document_content` for Python files and empty strings.
- Test `compute_hover` for provider content in code blocks and consumer source paths.
- Test `compute_goto_definition` for cursor between blocks.

#### `mdt_mcp`

- Test error cases: invalid mdt.toml config for check, update, list, get_block, and preview tools.
- Test edge cases: empty projects, providers-only projects, consumers-only projects.
- Test `list` tool: consumer transformers, summary format, trimmed provider content, relative file paths.
- Test `update` tool: dry-run reports counts, empty project no-op, synced project dry-run, idempotent updates, multi-file updates.
- Test `get_block` tool: provider with no consumers, raw vs rendered content with data interpolation, multiple consumer files.
- Test `preview` tool: data interpolation, transformer display, multiple consumers.
- Test `check` tool: stale block names and file paths in output, multiple stale blocks, missing data files.
- Test `init` tool: nested directories.
- Test `scan_ctx` graceful handling of nonexistent paths.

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

## 0.2.1 (2026-02-24)

### Features

#### Enhanced LSP diagnostics to surface all errors that the CLI `check` command reports. The language server now detects:

- **Unclosed blocks**: Opening tags without matching close tags are reported as errors with the block name and position.
- **Unknown transformers**: Invalid transformer names (e.g., `|foobar`) are reported as errors.
- **Invalid transformer arguments**: Transformers with the wrong number of arguments are reported as errors.
- **Unused providers**: Provider blocks in template files that have no matching consumers are reported as warnings.
- **Name suggestions**: When a consumer references a missing provider, the LSP now suggests similar provider names using Levenshtein distance matching (e.g., "Did you mean: `greeting`?").

The parser was upgraded from `parse()` to `parse_with_diagnostics()` to capture parse-level diagnostics that were previously silently discarded.

Added `cargo-semver-checks` CI job to pull requests that detects breaking API changes in published crates and enforces that a `major` changeset is included when breakage is found. The job posts a PR comment with the semver-checks output on failure.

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

## 0.0.1 (2026-02-20)

### Features

#### Implement the mdt language server (LSP).

**LSP features:**

- **Diagnostics:** Warns about stale consumer blocks (content out of date), missing providers (consumer references non-existent provider), and provider blocks in non-template files.
- **Hover:** Shows provider content preview when hovering over consumer tags. Shows consumer count and locations when hovering over provider tags. Displays transformer chain and source file path.
- **Completion:** Suggests block names when typing inside `{=`, `{@`, or `{/` tags. Suggests transformer names (`trim`, `indent`, `codeBlock`, etc.) after pipe `|` characters with usage descriptions.
- **Go to Definition:** Navigates from consumer tag to its provider definition in the template file. From provider tags, navigates to all consumer locations.
- **Document Symbols:** Lists all provider (`@name`) and consumer (`=name`) blocks in the editor outline/breadcrumb.
- **Code Actions:** Offers "Update block" quick-fix for stale consumer blocks that replaces content with the latest provider output.

**Incremental updates:** The language server performs incremental document updates on save instead of full project rescans, with full rescans only when `mdt.toml` changes.
