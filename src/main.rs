#![allow(clippy::bind_instead_of_map)]
#![allow(clippy::needless_return)]
#![allow(clippy::redundant_field_names)]
#![allow(clippy::unused_unit)]

mod code_actions;
mod document_sync;
mod document;
mod file_utils;
mod identifiers_documentation;
mod ignore_matcher;
mod phpstan;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{stdin, stdout};
use tower_lsp::{Client, LanguageServer, LspService, Server};
use tower_lsp::jsonrpc::Result as LspResult;
use tower_lsp::lsp_types::*;

use document::Document;
use ignore_matcher::IgnoreMatcher;
use phpstan::Runner as PhpstanRunner;

const PACKAGE_NAME: &str = env!("CARGO_PKG_NAME");
const VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const LANGUAGE_SERVER_ID: &str = "phpstan";
const DEBOUNCE_MS: Duration = Duration::from_millis(300);
const POPUP_THROTTLE_SEC: Duration = Duration::from_secs(5);

struct PhpstanLanguageServerInner {
	client: Client,

	// This uses an inner `Arc` so we can clone a document out of the `HashMap` lock for free, as we do need the document for some longer running operations (that shouldn't block other documents)
	documents: RwLock<HashMap<Url, Arc<RwLock<Document>>>>,

	phpstan_runner: RwLock<PhpstanRunner>,
	ignore_matcher: IgnoreMatcher,
	last_popup_time: RwLock<Option<Instant>>,
}

#[derive(Clone)]
pub(crate) struct PhpstanLanguageServer {
	inner: Arc<PhpstanLanguageServerInner>,
}

impl PhpstanLanguageServer {
	fn new(client: Client) -> Self {
		let inner = PhpstanLanguageServerInner {
			client: client,
			documents: RwLock::new(HashMap::new()),
			phpstan_runner: RwLock::new(PhpstanRunner::new()),
			ignore_matcher: IgnoreMatcher::new(),
			last_popup_time: RwLock::new(None),
		};

		return Self {
			inner: Arc::new(inner),
		};
	}

	fn gib_document(&self, url: &Url) -> Option<Arc<RwLock<Document>>> {
		// Lock poisoning really shouldn't happen, so in that case we'll just shit ourselves =]]
		return self.inner.documents.read().unwrap().get(url).cloned();
	}

	fn schedulem_phpstan(&self, url: &Url) -> () {
		let Some(doc_arc) = self.gib_document(url) else {
			return;
		};

		let mut doc = doc_arc.write().unwrap();
		let this = self.clone();
		let current_url = url.clone();
		let current_version = doc.content.version;
		doc.spawnem_phpstan_task(async move {
			// Even though we only respond to save(-like) events, we'll still add a little delay to avoid spawning multiple times on very quick save -> change -> save sequences
			tokio::time::sleep(DEBOUNCE_MS).await;

			let phpstan = this.inner.phpstan_runner.read().unwrap().runnem(&current_url);
			let (diagnostics, show_msg, msg_type) = match phpstan.executem().await {
				// The warning is already printed as part of parsing the output, so we only need to show it to the client
				// Actual errors we'll still need to log ourselves, since they can originate from anywhere within the run and we wanna avoid double-printing (while still needing it for the client)
				Ok((diagnostics, warning)) => (Some(diagnostics), warning, MessageType::WARNING),

				Err(e) => {
					eprintln!("[ERROR] {}", e);
					(None, Some(e), MessageType::ERROR)
				},
			};

			let failed_version = {
				let Some(doc_arc) = this.gib_document(&current_url) else {
					// We don't clear diagnostics here because the URL is not even present in the map anymore, so the document would've been closed already
					return;
				};

				let mut doc = doc_arc.write().unwrap();
				let Ok(gucci) = doc.finishem_phpstan_run(current_version, diagnostics, &this.inner.ignore_matcher) else {
					// It's really fucking invalid, so nope.avi
					return;
				};

				if gucci {
					None
				}
				else {
					// Note that we use the current version here, as the diagnostics are now in sync with the document
					Some(doc.content.version)
				}
			};

			if failed_version.is_some() {
				// We'll clear diagnostics on every failure, because the run **did** fail and showing potentially stale diagnostics would be misleading
				this.clearem_diagnostics(&current_url, failed_version).await;
			}
			else {
				// Fresh diagnostics are also debounced, so even changes made **right** as PHPStan finishes won't cause successive publishes
				this.schedulem_publish_diagnostics(&current_url);
			}

			let Some(show_msg) = show_msg else {
				return;
			};

			{
				let mut last_popup_time = this.inner.last_popup_time.write().unwrap();
				if let Some(last_time) = *last_popup_time && last_time.elapsed() < POPUP_THROTTLE_SEC {
					return;
				}

				*last_popup_time = Some(Instant::now());
			}

			// Apparently the message should be in Markdown format, so we'll have to duplicate all line breaks to actually start new lines (paragraphs really) xd
			// It doesn't seem like we need to process/escape any other message contents, at least for now
			// Also, including the URL instead of a plain path makes it possible to click that shit and jump to el file
			// And finally: let's limit this to 3 lines imo tbh, which should be enough to at least show **some** useful info
			let msg_lines: Vec<&str> = show_msg.lines().take(3).collect();
			let client_msg = format!("{}\n\n{}", current_url, msg_lines.join("\n").replace("\n", "\n\n"));
			this.inner.client.show_message(msg_type, client_msg).await;
		});
	}

	fn schedulem_publish_diagnostics(&self, url: &Url) -> () {
		let Some(doc_arc) = self.gib_document(url) else {
			return;
		};

		let mut doc = doc_arc.write().unwrap();
		let this = self.clone();
		let current_url = url.clone();
		doc.spawnem_publish_task(async move {
			tokio::time::sleep(DEBOUNCE_MS).await;

			let (diagnostics, version) = {
				// There's no version check here either, we simply fetch the current document and publish whatever diagnostics are currently present
				let Some(doc_arc) = this.gib_document(&current_url) else {
					return;
				};

				let doc = doc_arc.read().unwrap();
				let Some(results) = &doc.results else {
					return;
				};

				let diagnostics = results.iter()
					.filter(|tracked_diag| tracked_diag.active)
					.map(|tracked_diag| tracked_diag.diagnostic.clone())
					.collect();

				(diagnostics, Some(doc.content.version))
			};

			this.inner.client.publish_diagnostics(current_url, diagnostics, version).await;
		});
	}

	async fn clearem_diagnostics(&self, url: &Url, version: Option<i32>) -> () {
		self.inner.client.publish_diagnostics(url.clone(), vec![], version).await;
	}

	async fn closem_document(&self, url: &Url) -> () {
		if let Some(doc_arc) = self.inner.documents.write().unwrap().remove(url) {
			doc_arc.read().unwrap().abortem_tasks();
		}

		self.clearem_diagnostics(url, None).await;
	}
}

#[tower_lsp::async_trait]
impl LanguageServer for PhpstanLanguageServer {
	async fn initialize(&self, params: InitializeParams) -> LspResult<InitializeResult> {
		eprintln!("[INFO] Initialising {} {}", PACKAGE_NAME, VERSION);

		let workspace_root = params.root_uri.and_then(|uri| uri.to_file_path().ok());
		let init_settings = params.initialization_options;
		self.inner.phpstan_runner.write().unwrap().initialisem(workspace_root.as_ref(), init_settings.as_ref());

		return Ok(InitializeResult {
			server_info: Some(ServerInfo {
				name: "PHPStan".to_string(),
				version: Some(VERSION.to_string()),
			}),
			capabilities: ServerCapabilities {
				text_document_sync: Some(TextDocumentSyncCapability::Options(
					TextDocumentSyncOptions {
						open_close: Some(true),
						change: Some(TextDocumentSyncKind::INCREMENTAL),
						save: Some(TextDocumentSyncSaveOptions::Supported(true)),
						..Default::default()
					},
				)),
				code_action_provider: Some(CodeActionProviderCapability::Options(
					CodeActionOptions {
						code_action_kinds: Some(vec![
							CodeActionKind::new(code_actions::PHPSTAN_IGNORE_ACTION_KIND),
						]),
						..Default::default()
					},
				)),
				execute_command_provider: Some(ExecuteCommandOptions {
					commands: vec![
						code_actions::PHPSTAN_IGNORE_ACTION_KIND.to_string(),
					],
					..Default::default()
				}),
				..Default::default()
			},
		});
	}

	async fn initialized(&self, _params: InitializedParams) -> () {
		eprintln!("[INFO] Initialisation complete");
	}

	async fn shutdown(&self) -> LspResult<()> {
		// All this cleanup is prolly not really necessary but let's bnice =]
		let mut docs = self.inner.documents.write().unwrap();
		for doc_arc in docs.values() {
			doc_arc.read().unwrap().abortem_tasks();
		}

		docs.clear();
		self.inner.phpstan_runner.write().unwrap().disposem();

		eprintln!("[INFO] Shutdown complete");
		return Ok(());
	}

	async fn did_change_configuration(&self, params: DidChangeConfigurationParams) -> () {
		eprintln!("[INFO] Configuration change detected");

		let settings = params.settings.get(LANGUAGE_SERVER_ID);
		self.inner.phpstan_runner.write().unwrap().settem_run_settings(settings);
	}

	async fn did_open(&self, params: DidOpenTextDocumentParams) -> () {
		let text_document = params.text_document;
		let uri = text_document.uri;
		let client_buffer = text_document.text;

		// Note that we use the client's buffer instead of the on-disk contents, as the `Document` tracks the current editor state
		let new_doc = Document::new(&client_buffer, text_document.version);
		let prev_doc_arc = self.inner.documents.write().unwrap().insert(uri.clone(), Arc::new(RwLock::new(new_doc)));
		if let Some(prev_doc_arc) = prev_doc_arc {
			// Shouldn't really be possible because `did_close()` should already have removed the entry, but we may not **necessarily** run in that exact order
			prev_doc_arc.read().unwrap().abortem_tasks();
		}

		// We can only generate initial diagnostics for dirty buffers if the on-disk contents are (basically) the same as what the client just passed to us
		if let Some(disk_contents) = file_utils::readem_from_disk(&uri) && !file_utils::is_buffer_modified(&disk_contents, &client_buffer) {
			self.schedulem_phpstan(&uri);
		}
	}

	async fn did_change(&self, params: DidChangeTextDocumentParams) -> () {
		let text_document = params.text_document;
		let uri = text_document.uri;
		let needs_republish = {
			let Some(doc_arc) = self.gib_document(&uri) else {
				return;
			};

			doc_arc.write().unwrap().applyem_content_changes(text_document.version, &params.content_changes)
		};

		if needs_republish {
			self.schedulem_publish_diagnostics(&uri);
		}
	}

	async fn did_save(&self, params: DidSaveTextDocumentParams) -> () {
		let uri = params.text_document.uri;
		let Some(doc_arc) = self.gib_document(&uri) else {
			return;
		};

		// We'll re-read from disk on every save, to ensure that the tracked contents remain in sync with what PHPStan is actually going to see
		// This doesn't contradict "the document tracks the current editor state", because the editor should have the exact same contents at this point (what the fuck else was just saved¿¿???÷??)
		let Some(disk_contents) = file_utils::readem_from_disk(&uri) else {
			return;
		};

		doc_arc.write().unwrap().settem_text(&disk_contents);
		self.schedulem_phpstan(&uri);
	}

	async fn did_close(&self, params: DidCloseTextDocumentParams) -> () {
		self.closem_document(&params.text_document.uri).await;
	}

	async fn code_action(&self, params: CodeActionParams) -> LspResult<Option<CodeActionResponse>> {
		let uri = params.text_document.uri;
		let actions = {
			let Some(doc_arc) = self.gib_document(&uri) else {
				return Ok(None);
			};

			let doc = doc_arc.read().unwrap();
			code_actions::gib_actions(&uri, &doc, &params.range, &self.inner.ignore_matcher)
		};

		return Ok(Some(actions));
	}

	async fn execute_command(&self, params: ExecuteCommandParams) -> LspResult<Option<serde_json::Value>> {
		let Some((url, diag_id)) = code_actions::parsem_command(&params.command, &params.arguments) else {
			return Err(tower_lsp::jsonrpc::Error::invalid_params("Invalid command or arguments"));
		};

		let edit = {
			let Some(doc_arc) = self.gib_document(&url) else {
				return Err(tower_lsp::jsonrpc::Error::invalid_params("No document found for the given URL"));
			};

			let doc = doc_arc.read().unwrap();
			code_actions::gib_workspace_edit(&url, &doc, &diag_id, &self.inner.ignore_matcher)
				.map_err(tower_lsp::jsonrpc::Error::invalid_params)?
		};

		// This can prolly only fail for documents that get changed **right** in the middle of all this, resulting in the document version increasing and the client (rightfully) rejecting the edit
		if !self.inner.client.apply_edit(edit).await?.applied {
			return Ok(None);
		}

		// It's theoretically possible for `did_change()` to invalidate the diagnostic while the client edit is running, so we have to ensure we actually deactivated it here before republishing
		let needs_republish = {
			let Some(doc_arc) = self.gib_document(&url) else {
				return Err(tower_lsp::jsonrpc::Error::internal_error());
			};

			let mut doc = doc_arc.write().unwrap();
			code_actions::executem_ignore_command(&mut doc, &diag_id)
		};

		if needs_republish {
			self.schedulem_publish_diagnostics(&url);
		}

		return Ok(None);
	}
}

#[tokio::main]
async fn main() -> () {
	let (service, socket) = LspService::new(PhpstanLanguageServer::new);
	Server::new(stdin(), stdout(), socket).serve(service).await;
}
