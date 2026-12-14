#!/usr/bin/env bash
set -euo pipefail

usage() {
	cat <<'USAGE'
Compare two benchmark result JSON files.

Usage:
  scripts/benchmark/compare_results.sh \
    --baseline <path> \
    --candidate <path> \
    --output <path> \
    [--markdown <path>] \
    [--relative-threshold-pct <value>] \
    [--absolute-threshold-ms <value>] \
    [--size-relative-threshold-pct <value>] \
    [--size-absolute-threshold-bytes <value>] \
    [--bundle-absolute-threshold-bytes <value>] \
    [--fail-on-regression]

Options:
  --baseline <path>                          Baseline benchmark JSON (required).
  --candidate <path>                         Candidate benchmark JSON (required).
  --output <path>                            Comparison JSON output (required).
  --markdown <path>                          Optional markdown report path.
  --relative-threshold-pct <value>           Percentage threshold for latency regressions (default: 15).
  --absolute-threshold-ms <value>            Absolute ms threshold for latency regressions (default: 1).
  --size-relative-threshold-pct <value>      Percentage threshold for footprint regressions (default: 5).
  --size-absolute-threshold-bytes <value>    Absolute byte threshold for native binary regressions (default: 16384).
  --bundle-absolute-threshold-bytes <value>  Absolute byte threshold for cache/npm/site bundle regressions (default: 256).
  --fail-on-regression                       Exit non-zero when regressions are detected.
USAGE
}

baseline=""
candidate=""
output=""
markdown=""
relative_threshold_pct="15"
absolute_threshold_ms="1"
size_relative_threshold_pct="5"
size_absolute_threshold_bytes="16384"
bundle_absolute_threshold_bytes="256"
fail_on_regression=false

while [[ $# -gt 0 ]]; do
	case "$1" in
	--baseline)
		baseline="${2:-}"
		shift 2
		;;
	--candidate)
		candidate="${2:-}"
		shift 2
		;;
	--output)
		output="${2:-}"
		shift 2
		;;
	--markdown)
		markdown="${2:-}"
		shift 2
		;;
	--relative-threshold-pct)
		relative_threshold_pct="${2:-}"
		shift 2
		;;
	--absolute-threshold-ms)
		absolute_threshold_ms="${2:-}"
		shift 2
		;;
	--size-relative-threshold-pct)
		size_relative_threshold_pct="${2:-}"
		shift 2
		;;
	--size-absolute-threshold-bytes)
		size_absolute_threshold_bytes="${2:-}"
		shift 2
		;;
	--bundle-absolute-threshold-bytes)
		bundle_absolute_threshold_bytes="${2:-}"
		shift 2
		;;
	--fail-on-regression)
		fail_on_regression=true
		shift
		;;
	-h | --help)
		usage
		exit 0
		;;
	*)
		echo "unknown option: $1" >&2
		usage >&2
		exit 1
		;;
	esac
done

if [[ -z "$baseline" || -z "$candidate" || -z "$output" ]]; then
	echo "--baseline, --candidate, and --output are required" >&2
	usage >&2
	exit 1
fi

if ! command -v jq >/dev/null 2>&1; then
	echo "jq is required for compare_results.sh" >&2
	exit 1
fi

mkdir -p "$(dirname "$output")"

jq -n \
	--slurpfile baseline "$baseline" \
	--slurpfile candidate "$candidate" \
	--argjson relative_threshold_pct "$relative_threshold_pct" \
	--argjson absolute_threshold_ms "$absolute_threshold_ms" \
	--argjson size_relative_threshold_pct "$size_relative_threshold_pct" \
	--argjson size_absolute_threshold_bytes "$size_absolute_threshold_bytes" \
	--argjson bundle_absolute_threshold_bytes "$bundle_absolute_threshold_bytes" '
	def to_map($arr):
		reduce $arr[] as $item ({}; .[$item.name] = $item);

	($baseline[0]) as $baseline_doc
	| ($candidate[0]) as $candidate_doc
	| ($baseline_doc.scenarios // []) as $baseline_scenarios
	| ($candidate_doc.scenarios // []) as $candidate_scenarios
	| (to_map($baseline_scenarios)) as $baseline_map
	| (to_map($candidate_scenarios)) as $candidate_map
	| (((($baseline_map | keys) + ($candidate_map | keys)) | unique | sort)) as $scenario_names
	| ($baseline_doc.metrics // {}) as $baseline_metrics
	| ($candidate_doc.metrics // {}) as $candidate_metrics
	| [
		{ name: "binary_bytes", kind: "binary" },
		{ name: "binary_gzip_bytes", kind: "binary" },
		{ name: "release_binary_bytes", kind: "binary" },
		{ name: "release_binary_gzip_bytes", kind: "binary" },
		{ name: "cache_bytes", kind: "bundle" },
		{ name: "npm_bundle_bytes", kind: "bundle" },
		{ name: "npm_bundle_gzip_bytes", kind: "bundle" },
		{ name: "site_total_bytes", kind: "bundle" },
		{ name: "site_html_bytes", kind: "bundle" },
		{ name: "site_assets_bytes", kind: "bundle" },
		{ name: "site_css_bytes", kind: "bundle" },
		{ name: "site_js_bytes", kind: "bundle" },
		{ name: "site_search_json_bytes", kind: "bundle" }
	] as $metric_specs
	| {
		schema_version: 2,
		generated_at_utc: (now | strftime("%Y-%m-%dT%H:%M:%SZ")),
		baseline: {
			label: ($baseline_doc.label // "baseline"),
			generated_at_utc: $baseline_doc.generated_at_utc,
			binary: $baseline_doc.binary
		},
		candidate: {
			label: ($candidate_doc.label // "candidate"),
			generated_at_utc: $candidate_doc.generated_at_utc,
			binary: $candidate_doc.binary
		},
		relative_threshold_pct: $relative_threshold_pct,
		absolute_threshold_ms: $absolute_threshold_ms,
		size_relative_threshold_pct: $size_relative_threshold_pct,
		size_absolute_threshold_bytes: $size_absolute_threshold_bytes,
		bundle_absolute_threshold_bytes: $bundle_absolute_threshold_bytes,
		scenarios: [
			$scenario_names[] as $name
			| ($baseline_map[$name]) as $base
			| ($candidate_map[$name]) as $cand
			| if ($base == null or $cand == null) then
				{
					name: $name,
					status: "missing"
				}
			else
				($base.stats.median_ms) as $base_ms
				| ($cand.stats.median_ms) as $cand_ms
				| ($cand_ms - $base_ms) as $delta_ms
				| (if $base_ms == 0 then 0 else ($delta_ms / $base_ms * 100) end) as $delta_pct
				| {
					name: $name,
					baseline_ms: $base_ms,
					candidate_ms: $cand_ms,
					delta_ms: $delta_ms,
					delta_pct: $delta_pct,
					status: (
						if ($delta_ms > $absolute_threshold_ms and $delta_pct > $relative_threshold_pct) then "regression"
						elif ($delta_ms < (-$absolute_threshold_ms) and $delta_pct < (-$relative_threshold_pct)) then "improvement"
						else "neutral"
						end
					)
				}
			end
		],
		metrics: [
			$metric_specs[] as $spec
			| ($spec.name) as $name
			| ($baseline_metrics[$name]) as $base_val
			| ($candidate_metrics[$name]) as $cand_val
			| select($base_val != null and $cand_val != null)
			| (if $spec.kind == "binary" then $size_absolute_threshold_bytes else $bundle_absolute_threshold_bytes end) as $abs_threshold
			| ($cand_val - $base_val) as $delta_bytes
			| (if $base_val == 0 then 0 else ($delta_bytes / $base_val * 100) end) as $delta_pct
			| {
				name: $name,
				kind: $spec.kind,
				threshold_bytes: $abs_threshold,
				baseline_bytes: $base_val,
				candidate_bytes: $cand_val,
				delta_bytes: $delta_bytes,
				delta_pct: $delta_pct,
				status: (
					if ($delta_bytes > $abs_threshold and $delta_pct > $size_relative_threshold_pct) then "regression"
					elif ($delta_bytes < (-$abs_threshold) and $delta_pct < (-$size_relative_threshold_pct)) then "improvement"
					else "neutral"
					end
				)
			}
		]
	}
	| .missing_count = ([.scenarios[] | select(.status == "missing")] | length)
	| .scenario_regression_count = ([.scenarios[] | select(.status == "regression")] | length)
	| .size_regression_count = ([.metrics[] | select(.status == "regression")] | length)
	| .regression_count = (.scenario_regression_count + .size_regression_count)
	| .improvement_count = (([.scenarios[] | select(.status == "improvement")] | length) + ([.metrics[] | select(.status == "improvement")] | length))
	| .status = (
		if .missing_count > 0 then "invalid"
		elif .regression_count > 0 then "regression"
		else "ok"
		end
	)
' >"$output"

if [[ -n "$markdown" ]]; then
	mkdir -p "$(dirname "$markdown")"
	{
		echo "## mdt Benchmark Comparison"
		echo
		jq -r '
			if .missing_count > 0 then
				"⚠️ **Invalid comparison** — \(.missing_count) missing scenario(s)"
			elif .regression_count > 0 then
				"🔴 **Regressions detected** — \(.regression_count) regression(s) (latency: \(.scenario_regression_count), size: \(.size_regression_count)), \(.improvement_count) improvement(s)"
			elif .improvement_count > 0 then
				"🟢 **Improvements detected** — \(.improvement_count) improvement(s), 0 regressions"
			else
				"✅ **No regressions** — 0 regressions, 0 improvements"
			end
		' "$output"
		echo
		echo "- Baseline: \`$(jq -r '.baseline.label' "$output")\`"
		echo "- Candidate: \`$(jq -r '.candidate.label' "$output")\`"
		echo "- Latency thresholds: > ${relative_threshold_pct}% and > ${absolute_threshold_ms}ms"
		echo "- Native binary size thresholds: > ${size_relative_threshold_pct}% and > ${size_absolute_threshold_bytes} bytes"
		echo "- Cache & bundle size thresholds: > ${size_relative_threshold_pct}% and > ${bundle_absolute_threshold_bytes} bytes"
		echo
		echo "### ⚡ Latency"
		echo
		echo "| Scenario | Baseline (ms) | Candidate (ms) | Delta (ms) | Delta (%) | Status |"
		echo "| --- | ---: | ---: | ---: | ---: | --- |"
		jq -r '
			def fmt:
				if . == null then "-"
				else (((. * 1000) | round) / 1000 | tostring)
				end;
			def fmt_signed:
				if . == null then "-"
				else
					((((. * 1000) | round) / 1000) as $v
					| if $v > 0 then ("+" + ($v | tostring)) else ($v | tostring) end)
				end;
			def status_badge:
				if . == "improvement" then "🟢 improvement"
				elif . == "regression" then "🔴 regression"
				elif . == "missing" then "⚠️ missing"
				else "⚪ neutral"
				end;
			.scenarios[]
			| "| `\(.name)` | \((.baseline_ms | fmt)) | \((.candidate_ms | fmt)) | \((.delta_ms | fmt_signed)) | \((.delta_pct | fmt_signed))% | \((.status | status_badge)) |"
		' "$output"
		if (($(jq '.metrics | length' "$output") > 0)); then
			echo
			echo "### 📦 Binary, Cache & Bundle Footprint"
			echo
			echo "| Metric | Baseline | Candidate | Delta | Delta (%) | Status |"
			echo "| --- | ---: | ---: | ---: | ---: | --- |"
			jq -r '
				def round2: (((. * 100) | round) / 100 | tostring);
				def fmt_bytes:
					if . == null then "-"
					elif (. | fabs) >= 1048576 then ((. / 1048576 | round2) + " MiB")
					elif (. | fabs) >= 1024 then ((. / 1024 | round2) + " KiB")
					else ((. | tostring) + " B")
					end;
				def fmt_delta_bytes:
					if . == null then "-"
					elif . > 0 then ("+" + (. | fmt_bytes))
					else (. | fmt_bytes)
					end;
				def fmt_pct:
					if . == null then "-"
					else
						((((. * 100) | round) / 100) as $v
						| if $v > 0 then ("+" + ($v | tostring)) else ($v | tostring) end)
					end;
				def status_badge:
					if . == "improvement" then "🟢 improvement"
					elif . == "regression" then "🔴 regression"
					elif . == "missing" then "⚠️ missing"
					else "⚪ neutral"
					end;
				.metrics[]
				| "| `\(.name)` | \((.baseline_bytes | fmt_bytes)) | \((.candidate_bytes | fmt_bytes)) | \((.delta_bytes | fmt_delta_bytes)) | \((.delta_pct | fmt_pct))% | \((.status | status_badge)) |"
			' "$output"
		fi
		echo
		echo "🔴 Regressions: $(jq '.regression_count' "$output") (latency: $(jq '.scenario_regression_count' "$output"), size: $(jq '.size_regression_count' "$output")) | 🟢 Improvements: $(jq '.improvement_count' "$output") | ⚠️ Missing: $(jq '.missing_count' "$output")"
	} >"$markdown"
fi

status=$(jq -r '.status' "$output")
regression_count=$(jq -r '.regression_count' "$output")
missing_count=$(jq -r '.missing_count' "$output")

echo "comparison status: $status"
echo "regression_count: $regression_count"
echo "missing_count: $missing_count"

if ((missing_count > 0)); then
	echo "missing scenarios detected between baseline and candidate" >&2
	exit 2
fi

if [[ "$fail_on_regression" == true && "$regression_count" -gt 0 ]]; then
	echo "benchmark regressions exceeded thresholds" >&2
	exit 3
fi
