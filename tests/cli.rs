//! End-to-end tests that run the `clipin` binary against temporary folders.
//!
//! Every test writes its output to a file (`-o=`) or to stdout (`--print`,
//! `--dry-run`), so none of them touch the real clipboard and they run on
//! Windows, macOS, and Linux alike.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A scratch folder that is removed when the test ends.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "clipin-it-{}-{}-{}",
            std::process::id(),
            n,
            name
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        TempDir(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    /// Write a file (creating folders as needed) and return its path.
    fn write(&self, rel: &str, content: &str) -> PathBuf {
        let p = self.0.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        fs::write(&p, content).expect("write file");
        p
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Run clipin in `dir` with no stdin.
fn clipin(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_clipin"))
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .expect("run clipin")
}

/// Run clipin in `work` and write the bundle to `out.md` in its parent folder.
/// Returns the process output and the bundle text (empty if nothing was written).
fn bundle(work: &Path, args: &[&str]) -> (Output, String) {
    let out_path = work.parent().expect("parent").join("out.md");
    let _ = fs::remove_file(&out_path);
    let mut all: Vec<&str> = args.to_vec();
    all.push("-o=../out.md");
    let o = clipin(work, &all);
    let text = fs::read_to_string(&out_path).unwrap_or_default();
    (o, text)
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

// ---------------------------------------------------------------------------
// Basic CLI behaviour
// ---------------------------------------------------------------------------

#[test]
fn version_flag_prints_name_and_version() {
    let t = TempDir::new("version");
    let o = clipin(t.path(), &["--version"]);
    assert!(o.status.success());
    let out = stdout(&o);
    assert!(out.starts_with("clipin "), "unexpected output: {out}");
    assert!(out.trim().ends_with(env!("CARGO_PKG_VERSION")));
}

#[test]
fn help_flag_documents_symbol_options() {
    let t = TempDir::new("help");
    let o = clipin(t.path(), &["--help"]);
    assert!(o.status.success());
    let out = stdout(&o);
    assert!(out.contains("USAGE"));
    assert!(out.contains("--symbols"));
    assert!(out.contains("--symbol-max"));
    assert!(out.contains("--symbol-kinds"));
}

#[test]
fn no_arguments_and_no_stdin_prints_help() {
    let t = TempDir::new("noargs");
    let o = clipin(t.path(), &[]);
    assert!(o.status.success());
    assert!(stdout(&o).contains("USAGE"));
}

#[test]
fn missing_path_fails_with_no_files_matched() {
    let t = TempDir::new("missing");
    let o = clipin(t.path(), &["does-not-exist.rs", "--dry-run"]);
    assert!(!o.status.success());
    assert!(stderr(&o).contains("no files matched"));
}

#[test]
fn dry_run_writes_nothing_and_reports_counts() {
    let t = TempDir::new("dryrun");
    t.write("work/a.rs", "fn a() {}\n");
    t.write("work/b.rs", "fn b() {}\n");
    let o = clipin(&t.path().join("work"), &["a.rs", "b.rs", "--dry-run"]);
    assert!(o.status.success());
    let out = stdout(&o);
    assert!(out.contains("Dry run: 2 file(s) would be copied"), "{out}");
    assert!(!t.path().join("out.md").exists());
}

// ---------------------------------------------------------------------------
// Bundle contents
// ---------------------------------------------------------------------------

#[test]
fn bundle_contains_file_bodies_and_manifest() {
    let t = TempDir::new("bundle");
    t.write("work/a.rs", "fn alpha() {}\n");
    let (o, text) = bundle(&t.path().join("work"), &["a.rs"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(text.contains("# clipin bundle"), "{text}");
    assert!(text.contains("a.rs"));
    assert!(text.contains("fn alpha() {}"));
}

#[test]
fn no_manifest_drops_the_header() {
    let t = TempDir::new("nomanifest");
    t.write("work/a.rs", "fn alpha() {}\n");
    let (o, text) = bundle(&t.path().join("work"), &["a.rs", "--no-manifest"]);
    assert!(o.status.success());
    assert!(!text.contains("# clipin bundle"));
    assert!(text.contains("fn alpha() {}"));
}

#[test]
fn lines_flag_numbers_each_line() {
    let t = TempDir::new("lines");
    t.write("work/a.rs", "fn alpha() {}\nfn beta() {}\n");
    let (_, text) = bundle(&t.path().join("work"), &["a.rs", "--lines"]);
    assert!(text.contains("1 | fn alpha() {}"), "{text}");
    assert!(text.contains("2 | fn beta() {}"), "{text}");
}

#[test]
fn identical_files_are_deduplicated_by_default() {
    let t = TempDir::new("dedupe");
    t.write("work/b.txt", "SAME_CONTENT_MARKER\n");
    t.write("work/c.txt", "SAME_CONTENT_MARKER\n");
    let (_, text) = bundle(&t.path().join("work"), &["b.txt", "c.txt"]);
    assert_eq!(text.matches("SAME_CONTENT_MARKER").count(), 1, "{text}");
    assert!(text.contains("identical to"));
}

#[test]
fn no_dedupe_keeps_identical_files() {
    let t = TempDir::new("nodedupe");
    t.write("work/b.txt", "SAME_CONTENT_MARKER\n");
    t.write("work/c.txt", "SAME_CONTENT_MARKER\n");
    let (_, text) = bundle(&t.path().join("work"), &["b.txt", "c.txt", "--no-dedupe"]);
    assert_eq!(text.matches("SAME_CONTENT_MARKER").count(), 2, "{text}");
}

#[test]
fn extension_filter_keeps_only_matching_files() {
    let t = TempDir::new("extfilter");
    t.write("work/src/a.rs", "RS_MARKER\n");
    t.write("work/notes.txt", "TXT_MARKER\n");
    let (_, text) = bundle(&t.path().join("work"), &[".", "-r", "-e=rs"]);
    assert!(text.contains("RS_MARKER"), "{text}");
    assert!(!text.contains("TXT_MARKER"), "{text}");
}

#[test]
fn exclude_pattern_drops_matching_files() {
    let t = TempDir::new("exclude");
    t.write("work/keep.rs", "KEEP_MARKER\n");
    t.write("work/drop.rs", "DROP_MARKER\n");
    let (_, text) = bundle(&t.path().join("work"), &[".", "-r", "--exclude=drop.rs"]);
    assert!(text.contains("KEEP_MARKER"), "{text}");
    assert!(!text.contains("DROP_MARKER"), "{text}");
}

#[test]
fn gitignored_folders_are_left_out_of_recursive_bundles() {
    let t = TempDir::new("gitignore");
    t.write("work/.gitignore", "target/\n");
    t.write("work/target/x.rs", "TARGET_MARKER\n");
    t.write("work/src/a.rs", "SRC_MARKER\n");
    let (_, text) = bundle(&t.path().join("work"), &[".", "-r"]);
    assert!(text.contains("SRC_MARKER"), "{text}");
    assert!(!text.contains("TARGET_MARKER"), "{text}");
}

#[test]
fn no_gitignore_includes_ignored_folders() {
    let t = TempDir::new("nogitignore");
    t.write("work/.gitignore", "target/\n");
    t.write("work/target/x.rs", "TARGET_MARKER\n");
    let (_, text) = bundle(&t.path().join("work"), &[".", "-r", "--no-gitignore"]);
    assert!(text.contains("TARGET_MARKER"), "{text}");
}

#[test]
fn lockfile_is_collapsed_in_multi_file_recursive_bundles() {
    let t = TempDir::new("lockcollapse");
    t.write("work/Cargo.lock", "LOCK_MARKER\n");
    t.write("work/a.rs", "fn a() {}\n");
    let (_, text) = bundle(&t.path().join("work"), &[".", "-r"]);
    assert!(!text.contains("LOCK_MARKER"), "{text}");
    assert!(text.contains("generated/lockfile, collapsed"));
}

#[test]
fn lockfile_named_explicitly_is_included() {
    let t = TempDir::new("lockexplicit");
    t.write("work/Cargo.lock", "LOCK_MARKER\n");
    let (o, text) = bundle(&t.path().join("work"), &["Cargo.lock"]);
    assert!(o.status.success());
    assert!(text.contains("LOCK_MARKER"), "{text}");
}

#[test]
fn include_lockfiles_overrides_collapsing() {
    let t = TempDir::new("lockinclude");
    t.write("work/Cargo.lock", "LOCK_MARKER\n");
    t.write("work/a.rs", "fn a() {}\n");
    let (_, text) = bundle(&t.path().join("work"), &[".", "-r", "--include-lockfiles"]);
    assert!(text.contains("LOCK_MARKER"), "{text}");
}

#[test]
fn skip_binary_lists_binary_files_as_omitted() {
    let t = TempDir::new("skipbinary");
    t.write("work/data.bin", "\0\u{1}\u{2}BINARY_MARKER");
    t.write("work/a.rs", "fn a() {}\n");
    let (_, text) = bundle(&t.path().join("work"), &[".", "-r", "--skip-binary"]);
    assert!(text.contains("binary, skipped via --skip-binary"), "{text}");
    assert!(!text.contains("BINARY_MARKER"), "{text}");
}

#[test]
fn token_budget_stops_adding_files() {
    let t = TempDir::new("budget");
    let big = "lorem ipsum dolor sit amet ".repeat(40);
    for i in 0..5 {
        t.write(&format!("work/f{i}.txt"), &format!("{big}{i}\n"));
    }
    let (_, text) = bundle(&t.path().join("work"), &[".", "-r", "--max-tokens=60"]);
    assert!(text.contains("token budget"), "{text}");
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

#[test]
fn names_inside_current_folder_keep_subfolders() {
    let t = TempDir::new("names-inside");
    t.write("work/src/a.rs", "fn a() {}\n");
    let (_, text) = bundle(&t.path().join("work"), &["src", "-r"]);
    assert!(text.contains("src/a.rs"), "{text}");
}

#[test]
fn names_outside_current_folder_are_relative_to_the_pointed_folder() {
    // cwd = root/other; the files live in root/proj, which is pointed at with `../proj/*`.
    let t = TempDir::new("names-outside");
    t.write("proj/src/main.rs", "fn main() {}\n");
    t.write("proj/Cargo.toml", "[package]\n");
    fs::create_dir_all(t.path().join("other")).expect("create cwd");
    let (o, text) = bundle(&t.path().join("other"), &["../proj/*", "-r"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(text.contains("src/main.rs"), "{text}");
    assert!(!text.contains("- main.rs ("), "{text}");
}

#[test]
fn names_mode_prints_one_name_per_file() {
    let t = TempDir::new("names-mode");
    t.write("work/a.rs", "fn a() {}\n");
    t.write("work/b.rs", "fn b() {}\n");
    let o = clipin(&t.path().join("work"), &["a.rs", "b.rs", "--names", "--print"]);
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("a.rs"), "{out}");
    assert!(out.contains("b.rs"), "{out}");
}

// ---------------------------------------------------------------------------
// Symbols
// ---------------------------------------------------------------------------

const SYMBOL_SOURCE: &str = "pub struct Foo;\npub fn alpha() {\n    let secret_body_marker = 1;\n}\nfn beta() {}\n";

#[test]
fn symbols_mode_lists_declarations_without_bodies() {
    let t = TempDir::new("sym-basic");
    t.write("work/lib.rs", SYMBOL_SOURCE);
    let (o, text) = bundle(&t.path().join("work"), &["lib.rs", "--symbols"]);
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(text.contains("symbol(s), detail: sigs"), "{text}");
    assert!(text.contains("pub fn alpha()"), "{text}");
    assert!(text.contains("struct Foo"), "{text}");
    assert!(!text.contains("secret_body_marker"), "{text}");
    assert!(!text.contains("```"), "{text}");
}

#[test]
fn symbols_never_appear_together_with_file_contents() {
    let t = TempDir::new("sym-exclusive");
    t.write("work/lib.rs", SYMBOL_SOURCE);
    let (_, text) = bundle(&t.path().join("work"), &["lib.rs", "--symbols"]);
    assert!(!text.contains("let secret_body_marker"), "{text}");
}

#[test]
fn symbols_names_level_omits_signatures() {
    let t = TempDir::new("sym-names");
    t.write("work/lib.rs", SYMBOL_SOURCE);
    let (_, text) = bundle(&t.path().join("work"), &["lib.rs", "--symbols=names"]);
    assert!(text.contains("detail: names"), "{text}");
    assert!(text.contains("alpha"), "{text}");
    assert!(!text.contains("pub fn alpha()"), "{text}");
}

#[test]
fn symbols_full_level_adds_line_spans() {
    let t = TempDir::new("sym-full");
    t.write("work/lib.rs", SYMBOL_SOURCE);
    let (_, text) = bundle(&t.path().join("work"), &["lib.rs", "--symbol-detail=full"]);
    assert!(text.contains("detail: full"), "{text}");
    assert!(text.contains("lines 2-4"), "{text}");
}

#[test]
fn symbol_kinds_filter_limits_output() {
    let t = TempDir::new("sym-kinds");
    t.write("work/lib.rs", SYMBOL_SOURCE);
    let (_, text) = bundle(&t.path().join("work"), &["lib.rs", "--symbols", "--symbol-kinds=struct"]);
    assert!(text.contains("struct Foo"), "{text}");
    assert!(!text.contains("alpha"), "{text}");
}

#[test]
fn symbol_max_truncates_with_a_note() {
    let t = TempDir::new("sym-max");
    t.write("work/lib.rs", "fn a() {}\nfn b() {}\nfn c() {}\n");
    let (_, text) = bundle(&t.path().join("work"), &["lib.rs", "--symbols", "--symbol-max=1"]);
    assert!(text.contains("2 more"), "{text}");
}

#[test]
fn symbol_options_without_symbols_print_a_warning() {
    let t = TempDir::new("sym-warn");
    t.write("work/lib.rs", SYMBOL_SOURCE);
    let (o, text) = bundle(&t.path().join("work"), &["lib.rs", "--symbol-detail=full"]);
    assert!(o.status.success());
    assert!(stderr(&o).contains("no effect without --symbols"), "{}", stderr(&o));
    assert!(text.contains("secret_body_marker"), "{text}");
}

#[test]
fn no_symbols_after_symbols_restores_full_bodies() {
    let t = TempDir::new("sym-off");
    t.write("work/lib.rs", SYMBOL_SOURCE);
    let (_, text) = bundle(&t.path().join("work"), &["lib.rs", "--symbols", "--no-symbols"]);
    assert!(text.contains("secret_body_marker"), "{text}");
}

#[test]
fn symbols_skip_binary_files_with_a_clear_reason() {
    let t = TempDir::new("sym-binary");
    t.write("work/data.bin", "\0\u{1}\u{2}BINARY_MARKER");
    let (_, text) = bundle(&t.path().join("work"), &[".", "-r", "--symbols"]);
    assert!(text.contains("binary, no symbols"), "{text}");
    assert!(!text.contains("BINARY_MARKER"), "{text}");
}

// ---------------------------------------------------------------------------
// Piped input and other stdout paths
// ---------------------------------------------------------------------------

#[test]
fn piped_text_is_used_when_no_paths_are_given() {
    let t = TempDir::new("pipe-text");
    let mut child = Command::new(env!("CARGO_BIN_EXE_clipin"))
        .arg("--print")
        .current_dir(t.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn clipin");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"hello from pipe\n")
        .expect("write stdin");
    let o = child.wait_with_output().expect("wait");
    assert!(o.status.success(), "{}", stderr(&o));
    assert!(stdout(&o).contains("hello from pipe"));
}

#[test]
fn piped_text_is_ignored_when_file_arguments_are_given() {
    let t = TempDir::new("pipe-ignored");
    t.write("work/a.txt", "FILE_BODY_MARKER\n");
    let mut child = Command::new(env!("CARGO_BIN_EXE_clipin"))
        .args(["a.txt", "--print"])
        .current_dir(t.path().join("work"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn clipin");
    // The child does not read stdin in this case, so a write error is expected
    // and harmless.
    let _ = child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"PIPED_SENTINEL\n");
    let o = child.wait_with_output().expect("wait");
    assert!(o.status.success(), "{}", stderr(&o));
    let out = stdout(&o);
    assert!(out.contains("FILE_BODY_MARKER"), "{out}");
    assert!(!out.contains("PIPED_SENTINEL"), "{out}");
}

#[test]
fn size_flag_prints_total_bytes() {
    let t = TempDir::new("size");
    t.write("work/a.txt", "abc");
    let o = clipin(&t.path().join("work"), &["a.txt", "--size"]);
    assert!(o.status.success());
    assert_eq!(stdout(&o).trim(), "3");
}
