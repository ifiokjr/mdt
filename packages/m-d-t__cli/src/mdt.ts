#!/usr/bin/env node

import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { constants as osConstants } from "node:os";
import { dirname, join } from "node:path";

const require = createRequire(import.meta.url);

const PLATFORM_PACKAGES: Record<string, Record<string, string[]>> = {
	darwin: {
		arm64: ["@m-d-t/cli-darwin-arm64"],
		x64: ["@m-d-t/cli-darwin-x64"],
	},
	linux: {
		arm64: ["@m-d-t/cli-linux-arm64-gnu", "@m-d-t/cli-linux-arm64-musl"],
		x64: ["@m-d-t/cli-linux-x64-gnu", "@m-d-t/cli-linux-x64-musl"],
	},
	win32: {
		arm64: ["@m-d-t/cli-win32-arm64-msvc"],
		x64: ["@m-d-t/cli-win32-x64-msvc"],
	},
};

interface ResolvedCandidate {
	pkgName: string;
	binaryPath: string;
}

function isMusl(): boolean {
	try {
		const report = process.report?.getReport?.() as
			| { header?: { glibcVersionRuntime?: string } }
			| undefined;
		return !report?.header?.glibcVersionRuntime;
	} catch {
		return false;
	}
}

function getCandidatePackages(): string[] {
	return PLATFORM_PACKAGES[process.platform]?.[process.arch] ?? [];
}

function resolveBinary(pkgName: string): string | null {
	try {
		const packageJsonPath = require.resolve(`${pkgName}/package.json`);
		const packageDir = dirname(packageJsonPath);
		const binaryName = process.platform === "win32" ? "mdt.exe" : "mdt";
		const binaryPath = join(packageDir, "bin", binaryName);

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
		const signalNumber = osConstants.signals[result.signal];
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

	const resolved: ResolvedCandidate[] = [];
	for (const pkgName of candidates) {
		const binaryPath = resolveBinary(pkgName);
		if (binaryPath) {
			resolved.push({ pkgName, binaryPath });
		}
	}

	// Only pay the process.report.getReport() cost when multiple Linux binaries
	// are installed on disk so the matching libc candidate is tried first.
	if (resolved.length > 1 && process.platform === "linux" && isMusl()) {
		resolved.reverse();
	}

	const args = process.argv.slice(2);
	const failures: string[] = [];

	for (let i = 0; i < resolved.length; i++) {
		const { pkgName, binaryPath } = resolved[i];
		const hasFallback = i < resolved.length - 1;

		if (hasFallback) {
			// Probe launchability before running with inherited stdio so streaming
			// subcommands (lsp, mcp, --watch) and TTY color detection are preserved.
			const probe = spawnSync(binaryPath, ["--version"], {
				encoding: "utf8",
				stdio: ["ignore", "ignore", "pipe"],
				windowsHide: false,
			});

			if (shouldTryNextPackage(probe)) {
				const detail = probe.error?.message ?? probe.stderr?.trim() ??
					"failed to launch";
				failures.push(`${pkgName}: ${detail}`);
				continue;
			}
		}

		const result = spawnSync(binaryPath, args, {
			stdio: "inherit",
			windowsHide: false,
		});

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
