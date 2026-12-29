//! When the app cannot start or ends by a fault: say it where somebody can see it. A release has no console.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::buildinfo::APP_VERSION;

const REPORT: &str = "last-failure.txt";
static REPORT_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Why the app does not start, in words for the user.
#[derive(Debug)]
pub struct StartError {
    pub text: String,
    /// Refused at the command line, where the text is read: no window and no report.
    pub silent: bool,
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for StartError {}

pub fn cannot_lock(e: &std::io::Error) -> StartError {
    StartError {
        text: format!(
            "Its folder for application data cannot be written: {}. Check the free space and the permissions of the \
             folder, then start the app again.",
            x783_core::plain::io_reason(e)
        ),
        silent: false,
    }
}

pub fn hangs() -> StartError {
    StartError {
        text: "It is running already, but it does not answer. End \"x783-app.exe\" in the Task Manager, then start it \
               again. Settings and the charger are not affected."
            .into(),
        silent: false,
    }
}

/// The text of the message for any error of the start. Unknown ones are not guessed at.
pub fn message(e: &(dyn std::error::Error + 'static)) -> String {
    let why = match e.downcast_ref::<StartError>() {
        Some(known) => known.text.clone(),
        None => "The reason is not known to the app. Restart the PC and try again.".into(),
    };
    match REPORT_DIR.get() {
        Some(dir) => format!("{why}\n\nA short report without private data: {}", dir.join(REPORT).display()),
        None => why,
    }
}

/// Reports go to `dir` from now on. A fault in the program leaves one before Windows ends it.
pub fn report_to(dir: &Path) {
    if REPORT_DIR.set(dir.to_path_buf()).is_err() {
        return;
    }
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let place = info.location().map_or("unknown place".into(), |l| {
            // Only the name: the path would name folders of a PC
            let file = l.file().rsplit(['/', '\\']).next().unwrap_or("").to_string();
            format!("{file}, line {}", l.line())
        });
        write_report(&format!("a fault in the program ({place})"));
        usual(info);
    }));
}

pub fn write_report(what: &str) {
    if let Some(dir) = REPORT_DIR.get() {
        let _ = fs::create_dir_all(dir);
        let _ = fs::write(dir.join(REPORT), format!("X783 Dashboard {APP_VERSION}\n{what}\n"));
    }
}

/// Whether the last run left a report. It is kept under another name, so that it is told once.
pub fn take_report(dir: &Path) -> bool {
    fs::rename(dir.join(REPORT), dir.join("previous-failure.txt")).is_ok()
}

/// A message box, only where nobody would see a text: no window yet and no console.
#[cfg(windows)]
pub fn show(text: &str) {
    use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE};
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW};
    eprintln!("X783 Dashboard could not start. {text}");
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    unsafe {
        let err: HANDLE = GetStdHandle(STD_ERROR_HANDLE);
        if !err.is_null() && err != INVALID_HANDLE_VALUE {
            return;
        }
        let (text, title) = (wide(text), wide("X783 Dashboard could not start"));
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR | MB_SETFOREGROUND);
    }
}

#[cfg(not(windows))]
pub fn show(text: &str) {
    eprintln!("X783 Dashboard could not start. {text}");
}
