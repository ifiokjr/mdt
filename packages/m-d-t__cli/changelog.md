# Changelog

All notable changes to this project will be documented in this file.

This changelog is managed by [monochange](https://github.com/ifiokjr/monochange).

## [0.9.11](https://github.com/ifiokjr/mdt/releases/tag/v0.9.11) (2026-12-14)

### 🚀 Feature

#### Eliminate `serde` derive bloat from `mdt_lsp` and `mdt_mcp`, fix streaming stdio and minify `@m-d-t/cli`, and shrink docs site assets:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #284](https://github.com/ifiokjr/mdt/pull/284)

- **LSP & MCP (`mdt_lsp`, `mdt_mcp`)**: replaced `serde::Serialize`/`Deserialize` derives with compact direct `serde_json::Value` builders and extractors to eliminate proc-macro monomorphization bloat.
- **npm CLI wrapper (`@m-d-t/cli`)**: switched launcher to direct streaming stdio without buffering and enabled minification (`tsdown.config.json`), reducing `bin/mdt.js` to 2.3 KB.
- **Docs site**: trimmed bundled site assets and fixed asset sizes.

### 🐛 Fixed

#### Speed up `@m-d-t/cli` launcher startup and shrink its JS bundle:

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #294](https://github.com/ifiokjr/mdt/pull/294)

- Emit `bin/mdt.js` as CommonJS (eliminating ESM loader bootstrap and `createRequire(import.meta.url)` overhead on every invocation).
- Inspect `/proc/self/maps` directly (~0.2 ms) instead of generating a full `process.report.getReport()` diagnostic dump (~5–6 ms) when both GNU and musl platform packages are installed on Linux, while retaining `process.report.getReport()` as a fallback.
- Lazily load `node:os` only on the rare POSIX signal-exit fallback path and compact the platform package suffix table.

## [0.9.10](https://github.com/ifiokjr/mdt/releases/tag/v0.9.10) (2026-12-10)

### Changed

- **No package-specific changes were recorded; `@m-d-t/cli` was updated to 0.9.10 as part of group `mdt`.**

## [0.9.9](https://github.com/ifiokjr/mdt/releases/tag/v0.9.9) (2026-11-18)

### Changed

- **No package-specific changes were recorded; `@m-d-t/cli` was updated to 0.9.9 as part of group `mdt`.**

## [0.9.8](https://github.com/ifiokjr/mdt/releases/tag/v0.9.8) (2026-10-27)

### Changed

- **No package-specific changes were recorded; `@m-d-t/cli` was updated to 0.9.8 as part of group `mdt`.**

## [0.9.7](https://github.com/ifiokjr/mdt/releases/tag/v0.9.7) (2026-10-23)

### Changed

- **No package-specific changes were recorded; `@m-d-t/cli` was updated to 0.9.7 as part of group `mdt`.**

## [0.9.6](https://github.com/ifiokjr/mdt/releases/tag/v0.9.6) (2026-10-07)

### Changed

- **No package-specific changes were recorded; `@m-d-t/cli` was updated to 0.9.6 as part of group `mdt`.**

## [0.9.5](https://github.com/ifiokjr/mdt/releases/tag/v0.9.5) (2026-09-20)

### Changed

- **No package-specific changes were recorded; `@m-d-t/cli` was updated to 0.9.5 as part of group `mdt`.**

## [0.9.4](https://github.com/ifiokjr/mdt/releases/tag/v0.9.4) (2026-09-16)

### Changed

- **No package-specific changes were recorded; `@m-d-t/cli` was updated to 0.9.4 as part of group `mdt`.**

## [0.9.3](https://github.com/ifiokjr/mdt/releases/tag/v0.9.3) (2026-09-16)

### Changed

- **No package-specific changes were recorded; `@m-d-t/cli` was updated to 0.9.3 as part of group `mdt`.**

## [0.9.2](https://github.com/ifiokjr/mdt/releases/tag/v0.9.2) (2026-09-07)

### Changed

- No package-specific changes were recorded; `@m-d-t/cli` was updated to 0.9.2 as part of group `mdt`.

## [0.9.1](https://github.com/ifiokjr/mdt/releases/tag/v0.9.1) (2026-08-21)

### Changed

- No package-specific changes were recorded; `@m-d-t/cli` was updated to 0.9.1 as part of group `mdt`.

## [0.9.0](https://github.com/ifiokjr/mdt/releases/tag/v0.9.0) (2026-07-04)

### 🐛 Fixed

#### Add package repository metadata

Cargo and npm package manifests now include package-specific repository URLs. This keeps package metadata aligned with monochange manifest linting and points registry users directly to each package's source directory.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #153](https://github.com/ifiokjr/mdt/pull/153)

<details>
<summary><strong>🔨 Refactor</strong></summary>

#### Remove the legacy npm source folder

The old `npm/` tree has been removed now that npm packages live under `packages/`. Tests and repository metadata now point at the generated package launcher and package directories under `packages/`.

_Owner:_ [@ifiokjr](https://github.com/ifiokjr) · _Review:_ [PR #147](https://github.com/ifiokjr/mdt/pull/147) · _Related issues:_ [#152](https://github.com/ifiokjr/mdt/issues/152)

</details>
