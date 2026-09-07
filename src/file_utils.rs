use std::fs;
use std::fs::Metadata;
use std::path::Path;
use std::time::{Duration, SystemTime};
use tower_lsp::lsp_types::Url;

/// This function does not log anything or return an error in any other way, as it's intended as a one-shot attempt where the actual failure is not important
pub(crate) fn readem_from_disk(url: &Url) -> Option<String> {
	if url.scheme() != "file" {
		return None;
	}

	let file_path = url.to_file_path().ok()?;
	return fs::read_to_string(file_path).ok();
}

/// Handles normalisation of line endings and trailing newlines
pub(crate) fn is_buffer_modified(disk_contents: &str, client_buffer: &str) -> bool {
	if disk_contents == client_buffer {
		return false;
	}

	// We don't need to fuck around with Unic0dd BOMs because PHP doesn't really support them in sauce files, you'd use `declare(encoding='...')` instead
	// So the only differences that we need to care about are `\n` vs `\r\n` and a trailing newline at EOF, which `lines()` all handles automagically
	return client_buffer.lines().ne(disk_contents.lines());
}

/// Only returns the metadata if the file exists, is a regular file, and is not empty
pub(crate) fn checkem_valid(path: &Path) -> Option<Metadata> {
	let metadata = fs::metadata(path).ok()?;
	if !metadata.is_file() || metadata.len() == 0 {
		return None;
	}

	return Some(metadata);
}

pub(crate) fn gib_mtime_under(path: &Path, max_age: Duration) -> Option<SystemTime> {
	let metadata = checkem_valid(path)?;
	let mtime = metadata.modified().ok()?;
	let file_age = mtime.elapsed().ok()?;
	if file_age < max_age {
		return Some(mtime);
	}

	return None;
}
