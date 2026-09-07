use ropey::Rope;
use std::future::Future;
use tokio::task::AbortHandle;
use tower_lsp::lsp_types::*;
use uuid::Uuid;

use crate::{document_sync, ignore_matcher};
use ignore_matcher::IgnoreMatcher;

#[derive(Clone)]
pub(crate) struct DocumentContent {
	pub rope: Rope,
	pub version: i32,
}

pub(crate) struct TrackedDiagnostic {
	pub id: String,
	pub diagnostic: Diagnostic,
	pub active: bool,
}

impl TrackedDiagnostic {
	pub fn error_identifier(&self) -> &str {
		return match &self.diagnostic.code {
			Some(NumberOrString::String(identifier)) => identifier.as_str(),
			_ => "",
		};
	}

	/// Returns the actual error message as returned by PHPStan, without any tips or other shit
	pub fn original_message(&self) -> &str {
		let diag_data = self.diagnostic.data.as_ref();
		let orig_msg = diag_data.and_then(|data| {
			data.get("original_message").and_then(|msg| msg.as_str())
		});

		// We could just `unwrap()` since the data is guaranteed to exist, but fuck it =]
		return orig_msg.unwrap_or("");
	}

	pub fn ignorable(&self) -> bool {
		let diag_data = self.diagnostic.data.as_ref();
		let ignorable = diag_data.and_then(|data| {
			data.get("ignorable").and_then(|value| value.as_bool())
		});

		// The trve default is already decided during the PHPStan run, so we can just return `false` if the data is missing somehow (which again shouldn't happen)
		return ignorable.unwrap_or(false);
	}
}

#[derive(Default)]
struct PhpstanTask {
	document_version: i32,
	handle: Option<AbortHandle>,

	// This is for tracking changes made while PHPStan is running, so we can replay them on the new diagnostics when it finishes
	pending_changes: Vec<TextDocumentContentChangeEvent>,
}

#[derive(Default)]
struct PublishTask {
	document_version: i32,
	handle: Option<AbortHandle>,
}

pub(crate) struct Document {
	pub content: DocumentContent,
	pub results: Option<Vec<TrackedDiagnostic>>,
	phpstan_task: Option<PhpstanTask>,
	publish_task: Option<PublishTask>,
}

impl Document {
	pub fn new(text: &str, version: i32) -> Self {
		return Self {
			content: DocumentContent {
				rope: Rope::from_str(text),
				version: version,
			},
			results: None,
			phpstan_task: None,
			publish_task: None,
		};
	}

	pub fn settem_text(&mut self, text: &str) -> () {
		self.content.rope = Rope::from_str(text);
	}

	pub fn abortem_tasks(&self) -> () {
		if let Some(task) = &self.phpstan_task && let Some(handle) = &task.handle {
			handle.abort();
		}

		if let Some(task) = &self.publish_task && let Some(handle) = &task.handle {
			handle.abort();
		}
	}

	pub fn spawnem_phpstan_task(&mut self, future: impl Future<Output = ()> + Send + 'static) -> () {
		let doc_version = self.content.version;
		let task = self.phpstan_task.get_or_insert_default();
		if !Self::preparem_task(doc_version, task.document_version, task.handle.as_ref()) {
			return;
		}

		task.document_version = doc_version;
		task.pending_changes.clear();
		task.handle = Some(tokio::spawn(future).abort_handle());
	}

	pub fn spawnem_publish_task(&mut self, future: impl Future<Output = ()> + Send + 'static) -> () {
		let doc_version = self.content.version;
		let task = self.publish_task.get_or_insert_default();
		if !Self::preparem_task(doc_version, task.document_version, task.handle.as_ref()) {
			return;
		}

		task.document_version = doc_version;
		task.handle = Some(tokio::spawn(future).abort_handle());
	}

	/// Determines if a task can run for the given version combination, and aborts any existing task if necessary
	fn preparem_task(document_version: i32, task_version: i32, handle: Option<&AbortHandle>) -> bool {
		let Some(handle) = handle else {
			return true;
		};

		// Although it shouldn't really happen in practice, let's still ensure that out-of-order requests are simply ignored entirely
		if task_version > document_version {
			return false;
		}

		// Repeated requests for the same (latest) document version are fine, as long as we don't interrupt existing runs
		if task_version == document_version && !handle.is_finished() {
			return false;
		}

		handle.abort();
		return true;
	}

	/// Returns `Err()` if the **task** is in an invalid state, otherwise a boolean indicating if the **diagnostics** are valid
	pub fn finishem_phpstan_run(&mut self, run_version: i32, diagnostics: Option<Vec<Diagnostic>>, ignore_matcher: &IgnoreMatcher) -> Result<bool, ()> {
		let Some(task) = &mut self.phpstan_task else {
			return Err(());
		};

		if task.document_version != run_version {
			return Err(());
		}

		let gucci = if let Some(diagnostics) = diagnostics {
			let mut tracked_diags: Vec<TrackedDiagnostic> = diagnostics.into_iter().map(|diagnostic| TrackedDiagnostic {
				id: Uuid::new_v4().to_string(),
				diagnostic: diagnostic,
				active: true,
			}).collect();

			document_sync::shiftem_diagnostics_with_ignore(&task.pending_changes, &mut tracked_diags, &self.content.rope, ignore_matcher);
			self.results = Some(tracked_diags);
			true
		}
		else {
			self.results = None;
			false
		};

		task.pending_changes.clear();
		return Ok(gucci);
	}

	/// Returns a boolean indicating if any diagnostics were invalidated by the changes
	pub fn applyem_content_changes(&mut self, new_version: i32, changes: &[TextDocumentContentChangeEvent]) -> bool {
		let doc_content = &mut self.content;
		if new_version <= doc_content.version {
			return false;
		}

		let is_running = if let Some(task) = &self.phpstan_task && let Some(handle) = &task.handle {
			!handle.is_finished()
		}
		else {
			false
		};

		let mut invalidated = false;
		for change in changes {
			document_sync::applyem_change_to_rope(&mut doc_content.rope, change);
			if let Some(task) = &mut self.phpstan_task && is_running {
				task.pending_changes.push(change.clone());
			}

			if let Some(results) = &mut self.results {
				invalidated |= document_sync::shiftem_diagnostics(change, results);
			}
		}

		doc_content.version = new_version;
		return invalidated;
	}
}
