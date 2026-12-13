---
mdt_core: minor
mdt_cli: minor
mdt_lsp: minor
mdt_mcp: minor
---

Replace heavy CLI/core dependencies with zero-dependency implementations, remove all proc-macros from runtime crates, upgrade cache to v7, and fuse update/info/doctor scans:

- **Zero-dependency replacements**: replaced `clap`/`clap_complete` (table-driven CLI parser + shell completion generator), `notify` (polling watcher), `supports-color` (TTY/env detection), `toml` (TOML 1.0 parser), `globset` (linear-time glob NFA), `miette`/`thiserror` (lightweight error formatting), and `tracing`/`tracing-subscriber` (`MDT_LOG` stderr logger).
- **Zero proc-macros**: removed `serde` derives across `mdt_core` and `mdt_cli`, compressing embedded agent skill docs with LZSS at build time (`mdt_cli/build.rs`).
- **Core runtime**: purged the legacy token pipeline, upgraded binary cache to v7, added simple interpolation fast path, fused update pipeline, and single-pass `info`/`doctor`/`init`.
- **Breaking changes**: `mdt_core` public types no longer derive `serde::Serialize`/`Deserialize` or `miette::Diagnostic`; `parse_with_diagnostics` is now infallible.
