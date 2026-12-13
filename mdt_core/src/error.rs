use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::io;

#[derive(Debug)]
#[non_exhaustive]
pub enum MdtError {
	Io(io::Error),
	MissingClosingTag(String),
	MissingProvider(String),
	ConfigParse(String),
	DataFile {
		path: String,
		reason: String,
	},
	DataScript {
		namespace: String,
		reason: String,
	},
	UnsupportedDataFormat(String),
	TemplateRender(String),
	DuplicateProvider {
		name: String,
		first_file: String,
		second_file: String,
	},
	UnknownBlock {
		/// The requested name(s) that match no provider or consumer.
		names: String,
		/// How to proceed: the closest existing names, or how to list them.
		help: String,
	},
	InvalidTransformerArgs {
		name: String,
		expected: String,
		got: usize,
	},
	TemplatesPath {
		path: String,
	},
	TemplateNamespacePath {
		namespace: String,
		path: String,
		reason: String,
	},
	RemoteTemplate {
		namespace: String,
		location: String,
		reason: String,
	},
	ReadFile {
		path: String,
		reason: String,
	},
	FileTooLarge {
		path: String,
		size: u64,
		limit: u64,
	},
	Formatter {
		file: String,
		command: String,
		reason: String,
	},
	UnconvertibleFloat {
		path: String,
		value: String,
	},
}

impl MdtError {
	/// Stable machine-readable diagnostic code (e.g. `"mdt::config_parse"`).
	pub const fn code(&self) -> &'static str {
		match self {
			Self::Io(_) => "mdt::io_error",
			Self::MissingClosingTag(_) => "mdt::missing_closing_tag",
			Self::MissingProvider(_) => "mdt::missing_provider",
			Self::ConfigParse(_) => "mdt::config_parse",
			Self::DataFile { .. } => "mdt::data_file",
			Self::DataScript { .. } => "mdt::data_script",
			Self::UnsupportedDataFormat(_) => "mdt::unsupported_format",
			Self::TemplateRender(_) => "mdt::template_render",
			Self::DuplicateProvider { .. } => "mdt::duplicate_provider",
			Self::UnknownBlock { .. } => "mdt::unknown_block",
			Self::InvalidTransformerArgs { .. } => "mdt::invalid_transformer_args",
			Self::TemplatesPath { .. } => "mdt::templates_path",
			Self::TemplateNamespacePath { .. } => "mdt::template_namespace_path",
			Self::RemoteTemplate { .. } => "mdt::remote_template",
			Self::ReadFile { .. } => "mdt::read_file",
			Self::FileTooLarge { .. } => "mdt::file_too_large",
			Self::Formatter { .. } => "mdt::formatter",
			Self::UnconvertibleFloat { .. } => "mdt::unconvertible_float",
		}
	}

	/// Actionable help guidance for resolving this error, when available.
	pub fn help(&self) -> Option<Cow<'_, str>> {
		match self {
			Self::MissingClosingTag(name) => {
				Some(Cow::Owned(format!(
					"add `<!-- {{/{name}}} -->` to close this block"
				)))
			}
			Self::MissingProvider(name) => {
				Some(Cow::Owned(format!(
					"define a provider block `<!-- {{@{name}}} -->...<!-- {{/{name}}} -->` in a \
					 *.t.md file"
				)))
			}
			Self::ConfigParse(_) => {
				Some(Cow::Borrowed(
					"mdt.toml must be valid TOML using only supported keys (unknown keys are \
					 rejected to catch typos): max_file_size, disable_gitignore, [data], \
					 [padding], [check], [exclude], [include], [templates], and [[formatters]]",
				))
			}
			Self::UnsupportedDataFormat(_) => {
				Some(Cow::Borrowed(
					"supported formats: text, json, toml, yaml, yml, kdl, ini",
				))
			}
			Self::DuplicateProvider { .. } => {
				Some(Cow::Borrowed(
					"each provider block name must be unique across the project; rename one \
					 provider or mount its template directory under `[templates.namespaces]` in \
					 mdt.toml",
				))
			}
			Self::UnknownBlock { help, .. } => Some(Cow::Borrowed(help.as_str())),
			Self::TemplatesPath { .. } => {
				Some(Cow::Borrowed(
					"paths are relative to the project root; fix the path or remove the entry",
				))
			}
			Self::TemplateNamespacePath { .. } => {
				Some(Cow::Borrowed(
					"point `[templates.namespaces]` at an existing directory or `*.t.md` file \
					 relative to the project root",
				))
			}
			Self::RemoteTemplate { .. } => {
				Some(Cow::Borrowed(
					"check the URL, Git ref, checksum, network access, or run `mdt fetch` to \
					 populate the template cache",
				))
			}
			Self::ReadFile { .. } => {
				Some(Cow::Borrowed(
					"mdt reads scanned files as UTF-8 text; exclude binary or generated files \
					 with `[exclude] patterns`, or narrow `[include] patterns` to text file \
					 extensions",
				))
			}
			Self::FileTooLarge { .. } => {
				Some(Cow::Borrowed(
					"increase the file size limit in mdt.toml or exclude this file",
				))
			}
			Self::Formatter { .. } => {
				Some(Cow::Borrowed(
					"check the formatter command, its config, and whether the formatter preserves \
					 mdt block tags",
				))
			}
			Self::UnconvertibleFloat { .. } => {
				Some(Cow::Borrowed("NaN and Infinity are not valid JSON numbers"))
			}
			Self::Io(_)
			| Self::DataFile { .. }
			| Self::DataScript { .. }
			| Self::TemplateRender(_)
			| Self::InvalidTransformerArgs { .. } => None,
		}
	}
}

impl fmt::Display for MdtError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Io(err) => fmt::Display::fmt(err, f),
			Self::MissingClosingTag(name) => write!(f, "missing closing tag for block: `{name}`"),
			Self::MissingProvider(name) => {
				write!(f, "no provider found for consumer block: `{name}`")
			}
			Self::ConfigParse(msg) => write!(f, "failed to parse config file: {msg}"),
			Self::DataFile { path, reason } => {
				write!(f, "failed to load data file `{path}`: {reason}")
			}
			Self::DataScript { namespace, reason } => {
				write!(
					f,
					"failed to execute data script for `{namespace}`: {reason}"
				)
			}
			Self::UnsupportedDataFormat(format) => {
				write!(f, "unsupported data file format: `{format}`")
			}
			Self::TemplateRender(msg) => write!(f, "template rendering failed: {msg}"),
			Self::DuplicateProvider {
				name,
				first_file,
				second_file,
			} => {
				write!(
					f,
					"duplicate provider `{name}`: defined in `{first_file}` and `{second_file}`"
				)
			}
			Self::UnknownBlock { names, .. } => {
				write!(f, "unknown block name(s) in update scope: {names}")
			}
			Self::InvalidTransformerArgs {
				name,
				expected,
				got,
			} => {
				write!(
					f,
					"transformer `{name}` expects {expected} argument(s), got {got}"
				)
			}
			Self::TemplatesPath { path } => {
				write!(f, "`[templates] paths` entry `{path}` is not a directory")
			}
			Self::TemplateNamespacePath {
				namespace,
				path,
				reason,
			} => {
				write!(
					f,
					"`[templates.namespaces]` entry `{namespace}` path `{path}` is invalid: \
					 {reason}"
				)
			}
			Self::RemoteTemplate {
				namespace,
				location,
				reason,
			} => {
				write!(
					f,
					"failed to load remote template namespace `{namespace}` from `{location}`: \
					 {reason}"
				)
			}
			Self::ReadFile { path, reason } => write!(f, "failed to read `{path}`: {reason}"),
			Self::FileTooLarge { path, size, limit } => {
				write!(
					f,
					"file too large: `{path}` is {size} bytes (limit: {limit} bytes)"
				)
			}
			Self::Formatter {
				file,
				command,
				reason,
			} => {
				write!(
					f,
					"formatter failed for `{file}` while running `{command}`: {reason}"
				)
			}
			Self::UnconvertibleFloat { path, value } => {
				write!(
					f,
					"unconvertible float value in data file `{path}`: {value}"
				)
			}
		}
	}
}

impl Error for MdtError {
	fn source(&self) -> Option<&(dyn Error + 'static)> {
		match self {
			Self::Io(err) => Some(err),
			_ => None,
		}
	}
}

impl From<io::Error> for MdtError {
	fn from(err: io::Error) -> Self {
		Self::Io(err)
	}
}

pub type MdtResult<T> = Result<T, MdtError>;

#[cfg(test)]
mod tests {
	use std::borrow::Cow;
	use std::error::Error as _;
	use std::io;

	use super::MdtError;

	#[test]
	fn io_error_preserves_display_source_and_code() {
		let err = MdtError::from(io::Error::new(io::ErrorKind::NotFound, "missing file"));
		assert_eq!(err.code(), "mdt::io_error");
		assert!(err.help().is_none());
		assert_eq!(err.to_string(), "missing file");
		assert!(err.source().is_some());
	}

	#[test]
	fn interpolated_and_borrowed_help_messages_match() {
		let missing_tag = MdtError::MissingClosingTag("intro".to_string());
		assert_eq!(missing_tag.code(), "mdt::missing_closing_tag");
		assert_eq!(
			missing_tag.to_string(),
			"missing closing tag for block: `intro`"
		);
		assert_eq!(
			missing_tag.help().as_deref(),
			Some("add `<!-- {/intro} -->` to close this block")
		);

		let missing_provider = MdtError::MissingProvider("badge".to_string());
		assert_eq!(missing_provider.code(), "mdt::missing_provider");
		assert_eq!(
			missing_provider.help().as_deref(),
			Some(concat!(
				"define a provider block `<!-- {",
				"@badge} -->...<!-- {/badge} -->` in a *.t.md file",
			))
		);

		let unknown_block = MdtError::UnknownBlock {
			names: "`foo`".to_string(),
			help: "did you mean `bar`?".to_string(),
		};
		assert!(matches!(
			unknown_block.help(),
			Some(Cow::Borrowed("did you mean `bar`?"))
		));

		let config_err = MdtError::ConfigParse("bad toml".to_string());
		assert!(matches!(config_err.help(), Some(Cow::Borrowed(_))));
		assert_eq!(config_err.code(), "mdt::config_parse");
	}
}
