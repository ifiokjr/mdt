# Benchmark Harness

This folder contains the CLI benchmark harness used by CI on pull requests and pushes to `main`.

## Scripts

- `generate_workload.sh`: creates deterministic synthetic projects:
  - `--profile standard` (default): markdown modules plus one Rust source file per group exercising both markdown and source-comment scanning.
  - `--profile heavy-markdown`: large markdown documents with prose, tables, code fences, inline code spans, and comments to guard markdown scanning throughput.
- `run_suite.sh`: measures startup latency (`--version`), cold/warm/incremental checks, diff, update, `list`, `info`, `doctor`, and heavy-markdown cold checks using `CLOCK_MONOTONIC` inside Perl (excluding interpreter startup overhead), plus stripped binary size, gzip size, and cache footprint.
- `compare_results.sh`: compares baseline and candidate JSON results across both latency scenarios and binary/cache footprint metrics, writing comparison JSON and a markdown PR report.

## Local usage

Build a release binary first:

```bash
cargo build --release --locked --manifest-path mdt_cli/Cargo.toml
```

Run the suite:

```bash
scripts/benchmark/run_suite.sh \
  --binary ./target/release/mdt \
  --output /tmp/mdt-benchmark-candidate.json \
  --label candidate
```

Compare two runs:

```bash
scripts/benchmark/compare_results.sh \
  --baseline /tmp/mdt-benchmark-baseline.json \
  --candidate /tmp/mdt-benchmark-candidate.json \
  --output /tmp/mdt-benchmark-compare.json \
  --markdown /tmp/mdt-benchmark-compare.md \
  --fail-on-regression
```
