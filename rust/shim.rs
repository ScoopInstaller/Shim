// SPDX-License-Identifier: MIT
// Scoop shim - Rust implementation

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_ACCESS_RIGHTS, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
    LocalFree,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_SHARE_MODE, FILE_TYPE_CHAR, GetFileAttributesW,
    GetFileType, GetFullPathNameW, INVALID_FILE_ATTRIBUTES, OPEN_EXISTING, WriteFile,
};
use windows_sys::Win32::System::Console::{
    AttachConsole, FreeConsole, GetConsoleProcessList, GetStdHandle, STD_ERROR_HANDLE,
    STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, WriteConsoleW,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS, FormatMessageW,
};
use windows_sys::Win32::System::Environment::{
    ExpandEnvironmentStringsW, GetCommandLineW, GetEnvironmentVariableW, SetEnvironmentVariableW,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, GetStartupInfoW, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows_sys::Win32::UI::Shell::{
    CommandLineToArgvW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOW;
use windows_sys::core::BOOL;

const SHIM_VERSION: &str = env!("SHIM_VERSION");
const SHIM_IMPL: &str = "rust";
const SHIM_FEATURES: &str = env!("SHIM_FEATURES");

const ERROR_ELEVATION_REQUIRED: u32 = 740;
const ERROR_FILE_NOT_FOUND: u32 = 2;
const ERROR_PATH_NOT_FOUND: u32 = 3;
const IMAGE_DOS_SIGNATURE: u16 = 0x5A4D;
const IMAGE_NT_SIGNATURE: u32 = 0x0000_4550;
const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
const NULL_HANDLE: HANDLE = std::ptr::null_mut();
const INVALID_HANDLE: HANDLE = -1isize as *mut _;
const WAIT_FAILED: u32 = 0xFFFF_FFFF;

// FORMAT_MESSAGE_MAX_WIDTH_MASK lives in Win32_System_WindowsProgramming; inlined
// to avoid a feature dependency for one constant.
const FORMAT_MESSAGE_MAX_WIDTH_MASK: u32 = 255;

const FILE_SHARE_READ: FILE_SHARE_MODE = 1;
const FILE_SHARE_WRITE: FILE_SHARE_MODE = 2;

const DIR_PLACEHOLDER: &str = "%~dp0";
const SHIMDIR_PLACEHOLDER: &str = "%~shimdir%";

#[derive(Default)]
struct ShimInfo {
    path: Option<String>,
    /// The absolute target `path` resolved to; None when a bare name was not found.
    resolved: Option<OsString>,
    args: Vec<OsString>,
    cwd: Option<String>,
    env: Vec<(String, String, bool)>,
    elevate: bool,
}

fn write_bytes(h: HANDLE, msg: &[u8]) {
    unsafe {
        if h != NULL_HANDLE && h != INVALID_HANDLE {
            let mut written: u32 = 0;
            WriteFile(
                h,
                msg.as_ptr(),
                msg.len() as u32,
                &mut written,
                std::ptr::null_mut(),
            );
        }
    }
}

fn write_error_bytes(msg: &[u8]) {
    unsafe {
        write_bytes(GetStdHandle(STD_ERROR_HANDLE), msg);
    }
}

fn write_stdout_bytes(msg: &[u8]) {
    unsafe {
        write_bytes(GetStdHandle(STD_OUTPUT_HANDLE), msg);
    }
}

// WriteConsoleW fails on redirected handles, so route by file type.
fn write_error_wide(msg: &[u16]) {
    unsafe {
        if msg.is_empty() {
            return;
        }
        let h: HANDLE = GetStdHandle(STD_ERROR_HANDLE);
        if h == NULL_HANDLE || h == INVALID_HANDLE {
            return;
        }
        if GetFileType(h) == FILE_TYPE_CHAR {
            let mut written: u32 = 0;
            WriteConsoleW(
                h,
                msg.as_ptr(),
                msg.len() as u32,
                &mut written,
                std::ptr::null_mut(),
            );
            return;
        }
        write_error_bytes(&String::from_utf16_lossy(msg).into_bytes());
    }
}

// Hand-rolled decimal render: avoids core::fmt (and its integer machinery) in the binary.
fn write_error_num(mut v: u32) {
    let mut buf = [0u16; 11];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' as u16 + (v % 10) as u16;
        v /= 10;
        if v == 0 || i == 0 {
            break;
        }
    }
    write_error_wide(&buf[i..]);
}

fn write_error_sys(err: u32) {
    unsafe {
        write_error_wide(&to_wide(" (error "));
        write_error_num(err);
        write_error_wide(&to_wide(": "));
        let mut buf = [0u16; 256];
        let n = FormatMessageW(
            FORMAT_MESSAGE_FROM_SYSTEM
                | FORMAT_MESSAGE_IGNORE_INSERTS
                | FORMAT_MESSAGE_MAX_WIDTH_MASK,
            std::ptr::null(),
            err,
            0,
            buf.as_mut_ptr(),
            buf.len() as u32,
            std::ptr::null(),
        );
        if n > 0 {
            let msg = &buf[..n as usize];
            let end = msg
                .iter()
                .rposition(|c| !matches!(*c, 0x20 | 0x09 | 0x0D | 0x0A))
                .map_or(0, |i| i + 1);
            write_error_wide(&msg[..end]);
        }
        write_error_bytes(b").\n");
    }
}

fn write_error_ctx(context: &str, err: u32) {
    write_error_wide(&to_wide("Shim: "));
    write_error_wide(&to_wide(context));
    write_error_sys(err);
}

fn to_wide_null(s: &str) -> Vec<u16> {
    to_wide_null_os(OsStr::new(s))
}

fn to_wide_null_os(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().collect()
}

// One GetModuleFileNameW call yields both the shim's directory and its paired .shim path.
fn get_shim_paths() -> Option<(String, String, Vec<u16>)> {
    unsafe {
        const MAX_MODULE_PATH_CHARS: usize = 32768;
        let mut buf = vec![0u16; 260];
        loop {
            let len = GetModuleFileNameW(
                GetModuleHandleW(std::ptr::null()),
                buf.as_mut_ptr(),
                buf.len() as u32,
            );
            if len == 0 {
                write_error_ctx(
                    "The filename of the program could not be determined",
                    GetLastError(),
                );
                return None;
            }
            if (len as usize) < buf.len() {
                let wide = &buf[..len as usize];
                // Directory and message text are lossy; the .shim path opened below is
                // not, so a lone surrogate in the install path still resolves.
                let full = String::from_utf16_lossy(wide);
                let dir = match full.rfind(['\\', '/']) {
                    Some(pos) => full[..pos].to_string(),
                    None => full.clone(),
                };
                // Only replace the extension of the file name, not a dot in a parent directory.
                let name_start = wide
                    .iter()
                    .rposition(|&c| c == b'\\' as u16 || c == b'/' as u16)
                    .map_or(0, |p| p + 1);
                let dot = wide[name_start..]
                    .iter()
                    .rposition(|&c| c == b'.' as u16)
                    .map(|d| name_start + d);
                let mut shim_wide: Vec<u16> = match dot {
                    Some(d) => wide[..d].to_vec(),
                    None => wide.to_vec(),
                };
                shim_wide.extend_from_slice(&to_wide(".shim"));
                let shim = String::from_utf16_lossy(&shim_wide);
                return Some((dir, shim, shim_wide));
            }

            // Truncation returns the required size: grow and retry, capped at the path limit.
            if len as usize >= MAX_MODULE_PATH_CHARS {
                write_error_wide(&to_wide(
                    "Shim: The filename of the program is too long to handle: '",
                ));
                write_error_wide(&to_wide(&String::from_utf16_lossy(
                    &buf[..(len as usize).min(buf.len())],
                )));
                write_error_bytes(b"'.\n");
                return None;
            }
            buf.resize(len as usize + 1, 0);
        }
    }
}

// PE headers are read directly - no image-helper dependency in windows-sys.
fn is_gui_subsystem() -> bool {
    unsafe {
        let h = GetModuleHandleW(std::ptr::null());
        if h == NULL_HANDLE {
            return false;
        }
        let base = h as *const u8;

        let dos_sig = *(base as *const u16);
        if dos_sig != IMAGE_DOS_SIGNATURE {
            return false;
        }

        let pe_offset = *(base.add(0x3C) as *const i32);
        // PE headers live in the first page, so an e_lfanew outside it is a bogus offset.
        if pe_offset <= 0 || pe_offset >= 0x1000 {
            return false;
        }
        let pe_base = base.offset(pe_offset as isize);

        let nt_sig = *(pe_base as *const u32);
        if nt_sig != IMAGE_NT_SIGNATURE {
            return false;
        }

        let subsystem = *(pe_base.add(0x5C) as *const u16);
        subsystem == IMAGE_SUBSYSTEM_WINDOWS_GUI
    }
}

fn parse_bool(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "yes"
    )
}

// Unknown %VAR% is preserved as-is, matching Win32 semantics.
fn expand_env_vars(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let wide = to_wide_null(input);
    unsafe {
        let mut stack = [0u16; 512];
        let actual =
            ExpandEnvironmentStringsW(wide.as_ptr(), stack.as_mut_ptr(), stack.len() as u32);
        // On overflow the API returns the REQUIRED size (larger than the buffer), not 0.
        if actual == 0 {
            write_error_wide(&to_wide(
                "Shim: Could not expand environment variables in '",
            ));
            write_error_wide(&to_wide(input));
            write_error_wide(&to_wide("'"));
            write_error_sys(GetLastError());
            return input.to_string();
        }
        if actual as usize <= stack.len() {
            return String::from_utf16_lossy(&stack[..actual as usize - 1]);
        }

        let mut buf = vec![0u16; actual as usize];
        let written = ExpandEnvironmentStringsW(wide.as_ptr(), buf.as_mut_ptr(), actual);
        if written == 0 || written > actual {
            write_error_wide(&to_wide(
                "Shim: Could not expand environment variables in '",
            ));
            write_error_wide(&to_wide(input));
            write_error_wide(&to_wide("'"));
            write_error_sys(GetLastError());
            return input.to_string();
        }
        String::from_utf16_lossy(&buf[..written as usize - 1])
    }
}

// `%~dp0` expands to `dir`; `%~shimdir%` expands to `shim_dir` when present.
fn normalize_placeholders(value: &mut String, dir: &str, shim_dir: Option<&str>) {
    let mut i = 0;
    while i < value.len() {
        if value.as_bytes()[i] == b'%' {
            let matched = if value[i..]
                .get(..DIR_PLACEHOLDER.len())
                .is_some_and(|s| s.eq_ignore_ascii_case(DIR_PLACEHOLDER))
            {
                Some((DIR_PLACEHOLDER.len(), dir))
            } else if let Some(shim) = shim_dir {
                value[i..]
                    .get(..SHIMDIR_PLACEHOLDER.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(SHIMDIR_PLACEHOLDER))
                    .then_some((SHIMDIR_PLACEHOLDER.len(), shim))
            } else {
                None
            };
            if let Some((len, replacement)) = matched {
                value.replace_range(i..i + len, replacement);
                i += replacement.len();
                if !replacement.ends_with(['\\', '/']) {
                    value.insert(i, '\\');
                    i += 1;
                }
                continue;
            }
        }
        i += 1;
    }
}

// Quotes in .shim values are structural markers, not literal content.
fn expand_and_strip_quotes(value: &str) -> String {
    let mut result = expand_env_vars(value);
    if result.len() >= 2 && result.starts_with('"') && result.ends_with('"') {
        result = result[1..result.len() - 1].to_string();
    }
    result
}

const BOM_UTF8: &[u8] = &[0xEF, 0xBB, 0xBF];

struct MalformedLine;

/// Borrows key/value from the line; callers allocate only when storing.
fn parse_shim_line(line: &str) -> Result<Option<(&str, &str)>, MalformedLine> {
    let line = line.trim_end();

    let trimmed = line.trim_start();
    if trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with(';')
        || trimmed.starts_with("//")
    {
        return Ok(None);
    }

    let sep_pos = line.find('=').ok_or(MalformedLine)?;
    let key = line[..sep_pos].trim();
    if key.is_empty() {
        return Err(MalformedLine); // "= value" has no key
    }
    let value = line[sep_pos + 1..].trim_start();
    Ok(Some((key, value)))
}

fn parse_args_from_cmdline(cmdline: &str) -> Vec<OsString> {
    if cmdline.is_empty() {
        return Vec::new();
    }
    let wide = to_wide_null(cmdline);
    unsafe {
        let mut argc: i32 = 0;
        let argv = CommandLineToArgvW(wide.as_ptr(), &mut argc);
        if argv.is_null() {
            return Vec::new();
        }
        let argc = argc.max(0);
        let mut result = Vec::with_capacity(argc as usize);
        for i in 0..argc as isize {
            let ptr = *argv.offset(i);
            if !ptr.is_null() {
                let mut len = 0usize;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(ptr, len);
                result.push(OsString::from(String::from_utf16_lossy(slice)));
            }
        }
        LocalFree(argv as *mut _);
        result
    }
}

// The shim's own command line, parsed by the same Win32 rules as the other lanes and
// kept in raw UTF-16 so a lone surrogate survives into the child's command line.
fn parse_user_args_from_cmdline() -> Vec<OsString> {
    unsafe {
        let wide = GetCommandLineW();
        if wide.is_null() {
            return Vec::new();
        }
        let mut argc: i32 = 0;
        let argv = CommandLineToArgvW(wide, &mut argc);
        if argv.is_null() {
            return Vec::new();
        }
        let argc = argc.max(0);
        let mut result = Vec::with_capacity(argc as usize);
        for i in 0..argc as isize {
            let ptr = *argv.offset(i);
            if !ptr.is_null() {
                let mut len = 0usize;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                result.push(OsString::from_wide(std::slice::from_raw_parts(ptr, len)));
            }
        }
        LocalFree(argv as *mut _);
        result
    }
}

// Fallback after GetFullPathNameW fails: drop the last component, so %~dp0 is a directory.
fn resolve_failed_dir(to_resolve: &[u16], err: u32) -> String {
    let input = String::from_utf16_lossy(&to_resolve[..to_resolve.len() - 1]);
    write_error_wide(&to_wide("Shim: Could not resolve path '"));
    write_error_wide(&to_resolve[..to_resolve.len() - 1]);
    write_error_wide(&to_wide("'"));
    write_error_sys(err);
    let dir = match input.rfind(['\\', '/']) {
        Some(sep) => input[..sep].to_string(),
        None => input,
    };
    if dir.is_empty() || (!dir.ends_with('\\') && !dir.ends_with('/')) {
        return dir + "\\";
    }
    dir
}

/// True when `wide` is null-terminated and names a file rather than a directory.
fn is_file(wide: &[u16]) -> bool {
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    attrs != INVALID_FILE_ATTRIBUTES && attrs & FILE_ATTRIBUTE_DIRECTORY == 0
}

/// Value of `name` as UTF-16; None when unset or empty.
fn env_wide(name: &str) -> Option<Vec<u16>> {
    let name_w = to_wide_null(name);
    unsafe {
        let mut stack = [0u16; 512];
        let len = GetEnvironmentVariableW(name_w.as_ptr(), stack.as_mut_ptr(), stack.len() as u32);
        if len == 0 {
            return None;
        }
        if (len as usize) < stack.len() {
            return Some(stack[..len as usize].to_vec());
        }
        // Overflow: len is the required size, including the null terminator.
        let mut buf = vec![0u16; len as usize];
        let written = GetEnvironmentVariableW(name_w.as_ptr(), buf.as_mut_ptr(), len);
        if written == 0 || written > len {
            return None;
        }
        Some(buf[..written as usize].to_vec())
    }
}

/// Absolute form of `wide`; a value the platform cannot resolve comes back as written.
fn absolute(wide: &[u16]) -> Vec<u16> {
    let mut terminated = Vec::with_capacity(wide.len() + 1);
    terminated.extend_from_slice(wide);
    terminated.push(0);
    resolve_full_path(&terminated).unwrap_or_else(|_| wide.to_vec())
}

/// None when `wide` is not one pair of wrapping double quotes around its value.
fn unquote(mut wide: &[u16]) -> &[u16] {
    let quote = b'"' as u16;
    while wide.len() >= 2 && wide[0] == quote && wide[wide.len() - 1] == quote {
        wide = &wide[1..wide.len() - 1];
    }
    wide
}

fn find_in_dir(dir: &[u16], name: &str, extensions: &[&str]) -> Option<OsString> {
    let name_w = to_wide(name);
    for ext in extensions {
        let mut candidate = Vec::with_capacity(dir.len() + name_w.len() + 6);
        candidate.extend_from_slice(dir);
        if !dir.is_empty()
            && !dir[dir.len() - 1].eq(&(b'\\' as u16))
            && !dir[dir.len() - 1].eq(&(b'/' as u16))
        {
            candidate.push(b'\\' as u16);
        }
        candidate.extend_from_slice(&name_w);
        candidate.extend_from_slice(&to_wide(ext));
        candidate.push(0);
        if is_file(&candidate) {
            // Absolute, and never lossy: CreateProcessW receives this name verbatim, so a
            // directory entry that is not valid Unicode must survive the round trip.
            return Some(OsString::from_wide(&absolute(
                &candidate[..candidate.len() - 1],
            )));
        }
    }
    None
}

/// One growth path per lane: the size is known only after a failed call, and the
/// error is kept for the caller's diagnostic.
/// `to_resolve` must be null-terminated, as for any Win32 path name.
fn resolve_full_path(to_resolve: &[u16]) -> Result<Vec<u16>, u32> {
    unsafe {
        let mut stack = [0u16; 261];
        let mut len = GetFullPathNameW(
            to_resolve.as_ptr(),
            stack.len() as u32,
            stack.as_mut_ptr(),
            std::ptr::null_mut(),
        );
        if len == 0 {
            return Err(GetLastError());
        }
        if (len as usize) < stack.len() {
            return Ok(stack[..len as usize].to_vec());
        }

        // Overflow: len is the required size, including the null terminator.
        let required = len as usize + 1;
        let mut big = vec![0u16; required];
        len = GetFullPathNameW(
            to_resolve.as_ptr(),
            required as u32,
            big.as_mut_ptr(),
            std::ptr::null_mut(),
        );
        if len == 0 || len as usize >= required {
            return Err(GetLastError());
        }
        Ok(big[..len as usize].to_vec())
    }
}

/// Directory portion with a trailing separator; a value with none yields `\`, as before.
fn directory_of(full: &[u16]) -> String {
    let last_sep = full
        .iter()
        .rposition(|c| *c == b'\\' as u16 || *c == b'/' as u16);
    match last_sep {
        Some(sep) if sep + 1 == full.len() => String::from_utf16_lossy(full),
        Some(sep) => String::from_utf16_lossy(&full[..sep + 1]),
        None => String::from_utf16_lossy(full) + "\\",
    }
}

/// Resolve `path` the way the shell does: a bare name is searched in the current
/// directory and then PATH. CreateProcessW's own order puts the system directories
/// ahead of PATH, which silently changes the target the caller asked for.
fn resolve_target(path: &str) -> Option<OsString> {
    let mut chars = path.chars();
    let _ = chars.next();
    if chars.next() == Some(':') {
        return Some(OsString::from(path));
    }

    if path.contains(['\\', '/']) {
        return Some(OsString::from_wide(&absolute(&to_wide(path))));
    }

    // A name that already carries an extension is used as written, as cmd does.
    let extensions: &[&str] = if path.contains('.') {
        &[""]
    } else {
        &[".com", ".exe"]
    };

    // The variable counts only when it has a value, as in the other lanes.
    let skip_cwd = env_wide("NoDefaultCurrentDirectoryInExePath").is_some();

    // "." absolutised is the working directory, so no second API is needed.
    if !skip_cwd
        && let Ok(cwd) = resolve_full_path(&to_wide_null("."))
        && let Some(hit) = find_in_dir(&cwd, path, extensions)
    {
        return Some(hit);
    }

    if let Some(path_value) = env_wide("PATH") {
        for entry in path_value.split(|c| *c == b';' as u16) {
            // An empty entry would join to the bare name and match the current directory,
            // bypassing the step above; SPEC skips it.
            let dir = unquote(entry);
            if dir.is_empty() {
                continue;
            }
            if let Some(hit) = find_in_dir(dir, path, extensions) {
                return Some(hit);
            }
        }
    }

    None
}

fn resolve_against_base(path: &str, base_dir: &str) -> String {
    let wide_path = to_wide_null(path);
    let wide_base = to_wide_null(base_dir);

    // Rooted per README: the second UTF-16 unit is ':' -- the wchar check the
    // other lanes use; a byte-wise test would misread "é:x" as relative --
    // or the first unit is a separator.
    let is_absolute = (wide_path.len() >= 2 && wide_path[1] == b':' as u16)
        || (wide_path[0] == b'\\' as u16 || wide_path[0] == b'/' as u16);

    let to_resolve = if is_absolute {
        wide_path
    } else {
        let mut combined = wide_base;
        combined.pop(); // drop the null
        combined.push('\\' as u16);
        combined.extend_from_slice(&wide_path[..wide_path.len() - 1]);
        combined.push(0);
        combined
    };

    match resolve_full_path(&to_resolve) {
        Ok(resolved) => directory_of(&resolved),
        Err(err) => resolve_failed_dir(&to_resolve, err),
    }
}

// Windows CreateProcessW quoting rules, on raw UTF-16 units so unpaired surrogates survive.
fn quote_arg(arg: &OsStr) -> Vec<u16> {
    let units: Vec<u16> = arg.encode_wide().collect();
    if units.is_empty() {
        return vec![b'"' as u16, b'"' as u16];
    }

    let needs_quoting = units
        .iter()
        .any(|&c| c == b' ' as u16 || c == b'\t' as u16 || c == b'"' as u16);
    if !needs_quoting {
        return units;
    }

    let mut result: Vec<u16> = Vec::with_capacity(units.len() + 8);
    result.push(b'"' as u16);

    let mut i = 0;
    while i < units.len() {
        if units[i] == b'\\' as u16 {
            let bs_start = i;
            while i < units.len() && units[i] == b'\\' as u16 {
                i += 1;
            }
            let count = i - bs_start;
            if i == units.len() {
                result.extend(std::iter::repeat_n(b'\\' as u16, count * 2));
            } else if units[i] == b'"' as u16 {
                result.extend(std::iter::repeat_n(b'\\' as u16, count * 2 + 1));
                result.push(b'"' as u16);
                i += 1;
            } else {
                result.extend(std::iter::repeat_n(b'\\' as u16, count));
            }
        } else if units[i] == b'"' as u16 {
            result.push(b'\\' as u16);
            result.push(b'"' as u16);
            i += 1;
        } else {
            result.push(units[i]);
            i += 1;
        }
    }

    result.push(b'"' as u16);
    result
}

// Console policy lives in main; a detached GUI shim has no console, so the opens below fail.
fn ensure_standard_handles(si: &mut STARTUPINFOW) {
    unsafe {
        // Handles must be inheritable or the child never receives them.
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: 1,
        };

        let conin = to_wide_null("CONIN$");
        let conout = to_wide_null("CONOUT$");
        let mut replaced = false;

        // GetStartupInfoW reports 0 std handles unless the creator set STARTF_USESTDHANDLES; a fresh CONOUT$ handle is not equivalent to the console's.
        let seeds: [(&mut HANDLE, u32); 3] = [
            (&mut si.hStdInput, STD_INPUT_HANDLE),
            (&mut si.hStdOutput, STD_OUTPUT_HANDLE),
            (&mut si.hStdError, STD_ERROR_HANDLE),
        ];
        for (slot, which) in seeds {
            if *slot == NULL_HANDLE || *slot == INVALID_HANDLE {
                let real: HANDLE = GetStdHandle(which);
                if real != NULL_HANDLE && real != INVALID_HANDLE {
                    *slot = real;
                }
            }
        }

        let slots: [(
            &mut HANDLE,
            *const u16,
            GENERIC_ACCESS_RIGHTS,
            FILE_SHARE_MODE,
        ); 3] = [
            (
                &mut si.hStdInput,
                conin.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ,
            ),
            (
                &mut si.hStdOutput,
                conout.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_WRITE,
            ),
            (
                &mut si.hStdError,
                conout.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_WRITE,
            ),
        ];
        for (slot, name, access, share) in slots {
            if *slot != NULL_HANDLE && *slot != INVALID_HANDLE {
                continue;
            }
            let h: HANDLE = CreateFileW(name, access, share, &sa, OPEN_EXISTING, 0, NULL_HANDLE);
            *slot = if h == INVALID_HANDLE { NULL_HANDLE } else { h };
            if *slot != NULL_HANDLE {
                replaced = true;
            }
        }

        if replaced {
            si.dwFlags |= STARTF_USESTDHANDLES;
        }
        // Handles live for the process lifetime - do not close.
    }
}

fn parse_shim_info(cur_dir: &str, shim_path: &str, shim_wide: &[u16]) -> ShimInfo {
    let mut info = ShimInfo::default();

    let mut raw = Vec::new();
    let shim_os = OsString::from_wide(shim_wide);
    let mut shim_file = match File::open(&shim_os) {
        Ok(f) => f,
        Err(e) => {
            let err = e.raw_os_error().unwrap_or(0) as u32;
            write_error_wide(&to_wide("Shim: Cannot open shim file for read: '"));
            write_error_wide(&to_wide(shim_path));
            write_error_wide(&to_wide("'"));
            write_error_sys(err);
            return info;
        }
    };
    if let Err(e) = shim_file.read_to_end(&mut raw) {
        let err = e.raw_os_error().unwrap_or(0) as u32;
        write_error_wide(&to_wide("Shim: Cannot read shim file: '"));
        write_error_wide(&to_wide(shim_path));
        write_error_wide(&to_wide("'"));
        write_error_sys(err);
        return info;
    }

    let body: &[u8] = raw.strip_prefix(BOM_UTF8).unwrap_or(&raw);

    let mut all_lines: Vec<&str> = Vec::with_capacity(body.len() / 16 + 1);
    for chunk in body.split(|&b| b == b'\n') {
        let Ok(line) = std::str::from_utf8(chunk) else {
            write_error_bytes(b"Shim: invalid UTF-8 line in shim file\n");
            continue;
        };
        // Classified here, not in a pass: only this loop sees every line.
        if parse_shim_line(line).is_err() {
            write_error_wide(&to_wide("Shim: malformed line '"));
            write_error_wide(&to_wide(line.trim_end()));
            write_error_wide(&to_wide("' in shim file '"));
            write_error_wide(&to_wide(shim_path));
            write_error_wide(&to_wide("': expected 'key = value'.\n"));
            return ShimInfo::default();
        }
        all_lines.push(line);
    }

    // %~dp0 means the *target* exe directory, not the shim's own. Pass 1 resolves
    // the last path to absolute so pass 2 can expand %~dp0 against the right base.
    // A path value may itself use %~dp0, which there refers to the shim's own directory.
    let mut target_dir = cur_dir.to_string();
    let mut resolved_target: Option<OsString> = None;
    for line in &all_lines {
        let Ok(Some((key, value))) = parse_shim_line(line) else {
            continue;
        };
        if !key.eq_ignore_ascii_case("path") {
            continue;
        }
        let mut path_val = value.to_string();
        normalize_placeholders(&mut path_val, cur_dir, None);
        let expanded = expand_and_strip_quotes(&path_val);
        resolved_target = resolve_target(&expanded);
        let resolved_str = resolved_target
            .as_ref()
            .map(|s| s.to_string_lossy().into_owned());
        target_dir = resolve_against_base(resolved_str.as_deref().unwrap_or(&expanded), cur_dir);
    }
    info.resolved = resolved_target;

    for line in &all_lines {
        let Ok(Some((key, value))) = parse_shim_line(line) else {
            continue;
        };

        if key.eq_ignore_ascii_case("path") {
            let mut path_val = value.to_string();
            normalize_placeholders(&mut path_val, cur_dir, None);
            info.path = Some(expand_and_strip_quotes(&path_val));
        } else if key.eq_ignore_ascii_case("args") {
            let mut args_str = value.to_string();
            normalize_placeholders(&mut args_str, &target_dir, Some(cur_dir));
            if !args_str.is_empty() {
                info.args.extend(parse_args_from_cmdline(&args_str));
            }
        } else if key.eq_ignore_ascii_case("cwd") || key.eq_ignore_ascii_case("workdir") {
            let mut cwd_str = value.to_string();
            normalize_placeholders(&mut cwd_str, &target_dir, Some(cur_dir));
            info.cwd = Some(expand_and_strip_quotes(&cwd_str));
        } else if key.eq_ignore_ascii_case("elevate") || key.eq_ignore_ascii_case("runas") {
            info.elevate = parse_bool(value);
        } else {
            const ENV_FORCE_PREFIX: &str = "env!:";
            let force_name = key
                .get(..ENV_FORCE_PREFIX.len())
                .filter(|head| head.eq_ignore_ascii_case(ENV_FORCE_PREFIX))
                .and_then(|_| key.get(ENV_FORCE_PREFIX.len()..));
            if let Some(name) = force_name {
                if name.is_empty() {
                    write_error_wide(&to_wide(
                        "Shim: empty variable name after 'env!:' in shim file\n",
                    ));
                    continue;
                }
                let mut env_val = value.to_string();
                normalize_placeholders(&mut env_val, &target_dir, Some(cur_dir));
                info.env
                    .push((name.to_string(), expand_and_strip_quotes(&env_val), false));
                continue;
            }

            let name = ["env?:", "env:"]
                .iter()
                .copied()
                .find_map(|p| {
                    key.get(..p.len())
                        .filter(|h| h.eq_ignore_ascii_case(p))
                        .map(|_| &key[p.len()..])
                })
                .unwrap_or(key);
            if name.is_empty() {
                write_error_wide(&to_wide(
                    "Shim: empty variable name after 'env:' or 'env?:' in shim file\n",
                ));
                continue;
            }
            let mut env_val = value.to_string();
            normalize_placeholders(&mut env_val, &target_dir, Some(cur_dir));
            info.env
                .push((name.to_string(), expand_and_strip_quotes(&env_val), true));
        }
    }

    if info.path.as_deref() == Some("") {
        info.path = None;
    }

    if info.path.is_none() {
        write_error_wide(&to_wide("Shim: 'path' not found in shim file '"));
        write_error_wide(&to_wide(shim_path));
        write_error_wide(&to_wide("'.\n"));
    } else if info
        .path
        .as_deref()
        .is_some_and(|p| p.starts_with(['\\', '/']))
    {
        info.path = None;
        write_error_wide(&to_wide(
            "Shim: 'path' must not begin with a separator in shim file '",
        ));
        write_error_wide(&to_wide(shim_path));
        write_error_wide(&to_wide("'.\n"));
    }

    info
}

fn build_params(args: &[OsString]) -> Vec<u16> {
    let mut p: Vec<u16> = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            p.push(b' ' as u16);
        }
        p.extend_from_slice(&quote_arg(arg));
    }
    p.push(0);
    p
}

fn launch_elevated(
    path_w: &[u16],
    params: &[u16],
    cwd: Option<&[u16]>,
    job_handle: HANDLE,
) -> (HANDLE, HANDLE) {
    unsafe {
        let runas = to_wide_null("runas");
        let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
        sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.fMask = SEE_MASK_NOCLOSEPROCESS;
        sei.lpFile = path_w.as_ptr();
        sei.lpParameters = if params.len() <= 1 {
            std::ptr::null()
        } else {
            params.as_ptr()
        };
        sei.lpDirectory = cwd.map_or(std::ptr::null(), |c| c.as_ptr());
        sei.lpVerb = runas.as_ptr();
        sei.nShow = SW_SHOW;

        if ShellExecuteExW(&mut sei) == 0 {
            // On failure hInstApp holds an SE_ERR_* value (<=32); otherwise use GetLastError.
            let mut err = match sei.hInstApp as isize {
                0..=32 => sei.hInstApp as isize as u32,
                _ => 0,
            };
            if err == 0 {
                err = GetLastError();
            }
            if err == 0 {
                err = 1;
            }
            write_error_ctx("Unable to create elevated process", err);
            return (NULL_HANDLE, NULL_HANDLE);
        }

        let proc_handle: HANDLE = sei.hProcess;
        if job_handle != NULL_HANDLE
            && proc_handle != NULL_HANDLE
            && AssignProcessToJobObject(job_handle, proc_handle) == 0
        {
            write_error_ctx("Could not assign process to job object", GetLastError());
        }

        (proc_handle, NULL_HANDLE)
    }
}

fn set_env(key: &str, value: &str) {
    unsafe {
        let key_w = to_wide_null(key);
        let value_w = to_wide_null(value);
        if SetEnvironmentVariableW(key_w.as_ptr(), value_w.as_ptr()) == 0 {
            let err = GetLastError();
            write_error_wide(&to_wide("Shim: Could not set environment variable '"));
            write_error_wide(&to_wide(key));
            write_error_wide(&to_wide("'"));
            write_error_sys(err);
        }
    }
}

// Member from creation, so a shim killed mid-launch cannot leave the child behind; false when
// the platform has no such attribute, which is the only case that creates it suspended instead.
fn attach_job_list(
    siex: &mut STARTUPINFOEXW,
    job_handle: &HANDLE,
    storage: &mut Vec<usize>,
) -> bool {
    let mut size: usize = 0;
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
    // usize elements keep the list pointer-aligned.
    storage.resize(size.div_ceil(std::mem::size_of::<usize>()), 0);
    let attributes: LPPROC_THREAD_ATTRIBUTE_LIST = storage.as_mut_ptr().cast();
    unsafe {
        if InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) == 0 {
            return false;
        }
        let attached = UpdateProcThreadAttribute(
            attributes,
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            (job_handle as *const HANDLE).cast(),
            std::mem::size_of::<HANDLE>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        ) != 0;
        if attached {
            siex.lpAttributeList = attributes;
        } else {
            DeleteProcThreadAttributeList(attributes);
        }
        attached
    }
}

fn make_process(info: &ShimInfo, job_handle: HANDLE) -> (HANDLE, HANDLE) {
    let raw_path = match &info.path {
        Some(p) => p,
        None => return (NULL_HANDLE, NULL_HANDLE),
    };

    // Child inherits the updated environment block, hence before CreateProcessW.
    for (key, value, is_default) in &info.env {
        if *is_default {
            let key_w = to_wide_null(key);
            let mut existing = [0u16; 1];
            if unsafe { GetEnvironmentVariableW(key_w.as_ptr(), existing.as_mut_ptr(), 1) } != 0 {
                continue;
            }
        }
        set_env(key, value);
    }

    let path_os: &OsStr = match &info.resolved {
        Some(resolved) => resolved.as_os_str(),
        None => OsStr::new(raw_path),
    };

    // Keep the command line in UTF-16 end to end: quote_arg already preserves
    // unpaired surrogates, so a lossy round-trip here would destroy them.
    let mut cmd = {
        let mut c = quote_arg(path_os);
        for arg in &info.args {
            c.push(b' ' as u16);
            c.extend_from_slice(&quote_arg(arg));
        }
        c.push(0);
        c
    };
    let path_w = to_wide_null_os(path_os);

    // A bare name that was not found is a launch failure, not a wider search.
    if info.resolved.is_none() {
        write_error_wide(&to_wide("Shim: Could not create process with command '"));
        write_error_wide(&to_wide(&String::from_utf16_lossy(&cmd[..cmd.len() - 1])));
        write_error_wide(&to_wide("'"));
        write_error_sys(ERROR_FILE_NOT_FOUND);
        return (NULL_HANDLE, NULL_HANDLE);
    }

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    unsafe {
        GetStartupInfoW(&mut si);
        ensure_standard_handles(&mut si);
    }

    let cwd_w = info.cwd.as_ref().map(|c| to_wide_null(c));
    let cwd_ptr = match &cwd_w {
        Some(cwd) => cwd.as_ptr(),
        None => std::ptr::null(),
    };

    if info.elevate {
        let params = build_params(&info.args);
        return launch_elevated(path_w.as_slice(), &params, cwd_w.as_deref(), job_handle);
    }

    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    // Without the flag a console target gets a fresh windowed console; the flag is right
    // only when the creator owns the output -- otherwise it needs a console of its own.
    // GetConsoleProcessList, not GetConsoleWindow: NULL also means a windowless console.
    let mut console_pid: u32 = 0;
    let mut creation_flags = 0;
    let stdout: HANDLE = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let creator_owns_output = si.dwFlags & STARTF_USESTDHANDLES != 0
        || (stdout != NULL_HANDLE && stdout != INVALID_HANDLE);
    if creator_owns_output && unsafe { GetConsoleProcessList(&mut console_pid, 1) } == 0 {
        creation_flags |= CREATE_NO_WINDOW;
    }

    // SUSPENDED without the attribute only: then the child must join the job before it can spawn.
    let mut siex = STARTUPINFOEXW {
        StartupInfo: si,
        lpAttributeList: std::ptr::null_mut(),
    };
    let mut storage: Vec<usize> = Vec::new();
    let in_job = job_handle != NULL_HANDLE && attach_job_list(&mut siex, &job_handle, &mut storage);
    let creation_flags = if in_job {
        siex.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        creation_flags | EXTENDED_STARTUPINFO_PRESENT
    } else {
        creation_flags | CREATE_SUSPENDED
    };

    let created = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            creation_flags,
            std::ptr::null(),
            cwd_ptr,
            &siex.StartupInfo,
            &mut pi,
        )
    } != 0;
    let create_err = if created {
        0
    } else {
        unsafe { GetLastError() }
    };
    if in_job {
        unsafe { DeleteProcThreadAttributeList(siex.lpAttributeList) };
    }

    if created {
        if !in_job {
            if job_handle != NULL_HANDLE
                && unsafe { AssignProcessToJobObject(job_handle, pi.hProcess) } == 0
            {
                unsafe {
                    write_error_ctx("Could not assign process to job object", GetLastError());
                }
            }
            // A failed resume would leave the shim blocked in WaitForSingleObject forever.
            if unsafe { ResumeThread(pi.hThread) } == u32::MAX {
                let err = unsafe { GetLastError() };
                unsafe {
                    write_error_ctx("Could not resume suspended process", err);
                    // No job to end when CreateJobObjectW failed, so terminate the child itself.
                    if job_handle != NULL_HANDLE {
                        TerminateJobObject(job_handle, 1);
                    } else {
                        TerminateProcess(pi.hProcess, 1);
                    }
                    CloseHandle(pi.hThread);
                    CloseHandle(pi.hProcess);
                }
                std::process::exit(1);
            }
        }
        return (pi.hProcess, pi.hThread);
    }

    // Target manifest requires elevation: retry through ShellExecuteExW.
    if create_err == ERROR_ELEVATION_REQUIRED {
        let params = build_params(&info.args);
        return launch_elevated(path_w.as_slice(), &params, cwd_w.as_deref(), job_handle);
    }

    write_error_wide(&to_wide("Shim: Could not create process with command '"));
    // Lossy copy only for the message; the spawn above used the raw UTF-16 line.
    write_error_wide(&to_wide(&String::from_utf16_lossy(&cmd[..cmd.len() - 1])));
    write_error_wide(&to_wide("'"));
    write_error_sys(create_err);
    (NULL_HANDLE, NULL_HANDLE)
}

// Swallow the known console control events so only the child handles them.
extern "system" fn ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        0 | 1 | 2 | 5 | 6 => 1,
        _ => 0,
    }
}

fn try_print_version(shim_path: &str, shim_wide: &[u16], user_args: &[OsString]) -> bool {
    if user_args.len() > 2
        || (user_args.len() == 2
            && user_args[1].to_str() != Some("--version")
            && user_args[1].to_str() != Some("-v"))
    {
        return false;
    }
    let name = shim_path.rsplit(['\\', '/']).next().unwrap_or(shim_path);
    if !name.eq_ignore_ascii_case("shim.shim") {
        return false;
    }

    let shim_os = OsString::from_wide(shim_wide);
    match File::open(&shim_os) {
        Ok(_) => return false,
        Err(e) => {
            let err = e.raw_os_error().unwrap_or(0) as u32;
            if err != ERROR_FILE_NOT_FOUND && err != ERROR_PATH_NOT_FOUND {
                return false;
            }
        }
    }

    write_stdout_bytes(b"shim ");
    write_stdout_bytes(SHIM_VERSION.as_bytes());
    write_stdout_bytes(b" (");
    write_stdout_bytes(SHIM_IMPL.as_bytes());
    write_stdout_bytes(b")\nFeatures: ");
    write_stdout_bytes(SHIM_FEATURES.as_bytes());
    write_stdout_bytes(b"\n");
    true
}

fn main() {
    let (cur_dir, shim_path, shim_wide) = match get_shim_paths() {
        Some(p) => p,
        None => std::process::exit(1),
    };
    let user_args = parse_user_args_from_cmdline();
    if try_print_version(&shim_path, &shim_wide, &user_args) {
        return;
    }

    let mut info = parse_shim_info(&cur_dir, &shim_path, &shim_wide);

    if info.path.is_none() {
        std::process::exit(1);
    }

    let has_user_args = user_args.len() > 1;

    for arg_str in user_args.into_iter().skip(1) {
        info.args.push(arg_str);
    }

    // A GUI-subsystem shim would flash a console; with args it behaves as a CLI
    // tool, so it re-attaches to the parent console for output.
    let is_gui = is_gui_subsystem();
    if is_gui {
        if has_user_args || !info.args.is_empty() {
            unsafe {
                AttachConsole(ATTACH_PARENT_PROCESS);
            }
        } else {
            unsafe {
                FreeConsole();
            }
        }
    }

    let job_handle: HANDLE = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };

    if job_handle != NULL_HANDLE {
        unsafe {
            let mut jeli: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            jeli.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
            let ok = SetInformationJobObject(
                job_handle,
                JobObjectExtendedLimitInformation,
                &jeli as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                write_error_ctx("Could not set job object limits", GetLastError());
            }
        }
    } else {
        unsafe {
            write_error_ctx("Could not create job object", GetLastError());
        }
    }

    // Before spawn: a Ctrl event in the gap would kill the shim and
    // KILL_ON_JOB_CLOSE would take the child down with it.
    unsafe {
        SetConsoleCtrlHandler(Some(ctrl_handler), 1);
    }

    let (process_handle, thread_handle) = make_process(&info, job_handle);

    if process_handle == NULL_HANDLE {
        std::process::exit(1);
    }

    unsafe {
        if WaitForSingleObject(process_handle, INFINITE) == WAIT_FAILED {
            write_error_ctx("Could not wait for process to exit", GetLastError());
            std::process::exit(1);
        }

        let mut exit_code: u32 = 1;
        if GetExitCodeProcess(process_handle, &mut exit_code) == 0 {
            write_error_ctx("Could not get child exit code", GetLastError());
            exit_code = 1;
        }

        if thread_handle != NULL_HANDLE {
            CloseHandle(thread_handle);
        }
        CloseHandle(process_handle);
        if job_handle != NULL_HANDLE {
            CloseHandle(job_handle);
        }

        std::process::exit(exit_code as i32);
    }
}
