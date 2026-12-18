//! clipin — Rust replica of clipin.ps1 (exact-behavior port + dual CF_HDROP / CF_UNICODETEXT)
//! Build: cargo build --release

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

// ---------------------------------------------------------------------------
// WIN32 STDIN PIPE DETECTION
// ---------------------------------------------------------------------------
mod stdin_pipe {
    use std::io::{self, Read};
    use std::ptr;
    use winapi::um::fileapi::GetFileType;
    use winapi::um::handleapi::INVALID_HANDLE_VALUE;
    use winapi::um::namedpipeapi::PeekNamedPipe;
    use winapi::um::processenv::GetStdHandle;
    use winapi::um::winbase::{FILE_TYPE_CHAR, FILE_TYPE_DISK, FILE_TYPE_PIPE, STD_INPUT_HANDLE};

    #[derive(Debug, PartialEq, Eq)]
    pub enum StdinSource {
        Interactive,
        PipedText(String),
    }

    pub fn read_if_piped() -> StdinSource {
        unsafe {
            let h = GetStdHandle(STD_INPUT_HANDLE);
            if h.is_null() || h == INVALID_HANDLE_VALUE {
                return StdinSource::Interactive;
            }
            let ftype = GetFileType(h);
            match ftype {
                FILE_TYPE_CHAR => StdinSource::Interactive,
                FILE_TYPE_DISK => {
                    let mut buf = Vec::new();
                    if io::stdin().read_to_end(&mut buf).is_ok() {
                        StdinSource::PipedText(crate::textutil::decode_bytes(&buf))
                    } else {
                        StdinSource::Interactive
                    }
                }
                FILE_TYPE_PIPE => {
                    // Check if the pipe is actually connected or has data/writer;
                    // if a GUI launcher attached a dead/closed anonymous pipe, PeekNamedPipe fails immediately.
                    let mut avail: u32 = 0;
                    let ok = PeekNamedPipe(
                        h,
                        ptr::null_mut(),
                        0,
                        ptr::null_mut(),
                        &mut avail,
                        ptr::null_mut(),
                    );
                    if ok == 0 {
                        // Pipe is broken/closed or not a valid readable pipe handle
                        let err = winapi::um::errhandlingapi::GetLastError();
                        // ERROR_BROKEN_PIPE (109) means writer already wrote and closed — still read buffered bytes!
                        if err != 109 {
                            return StdinSource::Interactive;
                        }
                    }
                    let mut buf = Vec::new();
                    match io::stdin().read_to_end(&mut buf) {
                        Ok(_) => StdinSource::PipedText(crate::textutil::decode_bytes(&buf)),
                        Err(_) => StdinSource::Interactive,
                    }
                }
                _ => StdinSource::Interactive,
            }
        }
    }
}

// ---------------------------------------------------------------------------
// WIN32 MULTI-FORMAT CLIPBOARD ENGINE
// ---------------------------------------------------------------------------
mod clipboard {
    use std::ffi::{OsStr, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::ptr;
    use std::thread;
    use std::time::Duration;

    use winapi::um::errhandlingapi::GetLastError;
    use winapi::um::winbase::{
        GlobalAlloc, GlobalFree, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
    };
    use winapi::um::winuser::{
        CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW,
        SetClipboardData,
    };

    const CF_UNICODETEXT: u32 = 13;
    const CF_HDROP: u32 = 15;
    const DROPEFFECT_COPY: u32 = 1;

    // DROPFILES header: 20 bytes { pFiles:DWORD=20, pt:{x,y}=0,0, fNC:BOOL=0, fWide:BOOL=1 }
    #[repr(C)]
    struct DropFiles {
        p_files: u32,
        pt_x: i32,
        pt_y: i32,
        f_nc: i32,
        f_wide: i32,
    }

    struct ClipboardSession;

    impl ClipboardSession {
        fn acquire() -> Result<Self, String> {
            let mut delay_ms = 1u64;
            for attempt in 0..16 {
                unsafe {
                    if OpenClipboard(ptr::null_mut()) != 0 {
                        return Ok(Self);
                    }
                }
                if attempt < 4 {
                    thread::yield_now();
                } else {
                    thread::sleep(Duration::from_millis(delay_ms));
                    delay_ms = (delay_ms * 2).min(32);
                }
            }
            let err = unsafe { GetLastError() };
            Err(format!("OpenClipboard failed (Win32 error {})", err))
        }

        #[inline]
        fn empty(&self) {
            unsafe {
                EmptyClipboard();
            }
        }
    }

    impl Drop for ClipboardSession {
        fn drop(&mut self) {
            unsafe {
                CloseClipboard();
            }
        }
    }

    unsafe fn alloc_unicode_text_direct(text: &str) -> Result<*mut winapi::ctypes::c_void, String> {
        let utf16_units: usize = text.encode_utf16().count() + 1;
        let byte_len = utf16_units
            .checked_mul(2)
            .ok_or_else(|| "UTF-16 byte size overflow".to_string())?;

        let h = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if h.is_null() {
            return Err("GlobalAlloc failed".into());
        }
        let p = GlobalLock(h) as *mut u16;
        if p.is_null() {
            GlobalFree(h);
            return Err("GlobalLock failed".into());
        }

        let mut offset = 0usize;
        for unit in text.encode_utf16() {
            *p.add(offset) = unit;
            offset += 1;
        }
        *p.add(offset) = 0;

        GlobalUnlock(h);
        Ok(h)
    }

    unsafe fn alloc_hdrop_direct(paths: &[String]) -> Result<*mut winapi::ctypes::c_void, String> {
        let hdr_size = std::mem::size_of::<DropFiles>();
        let mut total_u16 = 1usize; // final terminating NUL
        for p in paths {
            total_u16 += OsStr::new(p).encode_wide().count() + 1;
        }
        let total_bytes = hdr_size + total_u16 * 2;

        let h = GlobalAlloc(GMEM_MOVEABLE, total_bytes);
        if h.is_null() {
            return Err("GlobalAlloc failed".into());
        }
        let base = GlobalLock(h) as *mut u8;
        if base.is_null() {
            GlobalFree(h);
            return Err("GlobalLock failed".into());
        }

        let hdr_ptr = base as *mut DropFiles;
        ptr::write(
            hdr_ptr,
            DropFiles {
                p_files: hdr_size as u32,
                pt_x: 0,
                pt_y: 0,
                f_nc: 0,
                f_wide: 1,
            },
        );

        let mut cursor = base.add(hdr_size) as *mut u16;
        for p in paths {
            for unit in OsStr::new(p).encode_wide() {
                *cursor = unit;
                cursor = cursor.add(1);
            }
            *cursor = 0;
            cursor = cursor.add(1);
        }
        *cursor = 0; // double-NUL

        GlobalUnlock(h);
        Ok(h)
    }

    unsafe fn set_preferred_drop_effect_copy() {
        const FMT_NAME: &[u16] = &[
            b'P' as u16, b'r' as u16, b'e' as u16, b'f' as u16, b'e' as u16, b'r' as u16,
            b'r' as u16, b'e' as u16, b'd' as u16, b' ' as u16, b'D' as u16, b'r' as u16,
            b'o' as u16, b'p' as u16, b'E' as u16, b'f' as u16, b'f' as u16, b'e' as u16,
            b'c' as u16, b't' as u16, 0,
        ];
        let fmt = RegisterClipboardFormatW(FMT_NAME.as_ptr());
        if fmt == 0 {
            return;
        }
        let h = GlobalAlloc(GMEM_MOVEABLE, 4);
        if h.is_null() {
            return;
        }
        let p = GlobalLock(h) as *mut u32;
        if p.is_null() {
            GlobalFree(h);
            return;
        }
        *p = DROPEFFECT_COPY;
        GlobalUnlock(h);
        if SetClipboardData(fmt, h).is_null() {
            GlobalFree(h);
        }
    }

    unsafe fn set_clip_data(fmt: u32, h: *mut winapi::ctypes::c_void) -> Result<(), String> {
        if SetClipboardData(fmt, h).is_null() {
            GlobalFree(h);
            return Err(format!("SetClipboardData failed for format {}", fmt));
        }
        Ok(())
    }

    pub fn set_text(text: &str) -> Result<(), String> {
        let session = ClipboardSession::acquire()?;
        session.empty();
        unsafe {
            let h = alloc_unicode_text_direct(text)?;
            set_clip_data(CF_UNICODETEXT, h)
        }
    }

    pub fn set_file_drop(paths: &[String]) -> Result<(), String> {
        let session = ClipboardSession::acquire()?;
        session.empty();
        unsafe {
            let h = alloc_hdrop_direct(paths)?;
            set_clip_data(CF_HDROP, h)?;
            set_preferred_drop_effect_copy();
            Ok(())
        }
    }

    pub fn set_text_and_files(text: &str, paths: &[String]) -> Result<(), String> {
        let session = ClipboardSession::acquire()?;
        session.empty();
        unsafe {
            if !paths.is_empty() {
                let h_drop = alloc_hdrop_direct(paths)?;
                set_clip_data(CF_HDROP, h_drop)?;
                set_preferred_drop_effect_copy();
            }
            let h_text = alloc_unicode_text_direct(text)?;
            set_clip_data(CF_UNICODETEXT, h_text)?;
            Ok(())
        }
    }

    pub fn get_snapshot() -> (String, Vec<String>) {
        let _session = match ClipboardSession::acquire() {
            Ok(s) => s,
            Err(_) => return (String::new(), Vec::new()),
        };

        let mut text_out = String::new();
        let mut files_out = Vec::new();

        unsafe {
            let h_text = GetClipboardData(CF_UNICODETEXT);
            if !h_text.is_null() {
                let max_bytes = GlobalSize(h_text);
                let max_u16 = max_bytes / 2;
                let p = GlobalLock(h_text) as *const u16;
                if !p.is_null() && max_u16 > 0 {
                    let mut len = 0usize;
                    while len < max_u16 && *p.add(len) != 0 {
                        len += 1;
                    }
                    let slice = std::slice::from_raw_parts(p, len);
                    text_out = OsString::from_wide(slice).into_string().unwrap_or_default();
                    GlobalUnlock(h_text);
                }
            }

            let h_drop = GetClipboardData(CF_HDROP);
            if !h_drop.is_null() {
                let max_bytes = GlobalSize(h_drop);
                let p = GlobalLock(h_drop) as *const u8;
                if !p.is_null() && max_bytes >= std::mem::size_of::<DropFiles>() {
                    let hdr = &*(p as *const DropFiles);
                    let offset = hdr.p_files as usize;
                    if hdr.f_wide != 0 && offset < max_bytes {
                        let max_u16 = (max_bytes - offset) / 2;
                        let base_u16 = p.add(offset) as *const u16;
                        let mut idx = 0usize;
                        while idx < max_u16 && *base_u16.add(idx) != 0 {
                            let start = idx;
                            while idx < max_u16 && *base_u16.add(idx) != 0 {
                                idx += 1;
                            }
                            let slice =
                                std::slice::from_raw_parts(base_u16.add(start), idx - start);
                            if let Ok(s) = OsString::from_wide(slice).into_string() {
                                files_out.push(s);
                            }
                            idx += 1;
                        }
                    }
                    GlobalUnlock(h_drop);
                }
            }
        }

        (text_out, files_out)
    }

    pub fn get_text() -> Result<String, String> {
        Ok(get_snapshot().0)
    }

    pub fn clear() {
        if let Ok(session) = ClipboardSession::acquire() {
            session.empty();
        }
    }
}


// ---------------------------------------------------------------------------
// TEXT DECODING — clipboard text is CF_UNICODETEXT (UTF-16LE); decode the
// source file from its real encoding instead of assuming UTF-8.
// ---------------------------------------------------------------------------
mod textutil {
    /// Decode bytes: BOM-aware (UTF-8 / UTF-16LE / UTF-16BE / UTF-32LE/BE),
    /// else strict UTF-8, else Windows-1252 (legacy ANSI files).
    pub fn decode_bytes(bytes: &[u8]) -> String {
        if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            return String::from_utf8_lossy(&bytes[3..]).into_owned();
        }
        if bytes.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
            return decode_utf32(&bytes[4..], true);
        }
        if bytes.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
            return decode_utf32(&bytes[4..], false);
        }
        if bytes.starts_with(&[0xFF, 0xFE]) {
            return decode_utf16(&bytes[2..], true);
        }
        if bytes.starts_with(&[0xFE, 0xFF]) {
            return decode_utf16(&bytes[2..], false);
        }
        match std::str::from_utf8(bytes) {
            Ok(t) => t.to_string(),
            Err(_) => bytes.iter().map(|&b| cp1252_char(b)).collect(),
        }
    }

    fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| {
                if little_endian {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        String::from_utf16_lossy(&units)
    }

    fn decode_utf32(bytes: &[u8], little_endian: bool) -> String {
        bytes
            .chunks_exact(4)
            .map(|c| {
                let n = if little_endian {
                    u32::from_le_bytes([c[0], c[1], c[2], c[3]])
                } else {
                    u32::from_be_bytes([c[0], c[1], c[2], c[3]])
                };
                char::from_u32(n).unwrap_or('\u{FFFD}')
            })
            .collect()
    }

    fn cp1252_char(b: u8) -> char {
        // 0x80..=0x9F differ from Latin-1; the rest map straight through.
        const HIGH: [char; 32] = [
            '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}',
            '\u{2020}', '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}',
            '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}', '\u{0090}', '\u{2018}',
            '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
            '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}',
            '\u{017E}', '\u{0178}',
        ];
        if (0x80..=0x9F).contains(&b) {
            HIGH[(b - 0x80) as usize]
        } else {
            b as char
        }
    }

    /// True for PDFs and other binary content (extension or magic bytes),
    /// which must never be decoded as text.
    pub fn is_binary_file(path: &str, head: &[u8]) -> bool {
        if head.starts_with(b"%PDF-") {
            return true;
        }
        let ext = std::path::Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        const BINARY_EXT: &[&str] = &[
            "pdf", "zip", "7z", "rar", "exe", "dll", "bin", "dat", "mp3", "mp4",
            "wav", "docx", "xlsx", "pptx", "odt", "ods", "odp",
        ];
        if BINARY_EXT.iter().any(|x| ext.eq_ignore_ascii_case(x)) {
            return true;
        }
        // NUL in the first block (and not a UTF-16/32 BOM) means binary.
        let bom = head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]);
        !bom && head.iter().take(8192).any(|&b| b == 0)
    }
}

// ---------------------------------------------------------------------------
// ONEDRIVE — Files On-Demand placeholders: hydrate before reading so a
// cloud-only file does not fail, read as empty, or stall the bundle.
// ---------------------------------------------------------------------------
mod onedrive {
    use std::fs;
    use std::io::Read as _;
    use std::os::windows::fs::MetadataExt as _;

    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

    pub fn is_placeholder(path: &str) -> bool {
        match fs::metadata(path) {
            Ok(m) => {
                let a = m.file_attributes();
                a & (FILE_ATTRIBUTE_OFFLINE
                    | FILE_ATTRIBUTE_RECALL_ON_OPEN
                    | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
                    != 0
                    || (a & FILE_ATTRIBUTE_REPARSE_POINT != 0
                        && a & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0)
            }
            Err(_) => false,
        }
    }

    /// Force OneDrive to download a placeholder by reading it end to end.
    /// No-op for ordinary local files. Errors name OneDrive so the user
    /// knows to start/sign in to it instead of seeing a bare IO error.
    pub fn hydrate(path: &str) -> std::io::Result<()> {
        if !is_placeholder(path) {
            return Ok(());
        }
        let mut f = fs::File::open(path).map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!(
                    "{} is a OneDrive cloud-only file and could not be downloaded \
                     (is OneDrive running and signed in?): {}",
                    path, e
                ),
            )
        })?;
        let mut buf = [0u8; 65536];
        loop {
            if f.read(&mut buf)? == 0 {
                break;
            }
        }
        Ok(())
    }

    /// Expand %OneDrive% / %USERPROFILE% style variables and a leading ~.
    pub fn expand_env(pattern: &str) -> String {
        let mut out = String::with_capacity(pattern.len());
        let mut rest = pattern;
        while let Some(start) = rest.find('%') {
            out.push_str(&rest[..start]);
            let after = &rest[start + 1..];
            match after.find('%') {
                Some(end) if end > 0 => {
                    let name = &after[..end];
                    match std::env::var(name) {
                        Ok(v) => out.push_str(&v),
                        Err(_) => {
                            out.push('%');
                            out.push_str(name);
                            out.push('%');
                        }
                    }
                    rest = &after[end + 1..];
                }
                _ => {
                    out.push('%');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        if let Some(stripped) = out.strip_prefix('~') {
            if stripped.is_empty() || stripped.starts_with('\\') || stripped.starts_with('/') {
                if let Ok(home) = std::env::var("USERPROFILE") {
                    return format!("{}{}", home, stripped);
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
mod imgutil {
    use std::path::Path;

    pub fn is_image(path: &str) -> bool {
        let ext = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        ext.eq_ignore_ascii_case("png")
            || ext.eq_ignore_ascii_case("jpg")
            || ext.eq_ignore_ascii_case("jpeg")
            || ext.eq_ignore_ascii_case("bmp")
            || ext.eq_ignore_ascii_case("gif")
            || ext.eq_ignore_ascii_case("tif")
            || ext.eq_ignore_ascii_case("tiff")
    }

    pub fn mime(path: &str, fmt_override: Option<&str>) -> &'static str {
        let ext = fmt_override.unwrap_or_else(|| {
            Path::new(path)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
        });
        if ext.eq_ignore_ascii_case("pdf") {
            "application/pdf"
        } else if ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg") {
            "image/jpeg"
        } else if ext.eq_ignore_ascii_case("bmp") {
            "image/bmp"
        } else if ext.eq_ignore_ascii_case("gif") {
            "image/gif"
        } else if ext.eq_ignore_ascii_case("tif") || ext.eq_ignore_ascii_case("tiff") {
            "image/tiff"
        } else {
            "image/png"
        }
    }

    pub fn push_base64(out: &mut String, data: &[u8]) {
        const LUT: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        out.reserve((data.len() + 2) / 3 * 4);

        let mut chunks = data.chunks_exact(3);
        for ch in &mut chunks {
            let n = ((ch[0] as u32) << 16) | ((ch[1] as u32) << 8) | (ch[2] as u32);
            out.push(LUT[((n >> 18) & 63) as usize] as char);
            out.push(LUT[((n >> 12) & 63) as usize] as char);
            out.push(LUT[((n >> 6) & 63) as usize] as char);
            out.push(LUT[(n & 63) as usize] as char);
        }

        let rem = chunks.remainder();
        if !rem.is_empty() {
            let b0 = rem[0] as u32;
            let b1 = if rem.len() > 1 { rem[1] as u32 } else { 0 };
            let n = (b0 << 16) | (b1 << 8);
            out.push(LUT[((n >> 18) & 63) as usize] as char);
            out.push(LUT[((n >> 12) & 63) as usize] as char);
            out.push(if rem.len() > 1 {
                LUT[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push('=');
        }
    }
}

// ---------------------------------------------------------------------------
mod pathutil {
    use glob::glob;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    struct IgnoreRule {
        pattern: glob::Pattern,
        is_unignore: bool,
    }

    struct GitignoreCache {
        rules: HashMap<PathBuf, Vec<IgnoreRule>>,
    }

    impl GitignoreCache {
        fn new() -> Self {
            Self {
                rules: HashMap::new(),
            }
        }

        fn populate(&mut self, dir: &Path) {
            if self.rules.contains_key(dir) {
                return;
            }
            let mut rules = Vec::new();
            let gi_path = dir.join(".gitignore");
            if let Ok(content) = fs::read_to_string(&gi_path) {
                for line in content.lines() {
                    let mut trimmed = line.trim().to_string();
                    if trimmed.is_empty() || trimmed.starts_with('#') {
                        continue;
                    }
                    trimmed = trimmed.replace('\\', "/");
                    let is_unignore = trimmed.starts_with('!');
                    if is_unignore {
                        trimmed.remove(0);
                    }
                    if trimmed.ends_with('/') {
                        trimmed.pop();
                    }
                    let is_anchored = trimmed.starts_with('/');
                    if is_anchored {
                        trimmed.remove(0);
                    }

                    let candidates = if is_anchored {
                        vec![trimmed.clone(), format!("{}/**/*", trimmed)]
                    } else {
                        vec![
                            trimmed.clone(),
                            format!("**/{}", trimmed),
                            format!("{}/**/*", trimmed),
                            format!("**/{}/**/*", trimmed),
                        ]
                    };

                    for gs in candidates {
                        if let Ok(p) = glob::Pattern::new(&gs) {
                            rules.push(IgnoreRule {
                                pattern: p,
                                is_unignore,
                            });
                        }
                    }
                }
            }
            self.rules.insert(dir.to_path_buf(), rules);
        }

        fn evaluate(&self, dir: &Path, p: &Path, current_ignored: &mut bool) {
            if let Some(rules) = self.rules.get(dir) {
                if rules.is_empty() {
                    return;
                }
                if let Ok(rel) = p.strip_prefix(dir) {
                    let rel_str = rel.to_string_lossy().replace('\\', "/");
                    let opts = glob::MatchOptions {
                        case_sensitive: false,
                        require_literal_separator: false,
                        require_literal_leading_dot: false,
                    };
                    for rule in rules {
                        if rule.pattern.matches_with(&rel_str, opts) {
                            *current_ignored = !rule.is_unignore;
                        }
                    }
                }
            }
        }
    }

    pub fn expand(
        patterns: &[String],
        recursive: bool,
        exts: &[String],
        current_dir: &Path,
    ) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut includes = Vec::new();
        let mut excludes_str = Vec::new();
        let mut excludes_glob = Vec::new();
        let mut explicit_includes = Vec::new();

        let patterns: Vec<String> = patterns.iter().map(|p| crate::onedrive::expand_env(p)).collect();
        for p in &patterns {
            if let Some(stripped) = p.strip_prefix('!') {
                let norm = stripped.replace('\\', "/");
                if let Ok(pat) = glob::Pattern::new(&norm) {
                    excludes_glob.push(pat);
                }
                excludes_str.push(norm);
            } else {
                includes.push(p);
                if !p.contains('*') && !p.contains('?') {
                    let norm = p.replace('\\', "/").trim_end_matches('/').to_string();
                    explicit_includes.push(norm);
                }
            }
        }

        let cache = RefCell::new(GitignoreCache::new());

        let matches_ext = |p: &Path| -> bool {
            if exts.is_empty() {
                return true;
            }
            let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
            exts.iter().any(|x| x.eq_ignore_ascii_case(ext))
        };

        let is_excluded = |p: &Path| -> bool {
            let p_str = p.to_string_lossy().replace('\\', "/");
            let rel_p_str = if let Ok(rel) = p.strip_prefix(current_dir) {
                rel.to_string_lossy().replace('\\', "/")
            } else {
                p_str.clone()
            };

            if p_str.split('/').any(|c| c == ".git") || rel_p_str.split('/').any(|c| c == ".git") {
                return true;
            }

            for pat in &excludes_glob {
                if pat.matches(&p_str) || pat.matches_path(p) || pat.matches(&rel_p_str) {
                    return true;
                }
            }

            for ex in &excludes_str {
                let ex_trim = ex.trim_end_matches('/');
                if p_str.split('/').any(|c| c == ex_trim)
                    || rel_p_str.split('/').any(|c| c == ex_trim)
                {
                    return true;
                }
                if ex.contains('/') && (p_str.contains(ex) || rel_p_str.contains(ex)) {
                    return true;
                }
            }

            let mut ignored_by_gi = false;
            let mut ancestors = Vec::new();
            let mut curr = if p.is_dir() { Some(p) } else { p.parent() };

            while let Some(c) = curr {
                ancestors.push(c);
                if c == current_dir || c.join(".git").exists() {
                    break;
                }
                curr = c.parent();
            }

            for &anc in ancestors.iter().rev() {
                cache.borrow_mut().populate(anc);
                cache.borrow().evaluate(anc, p, &mut ignored_by_gi);
            }

            if ignored_by_gi {
                for exp in &explicit_includes {
                    if rel_p_str == *exp
                        || (rel_p_str.starts_with(exp.as_str())
                            && rel_p_str.as_bytes().get(exp.len()) == Some(&b'/'))
                        || p_str == *exp
                    {
                        ignored_by_gi = false;
                        break;
                    }
                }
            }

            ignored_by_gi
        };

        for pat in includes {
            let p = Path::new(pat);
            if p.is_dir() {
                let g = if recursive {
                    format!("{}/**/*", pat)
                } else {
                    format!("{}/*", pat)
                };
                if let Ok(it) = glob(&g) {
                    for e in it.flatten() {
                        if !is_excluded(&e) && e.is_file() && matches_ext(&e) {
                            out.push(abs(&e));
                        }
                    }
                }
                continue;
            }

            let mut search_patterns = vec![pat.clone()];
            if recursive && (pat.contains('*') || pat.contains('?')) {
                search_patterns.push(format!("**/{}", pat));
            }

            let mut matched = false;
            for gp in &search_patterns {
                let it = match glob(gp) {
                    Ok(it) => it,
                    Err(_) => continue,
                };
                for e in it.flatten() {
                    if is_excluded(&e) {
                        continue;
                    }
                    if e.is_dir() {
                        if recursive {
                            let g = format!("{}/**/*", e.display());
                            if let Ok(sub_it) = glob(&g) {
                                for sub_e in sub_it.flatten() {
                                    if !is_excluded(&sub_e) && sub_e.is_file() && matches_ext(&sub_e)
                                    {
                                        out.push(abs(&sub_e));
                                        matched = true;
                                    }
                                }
                            }
                        }
                    } else if e.is_file() && matches_ext(&e) {
                        out.push(abs(&e));
                        matched = true;
                    }
                }
            }

            if !matched {
                if p.is_file() && matches_ext(p) && !is_excluded(p) {
                    out.push(abs(p));
                } else {
                    eprintln!("No files matched: {}", pat);
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn abs(p: &Path) -> String {
        fs::canonicalize(p)
            .map(|c| {
                let s = c.to_string_lossy().to_string();
                s.strip_prefix(r"\\?\").map(|x| x.to_string()).unwrap_or(s)
            })
            .unwrap_or_else(|_| p.to_string_lossy().to_string())
    }
}

// ---------------------------------------------------------------------------
mod bundle {
    use crate::imgutil;
    use std::fs;
    use std::io::{self, Read as _};
    use std::path::Path;

    #[inline]
    fn max_backtick_run(bytes: &[u8]) -> usize {
        let mut run = 0usize;
        let mut max_run = 0usize;
        for &b in bytes {
            if b == b'`' {
                run += 1;
                if run > max_run {
                    max_run = run;
                }
            } else {
                run = 0;
            }
        }
        max_run
    }

    fn read_file_text(path: &str, max_bytes: Option<usize>) -> io::Result<String> {
        crate::onedrive::hydrate(path)?;
        let bytes = match max_bytes {
            None => fs::read(path)?,
            Some(limit) => {
                let mut buf = Vec::new();
                fs::File::open(path)?.take(limit as u64).read_to_end(&mut buf)?;
                buf
            }
        };
        Ok(crate::textutil::decode_bytes(&bytes))
    }

    pub fn stream_llm_bundle(
        out: &mut String,
        files: &[String],
        current_dir: &Path,
        base_fence: &str,
        is_default_fence: bool,
        trace: bool,
        max_bytes: Option<usize>,
    ) {
        let mut emitted = 0usize;

        for f in files {
            let name = crate::get_relative_name(f, current_dir);

            let head: Vec<u8> = fs::File::open(f)
                .and_then(|fh| {
                    let mut b = Vec::new();
                    fh.take(8192).read_to_end(&mut b)?;
                    Ok(b)
                })
                .unwrap_or_default();
            if imgutil::is_image(f) || crate::textutil::is_binary_file(f, &head) {
                if let Err(e) = crate::onedrive::hydrate(f) {
                    crate::tr(trace, "SKIP", &format!("{}: {}", f, e));
                    continue;
                }
                match fs::read(f) {
                    Ok(raw) => {
                        if emitted > 0 {
                            out.push_str("\n\n");
                        }
                        emitted += 1;
                        let fence = if is_default_fence { "```" } else { base_fence };
                        out.push_str(&name);
                        out.push('\n');
                        out.push_str(fence);
                        out.push_str("base64\n");
                        let slice_end =
                            max_bytes.map_or(raw.len(), |limit| raw.len().min(limit));
                        imgutil::push_base64(out, &raw[..slice_end]);
                        out.push('\n');
                        out.push_str(fence);
                    }
                    Err(e) => crate::tr(trace, "SKIP", &format!("{}: {}", f, e)),
                }
            } else {
                match read_file_text(f, max_bytes) {
                    Ok(content) => {
                        if emitted > 0 {
                            out.push_str("\n\n");
                        }
                        emitted += 1;

                        let ext = Path::new(f)
                            .extension()
                            .and_then(|e| e.to_str())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("txt");

                        let fence_len = if is_default_fence {
                            std::cmp::max(3, max_backtick_run(content.as_bytes()) + 1)
                        } else {
                            0
                        };

                        out.push_str(&name);
                        out.push('\n');
                        if is_default_fence {
                            for _ in 0..fence_len {
                                out.push('`');
                            }
                        } else {
                            out.push_str(base_fence);
                        }
                        for ch in ext.chars() {
                            out.push(ch.to_ascii_lowercase());
                        }
                        out.push('\n');
                        out.push_str(&content);
                        if !content.is_empty() && !content.ends_with('\n') {
                            out.push('\n');
                        }
                        if is_default_fence {
                            for _ in 0..fence_len {
                                out.push('`');
                            }
                        } else {
                            out.push_str(base_fence);
                        }
                    }
                    Err(e) => crate::tr(trace, "SKIP", &format!("{}: {}", f, e)),
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
#[derive(Default)]
struct Cfg {
    append: bool,
    force_image: bool,
    as_b64: bool,
    as_data: bool,
    as_filedrop: bool,
    as_llm: bool,
    raw: bool,
    names: bool,
    summary: bool,
    recursive: bool,
    trace: bool,
    help: bool,
    piped_paths: bool,
    fence: String,
    fmt_override: Option<String>,
    extensions: Vec<String>,
    paths: Vec<String>,
    cwd: bool,
}

fn parse() -> Cfg {
    let mut c = Cfg {
        as_llm: true, // Default mode is LLM now
        fence: "`".repeat(3),
        ..Default::default()
    };
    for a in env::args().skip(1) {
        match a.as_str() {
            "--a" | "--append" => c.append = true,
            "--i" | "--image" => c.force_image = true,
            "--b" | "--b64" => c.as_b64 = true,
            "--d" | "--data" => c.as_data = true,
            "--f" | "--file" | "--files" => {
                c.as_filedrop = true;
                c.as_llm = false;
                c.raw = false;
                c.names = false;
                c.summary = false;
            }
            "--raw" => {
                c.raw = true;
                c.as_llm = false;
                c.as_filedrop = false;
                c.names = false;
                c.summary = false;
            }
            "--names" => {
                c.names = true;
                c.as_llm = false;
                c.raw = false;
                c.as_filedrop = false;
                c.summary = false;
            }
            "--summary" => {
                c.summary = true;
                c.as_llm = true;
                c.raw = false;
                c.as_filedrop = false;
                c.names = false;
            }
            "--l" | "--llm" | "--tx" | "--text" => {
                c.as_llm = true;
                c.raw = false;
                c.as_filedrop = false;
                c.names = false;
                c.summary = false;
            }
            "--p" | "--paths" | "-p" => c.piped_paths = true,
            "--r" | "--recursive" | "-r" => c.recursive = true,
            "--t" | "--trace" => c.trace = true,
            "--h" | "--help" => c.help = true,
            "--cwd" => c.cwd = true,
            s if s.starts_with("--fence:") => c.fence = s[8..].to_string(),
            s if s.starts_with("--ext=") => {
                c.extensions.extend(
                    s[6..]
                        .split(',')
                        .map(|x| x.trim().trim_start_matches('.').to_string()),
                );
            }
            s if s.starts_with("-e=") => {
                c.extensions.extend(
                    s[3..]
                        .split(',')
                        .map(|x| x.trim().trim_start_matches('.').to_string()),
                );
            }
            s if s.starts_with("--fmt:") => {
                c.fmt_override = Some(s[6..].trim().trim_start_matches('.').to_lowercase());
            }
            s if s.starts_with("--") => {}
            s => c.paths.push(s.to_string()),
        }
    }
    c
}

pub fn tr(on: bool, tag: &str, msg: &str) {
    if on {
        eprintln!("  [{}] {}", tag, msg);
    }
}

const HELP: &str = r#"@clipin — Clipboard Input Utility

  USAGE
    clipin <path(s)> [flags]
    <command> | clipin [--append] [--paths]

  FLAGS
    --h --help            Show this message
    --t --trace           Debug trace output
    --a --append          Append to clipboard
    --p --paths           Treat piped stdin lines as file paths to bundle/copy
    --i --image           Force image mode (ignore extension)
    --b --b64             Encode image/PDF as Base64 text
    --d --data            Encode image/PDF as HTML base64 data URI
    --f --file / --files  Copy as Explorer file-drop only
    --l --llm             Bundle file(s) with fenced-block markers + file-drop (DEFAULT)
    --names               Copy only file name(s), one per line (text only)
    --summary             LLM bundle with only the first 128 bytes of each file
    --raw                 Use raw text mode (unfenced file contents) + file-drop
    --r --recursive       Recursive directory expansion
    -e=.., --ext=..       Filter by multiple extensions (comma-separated, e.g., -e=rs,toml)
    --tx --text           Alias for --llm
    --fmt:<ext>           Override declared MIME type for --data output
                            (png | jpg | bmp | gif | tif) — label only, does
                            not re-encode pixel data
    --fence:<chars>       Fence marker series (default: 3 backticks)
    ![path]               Exclude path or glob pattern (e.g., !obj\)
"#;

fn set_text_or_die(s: &str) {
    if let Err(e) = clipboard::set_text(s) {
        eprintln!("Error: {}", e);
        process::exit(1);
    }
}

fn set_text_and_files_or_die(s: &str, files: &[String]) {
    if let Err(e) = clipboard::set_text_and_files(s, files) {
        eprintln!("Error: {}", e);
        process::exit(1);
    }
}

pub fn get_relative_name(f: &str, current_dir: &Path) -> String {
    let current_dir_str = current_dir.to_string_lossy();
    if let Ok(rel) = Path::new(f).strip_prefix(current_dir) {
        rel.to_string_lossy().replace('\\', "/")
    } else if f.len() >= current_dir_str.len()
        && f[..current_dir_str.len()].eq_ignore_ascii_case(&current_dir_str)
    {
        let stripped = &f[current_dir_str.len()..];
        stripped.trim_start_matches(['\\', '/']).replace('\\', "/")
    } else {
        Path::new(f)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default()
    }
}

fn main() {
    let mut cfg = parse();

    if cfg.cwd {
        let current_dir: PathBuf = env::current_dir().unwrap();
        let s = current_dir.to_string_lossy().to_string();

        if cfg.append {
            let mut cur = clipboard::get_text().unwrap_or_default();
            if !cur.is_empty() {
                cur.push('\n');
            }
            cur.push_str(&s);
            set_text_or_die(&cur);
        } else {
            set_text_or_die(&s);
        }

        println!("Current directory placed on clipboard.");
        process::exit(0);
    }

    if cfg.help {
        print!("{}", HELP);
        process::exit(0);
    }

    // -----------------------------------------------------------------------
    // PIPED INPUT (cmd | clipin, powershell | clipin, clipin < file.txt)
    // -----------------------------------------------------------------------
    if let stdin_pipe::StdinSource::PipedText(raw_piped) = stdin_pipe::read_if_piped() {
        // Normalize CRLF -> LF and strip a single trailing newline emitted by CLI commands
        let normalized = raw_piped.replace("\r\n", "\n");
        let trimmed = normalized.strip_suffix('\n').unwrap_or(&normalized);

        if cfg.piped_paths {
            let lines: Vec<String> = trimmed
                .lines()
                .map(|l| l.trim().trim_matches('"').to_string())
                .filter(|l| !l.is_empty())
                .collect();
            tr(cfg.trace, "PIPE-PATHS", &format!("{} path(s)", lines.len()));
            cfg.paths.extend(lines);
        } else {
            let line_count = if trimmed.is_empty() {
                0
            } else {
                trimmed.split('\n').count()
            };
            tr(cfg.trace, "PIPE", &format!("{} line(s)", line_count));

            let mut parts = String::new();
            let mut total_lines = 0usize;
            if cfg.append {
                let cur = clipboard::get_text().unwrap_or_default();
                if !cur.is_empty() {
                    total_lines += cur.split('\n').count();
                    parts.push_str(&cur);
                    if !trimmed.is_empty() {
                        parts.push_str("\n\n");
                    }
                }
            }
            parts.push_str(trimmed);
            set_text_or_die(&parts);
            total_lines += line_count;
            println!("({} line(s)) placed on clipboard.", total_lines);
            process::exit(0);
        }
    }

    if cfg.paths.is_empty() {
        print!("{}", HELP);
        process::exit(0);
    }
    tr(cfg.trace, "PARSE", &format!("paths: {:?}", cfg.paths));

    // -----------------------------------------------------------------------
    // RESOLVE PATHS
    // -----------------------------------------------------------------------
    let current_dir = env::current_dir().unwrap_or_default();
    let files = pathutil::expand(&cfg.paths, cfg.recursive, &cfg.extensions, &current_dir);
    let count = files.len();
    tr(cfg.trace, "RESOLVE", &format!("{} file(s)", count));

    // -----------------------------------------------------------------------
    // FILE NAMES ONLY (--names): basenames, one per line, text only (no CF_HDROP)
    // -----------------------------------------------------------------------
    if cfg.names {
        let names: Vec<String> = files
            .iter()
            .filter_map(|f| {
                Path::new(f)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
            })
            .collect();
        let mut out = String::new();
        if cfg.append {
            let cur = clipboard::get_text().unwrap_or_default();
            if !cur.is_empty() {
                out.push_str(&cur);
                out.push('\n');
            }
        }
        out.push_str(&names.join("\n"));
        set_text_or_die(&out);
        println!("{} file name(s) placed on clipboard.", names.len());
        process::exit(0);
    }

    // -----------------------------------------------------------------------
    // EXPLICIT FILE-DROP ONLY (--f / --files)
    // -----------------------------------------------------------------------
    if cfg.as_filedrop {
        let mut list: Vec<String> = files.clone();
        if cfg.append {
            let (_, mut existing_files) = clipboard::get_snapshot();
            existing_files.extend(list);
            existing_files.sort();
            existing_files.dedup();
            list = existing_files;
        }
        if let Err(e) = clipboard::set_file_drop(&list) {
            eprintln!("Error: {}", e);
            process::exit(1);
        }
        println!(
            "{} file(s) placed on clipboard as Explorer file-drop.",
            list.len()
        );
        process::exit(0);
    }

    // Capture existing clipboard text & files for append
    let (clip_seed, drop_files) = if cfg.append {
        let (existing_text, mut existing_files) = clipboard::get_snapshot();
        existing_files.extend(files.iter().cloned());
        existing_files.sort();
        existing_files.dedup();
        clipboard::clear();
        (existing_text, existing_files)
    } else {
        (String::new(), files.clone())
    };

    // -----------------------------------------------------------------------
    // LLM BUNDLE + FILE-DROP (Default & --llm)
    // -----------------------------------------------------------------------
    if cfg.as_llm && !cfg.as_b64 && !cfg.as_data && !cfg.force_image {
        let is_default = cfg.fence == "`".repeat(3);

        let mut out = String::new();
        if cfg.append && !clip_seed.is_empty() {
            out.push_str(&clip_seed);
            out.push('\n');
        }
        if cfg.summary {
            out.push_str("This is only the first 128 bytes of the file contents\n\n");
        }
        bundle::stream_llm_bundle(
            &mut out,
            &files,
            &current_dir,
            &cfg.fence,
            is_default,
            cfg.trace,
            if cfg.summary { Some(128) } else { None },
        );
        let trimmed = out.trim_end_matches(['\r', '\n']);
        set_text_and_files_or_die(trimmed, &drop_files);
        if cfg.summary {
            println!(
                "Summary bundle (first 128 bytes, {} file(s)) placed on clipboard.",
                count
            );
        } else {
            println!("LLM bundle ({} file(s)) placed on clipboard.", count);
        }
        process::exit(0);
    }

    // -----------------------------------------------------------------------
    // RAW TEXT MODE (--raw) + FILE-DROP (Unfenced file contents)
    // -----------------------------------------------------------------------
    if cfg.raw && !cfg.as_b64 && !cfg.as_data && !cfg.force_image {
        let mut buf: Vec<String> = Vec::new();
        if cfg.append && !clip_seed.is_empty() {
            buf.push(clip_seed.clone());
        }
        for f in &files {
            if let Err(e) = onedrive::hydrate(f) {
                tr(cfg.trace, "RAW", &format!("{}: {}", f, e));
                continue;
            }
            let head = fs::read(f).unwrap_or_default();
            if textutil::is_binary_file(f, &head) {
                // PDFs/binary: Base64 text + CF_HDROP, never decoded as text.
                let mut b64 = String::new();
                imgutil::push_base64(&mut b64, &head);
                buf.push(b64);
                continue;
            }
            match Ok::<String, io::Error>(textutil::decode_bytes(&head)) {
                Ok(content) => {
                    tr(cfg.trace, "RAW", &format!("{} chars from {}", content.len(), f));
                    if !content.is_empty() {
                        buf.push(content);
                    }
                }
                Err(e) => tr(cfg.trace, "RAW", &format!("read failed {}: {}", f, e)),
            }
        }
        let joined = buf.join("\n");
        if !joined.is_empty() {
            set_text_and_files_or_die(&joined, &drop_files);
            println!("{} raw text file(s) placed on clipboard.", count);
        } else if !drop_files.is_empty() {
            if let Err(e) = clipboard::set_file_drop(&drop_files) {
                eprintln!("Error: {}", e);
                process::exit(1);
            }
            println!("{} file(s) placed on clipboard as Explorer file-drop.", count);
        } else {
            eprintln!("Clipboard is empty.");
        }
        process::exit(0);
    }

    // -----------------------------------------------------------------------
    // SINGLE IMAGE (--i, --b64, --data)
    // -----------------------------------------------------------------------
    let file = match files.first() {
        Some(f) => f.clone(),
        None => {
            eprintln!("No file for image mode.");
            process::exit(1);
        }
    };
    if let Err(e) = onedrive::hydrate(&file) {
        eprintln!("Error: {}", e);
        process::exit(1);
    }
    let data = match fs::read(&file) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("Error loading image: {}", e);
            process::exit(1);
        }
    };

    if cfg.as_b64 {
        let mut out = String::new();
        if cfg.append && !clip_seed.is_empty() {
            out.push_str(&clip_seed);
            out.push('\n');
        }
        imgutil::push_base64(&mut out, &data);
        set_text_and_files_or_die(&out, &drop_files);
        println!("File placed on clipboard as Base64.");
        process::exit(0);
    }

    if cfg.as_data {
        let mime_str = imgutil::mime(&file, cfg.fmt_override.as_deref());
        let mut out = String::new();
        if cfg.append && !clip_seed.is_empty() {
            out.push_str(&clip_seed);
            out.push('\n');
        }
        out.push_str("data:");
        out.push_str(mime_str);
        out.push_str(";base64,");
        imgutil::push_base64(&mut out, &data);
        set_text_and_files_or_die(&out, &drop_files);
        println!("File placed on clipboard as HTML Base64 data URI.");
        process::exit(0);
    }

    if textutil::is_binary_file(&file, &data) && !imgutil::is_image(&file) {
        // PDF/binary with no encoding flag: file-drop only.
        if let Err(e) = clipboard::set_file_drop(&drop_files) {
            eprintln!("Error: {}", e);
            process::exit(1);
        }
        println!("{} file(s) placed on clipboard as Explorer file-drop.", count);
        process::exit(0);
    }

    let ps = format!(
        "Add-Type -AssemblyName System.Drawing,System.Windows.Forms; \
         $b=[System.Drawing.Image]::FromFile('{}'); \
         [System.Windows.Forms.Clipboard]::SetImage($b)",
        file.replace('\'', "''")
    );
    match Command::new("powershell")
        .args(["-STA", "-NoProfile", "-NonInteractive", "-Command", &ps])
        .status()
    {
        Ok(s) if s.success() => println!("Image placed on clipboard."),
        _ => {
            eprintln!("Error: raw-image clipboard requires PowerShell fallback (unavailable).");
            process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::textutil::{decode_bytes, is_binary_file};

    #[test]
    fn decodes_utf16le_bom() {
        let mut b = vec![0xFF, 0xFE];
        for u in "héllo".encode_utf16() {
            b.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_bytes(&b), "héllo");
    }

    #[test]
    fn decodes_utf8_bom_and_cp1252() {
        assert_eq!(decode_bytes(&[0xEF, 0xBB, 0xBF, b'a']), "a");
        assert_eq!(decode_bytes(&[0x93, b'x', 0x94]), "\u{201C}x\u{201D}");
    }

    #[test]
    fn pdf_is_binary() {
        assert!(is_binary_file("a.pdf", b"%PDF-1.7"));
        assert!(is_binary_file("a.bin", b"%PDF-1.7"));
        assert!(!is_binary_file("a.txt", "héllo".as_bytes()));
    }
}
