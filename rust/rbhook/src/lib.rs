//! RBTray 的钩子 DLL。
//!
//! 由主程序 `SetWindowsHookEx` 挂进每个进程，只做两件事：
//! 1. 捕获标题栏「最小化按钮」上的右键（按住 Shift 时标题栏也算），通知主程序收进托盘；
//! 2. 捕获窗口显示/销毁，通知主程序刷新托盘图标。
//!
//! 这个 DLL 会被加载进别人的进程，所以回调里不分配内存、不 panic。

#![allow(non_snake_case)]

use std::sync::OnceLock;

use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_SHIFT};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const NAME: &str = "RBTrayHook";
const WM_ADDTRAY: u32 = 0x0401;
const WM_REFRTRAY: u32 = 0x0403;
/// 托盘区域被点了一下：wParam = 鼠标消息，lParam = 屏幕坐标（x 低 16 位）。
/// Windows 11 的新任务栏并不总把自己的托盘图标点击转成 WM_TRAYCMD 送回来，
/// 所以这里由钩子直接盯着托盘区的点击，交给主程序自己判断点没点到自家的图标。
const WM_TRAYHIT: u32 = 0x0405;

use std::sync::atomic::{AtomicU32, Ordering};
static HOOK_HITS: AtomicU32 = AtomicU32::new(0);
static LAST_MSG: AtomicU32 = AtomicU32::new(0);
static LAST_CODE: AtomicU32 = AtomicU32::new(0);
static LAST_HWND: AtomicU32 = AtomicU32::new(0);
static mut H_MOUSE_RAW: HHOOK = std::ptr::null_mut();
static mut H_WND_RAW: HHOOK = std::ptr::null_mut();
static mut LAST_HIT: HWND = std::ptr::null_mut();

/// 目标主窗口的类名/标题（UTF-16，进程内只构造一次）。
fn class_name() -> &'static [u16] {
    static NAME16: OnceLock<Vec<u16>> = OnceLock::new();
    NAME16.get_or_init(|| NAME.encode_utf16().chain(std::iter::once(0)).collect())
}

unsafe fn main_window() -> HWND {
    let n = class_name().as_ptr();
    FindWindowW(n, n)
}

/// 命中判定与通知：真实钩子和自测共用这一份。
///
/// 系统标题栏的右键走 WM_NCRBUTTON*，自绘外框的窗口没有非客户区，
/// 右键落在客户区上是 WM_RBUTTON*——两种都认。
#[no_mangle]
pub unsafe extern "C" fn HandleHit(msg: u32, hwnd: HWND, hitcode: u32, shift: BOOL) -> BOOL {
    let hit = hitcode == HTMINBUTTON || (hitcode == HTCAPTION && shift != 0);
    if !hit {
        return 0;
    }
    let down = msg == WM_NCRBUTTONDOWN || msg == WM_RBUTTONDOWN;
    let up = msg == WM_NCRBUTTONUP || msg == WM_RBUTTONUP;
    // 原版逻辑：按下只记窗口并吞掉，抬起且是同一个窗口才真的收进托盘。
    // 这样拖动/误按都不会收窗口，系统也不会弹出标题栏菜单。
    if down {
        LAST_HIT = hwnd;
        return 1;
    }
    if up {
        if LAST_HIT == hwnd {
            let top = main_window();
            if !top.is_null() {
                PostMessageW(top, WM_ADDTRAY, 0, hwnd as isize);
            }
        }
        LAST_HIT = std::ptr::null_mut();
        return 1;
    }
    0
}

/// 排查用：把钩子看到的东西记到 %TEMP%\rbtray-hook.log（点一次写一行）。
unsafe fn hook_trace(msg: u32, a: i32, b: i32, flag: bool) {
    use std::io::Write;
    let path = std::env::temp_dir().join("rbtray-hook.log");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 256 * 1024 {
            let _ = std::fs::remove_file(&path);
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "msg=0x{msg:04X} a={a} b={b} flag={flag}");
    }
}

/// 点在不在任务栏那条带子上。
///
/// 不能看窗口类名：Win11 的托盘是 XAML 岛，点在图标上的命中窗口是
/// `Windows.UI.Core.CoreWindow` 之类，顶层根本不是 `Shell_TrayWnd`。
/// 所以直接拿任务栏窗口的屏幕矩形做几何判断，稳。
unsafe fn on_taskbar(pt: POINT) -> bool {
    for class in ["Shell_TrayWnd", "Shell_SecondaryTrayWnd"] {
        let mut cls: [u16; 32] = [0; 32];
        for (i, c) in class.encode_utf16().enumerate() {
            cls[i] = c;
        }
        let h = FindWindowW(cls.as_ptr(), std::ptr::null());
        if h.is_null() {
            continue;
        }
        let mut r: RECT = std::mem::zeroed();
        if GetWindowRect(h, &mut r) == 0 {
            continue;
        }
        if pt.x >= r.left && pt.x < r.right && pt.y >= r.top && pt.y < r.bottom {
            return true;
        }
    }
    false
}

/// 自绘外框的窗口（游戏启动器、浏览器内核套壳这类）没有系统标题栏，
/// 最小化按钮是画在客户区里的，系统给过来的命中码只会是 HTCLIENT。
///
/// 只在「没有 WS_CAPTION」的顶层窗口上做补偿，普通窗口的客户区一律不碰：
/// - 按住 Shift 右键顶部一条 → 当最小化按钮；
/// - 不按 Shift 时只认右上角那一块（各家启动器的「—」都在这）。
unsafe fn frameless_top_button(hwnd: HWND, pt: POINT) -> bool {
    let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
    if style & WS_CHILD != 0 || style & WS_CAPTION == WS_CAPTION {
        return false;
    }
    let mut r: RECT = std::mem::zeroed();
    if GetWindowRect(hwnd, &mut r) == 0 {
        return false;
    }
    let dpi = GetDpiForWindow(hwnd);
    let scale = if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 };
    let band = (44.0 * scale) as i32;
    if pt.x < r.left || pt.x >= r.right || pt.y < r.top || pt.y >= r.top + band {
        return false;
    }
    let shift = ((GetKeyState(VK_SHIFT as i32) as u16) & 0x8000) != 0;
    if shift {
        return true;
    }
    let zone = ((110.0 * scale) as i32).max(60);
    pt.x >= r.right - zone
}

/// 标题栏右键：命中最小化按钮，或 Shift + 标题栏。
unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    HOOK_HITS.fetch_add(1, Ordering::Relaxed);
    if code >= 0 {
        let info = &*(lparam as *const MOUSEHOOKSTRUCT);
        let msg = wparam as u32;
        LAST_MSG.store(msg, Ordering::Relaxed);
        LAST_CODE.store(info.wHitTestCode as u32, Ordering::Relaxed);
        LAST_HWND.store(info.hwnd as u32, Ordering::Relaxed);
        if msg == WM_NCRBUTTONDOWN || msg == WM_NCRBUTTONUP {
            hook_trace(msg, info.wHitTestCode as i32, info.hwnd as i32, true);
            let mut hitcode = info.wHitTestCode as u32;
            if hitcode == HTCLIENT && frameless_top_button(info.hwnd, info.pt) {
                hitcode = HTMINBUTTON;
            }
            if hitcode != HTCLIENT {
                let shift = ((GetKeyState(VK_SHIFT as i32) as u16) & 0x8000) != 0;
                if HandleHit(msg, info.hwnd, hitcode, shift as BOOL) != 0 {
                    return 1;
                }
                // 没点中最小化按钮（右键点在别处）就别留着上次的记录
                LAST_HIT = std::ptr::null_mut();
            }
        } else if msg == WM_RBUTTONDOWN || msg == WM_RBUTTONUP {
            // 客户区右键：只有「自绘外框」的窗口才可能在顶部这一条里画了
            // 最小化按钮（游戏启动器、浏览器套壳都是这么做的）。
            if frameless_top_button(info.hwnd, info.pt) {
                if HandleHit(msg, info.hwnd, HTMINBUTTON, 1) != 0 {
                    return 1;
                }
            }
            LAST_HIT = std::ptr::null_mut();
        }

        // 托盘区的左/右键：自己报给主程序，不指望外壳替我们转。
        // 按下与抬起都报：按下时的图标位置才是用户看到的位置（点一下可能
        // 让外壳弹出/收起溢出面板，抬起时位置已经变了）。
        if msg == WM_LBUTTONDOWN
            || msg == WM_LBUTTONUP
            || msg == WM_RBUTTONDOWN
            || msg == WM_RBUTTONUP
        {
            let ok = on_taskbar(info.pt);
            hook_trace(msg, info.pt.x, info.pt.y, ok);
            if ok {
                let top = main_window();
                if !top.is_null() {
                    let packed = ((info.pt.y as usize) << 16) | (info.pt.x as usize & 0xFFFF);
                    let sent = PostMessageW(top, WM_TRAYHIT, msg as WPARAM, packed as LPARAM);
                    hook_trace(msg, top as i32, sent as i32, true);
                }
            }
        }
    }
    CallNextHookEx(H_MOUSE_RAW, code, wparam, lparam)
}

/// 窗口显示或销毁时刷新托盘图标。
unsafe extern "system" fn call_wnd_ret_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let msg = &*(lparam as *const CWPRETSTRUCT);
        let shown = msg.message == WM_WINDOWPOSCHANGED && {
            let pos = &*(msg.lParam as *const WINDOWPOS);
            pos.flags & SWP_SHOWWINDOW != 0
        };
        if shown || msg.message == WM_NCDESTROY {
            let top = main_window();
            if !top.is_null() {
                PostMessageW(top, WM_REFRTRAY, 0, msg.hwnd as isize);
            }
        }
    }
    CallNextHookEx(H_WND_RAW, code, wparam, lparam)
}

/// 由主程序调用：装上全局鼠标钩子与窗口消息钩子。
#[no_mangle]
pub unsafe extern "C" fn RegisterHook(module: HMODULE) -> BOOL {
    H_MOUSE_RAW = SetWindowsHookExW(WH_MOUSE, Some(mouse_proc), module, 0);
    H_WND_RAW = SetWindowsHookExW(WH_CALLWNDPROCRET, Some(call_wnd_ret_proc), module, 0);
    if H_MOUSE_RAW.is_null() || H_WND_RAW.is_null() {
        UnRegisterHook();
        return 0;
    }
    1
}

/// 由主程序调用：摘钩。主程序退出前必须调，否则钩子会吊着各进程。
#[no_mangle]
pub unsafe extern "C" fn UnRegisterHook() {
    if !H_MOUSE_RAW.is_null() {
        UnhookWindowsHookEx(H_MOUSE_RAW);
        H_MOUSE_RAW = std::ptr::null_mut();
    }
    if !H_WND_RAW.is_null() {
        UnhookWindowsHookEx(H_WND_RAW);
        H_WND_RAW = std::ptr::null_mut();
    }
}

/// 由主程序调用：钩子被调用过多少次（自测用）。
#[no_mangle]
pub extern "C" fn HookHits() -> u32 {
    HOOK_HITS.load(Ordering::Relaxed)
}

/// 由主程序调用：最近一次鼠标钩子的消息号与命中码，高位消息、低位命中码。
#[no_mangle]
pub extern "C" fn LastMouse() -> u64 {
    ((LAST_MSG.load(Ordering::Relaxed) as u64) << 32) | LAST_CODE.load(Ordering::Relaxed) as u64
}

#[no_mangle]
pub extern "C" fn LastHwnd() -> u32 {
    LAST_HWND.load(Ordering::Relaxed)
}
