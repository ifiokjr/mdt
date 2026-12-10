---
mdt_core: change
mdt_cli: patch
mdt_lsp: patch
mdt_mcp: patch
---

Replace `miette/fancy`, `similar`, `globset`, `ignore`, `tracing-subscriber`, `kdl`, `serde-saphyr`, `serde_ini`, and `toml/display` with lean zero-regex and native implementations:

- `mdt_core::glob`: zero-regex glob and `.gitignore` matcher (`ScanOptions::include_set` now uses `mdt_core::glob::GlobSet`).
- `mdt_core::logging`: lightweight `MDT_LOG` tracing subscriber shared across `mdt_cli`, `mdt_lsp`, and `mdt_mcp`.
- `mdt_core::data_parsers`: native INI, KDL v2, and YAML 1.2 parsers (eliminating `encoding_rs` and its `deny.toml` license exception).
- `mdt_cli`: lean 80-column diagnostic renderer and Myers line diff replacing `miette/fancy` and `similar`.
