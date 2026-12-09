#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(non_snake_case, static_mut_refs)]

//! RBTray 的 Rust 版主程序。
//!
//! 一个隐藏窗口做「托盘总管」：标题栏右键（或 Ctrl+Alt+↓）把窗口收进托盘，
//! 左键图标还原，右键图标出菜单。钩子逻辑在 RBHook.dll 里，本程序只负责
//! 注册钩子、维护 64 个托盘槽位、以及「关闭后图标残留」的异步复查。

use std::ffi::c_void;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, DeleteObject, COLOR_WINDOW, HBRUSH,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_CONTROL, VK_DOWN,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NIM_SETVERSION, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const NAME: &str = "RBTrayHook";
const MAXTRAYITEMS: usize = 64;

const WM_ADDTRAY: u32 = 0x0401;
const WM_REMTRAY: u32 = 0x0402;
const WM_REFRTRAY: u32 = 0x0403;
const WM_TRAYCMD: u32 = 0x0404;

const IDM_RESTORE: usize = 0x1001;
const IDM_CLOSE: usize = 0x1002;
const IDM_EXIT: usize = 0x1003;
const IDM_ABOUT: usize = 0x1004;

const CLOSE_POLL_TIMER: usize = 0x2000;
const CLOSE_POLL_MS: u32 = 200;
const CLOSE_POLL_MAX: i32 = 150; // 上限 30 秒

/// NOTIFYICON_VERSION_4 的回调事件号（避免依赖外壳头里的宏）
const NIN_SELECT_V4: u32 = 0x0400;
const NIN_KEYSELECT_V4: u32 = 0x0401;

struct State {
    hlib: HMODULE,
    hwnd: HWND,
    items: [HWND; MAXTRAYITEMS],
    for_menu: HWND,
    close_pending: u64,
    close_ticks: i32,
    taskbar_created: u32,
}

static mut ST: *mut State = std::ptr::null_mut();

unsafe fn st<'a>() -> &'a mut State {
    &mut *ST
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 主程序所在目录：DLL 必须和 exe 放在一起，不能靠 PATH 碰运气。
fn exe_dir() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

fn dll_path() -> std::path::PathBuf {
    exe_dir().join("RBHook.dll")
}

/// SetWindowsHookEx 的失败码：注册失败时要原样报出来，不然只能靠猜。
static mut HOOK_ERR: u32 = 0;

fn msgbox(text: &str, icon: u32) {
    unsafe {
        let t = wide(text);
        let c = wide("RBTray");
        MessageBoxW(
            std::ptr::null_mut(),
            t.as_ptr(),
            c.as_ptr(),
            MB_OK | icon | MB_TOPMOST,
        );
    }
}

fn index_of(items: &[HWND], hwnd: HWND) -> Option<usize> {
    if hwnd.is_null() {
        return None;
    }
    items.iter().position(|h| *h == hwnd)
}

// ── 托盘图标 ─────────────────────────────────────────────────────────

/// GetClassLongPtrW 在 32 位上不存在（宏映射到 GetClassLongW），这里按位数分派。
#[cfg(target_arch = "x86")]
unsafe fn class_icon(hwnd: HWND, index: i32) -> HICON {
    GetClassLongW(hwnd, index) as HICON
}

#[cfg(not(target_arch = "x86"))]
unsafe fn class_icon(hwnd: HWND, index: i32) -> HICON {
    GetClassLongPtrW(hwnd, index) as HICON
}

unsafe fn window_icon(hwnd: HWND) -> HICON {
    let small = SendMessageW(hwnd, WM_GETICON, ICON_SMALL as usize, 0) as HICON;
    if !small.is_null() {
        return small;
    }
    let big = SendMessageW(hwnd, WM_GETICON, ICON_BIG as usize, 0) as HICON;
    if !big.is_null() {
        return big;
    }
    let cls_small = class_icon(hwnd, GCLP_HICONSM);
    if !cls_small.is_null() {
        return cls_small;
    }
    let cls_big = class_icon(hwnd, GCLP_HICON);
    if !cls_big.is_null() {
        return cls_big;
    }
    if !APP_ICON.is_null() {
        return APP_ICON;
    }
    LoadIconW(std::ptr::null_mut(), IDI_WINLOGO as usize as *const u16)
}

// ── 图标：运行时画一张，免得依赖资源文件 ─────────────────────────────

static mut APP_ICON: HICON = std::ptr::null_mut();
/// 实际注册成功的热键（Ctrl+Alt+↓ 被占用时退到 Ctrl+Alt+M）
static mut HOTKEY_LABEL: &str = "";
const ICON_PX: i32 = 32;

fn in_round_rect(x: i32, y: i32, w: i32, h: i32, r: i32) -> bool {
    let cx = x.clamp(r, w - 1 - r);
    let cy = y.clamp(r, h - 1 - r);
    let dx = (x - cx) as f32;
    let dy = (y - cy) as f32;
    dx * dx + dy * dy <= (r * r) as f32
}

/// 深蓝圆角方块 + 白色下箭头（「收进托盘」的意思）。
unsafe fn make_icon() -> HICON {
    let w = ICON_PX;
    let h = ICON_PX;
    let mut pixels = vec![0u32; (w * h) as usize];
    for y in 0..h {
        for x in 0..w {
            if !in_round_rect(x, y, w, h, 7) {
                continue;
            }
            let mut color: u32 = 0xFFD9_7A2B; // BGRA: 蓝底
            let stem = (13..=18).contains(&x) && (7..=17).contains(&y);
            let head = (17..=26).contains(&y) && {
                let half = (y - 17 + 2).min(10);
                (16 - half..=16 + half).contains(&x)
            };
            if stem || head {
                color = 0xFFFF_FFFF; // 白
            }
            // CreateBitmap 的位图是自下而上存的
            pixels[((h - 1 - y) * w + x) as usize] = color;
        }
    }

    let color = CreateBitmap(w, h, 1, 32, pixels.as_ptr() as *const c_void);
    if color.is_null() {
        return std::ptr::null_mut();
    }
    let mask = CreateBitmap(w, h, 1, 1, std::ptr::null());
    let mut ii: ICONINFO = std::mem::zeroed();
    ii.fIcon = 1;
    ii.hbmColor = color;
    ii.hbmMask = mask;
    let icon = CreateIconIndirect(&ii);
    let _ = DeleteObject(color);
    let _ = DeleteObject(mask);
    icon
}

unsafe fn nid(slot: usize) -> NOTIFYICONDATAW {
    let mut n: NOTIFYICONDATAW = std::mem::zeroed();
    n.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    n.hWnd = st().hwnd;
    n.uID = slot as u32;
    n
}

unsafe fn add_to_tray(slot: usize) -> bool {
    let s = st();
    let mut n = nid(slot);
    n.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    n.uCallbackMessage = WM_TRAYCMD;
    n.hIcon = window_icon(s.items[slot]);
    // x86 下 NOTIFYICONDATAW 是 packed(1)，取字段引用会触发未对齐错误，这里用裸指针写入
    GetWindowTextW(s.items[slot], std::ptr::addr_of_mut!(n.szTip) as *mut u16, 128);
    n.Anonymous.uVersion = 4; // NOTIFYICON_VERSION_4
    if Shell_NotifyIconW(NIM_ADD, &n) == 0 {
        return false;
    }
    // 版本协商失败不算致命：回调那边两种参数布局都认
    let _ = Shell_NotifyIconW(NIM_SETVERSION, &n);
    true
}

unsafe fn add_window_to_tray(hwnd: HWND) -> bool {
    let slot = match index_of(&st().items, std::ptr::null_mut()) {
        Some(i) => i,
        None => return false,
    };
    st().items[slot] = hwnd;
    add_to_tray(slot)
}

unsafe fn remove_from_tray(slot: usize) -> bool {
    let n = nid(slot);
    Shell_NotifyIconW(NIM_DELETE, &n) != 0
}

unsafe fn remove_window_from_tray(hwnd: HWND) -> bool {
    let slot = match index_of(&st().items, hwnd) {
        Some(i) => i,
        None => return false,
    };
    if !remove_from_tray(slot) {
        return false;
    }
    st().items[slot] = std::ptr::null_mut();
    true
}

unsafe fn minimize_to_tray(hwnd: HWND) {
    let mut target = hwnd;
    // MDI 子窗口不接
    if (GetWindowLongPtrW(target, GWL_EXSTYLE) as u32) & WS_EX_MDICHILD != 0 {
        return;
    }
    // Office 这类程序的「最小化按钮」在子窗口上
    if (GetWindowLongPtrW(target, GWL_STYLE) as u32) & WS_CHILD != 0 {
        target = GetAncestor(target, GA_ROOT);
        if target.is_null() {
            return;
        }
    }

    // 先隐藏再加图标：ShowWindow 期间可能触发刷新，顺序反了会刚加就删
    ShowWindow(target, SW_HIDE);
    if index_of(&st().items, target).is_none() && !add_window_to_tray(target) {
        ShowWindow(target, SW_SHOW);
        SetForegroundWindow(target);
    }
}

unsafe fn restore_from_tray(hwnd: HWND) {
    // 被最小化的用 SW_RESTORE；直接 SW_SHOW 会留下一个「还最小化着」的任务栏按钮
    if IsIconic(hwnd) != 0 {
        ShowWindow(hwnd, SW_RESTORE);
    } else {
        ShowWindow(hwnd, SW_SHOW);
    }
    SetForegroundWindow(hwnd);
    remove_window_from_tray(hwnd);
}

unsafe fn close_from_tray(hwnd: HWND) {
    // PostMessage 而不是 SendMessage：有的程序退出时会弹「是否保存」阻塞
    PostMessageW(hwnd, WM_CLOSE, 0, 0);
    if let Some(slot) = index_of(&st().items, hwnd) {
        let s = st();
        s.close_pending |= 1u64 << slot;
        s.close_ticks = 0;
        SetTimer(s.hwnd, CLOSE_POLL_TIMER, CLOSE_POLL_MS, Some(close_poll));
    }
}

unsafe fn refresh_in_tray(hwnd: HWND) {
    let slot = match index_of(&st().items, hwnd) {
        Some(i) => i,
        None => return,
    };
    // 窗口没了，或者又变可见了（用户取消了关闭），就撤图标
    if IsWindow(hwnd) == 0 || IsWindowVisible(hwnd) != 0 {
        remove_window_from_tray(hwnd);
        return;
    }
    let mut n = nid(slot);
    n.uFlags = NIF_TIP;
    GetWindowTextW(hwnd, std::ptr::addr_of_mut!(n.szTip) as *mut u16, 128);
    Shell_NotifyIconW(NIM_MODIFY, &n);
}

/// 只复查「已请求关闭」的槽位；清零或到上限就杀 timer，绝不常驻轮询。
unsafe extern "system" fn close_poll(_hwnd: HWND, _msg: u32, timer: usize, _t: u32) {
    let s = st();
    for i in 0..MAXTRAYITEMS {
        if s.close_pending & (1u64 << i) == 0 {
            continue;
        }
        if s.items[i].is_null() {
            s.close_pending &= !(1u64 << i);
            continue;
        }
        refresh_in_tray(s.items[i]);
        if s.items[i].is_null() {
            s.close_pending &= !(1u64 << i);
        }
    }
    s.close_ticks += 1;
    if s.close_pending == 0 || s.close_ticks >= CLOSE_POLL_MAX {
        KillTimer(s.hwnd, timer);
        s.close_pending = 0;
        s.close_ticks = 0;
    }
}

// ── 菜单与关于 ───────────────────────────────────────────────────────

unsafe fn execute_menu() {
    let s = st();
    let menu = CreatePopupMenu();
    if menu.is_null() {
        msgbox("创建菜单失败。", MB_ICONERROR);
        return;
    }
    let about = wide("关于 RBTray");
    let exit = wide("退出 RBTray");
    let close = wide("关闭窗口");
    let restore = wide("还原窗口");
    AppendMenuW(menu, MF_STRING, IDM_ABOUT, about.as_ptr());
    AppendMenuW(menu, MF_STRING, IDM_EXIT, exit.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, IDM_CLOSE, close.as_ptr());
    AppendMenuW(menu, MF_STRING, IDM_RESTORE, restore.as_ptr());

    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    // 不先抢前台，菜单会点不掉
    SetForegroundWindow(s.hwnd);
    TrackPopupMenu(
        menu,
        TPM_LEFTBUTTON | TPM_RIGHTBUTTON | TPM_RIGHTALIGN | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        0,
        s.hwnd,
        std::ptr::null(),
    );
    PostMessageW(s.hwnd, WM_USER, 0, 0);
    DestroyMenu(menu);
}

unsafe fn show_about() {
    let hk = if HOTKEY_LABEL.is_empty() {
        "（热键被占用，未启用）"
    } else {
        HOTKEY_LABEL
    };
    let body = format!(
        "RBTray 5.0（Rust 重写）\n\n\
         右键点击窗口的最小化按钮 → 收进托盘\n\
         按住 Shift 右键点击标题栏 → 同上\n\
         {hk} → 把前台窗口收进托盘\n\n\
         托盘图标左键还原，右键出菜单。\n\n\
         许可证：GPL-2.0-or-later"
    );
    msgbox(&body, MB_ICONINFORMATION);
}

// ── 主窗口消息 ───────────────────────────────────────────────────────

unsafe extern "system" fn hook_wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = wp & 0xFFFF;
            match id {
                IDM_RESTORE => {
                    restore_from_tray(st().for_menu);
                }
                IDM_CLOSE => {
                    close_from_tray(st().for_menu);
                }
                IDM_ABOUT => {
                    show_about();
                }
                IDM_EXIT => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_ADDTRAY => {
            minimize_to_tray(lp as HWND);
            0
        }
        WM_REMTRAY => {
            restore_from_tray(lp as HWND);
            0
        }
        WM_REFRTRAY => {
            refresh_in_tray(lp as HWND);
            0
        }
        WM_TRAYCMD => {
            // VERSION 4 把 uID 放在 LOWORD、事件放在 HIWORD，坐标塞进 lParam；
            // 旧协议才是 wParam=uID、lParam=消息。两种都认，免得版本协商失败就全哑。
            let lo = (wp & 0xFFFF) as usize;
            let hi = ((wp >> 16) & 0xFFFF) as u32;
            let (slot, ev) = if hi != 0 {
                (lo, hi)
            } else {
                (wp as usize, lp as u32)
            };
            if slot < MAXTRAYITEMS {
                let target = st().items[slot];
                if target.is_null() {
                    return 0;
                }
                if ev == NIN_SELECT_V4 || ev == NIN_KEYSELECT_V4 {
                    restore_from_tray(target);
                } else if ev == WM_CONTEXTMENU || ev == WM_RBUTTONUP {
                    st().for_menu = target;
                    execute_menu();
                }
            }
            0
        }
        WM_HOTKEY => {
            // 不再要求窗口有最小化按钮：对话框、无边框窗口也该能收
            let fg = GetForegroundWindow();
            if !fg.is_null() && fg != st().hwnd {
                let style = GetWindowLongPtrW(fg, GWL_STYLE) as u32;
                if style & WS_CHILD == 0 {
                    minimize_to_tray(fg);
                }
            }
            0
        }
        WM_DESTROY => {
            for i in 0..MAXTRAYITEMS {
                if !st().items[i].is_null() {
                    restore_from_tray(st().items[i]);
                }
            }
            unregister_hook();
            PostQuitMessage(0);
            0
        }
        _ => {
            if msg == st().taskbar_created && msg != 0 {
                // 资源管理器重启后图标全丢，重挂一遍
                for i in 0..MAXTRAYITEMS {
                    if !st().items[i].is_null() {
                        add_to_tray(i);
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
    }
}

// ── 钩子 DLL ─────────────────────────────────────────────────────────

type HookFn = unsafe extern "C" fn(HMODULE) -> i32;
type UnhookFn = unsafe extern "C" fn();

unsafe fn get_export(name: &[u8]) -> Option<*const c_void> {
    let addr = GetProcAddress(st().hlib, name.as_ptr())?;
    Some(addr as usize as *const c_void)
}

unsafe fn register_hook() -> bool {
    match get_export(b"RegisterHook\0") {
        Some(p) => {
            let f: HookFn = std::mem::transmute(p);
            let ok = f(st().hlib) != 0;
            HOOK_ERR = if ok { 0 } else { GetLastError() };
            ok
        }
        None => {
            HOOK_ERR = GetLastError();
            false
        }
    }
}

unsafe fn unregister_hook() {
    if st().hlib.is_null() {
        return;
    }
    if let Some(p) = get_export(b"UnRegisterHook\0") {
        let f: UnhookFn = std::mem::transmute(p);
        f();
    }
    FreeLibrary(st().hlib);
    st().hlib = std::ptr::null_mut();
}

// ── 自检 ─────────────────────────────────────────────────────────────

/// `--diag`：不建窗口、不驻留，只把加载与挂钩的真实错误码写成一份文本。
unsafe fn run_diag() {
    let dll = dll_path();
    let mut out = String::new();
    out.push_str(&format!("arch={}\n", std::env::consts::ARCH));
    out.push_str(&format!(
        "exe={}\n",
        std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    ));
    out.push_str(&format!("dll={}\nexists={}\n", dll.display(), dll.exists()));
    if let Ok(m) = std::fs::metadata(&dll) {
        out.push_str(&format!("dll_bytes={}\n", m.len()));
    }

    let dllw = wide(&dll.to_string_lossy());
    let hlib = LoadLibraryW(dllw.as_ptr());
    let load_err = GetLastError();
    out.push_str(&format!("LoadLibrary_ok={}\nload_error={}\n", !hlib.is_null(), load_err));

    if !hlib.is_null() {
        let reg = GetProcAddress(hlib, b"RegisterHook\0".as_ptr());
        out.push_str(&format!("RegisterHook_export={}\n", reg.is_some()));
        if let Some(fp) = reg {
            let f: HookFn = std::mem::transmute(fp as usize);
            let ok = f(hlib);
            out.push_str(&format!("RegisterHook_return={}\nhook_error={}\n", ok, GetLastError()));

            if let Some(up) = GetProcAddress(hlib, b"UnRegisterHook\0".as_ptr()) {
                let uf: UnhookFn = std::mem::transmute(up as usize);
                uf();
                out.push_str("UnRegisterHook=done\n");
            }
        }
        FreeLibrary(hlib);
    }

    let target = exe_dir().join("rbtray-diag.txt");

    // 热键：Ctrl+Alt+↓ 常被显卡驱动（旋转屏幕）占掉，这里如实报结果
    let probe_cls = wide("RBTrayDiagProbe");
    let mut wc: WNDCLASSW = std::mem::zeroed();
    wc.lpfnWndProc = Some(DefWindowProcW);
    wc.hInstance = GetModuleHandleW(std::ptr::null());
    wc.lpszClassName = probe_cls.as_ptr();
    let registered = RegisterClassW(&wc) != 0;
    let probe = if registered {
        CreateWindowExW(
            0,
            probe_cls.as_ptr(),
            probe_cls.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            wc.hInstance,
            std::ptr::null(),
        )
    } else {
        std::ptr::null_mut()
    };
    let (hk_ok, hk_err) = if probe.is_null() {
        (false, GetLastError())
    } else {
        let ok = RegisterHotKey(probe, 1, MOD_ALT | MOD_CONTROL, VK_DOWN as u32) != 0;
        let err = if ok { 0 } else { GetLastError() };
        if ok {
            UnregisterHotKey(probe, 1);
        }
        DestroyWindow(probe);
        (ok, err)
    };
    if registered {
        UnregisterClassW(probe_cls.as_ptr(), wc.hInstance);
    }
    out.push_str(&format!("hotkey_ctrl_alt_down_ok={hk_ok}\nhotkey_error={hk_err}\n"));

    let _ = std::fs::write(&target, &out);
    msgbox(
        &format!("自检结果已写到：\n{}", target.display()),
        MB_ICONINFORMATION,
    );
}

// ── 入口 ─────────────────────────────────────────────────────────────

fn main() {
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let args: Vec<String> = std::env::args().collect();
        let mut should_exit = false;
        let mut use_hook = true;
        for a in &args {
            if a == "--exit" {
                should_exit = true;
            }
            if a == "--no-hook" {
                use_hook = false;
            }
            if a == "--diag" {
                run_diag();
                return;
            }
        }

        let cls = wide(NAME);
        let existing = FindWindowW(cls.as_ptr(), cls.as_ptr());
        if !existing.is_null() {
            if should_exit {
                SendMessageW(existing, WM_CLOSE, 0, 0);
            } else {
                msgbox("RBTray 已在运行中。", MB_ICONINFORMATION);
            }
            return;
        }
        // --exit 时没有实例在跑，就没有可关的东西，别顺手起一个新的
        if should_exit {
            return;
        }

        let state = Box::new(State {
            hlib: std::ptr::null_mut(),
            hwnd: std::ptr::null_mut(),
            items: [std::ptr::null_mut(); MAXTRAYITEMS],
            for_menu: std::ptr::null_mut(),
            close_pending: 0,
            close_ticks: 0,
            taskbar_created: 0,
        });
        ST = Box::into_raw(state);

        if use_hook {
            let dll = dll_path();
            if !dll.exists() {
                msgbox(
                    &format!(
                        "找不到 {}\n\nRBHook.dll 必须和 RBTray.exe 放在同一个目录。",
                        dll.display()
                    ),
                    MB_ICONERROR,
                );
                return;
            }
            let dllw = wide(&dll.to_string_lossy());
            let hlib = LoadLibraryW(dllw.as_ptr());
            if hlib.is_null() {
                let e = GetLastError();
                msgbox(
                    &format!(
                        "加载 RBHook.dll 失败（错误 {e}）。\n\n{}\n\n若错误是 193/126，多半是位数不对：32 位 exe 配 32 位 dll。",
                        dll.display()
                    ),
                    MB_ICONERROR,
                );
                return;
            }
            st().hlib = hlib;
            if !register_hook() {
                let e = HOOK_ERR;
                msgbox(
                    &format!(
                        "安装鼠标钩子失败（错误 {e}）。\n\nDLL: {}\n\n把这段错误码发我，能直接定位。",
                        dll.display()
                    ),
                    MB_ICONERROR,
                );
                return;
            }
        }

        let mut wc: WNDCLASSW = std::mem::zeroed();
        wc.lpfnWndProc = Some(hook_wnd_proc);
        wc.hInstance = hinst;
        wc.hbrBackground = (COLOR_WINDOW + 1) as HBRUSH;
        APP_ICON = make_icon();
        wc.hIcon = APP_ICON;
        wc.lpszClassName = cls.as_ptr();
        if RegisterClassW(&wc) == 0 {
            msgbox("注册窗口类失败", MB_ICONERROR);
            return;
        }

        let hwnd = CreateWindowExW(
            0,
            cls.as_ptr(),
            cls.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            msgbox("创建窗口失败", MB_ICONERROR);
            return;
        }
        st().hwnd = hwnd;

        let taskbar = wide("TaskbarCreated");
        st().taskbar_created = RegisterWindowMessageW(taskbar.as_ptr());

        // Ctrl+Alt+↓ 常被显卡驱动占用，失败就退到 Ctrl+Alt+M
        let mut hotkey_label = "";
        for (label, vk) in [("Ctrl+Alt+↓", VK_DOWN as u32), ("Ctrl+Alt+M", 0x4D)] {
            if RegisterHotKey(hwnd, 0, MOD_ALT | MOD_CONTROL, vk) != 0 {
                hotkey_label = label;
                break;
            }
        }
        HOTKEY_LABEL = hotkey_label;
        if hotkey_label.is_empty() {
            msgbox(
                "注册热键失败：Ctrl+Alt+↓ 与 Ctrl+Alt+M 都被占用。\n\n托盘右键与标题栏右键仍可用。",
                MB_ICONWARNING,
            );
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !HOTKEY_LABEL.is_empty() {
            UnregisterHotKey(hwnd, 0);
        }
        let _ = msg.wParam;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_of_finds_slot_and_rejects_null() {
        let a = 1usize as HWND;
        let b = 2usize as HWND;
        let items = [std::ptr::null_mut(), a, b];
        assert_eq!(index_of(&items, a), Some(1));
        assert_eq!(index_of(&items, b), Some(2));
        assert_eq!(index_of(&items, 3usize as HWND), None);
        assert_eq!(index_of(&items, std::ptr::null_mut()), None);
    }
}
