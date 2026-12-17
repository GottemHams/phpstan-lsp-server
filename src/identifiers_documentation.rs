use std::collections::HashSet;
use std::fs;
use std::fs::File;
use std::fs::{OpenOptions, TryLockError};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};
use tokio::task::AbortHandle;
use tower_lsp::lsp_types::Url;

use crate::file_utils;

const LIST_URL_BUILTIN: &str = "https://phpstan.org/errorsIdentifiers.json";
const CHECK_UPDATE_INTERVAL: Duration = Duration::from_mins(5);

struct IdentifiersDocumentationInner {
	identifiers: RwLock<HashSet<String>>,
	cache_file: PathBuf,
	cache_refresh: Duration,
	cache_mtime: RwLock<Option<SystemTime>>,
	http_client: reqwest::Client,
	update_worker_handle: RwLock<Option<AbortHandle>>,

	// This uses a simple `Mutex` because we don't need it in async operations, but we do need interior mutability
	periodic_update_handle: Mutex<Option<AbortHandle>>,
}

#[derive(Clone)]
pub(crate) struct IdentifiersDocumentation {
	inner: Arc<IdentifiersDocumentationInner>,
}

impl IdentifiersDocumentation {
	pub fn new(cache_directory: &str, refresh_hours: Option<u32>) -> Option<Self> {
		let cache_path = PathBuf::from(&cache_directory);
		if !cache_path.is_absolute() {
			eprintln!("[WARN] [identifiers_documentation] Failed to enable because the cache path is not absolute: {}", cache_directory);
			return None;
		}

		let http_client = reqwest::Client::builder()
			.connect_timeout(Duration::from_secs(10))
			.read_timeout(Duration::from_secs(10))
			.timeout(Duration::from_secs(30))
			.build()
			.inspect_err(|e| eprintln!("[ERROR] [identifiers_documentation] Failed to build the HTTP client: {}", e))
			.ok()?;

		let cache_file = cache_path.join("all.json");
		let cache_refresh = refresh_hours.unwrap_or(12).clamp(1, 168) as u64;
		let inner = IdentifiersDocumentationInner {
			identifiers: RwLock::new(HashSet::new()),
			cache_file: cache_file,
			cache_refresh: Duration::from_hours(cache_refresh),
			cache_mtime: RwLock::new(None),
			http_client: http_client,
			update_worker_handle: RwLock::new(None),
			periodic_update_handle: Mutex::new(None),
		};

		let this = Self {
			inner: Arc::new(inner),
		};

		eprintln!("[INFO] [identifiers_documentation] Enabled with cache path: {}", cache_directory);

		this.loadem_from_disk();
		this.updatem();
		this.startem_periodic_update();
		return Some(this);
	}

	/// **This instance and any clones should no longer be used after calling this method**
	pub fn disposem(&self) -> () {
		if let Some(handle) = &*self.inner.update_worker_handle.read().unwrap() {
			handle.abort();
		}

		if let Some(handle) = &*self.inner.periodic_update_handle.lock().unwrap() {
			handle.abort();
		}

		self.inner.identifiers.write().unwrap().clear();
		*self.inner.cache_mtime.write().unwrap() = None;
	}

	pub fn gib_url(&self, identifier: &str) -> Option<Url> {
		if identifier.is_empty() || !self.inner.identifiers.read().unwrap().contains(identifier) {
			return None;
		}

		// For now there's only one source for documentation, so let's just keep it very simple for now xd
		return Url::parse(&format!("https://phpstan.org/error-identifiers/{}", urlencoding::encode(identifier)))
			.inspect_err(|e| eprintln!("[ERROR] [identifiers_documentation] Failed to parse the resulting URL for identifier '{}': {}", identifier, e))
			.ok();
	}

	fn loadem_from_disk(&self) -> () {
		let cache_file = &self.inner.cache_file;
		let Some(metadata) = file_utils::checkem_valid(cache_file) else {
			return;
		};

		let cache_file_display = cache_file.display();
		let disk_contents = fs::read_to_string(cache_file)
			.inspect_err(|e| eprintln!("[ERROR] [identifiers_documentation] Failed to read the cache from disk: {}\n{}", cache_file_display, e))
			.ok();

		let Some(disk_contents) = disk_contents else {
			return;
		};

		let identifiers = serde_json::from_str(&disk_contents)
			.inspect_err(|e| eprintln!("[ERROR] [identifiers_documentation] Failed to parse the cache from disk: {}\n{}", cache_file_display, e))
			.ok();

		if let Some(identifiers) = identifiers {
			*self.inner.identifiers.write().unwrap() = identifiers;
			*self.inner.cache_mtime.write().unwrap() = metadata.modified().ok();
		}
	}

	fn startem_periodic_update(&self) -> () {
		let mut handle = self.inner.periodic_update_handle.lock().unwrap();
		if let Some(handle) = &*handle {
			handle.abort();
		}

		let this = self.clone();
		handle.replace(tokio::spawn(async move {
			// The first tick completes immediately, but we actually only want to run on the actual **next** tick to avoid a race with `new()`
			let mut interval = tokio::time::interval(CHECK_UPDATE_INTERVAL);
			interval.tick().await;
			loop {
				interval.tick().await;
				this.updatem();
			}
		}).abort_handle());
	}

	fn updatem(&self) -> () {
		let mut handle = self.inner.update_worker_handle.write().unwrap();
		if let Some(handle) = &*handle {
			handle.abort();
		}

		let this = self.clone();
		handle.replace(tokio::spawn(async move {
			let cache_file = &this.inner.cache_file;
			if let Some(mtime) = file_utils::gib_mtime_under(cache_file, this.inner.cache_refresh) {
				// Cache is fresh but it could've been updated by another LSP server process instead of us, so we may still need to reload from disk
				if this.inner.cache_mtime.read().unwrap().is_none_or(|cache_mtime| mtime > cache_mtime) {
					this.loadem_from_disk();
				}

				return;
			}

			// Can't really fail tho lel
			let Some(cache_dir) = cache_file.parent() else {
				return;
			};

			if let Err(e) = fs::create_dir_all(cache_dir) {
				eprintln!("[ERROR] [identifiers_documentation] Failed to create cache directory: {}\n{}", cache_dir.display(), e);
				return;
			}

			// We don't need a unique temp file name because only 1 process can get a lock anyway
			// We also still use a separate lock file instead of fucking with the temp file itself, as we need to keep the lock until the very end of the function instead of dropping it on the rename
			let tmp_file = cache_file.with_added_extension("tmp");
			let Some(_lock_fh) = this.lockem_cache() else {
				return;
			};

			let Some(identifiers) = this.downloadem_list(LIST_URL_BUILTIN).await else {
				return;
			};

			if identifiers.is_empty() {
				eprintln!("[ERROR] [identifiers_documentation] Fetched identifiers list is empty");
				return;
			}

			let identifiers_json = serde_json::to_string(&identifiers)
				.inspect_err(|e| eprintln!("[ERROR] [identifiers_documentation] Failed to serialise the cache to JSON: {}", e))
				.ok();

			let Some(identifiers_json) = identifiers_json else {
				return;
			};

			let tmp_file_display = tmp_file.display();
			if let Err(e) = fs::write(&tmp_file, &identifiers_json) {
				eprintln!("[ERROR] [identifiers_documentation] Failed to write the cache to disk: {}\n{}", tmp_file_display, e);
				return;
			}

			let cache_file_display = cache_file.display();
			if let Err(e) = fs::rename(&tmp_file, cache_file) {
				eprintln!("[ERROR] [identifiers_documentation] Failed to move the cache to its final location: {}\n{}", cache_file_display, e);
				return;
			}

			let Some(metadata) = file_utils::checkem_valid(cache_file) else {
				eprintln!("[ERROR] [identifiers_documentation] Failed to stat the new cache after writing: {}", cache_file_display);
				return;
			};

			*this.inner.identifiers.write().unwrap() = identifiers;
			*this.inner.cache_mtime.write().unwrap() = metadata.modified().ok();
		}).abort_handle());
	}

	fn lockem_cache(&self) -> Option<File> {
		let lock_file = self.inner.cache_file.with_added_extension("lock");
		let lock_file_display = lock_file.display();

		// Can't use `File::create()` because it truncates the file before we can check the lock, possibly triggering an error unnecessarily
		let lock_fh = OpenOptions::new()
			.write(true)
			.create(true)
			.truncate(false)
			.open(&lock_file)
			.inspect_err(|e| eprintln!("[ERROR] [identifiers_documentation] Failed to create/open cache lock file: {}\n{}", lock_file_display, e))
			.ok()?;

		return match lock_fh.try_lock() {
			Ok(_) => Some(lock_fh),

			Err(TryLockError::WouldBlock) => None,

			Err(TryLockError::Error(e)) => {
				// This usually indicates an I/O problem, so might be useful to know about
				eprintln!("[ERROR] [identifiers_documentation] Failed to acquire cache lock: {}\n{}", lock_file_display, e);
				None
			}
		};
	}

	async fn downloadem_list(&self, url: &str) -> Option<HashSet<String>> {
		let response = self.inner.http_client.get(url).send().await
			.inspect_err(|e| eprintln!("[ERROR] [identifiers_documentation] Failed to fetch: {}\n{}", url, e))
			.ok()?;

		response.error_for_status_ref()
			.inspect_err(|e| eprintln!("[ERROR] [identifiers_documentation] Failed to fetch: {}\n{}", url, e))
			.ok()?;

		let body: serde_json::Map<String, serde_json::Value> = response.json().await
			.inspect_err(|e| eprintln!("[ERROR] [identifiers_documentation] Failed to parse JSON from: {}\n{}", url, e))
			.ok()?;

		eprintln!("[INFO] [identifiers_documentation] Fetched {} identifiers from: {}", body.len(), url);
		return Some(body.keys().cloned().collect());
	}
}
