//! Lightweight `MDT_LOG` tracing subscriber replacing `tracing-subscriber`.
//!
//! Avoids pulling `regex-automata`, `matchers`, `sharded-slab`, and
//! `thread_local` into the release binary while preserving full `MDT_LOG`
//! filtering (`trace`, `debug`, `info`, `warn`, `error`, `off`, and
//! comma-separated `target=level` directives) written atomically to stderr.

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use tracing::Event;
use tracing::Level;
use tracing::Metadata;
use tracing::Subscriber;
use tracing::field::Field;
use tracing::field::Visit;
use tracing::metadata::LevelFilter;
use tracing::span::Attributes;
use tracing::span::Id;
use tracing::span::Record;

/// Initialize global tracing to stderr from environment variable `env_var`
/// (e.g. `"MDT_LOG"`).
///
/// - If `env_var` is set and valid, uses its directives.
/// - Otherwise, if `default_filter` is `Some`, uses that directive string.
/// - Otherwise, does not install a subscriber.
///
/// Silently keeps any already-installed global subscriber (e.g. when the CLI
/// initializes logging before launching `mdt lsp` or `mdt mcp`).
pub fn init_env_logging(env_var: &str, default_filter: Option<&str>) -> bool {
	let parsed = std::env::var(env_var)
		.ok()
		.filter(|val| !val.trim().is_empty())
		.and_then(|val| Filter::parse(&val).ok())
		.or_else(|| default_filter.and_then(|d| Filter::parse(d).ok()));

	let Some(filter) = parsed else {
		return false;
	};

	let subscriber = EnvStderrSubscriber {
		filter,
		next_span_id: AtomicU64::new(1),
	};
	tracing::subscriber::set_global_default(subscriber).is_ok()
}

#[derive(Debug, Clone)]
struct TargetDirective {
	target: String,
	level: LevelFilter,
}

#[derive(Debug, Clone)]
struct Filter {
	default_level: LevelFilter,
	targets: Vec<TargetDirective>,
	max_level: LevelFilter,
}

impl Filter {
	fn parse(spec: &str) -> Result<Self, ()> {
		let mut default_level = LevelFilter::OFF;
		let mut saw_default = false;
		let mut targets = Vec::new();
		let mut max_level = LevelFilter::OFF;

		for raw in spec.split(',') {
			let part = raw.trim();
			if part.is_empty() {
				continue;
			}
			if let Some((target, level_str)) = part.split_once('=') {
				let target = target.trim();
				let level = parse_level_filter(level_str.trim())?;
				if target.is_empty() {
					return Err(());
				}
				if level > max_level {
					max_level = level;
				}
				targets.push(TargetDirective {
					target: target.to_string(),
					level,
				});
			} else if let Ok(level) = parse_level_filter(part) {
				default_level = level;
				saw_default = true;
				if level > max_level {
					max_level = level;
				}
			} else {
				// Target-only directive (e.g. `mdt_core`) enables up to TRACE for that target.
				let level = LevelFilter::TRACE;
				max_level = LevelFilter::TRACE;
				targets.push(TargetDirective {
					target: part.to_string(),
					level,
				});
			}
		}

		if !saw_default && targets.is_empty() {
			return Err(());
		}

		// Sort longest prefix first so the most specific target directive wins.
		targets.sort_by_key(|b| std::cmp::Reverse(b.target.len()));

		Ok(Self {
			default_level,
			targets,
			max_level,
		})
	}

	fn enabled(&self, target: &str, level: Level) -> bool {
		for dir in &self.targets {
			if target == dir.target
				|| (target.starts_with(&dir.target)
					&& target.as_bytes().get(dir.target.len()) == Some(&b':'))
			{
				return level <= dir.level;
			}
		}
		level <= self.default_level
	}
}

fn parse_level_filter(s: &str) -> Result<LevelFilter, ()> {
	if s.eq_ignore_ascii_case("off") {
		Ok(LevelFilter::OFF)
	} else if s.eq_ignore_ascii_case("error") {
		Ok(LevelFilter::ERROR)
	} else if s.eq_ignore_ascii_case("warn") {
		Ok(LevelFilter::WARN)
	} else if s.eq_ignore_ascii_case("info") {
		Ok(LevelFilter::INFO)
	} else if s.eq_ignore_ascii_case("debug") {
		Ok(LevelFilter::DEBUG)
	} else if s.eq_ignore_ascii_case("trace") {
		Ok(LevelFilter::TRACE)
	} else {
		Err(())
	}
}

struct EnvStderrSubscriber {
	filter: Filter,
	next_span_id: AtomicU64,
}

impl Subscriber for EnvStderrSubscriber {
	fn enabled(&self, metadata: &Metadata<'_>) -> bool {
		self.filter.enabled(metadata.target(), *metadata.level())
	}

	fn max_level_hint(&self) -> Option<LevelFilter> {
		Some(self.filter.max_level)
	}

	fn new_span(&self, _span: &Attributes<'_>) -> Id {
		let id = self.next_span_id.fetch_add(1, Ordering::Relaxed);
		Id::from_u64(id.max(1))
	}

	fn record(&self, _span: &Id, _values: &Record<'_>) {}

	fn record_follows_from(&self, _span: &Id, _follows: &Id) {}

	fn event(&self, event: &Event<'_>) {
		let meta = event.metadata();
		if !self.filter.enabled(meta.target(), *meta.level()) {
			return;
		}

		let mut visitor = FieldFormatter {
			message: String::new(),
			fields: String::new(),
		};
		event.record(&mut visitor);

		let mut line = String::with_capacity(96);
		let level_str = match *meta.level() {
			Level::ERROR => "ERROR",
			Level::WARN => " WARN",
			Level::INFO => " INFO",
			Level::DEBUG => "DEBUG",
			Level::TRACE => "TRACE",
		};
		let _ = write!(line, "{level_str} {}: ", meta.target());
		if !visitor.message.is_empty() {
			line.push_str(&visitor.message);
			if !visitor.fields.is_empty() {
				line.push(' ');
			}
		}
		line.push_str(&visitor.fields);
		line.push('\n');

		let mut stderr = std::io::stderr().lock();
		let _ = stderr.write_all(line.as_bytes());
	}

	fn enter(&self, _span: &Id) {}

	fn exit(&self, _span: &Id) {}
}

struct FieldFormatter {
	message: String,
	fields: String,
}

impl FieldFormatter {
	fn push_sep(&mut self) {
		if !self.fields.is_empty() {
			self.fields.push(' ');
		}
	}
}

impl Visit for FieldFormatter {
	fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
		if field.name() == "message" {
			let _ = write!(self.message, "{value:?}");
		} else {
			self.push_sep();
			let _ = write!(self.fields, "{}={value:?}", field.name());
		}
	}

	fn record_str(&mut self, field: &Field, value: &str) {
		if field.name() == "message" {
			self.message.push_str(value);
		} else {
			self.push_sep();
			let _ = write!(self.fields, "{}={value}", field.name());
		}
	}

	fn record_i64(&mut self, field: &Field, value: i64) {
		self.push_sep();
		let _ = write!(self.fields, "{}={value}", field.name());
	}

	fn record_u64(&mut self, field: &Field, value: u64) {
		self.push_sep();
		let _ = write!(self.fields, "{}={value}", field.name());
	}

	fn record_bool(&mut self, field: &Field, value: bool) {
		self.push_sep();
		let _ = write!(self.fields, "{}={value}", field.name());
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn filter_parses_global_and_target_directives() {
		let f = Filter::parse("warn,mdt_core=debug,mdt_core::project=trace")
			.unwrap_or_else(|()| panic!("parse filter"));
		assert!(f.enabled("other", Level::WARN));
		assert!(!f.enabled("other", Level::INFO));
		assert!(f.enabled("mdt_core::engine", Level::DEBUG));
		assert!(!f.enabled("mdt_core::engine", Level::TRACE));
		assert!(f.enabled("mdt_core::project", Level::TRACE));
		assert!(f.enabled("mdt_core::project::walk", Level::TRACE));
	}
}
