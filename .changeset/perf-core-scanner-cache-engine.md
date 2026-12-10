---
mdt_core: patch
mdt_cli: patch
---

Replace full CommonMark AST parsing and `logos`/`snailquote` lexing with a single-pass SIMD markdown scanner and direct tag parser, add a split JSON manifest + compact LEB128 binary index cache (`index-v3.bin`) with zero-read warm checks, deduplicate project root/config/cache loading across `info`, `doctor`, and CLI commands, and reuse `minijinja` rendering state across consumers.
