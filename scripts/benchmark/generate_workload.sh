#!/usr/bin/env bash
set -euo pipefail

usage() {
	cat <<'USAGE'
Generate a deterministic benchmark workload for mdt.

Usage:
  scripts/benchmark/generate_workload.sh --output <dir> [--files <count>] [--profile <standard|heavy-markdown>]

Options:
  --output <dir>                        Target directory for generated workload (required).
  --files <count>                       Number of markdown files to generate (default: 180 for standard, 24 for heavy-markdown).
  --profile <standard|heavy-markdown>   Workload profile to generate (default: standard).
USAGE
}

output_dir=""
file_count=""
profile="standard"

while [[ $# -gt 0 ]]; do
	case "$1" in
	--output)
		output_dir="${2:-}"
		shift 2
		;;
	--files)
		file_count="${2:-}"
		shift 2
		;;
	--profile)
		profile="${2:-}"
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

if [[ -z "$output_dir" ]]; then
	echo "--output is required" >&2
	usage >&2
	exit 1
fi

case "$profile" in
standard)
	if [[ -z "$file_count" ]]; then
		file_count=180
	fi
	;;
heavy-markdown)
	if [[ -z "$file_count" ]]; then
		file_count=24
	fi
	;;
*)
	echo "unknown profile: $profile (expected standard or heavy-markdown)" >&2
	exit 1
	;;
esac

if ! [[ "$file_count" =~ ^[0-9]+$ ]]; then
	echo "--files must be a positive integer" >&2
	exit 1
fi

if ((file_count < 1)); then
	echo "--files must be >= 1" >&2
	exit 1
fi

rm -rf "$output_dir"
mkdir -p "$output_dir/.templates"

cat >"$output_dir/package.json" <<'JSON'
{
	"name": "mdt-benchmark-fixture",
	"version": "1.0.0",
	"description": "Deterministic fixture used for CI benchmark comparisons"
}
JSON

cat >"$output_dir/mdt.toml" <<'TOML'
[templates]
paths = [".templates"]

[data]
package = "package.json"

[padding]
before = 0
after = 0
TOML

if [[ "$profile" == "heavy-markdown" ]]; then
	mkdir -p "$output_dir/docs"

	cat >"$output_dir/.templates/heavy.t.md" <<'TEMPLATE'
<!-- {@summary} -->

{{ package.name }} v{{ package.version }} — {{ package.description }}

| Metric | Target | Notes |
| --- | --- | --- |
| Scanner | SIMD | Skips prose, fences, and inline code spans |
| Cache | Binary | Split manifest and compact index |

<!-- {/summary} -->
TEMPLATE

	perl -e '
		use strict;
		use warnings;
		my ($dir, $count) = @ARGV;
		my $para = "Lorem ipsum dolor sit amet, consectetur adipiscing elit. Sed do eiusmod tempor incididunt ut labore et dolore magna aliqua. Ut enim ad minim veniam, quis nostrud exercitation ullamco laboris nisi ut aliquip ex ea commodo consequat.\n\n";
		my $fence = "```markdown\n<!-- {=ignoredInsideFence} -->\nexample fenced content\n<!-- {/ignoredInsideFence} -->\n```\n\n";
		my $quote = "> Quoted prose with `inline <!-- {=ignoredInCodeSpan} -->` and escaped \\<!-- {=ignoredEscaped} --> text.\n\n";
		my $table = "| Column A | Column B | Column C |\n| --- | :---: | ---: |\n" . ("| row_alpha | row_beta | 12345 |\n" x 12) . "\n";
		my $chunk = ($para x 8) . $fence . $quote . $table . "<!-- plain html comment without mdt tag -->\n\n";
		for my $i (1 .. $count) {
			my $id = sprintf("%04d", $i);
			open my $fh, ">", "$dir/docs/heavy-$id.md" or die "write failed: $!";
			print $fh "# Heavy Document $id\n\n";
			print $fh ($chunk x 6);
			print $fh "<!-- {=summary|trim} -->\nstale summary $id\n<!-- {/summary} -->\n\n";
			print $fh ($chunk x 4);
			close $fh;
		}
	' "$output_dir" "$file_count"

	echo "generated heavy-markdown workload at $output_dir with $file_count markdown files"
	exit 0
fi

mkdir -p "$output_dir/modules"

cat >"$output_dir/.templates/template.t.md" <<'TEMPLATE'
<!-- {@overview} -->

{{ package.name }} v{{ package.version }}

{{ package.description }}

<!-- {/overview} -->

<!-- {@usage} -->

Run `mdt check` to verify all consumer blocks are synchronized.
Run `mdt update` to rewrite stale content.

<!-- {/usage} -->

<!-- {@api} -->

pub fn benchmark_fixture_example() -> &'static str {
    "ok"
}

<!-- {/api} -->

<!-- {@notes} -->

This fixture is intentionally deterministic.
Do not manually edit generated files in CI.

<!-- {/notes} -->
TEMPLATE

for ((i = 1; i <= file_count; i++)); do
	module_id=$(printf "%04d" "$i")
	group_id=$(printf "%02d" "$(((i - 1) / 20 + 1))")
	group_dir="$output_dir/modules/group-$group_id"
	mkdir -p "$group_dir"

	cat >"$group_dir/module-$module_id.md" <<EOF_MODULE
# Module $module_id

<!-- {=overview|trim} -->
stale overview $module_id
<!-- {/overview} -->

<!-- {=usage|trim} -->
stale usage $module_id
<!-- {/usage} -->

<!-- {=api|trim} -->
stale api $module_id
<!-- {/api} -->

<!-- {=notes|trim} -->
stale notes $module_id
<!-- {/notes} -->
EOF_MODULE
done

# One Rust source file per group, so the benchmark also exercises the
# source-comment scanner (`// <!-- {=...} -->` tags) on every scenario.
group_count=$(((file_count + 19) / 20))
mkdir -p "$output_dir/src"

for ((g = 1; g <= group_count; g++)); do
	group_id=$(printf "%02d" "$g")

	cat >"$output_dir/src/group-$group_id.rs" <<EOF_SOURCE
//! Benchmark fixture group $group_id.

// <!-- {=overview|trim|linePrefix:"// ":true} -->
// stale overview group $group_id
// <!-- {/overview} -->

// <!-- {=usage|trim|linePrefix:"// ":true} -->
// stale usage group $group_id
// <!-- {/usage} -->

// <!-- {=api|trim|linePrefix:"// ":true} -->
// stale api group $group_id
// <!-- {/api} -->

pub fn group_${group_id}_fixture() -> &'static str {
	"ok"
}
EOF_SOURCE
done

echo "generated workload at $output_dir with $file_count markdown files and $group_count rust source files"
