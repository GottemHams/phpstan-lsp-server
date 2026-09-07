use regex::Regex;

pub(crate) enum IgnoreComment {
	None,

	/// A blanket `@phpstan-ignore-next-line` comment was found
	Blanket,

	/// A `@phpstan-ignore` comment was found but the identifiers list is malformed (like unbalanced parentheses)
	MalformedIdentifiers,

	/// A valid `@phpstan-ignore` comment was found -- contains the corresponding list of identifiers
	WithIdentifiers(Vec<String>),
}

pub(crate) enum IgnoreCommentSimple {
	None,

	/// A blanket `@phpstan-ignore-next-line` comment was found
	Blanket,

	/// A `@phpstan-ignore` comment was found but the identifiers list has not been parsed -- contains the original line
	ExistingIdentifiers(String),
}

pub(crate) struct IgnoreMatcher {
	regex: Option<Regex>,
}

impl IgnoreMatcher {
	pub fn new() -> Self {
		// Apparently spaces are pretty much optional all around lel
		// Also note that `-next-line` still matches `-next-linenopejioasdsg`, which apparently **is** actually valid as far as PHPStan is considered xd
		// Perhaps there is **some** combination of chars that doesn't trigger an actual ignore, but supporting blanket ignores is on a best-effort basis anyway
		// Similarly, we only deal with stand-alone single-line comments targeting the **next** line, since we're not a full-fledged PHP parser ;];];];];]
		let pattern = r"^[ \t]*//[ \t]*@phpstan-ignore(?:-next-line|[ \t]*(?P<codes>[0-9A-Za-z].*))";
		let regex = Regex::new(pattern)
			.inspect_err(|e| eprintln!("[WARN] [ignore_matcher] Failed to compile '@phpstan-ignore' pattern: {}\n{}", pattern, e))
			.ok();

		return Self {
			regex: regex,
		};
	}

	pub fn enabled(&self) -> bool {
		return self.regex.is_some();
	}

	/// Returns `None` if nothing at all could be decided, i.e. the match couldn't even be executed. Returning `IgnoreComment::None` means we actually did check the line, but it simply didn't match.
	pub fn parsem_ignore_comment(&self, line: String) -> Option<IgnoreComment> {
		let Some(regex) = &self.regex else {
			return None;
		};

		let Some(captures) = regex.captures(&line) else {
			return Some(IgnoreComment::None);
		};

		let Some(codes_match) = captures.name("codes") else {
			return Some(IgnoreComment::Blanket);
		};

		// We'll need to parse e.g. `@phpstan-ignore check.em,bruh.bruh(BRUH), ayy.lmao   (top kek)   ,   got.em (ham(s))` into just `["check.em", "bruh.bruh", "ayy.lmao", "got.em"]`
		// PHPStan already reports unbalanced parentheses and commas (optionally separated by whitespace), so we can just short-circuit everything if we encounter them
		let codes_start = codes_match.start();
		let codes_end = codes_match.end();
		let codes = &line[codes_start..codes_end];
		let mut identifiers = Vec::new();
		let mut identifier_start = 0;
		let mut identifier_end = 0;
		let mut paren_depth = 0;
		for (i, c) in codes.char_indices() {
			match c {
				'(' => paren_depth += 1,

				')' => {
					if paren_depth == 0 {
						return Some(IgnoreComment::MalformedIdentifiers);
					}

					paren_depth -= 1;
				},

				',' if paren_depth == 0 => {
					// If these are equal then we never found actual identifiers (i.e. the final real match arm), but instead we got consecutive/leading/trailing commas
					if identifier_start == identifier_end {
						return Some(IgnoreComment::MalformedIdentifiers);
					}

					identifiers.push(codes[identifier_start..identifier_end].to_string());
					identifier_start = i + 1;
					identifier_end = identifier_start;
				},

				' ' | '\t' if paren_depth == 0 => {
					// We don't push to the vector here so that we can correctly omit **all** surrounding whitespace relatively easily
					// This check is to account for leading whitespace, while any other whitespace simply won't extend `end`
					// When we encounter a comma afterwards (or the loop finishes), then slicing up to `end` will automagically omit the whitespace
					if identifier_start == identifier_end {
						identifier_start = i + 1;
						identifier_end = identifier_start;
					}
				},

				// Checking `i == end` is to make sure that characters are only consumed **contiguously**, as trailing whitespace or stray commas would stop advancing `end` while the loop keeps increasing `i`
				c if paren_depth == 0 && i == identifier_end => {
					identifier_end += c.len_utf8();
				},

				_ => {},
			}
		}

		if paren_depth != 0 {
			return Some(IgnoreComment::MalformedIdentifiers);
		}

		// This can really only happen if the loop ends on a trailing comma
		if identifier_start == identifier_end {
			return Some(IgnoreComment::MalformedIdentifiers);
		}

		// There's always at least one identifier left over, as the loop above only pushes to the vector when it encounters a comma
		identifiers.push(codes[identifier_start..identifier_end].to_string());
		return Some(IgnoreComment::WithIdentifiers(identifiers));
	}

	/// Returns `None` if nothing at all could be decided, i.e. the match couldn't even be executed. Returning `IgnoreCommentSimple::None` means we actually did check the line, but it simply didn't match.
	///
	/// This function can be used instead of `parsem_ignore_comment()` when you just need to know if there was **some** ignore comment, but not the exact identifiers.
	pub fn parsem_ignore_comment_simple(&self, line: String) -> Option<IgnoreCommentSimple> {
		let Some(regex) = &self.regex else {
			return None;
		};

		let Some(captures) = regex.captures(&line) else {
			return Some(IgnoreCommentSimple::None);
		};

		if captures.name("codes").is_none() {
			return Some(IgnoreCommentSimple::Blanket);
		};

		return Some(IgnoreCommentSimple::ExistingIdentifiers(line));
	}
}
