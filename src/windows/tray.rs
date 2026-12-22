use std::{
    mem::size_of,
    ptr,
    time::{Duration, Instant},
};

use windows_sys::Win32::{
    Foundation::{HWND, POINT, RECT},
    System::Threading::GetCurrentThreadId,
    UI::{
        Shell::{
            Shell_NotifyIconGetRect, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP,
            NIIF_INFO, NIIF_NOSOUND, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
            NIN_POPUPCLOSE, NIN_POPUPOPEN, NIN_SELECT, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER,
            NOTIFYICON_VERSION_4,
        },
        WindowsAndMessaging::{
            AppendMenuW, CreatePopupMenu, DestroyMenu, FindWindowW, GetCursorInfo, GetCursorPos,
            GetGUIThreadInfo, GetWindowThreadProcessId, KillTimer, PostMessageW,
            SetForegroundWindow, SetTimer, TrackPopupMenu, WindowFromPoint, CURSORINFO,
            CURSOR_SHOWING, GUITHREADINFO, GUI_INMENUMODE, GUI_POPUPMENUMODE, HICON, HMENU,
            MF_CHECKED, MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED,
            TPM_RIGHTBUTTON, WM_CONTEXTMENU, WM_MOUSEMOVE, WM_NULL,
        },
    },
};

use crate::{
    application::{Effect, Event, TimerKind, TrayIcon},
    core::{format_tray_glyph, FpsLimit, ThemePreference, TrayDisplayMode},
};

use super::{
    flyout::HoverFlyout,
    icons::{GeneratedIcon, IconFrames},
    update::UpdateMenuState,
};

pub use super::messages::TRAY_CALLBACK_MESSAGE;

// windows-sys 0.61 does not expose this Shell notification constant.
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
/// One-shot retries while Explorer populates `NotifyIconSettings`.
pub const PROMOTE_TIMER_ID: usize = 3;
const PROMOTE_RETRY_MS: u32 = 500;
const PROMOTE_MAX_ATTEMPTS: u8 = 10;
pub const HOVER_TIMER_ID: usize = 5;
const HOVER_POLL_MS: u32 = 100;
const HOVER_DELAY_MS: u128 = 400;

#[derive(Debug, PartialEq)]
enum HoverAction {
    Stop,
    Wait,
    Show,
}

fn hover_action(inside: bool, pinned: bool, visible: bool, elapsed_ms: u128) -> HoverAction {
    if !inside || pinned {
        HoverAction::Stop
    } else if visible || elapsed_ms < HOVER_DELAY_MS {
        HoverAction::Wait
    } else {
        HoverAction::Show
    }
}

fn point_in_rect(point: POINT, rect: RECT) -> bool {
    point.x >= rect.left && point.x < rect.right && point.y >= rect.top && point.y < rect.bottom
}

fn window_process(window: HWND) -> Option<u32> {
    let mut process = 0;
    let thread = unsafe { GetWindowThreadProcessId(window, &mut process) };
    (thread != 0).then_some(process)
}

/// False while the cursor is hidden, or suppressed by touch or pen input.
fn mouse_cursor_is_shown() -> bool {
    let mut cursor = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetCursorInfo(&mut cursor) != 0 && cursor.flags == CURSOR_SHOWING }
}

/// True inside `TrackPopupMenu`, which keeps dispatching tray callbacks.
fn own_menu_is_open() -> bool {
    let mut thread = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    let known = unsafe { GetGUIThreadInfo(GetCurrentThreadId(), &mut thread) } != 0;
    known && thread.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE) != 0
}

pub const COMMAND_THEME_SYSTEM: u32 = 1_001;
pub const COMMAND_THEME_LIGHT: u32 = 1_002;
pub const COMMAND_THEME_DARK: u32 = 1_003;
pub const COMMAND_FPS_10: u32 = 1_010;
pub const COMMAND_FPS_20: u32 = 1_011;
pub const COMMAND_FPS_30: u32 = 1_012;
pub const COMMAND_FPS_40: u32 = 1_013;
pub const COMMAND_DISPLAY_DOG: u32 = 1_050;
pub const COMMAND_DISPLAY_CPU: u32 = 1_051;
pub const COMMAND_DISPLAY_MEMORY: u32 = 1_052;
pub const COMMAND_DISPLAY_GPU: u32 = 1_053;
pub const COMMAND_DISPLAY_CLAUDE_5H: u32 = 1_054;
pub const COMMAND_DISPLAY_CLAUDE_WEEK: u32 = 1_055;
pub const COMMAND_DISPLAY_FABLE_WEEK: u32 = 1_056;
pub const COMMAND_DISPLAY_CODEX_5H: u32 = 1_057;
pub const COMMAND_DISPLAY_CODEX_WEEK: u32 = 1_058;
pub const COMMAND_TOGGLE_STARTUP: u32 = 1_020;
pub const COMMAND_TOGGLE_PINNED_FLYOUT: u32 = 1_021;
pub const COMMAND_TOGGLE_AUTO_UPDATE: u32 = 1_022;
pub const COMMAND_CHECK_FOR_UPDATES: u32 = 1_030;
pub const COMMAND_INSTALL_UPDATE: u32 = 1_031;
pub const COMMAND_RESCAN_MONTH_USAGE: u32 = 1_032;
pub const COMMAND_ABOUT: u32 = 1_040;
pub const COMMAND_EXIT: u32 = 1_099;

/// Converts a menu command to a pure application event.
#[must_use]
pub const fn event_for_command(command: u32) -> Option<Event> {
    match command {
        COMMAND_THEME_SYSTEM => Some(Event::SelectTheme(ThemePreference::System)),
        COMMAND_THEME_LIGHT => Some(Event::SelectTheme(ThemePreference::Light)),
        COMMAND_THEME_DARK => Some(Event::SelectTheme(ThemePreference::Dark)),
        COMMAND_FPS_10 => Some(Event::SelectFpsLimit(FpsLimit::Fps10)),
        COMMAND_FPS_20 => Some(Event::SelectFpsLimit(FpsLimit::Fps20)),
        COMMAND_FPS_30 => Some(Event::SelectFpsLimit(FpsLimit::Fps30)),
        COMMAND_FPS_40 => Some(Event::SelectFpsLimit(FpsLimit::Fps40)),
        COMMAND_DISPLAY_DOG => Some(Event::SelectDisplayMode(TrayDisplayMode::Dog)),
        COMMAND_DISPLAY_CPU => Some(Event::SelectDisplayMode(TrayDisplayMode::Cpu)),
        COMMAND_DISPLAY_MEMORY => Some(Event::SelectDisplayMode(TrayDisplayMode::Memory)),
        COMMAND_DISPLAY_GPU => Some(Event::SelectDisplayMode(TrayDisplayMode::Gpu)),
        COMMAND_DISPLAY_CLAUDE_5H => Some(Event::SelectDisplayMode(TrayDisplayMode::Claude5h)),
        COMMAND_DISPLAY_CLAUDE_WEEK => Some(Event::SelectDisplayMode(TrayDisplayMode::ClaudeWeek)),
        COMMAND_DISPLAY_FABLE_WEEK => Some(Event::SelectDisplayMode(TrayDisplayMode::FableWeek)),
        COMMAND_DISPLAY_CODEX_5H => Some(Event::SelectDisplayMode(TrayDisplayMode::Codex5h)),
        COMMAND_DISPLAY_CODEX_WEEK => Some(Event::SelectDisplayMode(TrayDisplayMode::CodexWeek)),
        COMMAND_TOGGLE_STARTUP => Some(Event::ToggleStartup),
        COMMAND_TOGGLE_AUTO_UPDATE => Some(Event::ToggleAutoUpdate),
        COMMAND_EXIT => Some(Event::ExitRequested),
        _ => None,
    }
}

/// Shell tray and small context-menu adapter. It owns long-lived HICON handles
/// and otherwise retains only scalar menu state.
pub struct TrayAdapter {
    hwnd: HWND,
    icons: IconFrames,
    theme: ThemePreference,
    fps_limit: FpsLimit,
    display_mode: TrayDisplayMode,
    startup_enabled: bool,
    auto_update_enabled: bool,
    flyout_pinned: bool,
    registration: IconRegistration,
    promote_attempts: u8,
    hover_started: Option<Instant>,
    flyout: HoverFlyout,
    last_icon: Option<TrayIcon>,
    text_icon: Option<GeneratedIcon>,
    text_key: Option<(crate::core::ResolvedTheme, String)>,
}

impl TrayAdapter {
    #[must_use]
    pub fn new(
        icons: IconFrames,
        theme: ThemePreference,
        fps_limit: FpsLimit,
        startup: bool,
        auto_update: bool,
        display_mode: TrayDisplayMode,
    ) -> Self {
        Self {
            hwnd: ptr::null_mut(),
            icons,
            theme,
            fps_limit,
            display_mode,
            startup_enabled: startup,
            auto_update_enabled: auto_update,
            flyout_pinned: super::registry::load_pinned_flyout(),
            registration: IconRegistration::new(),
            hover_started: None,
            promote_attempts: 0,
            flyout: HoverFlyout::new(),
            last_icon: None,
            text_icon: None,
            text_key: None,
        }
    }

    pub fn set_window(&mut self, hwnd: HWND) {
        self.hwnd = hwnd;
    }

    pub fn apply(&mut self, effect: &Effect) {
        match effect {
            Effect::AddTray(icon) => {
                self.add(icon);
                self.begin_promote();
                if self.flyout_pinned {
                    self.show_pinned_flyout();
                }
            }
            Effect::ModifyTray(icon) => self.modify(icon),
            Effect::RemoveTray => {
                self.stop_promote();
                self.stop_hover_timer();
                self.flyout.destroy();
                self.last_icon = None;
                self.text_icon = None;
                self.text_key = None;
                self.remove();
            }
            Effect::SetThemeMenu(theme) => self.theme = *theme,
            Effect::SetFpsMenu(limit) => self.fps_limit = *limit,
            Effect::SetDisplayMenu(mode) => self.display_mode = *mode,
            Effect::SetStartupMenu(enabled) => self.startup_enabled = *enabled,
            Effect::NotifyStartupChanged(enabled) => {
                let text = super::i18n::current().menu();
                self.show_balloon(
                    "RunDog",
                    if *enabled {
                        text.balloon_startup_on
                    } else {
                        text.balloon_startup_off
                    },
                );
            }
            Effect::SetAutoUpdateMenu(enabled) => self.auto_update_enabled = *enabled,
            Effect::NotifyAutoUpdateChanged(enabled) => {
                let text = super::i18n::current().menu();
                self.show_balloon(
                    "RunDog",
                    if *enabled {
                        text.balloon_auto_update_on
                    } else {
                        text.balloon_auto_update_off
                    },
                );
            }
            Effect::SetTimer { .. }
            | Effect::KillTimer(TimerKind::CpuSampling | TimerKind::Animation)
            | Effect::SaveSettings(_)
            | Effect::CommitSettings { .. }
            | Effect::CancelCommit { .. }
            | Effect::CheckForUpdates
            | Effect::LaunchTaskManager
            | Effect::Quit => {}
        }
    }

    /// Opens the right-click menu. Menu handles exist only for this invocation.
    pub fn show_menu(&mut self, update_state: &UpdateMenuState) {
        self.stop_hover_timer();
        let restore_pinned = self.flyout_pinned;
        self.flyout.hide();
        super::process::trim_working_set();
        let root = unsafe { CreatePopupMenu() };
        let display_menu = unsafe { CreatePopupMenu() };
        let theme_menu = unsafe { CreatePopupMenu() };
        let speed_menu = unsafe { CreatePopupMenu() };
        if root.is_null() || display_menu.is_null() || theme_menu.is_null() || speed_menu.is_null()
        {
            if !root.is_null() {
                let _ = unsafe { DestroyMenu(root) };
            }
            if !display_menu.is_null() {
                let _ = unsafe { DestroyMenu(display_menu) };
            }
            if !theme_menu.is_null() {
                let _ = unsafe { DestroyMenu(theme_menu) };
            }
            if !speed_menu.is_null() {
                let _ = unsafe { DestroyMenu(speed_menu) };
            }
            return;
        }

        let text = super::i18n::current().menu();
        append_checked(
            display_menu,
            COMMAND_DISPLAY_DOG,
            text.display_dog,
            self.display_mode == TrayDisplayMode::Dog,
        );
        append_checked(
            display_menu,
            COMMAND_DISPLAY_CPU,
            text.display_cpu,
            self.display_mode == TrayDisplayMode::Cpu,
        );
        append_checked(
            display_menu,
            COMMAND_DISPLAY_MEMORY,
            text.display_memory,
            self.display_mode == TrayDisplayMode::Memory,
        );
        append_checked(
            display_menu,
            COMMAND_DISPLAY_GPU,
            text.display_gpu,
            self.display_mode == TrayDisplayMode::Gpu,
        );
        append_checked(
            display_menu,
            COMMAND_DISPLAY_CLAUDE_5H,
            text.display_claude_5h,
            self.display_mode == TrayDisplayMode::Claude5h,
        );
        append_checked(
            display_menu,
            COMMAND_DISPLAY_CLAUDE_WEEK,
            text.display_claude_week,
            self.display_mode == TrayDisplayMode::ClaudeWeek,
        );
        append_checked(
            display_menu,
            COMMAND_DISPLAY_FABLE_WEEK,
            text.display_fable_week,
            self.display_mode == TrayDisplayMode::FableWeek,
        );
        append_checked(
            display_menu,
            COMMAND_DISPLAY_CODEX_5H,
            text.display_codex_5h,
            self.display_mode == TrayDisplayMode::Codex5h,
        );
        append_checked(
            display_menu,
            COMMAND_DISPLAY_CODEX_WEEK,
            text.display_codex_week,
            self.display_mode == TrayDisplayMode::CodexWeek,
        );
        append_checked(
            theme_menu,
            COMMAND_THEME_SYSTEM,
            text.theme_system,
            self.theme == ThemePreference::System,
        );
        append_checked(
            theme_menu,
            COMMAND_THEME_LIGHT,
            text.theme_light,
            self.theme == ThemePreference::Light,
        );
        append_checked(
            theme_menu,
            COMMAND_THEME_DARK,
            text.theme_dark,
            self.theme == ThemePreference::Dark,
        );
        append_checked(
            speed_menu,
            COMMAND_FPS_10,
            text.fps_10,
            self.fps_limit == FpsLimit::Fps10,
        );
        append_checked(
            speed_menu,
            COMMAND_FPS_20,
            text.fps_20,
            self.fps_limit == FpsLimit::Fps20,
        );
        append_checked(
            speed_menu,
            COMMAND_FPS_30,
            text.fps_30,
            self.fps_limit == FpsLimit::Fps30,
        );
        append_checked(
            speed_menu,
            COMMAND_FPS_40,
            text.fps_40,
            self.fps_limit == FpsLimit::Fps40,
        );

        append_submenu(root, display_menu, text.display);
        append_submenu(root, theme_menu, text.theme);
        append_submenu(root, speed_menu, text.animation_speed);
        let _ = unsafe { AppendMenuW(root, MF_SEPARATOR, 0, ptr::null()) };
        append_checked(
            root,
            COMMAND_TOGGLE_STARTUP,
            text.startup(self.startup_enabled),
            self.startup_enabled,
        );
        append_checked(
            root,
            COMMAND_TOGGLE_AUTO_UPDATE,
            text.auto_update(self.auto_update_enabled),
            self.auto_update_enabled,
        );
        append_checked(
            root,
            COMMAND_TOGGLE_PINNED_FLYOUT,
            text.pinned_flyout(self.flyout_pinned),
            self.flyout_pinned,
        );
        let _ = unsafe { AppendMenuW(root, MF_SEPARATOR, 0, ptr::null()) };
        append_action(root, COMMAND_RESCAN_MONTH_USAGE, text.rescan_month);
        append_update_menu(root, update_state, text);
        let _ = unsafe { AppendMenuW(root, MF_SEPARATOR, 0, ptr::null()) };
        append_action(root, COMMAND_ABOUT, text.about);
        append_checked(root, COMMAND_EXIT, text.exit, false);

        let mut point = POINT::default();
        if unsafe { GetCursorPos(&mut point) } != 0 {
            let _ = unsafe { SetForegroundWindow(self.hwnd) };
            let _ = unsafe {
                TrackPopupMenu(
                    root,
                    TPM_RIGHTBUTTON,
                    point.x,
                    point.y,
                    0,
                    self.hwnd,
                    ptr::null(),
                )
            };
            // Shell tray menus need a follow-up message after `TrackPopupMenu`.
            // Without it Windows can immediately dismiss the popup or keep focus
            // on the notification area instead of the menu owner.
            let _ = unsafe { PostMessageW(self.hwnd, WM_NULL, 0, 0) };
        }
        // Destroying the root also destroys its attached submenus.
        let _ = unsafe { DestroyMenu(root) };
        if restore_pinned {
            self.show_pinned_flyout();
        }
    }

    #[must_use]
    pub const fn is_context_menu_notification(notification: u32) -> bool {
        // NOTIFYICON_VERSION_4 delivers WM_CONTEXTMENU for the tray menu. Handling
        // WM_RBUTTONUP as well opens the menu twice and can treat the button-up
        // as a click on the item under the cursor (spurious startup toggles).
        notification == WM_CONTEXTMENU
    }

    /// Extracts the Shell notification code from the callback `lParam`.
    ///
    /// `NOTIFYICON_VERSION_4` packs the event in the low word and the icon ID
    /// in the high word. Earlier versions place only the event in `lParam`, so
    /// masking is correct for both wire formats.
    #[must_use]
    pub const fn notification_code(callback_lparam: u32) -> u32 {
        callback_lparam & 0xFFFF
    }

    #[must_use]
    pub const fn is_pin_toggle_notification(notification: u32) -> bool {
        notification == NIN_SELECT || notification == NIN_KEYSELECT
    }

    #[must_use]
    pub const fn is_popup_open_notification(notification: u32) -> bool {
        notification == NIN_POPUPOPEN
    }

    #[must_use]
    pub const fn is_popup_close_notification(notification: u32) -> bool {
        notification == NIN_POPUPCLOSE
    }

    pub fn toggle_pinned_flyout(&mut self) {
        self.stop_hover_timer();
        self.flyout_pinned = !self.flyout_pinned;
        let _ = super::registry::save_pinned_flyout(self.flyout_pinned);
        self.flyout.set_pinned(self.flyout_pinned);
        if self.flyout_pinned {
            self.show_pinned_flyout();
        } else {
            self.flyout.hide();
            super::process::trim_working_set();
        }
    }

    fn show_pinned_flyout(&mut self) {
        if self.last_icon.is_some() {
            self.flyout.set_pinned(true);
            self.flyout.show_near_icon(self.hwnd);
        }
    }

    pub fn handle_hover(&mut self, notification: u32) {
        if Self::is_popup_close_notification(notification) {
            self.end_hover();
            return;
        }
        let opens = Self::is_popup_open_notification(notification);
        if !(opens || notification == WM_MOUSEMOVE && self.hover_started.is_none())
            || self.last_icon.is_none()
            || self.flyout.is_pinned()
            || !self.icon_is_hovered()
        {
            return;
        }
        let started = self.hover_started.unwrap_or_else(Instant::now);
        if opens {
            self.flyout.show_near_icon(self.hwnd);
        }
        self.keep_hover_timer(started);
    }

    /// 22H2 can emit only WM_MOUSEMOVE. Poll only while hovering so a missing
    /// NIN_POPUPCLOSE cannot leave the card visible or a timer running forever.
    pub fn on_hover_timer(&mut self) {
        let Some(started) = self.hover_started else {
            self.end_hover();
            return;
        };
        match hover_action(
            self.icon_is_hovered(),
            self.flyout.is_pinned(),
            self.flyout.is_visible(),
            started.elapsed().as_millis(),
        ) {
            HoverAction::Stop => self.end_hover(),
            HoverAction::Wait => {}
            HoverAction::Show => {
                self.flyout.show_near_icon(self.hwnd);
                self.keep_hover_timer(started);
            }
        }
    }

    /// Whether the mouse rests on the tray icon and the taskbar receives it.
    ///
    /// The position alone is not enough (#129): another window can cover the
    /// icon, and touch or pen input, for example on a tablet used as a second
    /// monitor, leaves the last mouse position behind.
    fn icon_is_hovered(&self) -> bool {
        let ident = NOTIFYICONIDENTIFIER {
            cbSize: size_of::<NOTIFYICONIDENTIFIER>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        };
        let mut rect = RECT::default();
        let mut point = POINT::default();
        !own_menu_is_open()
            && mouse_cursor_is_shown()
            && unsafe { Shell_NotifyIconGetRect(&ident, &mut rect) } >= 0
            && unsafe { GetCursorPos(&mut point) } != 0
            && point_in_rect(point, rect)
            && self.taskbar_receives_pointer(unsafe { WindowFromPoint(point) })
    }

    /// `under` is the window below the pointer. The card itself counts: on a
    /// short screen it can reach over the icon, and hiding it would flicker.
    fn taskbar_receives_pointer(&self, under: HWND) -> bool {
        let taskbar = unsafe { FindWindowW(windows_sys::w!("Shell_TrayWnd"), ptr::null()) };
        self.flyout.is_window(under)
            || window_process(taskbar)
                .is_some_and(|explorer| window_process(under) == Some(explorer))
    }

    /// Every unpinned card needs a running timer, because the timer is what
    /// hides it. Call this after showing: the shell can deliver NIN_POPUPCLOSE,
    /// which stops the timer, while the card is being placed.
    fn keep_hover_timer(&mut self, started: Instant) {
        if unsafe { SetTimer(self.hwnd, HOVER_TIMER_ID, HOVER_POLL_MS, None) } != 0 {
            self.hover_started = Some(started);
        } else {
            self.end_hover();
        }
    }

    fn end_hover(&mut self) {
        self.stop_hover_timer();
        let was_visible = self.flyout.is_visible();
        self.flyout.hide_unless_pinned();
        if was_visible && !self.flyout.is_pinned() {
            super::process::trim_working_set();
        }
    }

    fn stop_hover_timer(&mut self) {
        self.hover_started = None;
        if !self.hwnd.is_null() {
            let _ = unsafe { KillTimer(self.hwnd, HOVER_TIMER_ID) };
        }
    }

    /// Explorer may create the per-icon settings subkey after `NIM_ADD`.
    pub fn on_promote_timer(&mut self) {
        self.promote_once();
    }

    fn begin_promote(&mut self) {
        self.promote_attempts = PROMOTE_MAX_ATTEMPTS;
        self.promote_once();
    }

    fn promote_once(&mut self) {
        if self.promote_attempts == 0 || !self.registration.is_added() {
            self.stop_promote();
            return;
        }
        self.promote_attempts -= 1;
        match super::notify_icon::try_promote_current_executable() {
            super::notify_icon::PromoteAttempt::Done => self.stop_promote(),
            super::notify_icon::PromoteAttempt::Retry if self.promote_attempts > 0 => {
                self.arm_promote_timer();
            }
            super::notify_icon::PromoteAttempt::Retry => self.stop_promote(),
        }
    }

    fn arm_promote_timer(&mut self) {
        if self.hwnd.is_null() {
            self.stop_promote();
            return;
        }
        let _ = unsafe { SetTimer(self.hwnd, PROMOTE_TIMER_ID, PROMOTE_RETRY_MS, None) };
    }

    fn stop_promote(&mut self) {
        self.promote_attempts = 0;
        if !self.hwnd.is_null() {
            let _ = unsafe { KillTimer(self.hwnd, PROMOTE_TIMER_ID) };
        }
    }

    fn add(&mut self, icon: &TrayIcon) {
        self.remember(icon);
        let data = self.notification_data(icon);
        let mut notify = |message: u32| shell_notify_icon(message, &data);
        self.registration.add(Instant::now(), &mut notify);
    }

    fn modify(&mut self, icon: &TrayIcon) {
        self.remember(icon);
        let data = self.notification_data(icon);
        let mut notify = |message: u32| shell_notify_icon(message, &data);
        let was_added = self.registration.is_added();
        self.registration.modify(Instant::now(), &mut notify);
        if !was_added && self.registration.is_added() {
            self.begin_promote();
        }
    }

    fn remove(&mut self) {
        if !self.registration.is_added() {
            self.registration = IconRegistration::new();
            return;
        }
        let data = self.notification_data(&TrayIcon {
            theme: crate::core::ResolvedTheme::Dark,
            frame: 0,
            display_mode: crate::core::TrayDisplayMode::Dog,
            tooltip: String::new(),
            cpu_sparkline: crate::core::Sparkline::new(),
            memory_sparkline: crate::core::Sparkline::new(),
            gpu_sparkline: crate::core::Sparkline::new(),
            cpu_breakdown: None,
            memory: None,
            storage: None,
            gpu: None,
            usage: crate::core::UsageSnapshot::default(),
            process: None,
        });
        let mut notify = |message: u32| shell_notify_icon(message, &data);
        self.registration.remove(&mut notify);
    }

    fn icon_handle(&mut self, icon: &TrayIcon) -> HICON {
        if icon.display_mode.uses_animation() {
            return self.icons.icon(icon.theme, icon.frame);
        }
        let Some(glyph) = format_tray_glyph(icon.display_mode, icon.metrics(), unix_now_ms())
        else {
            return self.icons.icon(icon.theme, icon.frame);
        };
        let key = (icon.theme, format!("{}:{}", glyph.tag, glyph.value));
        if self.text_key.as_ref() == Some(&key) {
            if let Some(icon) = self.text_icon.as_ref() {
                return icon.raw();
            }
        }
        match GeneratedIcon::from_glyph(icon.theme, &glyph) {
            Ok(generated) => {
                let handle = generated.raw();
                self.text_icon = Some(generated);
                self.text_key = Some(key);
                handle
            }
            Err(_) => self.icons.icon(icon.theme, icon.frame),
        }
    }

    fn notification_data(&mut self, icon: &TrayIcon) -> NOTIFYICONDATAW {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: TRAY_CALLBACK_MESSAGE,
            hIcon: self.icon_handle(icon),
            ..NOTIFYICONDATAW::default()
        };
        let limit = data.szTip.len() - 1;
        for (slot, utf16) in data
            .szTip
            .iter_mut()
            .take(limit)
            .zip(icon.tooltip.encode_utf16())
        {
            *slot = utf16;
        }
        data
    }

    /// Shows a finished check's result. The update schedule decides whether a
    /// result is announced at all.
    pub fn notify_update_result(&mut self, state: &UpdateMenuState) {
        if let Some(body) = update_balloon_text(super::i18n::current().menu(), state) {
            self.show_balloon("RunDog", &body);
        }
    }

    pub fn notify_month_rescan_started(&mut self) {
        let text = super::i18n::current().menu();
        self.show_balloon("RunDog", text.balloon_rescan_started);
    }

    pub fn notify_month_rescan_finished(&mut self) {
        self.show_balloon(
            "RunDog",
            super::i18n::current().menu().balloon_rescan_finished,
        );
    }

    fn show_balloon(&mut self, title: &str, body: &str) {
        if !self.registration.is_added() {
            return;
        }
        let Some(icon) = self.last_icon.clone() else {
            return;
        };
        let mut data = self.notification_data(&icon);
        data.uFlags |= NIF_INFO;
        data.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND;
        copy_utf16(title, &mut data.szInfoTitle);
        copy_utf16(body, &mut data.szInfo);
        let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
    }

    fn remember(&mut self, icon: &TrayIcon) {
        let display_changed = self.last_icon.as_ref().is_none_or(|previous| {
            previous.theme != icon.theme
                || previous.display_mode != icon.display_mode
                || previous.tooltip != icon.tooltip
                || previous.cpu_sparkline != icon.cpu_sparkline
                || previous.memory_sparkline != icon.memory_sparkline
                || previous.gpu_sparkline != icon.gpu_sparkline
                || previous.cpu_breakdown != icon.cpu_breakdown
                || previous.memory != icon.memory
                || previous.storage != icon.storage
                || previous.gpu != icon.gpu
                || previous.usage != icon.usage
                || previous.process != icon.process
        });
        self.last_icon = Some(icon.clone());
        if display_changed {
            self.flyout.set_state(icon);
        }
    }
}

fn append_submenu(parent: HMENU, submenu: HMENU, label: &str) {
    let label = wide(label);
    let attached = unsafe {
        AppendMenuW(
            parent,
            MF_POPUP | MF_STRING,
            submenu as usize,
            label.as_ptr(),
        )
    };
    if attached == 0 {
        // An unattached submenu is not owned by the root's DestroyMenu call.
        let _ = unsafe { DestroyMenu(submenu) };
    }
}

fn append_checked(menu: HMENU, command: u32, label: &str, checked: bool) {
    let label = wide(label);
    let flags = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
    let _ = unsafe { AppendMenuW(menu, flags, command as usize, label.as_ptr()) };
}

fn append_update_menu(menu: HMENU, state: &UpdateMenuState, text: super::i18n::MenuText) {
    match state {
        UpdateMenuState::Idle => {
            append_action(menu, COMMAND_CHECK_FOR_UPDATES, text.check_updates);
        }
        UpdateMenuState::Checking => {
            append_disabled(menu, text.checking_updates);
        }
        UpdateMenuState::Current => {
            append_action(menu, COMMAND_CHECK_FOR_UPDATES, text.check_updates);
            append_disabled(menu, text.up_to_date);
        }
        UpdateMenuState::Available { version } => {
            append_action(
                menu,
                COMMAND_INSTALL_UPDATE,
                &text.with_version(text.install_update, version),
            );
            append_action(menu, COMMAND_CHECK_FOR_UPDATES, text.check_again);
        }
        UpdateMenuState::Downloading { version } => {
            append_disabled(menu, &text.with_version(text.downloading, version));
        }
        UpdateMenuState::Launching => {
            append_disabled(menu, text.starting_installer);
        }
        UpdateMenuState::Failed => {
            append_action(menu, COMMAND_CHECK_FOR_UPDATES, text.retry_update);
            append_disabled(menu, text.update_failed);
        }
    }
}

fn append_action(menu: HMENU, command: u32, label: &str) {
    let label = wide(label);
    let _ = unsafe { AppendMenuW(menu, MF_STRING, command as usize, label.as_ptr()) };
}

fn append_disabled(menu: HMENU, label: &str) {
    let label = wide(label);
    let _ = unsafe { AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, label.as_ptr()) };
}

#[must_use]
fn update_balloon_text(text: super::i18n::MenuText, state: &UpdateMenuState) -> Option<String> {
    match state {
        UpdateMenuState::Current => Some(text.balloon_up_to_date.to_owned()),
        UpdateMenuState::Available { version } => {
            Some(text.with_version(text.balloon_available, version))
        }
        UpdateMenuState::Failed => Some(text.balloon_check_failed.to_owned()),
        _ => None,
    }
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

fn copy_utf16(value: &str, dest: &mut [u16]) {
    if dest.is_empty() {
        return;
    }
    dest.fill(0);
    let limit = dest.len() - 1;
    for (slot, utf16) in dest.iter_mut().take(limit).zip(value.encode_utf16()) {
        *slot = utf16;
    }
}

#[must_use]
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

/// One `Shell_NotifyIconW` call. `NIM_SETVERSION` needs the version member
/// set; every other message sends `data` as built.
fn shell_notify_icon(message: u32, data: &NOTIFYICONDATAW) -> bool {
    if message == NIM_SETVERSION {
        let mut version_data = *data;
        version_data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        return unsafe { Shell_NotifyIconW(NIM_SETVERSION, &version_data) } != 0;
    }
    unsafe { Shell_NotifyIconW(message, data) != 0 }
}

const ICON_RETRY_INITIAL: Duration = Duration::from_millis(500);
const ICON_RETRY_MAX: Duration = Duration::from_secs(8);

/// Registration of the notification icon with the shell.
///
/// `NIM_ADD` fails when the shell times out or when an icon with this id
/// survived a quick restart (the auto-updater's relaunch). Treating that as
/// "not added" and repeating `NIM_ADD` on every frame leaves the icon frozen
/// for the whole session, so a failed add is retried as `NIM_MODIFY`, and
/// later retries are paced by a backoff instead of the frame rate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct IconRegistration {
    added: bool,
    failures: u32,
    retry_at: Option<Instant>,
}

impl IconRegistration {
    const fn new() -> Self {
        Self {
            added: false,
            failures: 0,
            retry_at: None,
        }
    }

    const fn is_added(&self) -> bool {
        self.added
    }

    /// `notify` sends one `Shell_NotifyIconW` message and reports whether
    /// the shell accepted it. Returns whether the icon is registered.
    fn add(&mut self, now: Instant, notify: &mut dyn FnMut(u32) -> bool) -> bool {
        if notify(NIM_ADD) || notify(NIM_MODIFY) {
            let _ = notify(NIM_SETVERSION);
            self.succeed();
        } else {
            self.fail(now);
        }
        self.added
    }

    /// Shows a new frame. An unregistered icon is re-added once its backoff
    /// has elapsed; a registered icon the shell no longer accepts is dropped
    /// and re-added the same way. Returns whether the shell shows this frame.
    fn modify(&mut self, now: Instant, notify: &mut dyn FnMut(u32) -> bool) -> bool {
        if !self.added {
            if self.retry_at.is_some_and(|at| now < at) {
                return false;
            }
            return self.add(now, notify);
        }
        if notify(NIM_MODIFY) {
            self.succeed();
            return true;
        }
        self.added = false;
        self.fail(now);
        false
    }

    /// Removes a registered icon and forgets any backoff.
    fn remove(&mut self, notify: &mut dyn FnMut(u32) -> bool) {
        if self.added {
            let _ = notify(NIM_DELETE);
        }
        *self = Self::new();
    }

    fn succeed(&mut self) {
        self.added = true;
        self.failures = 0;
        self.retry_at = None;
    }

    fn fail(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        let exponent = self.failures.saturating_sub(1).min(4);
        let delay = ICON_RETRY_INITIAL
            .saturating_mul(1 << exponent)
            .min(ICON_RETRY_MAX);
        self.retry_at = Some(now + delay);
    }
}

#[cfg(test)]
mod tests {
    use super::IconRegistration;
    use std::{
        cell::RefCell,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::UI::Shell::{NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION};

    #[test]
    fn registration_falls_back_to_modify_when_the_icon_already_exists() {
        let log = RefCell::new(Vec::new());
        let mut existing = |message: u32| {
            log.borrow_mut().push(message);
            message != NIM_ADD
        };
        let mut registration = IconRegistration::new();
        assert!(registration.add(Instant::now(), &mut existing));
        assert_eq!(*log.borrow(), [NIM_ADD, NIM_MODIFY, NIM_SETVERSION]);
        assert!(registration.is_added());
        assert_eq!(registration.retry_at, None);
        log.borrow_mut().clear();
        assert!(registration.modify(Instant::now(), &mut existing));
        assert_eq!(*log.borrow(), [NIM_MODIFY]);
    }

    #[test]
    fn registration_registers_and_removes_through_the_normal_path() {
        let log = RefCell::new(Vec::new());
        let mut shell = |message: u32| {
            log.borrow_mut().push(message);
            true
        };
        let mut registration = IconRegistration::new();
        registration.remove(&mut shell);
        assert!(log.borrow().is_empty());
        assert!(registration.add(Instant::now(), &mut shell));
        assert_eq!(*log.borrow(), [NIM_ADD, NIM_SETVERSION]);
        log.borrow_mut().clear();
        registration.remove(&mut shell);
        assert_eq!(*log.borrow(), [NIM_DELETE]);
        assert_eq!(registration, IconRegistration::new());
    }

    #[test]
    fn registration_backs_off_exponentially_while_the_shell_rejects_the_icon() {
        let log = RefCell::new(Vec::new());
        let mut dead = |message: u32| {
            log.borrow_mut().push(message);
            false
        };
        let start = Instant::now();
        let mut registration = IconRegistration::new();
        assert!(!registration.add(start, &mut dead));
        assert_eq!(*log.borrow(), [NIM_ADD, NIM_MODIFY]);
        assert_eq!(
            registration.retry_at,
            Some(start + Duration::from_millis(500))
        );
        log.borrow_mut().clear();
        // Frames before the retry time send nothing to the shell.
        assert!(!registration.modify(start + Duration::from_millis(499), &mut dead));
        assert!(log.borrow().is_empty());
        let mut at = start + Duration::from_millis(500);
        for delay_ms in [1_000, 2_000, 4_000, 8_000, 8_000, 8_000] {
            assert!(!registration.modify(at, &mut dead));
            assert_eq!(*log.borrow(), [NIM_ADD, NIM_MODIFY]);
            log.borrow_mut().clear();
            let delay = Duration::from_millis(delay_ms);
            assert_eq!(registration.retry_at, Some(at + delay));
            at += delay;
        }
        // The shell comes back: the next retry registers the icon.
        let mut alive = |message: u32| {
            log.borrow_mut().push(message);
            true
        };
        assert!(registration.modify(at, &mut alive));
        assert_eq!(*log.borrow(), [NIM_ADD, NIM_SETVERSION]);
        assert!(registration.is_added());
        assert_eq!(registration.failures, 0);
        assert_eq!(registration.retry_at, None);
    }

    #[test]
    fn registration_re_adds_after_the_shell_drops_a_registered_icon() {
        let log = RefCell::new(Vec::new());
        let mut alive = |message: u32| {
            log.borrow_mut().push(message);
            true
        };
        let mut lost = |message: u32| {
            log.borrow_mut().push(message);
            false
        };
        let start = Instant::now();
        let mut registration = IconRegistration::new();
        assert!(registration.add(start, &mut alive));
        log.borrow_mut().clear();
        // Explorer restarted: the modify is refused and the icon is gone.
        assert!(!registration.modify(start, &mut lost));
        assert_eq!(*log.borrow(), [NIM_MODIFY]);
        assert!(!registration.is_added());
        log.borrow_mut().clear();
        assert!(!registration.modify(start + Duration::from_millis(100), &mut alive));
        assert!(log.borrow().is_empty());
        assert!(registration.modify(start + Duration::from_millis(500), &mut alive));
        assert_eq!(*log.borrow(), [NIM_ADD, NIM_SETVERSION]);
        assert!(registration.is_added());
    }

    #[test]
    fn failed_submenu_attachment_destroys_unowned_menu() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{CreatePopupMenu, IsMenu};
        for _ in 0..64 {
            let child = unsafe { CreatePopupMenu() };
            assert!(!child.is_null());
            super::append_submenu(std::ptr::null_mut(), child, "test");
            assert_eq!(unsafe { IsMenu(child) }, 0);
        }
    }

    #[test]
    fn successful_submenu_attachment_transfers_ownership_to_parent() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreatePopupMenu, DestroyMenu, GetSubMenu, IsMenu,
        };
        let parent = unsafe { CreatePopupMenu() };
        let child = unsafe { CreatePopupMenu() };
        assert!(!parent.is_null() && !child.is_null());
        super::append_submenu(parent, child, "test");
        let attached = unsafe { GetSubMenu(parent, 0) };
        let alive = unsafe { IsMenu(child) };
        unsafe { DestroyMenu(parent) };
        assert_eq!(attached, child);
        assert_ne!(alive, 0);
        assert_eq!(unsafe { IsMenu(child) }, 0);
    }

    use super::{
        event_for_command, update_balloon_text, TrayAdapter, UpdateMenuState, COMMAND_ABOUT,
        COMMAND_CHECK_FOR_UPDATES, COMMAND_DISPLAY_CLAUDE_5H, COMMAND_DISPLAY_CODEX_WEEK,
        COMMAND_DISPLAY_CPU, COMMAND_DISPLAY_FABLE_WEEK, COMMAND_EXIT, COMMAND_FPS_40,
        COMMAND_THEME_DARK, COMMAND_TOGGLE_AUTO_UPDATE, COMMAND_TOGGLE_STARTUP,
    };
    use crate::{
        application::Event,
        core::{FpsLimit, ThemePreference, TrayDisplayMode},
        windows::i18n::UiLanguage,
    };
    use windows_sys::Win32::UI::Shell::NIN_SELECT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{WM_CONTEXTMENU, WM_RBUTTONUP};

    #[test]
    fn component_hover_fallback_delays_shows_and_stops_without_shell_popup_events() {
        use super::{hover_action, HoverAction};
        assert_eq!(hover_action(true, false, false, 0), HoverAction::Wait);
        assert_eq!(hover_action(true, false, false, 399), HoverAction::Wait);
        assert_eq!(hover_action(true, false, false, 400), HoverAction::Show);
        assert_eq!(hover_action(true, false, true, 900), HoverAction::Wait);
        assert_eq!(hover_action(false, false, true, 900), HoverAction::Stop);
        assert_eq!(hover_action(false, false, false, 50), HoverAction::Stop);
        assert_eq!(hover_action(true, true, true, 900), HoverAction::Stop);
        let rect = super::RECT {
            left: -100,
            top: 10,
            right: -80,
            bottom: 30,
        };
        for (x, y, inside) in [
            (-100, 10, true),
            (-81, 29, true),
            (-80, 10, false),
            (-100, 30, false),
            (-101, 20, false),
        ] {
            assert_eq!(super::point_in_rect(super::POINT { x, y }, rect), inside);
        }
        assert!(![
            1,
            2,
            super::PROMOTE_TIMER_ID,
            crate::windows::usage::USAGE_TIMER_ID
        ]
        .contains(&super::HOVER_TIMER_ID));
    }

    #[test]
    fn component_hover_tick_hides_a_card_that_lost_its_hover() {
        use crate::windows::icons::IconFrames;

        let mut tray = TrayAdapter::new(
            IconFrames::load().unwrap(),
            ThemePreference::System,
            FpsLimit::Fps10,
            false,
            false,
            TrayDisplayMode::Dog,
        );
        tray.flyout.show_near_icon(std::ptr::null_mut());
        assert!(tray.flyout.is_visible());
        assert!(tray.hover_started.is_none());

        tray.on_hover_timer();
        assert!(!tray.flyout.is_visible(), "nothing else would hide it");

        tray.flyout.set_pinned(true);
        tray.flyout.show_near_icon(std::ptr::null_mut());
        tray.on_hover_timer();
        assert!(tray.flyout.is_visible(), "a pinned card stays");
    }

    #[test]
    fn component_hover_ends_when_another_window_covers_the_icon() {
        use crate::windows::icons::IconFrames;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, FindWindowW, WS_POPUP,
        };

        let tray = TrayAdapter::new(
            IconFrames::load().unwrap(),
            ThemePreference::System,
            FpsLimit::Fps10,
            false,
            false,
            TrayDisplayMode::Dog,
        );
        let other_app = unsafe {
            CreateWindowExW(
                0,
                windows_sys::w!("STATIC"),
                std::ptr::null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        assert!(!other_app.is_null());
        assert!(!tray.taskbar_receives_pointer(other_app));
        assert!(!tray.taskbar_receives_pointer(std::ptr::null_mut()));
        let _ = unsafe { DestroyWindow(other_app) };

        // A session without Explorer has no taskbar to compare with.
        let taskbar = unsafe { FindWindowW(windows_sys::w!("Shell_TrayWnd"), std::ptr::null()) };
        assert_eq!(
            tray.taskbar_receives_pointer(taskbar),
            super::window_process(taskbar).is_some()
        );
        assert!(!super::own_menu_is_open());
    }

    #[test]
    fn component_command_mapping_covers_known_and_unknown_input_partitions() {
        assert_eq!(
            event_for_command(COMMAND_THEME_DARK),
            Some(Event::SelectTheme(ThemePreference::Dark))
        );
        assert_eq!(
            event_for_command(COMMAND_FPS_40),
            Some(Event::SelectFpsLimit(FpsLimit::Fps40))
        );
        assert_eq!(
            event_for_command(COMMAND_DISPLAY_CPU),
            Some(Event::SelectDisplayMode(TrayDisplayMode::Cpu))
        );
        assert_eq!(
            event_for_command(COMMAND_DISPLAY_CLAUDE_5H),
            Some(Event::SelectDisplayMode(TrayDisplayMode::Claude5h))
        );
        assert_eq!(
            event_for_command(COMMAND_DISPLAY_FABLE_WEEK),
            Some(Event::SelectDisplayMode(TrayDisplayMode::FableWeek))
        );
        assert_eq!(
            event_for_command(COMMAND_DISPLAY_CODEX_WEEK),
            Some(Event::SelectDisplayMode(TrayDisplayMode::CodexWeek))
        );
        assert_eq!(
            event_for_command(COMMAND_TOGGLE_STARTUP),
            Some(Event::ToggleStartup)
        );
        assert_eq!(
            event_for_command(COMMAND_TOGGLE_AUTO_UPDATE),
            Some(Event::ToggleAutoUpdate)
        );
        assert_eq!(event_for_command(COMMAND_EXIT), Some(Event::ExitRequested));
        assert_eq!(event_for_command(COMMAND_CHECK_FOR_UPDATES), None);
        assert_eq!(event_for_command(COMMAND_ABOUT), None);
        assert_eq!(event_for_command(0), None);
    }

    #[test]
    fn component_tray_notification_classifier_covers_click_kinds() {
        let v4_right_click = TrayAdapter::notification_code((1 << 16) | WM_RBUTTONUP);
        let v4_context_menu = TrayAdapter::notification_code((1 << 16) | WM_CONTEXTMENU);

        assert!(TrayAdapter::is_context_menu_notification(v4_context_menu));
        assert!(!TrayAdapter::is_context_menu_notification(v4_right_click));
        assert!(!TrayAdapter::is_context_menu_notification(515));
        assert!(TrayAdapter::is_pin_toggle_notification(NIN_SELECT));
        let v4_keyboard_select = TrayAdapter::notification_code((37 << 16) | (NIN_SELECT | 1));
        assert!(TrayAdapter::is_pin_toggle_notification(v4_keyboard_select));
        assert!(!TrayAdapter::is_pin_toggle_notification(515));
        assert!(!TrayAdapter::is_pin_toggle_notification(0));
        assert!(TrayAdapter::is_popup_open_notification(0x0406));
        assert!(TrayAdapter::is_popup_close_notification(0x0407));
        assert!(!TrayAdapter::is_popup_open_notification(0x0400));
    }

    #[test]
    fn component_english_menu_copy_and_update_balloons_cover_user_visible_states() {
        let en = UiLanguage::English.menu();
        assert_eq!(en.display, "Tray icon");
        assert_eq!(en.display_codex_week, "Codex week");
        assert_eq!(en.startup(true), "Launch at startup: On");
        assert_eq!(en.startup(false), "Launch at startup: Off");
        assert_eq!(en.auto_update(true), "Auto-update: On");
        assert_eq!(en.auto_update(false), "Auto-update: Off");
        assert_eq!(en.pinned_flyout(true), "Pin monitor card: On");
        assert_eq!(en.pinned_flyout(false), "Pin monitor card: Off");
        assert_eq!(en.about, "About");
        assert_eq!(
            update_balloon_text(en, &UpdateMenuState::Current).as_deref(),
            Some("RunDog is up to date.")
        );
        assert_eq!(
            update_balloon_text(
                en,
                &UpdateMenuState::Available {
                    version: "1.1.1".to_owned()
                }
            )
            .as_deref(),
            Some("RunDog v1.1.1 is available.")
        );
        assert_eq!(
            update_balloon_text(en, &UpdateMenuState::Failed).as_deref(),
            Some("Could not check for updates.")
        );
        for silent in [
            UpdateMenuState::Idle,
            UpdateMenuState::Checking,
            UpdateMenuState::Launching,
        ] {
            assert_eq!(update_balloon_text(en, &silent), None);
        }
    }
}
