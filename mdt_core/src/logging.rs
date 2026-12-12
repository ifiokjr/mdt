//! Zero-dependency `MDT_LOG` stderr logger replacing `tracing` and
//! `tracing-subscriber`.
//!
//! Preserves full `MDT_LOG` filtering (`trace`, `debug`, `info`, `warn`,
//! `error`, `off`, bare `target`, and comma-separated `target=level`
//! directives) written atomically to stderr as `{LEVEL} {target}: {message}\n`.
//!
//! When `MDT_LOG` is unset and no test capture is active, every log call
//! compiles to a single relaxed atomic byte load and a predicted-not-taken
//! branch, with zero formatting or heap allocation.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::fmt;
use std::fmt::Write as _;
use std::io;
use std::io::Write as _;
use std::mem;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::sync::atomic::AtomicU8;
use std::sync::atomic::Ordering;

const LEVEL_OFF: u8 = 0;

/// Log severity level ordered from least verbose (`Error`) to most verbose
/// (`Trace`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum LogLevel {
	Error = 1,
	Warn = 2,
	Info = 3,
	Debug = 4,
	Trace = 5,
}

impl LogLevel {
	const fn as_str(self) -> &'static str {
		match self {
			Self::Error => "ERROR",
			Self::Warn => " WARN",
			Self::Info => " INFO",
			Self::Debug => "DEBUG",
			Self::Trace => "TRACE",
		}
	}
}

/// Single hot-path gate storing `max(env_max_level, active_capture_max_level)`.
static LOG_GATE: AtomicU8 = AtomicU8::new(LEVEL_OFF);
static FILTER: OnceLock<Filter> = OnceLock::new();
static GATE_STATE: Mutex<GateState> = Mutex::new(GateState {
	env_max: LEVEL_OFF,
	capture_counts: [0; 6],
});

thread_local! {
	static CAPTURE_SINK: RefCell<Option<(LogLevel, String)>> = const { RefCell::new(None) };
}

struct GateState {
	env_max: u8,
	capture_counts: [usize; 6],
}

impl GateState {
	fn sync_gate(&self) {
		let mut gate = self.env_max;
		for level in (1u8..=5).rev() {
			if self.capture_counts[usize::from(level)] > 0 {
				gate = gate.max(level);
				break;
			}
		}
		LOG_GATE.store(gate, Ordering::Release);
	}
}

/// Fast-path gate check: returns `true` only if `level` might be observed by
/// the installed `MDT_LOG` filter or an active [`capture_logs`] scope.
#[inline]
pub fn is_enabled(level: LogLevel) -> bool {
	LOG_GATE.load(Ordering::Relaxed) >= level as u8
}

/// Alias for [`is_enabled`], checking whether the global log gate permits
/// events at `level`.
#[inline]
pub fn max_level_enabled(level: LogLevel) -> bool {
	is_enabled(level)
}

/// Initialize global stderr logging from environment variable `env_var`
/// (e.g. `"MDT_LOG"`).
///
/// - If `env_var` is set and valid, uses its directives.
/// - Otherwise, if `default_filter` is `Some`, uses that directive string.
/// - Otherwise, leaves logging disabled and returns `false`.
///
/// Silently keeps any already-installed global filter (e.g. when the CLI
/// initializes logging before launching `mdt lsp` or `mdt mcp`), returning
/// `false` in that case.
pub fn init_env_logging(env_var: &str, default_filter: Option<&str>) -> bool {
	if FILTER.get().is_some() {
		return false;
	}

	let parsed = std::env::var(env_var)
		.ok()
		.filter(|val| !val.trim().is_empty())
		.and_then(|val| Filter::parse(&val))
		.or_else(|| default_filter.and_then(Filter::parse));

	let Some(filter) = parsed else {
		return false;
	};

	let max_level = filter.max_level;
	if FILTER.set(filter).is_err() {
		return false;
	}

	let mut state = GATE_STATE
		.lock()
		.unwrap_or_else(PoisonError::into_inner);
	state.env_max = max_level;
	state.sync_gate();
	true
}

/// Format and emit a single log line to stderr (when matched by the global
/// `MDT_LOG` filter) and/or the current thread's [`capture_logs`] buffer.
#[cold]
#[inline(never)]
pub fn emit(level: LogLevel, target: &str, args: fmt::Arguments<'_>) {
	let write_stderr = FILTER
		.get()
		.is_some_and(|filter| filter.enabled(target, level));
	let write_capture = CAPTURE_SINK.with(|cell| {
		cell.borrow()
			.as_ref()
			.is_some_and(|(cap_level, _)| level <= *cap_level)
	});

	if !write_stderr && !write_capture {
		return;
	}

	let mut line = String::with_capacity(96);
	let _ = writeln!(line, "{} {target}: {args}", level.as_str());

	if write_capture {
		CAPTURE_SINK.with(|cell| {
			if let Some((_, buf)) = cell.borrow_mut().as_mut() {
				buf.push_str(&line);
			}
		});
	}

	if write_stderr {
		let mut stderr = io::stderr().lock();
		let _ = stderr.write_all(line.as_bytes());
	}
}

struct CaptureGuard {
	level: LogLevel,
	previous: Option<(LogLevel, String)>,
	finished: bool,
}

impl CaptureGuard {
	fn decrement_gate(&self) {
		let mut state = GATE_STATE
			.lock()
			.unwrap_or_else(PoisonError::into_inner);
		state.capture_counts[usize::from(self.level as u8)] -= 1;
		state.sync_gate();
	}

	fn enter(level: LogLevel) -> Self {
		{
			let mut state = GATE_STATE
				.lock()
				.unwrap_or_else(PoisonError::into_inner);
			state.capture_counts[usize::from(level as u8)] += 1;
			state.sync_gate();
		}
		let previous = CAPTURE_SINK.with(|cell| cell.borrow_mut().replace((level, String::new())));
		Self {
			level,
			previous,
			finished: false,
		}
	}

	fn finish(mut self) -> String {
		self.finished = true;
		let captured = CAPTURE_SINK
			.with(|cell| {
				let prev = self.previous.take();
				mem::replace(&mut *cell.borrow_mut(), prev)
			})
			.map_or_else(String::new, |(_, buf)| buf);
		self.decrement_gate();
		captured
	}
}

impl Drop for CaptureGuard {
	fn drop(&mut self) {
		if !self.finished {
			let prev = self.previous.take();
			CAPTURE_SINK.with(|cell| {
				*cell.borrow_mut() = prev;
			});
			self.decrement_gate();
		}
	}
}

/// Capture all log lines emitted on the current thread up to `level` while
/// running `f`, returning `(output, captured_logs)`.
///
/// Thread-isolated, panic-safe, nestable, and safe to call concurrently across
/// parallel tests.
pub fn capture_logs<T>(level: LogLevel, f: impl FnOnce() -> T) -> (T, String) {
	let guard = CaptureGuard::enter(level);
	let output = f();
	let logs = guard.finish();
	(output, logs)
}

#[derive(Debug, Clone)]
struct TargetDirective {
	target: String,
	level: u8,
}

#[derive(Debug, Clone)]
struct Filter {
	default_level: u8,
	targets: Vec<TargetDirective>,
	max_level: u8,
}

impl Filter {
	fn enabled(&self, target: &str, level: LogLevel) -> bool {
		let level_u8 = level as u8;
		for dir in &self.targets {
			if target == dir.target
				|| (target.starts_with(&dir.target)
					&& target.as_bytes().get(dir.target.len()) == Some(&b':'))
			{
				return level_u8 <= dir.level;
			}
		}
		level_u8 <= self.default_level
	}

	fn parse(spec: &str) -> Option<Self> {
		let mut default_level = LEVEL_OFF;
		let mut saw_default = false;
		let mut targets = Vec::new();

		for raw in spec.split(',') {
			let part = raw.trim();
			if part.is_empty() {
				continue;
			}
			if let Some((target, level_str)) = part.split_once('=') {
				let target = target.trim();
				let level = parse_level_filter(level_str.trim())?;
				if target.is_empty() {
					return None;
				}
				targets.push(TargetDirective {
					target: target.to_string(),
					level,
				});
			} else if let Some(level) = parse_level_filter(part) {
				default_level = level;
				saw_default = true;
			} else {
				// Target-only directive (e.g. `mdt_core`) enables up to TRACE for that target.
				targets.push(TargetDirective {
					target: part.to_string(),
					level: LogLevel::Trace as u8,
				});
			}
		}

		if !saw_default && targets.is_empty() {
			return None;
		}

		// Sort longest prefix first so the most specific target directive wins.
		targets.sort_by_key(|dir| Reverse(dir.target.len()));

		let max_level = targets
			.iter()
			.map(|dir| dir.level)
			.fold(default_level, u8::max);

		Some(Self {
			default_level,
			targets,
			max_level,
		})
	}
}

fn parse_level_filter(s: &str) -> Option<u8> {
	if s.eq_ignore_ascii_case("off") {
		Some(LEVEL_OFF)
	} else if s.eq_ignore_ascii_case("error") {
		Some(LogLevel::Error as u8)
	} else if s.eq_ignore_ascii_case("warn") {
		Some(LogLevel::Warn as u8)
	} else if s.eq_ignore_ascii_case("info") {
		Some(LogLevel::Info as u8)
	} else if s.eq_ignore_ascii_case("debug") {
		Some(LogLevel::Debug as u8)
	} else if s.eq_ignore_ascii_case("trace") {
		Some(LogLevel::Trace as u8)
	} else {
		None
	}
}

/// Emit an `ERROR` log event when enabled by `MDT_LOG` or
/// [`crate::logging::capture_logs`].
#[macro_export]
macro_rules! mdt_error {
	($($arg:tt)*) => {
		if $crate::logging::is_enabled($crate::logging::LogLevel::Error) {
			$crate::logging::emit(
				$crate::logging::LogLevel::Error,
				module_path!(),
				format_args!($($arg)*),
			);
		}
	};
}

/// Emit a `WARN` log event when enabled by `MDT_LOG` or
/// [`crate::logging::capture_logs`].
#[macro_export]
macro_rules! mdt_warn {
	($($arg:tt)*) => {
		if $crate::logging::is_enabled($crate::logging::LogLevel::Warn) {
			$crate::logging::emit(
				$crate::logging::LogLevel::Warn,
				module_path!(),
				format_args!($($arg)*),
			);
		}
	};
}

/// Emit an `INFO` log event when enabled by `MDT_LOG` or
/// [`crate::logging::capture_logs`].
#[macro_export]
macro_rules! mdt_info {
	($($arg:tt)*) => {
		if $crate::logging::is_enabled($crate::logging::LogLevel::Info) {
			$crate::logging::emit(
				$crate::logging::LogLevel::Info,
				module_path!(),
				format_args!($($arg)*),
			);
		}
	};
}

/// Emit a `DEBUG` log event when enabled by `MDT_LOG` or
/// [`crate::logging::capture_logs`].
#[macro_export]
macro_rules! mdt_debug {
	($($arg:tt)*) => {
		if $crate::logging::is_enabled($crate::logging::LogLevel::Debug) {
			$crate::logging::emit(
				$crate::logging::LogLevel::Debug,
				module_path!(),
				format_args!($($arg)*),
			);
		}
	};
}

/// Emit a `TRACE` log event when enabled by `MDT_LOG` or
/// [`crate::logging::capture_logs`].
#[macro_export]
macro_rules! mdt_trace {
	($($arg:tt)*) => {
		if $crate::logging::is_enabled($crate::logging::LogLevel::Trace) {
			$crate::logging::emit(
				$crate::logging::LogLevel::Trace,
				module_path!(),
				format_args!($($arg)*),
			);
		}
	};
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn filter_parses_global_and_target_directives() {
		let f = Filter::parse("warn,mdt_core=debug,mdt_core::project=trace")
			.unwrap_or_else(|| panic!("parse filter"));
		assert_eq!(f.max_level, LogLevel::Trace as u8);
		assert!(f.enabled("other", LogLevel::Error));
		assert!(f.enabled("other", LogLevel::Warn));
		assert!(!f.enabled("other", LogLevel::Info));
		assert!(f.enabled("mdt_core::engine", LogLevel::Debug));
		assert!(!f.enabled("mdt_core::engine", LogLevel::Trace));
		assert!(f.enabled("mdt_core::project", LogLevel::Trace));
		assert!(f.enabled("mdt_core::project::walk", LogLevel::Trace));
		// Prefix matching must respect `::` module boundaries.
		assert!(!f.enabled("mdt_core_extra", LogLevel::Debug));
		assert!(f.enabled("mdt_core_extra", LogLevel::Warn));
	}

	#[test]
	fn filter_handles_bare_targets_off_and_invalid_specs() {
		let bare = Filter::parse("mdt_core").unwrap_or_else(|| panic!("parse bare target"));
		assert_eq!(bare.max_level, LogLevel::Trace as u8);
		assert!(bare.enabled("mdt_core", LogLevel::Trace));
		assert!(bare.enabled("mdt_core::engine", LogLevel::Trace));
		assert!(!bare.enabled("other", LogLevel::Error));

		let off = Filter::parse("OFF").unwrap_or_else(|| panic!("parse off"));
		assert_eq!(off.max_level, LEVEL_OFF);
		assert!(!off.enabled("mdt_core", LogLevel::Error));

		assert!(Filter::parse("").is_none());
		assert!(Filter::parse(" , , ").is_none());
		assert!(Filter::parse("=debug").is_none());
		assert!(Filter::parse("mdt_core=invalid").is_none());
	}

	#[test]
	fn capture_logs_filters_by_level_and_formats_lines() {
		let (value, logs) = capture_logs(LogLevel::Info, || {
			emit(LogLevel::Error, "mdt_core::a", format_args!("err {}", 1));
			emit(LogLevel::Warn, "mdt_core::b", format_args!("warn {}", 2));
			emit(LogLevel::Info, "mdt_core::c", format_args!("info {}", 3));
			emit(LogLevel::Debug, "mdt_core::d", format_args!("hidden debug"));
			emit(LogLevel::Trace, "mdt_core::e", format_args!("hidden trace"));
			42
		});

		assert_eq!(value, 42);
		assert_eq!(
			logs,
			"ERROR mdt_core::a: err 1\n WARN mdt_core::b: warn 2\n INFO mdt_core::c: info 3\n"
		);
	}

	#[test]
	fn macros_emit_formatted_messages_with_module_target() {
		let ((), logs) = capture_logs(LogLevel::Trace, || {
			assert!(is_enabled(LogLevel::Trace));
			assert!(max_level_enabled(LogLevel::Debug));
			crate::mdt_error!("boom {}", 1);
			crate::mdt_warn!("careful");
			crate::mdt_info!("started");
			crate::mdt_debug!("loaded {} files", 7);
			crate::mdt_trace!("detail={}", true);
		});

		assert!(logs.contains("ERROR mdt_core::logging::tests: boom 1\n"));
		assert!(logs.contains(" WARN mdt_core::logging::tests: careful\n"));
		assert!(logs.contains(" INFO mdt_core::logging::tests: started\n"));
		assert!(logs.contains("DEBUG mdt_core::logging::tests: loaded 7 files\n"));
		assert!(logs.contains("TRACE mdt_core::logging::tests: detail=true\n"));
	}

	#[test]
	fn capture_logs_is_nestable_and_drop_safe() {
		let (inner_logs, outer_logs) = capture_logs(LogLevel::Debug, || {
			crate::mdt_debug!("outer-before");
			let ((), inner) = capture_logs(LogLevel::Warn, || {
				crate::mdt_warn!("inner-warn");
				crate::mdt_debug!("inner-debug-filtered");
			});
			crate::mdt_debug!("outer-after");
			inner
		});

		assert!(inner_logs.contains(" WARN mdt_core::logging::tests: inner-warn\n"));
		assert!(!inner_logs.contains("inner-debug-filtered"));
		assert!(outer_logs.contains("outer-before"));
		assert!(outer_logs.contains("outer-after"));
		assert!(!outer_logs.contains("inner-warn"));

		// Dropping a guard without calling `finish` (e.g. during unwinding)
		// restores the thread-local capture buffer and decrements the gate.
		{
			let _guard = CaptureGuard::enter(LogLevel::Debug);
			crate::mdt_debug!("dropped-before-finish");
		}

		let ((), after) = capture_logs(LogLevel::Debug, || {
			crate::mdt_debug!("clean-after-drop");
		});
		assert!(after.contains("clean-after-drop"));
		assert!(!after.contains("dropped-before-finish"));
	}
}
