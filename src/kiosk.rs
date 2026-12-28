//! Win32 kiosk lock: low-level keyboard hook, foreground/topmost helpers,
//! and the accessibility-hotkey guard. Independent of winit: the app passes
//! a callback and raw `HWND` values.
//!
//! Keyboard hook (`WH_KEYBOARD_LL`):
//! * Runs on a dedicated thread with its own `GetMessageW` loop; the hook
//!   procedure only touches atomics and calls the callback (which just posts
//!   an event), so it never risks Windows' low-level-hook timeout.
//! * While locked it swallows EVERY key event. The only exception is a
//!   key-up whose key-down was not swallowed (e.g. a key held while the lock
//!   started), so no key gets stuck down in another program.
//! * Modifier state is tracked from the hook's own event stream, because
//!   `GetAsyncKeyState` is not updated for swallowed keys.
//! * Auto-repeat is filtered with a 256-entry pressed set: only up->down
//!   transitions are forwarded as [`KioskEvent::KeyDown`].
//! * Injected input (`SendInput`) is handled exactly like real input.
//! * While unlocked it passes everything on and forwards nothing.
//! * While a parent tool (Task Manager / Task Slinger, see
//!   [`is_parent_tool`]) is the foreground window, keys pass through so the
//!   parent can type in it ([`parent_tool_active`]).
//! * Windows silently removes hooks that time out; [`KioskHook::reinstall`]
//!   re-registers it (the app calls it when keys reach the window while
//!   locked, which proves the hook is gone).
//!
//! Ctrl+Alt+Del and Win+L cannot be blocked by any program; that is the
//! parent's guaranteed way out.

use crate::keymap::vk_to_char;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{
    FILTERKEYS, SKF_CONFIRMHOTKEY, SKF_HOTKEYACTIVE, SKF_STICKYKEYSON, STICKYKEYS,
    STICKYKEYS_FLAGS, TOGGLEKEYS,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    MapVirtualKeyW, SendInput, SetFocus, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, MAPVK_VSC_TO_VK_EX, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CallNextHookEx, CallWindowProcW, ClipCursor, DispatchMessageW, GetClassNameW,
    GetForegroundWindow, GetMessageW, GetWindowThreadProcessId, MessageBoxW, PostThreadMessageW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, SetWindowsHookExW, SystemParametersInfoW,
    TranslateMessage, UnhookWindowsHookEx, FKF_FILTERKEYSON, FKF_HOTKEYACTIVE, GWLP_WNDPROC, HHOOK,
    HWND_NOTOPMOST, HWND_TOPMOST, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MB_ICONERROR, MB_OK, MB_TOPMOST,
    MSG, SC_KEYMENU, SC_TASKLIST, SPI_GETFILTERKEYS, SPI_GETSTICKYKEYS, SPI_GETTOGGLEKEYS,
    SPI_SETFILTERKEYS, SPI_SETSTICKYKEYS, SPI_SETTOGGLEKEYS, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOSIZE, SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, TKF_HOTKEYACTIVE,
    TKF_TOGGLEKEYSON, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_QUIT, WM_SYSCOMMAND, WM_SYSKEYDOWN,
    WNDPROC,
};

/// Event forwarded from the hook while locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KioskEvent {
    /// A key went down (auto-repeat already filtered out).
    KeyDown {
        /// Virtual-key code.
        vk: u32,
        /// Lowercase letter / digit (number row or numpad).
        ch: Option<char>,
        /// A Ctrl key is held.
        ctrl: bool,
        /// An Alt key is held.
        alt: bool,
        /// A Shift key is held.
        shift: bool,
        /// A Windows key is held.
        win: bool,
    },
    /// Diagnostic trace of one raw hook event (only sent when tracing is
    /// enabled with [`set_trace`]).
    Trace {
        /// Virtual-key code.
        vk: u32,
        /// Key-down (true) or key-up.
        down: bool,
        /// Injected with `SendInput` (LLKHF_INJECTED).
        injected: bool,
        /// Injected by this app itself (magic `dwExtraInfo`), passed through.
        own: bool,
        /// The hook swallowed the event.
        swallowed: bool,
        /// The key's pressed-set slot before this event.
        slot: bool,
    },
}

type Callback = Box<dyn Fn(KioskEvent) + Send + Sync + 'static>;

static CALLBACK: OnceLock<Callback> = OnceLock::new();
static LOCKED: AtomicBool = AtomicBool::new(false);
static HOOK_THREAD: AtomicU32 = AtomicU32::new(0);
static HOOK_HANDLE: AtomicIsize = AtomicIsize::new(0);
/// Keys whose key-down we swallowed (also the auto-repeat filter).
static PRESSED: [AtomicBool; 256] = [const { AtomicBool::new(false) }; 256];
/// Bits: 0 LShift, 1 RShift, 2 LCtrl, 3 RCtrl, 4 LAlt, 5 RAlt, 6 LWin, 7 RWin.
static MODS: AtomicU8 = AtomicU8::new(0);
/// Number of hook procedure invocations (used by [`hook_self_check`]).
static HOOK_CALLS: AtomicU32 = AtomicU32::new(0);

/// Forward [`KioskEvent::Trace`] for every hook event.
static TRACE: AtomicBool = AtomicBool::new(false);

/// `dwExtraInfo` marking keyboard input injected by this app itself; the hook
/// passes such events through untouched.
pub const OWN_INPUT_MAGIC: usize = 0x5459_4B42; // "TYKB"

/// Enables/disables [`KioskEvent::Trace`] events (diagnostics only).
pub fn set_trace(on: bool) {
    TRACE.store(on, Ordering::SeqCst);
}

/// Thread message asking the hook thread to unhook and hook again.
const WM_REINSTALL: u32 = WM_APP + 1;

/// Handle to the installed keyboard hook. Dropping it removes the hook and
/// releases every lock.
pub struct KioskHook {
    thread: Option<std::thread::JoinHandle<()>>,
}

impl KioskHook {
    /// Installs the hook on its own thread. `on_event` is called from the
    /// hook thread for every forwarded key; it must be quick (post an event).
    /// Only one hook per process is supported.
    pub fn install(
        on_event: impl Fn(KioskEvent) + Send + Sync + 'static,
    ) -> Result<KioskHook, String> {
        if CALLBACK.set(Box::new(on_event)).is_err() {
            return Err("keyboard hook already installed".into());
        }
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let thread = std::thread::Builder::new()
            .name("kiosk-keyboard-hook".into())
            .spawn(move || hook_thread(tx))
            .map_err(|e| e.to_string())?;
        match rx.recv() {
            Ok(true) => Ok(KioskHook {
                thread: Some(thread),
            }),
            _ => Err("SetWindowsHookExW failed".into()),
        }
    }

    /// Turns swallowing on or off. Clears the pressed set either way.
    pub fn set_locked(&self, locked: bool) {
        for p in &PRESSED {
            p.store(false, Ordering::SeqCst);
        }
        LOCKED.store(locked, Ordering::SeqCst);
    }

    /// Re-registers the hook (Windows may silently drop a hook).
    pub fn reinstall(&self) {
        let tid = HOOK_THREAD.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_REINSTALL, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl Drop for KioskHook {
    fn drop(&mut self) {
        LOCKED.store(false, Ordering::SeqCst);
        let tid = HOOK_THREAD.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        restore_accessibility_hotkeys();
    }
}

fn hook_thread(ready: std::sync::mpsc::Sender<bool>) {
    unsafe {
        HOOK_THREAD.store(GetCurrentThreadId(), Ordering::SeqCst);
        // Create this thread's message queue before announcing readiness.
        let mut msg = MSG::default();
        let _ = windows::Win32::UI::WindowsAndMessaging::PeekMessageW(
            &mut msg,
            HWND::default(),
            0,
            0,
            windows::Win32::UI::WindowsAndMessaging::PM_NOREMOVE,
        );
        let ok = set_hook();
        let _ = ready.send(ok);
        if !ok {
            HOOK_THREAD.store(0, Ordering::SeqCst);
            return;
        }
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            if msg.message == WM_REINSTALL {
                remove_hook();
                set_hook();
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        remove_hook();
        HOOK_THREAD.store(0, Ordering::SeqCst);
    }
}

unsafe fn set_hook() -> bool {
    let module = GetModuleHandleW(None).unwrap_or_default();
    match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), module, 0) {
        Ok(h) => {
            HOOK_HANDLE.store(h.0 as isize, Ordering::SeqCst);
            true
        }
        Err(_) => false,
    }
}

unsafe fn remove_hook() {
    let raw = HOOK_HANDLE.swap(0, Ordering::SeqCst);
    if raw != 0 {
        let _ = UnhookWindowsHookEx(HHOOK(raw as *mut _));
    }
}

fn modifier_bit(vk: u32) -> Option<u8> {
    match vk {
        0xA0 | 0x10 => Some(0), // LShift (and generic Shift)
        0xA1 => Some(1),
        0xA2 | 0x11 => Some(2), // LCtrl (and generic Ctrl)
        0xA3 => Some(3),
        0xA4 | 0x12 => Some(4), // LAlt (and generic Alt)
        0xA5 => Some(5),
        0x5B => Some(6),
        0x5C => Some(7),
        _ => None,
    }
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    HOOK_CALLS.fetch_add(1, Ordering::Relaxed);
    if code < 0 {
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }
    let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
    let vk = kb.vkCode & 0xFF;
    let down = wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN;
    let injected = kb.flags.0 & LLKHF_INJECTED.0 != 0;
    let trace = |own: bool, swallowed: bool, slot: bool| {
        if TRACE.load(Ordering::Relaxed) {
            if let Some(cb) = CALLBACK.get() {
                cb(KioskEvent::Trace {
                    vk,
                    down,
                    injected,
                    own,
                    swallowed,
                    slot,
                });
            }
        }
    };

    // Our own injected keys (e.g. Esc to close the Start menu) pass through.
    if kb.dwExtraInfo == OWN_INPUT_MAGIC {
        trace(true, false, false);
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }

    if let Some(bit) = modifier_bit(vk) {
        if down {
            MODS.fetch_or(1 << bit, Ordering::SeqCst);
        } else {
            MODS.fetch_and(!(1 << bit), Ordering::SeqCst);
        }
    }

    if !LOCKED.load(Ordering::SeqCst) {
        trace(false, false, false);
        return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
    }

    let slot = &PRESSED[vk as usize];
    if down {
        // A parent tool is in front: let the parent type (nothing is
        // recorded, so the matching key-up passes too).
        if parent_tool_active() {
            trace(false, false, false);
            return CallNextHookEx(HHOOK::default(), code, wparam, lparam);
        }
        let was = slot.swap(true, Ordering::SeqCst);
        trace(false, true, was);
        if !was {
            if let Some(cb) = CALLBACK.get() {
                let m = MODS.load(Ordering::SeqCst);
                cb(KioskEvent::KeyDown {
                    vk,
                    ch: vk_to_char(vk),
                    shift: m & 0b0000_0011 != 0,
                    ctrl: m & 0b0000_1100 != 0,
                    alt: m & 0b0011_0000 != 0,
                    win: m & 0b1100_0000 != 0,
                });
            }
        }
        LRESULT(1)
    } else if slot.swap(false, Ordering::SeqCst) {
        trace(false, true, true);
        LRESULT(1)
    } else {
        // Its key-down reached Windows, so let the key-up through too.
        trace(false, false, false);
        CallNextHookEx(HHOOK::default(), code, wparam, lparam)
    }
}

/// Makes `hwnd` topmost (or not).
pub fn set_topmost(hwnd: isize, topmost: bool) {
    let after = if topmost {
        HWND_TOPMOST
    } else {
        HWND_NOTOPMOST
    };
    unsafe {
        let _ = SetWindowPos(
            HWND(hwnd as *mut _),
            after,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
    }
}

/// True when `hwnd` is the foreground window.
pub fn is_foreground(hwnd: isize) -> bool {
    unsafe { GetForegroundWindow().0 as isize == hwnd }
}

/// Brings `hwnd` to the front and gives it keyboard focus, working around
/// Windows' foreground-lock by briefly attaching to the foreground thread's
/// input queue. Also makes it topmost.
pub fn force_foreground(hwnd: isize) {
    unsafe {
        let target = HWND(hwnd as *mut _);
        let fg = GetForegroundWindow();
        let me = GetCurrentThreadId();
        let fg_thread = if fg.0.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, None)
        };
        let attach = fg_thread != 0 && fg_thread != me;
        if attach {
            let _ = AttachThreadInput(me, fg_thread, BOOL::from(true));
        }
        set_topmost(hwnd, true);
        let _ = BringWindowToTop(target);
        let _ = SetForegroundWindow(target);
        let _ = SetFocus(target);
        if attach {
            let _ = AttachThreadInput(me, fg_thread, BOOL::from(false));
        }
    }
}

/// Sends one key tap (down + up) tagged with [`OWN_INPUT_MAGIC`], which our
/// hook passes through untouched.
pub fn inject_own_key(vk: u16) {
    let key = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: OWN_INPUT_MAGIC,
            },
        },
    };
    unsafe {
        SendInput(
            &[key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)],
            std::mem::size_of::<INPUT>() as i32,
        );
    }
}

/// Virtual key used by [`hook_self_check`] (F24: not on real keyboards).
pub const SELF_CHECK_VK: u32 = 0x87;

/// Verifies the hook is really being called: injects a harmless F24 tap
/// (passed through by the hook) and waits up to `timeout` for the hook to see
/// both events.
pub fn hook_self_check(timeout: std::time::Duration) -> bool {
    let before = HOOK_CALLS.load(Ordering::SeqCst);
    inject_own_key(SELF_CHECK_VK as u16);
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if HOOK_CALLS.load(Ordering::SeqCst) >= before + 2 {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    false
}

/// True for Windows shell surfaces that can pop over the game (Start menu,
/// Search, taskbar, notification/quick-settings flyouts). Only these may
/// receive our injected Esc; never a normal application window.
pub fn is_shell_surface(exe: &str, class: &str) -> bool {
    const EXES: [&str; 3] = [
        "searchhost.exe",
        "startmenuexperiencehost.exe",
        "shellexperiencehost.exe",
    ];
    const CLASSES: [&str; 3] = [
        "Shell_TrayWnd",
        "XamlExplorerHostIslandWindow",
        "Windows.UI.Core.CoreWindow",
    ];
    EXES.contains(&exe.to_ascii_lowercase().as_str()) || CLASSES.contains(&class)
}

/// Executable names of the parent's tools that may sit above the game.
const PARENT_TOOLS: [&str; 2] = ["taskmgr.exe", "taskslinger.exe"];

/// Extra parent-tool exe name from `TOYBOX_E2E_PARENT_TOOL`, read once.
/// TEST ONLY: lets the end-to-end script use notepad as the "parent tool".
fn e2e_parent_tool() -> Option<&'static str> {
    static EXTRA: OnceLock<Option<String>> = OnceLock::new();
    EXTRA
        .get_or_init(|| {
            std::env::var("TOYBOX_E2E_PARENT_TOOL")
                .ok()
                .map(|v| v.trim().to_ascii_lowercase())
                .filter(|v| !v.is_empty())
        })
        .as_deref()
}

fn matches_parent_tool(exe: &str, extra: Option<&str>) -> bool {
    let exe = exe.to_ascii_lowercase();
    PARENT_TOOLS.contains(&exe.as_str()) || extra == Some(exe.as_str())
}

/// True for the executables a parent may open through Ctrl+Alt+Del: Task
/// Manager and Task Slinger (which replaces it via IFEO). Case-insensitive.
/// Also true for the exe named by the test-only env var
/// `TOYBOX_E2E_PARENT_TOOL`.
pub fn is_parent_tool(exe: &str) -> bool {
    !exe.is_empty() && matches_parent_tool(exe, e2e_parent_tool())
}

/// Window of the parent tool that `reclaim_foreground` last found in front
/// (0 = none).
static PARENT_TOOL_HWND: AtomicIsize = AtomicIsize::new(0);

/// True while the parent tool found by [`reclaim_foreground`] is still the
/// foreground window. It turns false as soon as the tool closes or anything
/// else gets focus, which is how the hook knows to swallow keys again.
pub fn parent_tool_active() -> bool {
    let tool = PARENT_TOOL_HWND.load(Ordering::SeqCst);
    tool != 0 && unsafe { GetForegroundWindow().0 as isize == tool }
}

/// Releases any cursor clip (so the mouse can reach a parent tool, possibly
/// on another monitor).
pub fn release_cursor_clip() {
    unsafe {
        let _ = ClipCursor(None);
    }
}

/// Takes the foreground back for `hwnd`. If a shell surface (Start/Search
/// panel etc.) is in front, it is closed first with an Esc tagged with
/// [`OWN_INPUT_MAGIC`] (so our hook lets it through). Waits up to `timeout`
/// for the app to really be in front. Returns `(foreground exe, class, ok)`
/// describing what was in front before.
///
/// If a parent tool ([`is_parent_tool`]) is in front it is left alone: our
/// window drops out of the topmost band, is placed just behind the tool, and
/// the call returns `ok = false` immediately.
pub fn reclaim_foreground(hwnd: isize, timeout: std::time::Duration) -> (String, String, bool) {
    let fg = unsafe { GetForegroundWindow() };
    let (exe, class) = window_info(fg);
    if is_parent_tool(&exe) {
        let tool = fg.0 as isize;
        if PARENT_TOOL_HWND.swap(tool, Ordering::SeqCst) != tool {
            set_topmost(hwnd, false);
            // Dropping topmost puts us above all normal windows, so move us
            // directly behind the tool (only our own window is touched, which
            // also works when the tool is elevated).
            unsafe {
                let _ = SetWindowPos(
                    HWND(hwnd as *mut _),
                    fg,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        return (exe, class, false);
    }
    PARENT_TOOL_HWND.store(0, Ordering::SeqCst);
    if is_shell_surface(&exe, &class) {
        inject_own_key(0x1B);
    }
    let start = std::time::Instant::now();
    loop {
        force_foreground(hwnd);
        if is_foreground(hwnd) || start.elapsed() >= timeout {
            return (exe, class, is_foreground(hwnd));
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Executable file name (e.g. `SearchHost.exe`) and window class of `fg`.
/// Empty strings when unknown.
fn window_info(fg: HWND) -> (String, String) {
    unsafe {
        if fg.0.is_null() {
            return (String::new(), String::new());
        }
        let mut class = [0u16; 128];
        let n = GetClassNameW(fg, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..n]);
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        let mut exe = String::new();
        if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            let mut buf = [0u16; 520];
            let mut len = buf.len() as u32;
            if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
                .is_ok()
            {
                let full = String::from_utf16_lossy(&buf[..len as usize]);
                exe = full.rsplit('\\').next().unwrap_or("").to_string();
            }
            let _ = CloseHandle(h);
        }
        (exe, class)
    }
}

static ORIGINAL_WNDPROC: AtomicIsize = AtomicIsize::new(0);

/// Subclasses `hwnd` so keyboard menu mode can never start: `WM_SYSCOMMAND`
/// with `SC_KEYMENU` (Alt / F10 / Alt+Space) and `SC_TASKLIST` (Ctrl+Esc)
/// are dropped. Their modal menu loops would freeze the main loop if a key
/// ever slipped past the hook. Call once, from the window's thread.
pub fn block_menu_mode(hwnd: isize) {
    unsafe {
        let old = SetWindowLongPtrW(
            HWND(hwnd as *mut _),
            GWLP_WNDPROC,
            menu_blocking_wndproc as *const () as isize,
        );
        ORIGINAL_WNDPROC.store(old, Ordering::SeqCst);
    }
}

unsafe extern "system" fn menu_blocking_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_SYSCOMMAND {
        let cmd = (wparam.0 & 0xFFF0) as u32;
        if cmd == SC_KEYMENU || cmd == SC_TASKLIST {
            return LRESULT(0);
        }
    }
    let old = ORIGINAL_WNDPROC.load(Ordering::SeqCst);
    // SAFETY: `old` is the window procedure we replaced (never 0 here).
    let old: WNDPROC = std::mem::transmute::<isize, WNDPROC>(old);
    CallWindowProcW(old, hwnd, msg, wparam, lparam)
}

/// Converts a (possibly 0xE0-extended) keyboard scancode to a virtual-key
/// code (used when a key reaches the window directly).
pub fn scancode_to_vk(scancode: u32) -> u32 {
    unsafe { MapVirtualKeyW(scancode, MAPVK_VSC_TO_VK_EX) & 0xFF }
}

/// Shows a blocking error message box (used before exiting on fatal errors,
/// never while the event loop is running).
pub fn error_box(text: &str) {
    let text = windows::core::HSTRING::from(text);
    let title = windows::core::HSTRING::from("ToyBox Smash");
    unsafe {
        MessageBoxW(
            HWND::default(),
            &text,
            &title,
            MB_OK | MB_ICONERROR | MB_TOPMOST,
        );
    }
}

/// Accessibility settings saved before we changed them.
struct SavedAccessibility {
    sticky: STICKYKEYS,
    filter: FILTERKEYS,
    toggle: TOGGLEKEYS,
}

// SAFETY: plain-old-data Win32 structs without pointers.
unsafe impl Send for SavedAccessibility {}

static SAVED_ACCESSIBILITY: Mutex<Option<SavedAccessibility>> = Mutex::new(None);

const NO_PERSIST: SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);

/// Disables the Sticky/Filter/Toggle Keys hotkeys (Shift x5, holding right
/// Shift, holding NumLock) so their popups cannot appear while locked. The
/// change is not persisted (fWinIni = 0); call
/// [`restore_accessibility_hotkeys`] to undo.
pub fn disable_accessibility_hotkeys() {
    let Ok(mut saved) = SAVED_ACCESSIBILITY.lock() else {
        return;
    };
    if saved.is_some() {
        return;
    }
    unsafe {
        let mut sticky = STICKYKEYS {
            cbSize: std::mem::size_of::<STICKYKEYS>() as u32,
            ..Default::default()
        };
        let mut filter = FILTERKEYS {
            cbSize: std::mem::size_of::<FILTERKEYS>() as u32,
            ..Default::default()
        };
        let mut toggle = TOGGLEKEYS {
            cbSize: std::mem::size_of::<TOGGLEKEYS>() as u32,
            ..Default::default()
        };
        let ok_s = SystemParametersInfoW(
            SPI_GETSTICKYKEYS,
            sticky.cbSize,
            Some(&mut sticky as *mut _ as *mut _),
            NO_PERSIST,
        )
        .is_ok();
        let ok_f = SystemParametersInfoW(
            SPI_GETFILTERKEYS,
            filter.cbSize,
            Some(&mut filter as *mut _ as *mut _),
            NO_PERSIST,
        )
        .is_ok();
        let ok_t = SystemParametersInfoW(
            SPI_GETTOGGLEKEYS,
            toggle.cbSize,
            Some(&mut toggle as *mut _ as *mut _),
            NO_PERSIST,
        )
        .is_ok();
        if !(ok_s && ok_f && ok_t) {
            return;
        }
        *saved = Some(SavedAccessibility {
            sticky,
            filter,
            toggle,
        });

        // Only touch features that are currently off (never disturb a parent
        // who actually uses them).
        if sticky.dwFlags.0 & SKF_STICKYKEYSON.0 == 0 {
            let mut s = sticky;
            s.dwFlags = STICKYKEYS_FLAGS(s.dwFlags.0 & !(SKF_HOTKEYACTIVE.0 | SKF_CONFIRMHOTKEY.0));
            let _ = SystemParametersInfoW(
                SPI_SETSTICKYKEYS,
                s.cbSize,
                Some(&mut s as *mut _ as *mut _),
                NO_PERSIST,
            );
        }
        if filter.dwFlags & FKF_FILTERKEYSON == 0 {
            let mut f = filter;
            f.dwFlags &= !FKF_HOTKEYACTIVE;
            let _ = SystemParametersInfoW(
                SPI_SETFILTERKEYS,
                f.cbSize,
                Some(&mut f as *mut _ as *mut _),
                NO_PERSIST,
            );
        }
        if toggle.dwFlags & TKF_TOGGLEKEYSON == 0 {
            let mut t = toggle;
            t.dwFlags &= !TKF_HOTKEYACTIVE;
            let _ = SystemParametersInfoW(
                SPI_SETTOGGLEKEYS,
                t.cbSize,
                Some(&mut t as *mut _ as *mut _),
                NO_PERSIST,
            );
        }
    }
}

/// Restores the accessibility settings saved by
/// [`disable_accessibility_hotkeys`]. Safe to call any time (also from the
/// panic hook: it never blocks on the lock).
pub fn restore_accessibility_hotkeys() {
    let Ok(mut saved) = SAVED_ACCESSIBILITY.try_lock() else {
        return;
    };
    if let Some(mut s) = saved.take() {
        unsafe {
            let _ = SystemParametersInfoW(
                SPI_SETSTICKYKEYS,
                s.sticky.cbSize,
                Some(&mut s.sticky as *mut _ as *mut _),
                NO_PERSIST,
            );
            let _ = SystemParametersInfoW(
                SPI_SETFILTERKEYS,
                s.filter.cbSize,
                Some(&mut s.filter as *mut _ as *mut _),
                NO_PERSIST,
            );
            let _ = SystemParametersInfoW(
                SPI_SETTOGGLEKEYS,
                s.toggle.cbSize,
                Some(&mut s.toggle as *mut _ as *mut _),
                NO_PERSIST,
            );
        }
    }
}

/// Last-resort release used by the panic hook: stop swallowing, unhook,
/// restore accessibility and free the cursor. Never blocks.
pub fn emergency_release() {
    LOCKED.store(false, Ordering::SeqCst);
    unsafe {
        remove_hook();
        let tid = HOOK_THREAD.load(Ordering::SeqCst);
        if tid != 0 {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        let _ = ClipCursor(None);
    }
    restore_accessibility_hotkeys();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_surfaces() {
        assert!(is_shell_surface(
            "SearchHost.exe",
            "Windows.UI.Core.CoreWindow"
        ));
        assert!(is_shell_surface("StartMenuExperienceHost.exe", ""));
        assert!(is_shell_surface("explorer.exe", "Shell_TrayWnd"));
        assert!(is_shell_surface(
            "explorer.exe",
            "XamlExplorerHostIslandWindow"
        ));
        assert!(!is_shell_surface(
            "WindowsTerminal.exe",
            "CASCADIA_HOSTING_WINDOW_CLASS"
        ));
        assert!(!is_shell_surface("notepad.exe", "Notepad"));
        assert!(!is_shell_surface("explorer.exe", "CabinetWClass"));
    }

    #[test]
    fn parent_tools() {
        assert!(matches_parent_tool("taskmgr.exe", None));
        assert!(matches_parent_tool("TaskMgr.EXE", None));
        assert!(matches_parent_tool("TaskSlinger.exe", None));
        assert!(!matches_parent_tool("notepad.exe", None));
        assert!(!matches_parent_tool("taskmgr", None));
        assert!(!matches_parent_tool("", None));
        assert!(matches_parent_tool("Notepad.exe", Some("notepad.exe")));
        assert!(!matches_parent_tool("calc.exe", Some("notepad.exe")));
        assert!(!is_parent_tool(""));
        assert!(is_parent_tool("TASKMGR.EXE"));
    }

    #[test]
    fn modifier_bits() {
        assert_eq!(modifier_bit(0xA0), Some(0));
        assert_eq!(modifier_bit(0xA3), Some(3));
        assert_eq!(modifier_bit(0x5C), Some(7));
        assert_eq!(modifier_bit(0x41), None);
    }
}

/// Regression test for the lock-breaking bug: with winit's default raw-input
/// keyboard registration, Windows does not call our low-level hook while our
/// own window is foreground. Opens a small window and steals focus briefly,
/// so it is `#[ignore]`d; run with `cargo test -- --ignored hook_`.
#[cfg(test)]
mod hook_foreground_tests {
    use super::*;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::time::Duration;
    use winit::platform::pump_events::EventLoopExtPumpEvents;
    use winit::platform::windows::EventLoopBuilderExtWindows;

    #[test]
    #[ignore]
    fn hook_called_while_own_window_is_foreground() {
        let mut el = winit::event_loop::EventLoopBuilder::<()>::with_user_event()
            .with_any_thread(true)
            .build()
            .unwrap();
        el.listen_device_events(winit::event_loop::DeviceEvents::Never);
        let hook = KioskHook::install(|_| {}).unwrap();
        assert!(
            hook_self_check(Duration::from_millis(300)),
            "hook not called at all"
        );
        let w = winit::window::WindowBuilder::new()
            .with_inner_size(winit::dpi::PhysicalSize::new(200, 150))
            .build(&el)
            .unwrap();
        let hwnd = match w.window_handle().unwrap().as_raw() {
            RawWindowHandle::Win32(h) => h.hwnd.get(),
            _ => unreachable!(),
        };
        let pump = |el: &mut winit::event_loop::EventLoop<()>| {
            for _ in 0..30 {
                let _ = el.pump_events(Some(Duration::from_millis(10)), |_, _| {});
            }
        };
        pump(&mut el);
        force_foreground(hwnd);
        pump(&mut el);
        let foreground = is_foreground(hwnd);
        let ok = hook_self_check(Duration::from_millis(300));
        set_topmost(hwnd, false);
        drop(w);
        pump(&mut el);
        drop(hook);
        assert!(foreground, "test window did not become foreground");
        assert!(ok, "hook not called while our window is foreground");
    }
}
