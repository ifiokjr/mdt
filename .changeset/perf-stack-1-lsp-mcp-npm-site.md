---
mdt_lsp: minor
mdt_mcp: minor
"@m-d-t/cli": minor
---

Eliminate `serde` derive bloat from `mdt_lsp` and `mdt_mcp`, fix streaming stdio and minify `@m-d-t/cli`, and shrink docs site assets:

- **LSP & MCP (`mdt_lsp`, `mdt_mcp`)**: replaced `serde::Serialize`/`Deserialize` derives with compact direct `serde_json::Value` builders and extractors to eliminate proc-macro monomorphization bloat.
- **npm CLI wrapper (`@m-d-t/cli`)**: switched launcher to direct streaming stdio without buffering and enabled minification (`tsdown.config.json`), reducing `bin/mdt.js` to 2.3 KB.
- **Docs site**: trimmed bundled site assets and fixed asset sizes.
