use std::fmt::Debug;

/// One place in a source file.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Point {
	/// 1-indexed integer representing a line in a source file.
	pub line: usize,
	/// 1-indexed integer representing a column in a source file.
	pub column: usize,
	/// 0-indexed integer representing a character in a source file.
	pub offset: usize,
}

impl Point {
	#[must_use]
	pub fn new(line: usize, column: usize, offset: usize) -> Point {
		Self {
			line,
			column,
			offset,
		}
	}

	pub fn advance_str(&mut self, text: &str) {
		let bytes = text.as_bytes();
		self.offset += bytes.len();
		if let Some(last_nl) = memchr::memrchr(b'\n', bytes) {
			self.line += 1 + memchr::memchr_iter(b'\n', &bytes[..last_nl]).count();
			self.column = bytes.len() - last_nl;
		} else {
			self.column += bytes.len();
		}
	}
}

impl Debug for Point {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}:{} ({})", self.line, self.column, self.offset)
	}
}

/// Location of a node in a source file.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Position {
	/// Represents the place of the first character of the parsed source region.
	pub start: Point,
	/// Represents the place of the first character after the parsed source
	/// region, whether it exists or not.
	pub end: Point,
}

impl Position {
	#[must_use]
	pub fn new(
		start_line: usize,
		start_column: usize,
		start_offset: usize,
		end_line: usize,
		end_column: usize,
		end_offset: usize,
	) -> Position {
		Self {
			start: Point::new(start_line, start_column, start_offset),
			end: Point::new(end_line, end_column, end_offset),
		}
	}

	#[must_use]
	pub fn from_points(start: Point, end: Point) -> Self {
		Self { start, end }
	}
}

impl Debug for Position {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			f,
			"{}:{}-{}:{} ({}-{})",
			self.start.line,
			self.start.column,
			self.end.line,
			self.end.column,
			self.start.offset,
			self.end.offset
		)
	}
}
