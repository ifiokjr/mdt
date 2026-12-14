#!/usr/bin/env node

import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";

const PLATFORM_SUFFIXES: Record<string, string[]> = {
	darwin: [""],
	linux: ["-gnu", "-musl"],
	win32: ["-msvc"],
};

function isMusl(): boolean {
	try {
		// Native Node.js `process.report` exposes `reportOnFatalError`, while
		// test doubles pass a minimal `{ getReport }` stub. On native Linux,
		// reading `/proc/self/maps` (~0.2ms) avoids the ~5-6ms diagnostic report.
		const reportApi = process.report;
		if (reportApi && "reportOnFatalError" in reportApi) {
			try {
				const maps = readFileSync("/proc/self/maps", "utf8");
				if (/ld-musl-|libc\.musl-/.test(maps)) {
					return true;
				}
				if (/libc\.so\.|libc-2\./.test(maps)) {
					return false;
				}
			} catch {
				// Fall through to process.report.getReport().
			}
		}
		const report = reportApi?.getReport?.() as
			| { header?: { glibcVersionRuntime?: string } }
			| undefined;
		return !report?.header?.glibcVersionRuntime;
	} catch {
		return false;
	}
}

function getCandidatePackages(): string[] {
	const { arch, platform } = process;
	if (arch !== "arm64" && arch !== "x64") {
		return [];
	}
	const suffixes = PLATFORM_SUFFIXES[platform] ?? [];
	return suffixes.map((suffix) => `@m-d-t/cli-${platform}-${arch}${suffix}`);
}

function resolveBinary(pkgName: string): string | null {
	try {
		const packageJsonPath = require.resolve(`${pkgName}/package.json`);
		const binaryName = process.platform === "win32" ? "mdt.exe" : "mdt";
		const binaryPath = join(dirname(packageJsonPath), "bin", binaryName);

		if (existsSync(binaryPath)) {
			return binaryPath;
		}
	} catch {
		// Ignore missing optional dependencies and continue trying candidates.
	}

	return null;
}

function shouldTryNextPackage(result: ReturnType<typeof spawnSync>): boolean {
	if (result.error) {
		return true;
	}

	if (result.status !== 127) {
		return false;
	}

	const stderr = String(result.stderr ?? "");

	return /not found|no such file or directory|exec format error|error while loading shared libraries/i
		.test(stderr);
}

function exitWithResult(result: ReturnType<typeof spawnSync>): never {
	if (result.signal) {
		try {
			process.kill(process.pid, result.signal);
		} catch {
			// Fall back to POSIX signal exit code if re-signaling fails.
		}
		const { constants } = require("node:os") as typeof import("node:os");
		const signalNumber = constants.signals[result.signal];
		process.exit(signalNumber ? 128 + signalNumber : 1);
	}

	process.exit(result.status ?? 1);
}

function main(): void {
	const candidates = getCandidatePackages();

	if (candidates.length === 0) {
		console.error(
			`mdt does not currently publish npm binaries for ${process.platform}/${process.arch}. ` +
				"Install from the GitHub release page or with `cargo install mdt_cli` instead.",
		);
		process.exit(1);
	}

	const resolved: Array<[string, string]> = [];
	for (const pkgName of candidates) {
		const binaryPath = resolveBinary(pkgName);
		if (binaryPath) {
			resolved.push([pkgName, binaryPath]);
		}
	}

	// Only pay the libc detection cost when multiple Linux binaries are
	// installed on disk so the matching libc candidate is tried first.
	if (resolved.length > 1 && process.platform === "linux" && isMusl()) {
		resolved.reverse();
	}

	const args = process.argv.slice(2);
	const failures: string[] = [];

	for (let i = 0; i < resolved.length; i++) {
		const [pkgName, binaryPath] = resolved[i];

		if (i < resolved.length - 1) {
			// Probe launchability before running with inherited stdio so streaming
			// subcommands (lsp, mcp, --watch) and TTY color detection are preserved.
			const probe = spawnSync(binaryPath, ["--version"], {
				encoding: "utf8",
				stdio: ["ignore", "ignore", "pipe"],
			});

			if (shouldTryNextPackage(probe)) {
				const detail = probe.error?.message ?? probe.stderr?.trim() ??
					"failed to launch";
				failures.push(`${pkgName}: ${detail}`);
				continue;
			}
		}

		const result = spawnSync(binaryPath, args, { stdio: "inherit" });

		if (result.error) {
			failures.push(`${pkgName}: ${result.error.message}`);
			continue;
		}

		exitWithResult(result);
	}

	console.error(
		"Unable to find a compatible mdt binary in the installed npm packages.",
	);
	console.error(`Tried: ${candidates.join(", ")}`);

	if (failures.length > 0) {
		console.error(failures.join("\n"));
	}

	console.error(
		"Reinstall with `npm install -g @m-d-t/cli`, download a binary from GitHub releases, or use `cargo install mdt_cli`.",
	);
	process.exit(1);
}

main();
