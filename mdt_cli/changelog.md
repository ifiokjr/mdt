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

### 🐛 Fixed

- **Replace full CommonMark AST parsing and `logos`/`snailquote` lexing with a single-pass SIMD markdown scanner and direct tag parser, add a split JSON manifest + compact LEB128 binary index cache (`index-v3.bin`) with zero-read warm checks, deduplicate project root/config/cache loading across `info`, `doctor`, and CLI commands, and reuse `minijinja` rendering state across consumers.** _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #271](https://github.com/ifiokjr/mdt/pull/271)

#### Replace `rmcp`, `schemars`, `chrono`, `uuid`, `tower-lsp-server`, `tokio`, and `owo-colors` with lean native stdio servers, optimize parallel scanning and binary cache v4, and tune the release profile:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #269](https://github.com/ifiokjr/mdt/pull/269)

- `mdt_mcp`: native JSON-RPC 2.0 stdio transport (`mdt_mcp::protocol`), zero-allocation reuse matching, and removal of the `RUSTSEC-2026-0543` (`chrono`) advisory ignore from `deny.toml`.
- `mdt_lsp`: native Content-Length LSP 3.17 stdio server (`mdt_lsp::protocol`), shared `mdt_core::ConsumerEvaluator` across document blocks, and keystroke hot-path fixes.
- `mdt_core`: parallel work-stealing directory walker, 16 KiB stack read fast-path avoiding redundant `statx`/`lseek` syscalls, prefix/zigzag-delta/string-pooled binary cache v4, and trimmed `minijinja` features.
- `mdt_cli` & workspace profile: drop `owo-colors`, fast-path `--version`/`-V`, and adopt a hybrid release profile (`opt-level = "z"`, `lto = "fat"`, `panic = "abort"`, with `mdt_core` and `memchr` at `opt-level = 3`), bringing the stripped `mdt` binary from 12.01 MiB to 2.84 MiB (1.30 MiB gzip).

#### Replace `miette/fancy`, `similar`, `globset`, `ignore`, `tracing-subscriber`, `kdl`, `serde-saphyr`, `serde_ini`, and `toml/display` with lean zero-regex and native implementations:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #268](https://github.com/ifiokjr/mdt/pull/268)

- `mdt_core::glob`: zero-regex glob and `.gitignore` matcher (`ScanOptions::include_set` now uses `mdt_core::glob::GlobSet`).
- `mdt_core::logging`: lightweight `MDT_LOG` tracing subscriber shared across `mdt_cli`, `mdt_lsp`, and `mdt_mcp`.
- `mdt_core::data_parsers`: native INI, KDL v2, and YAML 1.2 parsers (eliminating `encoding_rs` and its `deny.toml` license exception).
- `mdt_cli`: lean 80-column diagnostic renderer and Myers line diff replacing `miette/fancy` and `similar`.

## [0.9.9](https://github.com/ifiokjr/mdt/releases/tag/v0.9.9) (2026-11-18)

### Changed

- **No package-specific changes were recorded; `mdt_cli` was updated to 0.9.9 as part of group `mdt`.**

## [0.9.8](https://github.com/ifiokjr/mdt/releases/tag/v0.9.8) (2026-10-27)

### 🚀 Feature

#### update and list JSON output, shell completions, and a pre-commit hook installer

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #236](https://github.com/ifiokjr/mdt/pull/236)

**update --format json** and **list --format json** report results as one machine-readable JSON object (updated blocks and files, render errors, orphans, undefined-variable warnings, diagnostics), so CI pipelines and the MCP server can consume them; validation and config failures keep their exit codes and surface as diagnostics entries instead of empty stdout.

**mdt completions <shell>** prints completion scripts for bash, zsh, fish, PowerShell, and Elvish.

**mdt hook install** writes an executable .git/hooks/pre-commit that runs mdt check before every commit; it refuses to clobber a differing hook without --force and is a no-op when the mdt hook is already installed. A .pre-commit-hooks.yaml at the repository root exposes the same check to pre-commit-framework users as mdt-check.

New editor setup documentation covers Neovim, Helix, and Emacs configuration for the existing mdt lsp server, and the CLI reference documents all of the above. The embedded agent skill command table lists the new commands.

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

### 🐛 Fixed

- **Consumer files are written atomically and update watch logs to stderr.** write_updates now writes each updated file to a hidden sibling temporary file and renames it over the original, so an interrupted update can never leave a truncated consumer file. Original file permissions are preserved, new files are still created, and symlinked destinations write through to the resolved file. update --watch status messages moved from stdout to stderr, matching check --watch, so piped update output stays machine-readable. _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #235](https://github.com/ifiokjr/mdt/pull/235)

#### GitHub annotations resolve paths against the repository root

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #211](https://github.com/ifiokjr/mdt/pull/211)

`mdt check --format github` now writes annotation paths relative to the nearest enclosing git work tree instead of the process working directory. Annotations already landed correctly for `--path <sub-project>` runs from the checkout root; now they also land correctly when mdt runs from inside a sub-project — a CI step with `working-directory:` — where working-directory-relative paths used to point GitHub at the wrong file. Outside a git repository, paths stay relative to the working directory.

The CI integration guide no longer describes the old behavior as a limitation: it documents the repository-root rule and that scan-stopping errors print one file-less `::error` annotation.

#### One padding default: omitted keys mean 0

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #213](https://github.com/ifiokjr/mdt/pull/213)

`[padding]` had two defaults: an absent section meant `before = 0, after = 0`, but a present section with an omitted key defaulted to `1` (one blank line). `[padding]` with only `after = 2` silently meant `before = 1, after = 2` — the most-documented confusion point in mdt's config.

Now an omitted key behaves exactly like an absent section: content on the next line, no blank lines. Padding applies only when configured; write `before = 1` / `after = 1` explicitly when you want blank lines.

Configs that relied on the implicit `1` (a bare `[padding]` section, or a section listing only one key) must now state the values. The annotated `mdt.toml`, the configuration guide, and the agent skill are updated to the new rule.

<details>
<summary><strong>📖 Documentation</strong></summary>

#### Homebrew install channel

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #219](https://github.com/ifiokjr/mdt/pull/219)

`brew install ifiokjr/mdt/mdt` installs the prebuilt `mdt` binary on macOS and Linux — a fourth install channel next to npm, the GitHub release archives, and cargo, for users without Node.js or a Rust toolchain.

A new `homebrew-tap` workflow regenerates `Formula/mdt.rb` (macOS arm/intel, Linux arm/intel glibc, SHA256-pinned release archives) and pushes it to the `ifiokjr/homebrew-mdt` tap whenever a release is published. One-time owner setup is documented in the workflow: create the tap repository and add a fine-grained `HOMEBREW_TAP_TOKEN` secret with Contents access to it.

</details>

## [0.9.7](https://github.com/ifiokjr/mdt/releases/tag/v0.9.7) (2026-10-23)

### Changed

- **No package-specific changes were recorded; `mdt_cli` was updated to 0.9.7 as part of group `mdt`.**

## [0.9.6](https://github.com/ifiokjr/mdt/releases/tag/v0.9.6) (2026-10-07)

### 🚀 Feature

#### Add `mdt skill` to load the agent skill straight from the CLI

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #200](https://github.com/ifiokjr/mdt/pull/200)

The mdt agent skill (published separately as `@m-d-t/skills`) is now embedded in the `mdt` binary, so any AI coding agent can learn mdt without installing the skill package, and the instructions always match the installed version.

- `mdt skill` prints `SKILL.md`, the entrypoint an agent reads first.
- `mdt skill --reference` prints `REFERENCE.md`, the full syntax, transformer, and configuration reference.
- `mdt skill --install <DIR>` writes both files to `<DIR>/mdt/` (for example `mdt skill --install .claude/skills`), replacing an older copy.

```sh
mdt skill | head
mdt skill --install .claude/skills
```

`mdt --help` lists the new command so agents discover it on their own.

### 📝 Changed

#### Make `mdt` fail loudly and precisely: orphans, exit codes, machine output, and a safer `init`

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #201](https://github.com/ifiokjr/mdt/pull/201)

Evaluations of the CLI showed several ways a broken setup reported success. The CLI now surfaces every problem with a location and a fix.

**Exit codes.** `mdt check` exits `0` when every consumer is linked and current, `1` when a consumer is stale, names no provider, or fails to render, and `2` when validation or config errors stop the run. `mdt update` exits `1` when some consumers could not be rendered (it still updates the rest) and `2` on validation errors.

**Orphan consumers fail `mdt check`.** A consumer whose name matches no provider (for example a typo such as `featrues`) used to print one unlocated warning and pass. `check` now lists each one with its location and a did-you-mean suggestion; `update` warns with the same detail.

**Unused providers are warnings.** A provider without consumers no longer stops `check`, `update`, and `list` with exit `2`; it prints a warning that `--ignore-unused-blocks` silences. Warnings (unused providers, unmatched closing tags, providers outside `*.t.md` files) now print by default instead of only with `--verbose`.

**New diagnostics** with help text: nested blocks inside consumers, markdown comments that look like tags but do not parse (`--ignore-invalid-names` now does what it says), unmatched closing tags, and providers outside `*.t.md` files. The unclosed-block hint now points at misspelled closing tags, and the unknown-transformer hint lists every transformer, including `if`.

**Machine-readable output is complete.**

- `--format json` always returns `ok`, `stale`, `stale_files`, `orphans` (with `suggestions`), `errors` (render errors), and `diagnostics` (`severity`, `code`, `file`, `line`, `column`, `message`), including when validation errors stop the check.
- `--format github` emits `::error` for every failure (stale consumers, orphans, render errors, validation errors) and `::warning` for warnings, so validation errors now annotate pull requests too.
- In watch mode, status lines go to stderr so JSON on stdout stays parseable.

**`mdt list` always lists.** It prints every block with its line number, reports diagnostics, and only then exits `2` if there were errors, so it can be used to diagnose them.

**`--path` must exist.** A mistyped `--path` used to pass every command against an empty project and create a stray `.mdt/` there; it is now an error. `mdt init` still creates the directory.

**`mdt init` uses the shared core implementation.** It never modifies an existing README (of any case or extension), skips the sample provider when the project already has providers, syncs the sample through the engine, ignores `.mdt/` in git repositories, prints paths relative to the project, and always leaves the project passing `mdt check`.

**`mdt doctor`** reports orphan consumers once, with locations and suggestions, keeps block checks running when a data file fails to load, stops calling unused providers a parser failure, and adds a Consumer Sync check that renders every consumer to catch template errors and stale blocks.

**`mdt assist`** prints the correct setup for each client: `claude mcp add ... -- mdt mcp` and `.mcp.json` for Claude Code, `.cursor/mcp.json` for Cursor, `.vscode/mcp.json` with the `servers` key for GitHub Copilot in VS Code (it previously printed `mcpServers`), and CLI-plus-skill setup for Pi, which has no built-in MCP client. Every profile explains how to load the agent skill with `mdt skill` or `mdt skill --install <dir>`. JSON output adds `id`, `skill`, `mcp_config_file`, and `mcp_install_command`.

**Smaller fixes:** running `mdt` without a subcommand prints help; `update --dry-run` describes what it actually prints and conflicts with `--watch`; `--verbose` prints provider paths relative to the project.

**`mdt mcp --path <DIR>`** now serves that directory instead of ignoring the flag, so user-level MCP configs can pin a project.

**Running from a subdirectory finds the project.** Without `--path`, every command except `mdt init` uses the nearest directory, from the current one upward, that contains `mdt.toml`, `.mdt.toml`, or `.config/mdt.toml` — like cargo and git. Running `mdt check` inside `docs/` no longer reports every consumer as an orphan.

`mdt list` shows transformer arguments (`|linePrefix:"//! ":true`), and the unrendered-data warning explains that a project without `[data]` copies `{{ ... }}` literally.

**CI output is complete for every failure.** `--format json` and `--format github` now also report scan failures (invalid `mdt.toml`, duplicate providers, unreadable files) instead of printing nothing on stdout, and template warnings (including unrendered `{{ ... }}` in projects without `[data]`) appear as `mdt::undefined_variables` warnings. GitHub annotation paths are relative to the working directory — the repository checkout in CI — so `mdt check --path packages/lib --format github` annotates `packages/lib/readme.md` rather than `readme.md`, and multi-line messages are escaped into a single workflow command.

Upward config discovery stays inside the current git repository (and does not happen outside one), so a stray `mdt.toml` in a parent directory such as `$HOME` can never become the project root. When the root is not the current directory, commands print `note: using the mdt project at <path>`. `mdt init` warns when it creates a project nested inside another one, and init failures name the directory.

### 🐛 Fixed

- **`mdt init` leaves a green project and clean config.** The sample `readme.md` created by `mdt init` now contains the sample provider's content instead of a placeholder, so a freshly initialized project passes `mdt check` immediately. The generated annotated `mdt.toml` is also rebuilt: the mangled glob examples (`src/**/_.ts`, `packages/_/readme.md`) are restored to `src/**/*.ts` and `packages/*/readme.md`, and the doubled blank lines introduced by markdown formatting of the template source are gone. _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #198](https://github.com/ifiokjr/mdt/pull/198)
- **Stop watch mode from re-triggering itself.** Every scan rewrites the index cache artifact under `.mdt/cache/`, and the recursive watcher treated those writes as project changes — so each check/update scheduled another one after the debounce window, turning watch mode into a busy loop of CPU and disk churn. Watchers now ignore events inside `<root>/.mdt/`. `mdt list` also counts consumers in one pass instead of scanning the consumer list per provider. _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #194](https://github.com/ifiokjr/mdt/pull/194)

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

### 🐛 Fixed

- **Show the mdt command name in version and help output.** `mdt --version` printed the crate name (`mdt_cli 0.9.4`) instead of the command users invoke. The clap command is now explicitly named `mdt`, so `--version`, `--help`, and usage errors all display `mdt`. The published crate and install command (`cargo install mdt_cli`) are unchanged. _Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #186](https://github.com/ifiokjr/mdt/pull/186)

## [0.9.4](https://github.com/ifiokjr/mdt/releases/tag/v0.9.4) (2026-09-16)

### Changed

- **No package-specific changes were recorded; `mdt_cli` was updated to 0.9.4 as part of group `mdt`.**

## [0.9.3](https://github.com/ifiokjr/mdt/releases/tag/v0.9.3) (2026-09-16)

### Changed

- **No package-specific changes were recorded; `mdt_cli` was updated to 0.9.3 as part of group `mdt`.**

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

#### Add official assistant setup profiles

The CLI now includes an `mdt assist` command that prints official assistant setup profiles. It focuses on practical adoption by producing ready-to-copy MCP configuration snippets and suggested repo-local guidance for Claude, Cursor, Copilot, Pi, and generic MCP clients.

This is a major release because the public CLI command model gains a new `Commands::Assist` variant. Downstream crates that exhaustively match command variants will need to handle the new case.

```rust
match command {
    Commands::Assist(args) => run_assist(args),
    other => run_existing_command(other),
}
```

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #117](https://github.com/ifiokjr/mdt/pull/117) · _Closed issues:_ [#109](https://github.com/ifiokjr/mdt/issues/109) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

### 🚀 Feature

#### Expose structured CLI logs with MDT_LOG

The CLI now initializes `tracing-subscriber` with an `EnvFilter` sourced from `MDT_LOG`. This gives operators and contributors a consistent way to inspect command execution without adding ad-hoc debug output or changing normal terminal output.

The subscriber is installed at process startup and defaults to quiet behavior unless the environment variable is set. Users can opt into targeted diagnostics for parser, project-loading, update, or check flows while preserving the existing user-facing command experience.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Support lenient whitespace comparison in check

`mdt check` now honors `[check] comparison = "lenient"` for whitespace-tolerant verification. This mode allows projects to keep external formatters enabled without reporting stale blocks for harmless whitespace rewrites.

The command still reports meaningful content drift, while `mdt update` continues to write exact rendered bytes regardless of the comparison setting.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Run configured formatters during check and update

`mdt update` and `mdt check` now support opt-in `[[formatters]]` configuration. When a formatter matches a target file, `mdt` runs the formatter against the full updated file so template output converges with project tools such as dprint or Prettier.

This lets teams keep normal formatting workflows enabled while still detecting formatter-aware template drift during checks.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Publish the CLI through npm packages

`mdt` now has an official npm distribution channel. Releases prepare a top-level `@m-d-t/cli` package plus platform-specific binary packages for Linux, macOS, and Windows.

Users can install the CLI globally with npm or run it on demand through npx, making adoption easier in JavaScript-heavy projects and environments that do not already have Rust tooling installed.

```bash
npx @m-d-t/cli init
```

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #121](https://github.com/ifiokjr/mdt/pull/121) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Publish official agent skills for mdt

`mdt` now publishes an official `@m-d-t/skills` npm package for Pi and other harnesses that support the Agent Skills standard. The package includes quick-start instructions, MCP tool guidance, and a detailed reference for template syntax, transformers, interpolation, inline blocks, configuration, CLI commands, MCP tools, and source-file patterns.

The release tooling now generates and publishes the skills package alongside the CLI, and `mdt assist pi` points users toward the packaged skill.

```sh
pi install npm:@m-d-t/skills
pi -e npm:@m-d-t/skills
```

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #128](https://github.com/ifiokjr/mdt/pull/128) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

### 🐛 Fixed

#### Respect terminal color settings in check output

`mdt check` now applies ANSI color handling consistently across diagnostics and stale-block summaries. Color is enabled when the terminal supports it or `CLICOLOR_FORCE` is set, and it remains disabled when users pass `--no-color`, set `NO_COLOR`, or set `CLICOLOR=0`.

The result is clearer interactive output without surprising color in scripts or environments that explicitly request plain text.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #120](https://github.com/ifiokjr/mdt/pull/120) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Reuse shared core helpers in CLI surfaces

The CLI now uses shared `mdt_core` helpers for project-root resolution, relative path display, and similar-name scoring. This reduces duplicated logic between app surfaces while preserving the same command behavior and diagnostics users already expect.

Keeping these concerns in one place makes future fixes less likely to drift between CLI, LSP, and MCP integrations.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #141](https://github.com/ifiokjr/mdt/pull/141) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Add package repository metadata

Cargo and npm package manifests now include package-specific repository URLs. This keeps package metadata aligned with monochange manifest linting and points registry users directly to each package's source directory.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #153](https://github.com/ifiokjr/mdt/pull/153)

#### Rename npm packages under the m-d-t scope

The npm distribution has moved from the `@ifi` scope to the `@m-d-t` organization. The top-level CLI package is now `@m-d-t/cli`, the skills package is `@m-d-t/skills`, and all platform-specific binary packages now use the `@m-d-t/cli-*` naming pattern.

This aligns npm package names with the project name and makes the distribution easier to recognize in package registries and install commands.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #130](https://github.com/ifiokjr/mdt/pull/130) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

<details>
<summary><strong>📖 Documentation</strong></summary>

#### Improve first-time installation and quick-start guidance

The installation and quick-start documentation now better serves users who want `mdt` without building Rust source locally. It recommends prebuilt release binaries for non-Rust projects, removes stale version-pinned snippets, and presents a concise first-run workflow.

The new quick start shows how to keep a README section and a source-doc comment synchronized from a single provider, giving new users a practical end-to-end success path.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #113](https://github.com/ifiokjr/mdt/pull/113) · _Closed issues:_ [#106](https://github.com/ifiokjr/mdt/issues/106) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Clarify the documentation drift problem

The README and guide introduction now lead with the core problem `mdt` solves: keeping README sections, source-doc comments, and docs-site content synchronized as projects evolve. The positioning is clearer for library and tool maintainers evaluating whether markdown templates fit their workflow.

The updated copy also explains how editor and agent integrations support a human-first documentation process instead of replacing normal authoring practices.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #114](https://github.com/ifiokjr/mdt/pull/114) · _Closed issues:_ [#107](https://github.com/ifiokjr/mdt/issues/107) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

#### Add adoption walkthroughs for real documentation flows

The documentation now includes proof-of-value and migration walkthroughs that show how to adopt `mdt` in realistic projects. The examples cover synchronizing README content, source documentation, and docs-site pages without forcing teams to rewrite their documentation process.

These guides make it easier to evaluate the tool, migrate incrementally, and understand where provider and consumer blocks fit in existing markdown and source files.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #118](https://github.com/ifiokjr/mdt/pull/118) · _Closed issues:_ [#110](https://github.com/ifiokjr/mdt/issues/110) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

</details>

## 0.4.1 (2026-02-25)

### Features

- Generate a sample `mdt.toml` configuration file when running `mdt init`, providing a helpful starting point with commented-out examples.

### Fixes

#### Fix CI workflow paths and GitHub Pages configuration.

- Fix release workflow manifest path from `crates/mdt_cli/Cargo.toml` to `mdt_cli/Cargo.toml`.
- Enable automatic GitHub Pages configuration in docs-pages workflow.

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

#### Replace `pad_blocks` boolean with `[padding]` configuration section.

The top-level `pad_blocks = true` setting has been replaced with a `[padding]` section that provides fine-grained control over blank lines between block tags and their content:

```toml
[padding]
before = 0 # content on next line (no blank lines)
after = 0
```

The `before` and `after` values accept:

- `false` — Content appears inline with the tag (no newline separator).
- `0` — Content on the very next line (one newline, no blank lines). **Recommended for projects using formatters** like `rustfmt` or `dprint`, as it minimizes whitespace that formatters might alter.
- `1` — One blank line between the tag and content (equivalent to the old `pad_blocks = true` behavior for source files with comment prefixes).
- `2` — Two blank lines, and so on.

When `[padding]` is present but values are omitted, `before` and `after` default to `1`.

**Migration:** Replace `pad_blocks = true` with `[padding]` in your `mdt.toml`. For the same behavior as before, use `[padding]` with no values (defaults to `before = 1, after = 1`). For compatibility with code formatters, use `before = 0, after = 0`.

### Features

#### Consolidate `[ignore]` into `[exclude]` and add new exclusion options.

**Breaking:** The `[ignore]` config section has been removed. Its functionality is now part of `[exclude]`, which uses gitignore-style patterns (supporting negation `!`, directory markers `/`, and all standard gitignore wildcards). Existing `[ignore]` patterns should be moved to `[exclude] patterns`.

**New `[exclude]` sub-properties:**

- `markdown_codeblocks`: Controls whether mdt tags inside fenced code blocks in source files are processed. Can be set to `true` (skip all code blocks), a string like `"ignore"` (skip code blocks whose info string contains the string), or an array of strings (skip code blocks matching any). Defaults to `false`.

- `blocks`: An array of block names to exclude from processing. Any provider or consumer block whose name appears in this list is completely ignored during scanning — it won't be matched, checked, or updated.

**DevEnv integration:** Added `mdt update --ignore-unused-blocks` to the `fix:all` command in `devenv.nix` (runs before `dprint fmt` to ensure content is updated then formatted).

#### Use mdt template blocks for `mdt_core` library documentation and fix formatter compatibility.

**Template blocks in lib docs:** Replace hand-written doc comments on `Block`, `Transformer`, `Argument` structs in `parser.rs` and the module-level doc comment in `lib.rs` with mdt consumer blocks that pull content from `template.t.md` provider blocks. This ensures documentation stays synchronized across the codebase.

**Formatter compatibility fixes:**

- Set `[padding] before = 0, after = 0` in project `mdt.toml` to eliminate blank lines between tags and content that formatters would modify.
- Disable `wrap_comments` and `format_code_in_doc_comments` in `rustfmt.toml` to prevent rustfmt from reflowing doc comment text and reformatting code blocks, which would break the `mdt update → dprint fmt → mdt check` cycle.
- Fix `linePrefix` and `lineSuffix` transformers to trim trailing/leading whitespace on empty lines. Previously, `linePrefix:"//! ":true` would produce `//!` (with trailing space) on empty lines; now it produces `//!` (no trailing space), matching what formatters expect.
- Fix `pad_content_with_config` to use trimmed prefix for blank padding lines, avoiding trailing whitespace on empty comment lines in before/after padding.
- Set `keep_trailing_newline(true)` on the minijinja environment to preserve trailing newlines in rendered template content, fixing a mismatch where minijinja would strip the final newline from provider content.

### Fixes

#### Show all errors in `mdt check` instead of stopping at the first failure.

Previously, `check_project` would abort on the first template render error (e.g., invalid minijinja syntax). Now it collects all render errors alongside stale consumer entries and reports everything in a single pass.

The `CheckResult` struct has a new `render_errors` field containing `RenderError` entries. The CLI and MCP server both display these errors before the stale block list.

#### Fix release and docs-pages CI workflows.

**Release workflow:** Remove the strict version verification step that caused failures when tags were created by knope before version bumps. Add `workflow_dispatch` trigger with a `tag` input so release builds can be manually triggered for any `mdt_cli` tag. Check out the tag ref directly instead of `main` so binaries are built from the tagged commit.

**Docs-pages workflow:** Fix cancellation issue where multiple simultaneous releases caused the valid `mdt_cli` run to be cancelled by a subsequent non-matching release. Changed `cancel-in-progress` to `false` so runs queue instead of cancelling. Add `workflow_dispatch` trigger with an optional `ref` input (tag, branch, or commit SHA) for manually building and deploying docs. Check out the specified ref for both release and manual triggers.

#### Improve error display using miette for rich, contextual diagnostics.

Errors from mdt now include error codes (e.g., `mdt::unclosed_block`), actionable help text, and visual formatting with Unicode markers when color is enabled. The miette handler respects `--no-color` and the `NO_COLOR` environment variable.

Validation diagnostics (unclosed blocks, unknown transformers, unused providers) are now rendered through miette with severity levels (error vs warning) and context-specific help messages.

## 0.3.0 (2026-02-24)

### Breaking Changes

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

### Fixes

#### Add comprehensive CLI integration tests covering all commands and features.

**New tests (28 added, 47 total):**

- `mdt init` — fresh directory creation and existing template detection
- `mdt list` — block listing with provider/consumer counts, empty project, verbose output
- `mdt check --format json` — JSON output for stale and up-to-date states
- `mdt check --format github` — GitHub Actions annotation format
- `mdt check --diff` — unified diff output for stale blocks
- `mdt update --verbose` — verbose output with provider listing and updated file paths
- `--ignore-unused-blocks` — suppresses unused provider diagnostics
- `--ignore-invalid-transformers` — suppresses unknown transformer errors
- `--ignore-unclosed-blocks` — suppresses unclosed block errors
- Missing provider warnings — consumers referencing non-existent providers
- Multiple providers — multiple blocks consumed across multiple files
- Empty project — no providers or consumers
- No subcommand — error message when running `mdt` without a command

**Bug fixes:**

- Sort provider names in verbose output for deterministic ordering

**Snapshot stability:**

- Add path redaction (`[TEMP_DIR]`) to all snapshots containing absolute paths, ensuring reproducibility across machines
- Enable `insta` `filters` feature for regex-based path filtering

#### Increase test coverage across all crates.

**`mdt_core`:** Added 47 new tests covering config file parsing (TOML integers, floats, arrays, tables, datetime; KDL empty nodes, named entries, mixed entries, children, integer/float/bool/null values), project scanning (`scan_project_with_config` with data and pad_blocks, template directories, include patterns, CRLF normalization), diagnostic conversion (unclosed blocks, unknown transformers, invalid transformer args), validation options, error display formatting, and edge cases for `is_template_file`, `find_missing_providers`, and `validate_project`.

**`mdt_lsp`:** Added 28 new tests covering `WorkspaceState::rescan_project` (valid project, invalid config, data loading), `update_document_in_project` (non-file URI, non-template providers), template rendering failure paths for diagnostics/hover/code actions, stale consumers with transformers, provider hover with zero consumers, document symbols for both provider and consumer blocks, completion with multiple providers, `suggest_similar_names` edge cases, and `levenshtein_distance` edge cases.

**`mdt_mcp`:** Added 44 new tests (from 0) covering all MCP server tool methods (`check`, `update`, `list`, `get_block`, `preview`, `init`), helper functions (`resolve_root`, `make_relative`, `scan_ctx`), `get_info` server handler, `Default` trait, and various scenarios including stale consumers, dry-run mode, missing providers, data interpolation, and template file existence checks.

**`mdt_cli`:** Added 13 new snapshot tests covering orphan consumer display in `list` and `check`, verbose output for stale checks with diffs, verbose dry-run updates, verbose update with file listing, and verbose diagnostic warnings with ignore flags for both unclosed blocks and unknown transformers.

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

### Fixes

- Add `cargo-deny` for automated security auditing, license compliance checking, and dependency ban enforcement. Integrates with CI via `EmbarkStudios/cargo-deny-action` and adds `deny:check` to the local `lint:all` workflow.
- Fix docs-pages workflow by enabling automatic GitHub Pages configuration. The `enablement: true` flag on `actions/configure-pages@v5` auto-enables Pages via the GitHub API, resolving the "Get Pages site failed" error.
- Fix release workflow to checkout `main` branch instead of tag ref, and add version verification step to prevent publishing mismatches. Also add `cargo check --workspace` to the knope release workflow to catch build errors before creating tags.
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

#### Implement the mdt language server (LSP) and add `mdt lsp` CLI subcommand.

**LSP features:**

- **Diagnostics:** Warns about stale consumer blocks (content out of date), missing providers (consumer references non-existent provider), and provider blocks in non-template files.
- **Hover:** Shows provider content preview when hovering over consumer tags. Shows consumer count and locations when hovering over provider tags. Displays transformer chain and source file path.
- **Completion:** Suggests block names when typing inside `{=`, `{@`, or `{/` tags. Suggests transformer names (`trim`, `indent`, `codeBlock`, etc.) after pipe `|` characters with usage descriptions.
- **Go to Definition:** Navigates from consumer tag to its provider definition in the template file. From provider tags, navigates to all consumer locations.
- **Document Symbols:** Lists all provider (`@name`) and consumer (`=name`) blocks in the editor outline/breadcrumb.
- **Code Actions:** Offers "Update block" quick-fix for stale consumer blocks that replaces content with the latest provider output.

**CLI integration:** Run `mdt lsp` to start the language server over stdin/stdout. Configure your editor's LSP client to use this command.

**Editor setup examples:**

- **VS Code** (with a generic LSP extension): Set the server command to `mdt lsp`
- **Neovim** (with nvim-lspconfig): `require('lspconfig').mdt.setup({ cmd = { 'mdt', 'lsp' } })`
- **Helix**: Add `[language-server.mdt] command = "mdt" args = ["lsp"]` to `languages.toml`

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

### Fixes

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
