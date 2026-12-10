---
mdt_core: patch
mdt_cli: patch
mdt_lsp: change
mdt_mcp: change
---

Replace `rmcp`, `schemars`, `chrono`, `uuid`, `tower-lsp-server`, `tokio`, and `owo-colors` with lean native stdio servers, optimize parallel scanning and binary cache v4, and tune the release profile:

- `mdt_mcp`: native JSON-RPC 2.0 stdio transport (`mdt_mcp::protocol`), zero-allocation reuse matching, and removal of the `RUSTSEC-2026-0543` (`chrono`) advisory ignore from `deny.toml`.
- `mdt_lsp`: native Content-Length LSP 3.17 stdio server (`mdt_lsp::protocol`), shared `mdt_core::ConsumerEvaluator` across document blocks, and keystroke hot-path fixes.
- `mdt_core`: parallel work-stealing directory walker, 16 KiB stack read fast-path avoiding redundant `statx`/`lseek` syscalls, prefix/zigzag-delta/string-pooled binary cache v4, and trimmed `minijinja` features.
- `mdt_cli` & workspace profile: drop `owo-colors`, fast-path `--version`/`-V`, and adopt a hybrid release profile (`opt-level = "z"`, `lto = "fat"`, `panic = "abort"`, with `mdt_core` and `memchr` at `opt-level = 3`), bringing the stripped `mdt` binary from 12.01 MiB to 2.84 MiB (1.30 MiB gzip).
