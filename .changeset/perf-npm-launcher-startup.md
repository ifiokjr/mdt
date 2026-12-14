---
"@m-d-t/cli": patch
---

Speed up `@m-d-t/cli` launcher startup and shrink its JS bundle:

- Emit `bin/mdt.js` as CommonJS (eliminating ESM loader bootstrap and `createRequire(import.meta.url)` overhead on every invocation).
- Inspect `/proc/self/maps` directly (~0.2 ms) instead of generating a full `process.report.getReport()` diagnostic dump (~5–6 ms) when both GNU and musl platform packages are installed on Linux, while retaining `process.report.getReport()` as a fallback.
- Lazily load `node:os` only on the rare POSIX signal-exit fallback path and compact the platform package suffix table.
