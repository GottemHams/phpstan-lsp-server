use ropey::Rope;
use std::collections::HashMap;
use tower_lsp::lsp_types::*;

use crate::{document, ignore_matcher};
use document::TrackedDiagnostic;
use ignore_matcher::{IgnoreComment, IgnoreCommentSimple, IgnoreMatcher};

struct DocumentChange {
	range: Range,
	inserted_lines: u32,
	inserted_last_line_len: u32,
	inserted_is_whitespace: bool,
}

/// Returns a length suitable for passing over the wire as part of an actual LSP message
pub(crate) fn lsp_strlen(str: &str) -> u32 {
	// LSP positions are based on UTF-16 code units by default, and we currently don't support anything else anyway lel
	return str.encode_utf16().count() as u32;
}

/// Returns a length suitable for calculating LSP positions, before passing them over the wire as part of an actual LSP message
pub(crate) fn lsp_charlen(chr: char) -> u32 {
	return chr.len_utf16() as u32;
}

pub(crate) fn gib_line(rope: &Rope, line_idx: u32) -> Option<String> {
	let line_idx = line_idx as usize;
	if line_idx >= rope.len_lines() {
		return None;
	}

	let line = rope.line(line_idx);
	let mut end = line.len_chars();
	while end > 0 && matches!(line.char(end - 1), '\r' | '\n') {
		end -= 1;
	}

	return Some(line.slice(..end).to_string());
}

pub(crate) fn applyem_change_to_rope(rope: &mut Rope, change: &TextDocumentContentChangeEvent) -> () {
	// This should only happen for full document sync, which we don't use so we can just ignore the fucking thing
	let Some(range) = change.range else {
		return;
	};

	let start_char = lsp_pos_to_char(rope, range.start);
	let end_char = lsp_pos_to_char(rope, range.end);
	rope.remove(start_char..end_char);
	rope.insert(start_char, &change.text);
}

fn lsp_pos_to_char(rope: &Rope, position: Position) -> usize {
	let line_idx = position.line as usize;
	let line_char_idx = rope.line_to_char(line_idx);
	let line_slice = rope.line(line_idx);
	let char_offset = line_slice.utf16_cu_to_char(position.character as usize);
	return line_char_idx + char_offset;
}

/// Besides applying the incremental changes, this function also parses existing `@phpstan-ignore` comments and deactivates diagnostics accordingly. This function doesn't return anything because the intended usage is for applying in-flight changes to new diagnostics, so they would always need to be published anyway.
pub(crate) fn shiftem_diagnostics_with_ignore(changes: &[TextDocumentContentChangeEvent], tracked_diagnostics: &mut [TrackedDiagnostic], rope: &Rope, ignore_matcher: &IgnoreMatcher) -> () {
	// If there are no changes then we don't need to do anything at all, because what PHPStan reports is (still) correct, including ignores
	if changes.is_empty() || tracked_diagnostics.is_empty() {
		return;
	}

	// We need to shift **all** diagnostics first, otherwise we could try to parse an outdated ignore comment
	for change in changes {
		shiftem_diagnostics(change, tracked_diagnostics);
	}

	if !ignore_matcher.enabled() {
		return;
	}

	// This is to ensure we parse every line only once, and consume their respective identifiers as we lewp
	let mut ignore_cache = HashMap::new();

	for tracked_diag in tracked_diagnostics.iter_mut() {
		if !tracked_diag.ignorable() {
			continue;
		}

		let diag_line = tracked_diag.diagnostic.range.start.line;
		let ignore_comment = ignore_cache.entry(diag_line).or_insert_with(|| parsem_ignore_comment(rope, diag_line, ignore_matcher));
		match ignore_comment {
			IgnoreComment::None | IgnoreComment::MalformedIdentifiers => {},

			IgnoreComment::Blanket => {
				tracked_diag.active = false;
			},

			IgnoreComment::WithIdentifiers(existing_identifiers) => {
				let diag_identifier = tracked_diag.error_identifier();
				if diag_identifier.is_empty() {
					continue;
				}

				let identifier_pos = existing_identifiers.iter().position(|identifier| *identifier == *diag_identifier);
				let Some(identifier_pos) = identifier_pos else {
					continue;
				};

				// We still need to consume already inactive diagnostics, since it **does** still apply to the diagnostic
				existing_identifiers.remove(identifier_pos);
				tracked_diag.active = false;
			},
		}
	}
}

/// Returns a boolean indicating if any diagnostics were invalidated by the change
pub(crate) fn shiftem_diagnostics(change: &TextDocumentContentChangeEvent, tracked_diagnostics: &mut [TrackedDiagnostic]) -> bool {
	if tracked_diagnostics.is_empty() {
		return false;
	}

	let Some(range) = change.range else {
		return false;
	};

	let mut inserted_lines = 0;
	let mut inserted_last_line_len = 0;
	let mut inserted_is_whitespace = !change.text.is_empty();
	for c in change.text.chars() {
		if inserted_is_whitespace {
			// This also includes newlines, so we can keep diagnostics active if you only added a line break
			inserted_is_whitespace = c.is_ascii_whitespace();
		}

		// We don't give a fuck about bare `\r` here (i.e. **not** `\r\n`), cuz any OS that actually still uses that prolly can't even run this server in the first place
		if c == '\n' {
			inserted_lines += 1;
			inserted_last_line_len = 0;
		}
		else {
			inserted_last_line_len += lsp_charlen(c);
		}
	}

	let change = DocumentChange {
		range: range,
		inserted_lines: inserted_lines,
		inserted_last_line_len: inserted_last_line_len,
		inserted_is_whitespace: inserted_is_whitespace,
	};

	let mut invalidated = false;
	for tracked_diag in tracked_diagnostics {
		invalidated |= shiftem_diagnostic(&change, tracked_diag);
	}

	return invalidated;
}

/// Returns a boolean indicating if any diagnostics were invalidated by the change
fn shiftem_diagnostic(change: &DocumentChange, tracked_diagnostic: &mut TrackedDiagnostic) -> bool {
	// We never reactivate diagnostics, so we don't even need to bother shifting that shit
	if !tracked_diagnostic.active {
		return false;
	}

	let change_start = change.range.start;
	let change_end = change.range.end;

	// "Pure" inserts don't replace any existing text
	let is_pure_insert = change_start == change_end;

	let diag_range = &mut tracked_diagnostic.diagnostic.range;
	let diag_start = diag_range.start;
	let diag_end = diag_range.end;

	// Any edits **before** and **after** the actual diagnostic range will not invalidate anything and don't need to be republished either
	let edit_is_before = change_end < diag_start;
	let edit_is_after = change_start >= diag_end;

	// Doing shit **exactly** up to the starting column of the diagnostic is a bit special:
	// 1. If text is replaced, this still counts as "outside" the range and we will not invalidate the diagnostic
	// 2. So conversely, for pure inserts we **will** invalidate the diagnostic, as you're expanding "into" the range
	// 3. If only leading whitespace was added or replaced into the document, we'll need to republish to prevent the editor from highlighting the newly added whitespace
	let (is_leading_replace, is_leading_whitespace_add) = if change_end == diag_start {
		(!is_pure_insert, change.inserted_is_whitespace)
	}
	else {
		(false, false)
	};

	// Obviously, we don't need to do anything for `edit_is_after`
	if edit_is_before || is_leading_replace || is_leading_whitespace_add {
		diag_range.start = shiftem_lsp_position(diag_start, change);
		diag_range.end = shiftem_lsp_position(diag_end, change);

		// Let's also "invalidate" for these ~~nuts~~ two, otherwise the editor might still highlight the wrong thing
		return is_leading_replace || is_leading_whitespace_add;
	}

	if !edit_is_after {
		// Something was changed within the actual range of the diagnostic, so RIP
		// Deactivated diagnostics can only return after a fresh PHPStan run, so we can also skip all the shifting etc
		tracked_diagnostic.active = false;
		return true;
	}

	return false;
}

fn shiftem_lsp_position(position: Position, change: &DocumentChange) -> Position {
	// Note that we don't check `diag_line < change_start.line` here, since this is an internal function that's called only when edits are made **inside or before** the diagnostic range
	let change_start = change.range.start;
	let change_end = change.range.end;
	let removed_lines = change_end.line - change_start.line;
	let new_line = position.line + change.inserted_lines - removed_lines;
	if position.line > change_end.line {
		// The diagnostic is entirely below the change, so we only need to adjust the line number
		return Position {
			line: new_line,
			character: position.character,
		};
	}

	// The change might overlap with the diagnostic, so we need to adjust the character position as well
	let char_diff = position.character - change_end.character;
	let new_char = if change.inserted_lines > 0 {
		change.inserted_last_line_len + char_diff
	}
	else {
		change_start.character + change.inserted_last_line_len + char_diff
	};

	return Position {
		line: new_line,
		character: new_char,
	};
}

pub(crate) fn parsem_ignore_comment(rope: &Rope, diagnostic_line: u32, ignore_matcher: &IgnoreMatcher) -> IgnoreComment {
	// Note that although the ignore matcher returns an `Option`, we'll simply always treat the invalid case as `IgnoreComment::None`
	// The main reason is that this is a fairly low-level function, so any "is valid" checks should've already been handled long before this
	let Some(prev_line_num) = diagnostic_line.checked_sub(1) else {
		return IgnoreComment::None;
	};

	let Some(prev_line) = gib_line(rope, prev_line_num) else {
		return IgnoreComment::None;
	};

	return ignore_matcher.parsem_ignore_comment(prev_line).unwrap_or(IgnoreComment::None);
}

/// This can be used instead of `parsem_ignore_comment()` when you don't need to parse the full identifiers list
pub(crate) fn parsem_ignore_comment_simple(rope: &Rope, diagnostic_line: u32, ignore_matcher: &IgnoreMatcher) -> IgnoreCommentSimple {
	let Some(prev_line_num) = diagnostic_line.checked_sub(1) else {
		return IgnoreCommentSimple::None;
	};

	let Some(prev_line) = gib_line(rope, prev_line_num) else {
		return IgnoreCommentSimple::None;
	};

	return ignore_matcher.parsem_ignore_comment_simple(prev_line).unwrap_or(IgnoreCommentSimple::None);
}
