# Benchmarking and Regressions

This project tracks CLI performance continuously in CI.

## What CI benchmarks

The benchmark workflow compares two revisions in the **same CI job** and **same Docker container**:

- `baseline`: merge-base with `main` (for pull requests) or previous commit (for pushes to `main`)
- `candidate`: the commit under test

Each revision is built in `--release` mode, then benchmarked against the same deterministic workload.

Scenarios currently include:

- `startup_version`
- `npm_launcher_version`
- `check_cold_clean`
- `check_warm_clean`
- `check_incremental_1file`
- `check_cold_stale`
- `check_diff_stale`
- `update_stale`
- `update_noop_clean`
- `update_noop_warm`
- `list_clean`
- `info_clean`
- `doctor_warm`
- `heavy_markdown_cold`

Footprint metrics tracked and gated on every run include:

- Native binary size (`binary_bytes`, `binary_gzip_bytes`, plus `release_binary_bytes` and `release_binary_gzip_bytes` when a compact release binary is built)
- Index cache footprint (`cache_bytes`)
- `@m-d-t/cli` npm launcher bundle (`npm_bundle_bytes`, `npm_bundle_gzip_bytes`)
- Docs site bundle (`site_total_bytes`, `site_html_bytes`, `site_assets_bytes`, `site_css_bytes`, `site_js_bytes`, `site_search_json_bytes`)

## Consistency strategy

Absolute runtimes naturally drift as GitHub runners evolve. To keep comparisons stable, we enforce:

- Same machine for both baseline and candidate (single job)
- Same container image (`rust:1.86.0-bookworm`)
- Same generated workload and iteration counts
- Median-based comparisons with combined thresholds

A latency regression is only flagged when **both** are true:

- Relative slowdown exceeds `BENCH_RELATIVE_THRESHOLD_PCT`
- Absolute slowdown exceeds `BENCH_ABSOLUTE_THRESHOLD_MS`

A size regression is only flagged when **both** are true:

- Relative growth exceeds `BENCH_SIZE_RELATIVE_THRESHOLD_PCT`
- Absolute growth exceeds `BENCH_SIZE_ABSOLUTE_THRESHOLD_BYTES` (native binaries) or `BENCH_BUNDLE_ABSOLUTE_THRESHOLD_BYTES` (cache, npm bundle, and site assets)

This avoids failing on tiny, noisy deltas while locking in runtime, binary size, and bundle size wins.

## Regression policy

If benchmark regressions are detected on a pull request, the PR must include a `## Benchmark Justification` section in the PR description explaining why the tradeoff is acceptable.

Without this section, the benchmark workflow fails.

## Historical records

Each benchmark run uploads artifacts with:

- Baseline results (`baseline.json`)
- Candidate results (`candidate.json`)
- Comparison report (`compare.json`, `compare.md`)

CI also posts an updated benchmark report comment on pull requests.
