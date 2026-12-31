//! clipin — Rust replica of clipin.ps1 (exact-behavior port + dual CF_HDROP / CF_UNICODETEXT)
//! Build: cargo build --release

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

const VERSION: &str = env!("CARGO_PKG_VERSION");

// ---------------------------------------------------------------------------
// WIN32 STDIN PIPE DETECTION
// ---------------------------------------------------------------------------
#[cfg(windows)]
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
// NON-WINDOWS STDIN DETECTION — piped or redirected input is any stdin that is
// not a terminal. Empty input counts as "no pipe" (like a Windows NUL device).
// ---------------------------------------------------------------------------
#[cfg(not(windows))]
mod stdin_pipe {
    use std::io::{self, IsTerminal, Read};

    #[derive(Debug, PartialEq, Eq)]
    pub enum StdinSource {
        Interactive,
        PipedText(String),
    }

    pub fn read_if_piped() -> StdinSource {
        if io::stdin().is_terminal() {
            return StdinSource::Interactive;
        }
        let mut buf = Vec::new();
        match io::stdin().read_to_end(&mut buf) {
            Ok(_) if !buf.is_empty() => StdinSource::PipedText(crate::textutil::decode_bytes(&buf)),
            _ => StdinSource::Interactive,
        }
    }
}

// ---------------------------------------------------------------------------
// WIN32 MULTI-FORMAT CLIPBOARD ENGINE
// ---------------------------------------------------------------------------
#[cfg(windows)]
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
// NON-WINDOWS CLIPBOARD — uses the system clipboard tools: pbcopy/pbpaste
// (macOS), wl-copy/wl-paste (Wayland), xclip or xsel (X11). Explorer-style
// file-drop (CF_HDROP) and raw images are Windows-only.
// ---------------------------------------------------------------------------
#[cfg(not(windows))]
mod clipboard {
    use std::io::{self, Write};
    use std::process::{Command, Stdio};

    struct Tool {
        copy: &'static [&'static str],
        paste: &'static [&'static str],
    }

    fn tools() -> Vec<Tool> {
        if cfg!(target_os = "macos") {
            return vec![Tool { copy: &["pbcopy"], paste: &["pbpaste"] }];
        }
        let mut v = Vec::new();
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            v.push(Tool { copy: &["wl-copy"], paste: &["wl-paste", "--no-newline"] });
        }
        v.push(Tool {
            copy: &["xclip", "-selection", "clipboard"],
            paste: &["xclip", "-selection", "clipboard", "-o"],
        });
        v.push(Tool {
            copy: &["xsel", "--clipboard", "--input"],
            paste: &["xsel", "--clipboard", "--output"],
        });
        v
    }

    fn no_tool_error() -> String {
        if cfg!(target_os = "macos") {
            "pbcopy is not available".to_string()
        } else {
            "no clipboard tool found; install wl-clipboard (Wayland) or xclip/xsel (X11)".to_string()
        }
    }

    /// Ok(true) = copied, Ok(false) = tool not installed, Err = tool failed.
    fn copy_with(args: &[&str], text: &str) -> Result<bool, String> {
        let mut child = match Command::new(args[0])
            .args(&args[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(format!("{}: {}", args[0], e)),
        };
        if let Some(mut stdin) = child.stdin.take() {
            // A tool may exit early; the exit status below reports that.
            let _ = stdin.write_all(text.as_bytes());
        }
        let status = child.wait().map_err(|e| format!("{}: {}", args[0], e))?;
        if status.success() {
            Ok(true)
        } else {
            Err(format!("{} failed ({})", args[0], status))
        }
    }

    pub fn set_text(text: &str) -> Result<(), String> {
        let mut last_err = None;
        for t in tools() {
            match copy_with(t.copy, text) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(no_tool_error))
    }

    pub fn set_file_drop(_paths: &[String]) -> Result<(), String> {
        Err("placing files on the clipboard is only supported on Windows; use -o=<file> to write the file list instead".into())
    }

    pub fn set_text_and_files(text: &str, paths: &[String]) -> Result<(), String> {
        if !paths.is_empty() {
            eprintln!("Warning: file-drop is Windows-only; copying text only.");
        }
        set_text(text)
    }

    fn paste_text() -> Option<String> {
        for t in tools() {
            if let Ok(out) = Command::new(t.paste[0])
                .args(&t.paste[1..])
                .stderr(Stdio::null())
                .output()
            {
                if out.status.success() {
                    return Some(String::from_utf8_lossy(&out.stdout).into_owned());
                }
            }
        }
        None
    }

    pub fn get_text() -> Result<String, String> {
        Ok(paste_text().unwrap_or_default())
    }

    pub fn get_snapshot() -> (String, Vec<String>) {
        (paste_text().unwrap_or_default(), Vec::new())
    }

    pub fn clear() {
        let _ = set_text("");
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
#[cfg_attr(not(windows), allow(dead_code))]
mod onedrive {
    use std::fs;
    use std::io::Read as _;
    #[cfg(windows)]
    use std::os::windows::fs::MetadataExt as _;

    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

    #[cfg(not(windows))]
    pub fn is_placeholder(_path: &str) -> bool {
        false
    }

    #[cfg(windows)]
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
                if let Ok(home) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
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
    use std::collections::{HashMap, HashSet};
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

    /// Options controlling path expansion. All default to the historical
    /// behaviour (respect .gitignore, include hidden files, unlimited
    /// depth, no size limits) so existing invocations are unchanged.
    pub struct ExpandOpts {
        pub recursive: bool,
        pub exts: Vec<String>,
        pub no_gitignore: bool,
        pub no_hidden: bool,
        pub max_depth: Option<usize>,
        pub exclude_patterns: Vec<String>,
        pub min_size: Option<u64>,
        pub max_size: Option<u64>,
        pub include_lockfiles: bool,
    }

    impl Default for ExpandOpts {
        fn default() -> Self {
            Self {
                recursive: false,
                exts: Vec::new(),
                no_gitignore: false,
                no_hidden: false,
                max_depth: None,
                exclude_patterns: Vec::new(),
                min_size: None,
                max_size: None,
                include_lockfiles: false,
            }
        }
    }

    fn is_literal_pattern(pat: &str) -> bool {
        !pat.contains('*') && !pat.contains('?')
    }

    /// True if any component *below* `root` starts with a dot. Only the
    /// relative part is checked so a hidden parent directory of the
    /// search root (e.g. `~/.config/proj`) does not hide everything.
    fn is_hidden_path(root: &Path, p: &Path) -> bool {
        let rel = p.strip_prefix(root).unwrap_or(p);
        rel.components().any(|c| {
            let s = c.as_os_str().to_string_lossy();
            s.starts_with('.') && s != "." && s != ".."
        })
    }

    fn depth_relative(root: &Path, p: &Path) -> usize {
        if let Ok(rel) = p.strip_prefix(root) {
            return rel.components().count();
        }
        // Fallback: count separators in the full path.
        p.to_string_lossy().split(['/', '\\']).count()
    }

    fn matches_size(p: &Path, min: Option<u64>, max: Option<u64>) -> bool {
        if min.is_none() && max.is_none() {
            return true;
        }
        let len = match fs::metadata(p) {
            Ok(m) => m.len(),
            Err(_) => return true,
        };
        if let Some(lo) = min {
            if len < lo {
                return false;
            }
        }
        if let Some(hi) = max {
            if len > hi {
                return false;
            }
        }
        true
    }

    /// Resolve patterns to absolute file paths.
    /// Returns `(files, explicit)` where `explicit` holds the canonical
    /// absolute paths of files that were *explicitly* requested (literal
    /// files or glob matches) as opposed to files merely discovered via a
    /// directory walk. The bundle uses this to avoid collapsing
    /// lockfiles/generated files that the user explicitly asked for.
    pub fn expand(
        patterns: &[String],
        opts: &ExpandOpts,
        current_dir: &Path,
    ) -> (Vec<String>, HashSet<String>) {
        let mut out: Vec<String> = Vec::new();
        let mut explicit: HashSet<String> = HashSet::new();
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
                if is_literal_pattern(p) {
                    let norm = p
                        .replace('\\', "/")
                        .trim_start_matches("./")
                        .trim_end_matches('/')
                        .to_string();
                    // "." (or "./") names the search root. Treating it as an
                    // explicit directory would un-ignore everything below it.
                    if !norm.is_empty() && norm != "." {
                        explicit_includes.push(norm);
                    }
                }
            }
        }
        // `--exclude=<pattern>` is an alias for `!<pattern>`.
        for ex in &opts.exclude_patterns {
            let norm = ex.replace('\\', "/");
            if let Ok(pat) = glob::Pattern::new(&norm) {
                excludes_glob.push(pat);
            }
            excludes_str.push(norm);
        }

        let cache = RefCell::new(GitignoreCache::new());

        let matches_ext = |p: &Path| -> bool {
            if opts.exts.is_empty() {
                return true;
            }
            let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
            opts.exts.iter().any(|x| x.eq_ignore_ascii_case(ext))
        };

        let is_excluded = |p: &Path, is_explicit_match: bool| -> bool {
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

            if opts.no_gitignore {
                return false;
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
                // A file the user named literally bypasses .gitignore
                // (e.g. `clipin Cargo.lock` works even when it is ignored).
                // Wildcard matches and walked files do NOT bypass it.
                if is_explicit_match {
                    ignored_by_gi = false;
                }
                // Files under a directory the user named explicitly (not
                // the search root ".") bypass .gitignore.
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
                // `--include-lockfiles` also bypasses .gitignore for
                // lockfiles/generated files discovered via recursion.
                if ignored_by_gi
                    && opts.include_lockfiles
                    && crate::llmfmt::is_generated(&p_str)
                {
                    ignored_by_gi = false;
                }
            }

            ignored_by_gi
        };

        for pat in includes {
            let p = Path::new(pat);
            let literal = is_literal_pattern(pat);
            if p.is_dir() {
                let g = if opts.recursive {
                    format!("{}/**/*", pat)
                } else {
                    format!("{}/*", pat)
                };
                if let Ok(it) = glob(&g) {
                    for e in it.flatten() {
                        if is_excluded(&e, false) {
                            continue;
                        }
                        if !e.is_file() || !matches_ext(&e) {
                            continue;
                        }
                        if opts.no_hidden && is_hidden_path(p, &e) {
                            continue;
                        }
                        if !matches_size(&e, opts.min_size, opts.max_size) {
                            continue;
                        }
                        if let Some(max_d) = opts.max_depth {
                            if depth_relative(p, &e) > max_d {
                                continue;
                            }
                        }
                        out.push(abs(&e));
                    }
                }
                continue;
            }

            let mut search_patterns = vec![pat.clone()];
            if opts.recursive && !literal {
                search_patterns.push(format!("**/{}", pat));
            }

            let mut matched = false;
            for gp in &search_patterns {
                let it = match glob(gp) {
                    Ok(it) => it,
                    Err(_) => continue,
                };
                for e in it.flatten() {
                    if is_excluded(&e, literal) {
                        continue;
                    }
                    if e.is_dir() {
                        if opts.recursive {
                            let g = format!("{}/**/*", e.display());
                            if let Ok(sub_it) = glob(&g) {
                                for sub_e in sub_it.flatten() {
                                    if is_excluded(&sub_e, false) {
                                        continue;
                                    }
                                    if !sub_e.is_file() || !matches_ext(&sub_e) {
                                        continue;
                                    }
                                    if opts.no_hidden && is_hidden_path(&e, &sub_e) {
                                        continue;
                                    }
                                    if !matches_size(&sub_e, opts.min_size, opts.max_size) {
                                        continue;
                                    }
                                    if let Some(max_d) = opts.max_depth {
                                        if depth_relative(&e, &sub_e) > max_d {
                                            continue;
                                        }
                                    }
                                    let a = abs(&sub_e);
                                    out.push(a.clone());
                                    explicit.insert(a);
                                    matched = true;
                                }
                            }
                        }
                    } else if e.is_file() {
                        // Literal file paths bypass the extension filter so
                        // `clipin Cargo.lock -e=rs` still copies Cargo.lock.
                        if !literal && !matches_ext(&e) {
                            continue;
                        }
                        if opts.no_hidden && !literal && is_hidden_path(current_dir, &e) {
                            continue;
                        }
                        if !matches_size(&e, opts.min_size, opts.max_size) {
                            continue;
                        }
                        let a = abs(&e);
                        out.push(a.clone());
                        explicit.insert(a);
                        matched = true;
                    }
                }
            }

            if !matched {
                // Fallback for literal paths the globber did not match
                // (e.g. no wildcard, unusual characters). Literal files
                // bypass the extension filter and .gitignore.
                if p.is_file() && !is_excluded(p, true) {
                    if !matches_size(p, opts.min_size, opts.max_size) {
                        eprintln!("No files matched: {} (outside --min-size/--max-size)", pat);
                    } else {
                        let a = abs(p);
                        out.push(a.clone());
                        explicit.insert(a);
                    }
                } else {
                    eprintln!("No files matched: {}", pat);
                }
            }
        }
        out.sort();
        out.dedup();
        (out, explicit)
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

// ---------------------------------------------------------------------------
// LLM BUNDLE FORMAT — manifest, per-file metadata, dedupe,
// token estimate/budget, symbol index, explicit omissions.
// ---------------------------------------------------------------------------
mod llmfmt {

    pub fn est_tokens(text: &str) -> usize {
        // Rough GPT-style estimate: ~4 chars/token, words as a floor.
        let by_chars = text.chars().count().div_ceil(4);
        let by_words = text.split_whitespace().count() * 4 / 3;
        by_chars.max(by_words)
    }

    pub fn sha256_hex(data: &[u8]) -> String {
        const K: [u32; 64] = [
            0x428a2f98,0x71374491,0xb5c0fbcf,0xe9b5dba5,0x3956c25b,0x59f111f1,0x923f82a4,0xab1c5ed5,
            0xd807aa98,0x12835b01,0x243185be,0x550c7dc3,0x72be5d74,0x80deb1fe,0x9bdc06a7,0xc19bf174,
            0xe49b69c1,0xefbe4786,0x0fc19dc6,0x240ca1cc,0x2de92c6f,0x4a7484aa,0x5cb0a9dc,0x76f988da,
            0x983e5152,0xa831c66d,0xb00327c8,0xbf597fc7,0xc6e00bf3,0xd5a79147,0x06ca6351,0x14292967,
            0x27b70a85,0x2e1b2138,0x4d2c6dfc,0x53380d13,0x650a7354,0x766a0abb,0x81c2c92e,0x92722c85,
            0xa2bfe8a1,0xa81a664b,0xc24b8b70,0xc76c51a3,0xd192e819,0xd6990624,0xf40e3585,0x106aa070,
            0x19a4c116,0x1e376c08,0x2748774c,0x34b0bcb5,0x391c0cb3,0x4ed8aa4a,0x5b9cca4f,0x682e6ff3,
            0x748f82ee,0x78a5636f,0x84c87814,0x8cc70208,0x90befffa,0xa4506ceb,0xbef9a3f7,0xc67178f2,
        ];
        let mut h: [u32; 8] = [
            0x6a09e667,0xbb67ae85,0x3c6ef372,0xa54ff53a,
            0x510e527f,0x9b05688c,0x1f83d9ab,0x5be0cd19,
        ];
        let bit_len = (data.len() as u64) * 8;
        let mut msg = data.to_vec();
        msg.push(0x80);
        while msg.len() % 64 != 56 { msg.push(0); }
        msg.extend_from_slice(&bit_len.to_be_bytes());
        for chunk in msg.chunks_exact(64) {
            let mut w = [0u32; 64];
            for i in 0..16 {
                w[i] = u32::from_be_bytes([chunk[i*4], chunk[i*4+1], chunk[i*4+2], chunk[i*4+3]]);
            }
            for i in 16..64 {
                let s0 = w[i-15].rotate_right(7) ^ w[i-15].rotate_right(18) ^ (w[i-15] >> 3);
                let s1 = w[i-2].rotate_right(17) ^ w[i-2].rotate_right(19) ^ (w[i-2] >> 10);
                w[i] = w[i-16].wrapping_add(s0).wrapping_add(w[i-7]).wrapping_add(s1);
            }
            let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
                (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
            for i in 0..64 {
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let ch = (e & f) ^ ((!e) & g);
                let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let maj = (a & b) ^ (a & c) ^ (b & c);
                let t2 = s0.wrapping_add(maj);
                hh = g; g = f; f = e; e = d.wrapping_add(t1);
                d = c; c = b; b = a; a = t1.wrapping_add(t2);
            }
            for (i, v) in [a, b, c, d, e, f, g, hh].iter().enumerate() {
                h[i] = h[i].wrapping_add(*v);
            }
        }
        h.iter().map(|x| format!("{:08x}", x)).collect()
    }

    /// True for dependency lockfiles (case-insensitive basename match).
    /// These are large, machine-generated files that are collapsed by
    /// default in multi-file bundles unless explicitly requested or
    /// `--include-lockfiles` is given.
    pub fn is_lockfile(path: &str) -> bool {
        // Split on both separators so Windows paths work on any host OS.
        let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let name = base.to_ascii_lowercase();
        matches!(name.as_str(),
            "cargo.lock" | "package-lock.json" | "yarn.lock" | "pnpm-lock.yaml"
            | "bun.lockb" | "deno.lock" | "composer.lock" | "poetry.lock"
            | "gemfile.lock" | "go.sum" | "flake.lock" | "uv.lock"
            | "pipfile.lock" | "mix.lock" | "pubspec.lock"
            | "terraform.lock.hcl" | "helm.lock")
    }

    pub fn is_generated(path: &str) -> bool {
        if is_lockfile(path) {
            return true;
        }
        let name = std::path::Path::new(path)
            .file_name().and_then(|n| n.to_str()).unwrap_or("")
            .to_ascii_lowercase();
        name.ends_with(".min.js") || name.ends_with(".min.css")
            || name.ends_with(".map")
    }

    // -----------------------------------------------------------------------
    // SYMBOL INDEX (used only by --symbols). Line-based and best-effort:
    // covers Rust, Python, JS/TS, Go and struct/enum/class declarations.
    // Nesting follows brace depth (indentation for Python).
    // -----------------------------------------------------------------------

    #[derive(Clone, Debug, PartialEq)]
    pub struct Sym {
        pub kind: &'static str,
        pub name: String,
        pub sig: String,
        pub line: usize,
        pub end: usize,
        pub depth: usize,
        pub doc: Option<String>,
        /// Meaningful attributes such as `cfg(windows)` or `test`, comma-joined.
        pub attrs: String,
    }

    const KEYWORDS: &[(&str, &str)] = &[
        ("fn", "fn"),
        ("def", "fn"),
        ("func", "fn"),
        ("function", "fn"),
        ("struct", "struct"),
        ("class", "class"),
        ("enum", "enum"),
        ("trait", "trait"),
        ("interface", "interface"),
        ("mod", "mod"),
        ("type", "type"),
        ("const", "const"),
        ("static", "static"),
        ("macro_rules!", "macro"),
    ];

    const MODIFIERS: &[&str] = &[
        "pub", "pub(crate)", "pub(super)", "pub(self)", "export", "default",
        "async", "unsafe", "extern", "private", "protected", "public",
    ];

    fn split_word(s: &str) -> (&str, &str) {
        match s.find(char::is_whitespace) {
            Some(i) => (&s[..i], s[i..].trim_start()),
            None => (s, ""),
        }
    }

    fn strip_modifiers(mut s: &str) -> &str {
        loop {
            let (word, rest) = split_word(s);
            if !rest.is_empty() && MODIFIERS.iter().any(|m| *m == word) {
                s = rest;
            } else {
                return s;
            }
        }
    }

    /// Returns (kind, name) when the trimmed line starts a declaration.
    fn decl_kind_name(trimmed: &str) -> Option<(&'static str, String)> {
        let first = trimmed.chars().next()?;
        if matches!(first, '/' | '#' | '*' | '"' | '\'' | '@' | '}' | ')' | ']') {
            return None;
        }
        let mut s = strip_modifiers(trimmed);
        if s.starts_with("const fn ") {
            s = &s["const ".len()..];
        }
        let (word, rest) = split_word(s);
        let kind: &'static str = if word == "impl" || word.starts_with("impl<") {
            "impl"
        } else {
            KEYWORDS.iter().find(|e| e.0 == word)?.1
        };
        let mut rest = rest.trim_start();
        if let Some(r) = rest.strip_prefix("mut ") {
            rest = r;
        }
        if rest.starts_with('(') {
            // Go method receiver: func (r *T) Name(
            rest = match rest.find(')') {
                Some(i) => rest[i + 1..].trim_start(),
                None => rest,
            };
        }
        let name: String = if kind == "impl" {
            rest.trim_end_matches('{').trim().to_string()
        } else {
            rest.chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect()
        };
        if name.is_empty() {
            None
        } else {
            Some((kind, name))
        }
    }

    /// Declaration text without the body opener or trailing punctuation.
    fn signature(trimmed: &str) -> String {
        let s = trimmed.trim_end();
        let s = s.trim_end_matches('{').trim_end();
        let s = s.trim_end_matches(';').trim_end();
        let s = s.strip_suffix(':').unwrap_or(s); // Python "def f():"
        const MAX: usize = 120;
        if s.chars().count() > MAX {
            let cut: String = s.chars().take(MAX - 3).collect();
            format!("{}...", cut.trim_end())
        } else {
            s.to_string()
        }
    }

    /// Net `{` and `}` counts on one line, ignoring strings, char literals
    /// and `//` comments (best-effort).
    fn brace_net(line: &str) -> (usize, usize) {
        let b = line.as_bytes();
        let (mut opens, mut closes) = (0usize, 0usize);
        let mut in_str = false;
        let mut i = 0usize;
        while i < b.len() {
            let c = b[i];
            if in_str {
                if c == b'\\' {
                    i += 2;
                    continue;
                }
                if c == b'"' {
                    in_str = false;
                }
            } else if c == b'"' {
                in_str = true;
            } else if c == b'\'' {
                if i + 2 < b.len() && b[i + 2] == b'\'' {
                    i += 3;
                    continue;
                }
                if i + 1 < b.len() && b[i + 1] == b'\\' {
                    if let Some(off) = b[i + 2..].iter().position(|&x| x == b'\'') {
                        i += 2 + off + 1;
                        continue;
                    }
                }
            } else if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
                break;
            } else if c == b'{' {
                opens += 1;
            } else if c == b'}' {
                closes += 1;
            }
            i += 1;
        }
        (opens, closes)
    }

    /// Last line (1-based) of a brace-delimited declaration starting at `start`.
    fn brace_end(lines: &[&str], start: usize) -> usize {
        let mut bal: isize = 0;
        let mut seen = false;
        for (j, line) in lines.iter().enumerate().skip(start) {
            let (o, c) = brace_net(line);
            if o > 0 {
                seen = true;
            }
            bal += o as isize - c as isize;
            if seen && bal <= 0 {
                return j + 1;
            }
            if !seen && line.trim_end().ends_with(';') {
                return j + 1;
            }
        }
        start + 1
    }

    /// Last line (1-based) of an indentation-delimited (Python) declaration.
    fn python_end(lines: &[&str], start: usize, indent: usize) -> usize {
        let mut last = start + 1;
        for (j, line) in lines.iter().enumerate().skip(start + 1) {
            if line.trim().is_empty() {
                continue;
            }
            let ind = line.len() - line.trim_start().len();
            if ind <= indent {
                break;
            }
            last = j + 1;
        }
        last
    }

    /// Nearest `///` or `//!` doc summary above a declaration.
    fn doc_above(lines: &[&str], i: usize) -> Option<String> {
        let mut found: Option<String> = None;
        let mut j = i;
        while j > 0 {
            j -= 1;
            let t = lines[j].trim();
            if t.starts_with("#[") {
                continue;
            }
            match t.strip_prefix("///").or_else(|| t.strip_prefix("//!")) {
                Some(body) => {
                    let body = body.trim();
                    if !body.is_empty() {
                        found = Some(body.to_string());
                    }
                }
                None => break,
            }
        }
        found
    }

    /// Keep only attributes that change what a declaration means: `cfg(...)` and `test`.
    fn attr_tag(trimmed: &str) -> Option<String> {
        let body = trimmed
            .strip_prefix("#[")
            .or_else(|| trimmed.strip_prefix("#!["))?;
        let body = body.rfind(']').map(|i| &body[..i]).unwrap_or(body).trim();
        if body == "test" || body.starts_with("cfg(") {
            Some(body.to_string())
        } else {
            None
        }
    }

    pub fn extract_symbols(text: &str, ext: &str) -> Vec<Sym> {
        let lines: Vec<&str> = text.lines().collect();
        let python = ext.eq_ignore_ascii_case("py");
        let mut out = Vec::new();
        let mut depth = 0usize;
        // Line spans (1-based, inclusive) of function bodies. Declarations inside
        // them are locals, not part of the file's index, so they are skipped.
        let mut bodies: Vec<(usize, usize)> = Vec::new();
        // Attributes waiting for the declaration they belong to.
        let mut attrs: Vec<String> = Vec::new();
        for (i, raw) in lines.iter().enumerate() {
            let trimmed = raw.trim_start();
            let indent = raw.len() - trimmed.len();
            let cur_depth = if python { indent / 4 } else { depth };
            let line_no = i + 1;
            if trimmed.starts_with("#[") || trimmed.starts_with("#![") {
                if let Some(tag) = attr_tag(trimmed) {
                    attrs.push(tag);
                }
            } else if let Some((kind, name)) = decl_kind_name(trimmed) {
                let inside = bodies.iter().any(|&(s, e)| line_no > s && line_no <= e);
                if !inside {
                    let end = if python {
                        python_end(&lines, i, indent)
                    } else {
                        brace_end(&lines, i)
                    };
                    // A bodyless one-line declaration (`fn f();`) has no span to hide.
                    if kind == "fn" && end > line_no {
                        bodies.push((line_no, end));
                    }
                    out.push(Sym {
                        kind,
                        name,
                        sig: signature(trimmed),
                        line: line_no,
                        end,
                        depth: cur_depth.min(8),
                        doc: doc_above(&lines, i),
                        attrs: attrs.join(", "),
                    });
                }
                attrs.clear();
            } else if !trimmed.is_empty() && !trimmed.starts_with("//") {
                attrs.clear();
            }
            if !python {
                let (o, c) = brace_net(raw);
                depth = (depth + o).saturating_sub(c);
            }
        }
        out
    }

    /// Render symbols at a detail level: 1 = names, 2 = signatures, 3 = full
    /// (adds doc summary and line span). Returns (text, matching count).
    /// Output is an outline: nesting is shown by indenting the whole row.
    pub fn render_symbols(syms: &[Sym], level: u8, max: usize, kinds: &[String]) -> (String, usize) {
        let picked: Vec<&Sym> = syms
            .iter()
            .filter(|s| kinds.is_empty() || kinds.iter().any(|k| k.eq_ignore_ascii_case(s.kind)))
            .collect();
        let total = picked.len();
        let shown: &[&Sym] = &picked[..total.min(max)];
        if shown.is_empty() {
            return ("  (no symbols found)\n".to_string(), 0);
        }
        let lw = shown.iter().map(|s| s.line.to_string().len()).max().unwrap_or(1);
        let kw = shown.iter().map(|s| s.kind.len()).max().unwrap_or(2);
        // Columns before the text of a row: "  L" + line number + "  ".
        let pad = " ".repeat(lw + 5);
        let mut out = String::new();

        let mut counts: Vec<(&str, usize)> = Vec::new();
        for s in &picked {
            match counts.iter().position(|c| c.0 == s.kind) {
                Some(i) => counts[i].1 += 1,
                None => counts.push((s.kind, 1)),
            }
        }
        let summary: Vec<String> = counts.iter().map(|(k, n)| format!("{} {}", k, n)).collect();
        out.push_str(&format!("  by kind: {}\n", summary.join(", ")));

        for s in shown {
            let ind = "  ".repeat(s.depth);
            let tag = if s.attrs.is_empty() {
                String::new()
            } else {
                format!("  [{}]", s.attrs)
            };
            if level <= 1 {
                out.push_str(&format!(
                    "  L{:>w$}  {}{:<kw$} {}{}\n",
                    s.line, ind, s.kind, s.name, tag, w = lw, kw = kw
                ));
            } else {
                out.push_str(&format!("  L{:>w$}  {}{}{}\n", s.line, ind, s.sig, tag, w = lw));
                if level >= 3 {
                    if let Some(d) = &s.doc {
                        out.push_str(&format!("{}{}  doc: {}\n", pad, ind, d));
                    }
                    let n = s.end - s.line + 1;
                    out.push_str(&format!(
                        "{}{}  lines {}-{} ({} line{})\n",
                        pad,
                        ind,
                        s.line,
                        s.end,
                        n,
                        if n == 1 { "" } else { "s" }
                    ));
                }
            }
        }
        if total > shown.len() {
            out.push_str(&format!(
                "  ... {} more (raise with --symbol-max=<n>)\n",
                total - shown.len()
            ));
        }
        (out, total)
    }

    pub fn with_line_numbers(text: &str) -> String {
        let width = text.lines().count().to_string().len();
        text.lines().enumerate()
            .map(|(i, l)| format!("{:>width$} | {}", i + 1, l, width = width))
            .collect::<Vec<_>>().join("\n")
    }
}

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

    #[derive(Clone)]
    pub struct SymbolOpts {
        pub level: u8,
        pub max: usize,
        pub kinds: Vec<String>,
    }

    pub struct BundleOpts {
        pub line_numbers: bool,
        pub manifest: bool,
        pub max_tokens: Option<usize>,
        pub include_generated: bool,
        pub exclude_generated: bool,
        pub dedupe: bool,
        pub symbols: Option<SymbolOpts>,
        pub skip_binary: bool,
        pub normalize_eol: bool,
        pub full_paths: bool,
        pub max_total_bytes: Option<usize>,
    }

    /// Summary of a bundle build, used for status output, `--dry-run`
    /// previews and `--verify` checks.
    pub struct BundleStats {
        pub included: usize,
        pub omitted: Vec<String>,
        pub total_bytes: usize,
        pub tokens: usize,
    }

    pub fn stream_llm_bundle(
        out: &mut String,
        files: &[String],
        explicit: &std::collections::HashSet<String>,
        current_dir: &Path,
        base_fence: &str,
        is_default_fence: bool,
        trace: bool,
        max_bytes: Option<usize>,
        opts: &BundleOpts,
    ) -> BundleStats {
        let mut emitted = 0usize;
        let mut omitted: Vec<String> = Vec::new();
        let mut seen_hashes: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut manifest_rows: Vec<String> = Vec::new();
        let mut total_bytes = 0usize;
        // Body is built separately so the manifest can head the bundle.
        let mut body = String::new();
        let real_out = out;
        let out = &mut body;

        for f in files {
            let name = if opts.full_paths {
                f.clone()
            } else {
                crate::get_relative_name(f, current_dir)
            };
            // Lockfiles/generated files are collapsed by default in
            // multi-file bundles, but never when the user explicitly
            // requested the file or passed --include-lockfiles. This is
            // the fix for `clipin Cargo.lock` (or `clipin Cargo.toml
            // Cargo.lock`) silently dropping Cargo.lock from the text.
            if crate::llmfmt::is_generated(f) && !opts.include_generated {
                let is_explicit = explicit.contains(f);
                if opts.exclude_generated || (!is_explicit && files.len() > 1) {
                    omitted.push(format!("{} (generated/lockfile, collapsed)", name));
                    continue;
                }
            }
            if opts.dedupe {
                if let Ok(raw) = fs::read(f) {
                    let hash = crate::llmfmt::sha256_hex(&raw);
                    if let Some(first) = seen_hashes.get(&hash) {
                        omitted.push(format!("{} (identical to {})", name, first));
                        continue;
                    }
                    seen_hashes.insert(hash, name.clone());
                }
            }
            if let Some(budget) = opts.max_tokens {
                if crate::llmfmt::est_tokens(out) >= budget {
                    omitted.push(format!("{} (token budget {} reached)", name, budget));
                    continue;
                }
            }
            if let Some(budget) = opts.max_total_bytes {
                if out.len() >= budget {
                    omitted.push(format!("{} (byte budget {} reached)", name, budget));
                    continue;
                }
            }

            let head: Vec<u8> = fs::File::open(f)
                .and_then(|fh| {
                    let mut b = Vec::new();
                    fh.take(8192).read_to_end(&mut b)?;
                    Ok(b)
                })
                .unwrap_or_default();
            if imgutil::is_image(f) || crate::textutil::is_binary_file(f, &head) {
                if opts.skip_binary {
                    omitted.push(format!("{} (binary, skipped via --skip-binary)", name));
                    continue;
                }
                if opts.symbols.is_some() {
                    omitted.push(format!("{} (binary, no symbols)", name));
                    continue;
                }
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
                        total_bytes += raw.len();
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

                        let content = if opts.normalize_eol {
                            content.replace("\r\n", "\n")
                        } else {
                            content
                        };
                        let lines = content.lines().count();
                        total_bytes += content.len();
                        manifest_rows.push(format!(
                            "- {} ({}, {} lines, {} bytes, ~{} tokens, sha256:{})",
                            name, ext, lines, content.len(),
                            crate::llmfmt::est_tokens(&content),
                            &crate::llmfmt::sha256_hex(content.as_bytes())[..12]
                        ));
                        out.push_str(&name);
                        out.push('\n');
                        if let Some(sym) = &opts.symbols {
                            // Symbols mode: declarations only, file body is never emitted.
                            let found = crate::llmfmt::extract_symbols(&content, ext);
                            let (body, total) =
                                crate::llmfmt::render_symbols(&found, sym.level, sym.max, &sym.kinds);
                            let detail = match sym.level {
                                1 => "names",
                                3 => "full",
                                _ => "sigs",
                            };
                            out.push_str(&format!("  {} symbol(s), detail: {}\n", total, detail));
                            out.push_str(&body);
                            continue;
                        }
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
                        if opts.line_numbers {
                            out.push_str(&crate::llmfmt::with_line_numbers(&content));
                            out.push('\n');
                        } else {
                            out.push_str(&content);
                        }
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
                    Err(e) => {
                        omitted.push(format!("{} ({})", name, e));
                        crate::tr(trace, "SKIP", &format!("{}: {}", f, e));
                    }
                }
            }
        }
        let body = std::mem::take(out);
        let mut final_out = String::new();
        if opts.manifest {
            final_out.push_str("# clipin bundle\n");
            final_out.push_str(&format!(
                "files: {} included, {} omitted | {} bytes | ~{} tokens\n",
                emitted, omitted.len(), total_bytes,
                crate::llmfmt::est_tokens(&body),
            ));
            for row in &manifest_rows {
                final_out.push_str(row);
                final_out.push('\n');
            }
            final_out.push('\n');
        }
        final_out.push_str(&body);
        if !omitted.is_empty() {
            final_out.push_str("\n\n## omitted\n");
            for o in &omitted {
                final_out.push_str("- ");
                final_out.push_str(o);
                final_out.push('\n');
            }
        }
        let tokens = crate::llmfmt::est_tokens(&final_out);
        real_out.push_str(&final_out);
        BundleStats {
            included: emitted,
            omitted,
            total_bytes,
            tokens,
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
    line_numbers: bool,
    no_manifest: bool,
    max_tokens: Option<usize>,
    paths: Vec<String>,
    cwd: bool,
    // --- UX / output control (all opt-in; defaults preserve old behaviour)
    include_lockfiles: bool,
    exclude_lockfiles: bool,
    dry_run: bool,
    print_stdout: bool,
    output_file: Option<String>,
    quiet: bool,
    verbose: bool,
    version: bool,
    clear: bool,
    info: bool,
    verify: bool,
    no_hdrop: bool,
    excludes: Vec<String>,
    no_gitignore: bool,
    no_hidden: bool,
    max_depth: Option<usize>,
    max_files: Option<usize>,
    max_bytes: Option<usize>,
    min_size: Option<u64>,
    max_size: Option<u64>,
    skip_binary: bool,
    no_dedupe: bool,
    symbols: bool,
    symbol_level: u8,
    symbol_max: usize,
    symbol_kinds: Vec<String>,
    symbol_opts_given: bool,
    full_paths: bool,
    normalize_eol: bool,
    sort_by: Option<String>,
    reverse: bool,
    count_only: bool,
    size_only: bool,
}

/// Parse a byte size with optional suffix (`1024`, `1K`, `1KB`, `2M`, `1G`).
/// Returns `None` on invalid input.
fn parse_size(s: &str) -> Option<u64> {
    let t = s.trim().to_ascii_lowercase();
    if t.is_empty() {
        return None;
    }
    let (num_part, mult): (&str, u64) = if let Some(n) = t.strip_suffix("gib") {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = t.strip_suffix("gb") {
        (n, 1000 * 1000 * 1000)
    } else if let Some(n) = t.strip_suffix("g") {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = t.strip_suffix("mib") {
        (n, 1024 * 1024)
    } else if let Some(n) = t.strip_suffix("mb") {
        (n, 1000 * 1000)
    } else if let Some(n) = t.strip_suffix("m") {
        (n, 1024 * 1024)
    } else if let Some(n) = t.strip_suffix("kib") {
        (n, 1024)
    } else if let Some(n) = t.strip_suffix("kb") {
        (n, 1000)
    } else if let Some(n) = t.strip_suffix("k") {
        (n, 1024)
    } else if let Some(n) = t.strip_suffix("b") {
        (n, 1)
    } else {
        (t.as_str(), 1)
    };
    let n: u64 = num_part.trim().parse().ok()?;
    Some(n.saturating_mul(mult))
}

#[cfg_attr(not(test), allow(dead_code))]
fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut i = 0usize;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", n, UNITS[i])
    } else {
        format!("{:.1} {}", v, UNITS[i])
    }
}

fn parse() -> Cfg {
    let mut c = Cfg {
        as_llm: true, // Default mode is LLM now
        symbol_level: 2,
        symbol_max: 200,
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
            "--lines" => c.line_numbers = true,
            "--no-manifest" => c.no_manifest = true,
            "--manifest" => c.no_manifest = false,
            "--include-lockfiles" | "--include-generated" | "--force" => {
                c.include_lockfiles = true;
            }
            "--exclude-lockfiles" | "--exclude-generated" => {
                c.exclude_lockfiles = true;
            }
            "--dry-run" | "--list" | "--preview" => c.dry_run = true,
            "--print" | "--stdout" => c.print_stdout = true,
            "--quiet" | "-q" => c.quiet = true,
            "--verbose" | "-v" => c.verbose = true,
            "--version" | "-V" => c.version = true,
            "--clear" => c.clear = true,
            "--info" => c.info = true,
            "--verify" => c.verify = true,
            "--no-hdrop" | "--text-only" => c.no_hdrop = true,
            "--no-gitignore" => c.no_gitignore = true,
            "--no-hidden" => c.no_hidden = true,
            "--hidden" => c.no_hidden = false,
            "--skip-binary" => c.skip_binary = true,
            "--no-dedupe" => c.no_dedupe = true,
            "--dedupe" => c.no_dedupe = false,
            "--symbols" => c.symbols = true,
            "--no-symbols" => c.symbols = false,
            "--full-paths" | "--absolute" => c.full_paths = true,
            "--relative" => c.full_paths = false,
            "--normalize" | "--normalize-eol" => c.normalize_eol = true,
            "--reverse" => c.reverse = true,
            "--count" => c.count_only = true,
            "--size" => c.size_only = true,
            s if s.starts_with("--max-tokens=") => {
                c.max_tokens = s[13..].parse().ok();
            }
            s if s.starts_with("--max-tokens:") => {
                c.max_tokens = s[13..].parse().ok();
            }
            s if s.starts_with("--fence:") => c.fence = s[8..].to_string(),
            s if s.starts_with("--fence=") => c.fence = s[8..].to_string(),
            s if s.starts_with("--ext=") => {
                c.extensions.extend(
                    s[6..]
                        .split(',')
                        .map(|x| x.trim().trim_start_matches('.').to_string()),
                );
            }
            s if s.starts_with("--ext:") => {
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
            s if s.starts_with("-e:") => {
                c.extensions.extend(
                    s[3..]
                        .split(',')
                        .map(|x| x.trim().trim_start_matches('.').to_string()),
                );
            }
            s if s.starts_with("--fmt:") => {
                c.fmt_override = Some(s[6..].trim().trim_start_matches('.').to_lowercase());
            }
            s if s.starts_with("--fmt=") => {
                c.fmt_override = Some(s[6..].trim().trim_start_matches('.').to_lowercase());
            }
            s if s.starts_with("--exclude=") => {
                c.excludes.push(s[10..].to_string());
            }
            s if s.starts_with("--exclude:") => {
                c.excludes.push(s[10..].to_string());
            }
            s if s.starts_with("--output=") => {
                c.output_file = Some(s[9..].to_string());
            }
            s if s.starts_with("--output:") => {
                c.output_file = Some(s[9..].to_string());
            }
            s if s.starts_with("-o=") => {
                c.output_file = Some(s[3..].to_string());
            }
            s if s.starts_with("-o:") => {
                c.output_file = Some(s[3..].to_string());
            }
            s if s.starts_with("--max-depth=") => {
                c.max_depth = s[12..].parse().ok();
            }
            s if s.starts_with("--max-depth:") => {
                c.max_depth = s[12..].parse().ok();
            }
            s if s.starts_with("--max-files=") => {
                c.max_files = s[12..].parse().ok();
            }
            s if s.starts_with("--max-files:") => {
                c.max_files = s[12..].parse().ok();
            }
            s if s.starts_with("--max-bytes=") => {
                c.max_bytes = parse_size(&s[12..]).map(|v| v as usize);
            }
            s if s.starts_with("--max-bytes:") => {
                c.max_bytes = parse_size(&s[12..]).map(|v| v as usize);
            }
            s if s.starts_with("--min-size=") => {
                c.min_size = parse_size(&s[11..]);
            }
            s if s.starts_with("--min-size:") => {
                c.min_size = parse_size(&s[11..]);
            }
            s if s.starts_with("--max-size=") => {
                c.max_size = parse_size(&s[11..]);
            }
            s if s.starts_with("--max-size:") => {
                c.max_size = parse_size(&s[11..]);
            }
            s if s.starts_with("--sort=") => {
                c.sort_by = Some(s[7..].to_ascii_lowercase());
            }
            s if s.starts_with("--sort:") => {
                c.sort_by = Some(s[7..].to_ascii_lowercase());
            }
            s if kv(s, "--symbols").is_some() => {
                c.symbols = true;
                let v = kv(s, "--symbols").unwrap_or("");
                match parse_detail(v) {
                    Some(l) => c.symbol_level = l,
                    None => eprintln!("Warning: unknown symbol detail '{}' (use names, sigs or full)", v),
                }
            }
            s if kv(s, "--symbol-detail").is_some() => {
                c.symbol_opts_given = true;
                let v = kv(s, "--symbol-detail").unwrap_or("");
                match parse_detail(v) {
                    Some(l) => c.symbol_level = l,
                    None => eprintln!("Warning: unknown symbol detail '{}' (use names, sigs or full)", v),
                }
            }
            s if kv(s, "--symbol-max").is_some() => {
                c.symbol_opts_given = true;
                let v = kv(s, "--symbol-max").unwrap_or("");
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => c.symbol_max = n,
                    _ => eprintln!("Warning: --symbol-max needs a positive number (got '{}')", v),
                }
            }
            s if kv(s, "--symbol-kinds").is_some() => {
                c.symbol_opts_given = true;
                c.symbol_kinds = kv(s, "--symbol-kinds")
                    .unwrap_or("")
                    .split(',')
                    .map(|k| normalize_kind(k.trim()))
                    .filter(|k| !k.is_empty())
                    .collect();
            }
            s if s.starts_with("--") => {
                eprintln!("Warning: unknown flag '{}' (ignored)", s);
            }
            s => c.paths.push(s.to_string()),
        }
    }
    c
}

/// `key=value` or `key:value` flag form; returns the value part.
fn kv<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(key)?;
    rest.strip_prefix('=').or_else(|| rest.strip_prefix(':'))
}

fn parse_detail(v: &str) -> Option<u8> {
    match v.trim().to_ascii_lowercase().as_str() {
        "names" | "name" | "1" => Some(1),
        "sigs" | "sig" | "signatures" | "2" => Some(2),
        "full" | "3" => Some(3),
        _ => None,
    }
}

fn normalize_kind(k: &str) -> String {
    let k = k.to_ascii_lowercase();
    if matches!(k.as_str(), "def" | "func" | "function") {
        "fn".to_string()
    } else {
        k
    }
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

  MODES
    --l --llm             Bundle file(s) with fenced-block markers + file-drop (DEFAULT)
    --tx --text           Alias for --llm
    --raw                 Use raw text mode (unfenced file contents) + file-drop
    --f --file / --files  Copy as Explorer file-drop only
    --names               Copy only file name(s), one per line (text only)
    --summary             LLM bundle with only the first 128 bytes of each file
    --i --image           Force image mode (ignore extension)
    --b --b64             Encode image/PDF as Base64 text
    --d --data            Encode image/PDF as HTML base64 data URI

  OUTPUT
    --a --append          Append to clipboard (prepend existing content)
    --p --paths           Treat piped stdin lines as file paths to bundle/copy
    --print --stdout      Print the bundle to stdout instead of the clipboard
    --output=<file> -o=.. Write the bundle to a file instead of the clipboard
    --dry-run --list      Preview what would be copied without touching the clipboard
    --count               Print only the resolved file count
    --size                Print only the total byte size of resolved files
    --quiet -q            Suppress status messages (errors still go to stderr)
    --verbose -v          Show per-file included/omitted details
    --verify              Read the clipboard back and verify the copy
    --no-hdrop --text-only  Text only; do not set CF_HDROP (Explorer file-drop)
    --clear               Clear the clipboard and exit
    --info                Show current clipboard info and exit
    --version -V          Show version and exit
    --h --help            Show this message
    --t --trace           Debug trace output

  FILTERING
    --r --recursive       Recursive directory expansion
    -e=.., --ext=..       Filter by multiple extensions (comma-separated, e.g., -e=rs,toml)
                          Literal file paths always bypass this filter, so
                          `clipin Cargo.lock -e=rs` still copies Cargo.lock.
    --exclude=<pattern>   Exclude a path or glob (repeatable; alias for !<pattern>)
    ![path]               Exclude path or glob pattern (e.g., !obj\)
    --no-gitignore        Include files ignored by .gitignore
    --no-hidden           Exclude dotfiles/dotdirs (default includes them)
    --max-depth=<n>       Limit recursion depth for directory walks
    --max-files=<n>       Copy at most <n> files
    --max-bytes=<size>    Stop adding files once the bundle reaches <size> (e.g., 1M)
    --min-size=<size>     Only include files at least <size> (e.g., 1K)
    --max-size=<size>     Only include files at most <size> (e.g., 1M)
    --skip-binary         Omit binary files instead of Base64-encoding them
    --sort=<order>        Sort files: name (default) | size | mtime
    --reverse             Reverse the file order

  LOCKFILES / GENERATED FILES
    Lockfiles (Cargo.lock, package-lock.json, ...) and minified files are
    collapsed in multi-file bundles by default, but a lockfile you name
    explicitly is always included:
      clipin Cargo.lock                 # always works
      clipin Cargo.toml Cargo.lock      # both included
      clipin . -r                       # Cargo.lock collapsed (listed as omitted)
    --include-lockfiles --include-generated --force
                          Include lockfiles/generated files even when
                          discovered via recursion
    --exclude-lockfiles --exclude-generated
                          Exclude lockfiles/generated files even when
                          explicitly requested

  BUNDLE FORMAT
    --fmt:<ext>           Override declared MIME type for --data output
                            (png | jpg | bmp | gif | tif) — label only, does
                            not re-encode pixel data
    --fence:<chars>       Fence marker series (default: 3 backticks)
    --lines               Number lines inside each fenced block
    --no-manifest         Omit the bundle manifest header
    --max-tokens=<n>      Stop adding files once ~n tokens are bundled
    --no-dedupe           Include identical files instead of deduping them
    SYMBOLS (declarations only; file contents are not included)
    --symbols             Symbol index per file (detail: sigs)
    --symbols=<level>     Detail level: names | sigs | full (or 1 | 2 | 3)
    --symbol-detail=<l>   Same as --symbols=<level>
    --symbol-max=<n>      Max symbols shown per file (default 200)
    --symbol-kinds=<k,..> Only these kinds: fn, struct, enum, trait, impl, mod,
                          type, const, static, class, interface, macro
    --no-symbols          Do not output symbols (default)
    --full-paths --absolute  Use absolute paths in bundle headers
    --normalize --normalize-eol  Convert CRLF to LF in bundled text

  EXAMPLES
    clipin src\ -r -e=rs,toml      # Recursively bundle Rust and TOML files
    clipin Cargo.lock              # Copy Cargo.lock as an LLM fenced block
    clipin Cargo.toml Cargo.lock   # Both files included (explicit lockfile)
    clipin . -r --include-lockfiles  # Include lockfiles found by recursion
    clipin . -r --dry-run          # Preview what would be copied
    clipin notes.md --print        # Print the bundle to stdout
    clipin report.pdf spec.docx -f # Two files -> Explorer file-drop
    clipin a.txt b.txt --names     # Copy only "a.txt\nb.txt" to the clipboard
    clipin logo.png --b64          # Image as a Base64 string
    clipin logo.png --data         # Image as an HTML data URI
    clipin diagram.png             # Raw image onto the clipboard
    git log --oneline -20 | clipin # Pipe text to the clipboard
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

/// Print a status line unless `--quiet` is set.
fn status(quiet: bool, msg: &str) {
    if !quiet {
        println!("{}", msg);
    }
}

/// Write `text` to the requested sink: stdout (`--print`), a file
/// (`--output`), or the clipboard. Returns `true` if the clipboard was
/// written (so callers can run `--verify`).
fn emit_text(text: &str, files: &[String], cfg: &Cfg) -> bool {
    if cfg.print_stdout {
        println!("{}", text);
        return false;
    }
    if let Some(out_path) = &cfg.output_file {
        if let Err(e) = fs::write(out_path, text) {
            eprintln!("Error writing {}: {}", out_path, e);
            process::exit(1);
        }
        status(cfg.quiet, &format!("Bundle written to {}.", out_path));
        return false;
    }
    if cfg.no_hdrop {
        set_text_or_die(text);
    } else {
        set_text_and_files_or_die(text, files);
    }
    true
}

/// Read the clipboard back and check it matches what we just wrote.
fn verify_clipboard(expected_text: &str, expected_files: &[String], quiet: bool) {
    let (text, files) = clipboard::get_snapshot();
    let text_ok = text == expected_text;
    let mut got = files.clone();
    let mut want = expected_files.to_vec();
    got.sort();
    want.sort();
    // File-drop is Windows-only; elsewhere only the text can be verified.
    let files_ok = !cfg!(windows) || got == want;
    if text_ok && files_ok {
        status(quiet, "Verified: clipboard matches.");
    } else {
        eprintln!(
            "Warning: clipboard verification failed (text: {}, files: {}).",
            if text_ok { "ok" } else { "mismatch" },
            if files_ok { "ok" } else { "mismatch" }
        );
    }
}

/// Folders that the path arguments point into. Set once in `main`.
static NAME_ROOTS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();

/// Display name for a file. Inside the current folder: relative to it.
/// Outside it: relative to the folder the user pointed at, so `..\proj\*`
/// gives `src/main.rs`. Otherwise the bare file name.
pub fn get_relative_name(f: &str, current_dir: &Path) -> String {
    let roots: &[String] = NAME_ROOTS.get().map(|v| v.as_slice()).unwrap_or(&[]);
    relative_name_with(f, current_dir, roots)
}

pub fn relative_name_with(f: &str, current_dir: &Path, roots: &[String]) -> String {
    if let Ok(rel) = Path::new(f).strip_prefix(current_dir) {
        return rel.to_string_lossy().replace('\\', "/");
    }
    if let Some(rel) = rel_under(f, &current_dir.to_string_lossy()) {
        return rel;
    }
    roots
        .iter()
        .filter_map(|r| rel_under(f, r))
        .min_by_key(|rel| rel.len())
        .unwrap_or_else(|| {
            Path::new(f)
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        })
}

/// `f` relative to directory `root`, when `f` lies inside it. Case-insensitive,
/// `\` and `/` are equivalent, and only whole path components match
/// (`C:\dev\clipin-cli-old` is not inside `C:\dev\clipin-cli`).
fn rel_under(f: &str, root: &str) -> Option<String> {
    let f = f.replace('\\', "/");
    let root = root.replace('\\', "/");
    let root = root.trim_end_matches('/');
    let head = f.get(..root.len())?;
    if head.eq_ignore_ascii_case(root) && f.as_bytes().get(root.len()) == Some(&b'/') {
        Some(f[root.len() + 1..].to_string())
    } else {
        None
    }
}

/// Folders the path arguments point into, used to name files that live outside
/// the current folder. A wildcard argument maps to the folder before the
/// wildcard (`..\proj\*` -> `..\proj`); a plain file maps to its folder.
/// Arguments with no literal folder (such as `*.rs`) map to nothing.
pub fn name_roots(paths: &[String], current_dir: &Path) -> Vec<String> {
    let mut roots = Vec::new();
    for arg in paths {
        let expanded = crate::onedrive::expand_env(arg);
        let mut base = PathBuf::new();
        for comp in Path::new(&expanded).components() {
            if comp.as_os_str().to_string_lossy().contains(['*', '?', '[']) {
                break;
            }
            base.push(comp);
        }
        if base.as_os_str().is_empty() {
            continue;
        }
        let abs = if base.is_absolute() {
            base
        } else {
            current_dir.join(base)
        };
        let dir = if abs.is_dir() {
            abs
        } else {
            match abs.parent() {
                Some(p) => p.to_path_buf(),
                None => continue,
            }
        };
        let s = match fs::canonicalize(&dir) {
            Ok(c) => c.to_string_lossy().to_string(),
            Err(_) => dir.to_string_lossy().to_string(),
        };
        roots.push(s.strip_prefix(r"\\?\").unwrap_or(s.as_str()).to_string());
    }
    roots
}

fn main() {
    let mut cfg = parse();
    if cfg.symbol_opts_given && !cfg.symbols {
        eprintln!("Warning: --symbol-* options have no effect without --symbols.");
    }

    if cfg.version {
        println!("clipin {}", VERSION);
        process::exit(0);
    }

    if cfg.clear {
        clipboard::clear();
        status(cfg.quiet, "Clipboard cleared.");
        process::exit(0);
    }

    if cfg.info {
        let (text, files) = clipboard::get_snapshot();
        println!("Clipboard info:");
        println!("  text: {} chars, {} lines", text.chars().count(), if text.is_empty() { 0 } else { text.split('\n').count() });
        println!("  files: {} file(s)", files.len());
        for f in &files {
            println!("    {}", f);
        }
        if !text.is_empty() {
            let preview: String = text.chars().take(200).collect();
            println!("  preview: {}", preview.replace('\n', "\\n"));
        }
        process::exit(0);
    }

    if cfg.cwd {
        let current_dir: PathBuf = env::current_dir().unwrap();
        let s = current_dir.to_string_lossy().to_string();

        let mut out = String::new();
        if cfg.append {
            let cur = clipboard::get_text().unwrap_or_default();
            if !cur.is_empty() {
                out.push_str(&cur);
                out.push('\n');
            }
        }
        out.push_str(&s);
        if cfg.dry_run {
            println!("{}", out);
            process::exit(0);
        }
        let wrote_clip = emit_text(&out, &[], &cfg);
        if cfg.verify && wrote_clip {
            verify_clipboard(&out, &[], cfg.quiet);
        }
        status(cfg.quiet, "Current directory placed on clipboard.");
        process::exit(0);
    }

    if cfg.help {
        print!("{}", HELP);
        process::exit(0);
    }

    // -----------------------------------------------------------------------
    // PIPED INPUT (cmd | clipin, powershell | clipin, clipin < file.txt)
    // -----------------------------------------------------------------------
    // Stdin is read only when no file arguments were given, or when --paths asks
    // for paths from stdin. Otherwise unrelated piped text would replace the files.
    let stdin_src = if cfg.paths.is_empty() || cfg.piped_paths {
        stdin_pipe::read_if_piped()
    } else {
        stdin_pipe::StdinSource::Interactive
    };
    if let stdin_pipe::StdinSource::PipedText(raw_piped) = stdin_src {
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
            total_lines += line_count;
            if cfg.dry_run {
                println!("({} line(s)) would be placed on clipboard.", total_lines);
                if !parts.is_empty() {
                    let preview: String = parts.chars().take(500).collect();
                    println!("--- preview ---\n{}", preview);
                }
                process::exit(0);
            }
            let wrote_clip = emit_text(&parts, &[], &cfg);
            if cfg.verify && wrote_clip {
                verify_clipboard(&parts, &[], cfg.quiet);
            }
            status(cfg.quiet, &format!("({} line(s)) placed on clipboard.", total_lines));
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
    let _ = NAME_ROOTS.set(name_roots(&cfg.paths, &current_dir));
    let expand_opts = pathutil::ExpandOpts {
        recursive: cfg.recursive,
        exts: cfg.extensions.clone(),
        no_gitignore: cfg.no_gitignore,
        no_hidden: cfg.no_hidden,
        max_depth: cfg.max_depth,
        exclude_patterns: cfg.excludes.clone(),
        min_size: cfg.min_size,
        max_size: cfg.max_size,
        include_lockfiles: cfg.include_lockfiles,
    };
    let (mut files, explicit) = pathutil::expand(&cfg.paths, &expand_opts, &current_dir);

    // Sort / reverse / truncate / exclude-lockfiles (all opt-in).
    if let Some(order) = cfg.sort_by.clone() {
        match order.as_str() {
            "size" => files.sort_by_key(|f| fs::metadata(f).map(|m| m.len()).unwrap_or(0)),
            "mtime" => files.sort_by_key(|f| {
                fs::metadata(f)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
            }),
            _ => {}
        }
    }
    if cfg.reverse {
        files.reverse();
    }
    if let Some(max_n) = cfg.max_files {
        if files.len() > max_n {
            if !cfg.quiet {
                eprintln!("Warning: truncating to {} file(s) (--max-files).", max_n);
            }
            files.truncate(max_n);
        }
    }
    if cfg.exclude_lockfiles {
        if cfg.include_lockfiles && !cfg.quiet {
            eprintln!("Warning: both --include-lockfiles and --exclude-lockfiles given; --exclude-lockfiles wins.");
        }
        files.retain(|f| !llmfmt::is_generated(f));
    }

    let count = files.len();
    tr(cfg.trace, "RESOLVE", &format!("{} file(s)", count));

    if cfg.count_only {
        println!("{}", count);
        process::exit(0);
    }
    if cfg.size_only {
        let total: u64 = files
            .iter()
            .map(|f| fs::metadata(f).map(|m| m.len()).unwrap_or(0))
            .sum();
        println!("{}", total);
        process::exit(0);
    }

    if cfg.verbose && !cfg.quiet {
        println!("{} file(s):", count);
        for f in &files {
            let sz = fs::metadata(f).map(|m| m.len()).unwrap_or(0);
            let tag = if explicit.contains(f) { " (explicit)" } else { "" };
            println!("  {} ({} bytes){}", get_relative_name(f, &current_dir), sz, tag);
        }
    }

    if files.is_empty() {
        eprintln!("Error: no files matched.");
        if !cfg.extensions.is_empty() {
            eprintln!("  Hint: check the -e=/--ext= filter (literal file paths bypass it).");
        }
        if !cfg.no_gitignore {
            eprintln!("  Hint: try --no-gitignore to include gitignored files.");
        }
        if !cfg.include_lockfiles {
            eprintln!("  Hint: try --include-lockfiles to include lockfiles/generated files.");
        }
        if cfg.min_size.is_some() || cfg.max_size.is_some() {
            eprintln!("  Hint: check --min-size/--max-size filters.");
        }
        process::exit(1);
    }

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
        if cfg.dry_run {
            println!("{}", out);
            process::exit(0);
        }
        let wrote_clip = emit_text(&out, &[], &cfg);
        if cfg.verify && wrote_clip {
            verify_clipboard(&out, &[], cfg.quiet);
        }
        status(cfg.quiet, &format!("{} file name(s) placed on clipboard.", names.len()));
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
        if cfg.dry_run {
            println!("{} file(s) would be placed on clipboard as Explorer file-drop.", list.len());
            for f in &list {
                println!("  {}", get_relative_name(f, &current_dir));
            }
            process::exit(0);
        }
        if cfg.print_stdout {
            for f in &list {
                println!("{}", f);
            }
            process::exit(0);
        }
        if let Some(out_path) = &cfg.output_file {
            let text = list.join("\n");
            if let Err(e) = fs::write(out_path, &text) {
                eprintln!("Error writing {}: {}", out_path, e);
                process::exit(1);
            }
            status(cfg.quiet, &format!("{} file(s) written to {}.", list.len(), out_path));
            process::exit(0);
        }
        if let Err(e) = clipboard::set_file_drop(&list) {
            eprintln!("Error: {}", e);
            process::exit(1);
        }
        if cfg.verify {
            verify_clipboard("", &list, cfg.quiet);
        }
        status(cfg.quiet, &format!("{} file(s) placed on clipboard as Explorer file-drop.", list.len()));
        process::exit(0);
    }

    // Capture existing clipboard text & files for append. Only clear the
    // clipboard when we are actually about to write to it (not for
    // --dry-run/--print/--output).
    let writing_to_clipboard = !cfg.dry_run && !cfg.print_stdout && cfg.output_file.is_none();
    let (clip_seed, drop_files) = if cfg.append {
        let (existing_text, mut existing_files) = clipboard::get_snapshot();
        existing_files.extend(files.iter().cloned());
        existing_files.sort();
        existing_files.dedup();
        if writing_to_clipboard {
            clipboard::clear();
        }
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
        let stats = bundle::stream_llm_bundle(
            &mut out,
            &files,
            &explicit,
            &current_dir,
            &cfg.fence,
            is_default,
            cfg.trace,
            if cfg.summary { Some(128) } else { None },
            &bundle::BundleOpts {
                line_numbers: cfg.line_numbers,
                manifest: !cfg.no_manifest,
                max_tokens: cfg.max_tokens,
                include_generated: cfg.include_lockfiles,
                exclude_generated: cfg.exclude_lockfiles,
                dedupe: !cfg.no_dedupe,
                symbols: if cfg.symbols {
                    Some(bundle::SymbolOpts {
                        level: cfg.symbol_level,
                        max: cfg.symbol_max,
                        kinds: cfg.symbol_kinds.clone(),
                    })
                } else {
                    None
                },
                skip_binary: cfg.skip_binary,
                normalize_eol: cfg.normalize_eol,
                full_paths: cfg.full_paths,
                max_total_bytes: cfg.max_bytes,
            },
        );
        let trimmed = out.trim_end_matches(['\r', '\n']).to_string();
        if cfg.dry_run {
            println!("Dry run: {} file(s) would be copied ({} included, {} omitted).", count, stats.included, stats.omitted.len());
            println!("  {} bytes, ~{} tokens", stats.total_bytes, stats.tokens);
            if !stats.omitted.is_empty() {
                println!("  omitted:");
                for o in &stats.omitted {
                    println!("    - {}", o);
                }
            }
            let preview: String = trimmed.chars().take(1000).collect();
            println!("--- preview (first 1000 chars) ---\n{}", preview);
            process::exit(0);
        }
        let wrote_clip = emit_text(&trimmed, &drop_files, &cfg);
        if cfg.verify && wrote_clip {
            let verify_files: &[String] = if cfg.no_hdrop { &[] } else { &drop_files };
            verify_clipboard(&trimmed, verify_files, cfg.quiet);
        }
        // Warn when lockfiles were collapsed so users know how to include them.
        if !cfg.quiet && !cfg.include_lockfiles {
            let collapsed = stats.omitted.iter().filter(|o| o.contains("generated/lockfile")).count();
            if collapsed > 0 {
                eprintln!("Note: {} lockfile(s)/generated file(s) collapsed. Use --include-lockfiles to include them, or name them explicitly.", collapsed);
            }
        }
        if cfg.verbose && !cfg.quiet {
            println!("  included: {}, omitted: {}, {} bytes, ~{} tokens", stats.included, stats.omitted.len(), stats.total_bytes, stats.tokens);
            for o in &stats.omitted {
                println!("    omitted: {}", o);
            }
        }
        if cfg.summary {
            status(cfg.quiet, &format!("Summary bundle (first 128 bytes, {} file(s)) placed on clipboard.", count));
        } else if cfg.print_stdout {
            status(cfg.quiet, &format!("LLM bundle ({} file(s)) printed to stdout.", count));
        } else if cfg.output_file.is_some() {
            // emit_text already reported the write.
        } else {
            status(cfg.quiet, &format!("LLM bundle ({} file(s)) placed on clipboard.", count));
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
                if cfg.skip_binary {
                    tr(cfg.trace, "RAW", &format!("skip binary {}", f));
                    continue;
                }
                // PDFs/binary: Base64 text + CF_HDROP, never decoded as text.
                let mut b64 = String::new();
                imgutil::push_base64(&mut b64, &head);
                buf.push(b64);
                continue;
            }
            match Ok::<String, io::Error>(textutil::decode_bytes(&head)) {
                Ok(content) => {
                    tr(cfg.trace, "RAW", &format!("{} chars from {}", content.len(), f));
                    let content = if cfg.normalize_eol {
                        content.replace("\r\n", "\n")
                    } else {
                        content
                    };
                    if !content.is_empty() {
                        buf.push(content);
                    }
                }
                Err(e) => tr(cfg.trace, "RAW", &format!("read failed {}: {}", f, e)),
            }
        }
        let joined = buf.join("\n");
        if cfg.dry_run {
            println!("Dry run: {} raw text file(s) would be copied ({} chars).", count, joined.len());
            let preview: String = joined.chars().take(1000).collect();
            println!("--- preview (first 1000 chars) ---\n{}", preview);
            process::exit(0);
        }
        if !joined.is_empty() {
            let wrote_clip = emit_text(&joined, &drop_files, &cfg);
            if cfg.verify && wrote_clip {
                let verify_files: &[String] = if cfg.no_hdrop { &[] } else { &drop_files };
                verify_clipboard(&joined, verify_files, cfg.quiet);
            }
            status(cfg.quiet, &format!("{} raw text file(s) placed on clipboard.", count));
        } else if !drop_files.is_empty() {
            if cfg.print_stdout {
                for f in &drop_files {
                    println!("{}", f);
                }
            } else if let Some(out_path) = &cfg.output_file {
                if let Err(e) = fs::write(out_path, drop_files.join("\n")) {
                    eprintln!("Error writing {}: {}", out_path, e);
                    process::exit(1);
                }
                status(cfg.quiet, &format!("{} file(s) written to {}.", count, out_path));
            } else if let Err(e) = clipboard::set_file_drop(&drop_files) {
                eprintln!("Error: {}", e);
                process::exit(1);
            } else {
                if cfg.verify {
                    verify_clipboard("", &drop_files, cfg.quiet);
                }
                status(cfg.quiet, &format!("{} file(s) placed on clipboard as Explorer file-drop.", count));
            }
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
        if cfg.dry_run {
            println!("Dry run: {} would be copied as Base64 ({} chars).", get_relative_name(&file, &current_dir), out.len());
            process::exit(0);
        }
        let wrote_clip = emit_text(&out, &drop_files, &cfg);
        if cfg.verify && wrote_clip {
            let verify_files: &[String] = if cfg.no_hdrop { &[] } else { &drop_files };
            verify_clipboard(&out, verify_files, cfg.quiet);
        }
        status(cfg.quiet, "File placed on clipboard as Base64.");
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
        if cfg.dry_run {
            println!("Dry run: {} would be copied as data URI ({} chars).", get_relative_name(&file, &current_dir), out.len());
            process::exit(0);
        }
        let wrote_clip = emit_text(&out, &drop_files, &cfg);
        if cfg.verify && wrote_clip {
            let verify_files: &[String] = if cfg.no_hdrop { &[] } else { &drop_files };
            verify_clipboard(&out, verify_files, cfg.quiet);
        }
        status(cfg.quiet, "File placed on clipboard as HTML Base64 data URI.");
        process::exit(0);
    }

    if textutil::is_binary_file(&file, &data) && !imgutil::is_image(&file) {
        // PDF/binary with no encoding flag: file-drop only.
        if cfg.dry_run {
            println!("Dry run: {} file(s) would be placed on clipboard as Explorer file-drop.", count);
            process::exit(0);
        }
        if cfg.print_stdout {
            for f in &drop_files {
                println!("{}", f);
            }
            process::exit(0);
        }
        if let Some(out_path) = &cfg.output_file {
            if let Err(e) = fs::write(out_path, drop_files.join("\n")) {
                eprintln!("Error writing {}: {}", out_path, e);
                process::exit(1);
            }
            status(cfg.quiet, &format!("{} file(s) written to {}.", count, out_path));
            process::exit(0);
        }
        if let Err(e) = clipboard::set_file_drop(&drop_files) {
            eprintln!("Error: {}", e);
            process::exit(1);
        }
        if cfg.verify {
            verify_clipboard("", &drop_files, cfg.quiet);
        }
        status(cfg.quiet, &format!("{} file(s) placed on clipboard as Explorer file-drop.", count));
        process::exit(0);
    }

    if cfg.dry_run {
        println!("Dry run: {} would be copied as raw image.", get_relative_name(&file, &current_dir));
        process::exit(0);
    }
    if cfg.print_stdout || cfg.output_file.is_some() {
        eprintln!("Warning: --print/--output cannot render a raw image; copying to clipboard instead. Use --b64 or --data for text output.");
    }
    if cfg.verify {
        eprintln!("Warning: --verify is not supported for raw images; skipping verification.");
    }
    if !cfg!(windows) {
        eprintln!("Error: raw-image clipboard is only supported on Windows; use --b64 or --data for text output.");
        process::exit(1);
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
        Ok(s) if s.success() => status(cfg.quiet, "Image placed on clipboard."),
        _ => {
            eprintln!("Error: raw-image clipboard requires PowerShell fallback (unavailable).");
            process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::llmfmt::{
        est_tokens, extract_symbols, is_generated, is_lockfile, render_symbols,
        with_line_numbers,
    };
    use super::textutil::{decode_bytes, is_binary_file};
    use super::{format_bytes, parse_size, relative_name_with};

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

    #[test]
    fn cargo_lock_is_generated_case_insensitive() {
        assert!(is_lockfile("Cargo.lock"));
        assert!(is_lockfile("cargo.lock"));
        assert!(is_lockfile(r"C:\proj\Cargo.lock"));
        assert!(is_generated("Cargo.lock"));
        assert!(is_generated("CARGO.LOCK"));
        assert!(is_generated("package-lock.json"));
        assert!(is_generated("yarn.lock"));
        assert!(is_generated("pnpm-lock.yaml"));
        assert!(is_generated("flake.lock"));
        assert!(is_generated("uv.lock"));
        assert!(is_generated("go.sum"));
        assert!(is_generated("app.min.js"));
        assert!(is_generated("app.min.css"));
        assert!(is_generated("app.js.map"));
        assert!(!is_generated("Cargo.toml"));
        assert!(!is_generated("src/main.rs"));
        assert!(!is_lockfile("Cargo.toml"));
    }

    #[test]
    fn parse_size_suffixes() {
        assert_eq!(parse_size("1024"), Some(1024));
        assert_eq!(parse_size("1K"), Some(1024));
        assert_eq!(parse_size("1KB"), Some(1000));
        assert_eq!(parse_size("2M"), Some(2 * 1024 * 1024));
        assert_eq!(parse_size("1G"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_size("500B"), Some(500));
        assert_eq!(parse_size("bogus"), None);
        assert_eq!(parse_size(""), None);
    }

    #[test]
    fn format_bytes_human() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
    }

    #[test]
    fn token_estimate_grows_with_text() {
        assert!(est_tokens("") == 0);
        assert!(est_tokens("hello world") >= 2);
        assert!(est_tokens("hello world hello world") > est_tokens("hello world"));
    }

    #[test]
    fn names_outside_cwd_are_relative_to_pointed_folder() {
        let roots = vec!["C:/dev/clipin-cli".to_string()];
        let cwd = Path::new("C:\\dev\\test");
        assert_eq!(
            relative_name_with("C:\\dev\\clipin-cli\\src\\main.rs", cwd, &roots),
            "src/main.rs"
        );
        assert_eq!(
            relative_name_with("C:\\dev\\clipin-cli\\Cargo.lock", cwd, &roots),
            "Cargo.lock"
        );
        assert_eq!(relative_name_with("C:\\dev\\test\\a.txt", cwd, &roots), "a.txt");
        // A sibling folder that only shares a name prefix is not inside the root.
        assert_eq!(
            relative_name_with("C:\\dev\\clipin-cli-old\\x.rs", cwd, &roots),
            "x.rs"
        );
    }

    #[test]
    fn symbols_extract_kind_name_and_nesting() {
        let text = "pub fn main() {\n    fn inner() {}\n}\nstruct Foo;\n";
        let syms = extract_symbols(text, "rs");
        // `inner` is local to `main`, so it is not an index entry.
        assert_eq!(syms.len(), 2);
        assert_eq!(syms[0].kind, "fn");
        assert_eq!(syms[0].name, "main");
        assert_eq!(syms[0].line, 1);
        assert_eq!(syms[0].end, 3);
        assert_eq!(syms[1].kind, "struct");
        assert_eq!(syms[1].name, "Foo");
        assert_eq!(syms[1].end, 4);
    }

    #[test]
    fn symbols_skip_locals_and_tag_cfg_variants() {
        let text = "#[cfg(windows)]\nmod clip {\n    pub fn set() {\n        const LOCAL: u8 = 1;\n        fn helper() {}\n    }\n}\n#[cfg(not(windows))]\nmod clip {\n    pub fn set() {}\n}\n";
        let syms = extract_symbols(text, "rs");
        let got: Vec<(&str, &str, usize, &str)> = syms
            .iter()
            .map(|s| (s.kind, s.name.as_str(), s.depth, s.attrs.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("mod", "clip", 0, "cfg(windows)"),
                ("fn", "set", 1, ""),
                ("mod", "clip", 0, "cfg(not(windows))"),
                ("fn", "set", 1, ""),
            ]
        );
    }

    #[test]
    fn symbols_render_as_outline() {
        let text = "pub struct A;\nimpl A {\n    pub fn go(&self) {}\n}\n";
        let syms = extract_symbols(text, "rs");
        let (out, total) = render_symbols(&syms, 1, 200, &[]);
        assert_eq!(total, 3);
        assert!(out.contains("by kind: struct 1, impl 1, fn 1"));
        assert!(out.contains("L1  struct A"));
        assert!(out
            .lines()
            .any(|l| l.starts_with("  L3  ") && l.trim_end().ends_with(" go")));
    }

    #[test]
    fn line_numbers_are_prefixed() {
        let numbered = with_line_numbers("a\nb");
        assert!(numbered.contains("1 | a"));
        assert!(numbered.contains("2 | b"));
    }

    // -----------------------------------------------------------------------
    // Helpers: hashing, base64, token estimate, file kinds
    // -----------------------------------------------------------------------

    fn b64(bytes: &[u8]) -> String {
        let mut s = String::new();
        super::imgutil::push_base64(&mut s, bytes);
        s
    }

    #[test]
    fn sha256_matches_known_vectors() {
        use super::llmfmt::sha256_hex;
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"The quick brown fox jumps over the lazy dog"),
            "d7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592"
        );
    }

    #[test]
    fn sha256_handles_many_blocks() {
        use super::llmfmt::sha256_hex;
        let data = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex(&data),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn base64_matches_standard_vectors() {
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"M"), "TQ==");
        assert_eq!(b64(b"Ma"), "TWE=");
        assert_eq!(b64(b"Man"), "TWFu");
        assert_eq!(b64(b"hello world"), "aGVsbG8gd29ybGQ=");
        assert_eq!(b64(&[0xFF, 0xFE]), "//4=");
    }

    #[test]
    fn token_estimate_uses_the_larger_of_chars_and_words() {
        use super::llmfmt::est_tokens;
        assert_eq!(est_tokens(""), 0);
        assert_eq!(est_tokens("abcd"), 1);
        // Six words: 6 * 4 / 3 = 8 beats ceil(11 / 4) = 3.
        assert_eq!(est_tokens("a b c d e f"), 8);
    }

    #[test]
    fn lockfiles_match_on_either_path_separator() {
        use super::llmfmt::{is_generated, is_lockfile};
        assert!(is_lockfile("Cargo.lock"));
        assert!(is_lockfile("sub/dir/go.sum"));
        assert!(is_lockfile("a\\b\\yarn.lock"));
        assert!(!is_lockfile("lock.rs"));
        assert!(is_generated("site/app.min.js"));
        assert!(is_generated("dist/app.css.map"));
        assert!(!is_generated("src/main.rs"));
    }

    #[test]
    fn decodes_utf32_le_and_utf16_be_with_bom() {
        use super::textutil::decode_bytes;
        let utf32le = [0xFF, 0xFE, 0x00, 0x00, b'h', 0, 0, 0, b'i', 0, 0, 0];
        assert_eq!(decode_bytes(&utf32le), "hi");
        let utf16be = [0xFE, 0xFF, 0x00, b'h', 0x00, b'i'];
        assert_eq!(decode_bytes(&utf16be), "hi");
    }

    #[test]
    fn legacy_bytes_fall_back_to_windows_1252() {
        use super::textutil::decode_bytes;
        assert_eq!(decode_bytes(b"caf\xE9"), "caf\u{e9}");
        assert_eq!(decode_bytes(b"\x80"), "\u{20AC}");
        assert_eq!(decode_bytes(b"\x93quoted\x94"), "\u{201C}quoted\u{201D}");
    }

    #[test]
    fn binary_detection_uses_extension_magic_and_nul_bytes() {
        use super::textutil::is_binary_file;
        assert!(is_binary_file("report.pdf", b"anything"));
        assert!(is_binary_file("archive.ZIP", b"text"));
        assert!(is_binary_file("blob", b"ab\0cd"));
        assert!(!is_binary_file("notes.txt", b"plain text"));
        // UTF-16 text has NUL bytes but starts with a BOM, so it is text.
        assert!(!is_binary_file("wide.txt", &[0xFF, 0xFE, b'h', 0, b'i', 0]));
    }

    #[test]
    fn size_arguments_parse_units() {
        assert_eq!(parse_size("10"), Some(10));
        assert_eq!(parse_size("5b"), Some(5));
        assert_eq!(parse_size("2k"), Some(2048));
        assert_eq!(parse_size("1kb"), Some(1000));
        assert_eq!(parse_size("3MiB"), Some(3 * 1024 * 1024));
        assert_eq!(parse_size("1g"), Some(1024 * 1024 * 1024));
        assert_eq!(parse_size(""), None);
        assert_eq!(parse_size("lots"), None);
    }

    #[test]
    fn byte_counts_read_well_for_humans() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
    }

    #[test]
    fn environment_variables_expand_and_stray_percent_signs_survive() {
        use super::onedrive::expand_env;
        std::env::set_var("CLIPIN_TEST_DIR", "C:\\x");
        assert_eq!(expand_env("%CLIPIN_TEST_DIR%\\a.txt"), "C:\\x\\a.txt");
        assert_eq!(expand_env("%CLIPIN_NO_SUCH_VAR%"), "%CLIPIN_NO_SUCH_VAR%");
        assert_eq!(expand_env("100%"), "100%");
        assert_eq!(expand_env("a%%b"), "a%%b");
    }

    #[test]
    fn image_types_and_mime_types() {
        use super::imgutil::{is_image, mime};
        assert!(is_image("photo.PNG"));
        assert!(is_image("scan.tiff"));
        assert!(!is_image("doc.pdf"));
        assert_eq!(mime("x.jpg", None), "image/jpeg");
        assert_eq!(mime("x.pdf", None), "application/pdf");
        assert_eq!(mime("x", Some("gif")), "image/gif");
        assert_eq!(mime("x.unknown", None), "image/png");
    }

    #[test]
    fn symbol_option_values_parse() {
        use super::{kv, normalize_kind, parse_detail};
        assert_eq!(parse_detail("names"), Some(1));
        assert_eq!(parse_detail("SIGS"), Some(2));
        assert_eq!(parse_detail("3"), Some(3));
        assert_eq!(parse_detail("verbose"), None);
        assert_eq!(normalize_kind("DEF"), "fn");
        assert_eq!(normalize_kind("func"), "fn");
        assert_eq!(normalize_kind("struct"), "struct");
        assert_eq!(kv("--symbol-max=5", "--symbol-max"), Some("5"));
        assert_eq!(kv("--symbol-max:7", "--symbol-max"), Some("7"));
        assert_eq!(kv("--symbol-maxx=1", "--symbol-max"), None);
    }

    #[test]
    fn line_numbers_are_right_aligned() {
        let text = (1..=10).map(|i| format!("l{i}")).collect::<Vec<_>>().join("\n");
        let numbered = with_line_numbers(&text);
        assert_eq!(numbered.lines().next().unwrap(), " 1 | l1");
        assert!(numbered.lines().last().unwrap().starts_with("10 | "));
    }

    // -----------------------------------------------------------------------
    // Symbol extraction across languages
    // -----------------------------------------------------------------------

    #[test]
    fn python_classes_and_methods_nest_by_indentation() {
        let src = "class Box:\n    def open(self):\n        pass\n\ndef close():\n    return 1\n";
        let syms = extract_symbols(src, "py");
        let got: Vec<(&str, &str, usize)> = syms
            .iter()
            .map(|s| (s.kind, s.name.as_str(), s.depth))
            .collect();
        assert_eq!(got, vec![("class", "Box", 0), ("fn", "open", 1), ("fn", "close", 0)]);
    }

    #[test]
    fn javascript_exports_and_classes_are_found() {
        let src = "export function greet(name) {\n  return name;\n}\nclass Box {}\n";
        let syms = extract_symbols(src, "js");
        let got: Vec<(&str, &str)> = syms.iter().map(|s| (s.kind, s.name.as_str())).collect();
        assert_eq!(got, vec![("fn", "greet"), ("class", "Box")]);
    }

    #[test]
    fn go_methods_report_their_name_not_the_receiver() {
        let src = "func (r *Repo) Save() error {\n\treturn nil\n}\n";
        let syms = extract_symbols(src, "go");
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0].kind, "fn");
        assert_eq!(syms[0].name, "Save");
    }

    #[test]
    fn comments_and_string_literals_are_not_declarations() {
        let src = "// fn commented() {}\nlet s = \"fn quoted() {}\";\n/// fn doc() {}\n";
        let syms = extract_symbols(src, "rs");
        assert!(syms.is_empty(), "{syms:?}");
    }

    #[test]
    fn bodyless_trait_methods_do_not_hide_following_items() {
        let src = "trait T {\n    fn m(&self);\n    fn n(&self) {}\n}\n";
        let syms = extract_symbols(src, "rs");
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["T", "m", "n"]);
    }

    #[test]
    fn rendering_handles_empty_and_truncated_lists() {
        use super::llmfmt::render_symbols;
        let (text, total) = render_symbols(&[], 2, 10, &[]);
        assert_eq!(total, 0);
        assert!(text.contains("(no symbols found)"), "{text}");

        let syms = extract_symbols("fn a() {}\nfn b() {}\nfn c() {}\n", "rs");
        let (text, total) = render_symbols(&syms, 2, 2, &[]);
        assert_eq!(total, 3);
        assert!(text.contains("... 1 more (raise with --symbol-max=<n>)"), "{text}");
    }

    #[test]
    fn names_level_gives_one_row_per_symbol() {
        use super::llmfmt::render_symbols;
        let syms = extract_symbols("pub struct Foo;\n", "rs");
        let (text, _) = render_symbols(&syms, 1, 10, &[]);
        assert!(
            text.lines().any(|l| l.contains("struct") && l.trim_end().ends_with("Foo")),
            "{text}"
        );
    }

    #[test]
    fn kind_filter_applies_while_rendering() {
        use super::llmfmt::render_symbols;
        let syms = extract_symbols("pub struct A;\nfn b() {}\n", "rs");
        let (text, total) = render_symbols(&syms, 2, 10, &["fn".to_string()]);
        assert_eq!(total, 1);
        assert!(text.contains("fn b()"), "{text}");
        assert!(!text.contains("struct A"), "{text}");
    }

    // -----------------------------------------------------------------------
    // Relative names
    // -----------------------------------------------------------------------

    #[test]
    fn relative_names_handle_trailing_separators_and_no_root() {
        use std::path::Path;
        let roots = vec!["C:/dev/x/".to_string()];
        let cwd = Path::new("C:\\dev\\test");
        assert_eq!(relative_name_with("C:\\dev\\x\\y.rs", cwd, &roots), "y.rs");
        assert_eq!(
            relative_name_with("C:/dev/x/deep/er/z.rs", cwd, &roots),
            "deep/er/z.rs"
        );
        assert_eq!(relative_name_with("D:\\other\\w.rs", cwd, &[]), "w.rs");
    }
}
