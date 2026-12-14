# Benchmark Harness

This folder contains the CLI benchmark harness used by CI on pull requests and pushes to `main`.

## Scripts

- `generate_workload.sh`: creates deterministic synthetic projects:
  - `--profile standard` (default): markdown modules plus one Rust source file per group exercising both markdown and source-comment scanning.
  - `--profile heavy-markdown`: large markdown documents with prose, tables, code fences, inline code spans, and comments to guard markdown scanning throughput.
- `run_suite.sh`: measures startup latency (`--version`), optional `@m-d-t/cli` npm launcher startup (`npm_launcher_version`), cold/warm/incremental checks, diff, stale/clean/warm updates, `list`, `info`, `doctor`, and heavy-markdown cold checks using `CLOCK_MONOTONIC` inside Perl (excluding interpreter startup overhead), plus native binary size (standard and optional compact release), gzip size, cache footprint, npm launcher bundle size, and docs site asset sizes.
- `compare_results.sh`: compares baseline and candidate JSON results across latency scenarios and native binary, cache, npm bundle, and site footprint metrics with category-specific regression thresholds, writing comparison JSON and a markdown PR report.

## Local usage

Build a release binary first:

```bash
cargo build --release --locked --manifest-path mdt_cli/Cargo.toml
```

Optionally build the npm launcher and docs site to include bundle metrics:

```bash
pnpm build
pnpm site:build /tmp/mdt-site
```

Run the suite:

```bash
scripts/benchmark/run_suite.sh \
  --binary ./target/release/mdt \
  --npm-bundle ./packages/m-d-t__cli/bin/mdt.js \
  --site-dir /tmp/mdt-site \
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
