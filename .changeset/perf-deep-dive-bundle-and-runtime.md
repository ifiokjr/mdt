---
mdt_core: minor
mdt_cli: minor
mdt_lsp: minor
mdt_mcp: minor
"@m-d-t/cli": minor
"@m-d-t/skills": minor
---

Deep performance, dependency, and bundle-size overhaul cutting the stripped `mdt` release binary by ~47% (2.73 MB → 1.45 MB; gzipped 1.25 MB → 719 KB), reducing normal runtime dependencies from 60 crates to 6 (0 proc-macros), and speeding up warm checks, no-op/stale updates, and info/list/doctor commands:

- **Zero-dependency replacements (`mdt_core`, `mdt_cli`)**:
  - Replaced `minijinja` with a built-in Jinja-compatible template engine (`mdt_core::template`).
  - Replaced `toml` with a zero-dependency TOML parser (`mdt_core::data_parsers`), `unicode-width` with a compact UAX #11 width table, `globset` with a linear-time glob NFA, `clap`/`clap_complete` with a compact table-driven CLI parser and shell completion generator, `notify` with a lightweight polling watcher, `supports-color` with direct TTY/env detection, `miette`/`thiserror` with lightweight error formatting, and `tracing`/`tracing-subscriber` with a zero-overhead `MDT_LOG` stderr logger (`mdt_core::logging`).
  - Removed `serde` derives and `serde_json::{from_slice, to_vec, to_writer}` across `mdt_core`, `mdt_cli`, `mdt_lsp`, and `mdt_mcp` in favor of direct JSON value builders/extractors.
  - Added `mdt_core::sort` non-generic stable sort helpers (`sort_indices`, `sort_slice_by`, `sort_strings`, `sort_strs`) to eliminate monomorphized `core::slice::sort` bloat, and replaced `{:.1}` float formatting in `template.rs` and `doctor.rs` to drop `float_to_decimal_common_exact`.
  - Compressed embedded agent skill docs with LZSS at build time (`mdt_cli/build.rs`).
- **Runtime & cache improvements**:
  - Upgraded binary index cache to v8 (`BINARY_FORMAT_VERSION = 8`) with compact 6-byte plain block payloads (-25% cache size).
  - Replaced `try_fast_clean_check` / `record_clean_check` with unified `scan_project_for_check` (`CheckScanOutcome`, `CleanCheckStamp`) and `record_clean_check_sig` for single-pass manifest persistence with no redundant manifest re-read.
  - Added `scan_project_for_update` with `RetainedFile` to avoid re-reading files during updates, parallel atomic file writes, single-pass `info`/`doctor`/`init`, and removed the legacy token pipeline.
- **npm & site**:
  - Fixed stdio handling and minified the `@m-d-t/cli` wrapper; trimmed docs site assets (~29% smaller).
- **Breaking changes**:
  - `mdt_core` public types no longer derive `serde::Serialize`/`Deserialize` or `miette::Diagnostic`; `try_fast_clean_check` and `record_clean_check` are replaced by `scan_project_for_check` and `record_clean_check_sig`; cache format v8 automatically invalidates older `.mdt/cache/` entries on first run.
