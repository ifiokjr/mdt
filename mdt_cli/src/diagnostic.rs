//! Lean diagnostic formatter replacing `miette/fancy` (`GraphicalReportHandler`).
//!
//! Renders diagnostics and `MdtError` values in the exact 80-column wrapped
//! layout previously produced by `miette`, supporting both plain ASCII mode
//! (when colors are disabled) and ANSI-colored Unicode mode.

use std::fmt::Write as _;

use mdt_core::MdtError;
use mdt_core::doctor::diagnostic_help;
use mdt_core::project::ProjectDiagnostic;
use owo_colors::OwoColorize;

const WRAP_WIDTH: usize = 80;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Severity {
	Error,
	Warning,
	Advice,
}

/// Format a `ProjectDiagnostic` for stderr output.
pub(crate) fn format_project_diagnostic(
	diag: &ProjectDiagnostic,
	rel_path: &str,
	is_error: bool,
	use_color: bool,
) -> String {
	let location = format!("{rel_path}:{}:{}", diag.line, diag.column);
	let message = format!("[{location}] {}", diag.message());
	let severity = if is_error {
		Severity::Error
	} else {
		Severity::Warning
	};
	let help = diagnostic_help(&diag.kind);
	let help_opt = if help.is_empty() {
		None
	} else {
		Some(help.as_str())
	};

	format_report(
		Some(diag.kind.code()),
		severity,
		&message,
		help_opt,
		use_color,
	)
}

/// Format an `MdtError` using its `miette::Diagnostic` metadata (`code`,
/// `severity`, `help`).
pub(crate) fn format_mdt_error(err: &MdtError, use_color: bool) -> String {
	let code = miette::Diagnostic::code(err).map(|c| c.to_string());
	let severity = match miette::Diagnostic::severity(err) {
		Some(miette::Severity::Warning) => Severity::Warning,
		Some(miette::Severity::Advice) => Severity::Advice,
		Some(miette::Severity::Error) | None => Severity::Error,
	};
	let message = err.to_string();
	let help = miette::Diagnostic::help(err).map(|h| h.to_string());

	format_report(
		code.as_deref(),
		severity,
		&message,
		help.as_deref(),
		use_color,
	)
}

fn format_report(
	code: Option<&str>,
	severity: Severity,
	message: &str,
	help: Option<&str>,
	use_color: bool,
) -> String {
	let mut out = String::with_capacity(128);

	if let Some(code) = code {
		if use_color {
			match severity {
				Severity::Error => {
					let _ = writeln!(out, "{}", code.red());
				}
				Severity::Warning => {
					let _ = writeln!(out, "{}", code.yellow());
				}
				Severity::Advice => {
					let _ = writeln!(out, "{}", code.cyan());
				}
			}
		} else {
			let _ = writeln!(out, "{code}");
		}
		out.push('\n');
	}

	let (first_prefix, first_prefix_width) = if use_color {
		match severity {
			Severity::Error => (format!("  {} ", "×".red()), 4),
			Severity::Warning => (format!("  {} ", "⚠".yellow()), 4),
			Severity::Advice => (format!("  {} ", "☞".cyan()), 4),
		}
	} else {
		match severity {
			Severity::Error => ("  x ".to_string(), 4),
			Severity::Warning => ("  ! ".to_string(), 4),
			Severity::Advice => ("  * ".to_string(), 4),
		}
	};

	write_wrapped(
		&mut out,
		&first_prefix,
		first_prefix_width,
		"    ",
		4,
		message,
	);

	if let Some(help) = help {
		let help_prefix = if use_color {
			format!("  {} ", "help:".cyan())
		} else {
			"  help: ".to_string()
		};
		write_wrapped(&mut out, &help_prefix, 8, "        ", 8, help);
	}

	out
}

/// Word-wrap `text` to `WRAP_WIDTH` columns using `first_prefix` on the first
/// line and `cont_prefix` on continuation lines (preserving explicit `\n`).
fn write_wrapped(
	out: &mut String,
	first_prefix: &str,
	first_prefix_width: usize,
	cont_prefix: &str,
	cont_prefix_width: usize,
	text: &str,
) {
	let mut is_first_line = true;

	for paragraph in text.split('\n') {
		let mut words = paragraph.split_whitespace();
		let Some(first_word) = words.next() else {
			if is_first_line {
				out.push_str(first_prefix.trim_end());
				is_first_line = false;
			}
			out.push('\n');
			continue;
		};

		let mut col = if is_first_line {
			out.push_str(first_prefix);
			is_first_line = false;
			first_prefix_width
		} else {
			out.push_str(cont_prefix);
			cont_prefix_width
		};

		out.push_str(first_word);
		col += first_word.chars().count();

		for word in words {
			let word_len = word.chars().count();
			if col + 1 + word_len > WRAP_WIDTH {
				out.push('\n');
				out.push_str(cont_prefix);
				out.push_str(word);
				col = cont_prefix_width + word_len;
			} else {
				out.push(' ');
				out.push_str(word);
				col += 1 + word_len;
			}
		}
		out.push('\n');
	}
}
