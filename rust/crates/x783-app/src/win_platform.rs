//! Windows platform helpers: multi-DPI / 4-edge taskbar flyout positioning & anti-clipping solver,
//! `GetDpiForMonitor`, DWM immersive dark titlebar sync, `AppUserModelID`, `WM_POWERBROADCAST`
//! sleep/resume watcher, Explorer folder opener, and process resource metrics.

use std::path::Path;
use std::sync::mpsc;

pub const PREFERRED_FLYOUT_W: f32 = 440.0;
pub const PREFERRED_FLYOUT_H: f32 = 608.0;
pub const MIN_FLYOUT_W: f32 = 380.0;
pub const MIN_FLYOUT_H: f32 = 420.0;
pub const FLYOUT_MARGIN_LOGICAL: f32 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    pub const fn width(self) -> i32 {
        let d = self.right - self.left;
        if d > 0 { d } else { 0 }
    }
    pub const fn height(self) -> i32 {
        let d = self.bottom - self.top;
        if d > 0 { d } else { 0 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarEdge {
    Bottom,
    Top,
    Left,
    Right,
}

/// Detect which edge of `monitor` hosts the taskbar by comparing `work` (`rcWork`) to `monitor` (`rcMonitor`).
pub fn detect_taskbar_edge(work: ScreenRect, monitor: ScreenRect) -> TaskbarEdge {
    let bottom_gap = (monitor.bottom - work.bottom).max(0);
    let top_gap = (work.top - monitor.top).max(0);
    let left_gap = (work.left - monitor.left).max(0);
    let right_gap = (monitor.right - work.right).max(0);

    let max_gap = bottom_gap.max(top_gap).max(left_gap).max(right_gap);
    if max_gap == 0 || max_gap == bottom_gap {
        TaskbarEdge::Bottom
    } else if max_gap == top_gap {
        TaskbarEdge::Top
    } else if max_gap == left_gap {
        TaskbarEdge::Left
    } else {
        TaskbarEdge::Right
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlyoutPlacement {
    /// Physical top-left X coordinate (always inside `work`).
    pub phys_x: i32,
    /// Physical top-left Y coordinate (always inside `work`).
    pub phys_y: i32,
    /// Clamped logical width for the Slint window.
    pub logical_w: f32,
    /// Clamped logical height for the Slint window (guarantees zero clipping!).
    pub logical_h: f32,
    /// Actual physical width (`(logical_w * scale).round()`).
    pub phys_w: i32,
    /// Actual physical height (`(logical_h * scale).round()`).
    pub phys_h: i32,
    /// Effective monitor DPI scale factor (`dpi / 96.0`).
    pub scale_factor: f32,
    /// Whether extreme DPI / small screen required height clamping below preferred height.
    pub clamped_height: bool,
    pub edge: TaskbarEdge,
}

/// Pure-Rust multi-DPI, multi-monitor, 4-edge-taskbar flyout placement solver.
///
/// Guarantees:
/// - `phys_x >= work.left` and `phys_x + phys_w <= work.right`
/// - `phys_y >= work.top` and `phys_y + phys_h <= work.bottom`
/// - Never clips off-screen or behind the Windows taskbar at 100%, 125%, 150%, 175%, or 200% DPI!
pub fn compute_flyout_placement(
    work: ScreenRect,
    monitor: ScreenRect,
    preferred_logical_w: f32,
    preferred_logical_h: f32,
    scale_factor: f32,
    margin_logical: f32,
) -> FlyoutPlacement {
    let sf = if scale_factor.is_finite() && scale_factor >= 0.5 {
        scale_factor
    } else {
        1.0
    };
    let edge = detect_taskbar_edge(work, monitor);
    let margin_px = (margin_logical * sf).round() as i32;

    let avail_w_px = (work.width() - 2 * margin_px).max(1);
    let avail_h_px = (work.height() - 2 * margin_px).max(1);

    let max_logical_w = (avail_w_px as f32 / sf).floor().max(1.0);
    let max_logical_h = (avail_h_px as f32 / sf).floor().max(1.0);

    let logical_w = preferred_logical_w.min(max_logical_w);
    let logical_h = preferred_logical_h.min(max_logical_h);
    let clamped_height = logical_h + 0.5 < preferred_logical_h;

    let phys_w = ((logical_w * sf).round() as i32).min(work.width());
    let phys_h = ((logical_h * sf).round() as i32).min(work.height());

    let min_x = work.left + margin_px.min((work.width() - phys_w).max(0) / 2);
    let max_x = (work.right - phys_w - margin_px).max(work.left);
    let min_y = work.top + margin_px.min((work.height() - phys_h).max(0) / 2);
    let max_y = (work.bottom - phys_h - margin_px).max(work.top);

    let (raw_x, raw_y) = match edge {
        TaskbarEdge::Bottom => (work.right - phys_w - margin_px, work.bottom - phys_h - margin_px),
        TaskbarEdge::Top => (work.right - phys_w - margin_px, work.top + margin_px),
        TaskbarEdge::Left => (work.left + margin_px, work.bottom - phys_h - margin_px),
        TaskbarEdge::Right => (work.right - phys_w - margin_px, work.bottom - phys_h - margin_px),
    };

    let phys_x = raw_x.clamp(min_x.min(max_x), max_x.max(min_x));
    let phys_y = raw_y.clamp(min_y.min(max_y), max_y.max(min_y));

    FlyoutPlacement {
        phys_x,
        phys_y,
        logical_w,
        logical_h,
        phys_w,
        phys_h,
        scale_factor: sf,
        clamped_height,
        edge,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MonitorGeometry {
    pub work: ScreenRect,
    pub monitor: ScreenRect,
    pub scale_factor: f32,
}

/// Position of the mouse pointer in physical pixels.
#[cfg(windows)]
pub fn cursor_position() -> (i32, i32) {
    let mut pt = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
    let _ = unsafe { windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut pt) };
    (pt.x, pt.y)
}

#[cfg(not(windows))]
pub fn cursor_position() -> (i32, i32) {
    (0, 0)
}

/// The monitor under the mouse pointer.
pub fn query_active_monitor() -> MonitorGeometry {
    query_monitor_at(cursor_position())
}

/// The monitor containing a point (falling back to primary) including its exact per-monitor DPI.
#[cfg(windows)]
pub fn query_monitor_at((x, y): (i32, i32)) -> MonitorGeometry {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Foundation::{POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
    use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETWORKAREA, SystemParametersInfoW};

    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTOPRIMARY);
        if !hmon.is_null() {
            let mut mi: MONITORINFO = zeroed();
            mi.cbSize = size_of::<MONITORINFO>() as u32;
            if GetMonitorInfoW(hmon, &mut mi) != 0 {
                let mut dpi_x: u32 = 96;
                let mut dpi_y: u32 = 96;
                let sf = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) == 0
                    && dpi_x >= 48
                {
                    dpi_x as f32 / 96.0
                } else {
                    let sys = GetDpiForSystem();
                    if sys >= 48 { sys as f32 / 96.0 } else { 1.0 }
                };
                return MonitorGeometry {
                    work: ScreenRect {
                        left: mi.rcWork.left,
                        top: mi.rcWork.top,
                        right: mi.rcWork.right,
                        bottom: mi.rcWork.bottom,
                    },
                    monitor: ScreenRect {
                        left: mi.rcMonitor.left,
                        top: mi.rcMonitor.top,
                        right: mi.rcMonitor.right,
                        bottom: mi.rcMonitor.bottom,
                    },
                    scale_factor: sf,
                };
            }
        }

        let mut work: RECT = zeroed();
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as *mut _, 0);
        let rect = ScreenRect {
            left: work.left,
            top: work.top,
            right: work.right,
            bottom: work.bottom,
        };
        MonitorGeometry {
            work: rect,
            monitor: rect,
            scale_factor: 1.0,
        }
    }
}

#[cfg(not(windows))]
pub fn query_monitor_at(_point: (i32, i32)) -> MonitorGeometry {
    let rect = ScreenRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1032,
    };
    MonitorGeometry {
        work: rect,
        monitor: ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        },
        scale_factor: 1.0,
    }
}

/// Placement on the monitor containing `point`.
pub fn flyout_placement_at(point: (i32, i32)) -> FlyoutPlacement {
    let mon = query_monitor_at(point);
    compute_flyout_placement(
        mon.work,
        mon.monitor,
        PREFERRED_FLYOUT_W,
        PREFERRED_FLYOUT_H,
        mon.scale_factor,
        FLYOUT_MARGIN_LOGICAL,
    )
}

#[cfg(windows)]
fn wide_nul(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Set Windows explicit AppUserModelID BEFORE creating any windows so taskbar pins & grouping
/// isolate development builds from the installed production Dashboard.
#[cfg(windows)]
pub fn set_app_user_model_id(aumid: &str) {
    use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
    let wide = wide_nul(aumid);
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(wide.as_ptr());
    }
}

#[cfg(not(windows))]
pub fn set_app_user_model_id(_aumid: &str) {}

/// Sync Windows 11 DWM immersive dark/light titlebar attribute (`DWMWA_USE_IMMERSIVE_DARK_MODE = 20`)
/// for every top-level window owned by the current process.
#[cfg(windows)]
pub fn sync_process_dwm_titlebar(dark: bool) {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindowThreadProcessId};

    struct Ctx {
        pid: u32,
        dark: BOOL,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &*(lparam as *const Ctx) };
        let mut wpid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut wpid);
            if wpid == ctx.pid {
                let val: BOOL = ctx.dark;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
                    &val as *const _ as *const _,
                    std::mem::size_of::<BOOL>() as u32,
                );
            }
        }
        1
    }

    let ctx = Ctx {
        pid: unsafe { GetCurrentProcessId() },
        dark: i32::from(dark),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), &ctx as *const _ as LPARAM);
    }
}

#[cfg(not(windows))]
pub fn sync_process_dwm_titlebar(_dark: bool) {}

/// Open a folder in Windows Explorer. `false` when there is nothing to open.
#[cfg(windows)]
pub fn open_folder_in_explorer(path: &Path) -> bool {
    let _ = std::fs::create_dir_all(path);
    path.is_dir() && std::process::Command::new("explorer.exe").arg(path.as_os_str()).spawn().is_ok()
}

#[cfg(not(windows))]
pub fn open_folder_in_explorer(_path: &Path) -> bool {
    false
}

/// The licences of the components, which the package puts beside the program.
pub fn licences_file() -> Option<std::path::PathBuf> {
    let file = std::env::current_exe().ok()?.with_file_name("LICENSES.txt");
    file.is_file().then_some(file)
}

/// Show a text file with the program Windows uses for it.
#[cfg(windows)]
pub fn open_text_file(path: &Path) -> bool {
    path.is_file() && std::process::Command::new("explorer.exe").arg(path.as_os_str()).spawn().is_ok()
}

#[cfg(not(windows))]
pub fn open_text_file(_path: &Path) -> bool {
    false
}

/// Show a native Windows Open File dialog (`GetOpenFileNameW`) for picking an image or APK file, modal to the
/// window `owner`.
///
/// Blocks, and must have a thread of its own, like [`pick_color`]: on the thread of the event loop the dialog
/// appears, but the loop keeps one core busy, nothing is redrawn, and clicks made meanwhile are acted on afterwards.
///
/// `filter_pairs` is a slice of `(label, pattern)` pairs, e.g.
/// `&[("Images (*.png;*.jpg;*.jpeg;*.webp;*.bmp)", "*.png;*.jpg;*.jpeg;*.webp;*.bmp")]`.
#[cfg(windows)]
pub fn pick_file(owner: isize, title: &str, filter_pairs: &[(&str, &str)]) -> Option<std::path::PathBuf> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };

    let mut filter_w: Vec<u16> = Vec::new();
    for (label, pattern) in filter_pairs {
        filter_w.extend(label.encode_utf16());
        filter_w.push(0);
        filter_w.extend(pattern.encode_utf16());
        filter_w.push(0);
    }
    filter_w.push(0);

    let title_w = wide_nul(title);
    let mut file_buf = vec![0u16; 4096];

    unsafe {
        let mut ofn: OPENFILENAMEW = zeroed();
        ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = owner as windows_sys::Win32::Foundation::HWND;
        ofn.lpstrFilter = filter_w.as_ptr();
        ofn.nFilterIndex = 1;
        ofn.lpstrFile = file_buf.as_mut_ptr();
        ofn.nMaxFile = file_buf.len() as u32;
        ofn.lpstrTitle = title_w.as_ptr();
        ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR;

        if GetOpenFileNameW(&mut ofn) != 0 {
            let end = file_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(file_buf.len());
            if end > 0 {
                let s = String::from_utf16_lossy(&file_buf[..end]);
                return Some(std::path::PathBuf::from(s));
            }
        }
    }
    None
}

#[cfg(not(windows))]
pub fn pick_file(_owner: isize, _title: &str, _filter_pairs: &[(&str, &str)]) -> Option<std::path::PathBuf> {
    None
}

/// Allow another process PID to bring its window to foreground (single-instance handoff).
#[cfg(windows)]
pub fn allow_set_foreground(pid: u32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
    unsafe {
        let _ = AllowSetForegroundWindow(pid);
    }
}

#[cfg(not(windows))]
pub fn allow_set_foreground(_pid: u32) {}

/// Red, green and blue.
pub type Rgb = (u8, u8, u8);

/// Show the native Windows Color Picker dialog (`ChooseColorW`) pre-seeded with `initial`
/// and optional custom swatches, modal to the window `owner`. Returns `Some((r, g, b))` when confirmed.
///
/// Blocks, and must have a thread of its own. Windows shows the dialog once the message queue of its thread is
/// empty. The queue of the event loop never is while a repaint waits: the loop does not paint during a callback.
#[cfg(windows)]
pub fn pick_color(
    owner: isize,
    initial: (u8, u8, u8),
    custom_swatches: &[(u8, u8, u8)],
) -> Option<(u8, u8, u8)> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW, ChooseColorW,
    };

    let to_colorref = |c: (u8, u8, u8)| -> u32 {
        (c.0 as u32) | ((c.1 as u32) << 8) | ((c.2 as u32) << 16)
    };
    let mut cust = [0x0020_2428u32; 16];
    for (slot, &sw) in cust.iter_mut().zip(custom_swatches.iter()) {
        *slot = to_colorref(sw);
    }

    unsafe {
        let mut cc: CHOOSECOLORW = zeroed();
        cc.lStructSize = size_of::<CHOOSECOLORW>() as u32;
        cc.hwndOwner = owner as HWND;
        cc.rgbResult = to_colorref(initial);
        cc.lpCustColors = cust.as_mut_ptr();
        cc.Flags = CC_FULLOPEN | CC_RGBINIT;
        if ChooseColorW(&mut cc) != 0 {
            let r = (cc.rgbResult & 0xFF) as u8;
            let g = ((cc.rgbResult >> 8) & 0xFF) as u8;
            let b = ((cc.rgbResult >> 16) & 0xFF) as u8;
            return Some((r, g, b));
        }
    }
    None
}

#[cfg(not(windows))]
pub fn pick_color(
    _owner: isize,
    _initial: (u8, u8, u8),
    _custom_swatches: &[(u8, u8, u8)],
) -> Option<(u8, u8, u8)> {
    None
}

/// Returns `true` if at least one top-level window of this process is currently visible and
/// NOT minimized (`IsWindowVisible && !IsIconic`). Used to halt animations cleanly when minimized.
#[cfg(windows)]
pub fn any_process_window_visible_unminimized() -> bool {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    };

    struct Ctx {
        pid: u32,
        visible: bool,
    }

    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam as *mut Ctx) };
        let mut wpid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut wpid);
            if wpid == ctx.pid && IsWindowVisible(hwnd) != 0 && IsIconic(hwnd) == 0 {
                ctx.visible = true;
                return 0; // stop enumerating early
            }
        }
        1
    }

    let mut ctx = Ctx {
        pid: unsafe { GetCurrentProcessId() },
        visible: false,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), &mut ctx as *mut _ as LPARAM);
    }
    ctx.visible
}

#[cfg(not(windows))]
pub fn any_process_window_visible_unminimized() -> bool {
    true
}

/// Owned pair of Win32 `HICON` handles (big 48×48 for taskbar + small 16×16 for titlebar),
/// automatically destroyed when replaced or dropped (zero handle leaks).
#[cfg(windows)]
pub struct WindowIconGuard {
    big: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
    small: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
}

#[cfg(windows)]
impl Default for WindowIconGuard {
    fn default() -> Self {
        Self {
            big: std::ptr::null_mut(),
            small: std::ptr::null_mut(),
        }
    }
}

#[cfg(windows)]
impl Drop for WindowIconGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::UI::WindowsAndMessaging::DestroyIcon;
        unsafe {
            if !self.big.is_null() {
                let _ = DestroyIcon(self.big);
            }
            if !self.small.is_null() {
                let _ = DestroyIcon(self.small);
            }
        }
    }
}

#[cfg(windows)]
fn create_hicon_from_rgba(
    rgba: &[u8],
    w: u32,
    h: u32,
) -> windows_sys::Win32::UI::WindowsAndMessaging::HICON {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
        DeleteObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, ICONINFO};

    if rgba.len() < (w as usize) * (h as usize) * 4 {
        return std::ptr::null_mut();
    }

    unsafe {
        let mut bi: BITMAPINFO = zeroed();
        bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w as i32;
        bi.bmiHeader.biHeight = -(h as i32); // top-down DIB
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = BI_RGB;

        let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbm_color = CreateDIBSection(
            std::ptr::null_mut(),
            &bi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            std::ptr::null_mut(),
            0,
        );
        if hbm_color.is_null() || bits_ptr.is_null() {
            return std::ptr::null_mut();
        }

        let pixel_count = (w as usize) * (h as usize);
        let dst = std::slice::from_raw_parts_mut(bits_ptr as *mut u8, pixel_count * 4);
        for i in 0..pixel_count {
            dst[i * 4] = rgba[i * 4 + 2];     // B
            dst[i * 4 + 1] = rgba[i * 4 + 1]; // G
            dst[i * 4 + 2] = rgba[i * 4];     // R
            dst[i * 4 + 3] = rgba[i * 4 + 3]; // A
        }

        let hbm_mask = CreateBitmap(w as i32, h as i32, 1, 1, std::ptr::null());
        let ii = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&ii);
        let _ = DeleteObject(hbm_color);
        if !hbm_mask.is_null() {
            let _ = DeleteObject(hbm_mask);
        }
        hicon
    }
}

#[cfg(windows)]
impl WindowIconGuard {
    /// Apply newly generated big & small icons to every top-level window of this process.
    pub fn apply_to_process_windows(
        &mut self,
        big_rgba: &[u8],
        big_sz: u32,
        small_rgba: &[u8],
        small_sz: u32,
    ) {
        use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            DestroyIcon, EnumWindows, GetWindowThreadProcessId, ICON_BIG, ICON_SMALL, SendMessageW,
            WM_SETICON,
        };

        let new_big = create_hicon_from_rgba(big_rgba, big_sz, big_sz);
        let new_small = create_hicon_from_rgba(small_rgba, small_sz, small_sz);
        if new_big.is_null() || new_small.is_null() {
            unsafe {
                if !new_big.is_null() {
                    let _ = DestroyIcon(new_big);
                }
                if !new_small.is_null() {
                    let _ = DestroyIcon(new_small);
                }
            }
            return;
        }

        struct Ctx {
            pid: u32,
            big: isize,
            small: isize,
        }

        unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = unsafe { &*(lparam as *const Ctx) };
            let mut wpid: u32 = 0;
            unsafe {
                GetWindowThreadProcessId(hwnd, &mut wpid);
                if wpid == ctx.pid {
                    let _ = SendMessageW(hwnd, WM_SETICON, ICON_BIG as WPARAM, ctx.big);
                    let _ = SendMessageW(hwnd, WM_SETICON, ICON_SMALL as WPARAM, ctx.small);
                }
            }
            1
        }

        let ctx = Ctx {
            pid: unsafe { GetCurrentProcessId() },
            big: new_big as isize,
            small: new_small as isize,
        };
        unsafe {
            let _ = EnumWindows(Some(enum_cb), &ctx as *const _ as LPARAM);
            if !self.big.is_null() {
                let _ = DestroyIcon(self.big);
            }
            if !self.small.is_null() {
                let _ = DestroyIcon(self.small);
            }
        }
        self.big = new_big;
        self.small = new_small;
    }

    /// Re-apply currently cached HICON handles to newly opened windows without reallocating.
    pub fn reapply_to_process_windows(&self) {
        use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            EnumWindows, GetWindowThreadProcessId, ICON_BIG, ICON_SMALL, SendMessageW, WM_SETICON,
        };

        if self.big.is_null() || self.small.is_null() {
            return;
        }

        struct Ctx {
            pid: u32,
            big: isize,
            small: isize,
        }

        unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = unsafe { &*(lparam as *const Ctx) };
            let mut wpid: u32 = 0;
            unsafe {
                GetWindowThreadProcessId(hwnd, &mut wpid);
                if wpid == ctx.pid {
                    let _ = SendMessageW(hwnd, WM_SETICON, ICON_BIG as WPARAM, ctx.big);
                    let _ = SendMessageW(hwnd, WM_SETICON, ICON_SMALL as WPARAM, ctx.small);
                }
            }
            1
        }

        let ctx = Ctx {
            pid: unsafe { GetCurrentProcessId() },
            big: self.big as isize,
            small: self.small as isize,
        };
        unsafe {
            let _ = EnumWindows(Some(enum_cb), &ctx as *const _ as LPARAM);
        }
    }
}

#[cfg(not(windows))]
#[derive(Default)]
pub struct WindowIconGuard;

#[cfg(not(windows))]
impl WindowIconGuard {
    pub fn apply_to_process_windows(
        &mut self,
        _big_rgba: &[u8],
        _big_sz: u32,
        _small_rgba: &[u8],
        _small_sz: u32,
    ) {
    }
    pub fn reapply_to_process_windows(&self) {}
}

// ----------------------------------------------------------------------------- WM_POWERBROADCAST Watcher
/// Hidden Win32 message-only window (`HWND_MESSAGE`) listening for Windows sleep/resume events
/// (`WM_POWERBROADCAST` -> `PBT_APMRESUMESUSPEND` / `PBT_APMRESUMEAUTOMATIC`), even when all
/// Slint UI windows are dropped to tray!
pub struct PowerResumeWatcher {
    rx: mpsc::Receiver<&'static str>,
}

impl PowerResumeWatcher {
    #[cfg(windows)]
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("x783-power-watch".into())
            .spawn(move || run_power_message_loop(tx))
            .ok();
        Self { rx }
    }

    #[cfg(not(windows))]
    pub fn start() -> Self {
        let (_tx, rx) = mpsc::channel();
        Self { rx }
    }

    pub fn poll_resume(&self) -> Option<&'static str> {
        let mut latest = None;
        while let Ok(msg) = self.rx.try_recv() {
            latest = Some(msg);
        }
        latest
    }
}

#[cfg(windows)]
fn run_power_message_loop(tx: mpsc::Sender<&'static str>) {
    use std::mem::zeroed;
    use std::sync::Mutex;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG,
        PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, RegisterClassW, TranslateMessage,
        WM_POWERBROADCAST, WNDCLASSW,
    };

    static POWER_TX: Mutex<Option<mpsc::Sender<&'static str>>> = Mutex::new(None);
    *POWER_TX.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_POWERBROADCAST {
            let ev = wparam as u32;
            if (ev == PBT_APMRESUMESUSPEND || ev == PBT_APMRESUMEAUTOMATIC)
                && let Some(ref sender) = *POWER_TX.lock().unwrap_or_else(|e| e.into_inner())
            {
                let _ = sender.send("Windows resumed from sleep");
            }
            return 1;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    unsafe {
        let class_name = wide_nul("X783PowerWatchClass");
        let hinst = GetModuleHandleW(std::ptr::null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst,
            lpszClassName: class_name.as_ptr(),
            ..zeroed()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return;
        }
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

// ----------------------------------------------------------------------------- Process Resource Metrics
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessMetrics {
    pub working_set_bytes: u64,
    pub private_commit_bytes: u64,
    pub handle_count: u32,
    pub cpu_time_ms: f64,
}

#[cfg(windows)]
pub fn current_process_metrics() -> ProcessMetrics {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetProcessHandleCount, GetProcessTimes,
    };

    unsafe {
        let proc = GetCurrentProcess();
        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = zeroed();
        pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        let _ = K32GetProcessMemoryInfo(
            proc,
            &mut pmc as *mut _ as *mut _,
            size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        );
        let mut handles: u32 = 0;
        let _ = GetProcessHandleCount(proc, &mut handles);

        let mut creation: FILETIME = zeroed();
        let mut exit: FILETIME = zeroed();
        let mut kernel: FILETIME = zeroed();
        let mut user: FILETIME = zeroed();
        let _ = GetProcessTimes(proc, &mut creation, &mut exit, &mut kernel, &mut user);

        let to_ms = |ft: FILETIME| -> f64 {
            let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
            (ticks as f64) / 10_000.0
        };
        ProcessMetrics {
            working_set_bytes: pmc.WorkingSetSize as u64,
            private_commit_bytes: pmc.PrivateUsage as u64,
            handle_count: handles,
            cpu_time_ms: to_ms(kernel) + to_ms(user),
        }
    }
}

#[cfg(not(windows))]
pub fn current_process_metrics() -> ProcessMetrics {
    ProcessMetrics::default()
}

pub fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}


// ----------------------------------------------------------------------------- Desktop Tray, Focus & DWM Helpers
// Adapted from proven PersonalDownloadManager (`crates/platform/src/desktop.rs`) patterns:
// - Win32 subclass on `SlintSystemTrayWindow` distinguishing single click vs double click
//   (swallowing trailing `WM_LBUTTONUP` after `WM_LBUTTONDBLCLK`) and intercepting right-click
//   context menus so we render a themed `TrayMenuWindow` instead of the white classic HMENU.
// - Windows 11 native DWM rounded corners (`DWMWA_WINDOW_CORNER_PREFERENCE`), dark titlebar,
//   and non-aggressive foreground restore (`restore_and_bring_to_front`).

pub const TRAY_WINDOW_CLASS: &str = "SlintSystemTrayWindow";
pub const TRAY_MENU_W: f32 = 248.0;
pub const TRAY_MENU_H: f32 = 404.0;

/// Compute DPI-safe physical position `(phys_x, phys_y)` and clamped logical `(w, h)` for the
/// themed right-click tray menu anchored near `(cursor_x, cursor_y)` inside `work`.
pub fn compute_tray_menu_placement(
    work: ScreenRect,
    cursor_x: i32,
    cursor_y: i32,
    logical_w: f32,
    logical_h: f32,
    scale_factor: f32,
) -> (i32, i32, f32, f32) {
    let sf = if scale_factor.is_finite() && scale_factor >= 0.5 {
        scale_factor
    } else {
        1.0
    };
    let margin = (8.0 * sf).round() as i32;
    let avail_w_px = (work.width() - 2 * margin).max(1);
    let avail_h_px = (work.height() - 2 * margin).max(1);
    let clamped_w = logical_w.min((avail_w_px as f32 / sf).floor().max(1.0));
    let clamped_h = logical_h.min((avail_h_px as f32 / sf).floor().max(1.0));
    let phys_w = ((clamped_w * sf).round() as i32).min(work.width());
    let phys_h = ((clamped_h * sf).round() as i32).min(work.height());

    let min_x = work.left + margin.min((work.width() - phys_w).max(0) / 2);
    let max_x = (work.right - phys_w - margin).max(work.left);
    let min_y = work.top + margin.min((work.height() - phys_h).max(0) / 2);
    let max_y = (work.bottom - phys_h - margin).max(work.top);

    let desired_x = if cursor_x + phys_w + margin <= work.right {
        cursor_x
    } else {
        cursor_x - phys_w
    };
    let desired_y = if cursor_y - phys_h - margin >= work.top {
        cursor_y - phys_h
    } else {
        cursor_y
    };

    (
        desired_x.clamp(min_x.min(max_x), max_x.max(min_x)),
        desired_y.clamp(min_y.min(max_y), max_y.max(min_y)),
        clamped_w,
        clamped_h,
    )
}

/// Query monitor work area and DPI scale containing physical point `(x, y)`.
#[cfg(windows)]
pub fn work_area_at_point(x: i32, y: i32) -> Option<(ScreenRect, f32)> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        if hmon.is_null() {
            return None;
        }
        let mut mi: MONITORINFO = zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(hmon, &mut mi) == 0 {
            return None;
        }
        let (mut dx, mut dy) = (96u32, 96u32);
        let sf = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) == 0 && dx >= 48 {
            dx as f32 / 96.0
        } else {
            1.0
        };
        Some((
            ScreenRect {
                left: mi.rcWork.left,
                top: mi.rcWork.top,
                right: mi.rcWork.right,
                bottom: mi.rcWork.bottom,
            },
            sf,
        ))
    }
}

#[cfg(not(windows))]
pub fn work_area_at_point(_x: i32, _y: i32) -> Option<(ScreenRect, f32)> {
    Some((
        ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        },
        1.0,
    ))
}

/// Find this process's top-level window of Win32 class `class` (e.g. `"SlintSystemTrayWindow"`).
#[cfg(windows)]
pub fn own_window_of_class(class: &str) -> Option<isize> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId};
    let class_w = wide_nul(class);
    let me = std::process::id();
    let mut after = std::ptr::null_mut();
    loop {
        let h = unsafe {
            FindWindowExW(
                std::ptr::null_mut(),
                after,
                class_w.as_ptr(),
                std::ptr::null(),
            )
        };
        if h.is_null() {
            return None;
        }
        let mut pid = 0u32;
        unsafe { GetWindowThreadProcessId(h, &mut pid) };
        if pid == me {
            return Some(h as isize);
        }
        after = h;
    }
}

#[cfg(not(windows))]
pub fn own_window_of_class(_class: &str) -> Option<isize> {
    None
}

/// Currently focused foreground HWND (0 if none).
#[cfg(windows)]
pub fn foreground_window() -> isize {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    unsafe { GetForegroundWindow() as isize }
}

#[cfg(not(windows))]
pub fn foreground_window() -> isize {
    0
}

/// Synchronize DWM immersive dark/light titlebar for one specific HWND.
#[cfg(windows)]
pub fn set_window_dark_titlebar(hwnd: isize, dark: bool) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;
    let hwnd = hwnd as HWND;
    unsafe {
        if IsWindow(hwnd) == 0 {
            return false;
        }
        let value: i32 = i32::from(dark);
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&value as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        ) >= 0
    }
}

#[cfg(not(windows))]
pub fn set_window_dark_titlebar(_hwnd: isize, _dark: bool) -> bool {
    false
}

/// Request Windows 11 native DWM rounded corners & drop shadow for frameless popups (flyout/menu).
#[cfg(windows)]
pub fn set_window_rounded_corners(hwnd: isize, small: bool) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DWMWCP_ROUNDSMALL, DwmSetWindowAttribute,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindow;
    let hwnd = hwnd as HWND;
    unsafe {
        if IsWindow(hwnd) == 0 {
            return false;
        }
        let pref: i32 = if small {
            DWMWCP_ROUNDSMALL
        } else {
            DWMWCP_ROUND
        };
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&pref as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        ) >= 0
    }
}

#[cfg(not(windows))]
pub fn set_window_rounded_corners(_hwnd: isize, _small: bool) -> bool {
    false
}

/// Bring one of this process's windows to the front when Windows allows foreground activation
/// (no simulated input or focus-stealing hacks).
#[cfg(windows)]
pub fn bring_to_front(window: isize) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow;
    unsafe {
        let _ = SetForegroundWindow(window as _);
    }
    foreground_window() == window
}

#[cfg(not(windows))]
pub fn bring_to_front(_window: isize) -> bool {
    false
}

/// Restore `window` if minimized or hidden and bring it cleanly to the front.
#[cfg(windows)]
pub fn restore_and_bring_to_front(window: isize) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, IsIconic, IsWindow, IsWindowVisible, SW_RESTORE, SW_SHOW,
        SetForegroundWindow, ShowWindow,
    };
    let hwnd = window as HWND;
    unsafe {
        if IsWindow(hwnd) == 0 {
            return false;
        }
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        } else if IsWindowVisible(hwnd) == 0 {
            ShowWindow(hwnd, SW_SHOW);
        }
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
    foreground_window() == window
}

#[cfg(not(windows))]
pub fn restore_and_bring_to_front(_window: isize) -> bool {
    false
}

/// Windows system double-click threshold in milliseconds (`GetDoubleClickTime`).
#[cfg(windows)]
pub fn double_click_time_ms() -> u32 {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
    let ms = unsafe { GetDoubleClickTime() };
    if ms == 0 { 500 } else { ms }
}

#[cfg(not(windows))]
pub fn double_click_time_ms() -> u32 {
    500
}

/// Convert the Windows-configured double-click interval into the tray single-click delay.
/// Respects the full MSDN-supported `GetDoubleClickTime()` range (`100..=5000 ms`, default
/// `500 ms` when 0) rather than truncating at 360 ms so standard 500 ms and accessibility
/// double-clicks never flash the Quick Flyout before `WM_LBUTTONDBLCLK` arrives.
pub fn tray_single_click_delay_ms_from(double_click_ms: u32) -> u64 {
    let raw = if double_click_ms == 0 {
        500
    } else {
        double_click_ms
    };
    u64::from(raw.clamp(100, 5000))
}

/// Pointer/menu events intercepted from Slint's hidden `SlintSystemTrayWindow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    LeftClick,
    LeftDoubleClick,
    ContextMenu { x: i32, y: i32 },
}

#[cfg(windows)]
type OnTrayEvent = std::rc::Rc<dyn Fn(TrayEvent)>;

#[cfg(windows)]
struct TrayHookEntry {
    hwnd: isize,
    orig_proc: isize,
    callback: OnTrayEvent,
    suppress_next_left_up: std::rc::Rc<std::cell::Cell<bool>>,
    last_rbutton_up: std::rc::Rc<std::cell::Cell<Option<std::time::Instant>>>,
}

/// Pure state transition for `WM_TRAYICON` right-click / context-menu events:
/// - Swallows `WM_RBUTTONDOWN` (returns `false`) so Slint never sees partial right-clicks.
/// - Emits on `WM_RBUTTONUP` and records the timestamp.
/// - Deduplicates a companion `WM_CONTEXTMENU` arriving within 120 ms of `WM_RBUTTONUP`
///   (e.g. Shell / accessibility / NOTIFYICON_VERSION_4), while preserving standalone keyboard
///   `WM_CONTEXTMENU` (Shift+F10 / Apps key).
#[cfg(windows)]
pub fn classify_tray_context_event(
    event: u32,
    now: std::time::Instant,
    last_rbutton_up: &std::cell::Cell<Option<std::time::Instant>>,
) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WM_CONTEXTMENU, WM_RBUTTONDOWN, WM_RBUTTONUP,
    };
    if event == WM_RBUTTONDOWN {
        return false;
    }
    if event == WM_RBUTTONUP {
        last_rbutton_up.set(Some(now));
        return true;
    }
    if event == WM_CONTEXTMENU {
        if let Some(prev) = last_rbutton_up.get()
            && now.saturating_duration_since(prev) < std::time::Duration::from_millis(120)
        {
            return false;
        }
        return true;
    }
    false
}

/// Pure state transition for `WM_TRAYICON` left-button events: swallows the trailing
/// `WM_LBUTTONUP` Windows delivers right after `WM_LBUTTONDBLCLK` so double-clicking the tray
/// icon opens the Dashboard without flashing or reopening the Quick Flyout.
#[cfg(windows)]
pub fn classify_tray_left_event(
    event: u32,
    suppress_next_left_up: &std::cell::Cell<bool>,
) -> Option<TrayEvent> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    };
    if event == WM_LBUTTONDOWN {
        suppress_next_left_up.set(false);
        return None;
    }
    if event == WM_LBUTTONDBLCLK {
        suppress_next_left_up.set(true);
        return Some(TrayEvent::LeftDoubleClick);
    }
    if event == WM_LBUTTONUP {
        if suppress_next_left_up.replace(false) {
            return None;
        }
        return Some(TrayEvent::LeftClick);
    }
    None
}

#[cfg(windows)]
thread_local! {
    static TRAY_HOOKS: std::cell::RefCell<Vec<TrayHookEntry>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Active window subclass on `SlintSystemTrayWindow`. Restores original WNDPROC on drop.
pub struct TraySubclass {
    #[cfg(windows)]
    hwnd: isize,
    #[cfg(windows)]
    orig_proc: isize,
}

#[cfg(windows)]
pub fn subclass_tray_window(
    hwnd: isize,
    on_event: impl Fn(TrayEvent) + 'static,
) -> Option<TraySubclass> {
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, GWLP_WNDPROC, GetCursorPos, IsWindow, SetForegroundWindow,
        SetWindowLongPtrW, WM_APP, WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_NCDESTROY, WM_RBUTTONDOWN, WM_RBUTTONUP, WNDPROC,
    };

    const WM_TRAYICON: u32 = WM_APP + 1;
    const TRAY_UID: usize = 1;

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let key = hwnd as isize;
        let entry = TRAY_HOOKS.with_borrow(|hooks| {
            hooks.iter().find(|e| e.hwnd == key).map(|e| {
                (
                    e.orig_proc,
                    e.callback.clone(),
                    e.suppress_next_left_up.clone(),
                    e.last_rbutton_up.clone(),
                )
            })
        });
        let Some((orig_proc, callback, suppress_next_left_up, last_rbutton_up)) = entry else {
            return unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::DefWindowProcW(
                    hwnd, msg, wparam, lparam,
                )
            };
        };

        if msg == WM_TRAYICON && wparam == TRAY_UID {
            let event = (lparam as u32) & 0xFFFF;
            if event == WM_LBUTTONDOWN || event == WM_LBUTTONDBLCLK || event == WM_LBUTTONUP {
                if let Some(ev) = classify_tray_left_event(event, &suppress_next_left_up) {
                    unsafe {
                        let _ = SetForegroundWindow(hwnd);
                    }
                    callback(ev);
                }
                return 0;
            }
            if event == WM_RBUTTONDOWN || event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                if classify_tray_context_event(event, std::time::Instant::now(), &last_rbutton_up) {
                    let mut pt = POINT { x: 0, y: 0 };
                    let _ = unsafe { GetCursorPos(&mut pt) };
                    unsafe {
                        let _ = SetForegroundWindow(hwnd);
                    }
                    callback(TrayEvent::ContextMenu { x: pt.x, y: pt.y });
                }
                return 0;
            }
        }

        if msg == WM_NCDESTROY {
            let _ = TRAY_HOOKS.try_with(|hooks| {
                if let Ok(mut hooks) = hooks.try_borrow_mut() {
                    hooks.retain(|e| e.hwnd != key);
                }
            });
            unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, orig_proc) };
        }

        let prev: WNDPROC = unsafe { std::mem::transmute(orig_proc) };
        unsafe { CallWindowProcW(prev, hwnd, msg, wparam, lparam) }
    }

    let handle = hwnd as HWND;
    let orig_proc = unsafe {
        if IsWindow(handle) == 0 {
            return None;
        }
        SetWindowLongPtrW(handle, GWLP_WNDPROC, tray_wnd_proc as *const () as isize)
    };
    if orig_proc == 0 {
        return None;
    }
    TRAY_HOOKS.with_borrow_mut(|hooks| {
        hooks.retain(|e| e.hwnd != hwnd);
        hooks.push(TrayHookEntry {
            hwnd,
            orig_proc,
            callback: std::rc::Rc::new(on_event),
            suppress_next_left_up: std::rc::Rc::new(std::cell::Cell::new(false)),
            last_rbutton_up: std::rc::Rc::new(std::cell::Cell::new(None)),
        });
    });
    Some(TraySubclass { hwnd, orig_proc })
}

#[cfg(not(windows))]
pub fn subclass_tray_window(
    _hwnd: isize,
    _on_event: impl Fn(TrayEvent) + 'static,
) -> Option<TraySubclass> {
    None
}

#[cfg(windows)]
impl Drop for TraySubclass {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::HWND;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GWLP_WNDPROC, IsWindow, SetWindowLongPtrW,
        };
        let _ = TRAY_HOOKS.try_with(|hooks| {
            if let Ok(mut hooks) = hooks.try_borrow_mut() {
                hooks.retain(|e| e.hwnd != self.hwnd);
            }
        });
        let handle = self.hwnd as HWND;
        unsafe {
            if IsWindow(handle) != 0 {
                SetWindowLongPtrW(handle, GWLP_WNDPROC, self.orig_proc);
            }
        }
    }
}

/// Clears any latched `GetAsyncKeyState` bit-0 transitions before arming an outside-click guard.
#[cfg(windows)]
pub fn prime_mouse_button_state() {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    unsafe {
        let _ = GetAsyncKeyState(VK_LBUTTON as i32);
        let _ = GetAsyncKeyState(VK_RBUTTON as i32);
        let _ = GetAsyncKeyState(VK_MBUTTON as i32);
    }
}

#[cfg(not(windows))]
pub fn prime_mouse_button_state() {}

/// Returns `true` when any mouse button is currently down (`0x8000`) or was pressed since the
/// previous poll (`0x0001`) AND the cursor is strictly outside `hwnd`'s window rectangle.
/// Used as a popup-only fallback for dismissing transient popups when Windows declines foreground
/// focus and the user clicks an already-foreground window.
#[cfg(windows)]
pub fn is_mouse_down_outside_window(hwnd: isize) -> bool {
    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetWindowRect, IsWindow};

    let h = hwnd as HWND;
    unsafe {
        if h.is_null() || IsWindow(h) == 0 {
            return false;
        }
        let any_pressed = (GetAsyncKeyState(VK_LBUTTON as i32) as u16 & 0x8001) != 0
            || (GetAsyncKeyState(VK_RBUTTON as i32) as u16 & 0x8001) != 0
            || (GetAsyncKeyState(VK_MBUTTON as i32) as u16 & 0x8001) != 0;
        if !any_pressed {
            return false;
        }
        let mut pt = POINT { x: 0, y: 0 };
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetCursorPos(&mut pt) == 0 || GetWindowRect(h, &mut rc) == 0 {
            return false;
        }
        pt.x < rc.left || pt.x >= rc.right || pt.y < rc.top || pt.y >= rc.bottom
    }
}

#[cfg(not(windows))]
pub fn is_mouse_down_outside_window(_hwnd: isize) -> bool {
    false
}

/// Pure edge-detector helper: returns `true` only on a fresh outside-button-down transition.
pub fn outside_click_triggered(
    now_down_outside: bool,
    was_down_outside: &std::cell::Cell<bool>,
    pinned: bool,
) -> bool {
    let prev = was_down_outside.replace(now_down_outside);
    !pinned && !prev && now_down_outside
}

/// Pure helper: whether another window coming to the foreground should close a popup.
pub fn popup_foreground_closes(foreground: isize, ours: &[isize], pinned: bool) -> bool {
    !pinned && foreground != 0 && !ours.contains(&foreground)
}

/// Edge length in pixels of the icons on the main taskbar: 16, 20, 24 or 32 at 100 to 200 % scaling.
#[cfg(windows)]
pub fn tray_icon_px() -> u32 {
    use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow, GetSystemMetricsForDpi};
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, SM_CXSMICON};
    let class = wide_nul("Shell_TrayWnd");
    let px = unsafe {
        let taskbar = FindWindowW(class.as_ptr(), std::ptr::null());
        let dpi = if taskbar.is_null() { 0 } else { GetDpiForWindow(taskbar) };
        GetSystemMetricsForDpi(SM_CXSMICON, if dpi == 0 { GetDpiForSystem() } else { dpi })
    };
    u32::try_from(px).unwrap_or(16).clamp(16, 64)
}

#[cfg(not(windows))]
pub fn tray_icon_px() -> u32 {
    16
}

#[cfg(all(test, windows))]
mod desktop_tests {
    use super::*;

    #[test]
    fn tray_double_click_suppresses_trailing_left_up() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
        };
        let suppress = std::cell::Cell::new(false);
        assert_eq!(classify_tray_left_event(WM_LBUTTONDOWN, &suppress), None);
        assert_eq!(
            classify_tray_left_event(WM_LBUTTONUP, &suppress),
            Some(TrayEvent::LeftClick)
        );
        assert_eq!(classify_tray_left_event(WM_LBUTTONDOWN, &suppress), None);
        assert_eq!(
            classify_tray_left_event(WM_LBUTTONUP, &suppress),
            Some(TrayEvent::LeftClick)
        );
        assert_eq!(
            classify_tray_left_event(WM_LBUTTONDBLCLK, &suppress),
            Some(TrayEvent::LeftDoubleClick)
        );
        assert_eq!(
            classify_tray_left_event(WM_LBUTTONUP, &suppress),
            None,
            "trailing WM_LBUTTONUP after double-click must be suppressed"
        );
        assert_eq!(classify_tray_left_event(WM_LBUTTONDOWN, &suppress), None);
        assert_eq!(
            classify_tray_left_event(WM_LBUTTONUP, &suppress),
            Some(TrayEvent::LeftClick)
        );
    }

    #[test]
    fn foreground_and_outside_click_rules_preserve_pinned_flyouts() {
        let (flyout, tray, other) = (0x100, 0x200, 0x300);
        assert!(popup_foreground_closes(other, &[flyout, tray], false));
        assert!(!popup_foreground_closes(flyout, &[flyout, tray], false));
        assert!(!popup_foreground_closes(tray, &[flyout, tray], false));
        assert!(!popup_foreground_closes(0, &[flyout, tray], false));
        assert!(!popup_foreground_closes(other, &[flyout, tray], true));

        let was_down = std::cell::Cell::new(false);
        assert!(!outside_click_triggered(false, &was_down, false));
        assert!(outside_click_triggered(true, &was_down, false));
        assert!(
            !outside_click_triggered(true, &was_down, false),
            "holding button must only trigger once"
        );
        assert!(!outside_click_triggered(false, &was_down, false));
        assert!(
            !outside_click_triggered(true, &was_down, true),
            "pinned flyout must ignore outside clicks"
        );
        assert!(!is_mouse_down_outside_window(0));
    }

    #[test]
    fn null_handles_are_rejected_and_click_delay_follows_windows() {
        assert!(!set_window_dark_titlebar(0, true));
        assert!(!set_window_rounded_corners(0, false));
        assert!(!restore_and_bring_to_front(0));
        assert!(subclass_tray_window(0, |_| {}).is_none());
        assert!(double_click_time_ms() > 0);
        assert_eq!(tray_single_click_delay_ms_from(0), 500);
        assert_eq!(tray_single_click_delay_ms_from(500), 500);
        assert_eq!(tray_single_click_delay_ms_from(900), 900);
        assert_eq!(tray_single_click_delay_ms_from(50), 100);
        assert_eq!(tray_single_click_delay_ms_from(9000), 5000);
    }

    #[test]
    fn tray_context_deduplicates_companion_wm_contextmenu_and_clamps_dpi() {
        use std::time::{Duration, Instant};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            WM_CONTEXTMENU, WM_RBUTTONDOWN, WM_RBUTTONUP,
        };
        let last = std::cell::Cell::new(None);
        let t0 = Instant::now();
        assert!(!classify_tray_context_event(WM_RBUTTONDOWN, t0, &last));
        assert!(classify_tray_context_event(WM_RBUTTONUP, t0, &last));
        assert!(
            !classify_tray_context_event(WM_CONTEXTMENU, t0 + Duration::from_millis(25), &last),
            "companion WM_CONTEXTMENU immediately after WM_RBUTTONUP must be deduplicated"
        );
        assert!(
            classify_tray_context_event(WM_CONTEXTMENU, t0 + Duration::from_millis(250), &last),
            "standalone keyboard WM_CONTEXTMENU after debounce must still work"
        );

        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let work = ScreenRect { left: 0, top: 0, right: 1920, bottom: 1032 };
            let (x, y, lw, lh) = compute_tray_menu_placement(work, 1890, 1050, TRAY_MENU_W, TRAY_MENU_H, scale);
            let pw = (lw * scale).round() as i32;
            let ph = (lh * scale).round() as i32;
            assert!(x >= work.left && x + pw <= work.right, "x clip at scale {scale}");
            assert!(y >= work.top && y + ph <= work.bottom, "y clip at scale {scale}");
        }
        // Negative-X secondary monitor with top taskbar
        let sec = ScreenRect { left: -1920, top: 48, right: 0, bottom: 1080 };
        let (x, y, lw, lh) = compute_tray_menu_placement(sec, -40, 20, TRAY_MENU_W, TRAY_MENU_H, 1.25);
        assert!(x >= sec.left && x + (lw * 1.25).round() as i32 <= sec.right);
        assert!(y >= sec.top && y + (lh * 1.25).round() as i32 <= sec.bottom);
    }
}
