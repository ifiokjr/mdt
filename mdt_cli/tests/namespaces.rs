mod common;

use std::path::Path;
use std::process::Command;

use serde_json::Value;

fn run_git(dir: &Path, args: &[&str]) {
	let out = Command::new("git")
		.args(args)
		.current_dir(dir)
		.env("GIT_AUTHOR_NAME", "Test")
		.env("GIT_AUTHOR_EMAIL", "test@example.com")
		.env("GIT_COMMITTER_NAME", "Test")
		.env("GIT_COMMITTER_EMAIL", "test@example.com")
		.output()
		.unwrap_or_else(|e| panic!("git {args:?}: {e}"));
	assert!(
		out.status.success(),
		"git {args:?} failed: {}",
		String::from_utf8_lossy(&out.stderr)
	);
}

#[test]
fn cli_list_namespace_filter_and_wildcard_update() -> std::io::Result<()> {
	let tmp = tempfile::tempdir()?;
	std::fs::create_dir_all(tmp.path().join(".templates/cli"))?;
	std::fs::create_dir_all(tmp.path().join(".templates/lsp"))?;
	std::fs::write(
		tmp.path().join("mdt.toml"),
		"[templates.namespaces]\ncli = \".templates/cli\"\nlsp = \".templates/lsp\"\n",
	)?;
	std::fs::write(
		tmp.path().join(".templates/cli/docs.t.md"),
		"<!-- {@install} -->\nCLI install\n<!-- {/install} -->\n",
	)?;
	std::fs::write(
		tmp.path().join(".templates/lsp/docs.t.md"),
		"<!-- {@install} -->\nLSP install\n<!-- {/install} -->\n",
	)?;
	std::fs::write(
		tmp.path().join("README.md"),
		"<!-- {=cli.install} -->\nold cli\n<!-- {/cli.install} -->\n<!-- {=lsp.install} -->\nold \
		 lsp\n<!-- {/lsp.install} -->\n",
	)?;

	// `mdt list --namespace cli --format json` filters to `cli` only and includes additive `namespace`.
	let out = common::mdt_cmd_for_path(tmp.path())
		.args(["list", "--namespace", "cli", "--format", "json"])
		.output()?;
	assert!(
		out.status.success(),
		"stderr: {}",
		String::from_utf8_lossy(&out.stderr)
	);
	let report: Value =
		serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("invalid JSON: {e}"));
	let providers = report["providers"]
		.as_array()
		.unwrap_or_else(|| panic!("providers array"));
	assert_eq!(providers.len(), 1);
	assert_eq!(providers[0]["name"], "cli.install");
	assert_eq!(providers[0]["namespace"], "cli");
	let consumers = report["consumers"]
		.as_array()
		.unwrap_or_else(|| panic!("consumers array"));
	assert_eq!(consumers.len(), 1);
	assert_eq!(consumers[0]["name"], "cli.install");

	// `mdt update --block "cli.*"` updates only cli consumers.
	let upd = common::mdt_cmd_for_path(tmp.path())
		.args(["update", "--block", "cli.*"])
		.output()?;
	assert!(
		upd.status.success(),
		"stderr: {}",
		String::from_utf8_lossy(&upd.stderr)
	);
	let readme = std::fs::read_to_string(tmp.path().join("README.md"))?;
	assert!(readme.contains("CLI install"));
	assert!(readme.contains("old lsp"));

	// `mdt info` shows configured template namespaces.
	let info = common::mdt_cmd_for_path(tmp.path())
		.args(["info"])
		.output()?;
	assert!(info.status.success());
	let info_stdout = String::from_utf8_lossy(&info.stdout);
	assert!(info_stdout.contains("cli [local]"), "stdout: {info_stdout}");
	assert!(info_stdout.contains("lsp [local]"), "stdout: {info_stdout}");

	Ok(())
}

#[test]
fn cli_fetch_frozen_offline_and_refresh_with_git_remote() -> std::io::Result<()> {
	let workspace = tempfile::tempdir()?;
	let upstream = workspace.path().join("upstream");
	let project = workspace.path().join("project");
	std::fs::create_dir_all(upstream.join("templates"))?;
	std::fs::create_dir_all(&project)?;

	run_git(&upstream, &["init", "-b", "main"]);
	std::fs::write(
		upstream.join("templates/org.t.md"),
		"<!-- {@footer} -->\nFooter v1 for {{ product }}\n<!-- {/footer} -->\n",
	)?;
	run_git(&upstream, &["add", "."]);
	run_git(&upstream, &["commit", "-m", "v1"]);

	let upstream_norm = upstream.to_string_lossy().replace('\\', "/");
	let upstream_url = if upstream_norm.starts_with('/') {
		format!("file://{upstream_norm}")
	} else {
		format!("file:///{upstream_norm}")
	};
	std::fs::write(
		project.join("mdt.toml"),
		format!(
			"[templates.namespaces]\norg = {{ git = \"{upstream_url}\", branch = \"main\", path = \
			 \"templates\", vars = {{ product = \"mdt\" }} }}\n"
		),
	)?;
	std::fs::write(
		project.join("README.md"),
		"<!-- {=org.footer} -->\nold\n<!-- {/org.footer} -->\n",
	)?;

	// `mdt fetch --format json` fetches and writes `mdt.lock`.
	let fetch = common::mdt_cmd_for_path(&project)
		.args(["fetch", "--format", "json"])
		.output()?;
	assert!(
		fetch.status.success(),
		"fetch failed: {}",
		String::from_utf8_lossy(&fetch.stderr)
	);
	let fetch_json: Value =
		serde_json::from_slice(&fetch.stdout).unwrap_or_else(|e| panic!("fetch JSON: {e}"));
	assert_eq!(fetch_json["lockfile_updated"], true);
	assert_eq!(fetch_json["namespaces"][0]["namespace"], "org");
	assert!(project.join("mdt.lock").exists());

	// `mdt fetch --frozen` succeeds against matching lockfile.
	let frozen = common::mdt_cmd_for_path(&project)
		.args(["fetch", "--frozen"])
		.output()?;
	assert!(
		frozen.status.success(),
		"fetch --frozen failed: {}",
		String::from_utf8_lossy(&frozen.stderr)
	);

	// `mdt --offline update` & `mdt --offline check` work from cache!
	let upd = common::mdt_cmd_for_path(&project)
		.args(["--offline", "update"])
		.output()?;
	assert!(
		upd.status.success(),
		"stderr: {}",
		String::from_utf8_lossy(&upd.stderr)
	);
	assert!(std::fs::read_to_string(project.join("README.md"))?.contains("Footer v1 for mdt"));

	let chk = common::mdt_cmd_for_path(&project)
		.args(["--offline", "check"])
		.output()?;
	assert!(
		chk.status.success(),
		"stderr: {}",
		String::from_utf8_lossy(&chk.stderr)
	);

	// `mdt --offline doctor --format json` includes passing `remote_templates` check.
	let doc = common::mdt_cmd_for_path(&project)
		.args(["--offline", "doctor", "--format", "json"])
		.output()?;
	assert!(
		doc.status.success(),
		"stderr: {}",
		String::from_utf8_lossy(&doc.stderr)
	);
	let doc_json: Value =
		serde_json::from_slice(&doc.stdout).unwrap_or_else(|e| panic!("doctor JSON: {e}"));
	assert!(
		doc_json["checks"]
			.as_array()
			.unwrap_or_else(|| panic!("checks"))
			.iter()
			.any(|c| c["id"] == "remote_templates" && c["status"] == "pass"),
		"doctor json: {doc_json}"
	);

	// Push v2 upstream and run `mdt update --refresh`
	std::fs::write(
		upstream.join("templates/org.t.md"),
		"<!-- {@footer} -->\nFooter v2 for {{ product }}\n<!-- {/footer} -->\n",
	)?;
	run_git(&upstream, &["add", "."]);
	run_git(&upstream, &["commit", "-m", "v2"]);

	let refresh = common::mdt_cmd_for_path(&project)
		.args(["update", "--refresh"])
		.output()?;
	assert!(
		refresh.status.success(),
		"update --refresh failed: {}",
		String::from_utf8_lossy(&refresh.stderr)
	);
	assert!(std::fs::read_to_string(project.join("README.md"))?.contains("Footer v2 for mdt"));

	Ok(())
}
