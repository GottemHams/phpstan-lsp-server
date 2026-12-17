use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use serde::Deserialize;
use tokio::process::Command as ProcessCommand;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::{timeout, Duration};
use tower_lsp::lsp_types::*;

use crate::{LANGUAGE_SERVER_ID, document_sync, file_utils, identifiers_documentation};
use identifiers_documentation::IdentifiersDocumentation;

// Let's add some whitespace for the tip, to prevent multiple diagnostics on the same line from crowding each other too much in the "Project Diagnostics" view
const TIP_PREFIX: &str = "\n    💡 Tip: ";
const IGNORABLE_PREFIX: &str = "🛠️ ";

// PHPStan is pretty heavy, so let's not allow the editor to spawn way too fucking many instances when you're just scrolling through search results or some such shit
// Also, PHPStan has its own worker pool, but when analysing a single file it should always use a single worker so this shouldn't be a problem
const MAX_PROCS: usize = 4;
static SEMAPHORE: Semaphore = Semaphore::const_new(MAX_PROCS);

// For tracking slot numbers, so separate log entries can still be correlated to the same run
static SLOTS: [AtomicBool; MAX_PROCS] = [const { AtomicBool::new(false) }; MAX_PROCS];

#[derive(Deserialize)]
struct InitSettings {
	/// Required to actually enable the "identifiers documentation" feature
	identifiers_cache_path: String,

	/// In hours
	identifiers_cache_refresh: Option<u32>,
}

#[derive(Clone, Debug, Deserialize)]
struct RunSettings {
	/// Note that this takes precedence over project-level configs
	config_file: Option<String>,

	level: Option<u8>,
	memory_limit: Option<String>,

	/// In seconds
	timeout: Option<u32>,
}

#[derive(Deserialize)]
struct AnalysisFinding {
	line: Option<u32>,
	message: String,

	// These may or may not exist depending on PHPStan version
	identifier: Option<String>,
	tip: Option<String>,
	ignorable: Option<bool>,
}

#[derive(Deserialize)]
struct AnalysisFile {
	messages: Vec<AnalysisFinding>,
}

#[derive(Deserialize)]
struct AnalysisResult {
	// We can't use these for diagnostics, but they're likely severe errors so they'll take precedence
	errors: Vec<String>,

	// The keys for this map are the file URLs, which we don't actually need beyond deserialisation
	files: HashMap<String, AnalysisFile>,
}

#[derive(Default)]
pub(crate) struct Runner {
	// The `Arc`s here are really only needed to share them deets with the async run, without having to borrow from `self` or deep-clone it
	workspace_root: Option<Arc<PathBuf>>,
	run_settings: Option<Arc<RunSettings>>,

	// Already has an `Arc` of its own =]
	identifiers_documentation: Option<IdentifiersDocumentation>,
}

pub(crate) struct Run<'a> {
	// We need to store the permit on the run so that we can flip the slot boolean **before** releasing the permit back to the semaphore
	permit: Option<SemaphorePermit<'a>>,
	slot_number: Option<usize>,
	document_url: Url,
	workspace_root: Option<Arc<PathBuf>>,
	settings: Option<Arc<RunSettings>>,
	identifiers_documentation: Option<IdentifiersDocumentation>,
}

impl Runner {
	pub fn new() -> Self {
		return Self::default();
	}

	pub fn initialisem(&mut self, workspace_root: Option<&PathBuf>, settings: Option<&serde_json::Value>) -> () {
		// Seems doubtful that the client would actually try to init the same server multiple times (as opposed to full shutdown and restart), but whatevs xd
		if let Some(identifiers_docs) = &self.identifiers_documentation {
			identifiers_docs.disposem();
			self.identifiers_documentation = None;
		}

		self.workspace_root = workspace_root.and_then(|path| Some(Arc::new(path.clone())));
		if let Some(settings) = settings && settings.is_object() {
			let settings: Option<InitSettings> = serde_json::from_value(settings.clone())
				.inspect_err(|e| eprintln!("[WARN] [phpstan_runner] Failed to parse initialisation settings: {}", e))
				.ok();

			if let Some(settings) = settings {
				self.identifiers_documentation = IdentifiersDocumentation::new(&settings.identifiers_cache_path, settings.identifiers_cache_refresh);
			}
		}
	}

	/// **This instance and any clones should no longer be used after calling this method.** Also note that this function does not abort any currently running PHPStan processes, you should just handle that via the `Future`s originally returned by `runnem()`.
	pub fn disposem(&self) -> () {
		if let Some(identifiers_docs) = &self.identifiers_documentation {
			identifiers_docs.disposem();
		}

		SEMAPHORE.close();
	}

	pub fn settem_run_settings(&mut self, settings: Option<&serde_json::Value>) -> () {
		self.run_settings = None;
		if let Some(settings) = settings && settings.is_object() {
			let settings = serde_json::from_value(settings.clone())
				.inspect_err(|e| eprintln!("[WARN] [phpstan_runner] Failed to parse run settings: {}", e))
				.ok();

			if let Some(settings) = settings {
				self.run_settings = Some(Arc::new(settings));
			}
		}

		eprintln!("[INFO] [phpstan_runner] Reloaded run settings: {:?}", self.run_settings);
	}

	/// Note that this function does not abort any currently running PHPStan processes for the same URL, you should just handle that via the `Future`s returned by earlier calls to this method
	pub fn runnem(&self, document_url: &Url) -> Run<'static> {
		let url = document_url.clone();
		let root = self.workspace_root.clone();
		let settings = self.run_settings.clone();
		let identifiers_docs = self.identifiers_documentation.clone();
		return Run::new(url, root, settings, identifiers_docs);
	}
}

impl<'a> Drop for Run<'a> {
	fn drop(&mut self) -> () {
		if let Some(slot_num) = self.slot_number {
			SLOTS[slot_num - 1].store(false, Ordering::Release);
		}
	}
}

impl<'a> Run<'a> {
	fn new(document_url: Url, workspace_root: Option<Arc<PathBuf>>, settings: Option<Arc<RunSettings>>, identifiers_documentation: Option<IdentifiersDocumentation>) -> Self {
		return Self {
			permit: None,
			slot_number: None,
			document_url: document_url,
			workspace_root: workspace_root,
			settings: settings,
			identifiers_documentation: identifiers_documentation,
		};
	}

	/// The result contains the diagnostics and an optional warning on success, an error message otherwise. Note that the message for the `Err()` case might include a full dump of stderr.
	pub async fn executem(mut self) -> Result<(Vec<Diagnostic>, Option<String>), String> {
		let url = &self.document_url;

		// This can't really fail at this point tho lel
		let Ok(file_path) = url.to_file_path() else {
			return Err("[phpstan_runner] Failed to convert URL to file path".to_string());
		};

		// Acquiring a permit can only fail if the semaphore has been closed, in which case everything's RIP so we can just unwrappem (similar to `RwLock` poisoning)
		let permit = SEMAPHORE.acquire().await.unwrap();
		let mut slot_num = 0;
		for (idx, slot) in SLOTS.iter().enumerate() {
			if !slot.swap(true, Ordering::AcqRel) {
				slot_num = idx + 1;
				break;
			}
		}

		// Don't really need to check for zero here, as the semaphore prevents that from happening (which is why we need to reset the slot before releasing the permit)
		self.permit = Some(permit);
		self.slot_number = Some(slot_num);
		let log_prefix = format!("[phpstan_runner #{}]", slot_num);

		let mut cmd = ProcessCommand::new(self.gib_phpstan_path());
		cmd.kill_on_drop(true)
			.stdin(Stdio::null()) // PHPStan doesn't really use stdin lel
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.args(["analyse", "--error-format=json", "--no-progress"]);

		if let Some(workspace_root) = &self.workspace_root {
			// Just to be absolutely sure y0
			cmd.current_dir(workspace_root.as_path());
		}

		let timeout_sec = if let Some(run_settings) = &self.settings {
			if let Some(config_file) = &run_settings.config_file {
				cmd.arg(format!("--configuration={}", config_file));
			}

			if let Some(level) = &run_settings.level {
				cmd.arg(format!("--level={}", level));
			}

			if let Some(memory_limit) = &run_settings.memory_limit {
				cmd.arg(format!("--memory-limit={}", memory_limit));
			}

			run_settings.timeout
		}
		else {
			None
		};

		let timeout_sec = timeout_sec.unwrap_or(60) as u64;
		cmd.arg(file_path);

		// We'll do this as close to spawning PHPStan as possible, to minimise the chances of the file being changed inbetween
		// Realistically though, we'd already get aborted if the file is closed (deleted) or re-saved before we actually use this content
		let Some(file_content) = file_utils::readem_from_disk(url) else {
			return Err(format!("{} Failed to read file content from disk", log_prefix));
		};

		eprintln!("[INFO] {} Running with timeout {:?}s: {:?}", log_prefix, timeout_sec, cmd);
		let child = cmd.spawn()
			.map_err(|e| format!("{} Failed to spawn executable: {}", log_prefix, e))?;

		let output = match timeout(Duration::from_secs(timeout_sec), child.wait_with_output()).await {
			Ok(Ok(output)) => output,
			Ok(Err(e)) => return Err(format!("{} Process error: {}", log_prefix, e)),
			Err(_) => return Err(format!("{} Execution timed out", log_prefix)),
		};

		let stdout = String::from_utf8_lossy(&output.stdout);
		let stderr = String::from_utf8_lossy(&output.stderr);

		// Sometimes files might be excluded, in which case we don't need to actively interrupt the user and we'll simply log it in the background instead
		let mut analyse_skipped = false;

		let mut stderr_lines: Vec<&str> = Vec::new();
		for line in stderr.lines() {
			if !analyse_skipped && line.contains("No files found to analyse") {
				analyse_skipped = true;
				stderr_lines.push(line);
				continue;
			}

			// PHPStan might print some stats in plaintext on stderr even with the JSON output format, which we don't really need to log imo tbh fam
			if !line.starts_with("Elapsed time:") && !line.starts_with("Used memory:") {
				stderr_lines.push(line);
			}
		}

		let stderr = stderr_lines.join("\n");
		let has_stderr = !stderr.is_empty();
		let (diagnostics, warning) = if analyse_skipped {
			(vec![], None)
		}
		else {
			let diagnostics = self.parsem_output(&stdout, &file_content)
				.map_err(|e| {
					if has_stderr {
						format!("{} Failed to parse output: {}\nStderr:\n{}", log_prefix, e, stderr)
					}
					else {
						format!("{} Failed to parse output: {}", log_prefix, e)
					}
				})?;

			let warning = self.parsem_warning(&stderr_lines);
			(diagnostics, warning)
		};

		if has_stderr {
			eprintln!("[WARN] {} Stderr is not empty:\n{}", log_prefix, stderr);
		}

		return Ok((diagnostics, warning));
	}

	fn gib_phpstan_path(&self) -> String {
		// The path is not cached, mainly so that we can immediately pick up on any changes to the workspace root or the `vendor` directory without requiring much more complex logic
		// The necessary checks would prolly be more expensive than this bit of c0dd anyway
		if let Some(workspace_root) = &self.workspace_root {
			let vendor_path = workspace_root.join("vendor").join("bin").join("phpstan");

			// Of course, on Windows we'll need a `.bat` file: https://getcomposer.org/doc/articles/vendor-binaries.md#what-about-windows-and-bat-files-
			#[cfg(windows)]
			{
				let bat_path = vendor_path.with_extension("bat");
				if bat_path.exists() {
					return bat_path.to_string_lossy().to_string();
				}
			}

			if vendor_path.exists() {
				return vendor_path.to_string_lossy().to_string();
			}
		}

		// PHPStan themselves recommend project-level installs, making this really only a fallback so we can at least try to run **something**
		return "phpstan".to_string();
	}

	fn parsem_output(&self, json_output: &str, file_content: &str) -> Result<Vec<Diagnostic>, String> {
		let json_output = json_output.trim();
		if json_output.is_empty() {
			return Err("PHPStan returned empty output".to_string());
		}

		let result: AnalysisResult = serde_json::from_str(json_output)
			.map_err(|e| e.to_string())?;

		if !result.errors.is_empty() {
			let err_lines: Vec<String> = result.errors.iter().map(|err| format!("- {}", err)).collect();
			return Err(err_lines.join("\n"));
		}

		let line_ranges: Vec<(u32, u32)> = file_content.lines().map(| line| {
			// We don't need to deal with the client encoding for detecting whitespace, as ASCII is always 1 "character" in any Unicode encoding (so the first and last non-whitespace characters always **start** and **end** at the same indices)
			let len = document_sync::lsp_strlen(line) as usize;
			let line_butts = line.as_bytes();
			let start = line_butts.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(0);
			let end = len - line_butts.iter().rev().position(|b| !b.is_ascii_whitespace()).unwrap_or(len);
			(start as u32, end as u32)
		}).collect();

		let diagnostics = result.files.values().flat_map(|file| {
			file.messages.iter().map(|finding| self.finding_to_diagnostic(finding, &line_ranges))
		}).collect();

		return Ok(diagnostics);
	}

	fn finding_to_diagnostic(&self, finding: &AnalysisFinding, line_ranges: &[(u32, u32)]) -> Diagnostic {
		// Note that `ignorable` defaults to `true`, because any version that doesn't pass this key would allow you to ignore everything anyway
		// A `null` line number can occur when the diagnostic affects the entire file, so we'll just highlight the first line instead xd
		let line_idx = finding.line.unwrap_or(1).saturating_sub(1);
		let msg = &finding.message;
		let identifier = finding.identifier.as_deref().unwrap_or("");
		let tip = finding.tip.as_deref().unwrap_or("");
		let ignorable = finding.ignorable.unwrap_or(true);
		let range = if let Some((start, end)) = line_ranges.get(line_idx as usize).copied() {
			Range {
				start: Position {
					line: line_idx,
					character: start,
				},
				end: Position {
					line: line_idx,
					character: end,
				},
			}
		}
		else {
			Range {
				start: Position {
					line: line_idx,
					character: 0,
				},
				end: Position {
					line: line_idx,
					character: 0,
				},
			}
		};

		let diag_code = if identifier.is_empty() {
			None
		}
		else {
			Some(NumberOrString::String(identifier.to_string()))
		};

		let has_tip = !tip.is_empty();
		let full_msg = if has_tip && ignorable {
			format!("{}{}{}{}", IGNORABLE_PREFIX, msg, TIP_PREFIX, tip)
		}
		else if has_tip {
			format!("{}{}{}", msg, TIP_PREFIX, tip)
		}
		else if ignorable {
			format!("{}{}", IGNORABLE_PREFIX, msg)
		}
		else {
			msg.to_string()
		};

		let info_url = if let Some(identifiers_docs) = &self.identifiers_documentation && let Some(docs_url) = identifiers_docs.gib_url(identifier) {
			Some(CodeDescription {
				href: docs_url,
			})
		}
		else {
			None
		};

		return Diagnostic {
			range: range,
			severity: Some(DiagnosticSeverity::ERROR),
			code: diag_code,
			source: Some(LANGUAGE_SERVER_ID.to_string()),
			message: full_msg,
			related_information: None,
			tags: None,
			code_description: info_url,
			data: Some(serde_json::json!({
				"original_message": msg,
				"ignorable": ignorable,
			})),
		};
	}

	fn parsem_warning(&self, stderr_lines: &[&str]) -> Option<String> {
		if stderr_lines.is_empty() {
			return None;
		}

		// This is for parsing `Result is incomplete because of severe errors`, which uses a bit of indentation and line breaks for formatting
		// We'll undo that and just let every consumer wrap it however they need
		let mut warning = String::new();
		let mut in_sentence = false;

		// The very first relevant character is a warning emoji, so we can just trash everything before that
		for line in stderr_lines.iter().skip_while(|l| !l.starts_with("⚠️")) {
			let trimmed = line.trim();
			if trimmed.is_empty() {
				continue;
			}

			// The warning "body" starts on an indented line and may be broken up over multiple lines, which are also indented
			// Because the line with the emoji is not indented, it never triggers this `if` and we can just combine all the following lines into a single "paragraph"
			if line.starts_with(|c: char| c.is_ascii_whitespace()) {
				if in_sentence {
					warning.push(' ');
				}
				else {
					warning.push('\n');
				}

				in_sentence = true;
			}
			else {
				// Subsequent lines without an indent will always have to start a new "paragraph" too
				if !warning.is_empty() {
					warning.push('\n');
				}

				in_sentence = false;
			}

			warning.push_str(trimmed);
		}

		if !warning.is_empty() {
			return Some(warning);
		}

		return None;
	}
}
