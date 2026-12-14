import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";

const launcherPath = join(process.cwd(), "packages/m-d-t__cli/bin/mdt.js");

const platformPackages = {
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

function makeTempDir(name) {
	return join(tmpdir(), `mdt-npm-test-${name}-${process.pid}-${Date.now()}`);
}

function setupNodePath(name) {
	const root = makeTempDir(name);
	const nodeModulesDir = join(root, "node_modules");
	const testLauncherPath = join(root, "mdt.js");
	mkdirSync(nodeModulesDir, { recursive: true });
	copyFileSync(launcherPath, testLauncherPath);

	return { root, nodeModulesDir, testLauncherPath };
}

function createPackage(nodeModulesDir, pkgName, binaryContent) {
	const packageDir = join(nodeModulesDir, ...pkgName.split("/"));
	const binDir = join(packageDir, "bin");
	mkdirSync(binDir, { recursive: true });
	writeFileSync(
		join(packageDir, "package.json"),
		JSON.stringify({ name: pkgName, version: "0.0.0" }, null, 2),
	);

	if (process.platform === "win32") {
		writeFileSync(join(binDir, "mdt.exe"), binaryContent);
	} else {
		writeFileSync(join(binDir, "mdt"), binaryContent, { mode: 0o755 });
	}
}

function runLauncher(testLauncherPath, nodeModulesDir, args) {
	return spawnSync("node", [testLauncherPath, ...args], {
		cwd: process.cwd(),
		encoding: "utf8",
		env: {
			...process.env,
			NODE_PATH: nodeModulesDir,
		},
	});
}

function currentCandidates() {
	return platformPackages[process.platform]?.[process.arch] ?? [];
}

void test("launcher executes the installed platform binary", () => {
	const { root, nodeModulesDir, testLauncherPath } = setupNodePath("run");
	try {
		const [pkgName] = currentCandidates();
		assert.ok(pkgName, "expected a package mapping for the current platform");
		const binary = process.platform === "win32"
			? "@echo off\r\necho launcher-ok %*\r\n"
			: '#!/bin/sh\necho launcher-ok "$@"\n';
		createPackage(nodeModulesDir, pkgName, binary);

		const result = runLauncher(testLauncherPath, nodeModulesDir, [
			"check",
			"--verbose",
		]);
		assert.equal(result.status, 0, String(result.stderr || ""));
		assert.match(String(result.stdout || ""), /launcher-ok/);
		assert.match(String(result.stdout || ""), /check/);
		assert.match(String(result.stdout || ""), /verbose/);
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
});

void test("launcher shows a helpful error when no platform package is installed", () => {
	const { root, nodeModulesDir, testLauncherPath } = setupNodePath("missing");
	try {
		const result = runLauncher(testLauncherPath, nodeModulesDir, ["--help"]);
		assert.notEqual(result.status, 0);
		assert.match(
			String(result.stderr || ""),
			/Unable to find a compatible mdt binary/,
		);
		assert.match(
			String(result.stderr || ""),
			/Reinstall with `npm install -g @m-d-t\/cli`/,
		);
	} finally {
		rmSync(root, { recursive: true, force: true });
	}
});

void test(
	"launcher reports unsupported platforms before attempting resolution",
	{
		skip: currentCandidates().length === 0,
	},
	() => {
		const { root, nodeModulesDir, testLauncherPath } = setupNodePath(
			"unsupported",
		);
		try {
			const result = spawnSync(
				"node",
				[
					"-e",
					`Object.defineProperty(process, "platform", { value: "sunos" }); Object.defineProperty(process, "arch", { value: "x64" }); require(${
						JSON.stringify(testLauncherPath)
					});`,
				],
				{
					cwd: process.cwd(),
					encoding: "utf8",
					env: {
						...process.env,
						NODE_PATH: nodeModulesDir,
					},
				},
			);
			assert.notEqual(result.status, 0);
			assert.match(
				String(result.stderr || ""),
				/does not currently publish npm binaries/,
			);
			assert.match(String(result.stderr || ""), /sunos\/x64/);
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	},
);

void test(
	"launcher falls back to the secondary linux package when the first one fails to launch",
	{
		skip: process.platform !== "linux" || currentCandidates().length < 2,
	},
	() => {
		const { root, nodeModulesDir, testLauncherPath } = setupNodePath(
			"fallback",
		);
		try {
			const [firstPackage, secondPackage] = currentCandidates();
			createPackage(nodeModulesDir, firstPackage, "#!/missing/interpreter\n");
			createPackage(
				nodeModulesDir,
				secondPackage,
				'#!/bin/sh\necho fallback-ok "$@"\n',
			);

			const result = runLauncher(testLauncherPath, nodeModulesDir, ["doctor"]);
			assert.equal(result.status, 0, String(result.stderr || ""));
			assert.match(String(result.stdout || ""), /fallback-ok/);
			assert.match(String(result.stdout || ""), /doctor/);
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	},
);

void test(
	"launcher streams bidirectional stdio directly without buffering",
	{
		skip: process.platform === "win32",
	},
	async () => {
		const { root, nodeModulesDir, testLauncherPath } = setupNodePath("stream");
		try {
			const [pkgName] = currentCandidates();
			assert.ok(pkgName, "expected a package mapping for the current platform");
			createPackage(
				nodeModulesDir,
				pkgName,
				'#!/bin/sh\necho ready\nIFS= read -r line\necho "echo:$line"\n',
			);

			await new Promise<void>((resolve, reject) => {
				const child = spawn("node", [testLauncherPath, "mcp"], {
					cwd: process.cwd(),
					env: {
						...process.env,
						NODE_PATH: nodeModulesDir,
					},
					stdio: ["pipe", "pipe", "pipe"],
				});

				let stdout = "";
				let stderr = "";
				let sent = false;
				const timeout = setTimeout(() => {
					child.kill("SIGKILL");
					reject(
						new Error(
							`launcher deadlocked instead of streaming stdio (stdout=${
								JSON.stringify(stdout)
							}, stderr=${JSON.stringify(stderr)})`,
						),
					);
				}, 5000);

				child.stdout.setEncoding("utf8");
				child.stderr.setEncoding("utf8");
				child.stderr.on("data", (chunk: string) => {
					stderr += chunk;
				});
				child.stdout.on("data", (chunk: string) => {
					stdout += chunk;
					if (!sent && stdout.includes("ready\n")) {
						sent = true;
						child.stdin.write("ping\n");
						child.stdin.end();
					}
				});
				child.on("error", (err) => {
					clearTimeout(timeout);
					reject(err);
				});
				child.on("close", (code, signal) => {
					clearTimeout(timeout);
					try {
						assert.equal(code, 0, stderr);
						assert.equal(signal, null);
						assert.equal(stdout, "ready\necho:ping\n");
						resolve();
					} catch (err) {
						reject(err);
					}
				});
			});
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	},
);

void test(
	"launcher propagates terminating signal instead of exiting with code 0",
	{
		skip: process.platform === "win32",
	},
	() => {
		const { root, nodeModulesDir, testLauncherPath } = setupNodePath("signal");
		try {
			const [pkgName] = currentCandidates();
			assert.ok(pkgName, "expected a package mapping for the current platform");
			createPackage(nodeModulesDir, pkgName, "#!/bin/sh\nkill -TERM $$\n");

			const result = runLauncher(testLauncherPath, nodeModulesDir, ["watch"]);
			assert.equal(result.status, null);
			assert.equal(result.signal, "SIGTERM");
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	},
);

void test(
	"launcher preserves non-zero exit codes",
	{
		skip: process.platform === "win32",
	},
	() => {
		const { root, nodeModulesDir, testLauncherPath } = setupNodePath("exit");
		try {
			const [pkgName] = currentCandidates();
			assert.ok(pkgName, "expected a package mapping for the current platform");
			createPackage(nodeModulesDir, pkgName, "#!/bin/sh\nexit 42\n");

			const result = runLauncher(testLauncherPath, nodeModulesDir, ["check"]);
			assert.equal(result.status, 42);
			assert.equal(result.signal, null);
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	},
);

void test(
	"launcher falls back cleanly on linux exit 127 linker error without leaking stderr",
	{
		skip: process.platform !== "linux" || currentCandidates().length < 2,
	},
	() => {
		const { root, nodeModulesDir, testLauncherPath } = setupNodePath("linker");
		try {
			const [firstPackage, secondPackage] = currentCandidates();
			createPackage(
				nodeModulesDir,
				firstPackage,
				'#!/bin/sh\necho "mdt: error while loading shared libraries: libfoo.so: cannot open shared object file: No such file or directory" >&2\nexit 127\n',
			);
			createPackage(
				nodeModulesDir,
				secondPackage,
				'#!/bin/sh\necho musl-fallback-ok "$@"\n',
			);

			const result = runLauncher(testLauncherPath, nodeModulesDir, ["check"]);
			assert.equal(result.status, 0, String(result.stderr || ""));
			assert.equal(String(result.stderr || ""), "");
			assert.match(String(result.stdout || ""), /musl-fallback-ok check/);
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	},
);

void test(
	"launcher prefers musl candidate on linux when glibcVersionRuntime is absent",
	{
		skip: process.platform !== "linux" || currentCandidates().length < 2,
	},
	() => {
		const { root, nodeModulesDir, testLauncherPath } = setupNodePath(
			"musl-order",
		);
		try {
			const [gnuPackage, muslPackage] = currentCandidates();
			createPackage(
				nodeModulesDir,
				gnuPackage,
				'#!/bin/sh\necho gnu-selected "$@"\n',
			);
			createPackage(
				nodeModulesDir,
				muslPackage,
				'#!/bin/sh\necho musl-selected "$@"\n',
			);

			const result = spawnSync(
				"node",
				[
					"-e",
					`Object.defineProperty(process, "report", { value: { getReport: () => ({ header: {} }) }, configurable: true }); process.argv = ["node", ${
						JSON.stringify(testLauncherPath)
					}, "check"]; require(${JSON.stringify(testLauncherPath)});`,
				],
				{
					cwd: process.cwd(),
					encoding: "utf8",
					env: {
						...process.env,
						NODE_PATH: nodeModulesDir,
					},
				},
			);
			assert.equal(result.status, 0, String(result.stderr || ""));
			assert.match(String(result.stdout || ""), /musl-selected check/);
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	},
);

void test(
	"launcher detects libc via /proc/self/maps on native linux without calling process.report.getReport",
	{
		skip: process.platform !== "linux" || currentCandidates().length < 2,
	},
	() => {
		const { root, nodeModulesDir, testLauncherPath } = setupNodePath(
			"fast-libc",
		);
		try {
			const [gnuPackage, muslPackage] = currentCandidates();
			createPackage(
				nodeModulesDir,
				gnuPackage,
				'#!/bin/sh\necho gnu-fast "$@"\n',
			);
			createPackage(
				nodeModulesDir,
				muslPackage,
				'#!/bin/sh\necho musl-fast "$@"\n',
			);

			const result = spawnSync(
				"node",
				[
					"-e",
					`process.report.getReport = () => { throw new Error("unexpected getReport call"); }; process.argv = ["node", ${
						JSON.stringify(testLauncherPath)
					}, "check"]; require(${JSON.stringify(testLauncherPath)});`,
				],
				{
					cwd: process.cwd(),
					encoding: "utf8",
					env: {
						...process.env,
						NODE_PATH: nodeModulesDir,
					},
				},
			);
			assert.equal(result.status, 0, String(result.stderr || ""));
			assert.match(String(result.stdout || ""), /(gnu|musl)-fast check/);
		} finally {
			rmSync(root, { recursive: true, force: true });
		}
	},
);
