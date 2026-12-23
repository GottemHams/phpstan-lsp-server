# phpstan-lsp-server

This is a language server around PHPStan's regular CLI, enabling any LSP-compatible editor to integrate PHPStan using a standard protocol instead of editor-specific conventions like "linters".

## Features

* Report errors from PHPStan as diagnostics, with scans running **only on save**. Any edits are tracked and the diagnostics are updated accordingly, but no actual scans are triggered until the next save.
* Can include the relevant documentation link for known error identifiers, which is **opt-in** because it requires some config from the editor.
* Code actions to easily suppress diagnostics by inserting `@phpstan-ignore` comments, or extending existing ones. Ignores that are added but **not saved** during a scan will remain in effect, rather than reactivating the diagnostics afterwards. Note that any PHPStan rule can forbid being ignored and we'll honour that.
* Runs at most 4 scans concurrently, since PHPStan can be pretty heavy. Other scans wait in a queue, and saving again while a scan is queued or running moves the new scan to the back.
* Configurable timeout, configuration file, PHP memory limit and PHPStan level (which takes precedence over what's in `phpstan.neon`).

### Limitations

There are some distinct limitations **by design**, as the focus is integrating PHPStan in an efficient way and not the PHP language as a whole. These may not even affect your workflow at all.

1. Because PHPStan itself [discourages global installs of the tool](https://phpstan.org/user-guide/getting-started#installation), there's only very minimal support for that. The server assumes that PHPStan is either installed within a project itself as `vendor/bin/phpstan` (and/or `.bat` for Windows), or is otherwise accessible as plain `phpstan` (**no `.bat` here**) via its `$PATH`.
2. This also means that setting a specific config file is not recommended. Normally, every project has its own `phpstan.neon`, which PHPStan autodiscovers. Global installs should really only be temporary measures for projects that don't yet have an install of their own.
3. Composer allows setting custom paths for the `vendor` and `vendor/bin` directories, but we still only look for `$project_root/vendor/bin` **specifically**. There are many ways to influence the paths via Composer, such as merging the `config` section with the [merge plugin](https://github.com/wikimedia/composer-merge-plugin/pull/279). This makes detection too error-prone, and I doubt anyone actually changes these paths in the first place.
4. I'm not about to write a full PHP(Doc) parser so it just uses a regex to match existing `@phpstan-ignore` comments, on the **previous line only** (relative to a diagnostic). It also has a very rudimentary parser that only splits the error identifiers inside a comment.
5. There's only minimal support for `@phpstan-ignore-next-line` comments too, as PHPStan is [deprecating ignores without identifiers altogether](https://phpstan.org/blog/using-rule-error-builder#error-identifiers). We only look for these comments to deactivate all diagnostics on a line, and support **no code actions** for inserting them. `@phpstan-ignore-line` is not supported **in any way**, as it's only meant for inline use. `@phpstan-ignore some.identifier` actually works both with the next line and inline, but the server still only supports **next line** for that.
6. Since PHPStan doesn't report column numbers, we'll only omit leading/trailing whitespace and report the entire remainder of the line from there.
7. Editing code "under" a diagnostic will immediately clear/invalidate it, as the original error may no longer be present and continuing to track it requires actual knowledge of the code. There may even be new/different diagnostics after the edit, so keeping stale diagnostics around would prolly only be confusing.

## Installation

Download the appropriate [release](https://github.com/GottemHams/phpstan-lsp-server/releases) for your platform (Linux/macOS/Windows, x64/arm64) and point the editor at the binary one way or another. Note that it uses a push-based model instead of the newer pull-based model, for better performance and compatibility.

## Config

As the actual config structure differs between editors, imma just list the available key-value pairs for the relevant sections. ;]];;];];]

### Initialisation options

All settings are optional, with any applicable defaults mentioned inline.

```jsonc
{
	// We'll store (publicly) known error identifiers under this directory, so diagnostics can include a direct link to the relevant docs
	// Any path components that don't exist will automatically be created
	// This is an explicit opt-in because the server has no knowledge of its environment and where it's "allowed" to put shit
	"identifiers_cache_path": "/some/path/to/cache/dir",

	// How often the cache should be refreshed, in hours
	// Valid range is 1 - 168 (inclusive), with the default being 12
	"identifiers_cache_refresh": 24,
}
```

### Workspace settings

This corresponds to the `workspace/didChangeConfiguration` notification. All settings are optional, with any applicable defaults mentioned inline.

```jsonc
{
	"config_file": "/some/path/to/phpstan.neon",
	"level": 10,
	"memory_limit": "512M",
	
	// Forcefully terminate a scan if it hasn't finished in time, in seconds
	// This does **not** include the time spent waiting for an available scan slot, only the actual PHPStan run
	// The default is 60
	"timeout": 30,
}
```

## Development setup

There are some [Cargo aliases](./.cargo/config.toml) to simplify linting and building, but they **must be run from the root** of the repo. Tab completion also works for these, but note that your shell might have cached previous completions if you ran `cargo` before `cd`'ing to the repo root. For (at least) Bash you can run `complete -r cargo` to clear the cache, and other shells should have similar commands.

You may wanna use release builds for better optimisations (`cargo pls-build-release`). Then point your editor at the `phpstan-lsp-server` binary under `target/release` or `target/debug`, depending on build type.
