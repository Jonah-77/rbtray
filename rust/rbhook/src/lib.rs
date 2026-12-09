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
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const NAME: &str = "RBTrayHook";
const WM_ADDTRAY: u32 = 0x0401;
const WM_REFRTRAY: u32 = 0x0403;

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

/// 标题栏右键：命中最小化按钮，或 Shift + 标题栏。
unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = &*(lparam as *const MOUSEHOOKSTRUCT);
        let msg = wparam as u32;
        if msg == WM_NCRBUTTONDOWN || msg == WM_NCRBUTTONUP {
            if info.wHitTestCode != HTCLIENT {
                let shift = ((GetKeyState(VK_SHIFT as i32) as u16) & 0x8000) != 0;
                let hit = info.wHitTestCode == HTMINBUTTON
                    || (info.wHitTestCode == HTCAPTION && shift);
                if hit {
                    if msg == WM_NCRBUTTONDOWN {
                        // 按下就收，和原版一致：吞掉之后系统不会再送抬起
                        LAST_HIT = info.hwnd;
                        let top = main_window();
                        if !top.is_null() {
                            PostMessageW(top, WM_ADDTRAY, 0, info.hwnd as isize);
                        }
                    } else if info.hwnd != LAST_HIT {
                        // 抬起落在别的窗口上算误触，先前的动作已经发生，这里只收拾状态
                    }
                    LAST_HIT = if msg == WM_NCRBUTTONUP {
                        std::ptr::null_mut()
                    } else {
                        LAST_HIT
                    };
                    return 1;
                }
                if msg == WM_NCRBUTTONUP {
                    LAST_HIT = std::ptr::null_mut();
                }
            }
        } else if msg == WM_RBUTTONDOWN || msg == WM_RBUTTONUP {
            LAST_HIT = std::ptr::null_mut();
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
