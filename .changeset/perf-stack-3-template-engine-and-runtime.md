---
mdt_core: minor
mdt_cli: minor
mdt_lsp: minor
mdt_mcp: minor
"@m-d-t/skills": minor
---

Replace `minijinja` and `unicode-width` with built-in zero-dependency implementations, upgrade binary cache to v8, unify single-walk clean check, add parallel atomic writes, and eliminate sort/float monomorphization bloat:

- **Built-in template engine & UAX #11 width**: replaced `minijinja` with `mdt_core::template` (Jinja-compatible) and `unicode-width` with a compact UAX #11 width table, bringing normal external runtime crates down to 5 (`memchr`, `serde_json`, `itoa`, `serde_core`, `zmij`) and cutting the stripped `mdt` binary by 47% overall (2.60 MiB → 1.38 MiB; gzipped 1.19 MiB → 701.7 KiB).
- **Runtime & cache v8**: upgraded binary index cache to v8 (6-byte plain block payloads, −24% cache size), replaced `try_fast_clean_check`/`record_clean_check` with single-walk `scan_project_for_check` (`CheckScanOutcome`, `CleanCheckStamp`) and `record_clean_check_sig`, added `scan_project_for_update` (`RetainedFile`), and parallelized atomic file writes (−64.7% `update_stale` latency).
- **Codegen compaction**: added `mdt_core::sort` non-generic stable sort helpers across workspace crates (−62.1 KiB) and dropped `{:.1}` float-exact formatting in `template.rs` and `doctor.rs`.
- **Docs & skills**: updated documentation, templates, snapshots, and agent skill files to reflect the built-in template engine and `MDT_LOG` logger.
