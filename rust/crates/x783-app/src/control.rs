//! Windows Named Pipe graceful control channel (`desktop/x783_dashboard/control.py`)
//! and PID-aware single-instance lock.
//!
//! Preserves 100% wire compatibility with `desktop/install_dashboard.ps1` and Python `control.py`:
//! - Pipe name: `\\.\pipe\UGREEN-X783-Dashboard-control-<sha256(localappdata_lower)[:12]>`
//!   (or `X783_CONTROL_NAME` env override).
//! - Current-user-only security descriptor DACL (`D:(A;;GA;;;OW)`).
//! - 64-byte ASCII line cap, `\r\n`/`\n` stripped, 200 ms deferred `exit`/`show` execution,
//!   and `busy <reason>` refusal.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::buildinfo::{APP_VERSION, SOURCE_DIGEST};

pub const MAX_COMMAND_BYTES: usize = 64;
pub const DEFERRED_ACTION_MS: u64 = 200;

/// Compute the exact control pipe name matching `control.py` and `install_dashboard.ps1`.
pub fn control_pipe_name() -> String {
    if let Ok(ov) = std::env::var("X783_CONTROL_NAME") {
        let trimmed = ov.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    let local_app = std::env::var("LOCALAPPDATA").unwrap_or_default();
    control_pipe_name_for_localappdata(&local_app)
}

pub fn control_pipe_name_for_localappdata(localappdata: &str) -> String {
    let scope = localappdata
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    let digest = hex::encode(Sha256::digest(scope.as_bytes()));
    format!("UGREEN-X783-Dashboard-control-{}", &digest[..12])
}

pub fn full_pipe_path(pipe_name: &str) -> String {
    if pipe_name.starts_with(r"\\.\pipe\") {
        pipe_name.to_string()
    } else {
        format!(r"\\.\pipe\{pipe_name}")
    }
}

/// Callback interface from the control pipe thread to the live application state.
pub trait ControlHandler: Send + Sync + 'static {
    fn busy_reason(&self) -> Option<String>;
    fn request_exit(&self);
    fn request_show(&self);
    fn handle_wake_command(&self, cmd: &str) -> Option<String>;
}

/// Process a single ASCII control line (pure logic, directly unit-testable without pipes).
pub fn dispatch_control_line(line: &str, handler: &dyn ControlHandler) -> (String, Option<&'static str>) {
    let raw = line.trim();
    let lower = raw.to_ascii_lowercase();
    let pid = std::process::id();

    if lower == "ping" {
        return (format!("ok {APP_VERSION} {SOURCE_DIGEST} {pid}"), None);
    }
    if lower == "exit" {
        if let Some(reason) = handler.busy_reason() {
            return (format!("busy {reason}"), None);
        }
        return (format!("ok exiting {pid}"), Some("exit"));
    }
    if lower == "show" {
        return (format!("ok showing {pid}"), Some("show"));
    }
    if let Some(reply) = handler.handle_wake_command(&lower) {
        return (reply, None);
    }
    ("error unknown command".into(), None)
}

/// Running Windows Named Pipe control server.
pub struct ControlServer {
    pipe_name: String,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl ControlServer {
    pub fn start(pipe_name: impl Into<String>, handler: Arc<dyn ControlHandler>) -> Self {
        let pipe_name = pipe_name.into();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = stop.clone();
        let name_c = pipe_name.clone();
        let handle = std::thread::Builder::new()
            .name("x783-control-pipe".into())
            .spawn(move || {
                #[cfg(windows)]
                run_named_pipe_server(&name_c, handler, stop_c);
                #[cfg(not(windows))]
                {
                    let _ = (name_c, handler, stop_c);
                }
            })
            .ok();
        Self {
            pipe_name,
            stop,
            thread: Mutex::new(handle),
        }
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        // Poke the listening pipe once so ConnectNamedPipe wakes immediately.
        let _ = send_control_request(&self.pipe_name, "ping", 250);
        if let Some(h) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn run_named_pipe_server(
    pipe_name: &str,
    handler: Arc<dyn ControlHandler>,
    stop: Arc<AtomicBool>,
) {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_PIPE_CONNECTED, GetLastError, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::{
        FlushFileBuffers, PIPE_ACCESS_DUPLEX, ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    let full = wide_nul(&full_pipe_path(pipe_name));
    // Owner-only full access DACL (current Windows user only).
    let sddl = wide_nul("D:(A;;GA;;;OW)");
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let sd_ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        ) != 0
    };
    let mut sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: if sd_ok { sd } else { std::ptr::null_mut() },
        bInheritHandle: 0,
    };

    while !stop.load(Ordering::SeqCst) {
        let pipe = unsafe {
            CreateNamedPipeW(
                full.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                4,
                1024,
                1024,
                1000,
                if sd_ok { &mut sa } else { std::ptr::null_mut() },
            )
        };
        if pipe == INVALID_HANDLE_VALUE {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }

        let connected = unsafe {
            ConnectNamedPipe(pipe, std::ptr::null_mut()) != 0
                || GetLastError() == ERROR_PIPE_CONNECTED
        };
        if connected && !stop.load(Ordering::SeqCst) {
            let mut buf = [0u8; MAX_COMMAND_BYTES + 2];
            let mut total = 0usize;
            let mut overflow = false;
            loop {
                let mut read: u32 = 0;
                let ok = unsafe {
                    ReadFile(
                        pipe,
                        buf[total..].as_mut_ptr(),
                        (buf.len() - total) as u32,
                        &mut read,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 || read == 0 {
                    break;
                }
                total += read as usize;
                if buf[..total].contains(&b'\n') {
                    break;
                }
                if total > MAX_COMMAND_BYTES {
                    overflow = true;
                    break;
                }
            }

            if !overflow && total > 0 {
                let line = String::from_utf8_lossy(&buf[..total]);
                let first_line = line.lines().next().unwrap_or("");
                let (reply, deferred) = dispatch_control_line(first_line, handler.as_ref());
                let wire = format!("{reply}\n");
                let mut written: u32 = 0;
                unsafe {
                    let _ = WriteFile(
                        pipe,
                        wire.as_ptr(),
                        wire.len() as u32,
                        &mut written,
                        std::ptr::null_mut(),
                    );
                    let _ = FlushFileBuffers(pipe);
                }

                if let Some(action) = deferred {
                    let h = handler.clone();
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(DEFERRED_ACTION_MS));
                        match action {
                            "exit" => h.request_exit(),
                            "show" => h.request_show(),
                            _ => {}
                        }
                    });
                }
            }
        }

        unsafe {
            let _ = DisconnectNamedPipe(pipe);
            let _ = CloseHandle(pipe);
        }
    }

    if sd_ok && !sd.is_null() {
        unsafe {
            LocalFree(sd as _);
        }
    }
}

/// Client request over the Windows Named Pipe control channel (matching `control.request()`).
#[cfg(windows)]
pub fn send_control_request(pipe_name: &str, command: &str, timeout_ms: u32) -> Result<String, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_GENERIC_READ, FILE_GENERIC_WRITE, OPEN_EXISTING, ReadFile, WriteFile,
    };
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;

    let full = wide_nul(&full_pipe_path(pipe_name));
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);

    let handle = loop {
        let h = unsafe {
            CreateFileW(
                full.as_ptr(),
                FILE_GENERIC_READ | FILE_GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            break h;
        }
        if Instant::now() >= deadline {
            return Err("control pipe not available".into());
        }
        unsafe {
            let _ = WaitNamedPipeW(full.as_ptr(), 150);
        }
        std::thread::sleep(Duration::from_millis(20));
    };

    let wire = format!("{}\n", command.trim());
    let mut written: u32 = 0;
    let write_ok = unsafe {
        WriteFile(
            handle,
            wire.as_ptr(),
            wire.len() as u32,
            &mut written,
            std::ptr::null_mut(),
        ) != 0
    };
    if !write_ok {
        unsafe { CloseHandle(handle) };
        return Err("failed writing to control pipe".into());
    }

    let mut out = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let mut read: u32 = 0;
        let ok = unsafe {
            ReadFile(
                handle,
                chunk.as_mut_ptr(),
                chunk.len() as u32,
                &mut read,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 || read == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..read as usize]);
        if out.contains(&b'\n') || out.len() >= 1024 {
            break;
        }
    }
    unsafe { CloseHandle(handle) };

    Ok(String::from_utf8_lossy(&out).trim().to_string())
}

#[cfg(not(windows))]
pub fn send_control_request(_pipe_name: &str, _command: &str, _timeout_ms: u32) -> Result<String, String> {
    Err("named pipe control channel is Windows-only".into())
}

// ----------------------------------------------------------------------------- Single-Instance Lock
#[derive(Debug, Clone)]
pub struct LockHolder {
    pub pid: u32,
    pub exe: String,
}

/// Why the lock was not acquired.
#[derive(Debug)]
pub enum LockError {
    /// Another copy runs.
    Held(LockHolder),
    /// The file cannot be created. Nobody runs, but nothing could be saved either.
    Unusable(std::io::Error),
}

/// PID-aware lock file guard (holds open OS file handle + cleans up on drop).
pub struct InstanceLock {
    paths: Vec<PathBuf>,
    _files: Vec<File>,
}

impl InstanceLock {
    pub fn acquire(dirs: &[&Path]) -> Result<Self, LockError> {
        let mut acquired_paths = Vec::new();
        let mut files = Vec::new();
        let my_pid = std::process::id();
        let my_exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        for dir in dirs {
            let lock_path = dir.join("instance.lock");
            if acquired_paths.iter().any(|p: &PathBuf| p == &lock_path) {
                continue;
            }
            let _ = fs::create_dir_all(dir);
            if let Some(holder) = check_existing_lock(&lock_path) {
                if holder.pid != my_pid && is_pid_alive(holder.pid) {
                    return Err(LockError::Held(holder));
                }
                let _ = fs::remove_file(&lock_path);
            }
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&lock_path)
            {
                Ok(mut f) => {
                    let _ = writeln!(f, "{my_pid}\n{my_exe}");
                    let _ = f.sync_all();
                    acquired_paths.push(lock_path);
                    files.push(f);
                }
                Err(e) => {
                    // Another copy may have been faster by a moment
                    return Err(match check_existing_lock(&lock_path) {
                        Some(holder) if is_pid_alive(holder.pid) => LockError::Held(holder),
                        _ => LockError::Unusable(e),
                    });
                }
            }
        }
        Ok(Self {
            paths: acquired_paths,
            _files: files,
        })
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        self._files.clear();
        for p in &self.paths {
            let _ = fs::remove_file(p);
        }
    }
}

fn check_existing_lock(path: &Path) -> Option<LockHolder> {
    let text = fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    let pid = lines.next()?.trim().parse::<u32>().ok()?;
    let exe = lines.next().unwrap_or("").trim().to_string();
    Some(LockHolder { pid, exe })
}

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return false;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        ok && code == STILL_ACTIVE as u32
    }
}

#[cfg(not(windows))]
fn is_pid_alive(_pid: u32) -> bool {
    false
}
