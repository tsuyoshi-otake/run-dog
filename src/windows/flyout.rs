//! Hover flyout styled as a compact system-monitor card.
//!
//! The shell tooltip is text-only, so `NIN_POPUPOPEN` owns a `WS_EX_NOACTIVATE`
//! popup instead. All GDI objects live only for one paint.

use std::{
    fs, io,
    mem::size_of,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    ptr,
    sync::{
        mpsc::{self, Receiver},
        Once,
    },
    thread,
    time::{Duration, Instant},
};

use windows_sys::{
    core::GUID,
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM},
        Graphics::{
            Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND},
            Gdi::{
                BeginPaint, CreateFontW, CreatePen, CreateRoundRectRgn, CreateSolidBrush,
                DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect, GetDC, GetDeviceCaps,
                GetMonitorInfoW, GetStockObject, GetTextExtentPoint32W, InvalidateRect, LineTo,
                MonitorFromPoint, MonitorFromWindow, MoveToEx, Polygon, Polyline, ReleaseDC,
                RoundRect, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, CLEARTYPE_QUALITY,
                DEFAULT_CHARSET, DEFAULT_GUI_FONT, DT_END_ELLIPSIS, DT_NOPREFIX, DT_RIGHT,
                DT_SINGLELINE, DT_VCENTER, FW_NORMAL, FW_SEMIBOLD, LOGPIXELSX, MONITORINFO,
                MONITOR_DEFAULTTONEAREST, NULL_BRUSH, NULL_PEN, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{Shell_NotifyIconGetRect, NOTIFYICONIDENTIFIER},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos,
                GetSystemMetrics, GetWindowLongPtrW, IsWindow, IsWindowVisible, KillTimer,
                RegisterClassW, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
                CS_DROPSHADOW, GWLP_USERDATA, HWND_TOPMOST, SET_WINDOW_POS_FLAGS,
                SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
                SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE, WM_DESTROY,
                WM_MOUSEACTIVATE, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
            },
        },
    },
};

use crate::{
    application::TrayIcon,
    core::{
        format_banked_reset_label, format_compact_token_count, format_fable_limit_label,
        format_limit_label, format_usage_heading, local_hms, local_ymd, GpuStatus, LimitWindow,
        MemoryStatus, ProcessStatus, ProviderUsage, ResolvedTheme, Sparkline, StorageStatus,
        UsageSnapshot, SPARKLINE_CAPACITY,
    },
};

const CLASS_NAME: &str = "RunDog.HoverFlyout";
const ICON_ID: u32 = 1;
const MA_NOACTIVATE: LRESULT = 3;
const CARD_WIDTH: i32 = 320;
const CARD_HEIGHT: i32 = 273;
const CARD_GPU_BLOCK_HEIGHT: i32 = 86;
const CARD_USAGE_BLOCK_HEIGHT: i32 = 125;
const DISK_TIMER_ID: usize = 1;
const DISK_REFRESH: Duration = Duration::from_secs(600);

static REGISTER_CLASS: Once = Once::new();

pub struct HoverFlyout {
    hwnd: HWND,
    owner: HWND,
    state: Option<TrayIcon>,
    pinned: bool,
    disk_bytes: [Option<u64>; 2],
    disk_scan: Option<Receiver<[Option<u64>; 2]>>,
    disk_scanned_at: Option<Instant>,
}

impl HoverFlyout {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            hwnd: ptr::null_mut(),
            owner: ptr::null_mut(),
            state: None,
            pinned: false,
            disk_bytes: [None, None],
            disk_scan: None,
            disk_scanned_at: None,
        }
    }

    pub fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
    }

    #[must_use]
    pub const fn is_pinned(&self) -> bool {
        self.pinned
    }

    pub fn set_state(&mut self, icon: &TrayIcon) {
        self.state = Some(icon.clone());
        if self.is_visible() {
            self.place_near_icon(0);
            if !self.hwnd.is_null() {
                let _ = unsafe { InvalidateRect(self.hwnd, ptr::null(), 1) };
            }
        }
    }

    pub fn show_near_icon(&mut self, owner: HWND) {
        register_class();
        self.owner = owner;
        if self.hwnd.is_null() {
            self.hwnd = create_flyout_window(owner, self);
            if self.hwnd.is_null() {
                return;
            }
        }
        self.start_disk_scan();
        self.place_near_icon(SWP_SHOWWINDOW);
        let _ = unsafe { ShowWindow(self.hwnd, SW_SHOWNOACTIVATE) };
        let _ = unsafe { InvalidateRect(self.hwnd, ptr::null(), 1) };
    }

    fn start_disk_scan(&mut self) {
        if self.disk_scan.is_some()
            || self
                .disk_scanned_at
                .is_some_and(|at| at.elapsed() < DISK_REFRESH)
        {
            return;
        }
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from);
        let claude = std::env::var_os("CLAUDE_CONFIG_DIR")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".claude")));
        let codex = std::env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| home.as_ref().map(|home| home.join(".codex")));
        let (sender, receiver) = mpsc::channel();
        if thread::Builder::new()
            .name("provider-disk-usage".into())
            .spawn(move || {
                let _ = sender.send([
                    claude.as_deref().and_then(directory_bytes),
                    codex.as_deref().and_then(directory_bytes),
                ]);
            })
            .is_ok()
        {
            self.disk_scan = Some(receiver);
            let _ = unsafe { SetTimer(self.hwnd, DISK_TIMER_ID, 1_000, None) };
        }
    }

    fn poll_disk_scan(&mut self) {
        let Some(receiver) = self.disk_scan.as_ref() else {
            return;
        };
        match receiver.try_recv() {
            Ok(bytes) => {
                self.disk_bytes = bytes;
                self.disk_scanned_at = Some(Instant::now());
            }
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {}
        }
        self.disk_scan = None;
        let _ = unsafe { KillTimer(self.hwnd, DISK_TIMER_ID) };
        // The scan outlives the hover that started it. Repaint only: the card
        // may be hidden by now, and disk totals never change its size.
        let _ = unsafe { InvalidateRect(self.hwnd, ptr::null(), 1) };
    }

    /// Moves and sizes the card. Only [`Self::show_near_icon`] passes
    /// `SWP_SHOWWINDOW`: a refresh must never make a hidden card visible,
    /// because no hover timer would be running to hide it again (#129).
    fn place_near_icon(&mut self, visibility: SET_WINDOW_POS_FLAGS) {
        if self.hwnd.is_null() {
            return;
        }
        let dpi = window_dpi(self.hwnd);
        let usage = self.state.as_ref().map(|state| state.usage);
        let show_gpu = self.state.as_ref().is_some_and(|state| state.gpu.is_some());
        let (width, height) = window_size(dpi, usage, show_gpu);
        let (x, y) = position_near_icon(self.owner, width, height);
        let _ = unsafe {
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                x,
                y,
                width,
                height,
                SWP_NOACTIVATE | visibility,
            )
        };
        apply_rounded_chrome(self.hwnd, width, height, dpi);
        let _ = unsafe { InvalidateRect(self.hwnd, ptr::null(), 1) };
    }

    pub fn hide_unless_pinned(&mut self) {
        if !self.pinned {
            self.hide();
        }
    }

    pub fn hide(&mut self) {
        if !self.hwnd.is_null() {
            let _ = unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        }
    }

    pub fn destroy(&mut self) {
        if !self.hwnd.is_null() {
            let _ = unsafe { KillTimer(self.hwnd, DISK_TIMER_ID) };
        }
        if !self.hwnd.is_null() && unsafe { IsWindow(self.hwnd) } != 0 {
            let _ = unsafe { SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0) };
            let _ = unsafe { DestroyWindow(self.hwnd) };
        }
        self.hwnd = ptr::null_mut();
        self.owner = ptr::null_mut();
        self.state = None;
        self.pinned = false;
        self.disk_scan = None;
    }

    #[must_use]
    pub fn is_window(&self, window: HWND) -> bool {
        !self.hwnd.is_null() && self.hwnd == window
    }

    #[must_use]
    pub fn is_visible(&self) -> bool {
        !self.hwnd.is_null() && unsafe { IsWindowVisible(self.hwnd) } != 0
    }
}

impl Drop for HoverFlyout {
    fn drop(&mut self) {
        self.destroy();
    }
}

fn register_class() {
    REGISTER_CLASS.call_once(|| {
        let class_name = wide(CLASS_NAME);
        let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
        let class = WNDCLASSW {
            style: CS_DROPSHADOW,
            hInstance: hinstance,
            lpfnWndProc: Some(flyout_proc),
            lpszClassName: class_name.as_ptr(),
            ..WNDCLASSW::default()
        };
        let _ = unsafe { RegisterClassW(&class) };
    });
}

fn create_flyout_window(owner: HWND, flyout: *mut HoverFlyout) -> HWND {
    let class_name = wide(CLASS_NAME);
    let hinstance = unsafe { GetModuleHandleW(ptr::null()) };
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class_name.as_ptr(),
            ptr::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            owner,
            ptr::null_mut(),
            hinstance,
            ptr::null(),
        )
    };
    if !hwnd.is_null() {
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, flyout as isize);
        }
    }
    hwnd
}

fn apply_rounded_chrome(hwnd: HWND, width: i32, height: i32, dpi: i32) {
    let preference = DWMWCP_ROUND;
    let _ = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            ptr::from_ref(&preference).cast(),
            size_of::<i32>() as u32,
        )
    };
    let radius = px(12, dpi);
    let region = unsafe { CreateRoundRectRgn(0, 0, width + 1, height + 1, radius * 2, radius * 2) };
    if !region.is_null() {
        set_owned_window_region(hwnd, region);
    }
}

fn set_owned_window_region(hwnd: HWND, region: windows_sys::Win32::Graphics::Gdi::HRGN) {
    // Ownership transfers to Windows only on success.
    if unsafe { SetWindowRgn(hwnd, region, 1) } == 0 {
        let _ = unsafe { DeleteObject(region) };
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PixelRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl PixelRect {
    fn from_rect(rect: RECT) -> Self {
        Self {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        }
    }
}

/// Clamp the flyout to a work area. Coordinates are virtual-screen pixels
/// and may be negative. `window_size` / #26 extra height is an input, not
/// rewritten here.
fn position_flyout(
    origin: (i32, i32),
    icon: Option<PixelRect>,
    size: (i32, i32),
    work_area: PixelRect,
) -> (i32, i32) {
    const MARGIN: i32 = 8;
    let (width, height) = size;
    let mut x = origin.0 - width / 2;
    let mut y = origin.1 - height - MARGIN;
    if y < work_area.top {
        y = match icon {
            Some(icon) => icon.bottom + MARGIN,
            None => origin.1 + 16,
        };
    }
    let min_x = work_area.left + MARGIN;
    let max_x = work_area.right - width - MARGIN;
    x = if max_x >= min_x {
        x.clamp(min_x, max_x)
    } else {
        work_area.left
    };
    let min_y = work_area.top;
    let max_y = work_area.bottom - height;
    y = if max_y >= min_y {
        y.clamp(min_y, max_y)
    } else {
        work_area.top
    };
    (x, y)
}

fn position_near_icon(owner: HWND, width: i32, height: i32) -> (i32, i32) {
    let ident = NOTIFYICONIDENTIFIER {
        cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: owner,
        uID: ICON_ID,
        guidItem: GUID {
            data1: 0,
            data2: 0,
            data3: 0,
            data4: [0; 8],
        },
    };
    let mut icon = RECT::default();
    let have_icon = unsafe { Shell_NotifyIconGetRect(&ident, &mut icon) } >= 0;
    let mut origin = POINT::default();
    if have_icon {
        origin.x = (icon.left + icon.right) / 2;
        origin.y = icon.top;
    } else if unsafe { GetCursorPos(&mut origin) } == 0 {
        origin.x = 0;
        origin.y = 0;
    }

    let work_area = monitor_work_area(owner, origin);
    let icon = have_icon.then_some(PixelRect::from_rect(icon));
    position_flyout((origin.x, origin.y), icon, (width, height), work_area)
}

fn monitor_work_area(owner: HWND, origin: POINT) -> PixelRect {
    // The tray icon / cursor lives in virtual-screen space. The hidden
    // message window is usually on the primary, so owner-first would
    // reintroduce the SM_CXSCREEN bug on a secondary display.
    let from_point = unsafe { MonitorFromPoint(origin, MONITOR_DEFAULTTONEAREST) };
    let monitor = if from_point.is_null() && !owner.is_null() {
        unsafe { MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST) }
    } else {
        from_point
    };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        rcMonitor: RECT::default(),
        rcWork: RECT::default(),
        dwFlags: 0,
    };
    if !monitor.is_null() && unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
        return PixelRect::from_rect(info.rcWork);
    }
    virtual_screen_rect()
}

fn virtual_screen_rect() -> PixelRect {
    let left = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let top = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let width = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    PixelRect {
        left,
        top,
        right: left.saturating_add(width),
        bottom: top.saturating_add(height),
    }
}

fn window_size(dpi: i32, usage: Option<UsageSnapshot>, show_gpu: bool) -> (i32, i32) {
    let rows = usage.map(visible_usage_rows).unwrap_or_default();
    let blocks = rows
        .iter()
        .map(|row| CARD_USAGE_BLOCK_HEIGHT + extra_usage_block_units(row.usage))
        .sum::<i32>();
    let gpu = i32::from(show_gpu) * CARD_GPU_BLOCK_HEIGHT;
    (px(CARD_WIDTH, dpi), px(CARD_HEIGHT + gpu + blocks, dpi))
}

/// Rows a visible card adds beyond 5h / 7d, matching [`usage_block_height`].
/// A hidden card adds nothing.
fn extra_usage_block_units(usage: ProviderUsage) -> i32 {
    const METRIC: i32 = 24;
    const LINE: i32 = 15;
    i32::from(usage.fable.is_some()) * METRIC + i32::from(usage.shows_banked_reset()) * LINE
}

#[cfg(test)]
fn visible_usage_count(usage: UsageSnapshot) -> usize {
    visible_usage_rows(usage).len()
}

fn window_dpi(hwnd: HWND) -> i32 {
    let hdc = unsafe { GetDC(hwnd) };
    if hdc.is_null() {
        return 96;
    }
    let dpi = unsafe { GetDeviceCaps(hdc, LOGPIXELSX as i32) };
    let _ = unsafe { ReleaseDC(hwnd, hdc) };
    if dpi <= 0 {
        96
    } else {
        dpi
    }
}

const fn px(value: i32, dpi: i32) -> i32 {
    (value * dpi) / 96
}

fn rgb(red: u8, green: u8, blue: u8) -> COLORREF {
    u32::from(red) | (u32::from(green) << 8) | (u32::from(blue) << 16)
}

struct Palette {
    background: COLORREF,
    text: COLORREF,
    muted: COLORREF,
    separator: COLORREF,
    accent: COLORREF,
    accent_fill: COLORREF,
    track: COLORREF,
}

impl Palette {
    fn for_theme(theme: ResolvedTheme) -> Self {
        if theme.is_light() {
            Self {
                background: rgb(244, 246, 250),
                text: rgb(28, 32, 40),
                muted: rgb(92, 100, 114),
                separator: rgb(214, 218, 226),
                accent: rgb(243, 112, 33),
                accent_fill: rgb(232, 150, 96),
                track: rgb(226, 230, 236),
            }
        } else {
            Self {
                background: rgb(38, 44, 56),
                text: rgb(245, 247, 250),
                muted: rgb(156, 166, 182),
                separator: rgb(58, 66, 80),
                accent: rgb(243, 112, 33),
                accent_fill: rgb(168, 78, 28),
                track: rgb(52, 60, 74),
            }
        }
    }
}

struct Layout {
    dpi: i32,
    pad: i32,
    icon: i32,
    gap: i32,
    title_h: i32,
    detail_h: i32,
    spark_w: i32,
    spark_h: i32,
    bar_h: i32,
}

impl Layout {
    fn new(dpi: i32) -> Self {
        Self {
            dpi,
            pad: px(16, dpi),
            icon: px(20, dpi),
            gap: px(12, dpi),
            title_h: px(18, dpi),
            detail_h: px(15, dpi),
            spark_w: px(88, dpi),
            spark_h: px(36, dpi),
            bar_h: px(6, dpi),
        }
    }
}

unsafe extern "system" fn flyout_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE;
    }
    if message == WM_DESTROY {
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
        return 0;
    }
    if message == WM_PAINT {
        paint(hwnd);
        return 0;
    }
    if message == WM_TIMER && wparam == DISK_TIMER_ID {
        let pointer = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut HoverFlyout };
        if let Some(flyout) = unsafe { pointer.as_mut() } {
            flyout.poll_disk_scan();
        }
        return 0;
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

fn paint(hwnd: HWND) {
    let flyout = unsafe {
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut HoverFlyout;
        pointer.as_ref()
    };
    let Some(flyout) = flyout else {
        return;
    };
    let Some(state) = flyout.state.as_ref() else {
        return;
    };

    let mut paint = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd, &mut paint) };
    if hdc.is_null() {
        return;
    }

    let dpi = unsafe { GetDeviceCaps(hdc, LOGPIXELSX as i32) };
    let dpi = if dpi <= 0 { 96 } else { dpi };
    let palette = Palette::for_theme(state.theme);
    let layout = Layout::new(dpi);
    let mut client = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut client) };

    let background = unsafe { CreateSolidBrush(palette.background) };
    if !background.is_null() {
        let _ = unsafe { FillRect(hdc, &client, background) };
        let _ = unsafe { DeleteObject(background) };
    }

    let title_font = create_font(-px(14, dpi), FW_SEMIBOLD as i32);
    let detail_font = create_font(-px(11, dpi), FW_NORMAL as i32);
    let _ = unsafe { SetBkMode(hdc, TRANSPARENT as i32) };
    let previous_font = unsafe { SelectObject(hdc, GetStockObject(DEFAULT_GUI_FONT)) };

    let content_left = client.left + layout.pad + layout.icon + layout.gap;
    let content_right = client.right - layout.pad;
    let mut top = client.top + layout.pad;

    let cpu_bottom = top + layout.title_h + layout.detail_h * 3 + px(6, dpi);
    paint_cpu_row(
        hdc,
        RECT {
            left: client.left + layout.pad,
            top,
            right: content_right,
            bottom: cpu_bottom,
        },
        content_left,
        state,
        &palette,
        &layout,
        title_font,
        detail_font,
    );
    top = cpu_bottom + px(8, dpi);
    draw_separator(hdc, content_left, content_right, top, palette.separator);
    top += px(9, dpi);

    let memory_bottom = top + layout.title_h + layout.detail_h * 3 + px(6, dpi);
    paint_memory_row(
        hdc,
        RECT {
            left: client.left + layout.pad,
            top,
            right: content_right,
            bottom: memory_bottom,
        },
        content_left,
        state,
        &palette,
        &layout,
        title_font,
        detail_font,
    );
    top = memory_bottom + px(8, dpi);
    draw_separator(hdc, content_left, content_right, top, palette.separator);
    top += px(9, dpi);

    if state.gpu.is_some() {
        let gpu_bottom = top + layout.title_h + layout.detail_h * 3 + px(6, dpi);
        paint_gpu_row(
            hdc,
            RECT {
                left: client.left + layout.pad,
                top,
                right: content_right,
                bottom: gpu_bottom,
            },
            content_left,
            state,
            &palette,
            &layout,
            title_font,
            detail_font,
        );
        top = gpu_bottom + px(8, dpi);
        draw_separator(hdc, content_left, content_right, top, palette.separator);
        top += px(9, dpi);
    }

    let storage_bottom = top + layout.title_h + layout.detail_h + layout.bar_h + px(10, dpi);
    paint_storage_row(
        hdc,
        RECT {
            left: client.left + layout.pad,
            top,
            right: content_right,
            bottom: storage_bottom,
        },
        content_left,
        state.storage,
        &palette,
        &layout,
        title_font,
        detail_font,
    );
    top = storage_bottom + px(8, dpi);
    draw_separator(hdc, content_left, content_right, top, palette.separator);
    top += px(9, dpi);

    let usage_rows = visible_usage_rows(state.usage);
    let last = usage_rows.len().saturating_sub(1);
    for (index, row) in usage_rows.iter().enumerate() {
        let block_bottom = top + usage_block_height(&layout, row.usage);
        paint_usage_row(
            hdc,
            RECT {
                left: client.left + layout.pad,
                top,
                right: content_right,
                bottom: block_bottom,
            },
            content_left,
            row.title,
            row.usage,
            row.mark,
            flyout.disk_bytes[match row.mark {
                UsageMark::Claude => 0,
                UsageMark::Codex => 1,
            }],
            flyout.disk_scan.is_some(),
            state.usage.month_scan_in_progress,
            &palette,
            &layout,
            title_font,
            detail_font,
        );
        top = block_bottom + px(8, dpi);
        draw_separator(hdc, content_left, content_right, top, palette.separator);
        top += if index == last {
            px(8, dpi)
        } else {
            px(9, dpi)
        };
    }

    paint_self_row(
        hdc,
        RECT {
            left: content_left,
            top,
            right: content_right,
            bottom: top + layout.detail_h,
        },
        state.process,
        &palette,
        detail_font,
    );

    if !previous_font.is_null() {
        let _ = unsafe { SelectObject(hdc, previous_font) };
    }
    destroy_font(title_font);
    destroy_font(detail_font);
    let _ = unsafe { EndPaint(hwnd, &paint) };
}

fn create_font(height: i32, weight: i32) -> windows_sys::Win32::Graphics::Gdi::HFONT {
    let face = wide("Segoe UI");
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            face.as_ptr(),
        )
    }
}

fn destroy_font(font: windows_sys::Win32::Graphics::Gdi::HFONT) {
    if !font.is_null() {
        let _ = unsafe { DeleteObject(font) };
    }
}

fn select_font(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    font: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    if !font.is_null() {
        let _ = unsafe { SelectObject(hdc, font) };
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_cpu_row(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    row: RECT,
    content_left: i32,
    state: &TrayIcon,
    palette: &Palette,
    layout: &Layout,
    title_font: windows_sys::Win32::Graphics::Gdi::HFONT,
    detail_font: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    draw_cpu_icon(
        hdc,
        RECT {
            left: row.left,
            top: row.top + px(2, layout.dpi),
            right: row.left + layout.icon,
            bottom: row.top + px(2, layout.dpi) + layout.icon,
        },
        palette.text,
        layout.dpi,
    );

    let spark = spark_rect(row, layout);
    draw_area_sparkline(hdc, spark, state.cpu_sparkline, palette, layout.dpi);

    let text_right = spark.left - px(10, layout.dpi);
    select_font(hdc, title_font);
    let _ = unsafe { SetTextColor(hdc, palette.text) };
    draw_text(
        hdc,
        RECT {
            left: content_left,
            top: row.top,
            right: text_right,
            bottom: row.top + layout.title_h,
        },
        &format!("CPU: {}", format_percent(cpu_total(state))),
        0,
    );

    select_font(hdc, detail_font);
    let _ = unsafe { SetTextColor(hdc, palette.muted) };
    let mut detail_top = row.top + layout.title_h + px(2, layout.dpi);
    for line in cpu_details(state) {
        draw_text(
            hdc,
            RECT {
                left: content_left,
                top: detail_top,
                right: text_right,
                bottom: detail_top + layout.detail_h,
            },
            &line,
            0,
        );
        detail_top += layout.detail_h;
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_memory_row(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    row: RECT,
    content_left: i32,
    state: &TrayIcon,
    palette: &Palette,
    layout: &Layout,
    title_font: windows_sys::Win32::Graphics::Gdi::HFONT,
    detail_font: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    draw_memory_icon(
        hdc,
        RECT {
            left: row.left,
            top: row.top + px(2, layout.dpi),
            right: row.left + layout.icon,
            bottom: row.top + px(2, layout.dpi) + layout.icon,
        },
        palette.text,
        layout.dpi,
    );

    let spark = spark_rect(row, layout);
    draw_area_sparkline(hdc, spark, state.memory_sparkline, palette, layout.dpi);
    let text_right = spark.left - px(10, layout.dpi);

    select_font(hdc, title_font);
    let _ = unsafe { SetTextColor(hdc, palette.text) };
    draw_text(
        hdc,
        RECT {
            left: content_left,
            top: row.top,
            right: text_right,
            bottom: row.top + layout.title_h,
        },
        &format!(
            "Memory: {}",
            format_percent(state.memory.and_then(MemoryStatus::usage_percent))
        ),
        0,
    );

    select_font(hdc, detail_font);
    let _ = unsafe { SetTextColor(hdc, palette.muted) };
    let mut detail_top = row.top + layout.title_h + px(2, layout.dpi);
    for line in memory_details(state.memory) {
        draw_text(
            hdc,
            RECT {
                left: content_left,
                top: detail_top,
                right: text_right,
                bottom: detail_top + layout.detail_h,
            },
            &line,
            0,
        );
        detail_top += layout.detail_h;
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_gpu_row(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    row: RECT,
    content_left: i32,
    state: &TrayIcon,
    palette: &Palette,
    layout: &Layout,
    title_font: windows_sys::Win32::Graphics::Gdi::HFONT,
    detail_font: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    draw_gpu_icon(
        hdc,
        RECT {
            left: row.left,
            top: row.top + px(2, layout.dpi),
            right: row.left + layout.icon,
            bottom: row.top + px(2, layout.dpi) + layout.icon,
        },
        palette.text,
        layout.dpi,
    );

    let spark = spark_rect(row, layout);
    draw_area_sparkline(hdc, spark, state.gpu_sparkline, palette, layout.dpi);
    let text_right = spark.left - px(10, layout.dpi);

    select_font(hdc, title_font);
    let _ = unsafe { SetTextColor(hdc, palette.text) };
    draw_text(
        hdc,
        RECT {
            left: content_left,
            top: row.top,
            right: text_right,
            bottom: row.top + layout.title_h,
        },
        &format!(
            "GPU: {}",
            format_percent(state.gpu.and_then(GpuStatus::utilization_percent))
        ),
        0,
    );

    select_font(hdc, detail_font);
    let _ = unsafe { SetTextColor(hdc, palette.muted) };
    let mut detail_top = row.top + layout.title_h + px(2, layout.dpi);
    for line in gpu_details(state.gpu) {
        draw_text(
            hdc,
            RECT {
                left: content_left,
                top: detail_top,
                right: text_right,
                bottom: detail_top + layout.detail_h,
            },
            &line,
            0,
        );
        detail_top += layout.detail_h;
    }
}

fn spark_rect(row: RECT, layout: &Layout) -> RECT {
    RECT {
        left: row.right - layout.spark_w,
        top: row.top + ((row.bottom - row.top) - layout.spark_h) / 2,
        right: row.right,
        bottom: row.top + ((row.bottom - row.top) - layout.spark_h) / 2 + layout.spark_h,
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_storage_row(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    row: RECT,
    content_left: i32,
    storage: Option<StorageStatus>,
    palette: &Palette,
    layout: &Layout,
    title_font: windows_sys::Win32::Graphics::Gdi::HFONT,
    detail_font: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    draw_storage_icon(
        hdc,
        RECT {
            left: row.left,
            top: row.top + px(2, layout.dpi),
            right: row.left + layout.icon,
            bottom: row.top + px(2, layout.dpi) + layout.icon,
        },
        palette.text,
        layout.dpi,
    );

    select_font(hdc, title_font);
    let _ = unsafe { SetTextColor(hdc, palette.text) };
    draw_text(
        hdc,
        RECT {
            left: content_left,
            top: row.top,
            right: row.right,
            bottom: row.top + layout.title_h,
        },
        &format!(
            "Storage: {} used",
            format_percent(storage.and_then(StorageStatus::used_percent))
        ),
        0,
    );

    select_font(hdc, detail_font);
    let _ = unsafe { SetTextColor(hdc, palette.muted) };
    let detail_top = row.top + layout.title_h + px(2, layout.dpi);
    draw_text(
        hdc,
        RECT {
            left: content_left,
            top: detail_top,
            right: row.right,
            bottom: detail_top + layout.detail_h,
        },
        &storage_capacity(storage),
        0,
    );

    let bar_top = detail_top + layout.detail_h + px(6, layout.dpi);
    draw_progress_bar(
        hdc,
        RECT {
            left: content_left,
            top: bar_top,
            right: row.right,
            bottom: bar_top + layout.bar_h,
        },
        storage.and_then(StorageStatus::used_percent).unwrap_or(0.0),
        palette,
        layout.dpi,
    );
}

#[derive(Clone, Copy)]
enum UsageMark {
    Claude,
    Codex,
}

struct VisibleUsageRow {
    title: &'static str,
    usage: ProviderUsage,
    mark: UsageMark,
}

/// Cards for providers in use ([`ProviderUsage::is_in_use`]). A local folder
/// or a signed-in plan alone shows nothing (#112). The month scan keeps both
/// cards so an active one does not vanish while its totals are rebuilt.
fn visible_usage_rows(usage: UsageSnapshot) -> Vec<VisibleUsageRow> {
    let scanning = usage.month_scan_in_progress;
    let now_ms = flyout_now_ms();
    let mut rows = Vec::with_capacity(2);
    if usage.claude.is_in_use(now_ms) || scanning {
        rows.push(VisibleUsageRow {
            title: "Claude",
            usage: usage.claude,
            mark: UsageMark::Claude,
        });
    }
    if usage.codex.is_in_use(now_ms) || scanning {
        rows.push(VisibleUsageRow {
            title: "Codex",
            usage: usage.codex,
            mark: UsageMark::Codex,
        });
    }
    rows
}

#[allow(clippy::too_many_arguments)]
fn paint_usage_row(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    row: RECT,
    content_left: i32,
    title: &str,
    usage: ProviderUsage,
    mark: UsageMark,
    disk_bytes: Option<u64>,
    disk_scanning: bool,
    month_scan_in_progress: bool,
    palette: &Palette,
    layout: &Layout,
    title_font: windows_sys::Win32::Graphics::Gdi::HFONT,
    detail_font: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    let icon = RECT {
        left: row.left,
        top: row.top + px(2, layout.dpi),
        right: row.left + layout.icon,
        bottom: row.top + px(2, layout.dpi) + layout.icon,
    };
    match mark {
        UsageMark::Claude => super::brand::draw_claude(hdc, icon, palette.text),
        UsageMark::Codex => super::brand::draw_openai(hdc, icon, palette.text),
    }

    let heading = format_usage_heading(title, usage.plan_label().as_deref());
    let today = format_today_usage(usage);
    select_font(hdc, title_font);
    let _ = unsafe { SetTextColor(hdc, palette.text) };
    let title_row = RECT {
        left: content_left,
        top: row.top,
        right: row.right,
        bottom: row.top + layout.title_h,
    };
    draw_text(hdc, title_row, &today, DT_RIGHT);
    // A long plan name ellipsizes before the Today amount instead of under it.
    let heading_right = title_row.right - text_width(hdc, &today) - px(8, layout.dpi);
    draw_text(
        hdc,
        RECT {
            right: heading_right.max(content_left),
            ..title_row
        },
        &heading,
        0,
    );

    select_font(hdc, detail_font);
    let _ = unsafe { SetTextColor(hdc, palette.muted) };
    let now_ms = flyout_now_ms();
    let mut metric_top = row.top + layout.title_h + px(2, layout.dpi);
    metric_top = paint_limit_metric(
        hdc,
        RECT {
            left: content_left,
            top: metric_top,
            right: row.right,
            bottom: metric_top + layout.detail_h + layout.bar_h,
        },
        "5h",
        usage.session_window(),
        now_ms,
        palette,
        layout,
    );
    metric_top = paint_limit_metric(
        hdc,
        RECT {
            left: content_left,
            top: metric_top,
            right: row.right,
            bottom: metric_top + layout.detail_h + layout.bar_h,
        },
        "7d",
        usage.weekly_window(),
        now_ms,
        palette,
        layout,
    );
    if let Some(window) = usage.fable {
        metric_top = paint_fable_metric(
            hdc,
            RECT {
                left: content_left,
                top: metric_top,
                right: row.right,
                bottom: metric_top + layout.detail_h + layout.bar_h,
            },
            window,
            palette,
            layout,
        );
    }
    if let Some(label) = format_banked_reset_label(usage.banked_reset_available) {
        draw_text(
            hdc,
            RECT {
                left: content_left,
                top: metric_top,
                right: row.right,
                bottom: metric_top + layout.detail_h,
            },
            &label,
            0,
        );
        metric_top += layout.detail_h;
    }

    draw_text(
        hdc,
        RECT {
            left: content_left,
            top: metric_top,
            right: row.right,
            bottom: metric_top + layout.detail_h,
        },
        &format_month_usage(usage, month_scan_in_progress),
        0,
    );
    draw_text(
        hdc,
        RECT {
            left: content_left,
            top: metric_top + layout.detail_h,
            right: row.right,
            bottom: metric_top + layout.detail_h * 2,
        },
        &format_provider_disk(disk_bytes, disk_scanning),
        0,
    );
}

fn format_provider_disk(bytes: Option<u64>, scanning: bool) -> String {
    match bytes {
        Some(bytes) => format!("Local files: {}", format_bytes(bytes, 1)),
        None if scanning => "Local files: Scanning...".to_owned(),
        None => "Local files: --".to_owned(),
    }
}

// Metadata only; directory links and junctions are excluded to avoid cycles and
// counting files outside the selected provider root. Agents create and delete
// files while this runs, so an entry that vanishes mid-scan counts as absent
// (#129). A missing root or any other error still reports no total.
fn directory_bytes(root: &Path) -> Option<u64> {
    let metadata = fs::symlink_metadata(root).ok()?;
    if !metadata.is_dir() || metadata.file_attributes() & 0x400 != 0 {
        return None;
    }
    let mut total = 0_u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let paths = match unless_vanished(|| child_paths(&dir)).ok()? {
            Some(paths) => paths,
            None if dir == root => return None,
            None => continue,
        };
        for path in paths {
            let Some(metadata) = unless_vanished(|| fs::symlink_metadata(&path)).ok()? else {
                continue;
            };
            if metadata.file_attributes() & 0x400 != 0 {
                continue;
            }
            if metadata.is_dir() {
                pending.push(path);
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    Some(total)
}

fn child_paths(dir: &Path) -> io::Result<Vec<PathBuf>> {
    fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect()
}

/// `Ok(None)` for a path that no longer exists.
///
/// Windows answers ERROR_ACCESS_DENIED, not "not found", while a deletion is
/// still pending. A short bounded retry on the scan thread tells that apart
/// from a path that really cannot be read, which stays an error.
fn unless_vanished<T>(read: impl Fn() -> io::Result<T>) -> io::Result<Option<T>> {
    const PENDING_DELETE_RETRIES: u32 = 5;
    const PENDING_DELETE_WAIT: Duration = Duration::from_millis(10);
    let mut retries = 0;
    loop {
        match read() {
            Ok(value) => return Ok(Some(value)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error)
                if error.kind() == io::ErrorKind::PermissionDenied
                    && retries < PENDING_DELETE_RETRIES =>
            {
                retries += 1;
                thread::sleep(PENDING_DELETE_WAIT);
            }
            Err(error) => return Err(error),
        }
    }
}

fn format_today_usage(usage: ProviderUsage) -> String {
    format!(
        "Today {}",
        format_usd(
            usage.today_cents,
            usage.month_cents == 0 && usage.today_cents == 0
        )
    )
}

fn format_month_usage(usage: ProviderUsage, scanning: bool) -> String {
    let has_totals =
        usage.month_cents > 0 || usage.month_input_tokens > 0 || usage.month_output_tokens > 0;
    if scanning && !has_totals {
        return "Month: Scanning...".to_owned();
    }
    let amount = format_usd(usage.month_cents, usage.month_cents == 0);
    let mut line = if usage.month_input_tokens == 0 && usage.month_output_tokens == 0 {
        format!("Month {amount}")
    } else {
        format!(
            "Month {} ({} / {})",
            amount,
            format_compact_token_count(usage.month_input_tokens),
            format_compact_token_count(usage.month_output_tokens),
        )
    };
    if scanning {
        line.push_str(" · scanning");
    }
    line
}

fn paint_self_row(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    row: RECT,
    process: Option<ProcessStatus>,
    palette: &Palette,
    detail_font: windows_sys::Win32::Graphics::Gdi::HFONT,
) {
    select_font(hdc, detail_font);
    let _ = unsafe { SetTextColor(hdc, palette.muted) };
    draw_text(hdc, row, "RunDog", 0);
    draw_text(hdc, row, &format_self_usage(process), DT_RIGHT);
}

fn format_self_usage(process: Option<ProcessStatus>) -> String {
    match process {
        Some(status) => format!(
            "{} · {}",
            format_percent(status.cpu.map(crate::core::CpuLoad::value)),
            format_bytes(status.private_bytes, 1)
        ),
        None => "--.-% · --".to_owned(),
    }
}

fn usage_block_height(layout: &Layout, usage: ProviderUsage) -> i32 {
    let metric = layout.detail_h + layout.bar_h + px(3, layout.dpi);
    let metrics = 2 + i32::from(usage.fable.is_some());
    let banked = if usage.shows_banked_reset() {
        layout.detail_h
    } else {
        0
    };
    layout.title_h + metric * metrics + banked + layout.detail_h * 2 + px(2, layout.dpi)
}

fn paint_limit_metric(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rect: RECT,
    name: &str,
    window: Option<LimitWindow>,
    now_ms: u64,
    palette: &Palette,
    layout: &Layout,
) -> i32 {
    let label =
        format_limit_metric_label(name, window, now_ms, super::usage::timezone_bias_minutes());
    let used = match window {
        Some(window) if window.is_current(now_ms) => window.used_percent(),
        _ => 0.0,
    };
    paint_limit_label(hdc, rect, &label, used, palette, layout)
}

fn format_limit_metric_label(
    name: &str,
    window: Option<LimitWindow>,
    now_ms: u64,
    bias_minutes: i32,
) -> String {
    let label = format_limit_label(name, window, now_ms);
    let Some(window) = window else {
        return label;
    };
    if !window.is_current(now_ms) {
        return label;
    }
    let reset = format_reset_local(window, bias_minutes);
    if reset.is_empty() {
        label
    } else {
        format!("{label}  {reset}")
    }
}

fn paint_fable_metric(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rect: RECT,
    window: LimitWindow,
    palette: &Palette,
    layout: &Layout,
) -> i32 {
    let now_ms = flyout_now_ms();
    let mut label = format_fable_limit_label(window, now_ms);
    let used = if window.is_current(now_ms) {
        let reset = format_reset(window);
        if !reset.is_empty() {
            label = format!("{label}  {reset}");
        }
        window.used_percent()
    } else {
        0.0
    };
    paint_limit_label(hdc, rect, &label, used, palette, layout)
}

fn paint_limit_label(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rect: RECT,
    label: &str,
    used_percent: f32,
    palette: &Palette,
    layout: &Layout,
) -> i32 {
    let text_bottom = rect.top + layout.detail_h;
    draw_text(
        hdc,
        RECT {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: text_bottom,
        },
        label,
        0,
    );
    let bar = RECT {
        left: rect.left,
        top: text_bottom + px(1, layout.dpi),
        right: rect.right,
        bottom: text_bottom + px(1, layout.dpi) + layout.bar_h,
    };
    draw_progress_bar(hdc, bar, used_percent, palette, layout.dpi);
    bar.bottom + px(3, layout.dpi)
}

fn flyout_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn format_reset(window: LimitWindow) -> String {
    format_reset_local(window, super::usage::timezone_bias_minutes())
}

fn format_reset_local(window: LimitWindow, bias_minutes: i32) -> String {
    if window.resets_at_ms == 0 {
        return String::new();
    }
    let (hour, minute) = local_hms(window.resets_at_ms, bias_minutes);
    if window.window_minutes >= 1_440 {
        let (_, month, day) = local_ymd(window.resets_at_ms, bias_minutes);
        format!("{month:02}-{day:02} {hour:02}:{minute:02}")
    } else {
        format!("{hour:02}:{minute:02}")
    }
}

fn format_usd(cents: u32, empty: bool) -> String {
    if empty {
        "—".to_owned()
    } else {
        format!("${}.{:02}", cents / 100, cents % 100)
    }
}

fn cpu_total(state: &TrayIcon) -> Option<f32> {
    state
        .cpu_breakdown
        .map(|breakdown| breakdown.total.value())
        .or_else(|| parse_tooltip_percent(state.tooltip.lines().next()))
}

fn cpu_details(state: &TrayIcon) -> [String; 3] {
    match state.cpu_breakdown {
        Some(breakdown) => [
            format!("System: {}", format_percent(Some(breakdown.system.value()))),
            format!("User: {}", format_percent(Some(breakdown.user.value()))),
            format!("Idle: {}", format_percent(Some(breakdown.idle.value()))),
        ],
        None => [
            "System: --.-%".to_owned(),
            "User: --.-%".to_owned(),
            "Idle: --.-%".to_owned(),
        ],
    }
}

fn memory_details(memory: Option<MemoryStatus>) -> [String; 3] {
    let used = memory.and_then(MemoryStatus::used_bytes);
    let available = memory.map(|status| status.available_bytes);
    [
        format!("In use: {}", format_bytes_or_unknown(used)),
        format!("Available: {}", format_bytes_or_unknown(available)),
        format!(
            "Committed: {}",
            format_percent(memory.and_then(MemoryStatus::commit_percent))
        ),
    ]
}

fn gpu_details(gpu: Option<GpuStatus>) -> [String; 3] {
    [
        format!("Dedicated: {}", format_gpu_capacity(gpu, true)),
        format!("Shared: {}", format_gpu_capacity(gpu, false)),
        format!(
            "Available: {}",
            format_bytes_or_unknown(gpu.and_then(GpuStatus::available_bytes))
        ),
    ]
}

fn format_gpu_capacity(gpu: Option<GpuStatus>, dedicated: bool) -> String {
    let Some(status) = gpu else {
        return "-- / --".to_owned();
    };
    let (used, total) = if dedicated {
        (status.dedicated_usage_bytes, status.dedicated_budget_bytes)
    } else {
        (status.shared_usage_bytes, status.shared_budget_bytes)
    };
    if used == 0 && total == 0 {
        "-- / --".to_owned()
    } else if total == 0 {
        format!("{} / --", format_bytes(used, 1))
    } else {
        format!("{} / {}", format_bytes(used, 1), format_bytes(total, 1))
    }
}

fn storage_capacity(storage: Option<StorageStatus>) -> String {
    match storage.and_then(|status| status.used_bytes().map(|used| (used, status.total_bytes))) {
        Some((used, total)) => format!("{} / {}", format_bytes(used, 2), format_bytes(total, 2)),
        None => "-- / --".to_owned(),
    }
}

fn parse_tooltip_percent(line: Option<&str>) -> Option<f32> {
    line.and_then(|line| line.strip_prefix("CPU: "))
        .and_then(|value| value.trim_end_matches('%').parse().ok())
}

fn format_percent(value: Option<f32>) -> String {
    match value {
        Some(percent) => format!("{percent:.1}%"),
        None => "--.-%".to_owned(),
    }
}

fn format_bytes_or_unknown(bytes: Option<u64>) -> String {
    bytes.map_or_else(|| "--".to_owned(), |value| format_bytes(value, 1))
}

fn format_bytes(bytes: u64, decimals: usize) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let value = bytes as f64;
    if value >= TIB {
        format!("{:.decimals$} TB", value / TIB)
    } else if value >= GIB {
        format!("{:.decimals$} GB", value / GIB)
    } else if value >= MIB {
        format!("{:.decimals$} MB", value / MIB)
    } else {
        format!("{:.decimals$} KB", value / KIB)
    }
}

fn draw_text(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    mut rect: RECT,
    text: &str,
    extra_format: u32,
) {
    let wide = wide(text);
    let _ = unsafe {
        DrawTextW(
            hdc,
            wide.as_ptr(),
            (wide.len() - 1) as i32,
            &mut rect,
            DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS | extra_format,
        )
    };
}

/// Advance width of `text` in the selected font; 0 when GDI cannot measure.
fn text_width(hdc: windows_sys::Win32::Graphics::Gdi::HDC, text: &str) -> i32 {
    let wide = wide(text);
    let mut size = SIZE { cx: 0, cy: 0 };
    let measured =
        unsafe { GetTextExtentPoint32W(hdc, wide.as_ptr(), (wide.len() - 1) as i32, &mut size) };
    if measured == 0 {
        0
    } else {
        size.cx
    }
}

fn draw_separator(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    left: i32,
    right: i32,
    y: i32,
    color: COLORREF,
) {
    stroke_line(hdc, left, y, right, y, color, 1);
}

fn draw_progress_bar(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rect: RECT,
    percent: f32,
    palette: &Palette,
    dpi: i32,
) {
    let radius = px(3, dpi);
    fill_round_rect(hdc, rect, palette.track, radius);
    let width = (rect.right - rect.left).max(1);
    let filled = ((width as f32) * percent.clamp(0.0, 100.0) / 100.0).round() as i32;
    if filled <= 0 {
        return;
    }
    fill_round_rect(
        hdc,
        RECT {
            left: rect.left,
            top: rect.top,
            right: (rect.left + filled).max(rect.left + radius),
            bottom: rect.bottom,
        },
        palette.accent,
        radius,
    );
}

fn draw_area_sparkline(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rect: RECT,
    sparkline: Sparkline,
    palette: &Palette,
    dpi: i32,
) {
    let (values, len) = sparkline.copy_points();
    if len == 0 {
        stroke_line(
            hdc,
            rect.left,
            rect.bottom - 1,
            rect.right - 1,
            rect.bottom - 1,
            palette.separator,
            1,
        );
        return;
    }

    let width = (rect.right - rect.left).max(1);
    let height = (rect.bottom - rect.top).max(1);
    let last = (len - 1).max(1);
    let mut points = [POINT { x: 0, y: 0 }; SPARKLINE_CAPACITY + 3];
    for index in 0..len {
        let x = rect.left + (index as i32 * (width - 1)) / last as i32;
        let y = rect.bottom - 1 - (i32::from(values[index]) * (height - 1)) / 100;
        points[index] = POINT { x, y };
    }
    points[len] = POINT {
        x: points[len - 1].x,
        y: rect.bottom - 1,
    };
    points[len + 1] = POINT {
        x: points[0].x,
        y: rect.bottom - 1,
    };

    let fill = unsafe { CreateSolidBrush(palette.accent_fill) };
    let null_pen = unsafe { GetStockObject(NULL_PEN) };
    if !fill.is_null() {
        let previous_brush = unsafe { SelectObject(hdc, fill) };
        let previous_pen = unsafe { SelectObject(hdc, null_pen) };
        let _ = unsafe { Polygon(hdc, points.as_ptr(), (len + 2) as i32) };
        if !previous_brush.is_null() {
            let _ = unsafe { SelectObject(hdc, previous_brush) };
        }
        if !previous_pen.is_null() {
            let _ = unsafe { SelectObject(hdc, previous_pen) };
        }
        let _ = unsafe { DeleteObject(fill) };
    }

    let stroke = px(2, dpi).max(1);
    let pen = unsafe { CreatePen(PS_SOLID, stroke, palette.accent) };
    if pen.is_null() {
        return;
    }
    let previous = unsafe { SelectObject(hdc, pen) };
    let _ = unsafe { Polyline(hdc, points.as_ptr(), len as i32) };
    if !previous.is_null() {
        let _ = unsafe { SelectObject(hdc, previous) };
    }
    let _ = unsafe { DeleteObject(pen) };
}

fn draw_cpu_icon(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rect: RECT,
    color: COLORREF,
    dpi: i32,
) {
    let inset = px(3, dpi);
    let body = RECT {
        left: rect.left + inset,
        top: rect.top + inset,
        right: rect.right - inset,
        bottom: rect.bottom - inset,
    };
    stroke_round_rect(hdc, body, color, px(3, dpi), 1);
    let inner = RECT {
        left: body.left + px(3, dpi),
        top: body.top + px(3, dpi),
        right: body.right - px(3, dpi),
        bottom: body.bottom - px(3, dpi),
    };
    stroke_round_rect(hdc, inner, color, px(2, dpi), 1);
    let mid_y = (rect.top + rect.bottom) / 2;
    stroke_line(hdc, rect.left, mid_y, body.left, mid_y, color, 1);
    stroke_line(hdc, body.right, mid_y, rect.right, mid_y, color, 1);
}

fn draw_gpu_icon(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rect: RECT,
    color: COLORREF,
    dpi: i32,
) {
    let inset = px(3, dpi);
    let body = RECT {
        left: rect.left + inset,
        top: rect.top + inset + px(1, dpi),
        right: rect.right - inset,
        bottom: rect.bottom - inset - px(1, dpi),
    };
    stroke_round_rect(hdc, body, color, px(2, dpi), 1);
    let mid_x = (body.left + body.right) / 2;
    let mid_y = (body.top + body.bottom) / 2;
    stroke_line(
        hdc,
        body.left + px(3, dpi),
        mid_y,
        body.right - px(3, dpi),
        mid_y,
        color,
        1,
    );
    stroke_line(
        hdc,
        mid_x,
        body.top + px(2, dpi),
        mid_x,
        body.bottom - px(2, dpi),
        color,
        1,
    );
    stroke_line(hdc, rect.left, mid_y, body.left, mid_y, color, 1);
    stroke_line(hdc, body.right, mid_y, rect.right, mid_y, color, 1);
}

fn draw_memory_icon(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rect: RECT,
    color: COLORREF,
    dpi: i32,
) {
    let gap = px(2, dpi);
    let bar_w = ((rect.right - rect.left) - gap * 2) / 3;
    for index in 0..3 {
        let left = rect.left + index * (bar_w + gap);
        stroke_round_rect(
            hdc,
            RECT {
                left,
                top: rect.top + px(2, dpi),
                right: left + bar_w,
                bottom: rect.bottom - px(2, dpi),
            },
            color,
            px(2, dpi),
            1,
        );
    }
}

fn draw_storage_icon(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rect: RECT,
    color: COLORREF,
    dpi: i32,
) {
    let pad = px(2, dpi);
    let body = RECT {
        left: rect.left + pad,
        top: rect.top + pad + px(2, dpi),
        right: rect.right - pad,
        bottom: rect.bottom - pad,
    };
    stroke_round_rect(hdc, body, color, px(3, dpi), 1);
    let platter = RECT {
        left: body.left + px(3, dpi),
        top: body.top + px(3, dpi),
        right: body.right - px(3, dpi),
        bottom: body.bottom - px(5, dpi),
    };
    stroke_ellipse(hdc, platter, color);
}

fn fill_round_rect(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rect: RECT,
    color: COLORREF,
    radius: i32,
) {
    let brush = unsafe { CreateSolidBrush(color) };
    if brush.is_null() {
        return;
    }
    let previous_brush = unsafe { SelectObject(hdc, brush) };
    let previous_pen = unsafe { SelectObject(hdc, GetStockObject(NULL_PEN)) };
    let _ = unsafe {
        RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        )
    };
    if !previous_brush.is_null() {
        let _ = unsafe { SelectObject(hdc, previous_brush) };
    }
    if !previous_pen.is_null() {
        let _ = unsafe { SelectObject(hdc, previous_pen) };
    }
    let _ = unsafe { DeleteObject(brush) };
}

fn stroke_round_rect(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rect: RECT,
    color: COLORREF,
    radius: i32,
    width: i32,
) {
    let pen = unsafe { CreatePen(PS_SOLID, width, color) };
    if pen.is_null() {
        return;
    }
    let previous_pen = unsafe { SelectObject(hdc, pen) };
    let previous_brush = unsafe { SelectObject(hdc, GetStockObject(NULL_BRUSH)) };
    let _ = unsafe {
        RoundRect(
            hdc,
            rect.left,
            rect.top,
            rect.right,
            rect.bottom,
            radius,
            radius,
        )
    };
    if !previous_pen.is_null() {
        let _ = unsafe { SelectObject(hdc, previous_pen) };
    }
    if !previous_brush.is_null() {
        let _ = unsafe { SelectObject(hdc, previous_brush) };
    }
    let _ = unsafe { DeleteObject(pen) };
}

fn stroke_ellipse(hdc: windows_sys::Win32::Graphics::Gdi::HDC, rect: RECT, color: COLORREF) {
    let pen = unsafe { CreatePen(PS_SOLID, 1, color) };
    if pen.is_null() {
        return;
    }
    let previous_pen = unsafe { SelectObject(hdc, pen) };
    let previous_brush = unsafe { SelectObject(hdc, GetStockObject(NULL_BRUSH)) };
    let _ = unsafe { Ellipse(hdc, rect.left, rect.top, rect.right, rect.bottom) };
    if !previous_pen.is_null() {
        let _ = unsafe { SelectObject(hdc, previous_pen) };
    }
    if !previous_brush.is_null() {
        let _ = unsafe { SelectObject(hdc, previous_brush) };
    }
    let _ = unsafe { DeleteObject(pen) };
}

fn stroke_line(
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    color: COLORREF,
    width: i32,
) {
    let pen = unsafe { CreatePen(PS_SOLID, width, color) };
    if pen.is_null() {
        return;
    }
    let previous = unsafe { SelectObject(hdc, pen) };
    let _ = unsafe { MoveToEx(hdc, x1, y1, ptr::null_mut()) };
    let _ = unsafe { LineTo(hdc, x2, y2) };
    if !previous.is_null() {
        let _ = unsafe { SelectObject(hdc, previous) };
    }
    let _ = unsafe { DeleteObject(pen) };
}

#[must_use]
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn failed_window_region_transfer_releases_the_region() {
        // GDI caches deleted region handles, so GetObjectType is not a lifetime
        // oracle. Use process resource counts in an isolated test process.
        if std::env::var_os("RUN_DOG_REGION_TEST_CHILD").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "windows::flyout::tests::failed_window_region_transfer_releases_the_region",
                    "--nocapture",
                ])
                .env("RUN_DOG_REGION_TEST_CHILD", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        use windows_sys::Win32::{
            Graphics::Gdi::{CreateRoundRectRgn, DeleteObject},
            System::Threading::{GetCurrentProcess, GetGuiResources},
        };
        let warmup = unsafe { CreateRoundRectRgn(0, 0, 20, 20, 4, 4) };
        assert!(!warmup.is_null());
        assert_ne!(unsafe { DeleteObject(warmup) }, 0);
        let process = unsafe { GetCurrentProcess() };
        let before = unsafe { GetGuiResources(process, 0) };
        for _ in 0..64 {
            let region = unsafe { CreateRoundRectRgn(0, 0, 20, 20, 4, 4) };
            assert!(!region.is_null());
            super::set_owned_window_region(std::ptr::null_mut(), region);
        }
        assert_eq!(unsafe { GetGuiResources(process, 0) }, before);
    }

    #[test]
    fn successful_window_region_transfer_preserves_window_shape() {
        use windows_sys::Win32::{
            Graphics::Gdi::{CreateRectRgn, CreateRoundRectRgn, DeleteObject, GetWindowRgn},
            UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_POPUP},
        };
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                WS_POPUP,
                0,
                0,
                20,
                20,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!hwnd.is_null());
        let region = unsafe { CreateRoundRectRgn(0, 0, 20, 20, 4, 4) };
        assert!(!region.is_null());
        super::set_owned_window_region(hwnd, region);
        let copy = unsafe { CreateRectRgn(0, 0, 0, 0) };
        let shape = unsafe { GetWindowRgn(hwnd, copy) };
        unsafe {
            DeleteObject(copy);
            DestroyWindow(hwnd);
        }
        assert_ne!(shape, 0, "the window must retain the transferred region");
    }

    use super::{
        directory_bytes, extra_usage_block_units, format_bytes, format_gpu_capacity,
        format_limit_metric_label, format_month_usage, format_percent, format_provider_disk,
        format_reset_local, format_self_usage, format_today_usage, gpu_details, position_flyout,
        visible_usage_count, visible_usage_rows, window_size, PixelRect, CARD_GPU_BLOCK_HEIGHT,
        CARD_HEIGHT, CARD_USAGE_BLOCK_HEIGHT, CARD_WIDTH,
    };
    use crate::core::{
        format_banked_reset_label, format_fable_limit_label, CpuLoad, LimitWindow, ProcessStatus,
        ProviderUsage, UsageSnapshot,
    };

    #[test]
    fn provider_disk_counts_nested_files_and_reports_missing_root() {
        let root = std::env::temp_dir().join(format!("run-dog-disk-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("nested")).unwrap();
        std::fs::write(root.join("a"), [0_u8; 3]).unwrap();
        std::fs::write(root.join("nested").join("b"), [0_u8; 5]).unwrap();
        assert_eq!(directory_bytes(&root), Some(8));
        assert_eq!(directory_bytes(&root.join("missing")), None);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            format_provider_disk(Some(1024), false),
            "Local files: 1.0 KB"
        );
        assert_eq!(format_provider_disk(None, true), "Local files: Scanning...");
    }

    #[test]
    fn component_finished_disk_scan_never_reopens_a_hidden_card() {
        use super::HoverFlyout;
        use std::{sync::mpsc, time::Instant};

        fn finish_scan(flyout: &mut HoverFlyout, bytes: u64) {
            let (sender, receiver) = mpsc::channel();
            sender.send([Some(bytes), None]).unwrap();
            flyout.disk_scan = Some(receiver);
            flyout.poll_disk_scan();
        }

        let mut flyout = HoverFlyout::new();
        // A fresh timestamp keeps the test from scanning the real home folders.
        flyout.disk_scanned_at = Some(Instant::now());
        flyout.show_near_icon(std::ptr::null_mut());
        assert!(flyout.is_visible(), "a hover shows the card");
        assert!(flyout.is_window(flyout.hwnd));
        assert!(!flyout.is_window(std::ptr::null_mut()));

        finish_scan(&mut flyout, 1);
        assert!(flyout.is_visible(), "a scan leaves an open card open");

        flyout.hide_unless_pinned();
        finish_scan(&mut flyout, 2);
        assert!(!flyout.is_visible(), "a scan must not reopen a hidden card");
        assert_eq!(flyout.disk_bytes, [Some(2), None]);

        flyout.show_near_icon(std::ptr::null_mut());
        assert!(flyout.is_visible(), "the next hover shows the card again");
    }

    #[test]
    fn component_unless_vanished_separates_pending_deletes_from_real_errors() {
        use super::unless_vanished;
        use std::{
            cell::Cell,
            io::{Error, ErrorKind},
        };

        let calls = Cell::new(0);
        let answer = |results: &[Result<u8, ErrorKind>]| {
            calls.set(0);
            unless_vanished(|| {
                let index = calls.replace(calls.get() + 1);
                results[index.min(results.len() - 1)].map_err(Error::from)
            })
            .map_err(|error| error.kind())
        };

        assert_eq!(answer(&[Ok(7)]), Ok(Some(7)));
        assert_eq!(answer(&[Err(ErrorKind::NotFound)]), Ok(None));
        let denied = Err(ErrorKind::PermissionDenied);
        assert_eq!(answer(&[denied, Err(ErrorKind::NotFound)]), Ok(None));
        assert_eq!(answer(&[denied, Ok(7)]), Ok(Some(7)));
        // An unreadable path stays an error after a bounded number of reads.
        assert_eq!(answer(&[denied]), Err(ErrorKind::PermissionDenied));
        assert_eq!(calls.get(), 6);
        assert_eq!(
            answer(&[Err(ErrorKind::InvalidData)]),
            Err(ErrorKind::InvalidData)
        );
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn component_disk_total_survives_files_deleted_during_the_scan() {
        use std::sync::atomic::{AtomicBool, Ordering};

        const KEPT: u64 = 300;
        const CHURNED: u64 = 20;
        let root = std::env::temp_dir().join(format!("run-dog-churn-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        for index in 0..KEPT {
            std::fs::write(root.join(format!("keep-{index}")), b"x").unwrap();
        }
        let stop = AtomicBool::new(false);
        let totals = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    for index in 0..CHURNED {
                        let nested = root.join(format!("zz-{index}"));
                        let _ = std::fs::create_dir(&nested);
                        let _ = std::fs::write(nested.join("file"), b"x");
                        let _ = std::fs::write(root.join(format!("zz-file-{index}")), b"x");
                    }
                    for index in 0..CHURNED {
                        let _ = std::fs::remove_dir_all(root.join(format!("zz-{index}")));
                        let _ = std::fs::remove_file(root.join(format!("zz-file-{index}")));
                    }
                }
            });
            let totals: Vec<_> = (0..40).map(|_| super::directory_bytes(&root)).collect();
            stop.store(true, Ordering::Relaxed);
            totals
        });
        let _ = std::fs::remove_dir_all(&root);

        for total in totals {
            let total = total.expect("a vanished entry must not discard the total");
            assert!((KEPT..=KEPT + CHURNED * 2).contains(&total), "{total}");
        }
    }

    #[test]
    fn component_flyout_formatters_cover_unknown_and_scaled_values() {
        assert_eq!(format_percent(None), "--.-%");
        assert_eq!(format_percent(Some(12.34)), "12.3%");
        assert_eq!(format_bytes(1536, 1), "1.5 KB");
        assert_eq!(format_bytes(3_221_225_472, 2), "3.00 GB");
        assert_eq!(format_gpu_capacity(None, true), "-- / --");
        assert_eq!(
            format_gpu_capacity(
                Some(crate::core::GpuStatus::new(
                    8 << 30,
                    2 << 30,
                    16 << 30,
                    1 << 30
                )),
                true
            ),
            "2.0 GB / 8.0 GB"
        );
        assert_eq!(
            format_gpu_capacity(
                Some(crate::core::GpuStatus::new(0, 0, 16 << 30, 4 << 30)),
                true
            ),
            "-- / --"
        );
        assert_eq!(
            format_gpu_capacity(
                Some(crate::core::GpuStatus::new(0, 0, 16 << 30, 4 << 30)),
                false
            ),
            "4.0 GB / 16.0 GB"
        );
        assert_eq!(
            format_gpu_capacity(
                Some(crate::core::GpuStatus::new(0, 0, 0, 834_043_904)),
                false
            ),
            "795.4 MB / --"
        );
        assert_eq!(
            gpu_details(Some(crate::core::GpuStatus::new(
                8 << 30,
                2 << 30,
                16 << 30,
                1 << 30
            ))),
            [
                "Dedicated: 2.0 GB / 8.0 GB".to_owned(),
                "Shared: 1.0 GB / 16.0 GB".to_owned(),
                "Available: 6.0 GB".to_owned(),
            ]
        );
        assert_eq!(format_self_usage(None), "--.-% · --");
        assert_eq!(
            format_self_usage(Some(ProcessStatus::new(5 * 1024 * 1024, None))),
            "--.-% · 5.0 MB"
        );
        assert_eq!(
            format_self_usage(Some(ProcessStatus::new(
                5 * 1024 * 1024,
                Some(CpuLoad::percent(0.4))
            ))),
            "0.4% · 5.0 MB"
        );
        assert_eq!(
            format_month_usage(
                ProviderUsage {
                    month_cents: 125,
                    ..ProviderUsage::default()
                },
                false,
            ),
            "Month $1.25"
        );
        assert_eq!(
            format_month_usage(
                ProviderUsage {
                    month_cents: 125,
                    month_input_tokens: 1_500_000,
                    month_output_tokens: 2_500,
                    ..ProviderUsage::default()
                },
                false,
            ),
            "Month $1.25 (1.5M / 2.5K)"
        );
        assert_eq!(
            format_month_usage(ProviderUsage::default(), true),
            "Month: Scanning..."
        );
        assert_eq!(
            format_today_usage(ProviderUsage {
                today_cents: 125,
                month_cents: 400,
                ..ProviderUsage::default()
            }),
            "Today $1.25"
        );
        assert_eq!(
            format_today_usage(ProviderUsage {
                month_cents: 400,
                ..ProviderUsage::default()
            }),
            "Today $0.00"
        );
        let mut plan_only = ProviderUsage::default();
        plan_only.set_chatgpt_plan("pro");
        assert_eq!(format_today_usage(plan_only), "Today —");
        assert_eq!(
            format_today_usage(ProviderUsage {
                month_input_tokens: 80,
                month_output_tokens: 5,
                ..ProviderUsage::default()
            }),
            "Today —"
        );
    }

    #[test]
    fn component_limit_reset_uses_local_civil_time() {
        // 2026-08-18T00:00:00Z weekly, and 2026-08-16T07:39:00Z 5-hour.
        const WEEKLY_UTC_MIDNIGHT_MS: u64 = 1_787_011_200_000;
        const SESSION_UTC_MS: u64 = 1_786_865_940_000;
        let weekly = LimitWindow {
            used_tenths: 130,
            resets_at_ms: WEEKLY_UTC_MIDNIGHT_MS,
            window_minutes: 10_080,
        };
        let session = LimitWindow {
            used_tenths: 284,
            resets_at_ms: SESSION_UTC_MS,
            window_minutes: 300,
        };
        let unknown = LimitWindow {
            used_tenths: 50,
            resets_at_ms: 0,
            window_minutes: 10_080,
        };

        assert_eq!(format_reset_local(weekly, -540), "08-18 09:00");
        assert_eq!(format_reset_local(weekly, 0), "08-18 00:00");
        assert_eq!(format_reset_local(weekly, 480), "08-17 16:00");
        assert_eq!(format_reset_local(session, -540), "16:39");
        assert_eq!(format_reset_local(unknown, -540), "");
        assert_eq!(
            format_limit_metric_label("5h", Some(session), SESSION_UTC_MS - 1, -540),
            "5h: 28%  16:39"
        );
        assert_eq!(
            format_limit_metric_label("5h", Some(session), SESSION_UTC_MS, -540),
            "5h: —"
        );
        assert_eq!(
            format_limit_metric_label("7d", Some(weekly), WEEKLY_UTC_MIDNIGHT_MS, -540),
            "7d: —"
        );
        assert_eq!(
            format_limit_metric_label("7d", Some(unknown), 1, -540),
            "7d: —"
        );
        assert_ne!(
            format_limit_metric_label("5h", Some(session), SESSION_UTC_MS, -540),
            "5h: 0%"
        );
    }

    #[test]
    fn component_flyout_hides_providers_without_month_activity() {
        assert_eq!(visible_usage_count(UsageSnapshot::default()), 0);
        assert_eq!(
            window_size(96, Some(UsageSnapshot::default()), false),
            (CARD_WIDTH, CARD_HEIGHT)
        );
        assert_eq!(
            window_size(96, Some(UsageSnapshot::default()), true),
            (CARD_WIDTH, CARD_HEIGHT + CARD_GPU_BLOCK_HEIGHT)
        );

        let usage = UsageSnapshot {
            codex: ProviderUsage {
                month_cents: 125,
                ..ProviderUsage::default()
            },
            ..UsageSnapshot::default()
        };
        assert_eq!(visible_usage_count(usage), 1);
        assert_eq!(
            window_size(96, Some(usage), false),
            (CARD_WIDTH, CARD_HEIGHT + CARD_USAGE_BLOCK_HEIGHT)
        );

        let usage = UsageSnapshot {
            claude: ProviderUsage {
                today_cents: 1,
                ..ProviderUsage::default()
            },
            codex: ProviderUsage {
                month_cents: 125,
                ..ProviderUsage::default()
            },
            ..UsageSnapshot::default()
        };
        assert_eq!(visible_usage_count(usage), 2);
        assert_eq!(
            window_size(96, Some(usage), false),
            (CARD_WIDTH, CARD_HEIGHT + CARD_USAGE_BLOCK_HEIGHT * 2)
        );
    }

    #[test]
    fn component_flyout_hides_signed_in_but_unused_provider() {
        // #112: Claude-only use with a ChatGPT login and a `~/.codex` folder.
        let mut chatgpt = ProviderUsage::default();
        chatgpt.set_chatgpt_plan("pro");
        let mut claude = ProviderUsage {
            today_cents: 12,
            month_cents: 340,
            ..ProviderUsage::default()
        };
        claude.set_plan("team");
        let usage = UsageSnapshot {
            claude,
            codex: chatgpt,
            ..UsageSnapshot::default()
        };
        let rows = visible_usage_rows(usage);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Claude");
        assert_eq!(
            window_size(96, Some(usage), false),
            (CARD_WIDTH, CARD_HEIGHT + CARD_USAGE_BLOCK_HEIGHT)
        );

        // The month scan keeps both cards so an active one cannot vanish mid-scan.
        let scanning = UsageSnapshot {
            month_scan_in_progress: true,
            ..usage
        };
        assert_eq!(visible_usage_rows(scanning).len(), 2);

        // A hidden card's Fable / Banked Reset rows add no height.
        let hidden_extras = UsageSnapshot {
            claude: ProviderUsage {
                fable: Some(LimitWindow {
                    used_tenths: 0,
                    resets_at_ms: u64::MAX,
                    window_minutes: 10_080,
                }),
                ..ProviderUsage::default()
            },
            codex: ProviderUsage {
                banked_reset_available: Some(2),
                ..chatgpt
            },
            ..UsageSnapshot::default()
        };
        assert_eq!(visible_usage_count(hidden_extras), 0);
        assert_eq!(
            window_size(96, Some(hidden_extras), false),
            (CARD_WIDTH, CARD_HEIGHT)
        );
    }

    #[test]
    fn component_flyout_shows_codex_only_when_chatgpt_limits_are_used() {
        let mut plan_only = ProviderUsage::default();
        plan_only.set_chatgpt_plan("pro");
        let usage = UsageSnapshot {
            codex: plan_only,
            ..UsageSnapshot::default()
        };
        assert!(!usage.codex.has_month_activity());
        assert_eq!(usage.codex.plan_label().as_deref(), Some("ChatGPT Pro 200"));
        assert_eq!(
            crate::core::format_usage_heading("Codex", usage.codex.plan_label().as_deref()),
            "ChatGPT Pro 200"
        );
        assert_eq!(visible_usage_count(usage), 0);
        assert_eq!(
            window_size(96, Some(usage), false),
            (CARD_WIDTH, CARD_HEIGHT)
        );

        let expired = UsageSnapshot {
            codex: ProviderUsage {
                primary: Some(LimitWindow {
                    used_tenths: 30,
                    resets_at_ms: 1,
                    window_minutes: 300,
                }),
                ..ProviderUsage::default()
            },
            ..UsageSnapshot::default()
        };
        assert_eq!(visible_usage_count(expired), 0);

        let unknown = UsageSnapshot {
            codex: ProviderUsage {
                primary: Some(LimitWindow {
                    used_tenths: 30,
                    resets_at_ms: 0,
                    window_minutes: 300,
                }),
                secondary: Some(LimitWindow {
                    used_tenths: 200,
                    resets_at_ms: 0,
                    window_minutes: 10_080,
                }),
                ..ProviderUsage::default()
            },
            ..UsageSnapshot::default()
        };
        assert_eq!(visible_usage_count(unknown), 0);

        let live = UsageSnapshot {
            codex: ProviderUsage {
                secondary: Some(LimitWindow {
                    used_tenths: 200,
                    resets_at_ms: u64::MAX,
                    window_minutes: 10_080,
                }),
                ..ProviderUsage::default()
            },
            ..UsageSnapshot::default()
        };
        assert!(!live.codex.has_month_activity());
        assert_eq!(visible_usage_count(live), 1);

        let mut claude_plan = ProviderUsage::default();
        claude_plan.set_plan("default_claude_max_20x");
        let claude_only = UsageSnapshot {
            claude: claude_plan,
            ..UsageSnapshot::default()
        };
        assert_eq!(visible_usage_count(claude_only), 0);
    }

    #[test]
    fn component_flyout_grows_for_fable_and_banked_reset_rows() {
        let usage = UsageSnapshot {
            claude: ProviderUsage {
                today_cents: 1,
                fable: Some(LimitWindow {
                    used_tenths: 410,
                    resets_at_ms: 1_787_011_200_000,
                    window_minutes: 10_080,
                }),
                ..ProviderUsage::default()
            },
            codex: ProviderUsage {
                month_cents: 125,
                banked_reset_available: Some(2),
                ..ProviderUsage::default()
            },
            ..UsageSnapshot::default()
        };
        assert_eq!(extra_usage_block_units(usage.claude), 24);
        assert_eq!(extra_usage_block_units(usage.codex), 15);
        assert_eq!(
            window_size(96, Some(usage), false),
            (
                CARD_WIDTH,
                CARD_HEIGHT + CARD_USAGE_BLOCK_HEIGHT * 2 + 24 + 15
            )
        );
        assert_eq!(
            format_fable_limit_label(usage.claude.fable.unwrap(), 1_787_011_200_000),
            "Fable: —"
        );
        assert_eq!(
            format_fable_limit_label(usage.claude.fable.unwrap(), 1_787_011_199_999),
            "Fable: 41%"
        );
        assert_eq!(
            format_banked_reset_label(usage.codex.banked_reset_available).as_deref(),
            Some("Banked Reset: 2")
        );
        assert_eq!(format_banked_reset_label(None), None);
    }

    #[test]
    fn component_flyout_stays_on_owning_monitor_work_area() {
        let size = (320, 400);
        let icon = PixelRect {
            left: -1_820,
            top: 1_020,
            right: -1_780,
            bottom: 1_060,
        };
        let left_of_primary = PixelRect {
            left: -1_920,
            top: 0,
            right: 0,
            bottom: 1_080,
        };
        let (x, y) = position_flyout((-1_800, 1_020), Some(icon), size, left_of_primary);
        assert!(x < 0, "primary SM_CXSCREEN clamp would force x=8, got {x}");
        assert!(x >= left_of_primary.left);
        assert!(x + size.0 <= left_of_primary.right);
        assert!(y >= left_of_primary.top);
        assert!(y + size.1 <= left_of_primary.bottom);

        let above_primary = PixelRect {
            left: 0,
            top: -1_080,
            right: 1_920,
            bottom: 0,
        };
        let (x, y) = position_flyout((200, -60), None, size, above_primary);
        assert!(y < 0, "primary SM_CYSCREEN clamp would force y=0, got {y}");
        assert!(x >= above_primary.left);
        assert!(y + size.1 <= above_primary.bottom);

        let taskbar_bottom = PixelRect {
            left: 0,
            top: 0,
            right: 1_920,
            bottom: 1_040,
        };
        let (_, y) = position_flyout((1_800, 1_040), None, size, taskbar_bottom);
        assert!(y + size.1 <= taskbar_bottom.bottom);

        let taskbar_left = PixelRect {
            left: 72,
            top: 0,
            right: 1_920,
            bottom: 1_080,
        };
        let (x, _) = position_flyout((80, 1_040), None, size, taskbar_left);
        assert!(x >= taskbar_left.left + 8);

        let usage = UsageSnapshot {
            claude: ProviderUsage {
                today_cents: 1,
                fable: Some(LimitWindow {
                    used_tenths: 410,
                    resets_at_ms: 1_787_011_200_000,
                    window_minutes: 10_080,
                }),
                ..ProviderUsage::default()
            },
            codex: ProviderUsage {
                month_cents: 125,
                banked_reset_available: Some(2),
                ..ProviderUsage::default()
            },
            ..UsageSnapshot::default()
        };
        let tall = window_size(96, Some(usage), false);
        assert_eq!(
            tall,
            (
                CARD_WIDTH,
                CARD_HEIGHT + CARD_USAGE_BLOCK_HEIGHT * 2 + 24 + 15
            )
        );
        let short_work = PixelRect {
            left: 0,
            top: 0,
            right: 800,
            bottom: tall.1 - 40,
        };
        let (x, y) = position_flyout((400, short_work.bottom), None, tall, short_work);
        assert_eq!(y, short_work.top);
        assert!(x >= short_work.left);
        assert!(x + tall.0 <= short_work.right);
    }
}
