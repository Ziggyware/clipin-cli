# clipin

A fast, single-binary clipboard-input utility for Windows, macOS, and Linux — copy files onto the clipboard as LLM-ready fenced bundles, plain text, Base64, HTML data URIs, raw images, or Explorer file-drops.

Rust port of the original `clipin.ps1` PowerShell utility, trading ~300–500 ms interpreter startup for a native executable that starts in single-digit milliseconds. The CLI surface and clipboard formats heavily mirror the PowerShell original, optimized for developer workflows.

```text
clipin <path(s)> [flags]
```

## Why

The PowerShell version paid a fixed interpreter tax on every invocation and required STA-thread re-entry for COM clipboard access. This port keeps identical behavior while removing both costs — no runtime, no re-launch, one ~3 MB executable callable from any shell (PowerShell, cmd, Windows Terminal, WSL interop).

## Install

### Build from source

Requires the Rust toolchain ([rustup.rs](https://rustup.rs/)). On Windows, use the MSVC target (the default). On macOS and Linux, `cargo build --release` works as-is.

```powershell
git clone [https://github.com/ziggyware/clipin-cli.git](https://github.com/ziggyware/clipin-cli.git)
cd clipin-cli
cargo build --release
```

The compiled binary lands at `target\release\clipin.exe`.

### Put it on your PATH

Copy the binary to any directory already on your system or user `PATH`. For example, placing it in a global Windows directory (requires Administrator):

```powershell
Copy-Item .\target\release\clipin.exe C:\Windows\System32\ -Force
```

Alternatively, place it in a user-level binary folder (e.g., `C:\Users\<Name>\bin`) and ensure that folder is in your Environment Variables. Once on your PATH, `clipin` works from any directory in any shell. To confirm which binary resolves:

```powershell
Get-Command clipin -All | Format-Table CommandType, Name, Source -Auto
```

## Usage

### Flags

| Flag | Alias | Effect |
|------|-------|--------|
| `--h` | `--help` | Show help |
| `--t` | `--trace` | Emit debug trace to stderr |
| `--a` | `--append` | Prepend existing clipboard content to the new payload |
| `--i` | `--image` | Force image mode regardless of extension |
| `--b` | `--b64` | Encode image as a Base64 text string |
| `--d` | `--data` | Encode image as an HTML Base64 data URI |
| `--f` | `--file` / `--files` | Copy as an Explorer file-drop (paste into a folder) |
| `--l` | `--llm` / `--tx` | Bundle file(s) with fenced-block markers **(DEFAULT)** |
| `--names` | | Copy only file names (one per line, text only) |
| `--summary` | | LLM bundle truncated to the first 128 bytes of each file, prefixed with a notice |
| `--raw`| | Use legacy raw text mode (disables LLM bundle format) |
| `--r` | `--recursive` | Recurse into directories |
| `-e=..`| `--ext=..` | Filter by multiple extensions (comma-separated, e.g., `-e=rs,toml`) |
| `--fence:<chars>` | | Fence marker sequence (default: three backticks) |
| `--fmt:<ext>` | | Image format hint (`png` \| `jpg` \| `bmp` \| `gif` \| `tif`) |
| `--print` | `--stdout` | Print the bundle to stdout instead of the clipboard |
| `-o=<file>` | `--output=<file>` | Write the bundle to a file instead of the clipboard |
| `--dry-run` | `--list` / `--preview` | Show what would be copied (files, size, tokens, omissions) without touching the clipboard |
| `--count` / `--size` | | Print only the resolved file count, or total bytes |
| `--verbose` | `-v` | Per-file included/omitted detail |
| `--quiet` | `-q` | Suppress status messages (errors still print) |
| `--verify` | | Read the clipboard back after writing and confirm it matches |
| `--info` | | Show current clipboard contents summary and exit |
| `--clear` | | Empty the clipboard and exit |
| `--version` | `-V` | Print the version and exit |
| `--no-hdrop` | `--text-only` | Write text only; skip the Explorer file-drop (`CF_HDROP`) |
| `--include-lockfiles` | `--include-generated`, `--force` | Include lockfiles and generated files discovered by recursion |
| `--exclude-lockfiles` | `--exclude-generated` | Drop lockfiles and generated files even when named explicitly |
| `--exclude=<glob>` | | Exclude a path or glob (repeatable; same as `!<glob>`) |
| `--no-gitignore` | | Include files that `.gitignore` would skip |
| `--no-hidden` | | Skip dotfiles and dot-directories (below the search root) |
| `--max-depth=<n>` | | Limit recursion depth |
| `--max-files=<n>` | | Copy at most `n` files |
| `--max-bytes=<size>` | | Stop adding files once the bundle reaches `<size>` (`512K`, `2M`, …) |
| `--min-size=<size>` / `--max-size=<size>` | | Filter files by size |
| `--skip-binary` | | Omit binary files from the bundle instead of Base64-encoding them |
| `--sort=name\|size\|mtime` | | Order files (default: name) |
| `--reverse` | | Reverse file order |
| `--no-dedupe` | | Keep identical files instead of listing them as duplicates |
| `--symbols` | | Output only each file's declarations (detail `sigs`), with no file contents. Declarations inside function bodies are left out; `#[cfg(...)]` and `#[test]` variants are tagged, e.g. `[cfg(windows)]` |
| `--symbols=<level>` / `--symbol-detail=<level>` | | Detail: `names` (name and line), `sigs` (signature and line, default), `full` (adds doc summary and line span) |
| `--symbol-max=<n>` | | Max symbols per file (default 200) |
| `--symbol-kinds=<k,...>` | | Only these kinds, e.g. `fn,struct`; `def` and `func` count as `fn` |
| `--full-paths` | `--absolute` | Use absolute paths in bundle headers |
| `--normalize` | `--normalize-eol` | Convert CRLF to LF inside bundled text |

### Modes

`clipin` selects a mode from the flags and the number of resolved paths. **LLM Bundle** is the default output format unless overridden.

- **LLM bundle** (Default, or `--l`) — concatenates every file into fenced blocks tagged by extension; images are embedded as Base64. Built for pasting a whole set of sources contextually into a chat model.
- **Raw Text** (`--raw`) — writes the `path`, fence, file contents, and closing fence to the clipboard as plain Unicode text without bundle formatting.
- **File-drop** (`--f`) — places the files on the clipboard so they paste into Explorer as if copied directly from a folder.
- **File names** (`--names`) — copies only the resolved files' names (basename only, one per line) as plain text; no `CF_HDROP`, so it pastes as text rather than files. Composes with `-r` and `-e=..`; honors `--append` by prepending the previous clipboard text.
- **Summary** (`--summary`) — like the LLM bundle, but each file contributes only its first 128 bytes (images: first 128 raw bytes, Base64-encoded and truncated). The clipboard text begins with `This is only the first 128 bytes of the file contents`, followed by the fenced blocks; the files are also placed on the clipboard as an Explorer file-drop (`CF_HDROP`).
- **Image Base64** (`--b`) — a single image as a raw Base64 string.
- **Image data URI** (`--d`) — a single image as `data:<mime>;base64,…` for direct HTML embedding.
- **Raw image** (a single image, no encoding flag) — the decoded bitmap itself, pasteable into image editors.

### Examples

```powershell
clipin src\ -r -e=rs,toml      # Recursively bundle all Rust and TOML files for an LLM
clipin notes.md                # Place notes.md on the clipboard as an LLM fenced block
clipin config.json --raw       # Place config.json on the clipboard as raw text
clipin report.pdf spec.docx -f # Two files -> Explorer file-drop
clipin a.txt b.txt --names     # Copy only "a.txt\nb.txt" to the clipboard
clipin logo.png --b64          # Image as a Base64 string
clipin logo.png --data         # Image as an HTML data URI
clipin diagram.png             # Raw image onto the clipboard
clipin Cargo.lock              # Lockfile copied even if .gitignore lists it
clipin . -r --dry-run          # Preview a recursive bundle without touching the clipboard
clipin . -r -o=bundle.md       # Write the bundle to a file
clipin src -r --max-bytes=512K --sort=size  # Cap the bundle size, smallest files first
clipin src -r --symbols=full -o=symbols.md  # Declarations only, with doc lines and spans
```

### Piped input

Text piped on stdin is placed directly on the clipboard; `--append` prepends whatever was already there. Stdin is read only when no file arguments are given, so unrelated piped text cannot replace the files you name. Use `--paths` to read file paths from stdin instead.

```powershell
git log --oneline -20 | clipin
Get-Content changelog.txt | clipin --append
```

## Behavior notes

- **Names.** Files inside the current folder are named relative to it. Files outside it are named relative to the folder you pointed at, so `clipin ..\proj\* -r` gives `src/main.rs`, not `main.rs`.
- **Extension Filtering.** The `-e=` flag supports comma-separated lists and automatically strips leading dots (e.g., `-e=.rs,toml` and `-e=rs,toml` are identical). It applies to both literal files and recursive directory walks.
- **Multi-file auto-promotion.** If you opt *out* of LLM mode (e.g., using `--raw`) but pass multiple file paths without `--append`, `clipin` will automatically promote the operation to an Explorer file-drop to prevent data loss or mangling.
- **Append semantics.** `--append` *prepends* existing clipboard content ahead of the new payload — deliberately preserving the original PowerShell script's ordering logic.
- **Encoding.** Text is decoded from its real encoding (BOM-aware UTF-8/UTF-16/UTF-32, strict UTF-8, then Windows-1252) and stored on the clipboard as `CF_UNICODETEXT` (UTF-16LE). Piped stdin is decoded the same way.
- **PDF / binary.** PDFs and other binary files are never decoded as text: in the LLM bundle and `--raw` they are embedded as Base64 (plus the `CF_HDROP` file-drop), `--b64`/`--data` work on them (`application/pdf`), and with no encoding flag they copy as a file-drop.
- **Lockfiles and generated files.** `Cargo.lock`, `package-lock.json`, `yarn.lock`, `pnpm-lock.yaml`, `go.sum`, `uv.lock`, minified JS/CSS and source maps are collapsed in multi-file bundles, but a file you name explicitly is always included, even if `.gitignore` lists it:

  ```powershell
  clipin Cargo.lock                 # copied
  clipin Cargo.toml Cargo.lock      # both copied
  clipin . -r                       # Cargo.lock listed under "omitted"
  clipin . -r --include-lockfiles   # Cargo.lock included
  ```

  When lockfiles are collapsed, clipin prints a note pointing to `--include-lockfiles`.
- **Dry runs and previews.** `--dry-run` reports the file list, byte size, estimated tokens and omissions, then shows the start of the bundle. Nothing is written to the clipboard, and the existing clipboard contents are left alone.
- **Friendlier empty results.** When nothing matches, clipin explains the likely cause (extension filter, `.gitignore`, lockfile collapsing, size limits).
- **Unknown flags** produce a warning instead of being silently ignored.
- **LLM bundle format.** Bundles start with a manifest (files included/omitted, bytes, estimated tokens, per-file language/lines/bytes/token estimate/sha256),  identical files are deduped, lockfiles/minified/generated files collapse into the omitted list, and every omission is listed with its reason in a footer. Flags: `--lines` (line numbers), `--max-tokens=<n>` (token budget), `--no-manifest`.
- **OneDrive.** Files On-Demand placeholders (cloud-only files) are hydrated/downloaded before reading, `%OneDrive%`-style variables and `~` in paths are expanded, and a download failure names OneDrive instead of failing silently.

## Compatibility

Builds and runs on Windows, macOS, and Linux.

- **Windows:** full feature set. Clipboard access uses the Win32 API (`CF_UNICODETEXT` / `CF_HDROP`), so file-drops, file bundles, and raw images all work. Raw images shell out to PowerShell's `System.Windows.Forms.Clipboard`.
- **macOS:** text clipboard only, via `pbcopy` / `pbpaste`.
- **Linux:** text clipboard only, via `wl-copy` / `wl-paste` (Wayland) or `xclip` / `xsel` (X11). Install one of them.

On macOS and Linux, file-drops and raw images are not available. Use `-o=<file>` to write a bundle or file list to disk, or `--b64` / `--data` for text output.

## Tests

```bash
cargo test                 # unit tests (src/main.rs) and end-to-end tests (tests/cli.rs)
cargo test --test cli      # only the end-to-end tests
cargo test names_          # any test whose name contains "names_"
```

The end-to-end tests run the built `clipin` binary against temporary folders and write to files or stdout (`-o=`, `--print`, `--dry-run`), so they never touch the real clipboard. They cover bundles, dedupe, lockfiles, gitignore, symbols (detail levels, filters, cfg tags), piped input, and file naming.

## License

MIT