#!/usr/bin/env bash
set -euo pipefail

usage() {
	cat <<'USAGE'
Run the mdt benchmark suite and export JSON results.

Usage:
  scripts/benchmark/run_suite.sh \
    --binary <path> \
    --output <path> \
    [--label <name>] \
    [--iterations <count>] \
    [--warmup <count>] \
    [--files <count>] \
    [--heavy-files <count>] \
    [--workdir <path>]

Options:
  --binary <path>        Path to the mdt binary to benchmark (required).
  --output <path>        JSON output path (required).
  --label <name>         Logical label for this result set (default: unnamed).
  --iterations <count>   Timed iterations per scenario (default: 9).
  --warmup <count>       Warmup iterations per scenario (default: 2).
  --files <count>        Number of generated fixture files (default: 180).
  --heavy-files <count>  Number of generated heavy-markdown files (default: 24).
  --workdir <path>       Working directory for temporary benchmark fixtures.
USAGE
}

json_escape() {
	local value="$1"
	value=${value//\\/\\\\}
	value=${value//\"/\\\"}
	value=${value//$'\n'/\\n}
	value=${value//$'\r'/\\r}
	value=${value//$'\t'/\\t}
	printf '%s' "$value"
}

join_by() {
	local delimiter="$1"
	shift
	local first=true
	for token in "$@"; do
		if [[ "$first" == true ]]; then
			printf '%s' "$token"
			first=false
		else
			printf '%s%s' "$delimiter" "$token"
		fi
	done
}

calc_stats_json() {
	local values=("$@")
	if ((${#values[@]} == 0)); then
		echo '{"min_ms":0,"max_ms":0,"mean_ms":0,"median_ms":0,"p95_ms":0,"samples_ms":[]}'
		return
	fi

	local sorted
	sorted=$(printf '%s\n' "${values[@]}" | sort -n)

	local min_ms
	min_ms=$(printf '%s\n' "$sorted" | awk 'NF {print; exit}')
	local max_ms
	max_ms=$(printf '%s\n' "$sorted" | awk 'NF {value=$1} END {print value}')
	local mean_ms
	mean_ms=$(printf '%s\n' "$sorted" | awk 'NF {sum += $1; count += 1} END {if (count == 0) {print 0} else {printf "%.3f", sum / count}}')

	local median_ms
	median_ms=$(printf '%s\n' "$sorted" | awk '
		NF { values[count] = $1; count += 1 }
		END {
			if (count == 0) {
				print 0;
				exit;
			}
			mid = int(count / 2);
			if (count % 2 == 1) {
				printf "%.3f", values[mid];
			} else {
				printf "%.3f", (values[mid - 1] + values[mid]) / 2;
			}
		}
	')

	local p95_ms
	p95_ms=$(printf '%s\n' "$sorted" | awk '
		NF { values[count] = $1; count += 1 }
		END {
			if (count == 0) {
				print 0;
				exit;
			}
			p95_index = int((count * 95 + 99) / 100) - 1;
			if (p95_index < 0) {
				p95_index = 0;
			}
			if (p95_index >= count) {
				p95_index = count - 1;
			}
			printf "%.3f", values[p95_index];
		}
	')

	local sample_json
	sample_json="$(printf '%s\n' "$sorted" | awk 'NF {if (count > 0) {printf ","}; printf "%.3f", $1; count += 1} END {if (count == 0) {printf ""}}')"
	if [[ -z "$sample_json" ]]; then
		sample_json='[]'
	else
		sample_json="[$sample_json]"
	fi

	cat <<EOF_STATS
{"min_ms":$min_ms,"max_ms":$max_ms,"mean_ms":$mean_ms,"median_ms":$median_ms,"p95_ms":$p95_ms,"samples_ms":$sample_json}
EOF_STATS
}

# Time a single child invocation using CLOCK_MONOTONIC inside Perl so Perl
# interpreter startup is completely excluded from the elapsed time.
run_exec_timed() {
	local expected_exit="$1"
	shift
	perl -MTime::HiRes=clock_gettime,CLOCK_MONOTONIC -e '
		use strict;
		use warnings;
		my $expected = shift @ARGV;
		my $t0 = clock_gettime(CLOCK_MONOTONIC);
		my $pid = fork();
		die "fork failed: $!" unless defined $pid;
		if ($pid == 0) {
			open STDOUT, ">", "/dev/null" or exit 126;
			open STDERR, ">", "/dev/null" or exit 126;
			exec @ARGV;
			exit 127;
		}
		waitpid($pid, 0);
		my $t1 = clock_gettime(CLOCK_MONOTONIC);
		my $code = ($? >> 8);
		if ($code != $expected) {
			print STDERR "command failed with unexpected exit code: expected=$expected actual=$code command=@ARGV\n";
			exit 1;
		}
		printf "%.3f\n", ($t1 - $t0) * 1000.0;
	' "$expected_exit" "$@"
}

run_command_timed() {
	local expected_exit="$1"
	local project_dir="$2"
	shift 2
	run_exec_timed "$expected_exit" "$binary" --no-color --path "$project_dir" "$@"
}

scenario_json_entries=()

record_scenario() {
	local name="$1"
	local command_text="$2"
	local expected_exit="$3"
	shift 3
	local samples=("$@")

	local stats_json
	stats_json=$(calc_stats_json "${samples[@]}")
	local escaped_name
	escaped_name=$(json_escape "$name")
	local escaped_command
	escaped_command=$(json_escape "$command_text")

	scenario_json_entries+=("{\"name\":\"$escaped_name\",\"command\":\"$escaped_command\",\"expected_exit\":$expected_exit,\"iterations\":${#samples[@]},\"stats\":$stats_json}")
}

run_standalone_scenario() {
	local name="$1"
	local expected_exit="$2"
	shift 2
	local args=("$@")
	local samples=()

	for ((i = 1; i <= warmup; i++)); do
		run_exec_timed "$expected_exit" "$binary" "${args[@]}" >/dev/null
	done

	for ((i = 1; i <= iterations; i++)); do
		samples+=("$(run_exec_timed "$expected_exit" "$binary" "${args[@]}")")
	done

	record_scenario "$name" "${args[*]}" "$expected_exit" "${samples[@]}"
}

run_non_mutating_scenario() {
	local name="$1"
	local source_fixture="$2"
	local cache_mode="$3"
	local expected_exit="$4"
	shift 4
	local command=("$@")
	local case_dir="$suite_dir/case-$name"
	local samples=()

	rm -rf "$case_dir"
	cp -R "$source_fixture" "$case_dir"

	for ((i = 1; i <= warmup; i++)); do
		if [[ "$cache_mode" == "cold" ]]; then
			rm -rf "$case_dir/.mdt"
		fi
		run_command_timed "$expected_exit" "$case_dir" "${command[@]}" >/dev/null
	done

	for ((i = 1; i <= iterations; i++)); do
		if [[ "$cache_mode" == "cold" ]]; then
			rm -rf "$case_dir/.mdt"
		fi
		samples+=("$(run_command_timed "$expected_exit" "$case_dir" "${command[@]}")")
	done

	record_scenario "$name" "${command[*]}" "$expected_exit" "${samples[@]}"
}

run_incremental_scenario() {
	local name="$1"
	local source_fixture="$2"
	local target_rel="$3"
	local expected_exit="$4"
	shift 4
	local command=("$@")
	local case_dir="$suite_dir/case-$name"
	local target_file="$case_dir/$target_rel"
	local samples=()

	rm -rf "$case_dir"
	cp -R "$source_fixture" "$case_dir"
	# Prime cache once before incremental edits.
	run_command_timed "$expected_exit" "$case_dir" "${command[@]}" >/dev/null

	for ((i = 1; i <= warmup; i++)); do
		printf '\n<!-- bench-warmup-%s -->\n' "$i" >>"$target_file"
		run_command_timed "$expected_exit" "$case_dir" "${command[@]}" >/dev/null
	done

	for ((i = 1; i <= iterations; i++)); do
		printf '\n<!-- bench-iter-%s -->\n' "$i" >>"$target_file"
		samples+=("$(run_command_timed "$expected_exit" "$case_dir" "${command[@]}")")
	done

	record_scenario "$name" "${command[*]}" "$expected_exit" "${samples[@]}"
}

run_mutating_scenario() {
	local name="$1"
	local source_fixture="$2"
	local expected_exit="$3"
	shift 3
	local command=("$@")
	local case_dir="$suite_dir/case-$name"
	local samples=()

	for ((i = 1; i <= warmup; i++)); do
		rm -rf "$case_dir"
		cp -R "$source_fixture" "$case_dir"
		run_command_timed "$expected_exit" "$case_dir" "${command[@]}" >/dev/null
	done

	for ((i = 1; i <= iterations; i++)); do
		rm -rf "$case_dir"
		cp -R "$source_fixture" "$case_dir"
		samples+=("$(run_command_timed "$expected_exit" "$case_dir" "${command[@]}")")
	done

	record_scenario "$name" "${command[*]}" "$expected_exit" "${samples[@]}"
}

binary=""
output=""
label="unnamed"
iterations=9
warmup=2
file_count=180
heavy_file_count=24
workdir=""

while [[ $# -gt 0 ]]; do
	case "$1" in
	--binary)
		binary="${2:-}"
		shift 2
		;;
	--output)
		output="${2:-}"
		shift 2
		;;
	--label)
		label="${2:-}"
		shift 2
		;;
	--iterations)
		iterations="${2:-}"
		shift 2
		;;
	--warmup)
		warmup="${2:-}"
		shift 2
		;;
	--files)
		file_count="${2:-}"
		shift 2
		;;
	--heavy-files)
		heavy_file_count="${2:-}"
		shift 2
		;;
	--workdir)
		workdir="${2:-}"
		shift 2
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

if [[ -z "$binary" ]]; then
	echo "--binary is required" >&2
	exit 1
fi

if [[ -z "$output" ]]; then
	echo "--output is required" >&2
	exit 1
fi

if [[ ! -x "$binary" ]]; then
	echo "binary is not executable: $binary" >&2
	exit 1
fi

for numeric_arg in iterations warmup file_count heavy_file_count; do
	value="${!numeric_arg}"
	if ! [[ "$value" =~ ^[0-9]+$ ]]; then
		case "$numeric_arg" in
		file_count)
			echo "--files must be a non-negative integer" >&2
			;;
		heavy_file_count)
			echo "--heavy-files must be a non-negative integer" >&2
			;;
		*)
			echo "--$numeric_arg must be a non-negative integer" >&2
			;;
		esac
		exit 1
	fi
done

if ((iterations < 1)); then
	echo "--iterations must be >= 1" >&2
	exit 1
fi

if ((file_count < 1)); then
	echo "--files must be >= 1" >&2
	exit 1
fi

if ((heavy_file_count < 1)); then
	echo "--heavy-files must be >= 1" >&2
	exit 1
fi

if [[ -z "$workdir" ]]; then
	workdir=$(mktemp -d -t mdt-benchmark-suite-XXXXXX)
	cleanup_workdir=true
else
	mkdir -p "$workdir"
	cleanup_workdir=false
fi

suite_dir="$workdir/suite"
rm -rf "$suite_dir"
mkdir -p "$suite_dir"

stale_fixture="$suite_dir/workload-stale"
clean_fixture="$suite_dir/workload-clean"
heavy_fixture="$suite_dir/workload-heavy-clean"

script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
"$script_dir/generate_workload.sh" --output "$stale_fixture" --files "$file_count" --profile standard >/dev/null
"$script_dir/generate_workload.sh" --output "$heavy_fixture" --files "$heavy_file_count" --profile heavy-markdown >/dev/null

cp -R "$stale_fixture" "$clean_fixture"
"$binary" --no-color --path "$clean_fixture" update >/dev/null
"$binary" --no-color --path "$clean_fixture" check >/dev/null
"$binary" --no-color --path "$heavy_fixture" update >/dev/null

binary_bytes=$(wc -c <"$binary" | tr -d '[:space:]')
binary_gzip_bytes=$(gzip -6 -c "$binary" | wc -c | tr -d '[:space:]')
cache_bytes=0
if [[ -d "$clean_fixture/.mdt/cache" ]]; then
	cache_bytes=$(find "$clean_fixture/.mdt/cache" -type f -exec cat {} + 2>/dev/null | wc -c | tr -d '[:space:]')
fi

run_standalone_scenario "startup_version" 0 --version
run_non_mutating_scenario "check_cold_clean" "$clean_fixture" "cold" 0 check
run_non_mutating_scenario "check_warm_clean" "$clean_fixture" "warm" 0 check
run_incremental_scenario "check_incremental_1file" "$clean_fixture" "modules/group-01/module-0001.md" 0 check
run_non_mutating_scenario "check_cold_stale" "$stale_fixture" "cold" 1 check
run_non_mutating_scenario "check_diff_stale" "$stale_fixture" "cold" 1 check --diff
run_mutating_scenario "update_stale" "$stale_fixture" 0 update
run_mutating_scenario "update_noop_clean" "$clean_fixture" 0 update
run_non_mutating_scenario "list_clean" "$clean_fixture" "warm" 0 list
run_non_mutating_scenario "info_clean" "$clean_fixture" "warm" 0 info
run_non_mutating_scenario "doctor_warm" "$clean_fixture" "warm" 0 doctor
run_non_mutating_scenario "heavy_markdown_cold" "$heavy_fixture" "cold" 0 check

mkdir -p "$(dirname "$output")"

escaped_label=$(json_escape "$label")
escaped_binary=$(json_escape "$binary")
generated_at_utc=$(date -u +"%Y-%m-%dT%H:%M:%SZ")
scenario_joined=$(join_by , "${scenario_json_entries[@]}")

cat >"$output" <<EOF_JSON
{
	"schema_version": 2,
	"generated_at_utc": "${generated_at_utc}",
	"label": "${escaped_label}",
	"binary": "${escaped_binary}",
	"iterations": ${iterations},
	"warmup": ${warmup},
	"file_count": ${file_count},
	"heavy_file_count": ${heavy_file_count},
	"metrics": {
		"binary_bytes": ${binary_bytes},
		"binary_gzip_bytes": ${binary_gzip_bytes},
		"cache_bytes": ${cache_bytes}
	},
	"scenarios": [${scenario_joined}]
}
EOF_JSON

echo "benchmark suite complete: $output"

if [[ "$cleanup_workdir" == true ]]; then
	rm -rf "$workdir"
fi
