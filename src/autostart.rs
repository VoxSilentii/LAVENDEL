//! Two existing autostart mechanisms, exactly one active at a time.
//!
//! * `standard` is the legacy per-user `HKCU\...\Run` value `NJ-Wallpaper`.
//! * `fast` is the existing Task Scheduler task `LAVENDEL Early Start`; its name, logon trigger
//!   and action are compatibility identifiers and are never rewritten here. The task is only
//!   created (with the same command the old code used), enabled, disabled or deleted.
//!
//! Reading uses `schtasks /Query /XML`, so the settings page shows the real Windows state
//! instead of the TOML mirror. Windows omits `<Enabled>` for an enabled task, so a missing
//! element inside `<Settings>` means *enabled*, not *missing task*.
//!
//! `schtasks` is a Windows component; no dependency is added. Its XML is UTF-8 even though the
//! header says UTF-16, while its diagnostics are written in the OEM code page (CP866 on a
//! Russian system). `decode_output` therefore tries UTF-16, then strict UTF-8, then the actual
//! OEM/ANSI code page. A failure keeps the real system message, its exiting stage, exit code and
//! Win32 code instead of collapsing everything into "permission denied".
//!
//! A task registered by an elevated installer is owned by `BUILTIN\Administrators` and grants
//! an ordinary user only read access. Windows cannot change such a task without elevation, so
//! the change is attempted once; if Windows says "access denied" and the current user is an
//! administrator (possibly with a filtered token), only the task helper is restarted elevated.
//! The whole application is never forced to run as administrator. A user who cannot elevate
//! gets a precise explanation, and nothing is changed.
use crate::config::AutostartMode;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::Globalization::{GetACP, GetOEMCP, MultiByteToWideChar, MB_ERR_INVALID_CHARS};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevationType, TOKEN_ELEVATION_TYPE, TOKEN_QUERY,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
    RRF_RT_REG_BINARY, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject, INFINITE,
};
use windows::Win32::UI::Shell::{
    IsUserAnAdmin, ShellExecuteExW, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

/// The task the installer / early-start setup already uses. The name is a compatibility
/// identifier and must not change.
pub const TASK_NAME: &str = "LAVENDEL Early Start";
/// The legacy value this project used before the task existed.
pub const RUN_VALUE: &str = "NJ-Wallpaper";
const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const STARTUP_APPROVED_RUN_KEY: PCWSTR =
    w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");
const ADMINISTRATOR_CANCELLED: u32 = 1223;

/// State of the Task Scheduler mechanism. `Missing` and `Unknown` are deliberately different:
/// a failed query must not look like "no task".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskState {
    #[default]
    Missing,
    Enabled,
    Disabled,
    Unknown,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskState::Missing => "Missing",
            TaskState::Enabled => "Enabled",
            TaskState::Disabled => "Disabled",
            TaskState::Unknown => "Unknown",
        }
    }
}

/// State of the legacy Run value. A value can exist but be switched off through
/// `Explorer\StartupApproved\Run`; that is `Disabled`, not `Missing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RunState {
    #[default]
    Missing,
    Enabled,
    Disabled,
    Unknown,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            RunState::Missing => "Missing",
            RunState::Enabled => "Enabled",
            RunState::Disabled => "Disabled",
            RunState::Unknown => "Unknown",
        }
    }
}

/// Whether the current process can write the existing task file. A missing task is not reported
/// as denied: creating one is a separate operation that Windows may still reject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaskAccess {
    #[default]
    Unknown,
    Writable,
    Denied,
    Missing,
}

/// The real Windows state. `error` carries a readable query problem so the settings page can
/// tell "off" from "could not ask Windows". `needs_admin` is true when the fast task exists but
/// Windows protects it from this account.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Status {
    pub task: TaskState,
    pub run: RunState,
    pub conflict: bool,
    pub error: Option<String>,
    pub needs_admin: bool,
}

impl Status {
    fn new(task: TaskState, run: RunState, error: Option<String>) -> Self {
        Status {
            task,
            run,
            conflict: task == TaskState::Enabled && run == RunState::Enabled,
            error,
            needs_admin: false,
        }
    }

    /// The mode Windows actually implements. `None` means at least one mechanism could not be
    /// read and no active mechanism was proven, so the caller must not claim a definite mode.
    pub fn mode(&self) -> Option<AutostartMode> {
        if self.task == TaskState::Enabled {
            Some(AutostartMode::Fast)
        } else if self.run == RunState::Enabled {
            Some(AutostartMode::Standard)
        } else if self.task == TaskState::Unknown || self.run == RunState::Unknown {
            None
        } else {
            Some(AutostartMode::Disabled)
        }
    }
}

/// A failed autostart operation with everything needed to diagnose it without guessing:
/// the transaction stage, the exact command (redacted), its exit code, the decoded system
/// message and the Win32 code when one is available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartError {
    pub stage: &'static str,
    pub command: Option<String>,
    pub exit_code: Option<i32>,
    pub system_code: Option<u32>,
    pub message: String,
    pub needs_admin: bool,
}

impl AutostartError {
    fn new(stage: &'static str, message: impl Into<String>) -> Self {
        Self {
            stage,
            command: None,
            exit_code: None,
            system_code: None,
            message: message.into(),
            needs_admin: false,
        }
    }

    fn with_code(stage: &'static str, message: impl Into<String>, code: u32) -> Self {
        Self {
            stage,
            command: None,
            exit_code: None,
            system_code: Some(code),
            message: message.into(),
            needs_admin: code == 5 || code == 1314,
        }
    }

    fn needs_admin(stage: &'static str) -> Self {
        Self {
            stage,
            command: None,
            exit_code: None,
            system_code: Some(5),
            message: "the fast-start task is read-only for this account".into(),
            needs_admin: true,
        }
    }

    /// The short text for the settings dialog: the real system message, not a replacement.
    pub fn user_detail(&self) -> String {
        let mut parts = Vec::new();
        if !self.message.trim().is_empty() {
            parts.push(self.message.trim().to_string());
        }
        if let Some(code) = self.exit_code {
            parts.push(format!("exit code {code}"));
        }
        if let Some(code) = self.system_code {
            parts.push(format!("system code 0x{code:08X}"));
        }
        parts.join(" · ")
    }
}

impl std::fmt::Display for AutostartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.stage, self.message)?;
        if let Some(command) = &self.command {
            write!(f, " [command: {command}]")?;
        }
        if let Some(code) = self.exit_code {
            write!(f, " [exit {code}]")?;
        }
        if let Some(code) = self.system_code {
            write!(f, " [code 0x{code:08X}]")?;
        }
        if self.needs_admin {
            write!(f, " [administrator required]")?;
        }
        Ok(())
    }
}

/// The exact work one change has to do. Pure, so every transition can be tested without touching
/// the real task or registry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Plan {
    create_task: bool,
    enable_task: bool,
    disable_task: bool,
    write_run: bool,
    remove_run: bool,
}

/// Keep the requested mode and never leave both mechanisms active:
/// * `fast` removes/does not create the Run value and uses only the task;
/// * `standard` disables the task before creating the Run value;
/// * `disabled` disables the task and removes the Run value.
fn plan(mode: AutostartMode, task: TaskState, run: RunState) -> Plan {
    match mode {
        AutostartMode::Disabled => Plan {
            disable_task: matches!(task, TaskState::Enabled | TaskState::Unknown),
            remove_run: run != RunState::Missing,
            ..Plan::default()
        },
        AutostartMode::Standard => Plan {
            disable_task: matches!(task, TaskState::Enabled | TaskState::Unknown),
            write_run: run != RunState::Enabled,
            ..Plan::default()
        },
        AutostartMode::Fast => Plan {
            create_task: task == TaskState::Missing,
            enable_task: matches!(task, TaskState::Disabled | TaskState::Unknown),
            remove_run: run != RunState::Missing,
            ..Plan::default()
        },
    }
}

/// Read the `<Enabled>` element inside `<Settings>` of `schtasks /Query /XML`.
///
/// Windows writes `<Enabled>false</Enabled>` only for a disabled task; an enabled task has no
/// element because `true` is the schema default. Therefore a valid task XML without the element
/// is `Some(true)`. A trigger's own `<Enabled>` must not be mistaken for the task state, hence the
/// `<Settings>` scope. Text that is not task XML at all yields `None`.
fn task_enabled_from_xml(xml: &str) -> Option<bool> {
    let low = xml.to_ascii_lowercase();
    if !low.contains("<task") && !low.contains("<settings") {
        return None;
    }
    let (start, end) = match low.find("<settings") {
        Some(s) => {
            let open_end = low[s..].find('>').map(|e| s + e + 1).unwrap_or(low.len());
            let self_closing = low[s..open_end].trim_end().ends_with("/>");
            let end = if self_closing {
                open_end
            } else {
                low[s..].find("</settings>").map(|e| s + e + "</settings>".len()).unwrap_or(low.len())
            };
            (s, end)
        }
        None => (0, low.len()),
    };
    let scope = &low[start..end];
    let Some(open) = scope.find("<enabled>") else {
        return Some(true); // default for a task: enabled
    };
    let after = &scope[open + "<enabled>".len()..];
    let close = after.find("</enabled>")?;
    match after[..close].trim() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Decode a stream from `schtasks` using the encoding it actually uses.
///
/// `schtasks /Query /XML` writes UTF-8 (despite the `encoding="UTF-16"` declaration), while its
/// console diagnostics are written in the OEM code page (CP866 on a Russian system). UTF-8 is
/// checked strictly, so CP866 bytes are never silently replaced with `?`; only then are the OEM
/// and ANSI code pages tried. CR/LF variants and stray NULs are normalised for display.
fn decode_output(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    let text = if bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] == 0xFE {
        decode_utf16(&bytes[2..], true)
    } else if bytes.len() >= 2 && bytes[0] == 0xFE && bytes[1] == 0xFF {
        decode_utf16(&bytes[2..], false)
    } else if let Some(little_endian) = utf16_lane(bytes) {
        decode_utf16(bytes, little_endian)
    } else if let Ok(text) = std::str::from_utf8(bytes) {
        text.to_string()
    } else if let Some(text) = decode_codepage(bytes, unsafe { GetOEMCP() }) {
        text
    } else if let Some(text) = decode_codepage(bytes, unsafe { GetACP() }) {
        text
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    normalize_newlines(&text)
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let mut units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    String::from_utf16_lossy(&units)
}

/// Detect BOM-less UTF-16 by the NUL pattern in the first bytes of the stream: ASCII text in
/// UTF-16LE has NULs at odd offsets, UTF-16BE at even offsets. Returns `true` for LE.
fn utf16_lane(bytes: &[u8]) -> Option<bool> {
    if bytes.len() < 4 || bytes.len() % 2 != 0 {
        return None;
    }
    let sample = &bytes[..bytes.len().min(256)];
    let pairs = sample.len() / 2;
    let even_nul = sample.iter().step_by(2).filter(|b| **b == 0).count();
    let odd_nul = sample.iter().skip(1).step_by(2).filter(|b| **b == 0).count();
    if odd_nul * 4 >= pairs * 3 && odd_nul > even_nul {
        Some(true)
    } else if even_nul * 4 >= pairs * 3 && even_nul > odd_nul {
        Some(false)
    } else {
        None
    }
}

fn decode_codepage(bytes: &[u8], codepage: u32) -> Option<String> {
    if bytes.is_empty() || codepage == 0 {
        return None;
    }
    unsafe {
        let needed = MultiByteToWideChar(codepage, MB_ERR_INVALID_CHARS, bytes, None);
        if needed <= 0 {
            return None;
        }
        let mut buffer = vec![0u16; needed as usize];
        let written = MultiByteToWideChar(codepage, MB_ERR_INVALID_CHARS, bytes, Some(&mut buffer));
        if written <= 0 {
            return None;
        }
        buffer.truncate(written as usize);
        Some(String::from_utf16_lossy(&buffer))
    }
}

fn normalize_newlines(text: &str) -> String {
    text.replace("\r\r\n", "\n")
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\0', "")
}

fn schtasks() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join("schtasks.exe")
}

fn tasks_dir() -> PathBuf {
    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join("Tasks")
}

/// Whether the current process can write the existing task file. Opening it for writing is a
/// cheap, side-effect-free probe: a task registered by an elevated installer gives an ordinary
/// user read-only access, which is exactly the access-denied case that used to surface only after
/// a failed `schtasks /Change`.
fn task_access() -> TaskAccess {
    let path = tasks_dir().join(TASK_NAME);
    match std::fs::OpenOptions::new().write(true).open(&path) {
        Ok(file) => {
            drop(file);
            TaskAccess::Writable
        }
        Err(error) => match error.raw_os_error() {
            Some(5) | Some(1314) => TaskAccess::Denied,
            Some(2) | Some(3) => TaskAccess::Missing,
            _ => TaskAccess::Unknown,
        },
    }
}

fn elevation_type() -> Option<TOKEN_ELEVATION_TYPE> {
    unsafe {
        let mut token = windows::Win32::Foundation::HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut kind = TOKEN_ELEVATION_TYPE(0);
        let mut size = 0u32;
        let result = GetTokenInformation(
            token,
            TokenElevationType,
            Some(&mut kind as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION_TYPE>() as u32,
            &mut size,
        );
        let _ = CloseHandle(token);
        result.ok().map(|_| kind)
    }
}

/// `TokenElevationTypeLimited` is exactly the split-token case: the account is a member of
/// Administrators, but the current token has the group set to "deny only". `IsUserAnAdmin()`
/// answers false for it even though Windows can show a UAC consent prompt. `Full` is an already
/// elevated administrator. `Default` is either a standard user or an administrator with UAC
/// disabled, so only that case falls back to the group-membership answer.
fn elevation_allows_uac(kind: TOKEN_ELEVATION_TYPE) -> bool {
    matches!(kind.0, 2 | 3)
}

fn is_admin_member() -> bool {
    match elevation_type() {
        Some(kind) if elevation_allows_uac(kind) => true,
        _ => unsafe { IsUserAnAdmin().as_bool() },
    }
}

/// True when Windows can show a UAC consent for this account (a filtered administrator token).
/// A standard user is not offered a prompt that could never be satisfied.
pub fn can_elevate() -> bool {
    is_admin_member()
}

/// Replace the user's profile paths with environment tokens before anything is logged.
fn redact(text: &str) -> String {
    let mut out = text.to_string();
    for variable in ["LOCALAPPDATA", "APPDATA", "USERPROFILE", "SystemRoot", "TEMP"] {
        if let Some(value) = std::env::var_os(variable) {
            let value = value.to_string_lossy();
            if !value.is_empty() {
                out = out.replace(value.as_ref(), &format!("%{variable}%"));
                let lower = value.to_lowercase();
                if lower != value.as_ref() {
                    out = out.replace(&lower, &format!("%{variable}%"));
                }
            }
        }
    }
    if let Some(start) = out.to_lowercase().find(r"c:\users\") {
        let name_start = start + r"c:\users\".len();
        if let Some(length) = out[name_start..].find('\\') {
            out.replace_range(name_start..name_start + length, "<user>");
        }
    }
    out
}

/// The command as it is logged and shown in diagnostics; never executed.
fn command_line(args: &[&str]) -> String {
    let mut line = String::from("schtasks");
    for arg in args {
        line.push(' ');
        if arg.is_empty() || arg.chars().any(|c| c.is_whitespace() || c == '"') {
            line.push('"');
            line.push_str(&arg.replace('"', "\\\""));
            line.push('"');
        } else {
            line.push_str(arg);
        }
    }
    redact(&line)
}

fn truncate(text: &str, max: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max {
        text.to_string()
    } else {
        text.chars().take(max).collect::<String>() + "…"
    }
}

fn log_command(stage: &str, args: &[&str], out: &Output) {
    let stdout = decode_output(&out.stdout);
    let stderr = decode_output(&out.stderr);
    crate::app::log(&format!(
        "autostart: {stage}: {} -> exit={} stdout={:?} stderr={:?}",
        command_line(args),
        out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
        truncate(&stdout, 400),
        truncate(&stderr, 400)
    ));
}

fn is_access_denied(message: &str) -> bool {
    let low = message.to_lowercase();
    [
        "access is denied",
        "access denied",
        "отказано в доступе",
        "0x80070005",
        "e_accessdenied",
        "privilege not held",
    ]
    .iter()
    .any(|marker| low.contains(marker))
}

fn extract_code(message: &str) -> Option<u32> {
    let low = message.to_lowercase();
    if let Some(start) = low.find("0x") {
        let digits: String = low[start + 2..]
            .chars()
            .take_while(|c| c.is_ascii_hexdigit())
            .collect();
        if let Ok(code) = u32::from_str_radix(&digits, 16) {
            return Some(code);
        }
    }
    for start in low.match_indices("error ").map(|(start, _)| start) {
        let digits: String = low[start + 6..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if let Ok(code) = digits.parse::<u32>() {
            return Some(code);
        }
    }
    None
}

fn hresult_win32(hr: i32) -> Option<u32> {
    let raw = hr as u32;
    if raw & 0xFFFF_0000 == 0x8007_0000 {
        Some(raw & 0xFFFF)
    } else if raw < 0x8000_0000 {
        Some(raw)
    } else {
        None
    }
}

fn command_error(stage: &'static str, args: &[&str], out: &Output) -> AutostartError {
    let stdout = decode_output(&out.stdout);
    let stderr = decode_output(&out.stderr);
    let message = if !stderr.trim().is_empty() {
        stderr.trim().to_string()
    } else if !stdout.trim().is_empty() {
        stdout.trim().to_string()
    } else {
        format!(
            "schtasks exited with code {}",
            out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into())
        )
    };
    let needs_admin = is_access_denied(&message);
    AutostartError {
        stage,
        command: Some(command_line(args)),
        exit_code: out.status.code(),
        // `schtasks` prints the localized "access denied" text without a numeric code. The
        // message itself is Win32 error 5, so report that code instead of leaving the field empty.
        system_code: extract_code(&message).or_else(|| needs_admin.then_some(5)),
        message,
        needs_admin,
    }
}

fn run(stage: &'static str, args: &[&str]) -> Result<Output, AutostartError> {
    use std::os::windows::process::CommandExt;
    Command::new(schtasks())
        .args(args)
        .creation_flags(windows::Win32::System::Threading::CREATE_NO_WINDOW.0)
        .output()
        .map_err(|error| AutostartError {
            stage,
            command: Some(command_line(args)),
            exit_code: None,
            system_code: error.raw_os_error().map(|code| code as u32),
            message: format!("could not start schtasks: {error}"),
            needs_admin: false,
        })
}

/// Localized "the task does not exist" messages. Access-denied and other failures must stay
/// `Unknown`: they are not evidence that the task is absent.
fn task_query_says_missing(text: &str) -> bool {
    if is_access_denied(text) {
        return false;
    }
    let low = text.to_lowercase();
    [
        "cannot find",
        "не удается найти",
        "не найден",
        "не найдено",
        "не существует",
        "no such",
        "0x80070002",
    ]
    .iter()
    .any(|marker| low.contains(marker))
}

fn read_task() -> (TaskState, Option<String>) {
    let args = ["/Query", "/TN", TASK_NAME, "/XML"];
    let out = match run("query task", &args) {
        Ok(out) => out,
        Err(error) => {
            crate::app::log(&format!("autostart: {error}"));
            return (TaskState::Unknown, Some(error.user_detail()));
        }
    };
    if out.status.success() {
        return match task_enabled_from_xml(&decode_output(&out.stdout)) {
            Some(true) => (TaskState::Enabled, None),
            Some(false) => (TaskState::Disabled, None),
            None => {
                crate::app::log("autostart: query task: the XML has no readable state");
                (TaskState::Unknown, Some("task XML has no readable state".into()))
            }
        };
    }
    log_command("query task", &args, &out);
    let error = command_error("query task", &args, &out);
    if task_query_says_missing(&error.message) {
        (TaskState::Missing, None)
    } else {
        crate::app::log(&format!("autostart: {error}"));
        (TaskState::Unknown, Some(error.user_detail()))
    }
}

/// Task operations are split into an "impl" (one attempt) and a wrapper that may restart only
/// the task helper with administrator rights. The elevated helper calls the impl directly, so it
/// can never recurse into another elevation prompt.
fn change_task_impl(enable: bool, elevate: bool) -> Result<(), AutostartError> {
    let flag = if enable { "/ENABLE" } else { "/DISABLE" };
    let stage = if enable { "enable task" } else { "disable task" };
    let args = ["/Change", "/TN", TASK_NAME, flag];
    let out = run(stage, &args)?;
    log_command(stage, &args, &out);
    if out.status.success() {
        return Ok(());
    }
    let error = command_error(stage, &args, &out);
    if elevate && error.needs_admin && is_admin_member() {
        return elevated_task(if enable { TaskAction::Enable } else { TaskAction::Disable }, stage);
    }
    Err(error)
}

fn create_task_impl(elevate: bool) -> Result<(), AutostartError> {
    let exe = std::env::current_exe()
        .map_err(|error| AutostartError::new("create task", format!("cannot locate the wallpaper executable: {error}")))?;
    let trigger = format!("\"{}\"", exe.display());
    let args = ["/Create", "/TN", TASK_NAME, "/TR", trigger.as_str(), "/SC", "ONLOGON"];
    let out = run("create task", &args)?;
    log_command("create task", &args, &out);
    if out.status.success() {
        return Ok(());
    }
    let error = command_error("create task", &args, &out);
    if error.needs_admin {
        if elevate && is_admin_member() {
            return elevated_task(TaskAction::Create, "create task");
        }
        return Err(error);
    }
    // If the task appeared while we were creating it, do not overwrite it: treat it as existing
    // and make sure it is enabled.
    let (state, _) = read_task();
    if state == TaskState::Enabled {
        return Ok(());
    }
    if state == TaskState::Disabled {
        return change_task_impl(true, elevate);
    }
    Err(error)
}

fn delete_task_impl(elevate: bool) -> Result<(), AutostartError> {
    let args = ["/Delete", "/TN", TASK_NAME, "/F"];
    let out = run("delete task", &args)?;
    log_command("delete task", &args, &out);
    if out.status.success() {
        return Ok(());
    }
    let error = command_error("delete task", &args, &out);
    if elevate && error.needs_admin && is_admin_member() {
        return elevated_task(TaskAction::Delete, "delete task");
    }
    Err(error)
}

fn change_task(enable: bool) -> Result<(), AutostartError> {
    change_task_impl(enable, true)
}

fn create_task() -> Result<(), AutostartError> {
    create_task_impl(true)
}

fn delete_task() -> Result<(), AutostartError> {
    delete_task_impl(true)
}

#[derive(Debug, Clone, Copy)]
enum TaskAction {
    Create,
    Enable,
    Disable,
    Delete,
}

impl TaskAction {
    fn as_str(self) -> &'static str {
        match self {
            TaskAction::Create => "create",
            TaskAction::Enable => "enable",
            TaskAction::Disable => "disable",
            TaskAction::Delete => "delete",
        }
    }
}

fn helper_result_path() -> PathBuf {
    static SEQUENCE: AtomicU32 = AtomicU32::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    crate::install::dir().join(format!(
        "autostart-result-{}-{sequence}.txt",
        std::process::id()
    ))
}

/// The elevated helper may only write its short result next to the application's own data.
fn valid_helper_result(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !name.starts_with("autostart-result-") || !name.ends_with(".txt") {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    let (Ok(parent), Ok(directory)) = (parent.canonicalize(), crate::install::dir().canonicalize()) else {
        return false;
    };
    parent == directory
}

/// Run one task operation with administrator rights. Only the helper is elevated; the wallpaper
/// and the settings page keep running with the user's normal token.
fn elevated_task(action: TaskAction, stage: &'static str) -> Result<(), AutostartError> {
    let exe = std::env::current_exe()
        .map_err(|error| AutostartError::new(stage, format!("cannot locate the wallpaper executable: {error}")))?;
    let _ = std::fs::create_dir_all(crate::install::dir());
    let result_path = helper_result_path();
    let parameters = format!(
        "/autostart-task {} \"{}\"",
        action.as_str(),
        result_path.display()
    );
    let command = format!("\"{}\" {parameters}", exe.display());
    crate::app::log(&format!(
        "autostart: {stage}: administrator approval requested ({})",
        action.as_str()
    ));

    let verb = HSTRING::from("runas");
    let file = HSTRING::from(exe.to_string_lossy().as_ref());
    let params = HSTRING::from(parameters);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(params.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    if let Err(error) = unsafe { ShellExecuteExW(&mut info) } {
        let code = hresult_win32(error.code().0);
        let message = if code == Some(ADMINISTRATOR_CANCELLED) {
            "administrator permission was not granted".to_string()
        } else {
            format!("could not start the elevated task helper: {error}")
        };
        let _ = std::fs::remove_file(&result_path);
        return Err(AutostartError {
            stage,
            command: Some(redact(&command)),
            exit_code: None,
            system_code: code,
            message,
            needs_admin: true,
        });
    }

    let mut exit_code = 1u32;
    let read_ok = unsafe {
        let _ = WaitForSingleObject(info.hProcess, INFINITE);
        let result = GetExitCodeProcess(info.hProcess, &mut exit_code);
        let _ = CloseHandle(info.hProcess);
        result.is_ok()
    };
    let text = std::fs::read_to_string(&result_path).unwrap_or_default();
    let _ = std::fs::remove_file(&result_path);
    if !read_ok {
        return Err(AutostartError {
            stage,
            command: Some(redact(&command)),
            exit_code: None,
            system_code: None,
            message: "could not read the result of the elevated task helper".into(),
            needs_admin: true,
        });
    }
    let message = text.trim().to_string();
    if exit_code == 0 && message == "ok" {
        crate::app::log(&format!("autostart: {stage}: the elevated task helper succeeded"));
        return Ok(());
    }
    let message = if message.is_empty() {
        format!("the elevated task helper exited with code {exit_code}")
    } else {
        message
    };
    crate::app::log(&format!(
        "autostart: {stage}: the elevated task helper failed (exit {exit_code}): {message}"
    ));
    let needs_admin = exit_code == ADMINISTRATOR_CANCELLED || is_access_denied(&message);
    Err(AutostartError {
        stage,
        command: Some(redact(&command)),
        exit_code: Some(exit_code as i32),
        system_code: extract_code(&message),
        message,
        needs_admin,
    })
}

/// Entry point for `LAVENDEL.exe /autostart-task <action> <result-file>`, used only as the
/// elevated helper. It validates the result path, performs exactly one whitelisted task
/// operation and writes `ok` or the decoded diagnostic back to the caller.
pub fn run_task_helper(args: &[String]) -> i32 {
    let Some(position) = args.iter().position(|arg| {
        arg.eq_ignore_ascii_case("/autostart-task") || arg.eq_ignore_ascii_case("--autostart-task")
    }) else {
        return 2;
    };
    let Some(action) = args.get(position + 1) else {
        return 2;
    };
    let Some(path) = args.get(position + 2) else {
        return 2;
    };
    let path = PathBuf::from(path);
    if !valid_helper_result(&path) {
        return 3;
    }
    let result = match action.as_str() {
        "disable" => change_task_impl(false, false),
        "enable" => change_task_impl(true, false),
        "create" => create_task_impl(false),
        "delete" => delete_task_impl(false),
        _ => {
            let _ = std::fs::write(&path, "unknown autostart action");
            return 4;
        }
    };
    match result {
        Ok(()) => {
            let _ = std::fs::write(&path, "ok");
            0
        }
        Err(error) => {
            let detail = error.user_detail();
            let text = if detail.is_empty() {
                error.to_string()
            } else {
                detail
            };
            let _ = std::fs::write(&path, text);
            1
        }
    }
}

fn run_value_wide() -> Vec<u16> {
    RUN_VALUE.encode_utf16().chain(Some(0)).collect()
}

fn open_run_key(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> Result<HKEY, u32> {
    unsafe {
        let mut key = HKEY::default();
        let result = RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, access, &mut key);
        if result == ERROR_SUCCESS {
            Ok(key)
        } else {
            Err(result.0)
        }
    }
}

/// `Some(true)` means the Run entry is explicitly switched off by the StartupApproved marker.
/// `Ok(false)` includes a missing key/value: Windows then treats the entry as enabled.
fn startup_approved_disabled() -> Result<bool, AutostartError> {
    unsafe {
        let mut key = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            STARTUP_APPROVED_RUN_KEY,
            0,
            KEY_READ,
            &mut key,
        );
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(false);
        }
        if result != ERROR_SUCCESS {
            return Err(AutostartError::with_code(
                "read StartupApproved",
                "cannot open StartupApproved\\Run",
                result.0,
            ));
        }
        let value = run_value_wide();
        let mut bytes = 0u32;
        let query = RegGetValueW(
            key,
            PCWSTR::null(),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_BINARY,
            None,
            None,
            Some(&mut bytes as *mut u32),
        );
        if query == ERROR_FILE_NOT_FOUND {
            let _ = RegCloseKey(key);
            return Ok(false);
        }
        if query != ERROR_SUCCESS {
            let _ = RegCloseKey(key);
            return Err(AutostartError::with_code(
                "read StartupApproved",
                "cannot read the StartupApproved value",
                query.0,
            ));
        }
        let mut data = vec![0u8; bytes as usize];
        let query = RegGetValueW(
            key,
            PCWSTR::null(),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_BINARY,
            None,
            Some(data.as_mut_ptr() as *mut core::ffi::c_void),
            Some(&mut bytes as *mut u32),
        );
        let _ = RegCloseKey(key);
        if query != ERROR_SUCCESS {
            return Err(AutostartError::with_code(
                "read StartupApproved",
                "cannot read the StartupApproved value",
                query.0,
            ));
        }
        // Observed markers: 02/06 = enabled, 03 (and other odd states) = disabled.
        Ok(data.first().map(|b| b & 1 == 1).unwrap_or(false))
    }
}

fn read_run() -> (RunState, Option<String>) {
    unsafe {
        let mut key = HKEY::default();
        let result = RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_READ, &mut key);
        if result == ERROR_FILE_NOT_FOUND {
            return (RunState::Missing, None);
        }
        if result != ERROR_SUCCESS {
            let error = AutostartError::with_code("read Run", "cannot open HKCU Run", result.0);
            crate::app::log(&format!("autostart: {error}"));
            return (RunState::Unknown, Some(error.user_detail()));
        }
        let value = run_value_wide();
        let mut bytes = 0u32;
        let query = RegGetValueW(
            key,
            PCWSTR::null(),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ,
            None,
            None,
            Some(&mut bytes as *mut u32),
        );
        let _ = RegCloseKey(key);
        if query == ERROR_FILE_NOT_FOUND {
            return (RunState::Missing, None);
        }
        if query != ERROR_SUCCESS {
            let error = AutostartError::with_code("read Run", "cannot read the HKCU Run value", query.0);
            crate::app::log(&format!("autostart: {error}"));
            return (RunState::Unknown, Some(error.user_detail()));
        }
        match startup_approved_disabled() {
            Ok(true) => (RunState::Disabled, None),
            Ok(false) => (RunState::Enabled, None),
            // The value exists; the approval marker could not be read. Conservative reporting:
            // treat it as able to start and carry the error for the settings page.
            Err(error) => {
                crate::app::log(&format!("autostart: {error}"));
                (RunState::Enabled, Some(error.user_detail()))
            }
        }
    }
}

/// Enabling the standard mechanism must also clear an old "disabled" StartupApproved marker,
/// otherwise Windows would keep suppressing the value we just wrote.
fn clear_startup_approved() -> Result<(), AutostartError> {
    unsafe {
        let mut key = HKEY::default();
        let result = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            STARTUP_APPROVED_RUN_KEY,
            0,
            KEY_SET_VALUE,
            &mut key,
        );
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if result != ERROR_SUCCESS {
            return Err(AutostartError::with_code(
                "write Run",
                "cannot open StartupApproved\\Run",
                result.0,
            ));
        }
        let value = run_value_wide();
        let result = RegDeleteValueW(key, PCWSTR(value.as_ptr()));
        let _ = RegCloseKey(key);
        if result == ERROR_SUCCESS || result == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(AutostartError::with_code(
                "write Run",
                "cannot clear the StartupApproved value",
                result.0,
            ))
        }
    }
}

fn write_run() -> Result<(), AutostartError> {
    let exe = std::env::current_exe()
        .map_err(|error| AutostartError::new("write Run", format!("cannot locate the wallpaper executable: {error}")))?;
    let command = format!("\"{}\"", exe.display());
    let mut data: Vec<u8> = command.encode_utf16().flat_map(|unit| unit.to_le_bytes()).collect();
    data.extend_from_slice(&[0, 0]); // terminating NUL, REG_SZ
    let mut key = HKEY::default();
    unsafe {
        let result = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        );
        if result != ERROR_SUCCESS {
            return Err(AutostartError::with_code(
                "write Run",
                "cannot open HKCU Run for writing",
                result.0,
            ));
        }
        let value = run_value_wide();
        let result = RegSetValueExW(key, PCWSTR(value.as_ptr()), 0, REG_SZ, Some(&data));
        let _ = RegCloseKey(key);
        if result != ERROR_SUCCESS {
            return Err(AutostartError::with_code(
                "write Run",
                "cannot write the HKCU Run value",
                result.0,
            ));
        }
    }
    clear_startup_approved()
}

fn delete_run() -> Result<(), AutostartError> {
    unsafe {
        let mut key = HKEY::default();
        let result = RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_SET_VALUE, &mut key);
        if result == ERROR_FILE_NOT_FOUND {
            return Ok(()); // no key means nothing to remove
        }
        if result != ERROR_SUCCESS {
            return Err(AutostartError::with_code(
                "delete Run",
                "cannot open HKCU Run for writing",
                result.0,
            ));
        }
        let value = run_value_wide();
        let result = RegDeleteValueW(key, PCWSTR(value.as_ptr()));
        let _ = RegCloseKey(key);
        if result != ERROR_SUCCESS && result != ERROR_FILE_NOT_FOUND {
            return Err(AutostartError::with_code(
                "delete Run",
                "cannot remove the legacy Run value",
                result.0,
            ));
        }
    }
    // The marker is inert once the value is gone; a failure here must not fail "off".
    let _ = clear_startup_approved();
    Ok(())
}

/// Availability of the selected mechanism, before any existing state is touched.
fn check_available(mode: AutostartMode) -> Result<(), AutostartError> {
    match mode {
        AutostartMode::Disabled => Ok(()),
        AutostartMode::Fast => {
            if !schtasks().is_file() {
                return Err(AutostartError::new(
                    "preflight",
                    "Task Scheduler command (schtasks.exe) was not found",
                ));
            }
            std::env::current_exe().map_err(|error| {
                AutostartError::new(
                    "preflight",
                    format!("cannot locate the wallpaper executable: {error}"),
                )
            })?;
            Ok(())
        }
        AutostartMode::Standard => {
            let key = open_run_key(KEY_SET_VALUE).map_err(|code| {
                AutostartError::with_code("preflight", "HKCU Run is not writable", code)
            })?;
            unsafe {
                let _ = RegCloseKey(key);
            }
            Ok(())
        }
    }
}

trait Backend {
    fn state(&self) -> Status;
    fn check(&self, mode: AutostartMode) -> Result<(), AutostartError>;
    fn task_access(&self) -> TaskAccess;
    fn can_elevate(&self) -> bool;
    fn change_task(&self, enable: bool) -> Result<(), AutostartError>;
    fn create_task(&self) -> Result<(), AutostartError>;
    fn delete_task(&self) -> Result<(), AutostartError>;
    fn write_run(&self) -> Result<(), AutostartError>;
    fn delete_run(&self) -> Result<(), AutostartError>;
}

struct WindowsBackend;

impl Backend for WindowsBackend {
    fn state(&self) -> Status {
        detect()
    }
    fn check(&self, mode: AutostartMode) -> Result<(), AutostartError> {
        check_available(mode)
    }
    fn task_access(&self) -> TaskAccess {
        task_access()
    }
    fn can_elevate(&self) -> bool {
        is_admin_member()
    }
    fn change_task(&self, enable: bool) -> Result<(), AutostartError> {
        change_task(enable)
    }
    fn create_task(&self) -> Result<(), AutostartError> {
        create_task()
    }
    fn delete_task(&self) -> Result<(), AutostartError> {
        delete_task()
    }
    fn write_run(&self) -> Result<(), AutostartError> {
        write_run()
    }
    fn delete_run(&self) -> Result<(), AutostartError> {
        delete_run()
    }
}

/// Both mechanisms must match the selected mode after a change. `Unknown` fails verification:
/// a state that cannot be read is not proof that the other mechanism is off.
fn verified(mode: AutostartMode, task: TaskState, run: RunState) -> bool {
    match mode {
        AutostartMode::Disabled => {
            matches!(task, TaskState::Missing | TaskState::Disabled)
                && matches!(run, RunState::Missing | RunState::Disabled)
        }
        AutostartMode::Standard => {
            matches!(task, TaskState::Missing | TaskState::Disabled) && run == RunState::Enabled
        }
        AutostartMode::Fast => {
            task == TaskState::Enabled && matches!(run, RunState::Missing | RunState::Disabled)
        }
    }
}

fn run_steps<B: Backend>(
    b: &B,
    p: &Plan,
    created_task: &mut bool,
    wrote_run: &mut bool,
    removed_run: &mut bool,
) -> Result<(), AutostartError> {
    // Stop the old mechanism first, then start the new one.
    if p.disable_task {
        b.change_task(false)?;
    }
    if p.remove_run {
        b.delete_run()?;
        *removed_run = true;
    }
    if p.create_task {
        b.create_task()?;
        *created_task = true;
    }
    if p.enable_task {
        b.change_task(true)?;
    }
    if p.write_run {
        b.write_run()?;
        *wrote_run = true;
    }
    Ok(())
}

/// Best-effort restoration of the mechanisms that existed before the change. The registry value
/// and the task are independent, so a partial failure still leaves the user with the previous
/// working mechanism where Windows allowed it.
fn restore<B: Backend>(
    b: &B,
    before: &Status,
    created_task: bool,
    wrote_run: bool,
    removed_run: bool,
) {
    match before.task {
        TaskState::Enabled => {
            let _ = b.change_task(true);
        }
        TaskState::Disabled => {
            let _ = b.change_task(false);
        }
        TaskState::Missing => {
            if created_task {
                let _ = b.delete_task();
            }
        }
        TaskState::Unknown => {}
    }
    if removed_run {
        match before.run {
            RunState::Enabled => {
                let _ = b.write_run();
            }
            _ => {
                let _ = b.delete_run();
            }
        }
    } else if wrote_run && before.run != RunState::Enabled {
        // We created a value that did not start before; removing it restores "inactive".
        let _ = b.delete_run();
    }
}

fn apply_backend<B: Backend>(b: &B, mode: AutostartMode) -> Result<(), AutostartError> {
    b.check(mode)?;
    let before = b.state();
    let steps = plan(mode, before.task, before.run);
    let touches_task = steps.disable_task || steps.create_task || steps.enable_task;

    // Fail before touching anything when this account cannot write the task and cannot ask
    // Windows for approval. An administrator with a filtered token is allowed to continue; the
    // individual task command will request approval only after Windows says "access denied".
    if touches_task && b.task_access() == TaskAccess::Denied && !b.can_elevate() {
        crate::app::log(&format!(
            "autostart: {} needs the fast task, but this account can neither write it nor elevate",
            mode.as_str()
        ));
        return Err(AutostartError::needs_admin("preflight"));
    }

    let mut created_task = false;
    let mut wrote_run = false;
    let mut removed_run = false;
    if let Err(error) = run_steps(b, &steps, &mut created_task, &mut wrote_run, &mut removed_run) {
        crate::app::log(&format!("autostart: {} failed: {error}", mode.as_str()));
        restore(b, &before, created_task, wrote_run, removed_run);
        return Err(error);
    }
    let after = b.state();
    if !verified(mode, after.task, after.run) {
        crate::app::log(&format!(
            "autostart: verification failed: wanted {}, got task={}, run={}{}",
            mode.as_str(),
            after.task.as_str(),
            after.run.as_str(),
            after.error.as_deref().map(|e| format!(" ({e})")).unwrap_or_default()
        ));
        restore(b, &before, created_task, wrote_run, removed_run);
        return Err(AutostartError::new(
            "verify",
            format!(
                "autostart verification failed: wanted {}, got task={}, run={}{}",
                mode.as_str(),
                after.task.as_str(),
                after.run.as_str(),
                after.error.as_deref().map(|e| format!(" ({e})")).unwrap_or_default()
            ),
        ));
    }
    Ok(())
}

/// The actual state, for the settings page. A readable task is authoritative; the legacy Run
/// value is reported when the task is absent or disabled.
pub fn status() -> Status {
    let (task, task_error) = read_task();
    let (run, run_error) = read_run();
    let error = match (task_error, run_error) {
        (Some(a), Some(b)) => Some(format!("{a}; {b}")),
        (Some(e), None) | (None, Some(e)) => Some(e),
        (None, None) => None,
    };
    let mut status = Status::new(task, run, error);
    status.needs_admin = task_access() == TaskAccess::Denied;
    status
}

fn detect() -> Status {
    status()
}

/// Adopt the real Windows state when migrating an old config. `actual` is `None` when Windows
/// could not be read. A legacy `true` must never enable autostart on its own in that case.
pub fn migrate_mode(
    stored: Option<AutostartMode>,
    legacy: Option<bool>,
    actual: Option<AutostartMode>,
) -> Option<AutostartMode> {
    if let Some(mode) = actual {
        return Some(mode);
    }
    match (stored, legacy) {
        (Some(mode), _) => Some(mode),
        (None, Some(false)) => Some(AutostartMode::Disabled),
        (None, Some(true)) | (None, None) => None,
    }
}

/// Switch to `mode` transactionally. Verification happens before the caller writes the config;
/// on any failure the previous mechanisms are restored as far as possible and `Err` is returned.
pub fn apply(mode: AutostartMode) -> Result<(), AutostartError> {
    apply_backend(&WindowsBackend, mode)
}

/// A failed change must never be written to the config mirror. Kept as a separate, testable rule
/// so the settings handler cannot accidentally persist the requested mode after an error.
pub fn verified_mode(
    result: &Result<(), AutostartError>,
    wanted: AutostartMode,
) -> Option<AutostartMode> {
    result.as_ref().ok().map(|_| wanted)
}

/// Uninstall: remove this project's task and the legacy Run value. Foreign tasks are never
/// touched because the task name is exact.
pub fn remove_all() {
    if read_task().0 != TaskState::Missing {
        if let Err(error) = delete_task() {
            crate::app::log(&format!("autostart: {error}"));
        }
    }
    if let Err(error) = delete_run() {
        crate::app::log(&format!("autostart: {error}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn an_enabled_task_without_the_enabled_element_is_enabled() {
        let xml = r#"<?xml version="1.0"?>
            <Task version="1.4"><Settings>
              <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
            </Settings></Task>"#;
        assert_eq!(task_enabled_from_xml(xml), Some(true));
        // A trigger's Enabled element is not the task state.
        let xml = r#"<Task><Settings/><Triggers><LogonTrigger><Enabled>false</Enabled></LogonTrigger></Triggers></Task>"#;
        assert_eq!(task_enabled_from_xml(xml), Some(true));
    }

    #[test]
    fn an_explicit_disabled_task_is_disabled() {
        let xml = "<Task><Settings>\n  <Enabled>false</Enabled>\n</Settings></Task>";
        assert_eq!(task_enabled_from_xml(xml), Some(false));
        let xml = "<Settings><Enabled>TRUE</Enabled></Settings>";
        assert_eq!(task_enabled_from_xml(xml), Some(true));
    }

    #[test]
    fn non_task_or_malformed_xml_is_unknown() {
        assert_eq!(task_enabled_from_xml("plain text"), None);
        assert_eq!(
            task_enabled_from_xml("<Task><Settings><Enabled>maybe</Enabled></Settings></Task>"),
            None
        );
    }

    #[test]
    fn cp866_access_denied_message_is_decoded() {
        // The exact bytes schtasks writes on a Russian Windows: "ОШИБКА: Отказано в доступе."
        let bytes = [
            0x8E, 0x98, 0x88, 0x81, 0x8A, 0x80, 0x3A, 0x20, 0x8E, 0xE2, 0xAA, 0xA0, 0xA7, 0xA0,
            0xAD, 0xAE, 0x20, 0xA2, 0x20, 0xA4, 0xAE, 0xE1, 0xE2, 0xE3, 0xAF, 0xA5, 0x2E, 0x0D,
            0x0D, 0x0A,
        ];
        let text = decode_output(&bytes);
        assert!(text.contains("ОШИБКА: Отказано в доступе."), "{text:?}");
        assert!(!text.contains('\r'), "{text:?}");
    }

    #[test]
    fn cp866_missing_task_message_is_decoded() {
        let bytes = [
            0x8E, 0x98, 0x88, 0x81, 0x8A, 0x80, 0x3A, 0x20, 0x8D, 0xA5, 0x20, 0xE3, 0xA4, 0xA0,
            0xA5, 0xE2, 0xE1, 0xEF, 0x20, 0xAD, 0xA0, 0xA9, 0xE2, 0xA8, 0x20, 0xE3, 0xAA, 0xA0,
            0xA7, 0xA0, 0xAD, 0xAD, 0xEB, 0xA9, 0x20, 0xE4, 0xA0, 0xA9, 0xAB, 0x2E, 0x0D, 0x0D,
            0x0A,
        ];
        let text = decode_output(&bytes);
        assert!(text.contains("Не удается найти"), "{text:?}");
        assert!(task_query_says_missing(&text), "{text:?}");
    }

    #[test]
    fn utf8_task_xml_is_decoded_even_with_a_utf16_header() {
        let xml = "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n<Task><Settings/></Task>";
        assert_eq!(
            decode_output(xml.as_bytes()),
            "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n<Task><Settings/></Task>"
        );
    }

    #[test]
    fn utf16_output_with_and_without_a_bom_is_decoded() {
        let text = "<Task><Settings><Enabled>false</Enabled></Settings></Task>";
        let mut little_with_bom = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            little_with_bom.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_output(&little_with_bom), text);

        let mut little = Vec::new();
        for unit in text.encode_utf16() {
            little.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_output(&little), text);

        let mut big = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            big.extend_from_slice(&unit.to_be_bytes());
        }
        assert_eq!(decode_output(&big), text);
    }

    #[test]
    fn error_classification_keeps_the_system_message() {
        assert!(is_access_denied("ОШИБКА: Отказано в доступе."));
        assert!(is_access_denied("ERROR: Access is denied."));
        assert!(!is_access_denied("ERROR: The system cannot find the file specified."));
        assert_eq!(extract_code("(error 5)"), Some(5));
        assert_eq!(extract_code("HRESULT 0x80070005"), Some(0x80070005));
        assert_eq!(hresult_win32(0x8007_04C7u32 as i32), Some(1223));
    }

    #[test]
    fn logged_commands_do_not_contain_the_user_profile() {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let path = format!("{}\\LAVENDEL.exe", local.to_string_lossy());
            let redacted = redact(&path);
            assert!(redacted.contains("%LOCALAPPDATA%"), "{redacted}");
            assert!(!redacted.to_lowercase().contains("\\users\\"), "{redacted}");
        }
    }

    #[test]
    fn missing_and_error_task_messages_are_distinguished() {
        assert!(task_query_says_missing("ERROR: The system cannot find the file specified."));
        assert!(task_query_says_missing("ОШИБКА: Не удается найти файл"));
        assert!(!task_query_says_missing("ERROR: Access is denied."));
        assert!(!task_query_says_missing("ОШИБКА: Отказано в доступе."));
        assert!(!task_query_says_missing("something unexpected"));
    }

    #[test]
    fn actual_state_maps_to_the_three_modes() {
        let fast = Status::new(TaskState::Enabled, RunState::Missing, None);
        assert_eq!(fast.mode(), Some(AutostartMode::Fast));
        assert!(!fast.conflict);

        let standard = Status::new(TaskState::Missing, RunState::Enabled, None);
        assert_eq!(standard.mode(), Some(AutostartMode::Standard));

        let off = Status::new(TaskState::Disabled, RunState::Missing, None);
        assert_eq!(off.mode(), Some(AutostartMode::Disabled));

        // A disabled StartupApproved value is still the old mechanism, but it is not active.
        let stale = Status::new(TaskState::Disabled, RunState::Disabled, None);
        assert_eq!(stale.mode(), Some(AutostartMode::Disabled));

        let both = Status::new(TaskState::Enabled, RunState::Enabled, None);
        assert_eq!(both.mode(), Some(AutostartMode::Fast));
        assert!(both.conflict);
    }

    #[test]
    fn unreadable_states_are_not_reported_as_off() {
        assert_eq!(Status::new(TaskState::Unknown, RunState::Missing, None).mode(), None);
        assert_eq!(Status::new(TaskState::Missing, RunState::Unknown, None).mode(), None);
        // One proven active mechanism is still real state, even if the other is unreadable.
        assert_eq!(
            Status::new(TaskState::Enabled, RunState::Unknown, None).mode(),
            Some(AutostartMode::Fast)
        );
        assert_eq!(
            Status::new(TaskState::Unknown, RunState::Enabled, None).mode(),
            Some(AutostartMode::Standard)
        );
    }

    #[test]
    fn migration_prefers_the_real_state_over_the_old_boolean() {
        let fast = Some(AutostartMode::Fast);
        let standard = Some(AutostartMode::Standard);
        let off = Some(AutostartMode::Disabled);
        assert_eq!(migrate_mode(None, Some(true), fast), fast);
        assert_eq!(migrate_mode(None, Some(false), fast), fast, "the task is authoritative");
        assert_eq!(migrate_mode(None, Some(true), standard), standard);
        assert_eq!(migrate_mode(None, None, fast), fast, "a missing old key is still migrated");
        assert_eq!(migrate_mode(None, None, off), off);
        // Invalid and missing legacy values load without enabling anything on their own.
        assert_eq!(migrate_mode(None, Some(false), None), off);
        assert_eq!(migrate_mode(None, Some(true), None), None, "do not enable on ambiguity");
        assert_eq!(migrate_mode(None, None, None), None);
        // An already migrated choice is kept if Windows cannot be read.
        assert_eq!(migrate_mode(Some(AutostartMode::Standard), None, None), standard);
    }

    #[test]
    fn plans_never_activate_both_mechanisms() {
        let states = [TaskState::Missing, TaskState::Enabled, TaskState::Disabled, TaskState::Unknown];
        let runs = [RunState::Missing, RunState::Enabled, RunState::Disabled, RunState::Unknown];
        for task in states {
            for run in runs {
                for mode in [AutostartMode::Disabled, AutostartMode::Standard, AutostartMode::Fast] {
                    let p = plan(mode, task, run);
                    assert!(!(p.enable_task && p.write_run), "{mode:?} would enable both");
                    assert!(!(p.create_task && p.write_run), "{mode:?} would create both");
                    if mode == AutostartMode::Fast {
                        assert!(!p.write_run);
                        assert!(p.remove_run || run == RunState::Missing);
                    }
                    if mode == AutostartMode::Standard {
                        assert!(!p.create_task);
                        assert!(
                            p.disable_task
                                || !matches!(task, TaskState::Enabled | TaskState::Unknown)
                        );
                    }
                    if mode == AutostartMode::Disabled {
                        assert!(!p.create_task && !p.enable_task && !p.write_run);
                    }
                }
            }
        }
    }

    #[test]
    fn explicit_transitions_touch_only_what_is_needed() {
        assert_eq!(
            plan(AutostartMode::Fast, TaskState::Missing, RunState::Missing),
            Plan { create_task: true, ..Plan::default() }
        );
        assert_eq!(
            plan(AutostartMode::Fast, TaskState::Disabled, RunState::Enabled),
            Plan { enable_task: true, remove_run: true, ..Plan::default() }
        );
        assert_eq!(
            plan(AutostartMode::Standard, TaskState::Enabled, RunState::Missing),
            Plan { disable_task: true, write_run: true, ..Plan::default() }
        );
        assert_eq!(
            plan(AutostartMode::Standard, TaskState::Disabled, RunState::Enabled),
            Plan::default(),
            "already standard"
        );
        assert_eq!(
            plan(AutostartMode::Disabled, TaskState::Enabled, RunState::Enabled),
            Plan { disable_task: true, remove_run: true, ..Plan::default() }
        );
        assert_eq!(
            plan(AutostartMode::Disabled, TaskState::Missing, RunState::Missing),
            Plan::default(),
            "already off"
        );
    }

    fn test_error() -> AutostartError {
        AutostartError::new("test", "denied")
    }

    #[test]
    fn a_filtered_administrator_token_can_still_use_uac() {
        // TokenElevationTypeLimited is the normal split-token administrator. IsUserAnAdmin() is
        // false there, so it must not be the only test.
        assert!(elevation_allows_uac(TOKEN_ELEVATION_TYPE(3)));
        assert!(elevation_allows_uac(TOKEN_ELEVATION_TYPE(2)));
        assert!(!elevation_allows_uac(TOKEN_ELEVATION_TYPE(1)));
        assert!(!elevation_allows_uac(TOKEN_ELEVATION_TYPE(0)));
    }

    #[test]
    fn a_preflight_refusal_explains_the_protected_task() {
        let e = AutostartError::needs_admin("preflight");
        assert!(e.needs_admin);
        assert_eq!(e.system_code, Some(5));
        assert!(e.user_detail().contains("read-only"), "{e:?}");
        assert!(e.user_detail().contains("0x00000005"), "{e:?}");
    }

    #[test]
    fn a_failed_change_does_not_persist_the_requested_mode() {
        assert_eq!(verified_mode(&Err(test_error()), AutostartMode::Fast), None);
        assert_eq!(verified_mode(&Ok(()), AutostartMode::Standard), Some(AutostartMode::Standard));
    }

    /// A small in-memory Windows: every transition and rollback can be exercised without the
    /// real task or registry.
    struct Fake {
        task: Cell<TaskState>,
        run: Cell<RunState>,
        fail: Cell<Option<&'static str>>,
        silent: Cell<bool>,
        access: Cell<TaskAccess>,
        elevate: Cell<bool>,
    }

    impl Fake {
        fn new(task: TaskState, run: RunState) -> Self {
            Fake {
                task: Cell::new(task),
                run: Cell::new(run),
                fail: Cell::new(None),
                silent: Cell::new(false),
                access: Cell::new(TaskAccess::Writable),
                elevate: Cell::new(false),
            }
        }
        fn fail_on(&self, op: &'static str) {
            self.fail.set(Some(op));
        }
        fn ignore_writes(&self) {
            self.silent.set(true);
        }
        fn read_only_task(&self) {
            self.access.set(TaskAccess::Denied);
        }
        fn may_elevate(&self) {
            self.elevate.set(true);
        }
        fn bad(&self, op: &str) -> bool {
            self.fail.get() == Some(op)
        }
    }

    impl Backend for Fake {
        fn state(&self) -> Status {
            Status::new(self.task.get(), self.run.get(), None)
        }
        fn check(&self, _mode: AutostartMode) -> Result<(), AutostartError> {
            Ok(())
        }
        fn task_access(&self) -> TaskAccess {
            self.access.get()
        }
        fn can_elevate(&self) -> bool {
            self.elevate.get()
        }
        fn change_task(&self, enable: bool) -> Result<(), AutostartError> {
            if self.bad("change_task") {
                return Err(test_error());
            }
            if !self.silent.get() {
                self.task.set(if enable { TaskState::Enabled } else { TaskState::Disabled });
            }
            Ok(())
        }
        fn create_task(&self) -> Result<(), AutostartError> {
            if self.bad("create_task") {
                return Err(test_error());
            }
            if !self.silent.get() {
                self.task.set(TaskState::Enabled);
            }
            Ok(())
        }
        fn delete_task(&self) -> Result<(), AutostartError> {
            if !self.silent.get() {
                self.task.set(TaskState::Missing);
            }
            Ok(())
        }
        fn write_run(&self) -> Result<(), AutostartError> {
            if self.bad("write_run") {
                return Err(test_error());
            }
            if !self.silent.get() {
                self.run.set(RunState::Enabled);
            }
            Ok(())
        }
        fn delete_run(&self) -> Result<(), AutostartError> {
            if !self.silent.get() {
                self.run.set(RunState::Missing);
            }
            Ok(())
        }
    }

    fn final_state(f: &Fake) -> (TaskState, RunState) {
        (f.task.get(), f.run.get())
    }

    #[test]
    fn all_three_transitions_leave_exactly_one_or_no_mechanism() {
        let f = Fake::new(TaskState::Missing, RunState::Missing);
        apply_backend(&f, AutostartMode::Fast).unwrap();
        assert_eq!(final_state(&f), (TaskState::Enabled, RunState::Missing));

        apply_backend(&f, AutostartMode::Standard).unwrap();
        assert_eq!(final_state(&f), (TaskState::Disabled, RunState::Enabled));

        apply_backend(&f, AutostartMode::Disabled).unwrap();
        assert_eq!(final_state(&f), (TaskState::Disabled, RunState::Missing));
    }

    #[test]
    fn a_conflict_is_reduced_to_the_requested_mechanism() {
        let f = Fake::new(TaskState::Enabled, RunState::Enabled);
        apply_backend(&f, AutostartMode::Fast).unwrap();
        assert_eq!(final_state(&f), (TaskState::Enabled, RunState::Missing));

        let f = Fake::new(TaskState::Enabled, RunState::Enabled);
        apply_backend(&f, AutostartMode::Standard).unwrap();
        assert_eq!(final_state(&f), (TaskState::Disabled, RunState::Enabled));
    }

    #[test]
    fn a_failed_step_restores_the_previous_state() {
        let f = Fake::new(TaskState::Enabled, RunState::Missing);
        f.fail_on("write_run");
        let result = apply_backend(&f, AutostartMode::Standard);
        assert!(result.is_err());
        assert_eq!(
            final_state(&f),
            (TaskState::Enabled, RunState::Missing),
            "previous fast mechanism is back"
        );
        assert_eq!(verified_mode(&result, AutostartMode::Standard), None);
    }

    #[test]
    fn an_unconfirmed_change_is_rolled_back() {
        let f = Fake::new(TaskState::Missing, RunState::Missing);
        f.ignore_writes();
        let result = apply_backend(&f, AutostartMode::Fast);
        assert!(result.is_err(), "silently unchanged Windows must fail verification");
        assert_eq!(final_state(&f), (TaskState::Missing, RunState::Missing));
    }

    #[test]
    fn a_protected_task_is_not_touched_without_a_way_to_elevate() {
        let f = Fake::new(TaskState::Enabled, RunState::Missing);
        f.read_only_task();
        for mode in [AutostartMode::Disabled, AutostartMode::Standard, AutostartMode::Fast] {
            let result = apply_backend(&f, mode);
            if mode == AutostartMode::Fast {
                // Fast is already the real state: no task write is needed.
                assert!(result.is_ok(), "{mode:?}: {result:?}");
            } else {
                let error = result.expect_err("a protected task must fail before any change");
                assert!(error.needs_admin, "{error:?}");
            }
            assert_eq!(
                final_state(&f),
                (TaskState::Enabled, RunState::Missing),
                "{mode:?} changed the previous mechanism"
            );
        }
    }

    #[test]
    fn an_administrator_token_is_allowed_to_reach_the_task_operation() {
        let f = Fake::new(TaskState::Enabled, RunState::Missing);
        f.read_only_task();
        f.may_elevate();
        apply_backend(&f, AutostartMode::Disabled).unwrap();
        assert_eq!(final_state(&f), (TaskState::Disabled, RunState::Missing));
    }

    #[test]
    fn a_protected_task_blocks_standard_before_the_run_value_is_written() {
        let f = Fake::new(TaskState::Enabled, RunState::Missing);
        f.read_only_task();
        let result = apply_backend(&f, AutostartMode::Standard);
        assert!(result.unwrap_err().needs_admin);
        assert_eq!(
            final_state(&f),
            (TaskState::Enabled, RunState::Missing),
            "the Run value must not be created while the task is still active"
        );
    }
}
