---
mdt_core: patch
mdt_cli: patch
---

Speed up warm `mdt update`, `mdt info`, and `mdt doctor` runs:

- **Warm `mdt update` fast path (`mdt_core`, `mdt_cli`)**: unscoped strict `mdt update` now short-circuits on matching `clean_check_sig` without decoding cached blocks, loading `[data]`, or evaluating consumers, and defers index-cache persistence so mutating updates pay zero wasted cache I/O while clean no-op updates warm the cache for subsequent `update` and `check` runs. Under `comparison = "lenient"`, `mdt update` never short-circuits.
- **Single config load for `info` and `doctor` (`mdt_core`)**: reuse the already-loaded `MdtConfig` and `ScanOptions` via `scan_project_with_options_detailed` instead of resolving and parsing `mdt.toml` twice per invocation.
- **Buffered stdout (`mdt_cli`)**: buffer `mdt info` and `mdt doctor` text output into a single `write_all` call instead of issuing dozens of unbuffered `println!` syscalls.
