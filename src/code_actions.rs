use std::collections::HashMap;
use tower_lsp::lsp_types::*;

use crate::{document, document_sync, ignore_matcher};
use document::Document;
use ignore_matcher::{IgnoreCommentSimple, IgnoreMatcher};

pub(crate) const PHPSTAN_IGNORE_ACTION_KIND: &str = "quickfix.phpstan.ignore";

pub(crate) fn gib_actions(url: &Url, document: &Document, range: &Range, ignore_matcher: &IgnoreMatcher) -> Vec<CodeActionOrCommand> {
	if !ignore_matcher.enabled() {
		return vec![];
	}

	let Some(results) = &document.results else {
		return vec![];
	};

	let doc_rope = &document.content.rope;
	let mut actions = Vec::new();

	// This is to ensure we parse every line only once
	let mut ignore_cache = HashMap::new();

	for tracked_diag in results.iter() {
		// PHPStan doesn't actually report multi-line spans, so we can simply only check the `start` line
		let diag_line = tracked_diag.diagnostic.range.start.line;
		if diag_line < range.start.line || diag_line > range.end.line {
			continue;
		}

		if !tracked_diag.active || !tracked_diag.ignorable() {
			continue;
		}

		let identifier = tracked_diag.error_identifier();
		if identifier.is_empty() {
			continue;
		}

		let ignore_comment = ignore_cache.entry(diag_line).or_insert_with(|| document_sync::parsem_ignore_comment_simple(doc_rope, diag_line, ignore_matcher));
		let extend_existing = matches!(ignore_comment, IgnoreCommentSimple::ExistingIdentifiers(..));
		let original_msg = tracked_diag.original_message();
		let title = if extend_existing {
			format!("🛠️ PHPStan: Extend @phpstan-ignore with {} — {}", identifier, original_msg)
		}
		else {
			format!("🛠️ PHPStan: Add @phpstan-ignore {} — {}", identifier, original_msg)
		};

		actions.push(CodeActionOrCommand::Command(Command {
			title: title,
			command: PHPSTAN_IGNORE_ACTION_KIND.to_string(),

			// We could just pass a single object and key the arguments by name, but we still need a `Vec` so this is prolly the intended usage xd
			arguments: Some(vec![serde_json::json!(url), serde_json::json!(tracked_diag.id)]),
		}));
	}

	return actions;
}

/// Returns the document URL and diagnostic ID if the args are valid
pub(crate) fn parsem_command(command: &str, args: &[serde_json::Value]) -> Option<(Url, String)> {
	if command != PHPSTAN_IGNORE_ACTION_KIND {
		return None;
	}

	let url: Url = args.first().and_then(|arg| serde_json::from_value(arg.clone()).ok())?;
	let diag_id: String = args.get(1).and_then(|arg| serde_json::from_value(arg.clone()).ok())?;
	return Some((url, diag_id));
}

pub(crate) fn gib_workspace_edit(url: &Url, document: &Document, diagnostic_id: &str, ignore_matcher: &IgnoreMatcher) -> Result<WorkspaceEdit, String> {
	if !ignore_matcher.enabled() {
		return Err("Ignore matcher is not enabled".to_string());
	}

	let Some(results) = &document.results else {
		return Err("No diagnostics found for the given document URL".to_string());
	};

	let Some(tracked_diag) = results.iter().find(|tracked_diag| tracked_diag.id == diagnostic_id) else {
		return Err("Diagnostic ID not found".to_string());
	};

	if !tracked_diag.active {
		return Err("Diagnostic is already inactive".to_string());
	}

	if !tracked_diag.ignorable() {
		return Err("Diagnostic is not ignorable".to_string());
	}

	let identifier = tracked_diag.error_identifier();
	if identifier.is_empty() {
		return Err("Diagnostic has no error identifier".to_string());
	}

	let doc_content = &document.content;
	let doc_rope = &doc_content.rope;
	let diag_line = tracked_diag.diagnostic.range.start.line;
	let text_edit = match document_sync::parsem_ignore_comment_simple(doc_rope, diag_line, ignore_matcher) {
		// Shouldn't be possible as we wouldn't even offer actions
		IgnoreCommentSimple::Blanket => return Err("Diagnostic already has a blanket ignore".to_string()),

		IgnoreCommentSimple::None => {
			let Some(current_line) = document_sync::gib_line(doc_rope, diag_line) else {
				return Err("Failed to get current line for diagnostic".to_string());
			};

			// We'll reuse the indentation from the current line ;];;];];]]
			// Also note that this inserts a completely new line instead of inserting the comment **after** the indentation, as that would invalidate **all** diagnostics on this line (due to the code "breaking")
			let indent: String = current_line.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
			TextEdit {
				range: Range {
					start: Position {
						line: diag_line,
						character: 0,
					},
					end: Position {
						line: diag_line,
						character: 0,
					},
				},
				new_text: format!("{}// @phpstan-ignore {}\n", indent, identifier),
			}
		},

		IgnoreCommentSimple::ExistingIdentifiers(prev_line) => {
			// This should obviously never actually satur8 tho m8
			let prev_line_num = diag_line.saturating_sub(1);

			// PHPStan supports comments for every identifier (enclosed in parentheses), and with multiple identifiers being comma-separated there's a good chance we'll fuck up the comments
			// So instead, we'll just insert the new identifier at the **end** of the list [[[==[=[=[[=[=
			// Note that we don't try to trim the existing string, as PHPStan doesn't give a fuck about (no) whitespace surrounding commas
			// This again enables us to avoid invalidating any diagnostics that apply to **the comment itself**, but it also means that a stray trailing comma (which is invalid) will result in 2 consecutive commas (which is also invalid, so it's at least not worse than before)
			let line_len = document_sync::lsp_strlen(&prev_line);
			TextEdit {
				range: Range {
					start: Position {
						line: prev_line_num,
						character: line_len,
					},
					end: Position {
						line: prev_line_num,
						character: line_len,
					},
				},
				new_text: format!(", {}", identifier),
			}
		},
	};

	return Ok(WorkspaceEdit {
		document_changes: Some(DocumentChanges::Edits(vec![
			TextDocumentEdit {
				text_document: OptionalVersionedTextDocumentIdentifier {
					uri: url.clone(),
					version: Some(doc_content.version),
				},
				edits: vec![OneOf::Left(text_edit)],
			},
		])),
		..Default::default()
	});
}

pub(crate) fn executem_ignore_command(document: &mut Document, diagnostic_id: &str) -> bool {
	let Some(results) = &mut document.results else {
		return false;
	};

	let tracked_diag = results.iter_mut().find(|tracked_diag| tracked_diag.id == diagnostic_id);
	if let Some(tracked_diag) = tracked_diag && tracked_diag.active {
		tracked_diag.active = false;
		return true;
	}

	return false;
}
