#!/usr/bin/env bash
set -euo pipefail

# Single source of truth for compact release builds shared by
# .github/workflows/publish.yml and .github/workflows/benchmark.yml.
readonly COMPACT_TOOLCHAIN="nightly-2026-12-13"
readonly COMPACT_BUILD_STD="std,panic_abort"
readonly COMPACT_BUILD_STD_FEATURES="optimize_for_size"
readonly COMPACT_RUSTFLAGS="-Zunstable-options -Cpanic=immediate-abort -Zlocation-detail=none"

usage() {
	cat <<'USAGE'
Configure or build compact mdt release binaries with build-std.

Usage:
  scripts/release/build-compact.sh --print-toolchain
  scripts/release/build-compact.sh --print-env [--target <triple>]
  scripts/release/build-compact.sh --build --manifest-path <path> --target <triple> [--target-dir <dir>]
USAGE
}

mode=""
target=""
manifest_path=""
target_dir=""

while [[ $# -gt 0 ]]; do
	case "$1" in
	--print-toolchain)
		mode="print-toolchain"
		shift
		;;
	--print-env)
		mode="print-env"
		shift
		;;
	--build)
		mode="build"
		shift
		;;
	--target)
		target="${2:-}"
		shift 2
		;;
	--manifest-path)
		manifest_path="${2:-}"
		shift 2
		;;
	--target-dir)
		target_dir="${2:-}"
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

resolved_rustflags() {
	local flags="${RUSTFLAGS:+${RUSTFLAGS} }${COMPACT_RUSTFLAGS}"
	if [[ "$target" != *windows* ]]; then
		flags="${flags} -Cforce-unwind-tables=no"
	fi
	if [[ "$target" == *windows-msvc ]]; then
		flags="${flags} -C target-feature=+crt-static"
	fi
	printf '%s' "$flags"
}

case "$mode" in
print-toolchain)
	printf '%s\n' "$COMPACT_TOOLCHAIN"
	;;
print-env)
	printf 'RUSTUP_TOOLCHAIN=%s\n' "$COMPACT_TOOLCHAIN"
	printf 'CARGO_UNSTABLE_BUILD_STD=%s\n' "$COMPACT_BUILD_STD"
	printf 'CARGO_UNSTABLE_BUILD_STD_FEATURES=%s\n' "$COMPACT_BUILD_STD_FEATURES"
	printf 'RUSTFLAGS=%s\n' "$(resolved_rustflags)"
	;;
build)
	if [[ -z "$manifest_path" || -z "$target" ]]; then
		echo "--manifest-path and --target are required for --build" >&2
		usage >&2
		exit 1
	fi

	export RUSTUP_TOOLCHAIN="$COMPACT_TOOLCHAIN"
	export CARGO_UNSTABLE_BUILD_STD="$COMPACT_BUILD_STD"
	export CARGO_UNSTABLE_BUILD_STD_FEATURES="$COMPACT_BUILD_STD_FEATURES"
	export RUSTFLAGS
	RUSTFLAGS="$(resolved_rustflags)"

	if [[ -n "$target_dir" ]]; then
		export CARGO_TARGET_DIR="$target_dir"
	fi

	cargo build --release --locked --manifest-path "$manifest_path" --target "$target"
	;;
*)
	usage >&2
	exit 1
	;;
esac
