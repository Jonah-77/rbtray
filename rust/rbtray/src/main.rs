#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![allow(non_snake_case, static_mut_refs)]

//! RBTray 的 Rust 版主程序。
//!
//! 一个隐藏窗口做「托盘总管」：标题栏右键（或 Ctrl+Alt+↓）把窗口收进托盘，
//! 左键图标还原，右键图标出菜单。钩子逻辑在 RBHook.dll 里，本程序只负责
//! 注册钩子、维护 64 个托盘槽位、以及「关闭后图标残留」的异步复查。

use std::ffi::c_void;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::{MonitorFromPoint, GetMonitorInfoW, MONITORINFO, MONITOR_DEFAULTTONEAREST, UpdateWindow,
    GetStockObject, CreateFontW, SetBkMode, COLOR_BTNFACE, COLOR_WINDOW, DEFAULT_GUI_FONT, HBRUSH, HDC, HFONT, InvalidateRect,
    TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey,
 MOD_ALT, MOD_CONTROL, VK_DOWN,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconGetRect, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NIM_SETVERSION, NOTIFYICONDATAW, NOTIFYICONIDENTIFIER,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_ENUMERATE_SUB_KEYS, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD,
};

const NAME: &str = "RBTrayHook";
const MAXTRAYITEMS: usize = 64;

const WM_ADDTRAY: u32 = 0x0401;
// 钩子在托盘区抓到的点击（见 RBHook.dll）
const WM_TRAYHIT: u32 = 0x0405;

// 自测计数：右键链路每一步各走了几次
static ADDTRAY_RECV: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static ADD_FAIL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static ADD_OK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static ADD_ERR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static ADD_NULLICON: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static ADD_RETRIES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static TRAYCMD_RECV: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static TRAYCMD_LAST_EV: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static VERSION_OK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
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

/// 托盘回调事件号（避免依赖外壳头里的宏）
const NIN_SELECT_V4: u32 = 0x0400;
const NIN_KEYSELECT: u32 = 0x0401;

/// 单个被收窗口最多顺带藏几个附属顶层窗口
const MAX_COMPANIONS: usize = 4;

struct State {
    hlib: HMODULE,
    hwnd: HWND,
    items: [HWND; MAXTRAYITEMS],
    /// 收进托盘时一并藏起来的附属顶层窗口（游戏外框条、启动器贴片这类，
    /// 它们 owner 指向主窗口但自己是 WS_POPUP，不跟着隐藏就会在桌面上留个黑框）
    companions: [[HWND; MAX_COMPANIONS]; MAXTRAYITEMS],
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

/// 同目录里最新的一份钩子 DLL（`RBHook.dll` 或 `RBHook-*.dll`）。
fn newest_hook_dll() -> std::path::PathBuf {
    let dir = exe_dir();
    let mut best: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_ascii_lowercase();
            if !name.starts_with("rbhook") || !name.ends_with(".dll") {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            let Ok(t) = meta.modified() else { continue };
            if best.as_ref().map(|(bt, _)| t > *bt).unwrap_or(true) {
                best = Some((t, e.path()));
            }
        }
    }
    best.map(|(_, p)| p).unwrap_or_else(dll_path)
}

/// 真正给 SetWindowsHookEx 用的 DLL 路径。
///
/// 钩子 DLL 会被注入到每个进程里，进程一用上就把文件占住了，升级时覆盖不了；
/// 而且同名同路径的模块在进程里已经加载过，就算换了文件也还是跑旧代码。
/// 所以按内容哈希复制一份到 `%LOCALAPPDATA%\RBTray\hooks\<hash>\` 再加载：
/// 新版本一换哈希就是新路径，进程会重新加载新代码，旧文件也不用去抢。
fn hook_dll_path() -> std::path::PathBuf {
    // RBHook.dll 经常被已经注入过的进程占着、改不动，所以同目录里
    // RBHook*.dll 都算候选，取最新的那个。升级时把新 DLL 换个名字
    // （例如 RBHook-<版本>.dll）丢进去就能生效，不用重启 explorer。
    let src = newest_hook_dll();
    let Ok(bytes) = std::fs::read(&src) else {
        return src;
    };
    // FNV-1a 足够区分构建，不用拉哈希库
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes.iter() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= bytes.len() as u64;
    let tag = format!("{h:016x}");
    let Ok(local) = std::env::var("LOCALAPPDATA") else {
        return src;
    };
    let dir = std::path::PathBuf::from(local).join("RBTray").join("hooks").join(&tag);
    let dst = dir.join("RBHook.dll");
    if dst.is_file() {
        return dst;
    }
    if std::fs::create_dir_all(&dir).is_err() {
        return src;
    }
    match std::fs::copy(&src, &dst) {
        Ok(_) => dst,
        Err(_) => src,
    }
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

// ── 图标：直接用仓库里原版的 RBTray.ico ──────────────────────────────

static mut APP_ICON: HICON = std::ptr::null_mut();
/// 实际注册成功的热键（Ctrl+Alt+↓ 被占用时退到 Ctrl+Alt+M）
static mut HOTKEY_LABEL: &str = "";

// 托盘图标协议版本。原版 C++ 用的是 NOTIFYICON_VERSION == 3：
// wParam = 图标 uID，lParam = 事件（NIN_SELECT / WM_CONTEXTMENU / WM_MOUSEMOVE）。
// 我们照抄原版，默认 3；--ver=N 可现场改（0 = 不调 NIM_SETVERSION）。
static mut ICON_VER: u32 = 3;

// 最近一次由本地命中的托盘点击，用来压掉外壳随后送来的同一击
static mut LAST_LOCAL_TRAY: Option<std::time::Instant> = None;
/// 托盘按下时点在哪个槽位上（抬起时据此动手）
static mut HIT_DOWN: Option<usize> = None;
/// 「把图标设成常显」只尝试一次
static mut PROMOTE_DONE: bool = false;
/// 托盘点击是否由钩子自己判定并动手。默认关：Win11 溢出面板里，
/// Shell_NotifyIconGetRect 给回的是溢出箭头的位置，钩子会把「点小三角」错认成
/// 「点我们的图标」，所以托盘一律交给外壳回调（原版逻辑）。--hooktray 才开。
static mut HOOK_TRAY_ENABLED: bool = false;
/// 是否在启动时把图标提到可见区。默认关闭：Win11 把第三方图标收进
/// 托盘小三角（溢出面板）是正常形态，不该擅自改动系统设置。--promote 才开。
static mut PROMOTE_ON_START: bool = false;

const ORIGINAL_ICO: &[u8] = include_bytes!("../../../RBTray.ico");

/// 从 .ico 容器里挑最大的一张，交给 CreateIconFromResourceEx 变成 HICON。
/// 好处是不用资源编译器，也不依赖 exe 旁边有没有文件。
unsafe fn make_icon() -> HICON {
    let data = ORIGINAL_ICO;
    if data.len() < 22 || data[0] != 0 || data[1] != 0 || data[2] != 1 {
        return std::ptr::null_mut();
    }
    let count = u16::from_le_bytes([data[4], data[5]]) as usize;
    let mut best: (u32, u32, u32) = (0, 0, 0); // (面积, 偏移, 长度)
    for i in 0..count {
        let base = 6 + i * 16;
        if base + 16 > data.len() {
            break;
        }
        let w = if data[base] == 0 { 256 } else { data[base] as u32 };
        let h = if data[base + 1] == 0 { 256 } else { data[base + 1] as u32 };
        let len = u32::from_le_bytes([
            data[base + 8],
            data[base + 9],
            data[base + 10],
            data[base + 11],
        ]);
        let off = u32::from_le_bytes([
            data[base + 12],
            data[base + 13],
            data[base + 14],
            data[base + 15],
        ]);
        if (off + len) as usize <= data.len() && w * h > best.0 {
            best = (w * h, off, len);
        }
    }
    if best.2 == 0 {
        return std::ptr::null_mut();
    }
    CreateIconFromResourceEx(
        data.as_ptr().add(best.1 as usize),
        best.2,
        1, // fIcon
        0x0003_0000,
        0,
        0,
        LR_DEFAULTCOLOR,
    )
}

/// 往托盘流水账里追加一行（超过 64KB 就重来）。
unsafe fn log_tray_line(text: &str) {
    let f = exe_dir().join("rbtray-tray.log");
    if let Ok(meta) = std::fs::metadata(&f) {
        if meta.len() > 64 * 1024 {
            let _ = std::fs::remove_file(&f);
        }
    }
    if let Ok(mut fh) = std::fs::OpenOptions::new().create(true).append(true).open(&f) {
        use std::io::Write;
        let _ = fh.write_all(format!("{text}\n").as_bytes());
    }
}

/// 托盘回调流水账：谁点的、事件号多少、对应哪个窗口。
unsafe fn log_tray_event(uid: usize, ev: u32) {
    let slot = uid;
    let name = if slot < MAXTRAYITEMS {
        let h = st().items[slot];
        if h.is_null() {
            String::from("(空槽)")
        } else {
            let mut buf = [0u16; 260];
            let n = GetWindowTextW(h, buf.as_mut_ptr(), 260);
            String::from_utf16_lossy(&buf[..n.max(0) as usize])
        }
    } else {
        String::from("(越界)")
    };
    let line = format!("uid={uid} ev=0x{ev:04X} slot={slot} win={name}");
    log_tray_line(&line);
}

/// NOTIFYICONDATAW 的 V2 结构大小（到 dwInfoFlags 为止，952 字节）。
/// 原版 C++ 就是按这个尺寸调的 Shell_NotifyIcon，照抄——用新版全尺寸结构时
/// 有的外壳版本不会按我们期待的方式回推点击。
const NID_V2_SIZE: u32 = 952;

/// 把自己在 Win11「任务栏托盘」里的图标设为常显（IsPromoted = 1）。
///
/// Win11 默认把第三方托盘图标塞进「隐藏的图标」溢出面板里：那里的图标点下去
/// 外壳不发回调，用户看到的就是「程序没有图标 / 点了没反应」。这里改的是
/// 本程序自己的那条 NotifyIconSettings 记录（按 exe 路径匹配），只动自己，
/// 不碰别人的图标。
///
/// 返回：0 = 还没找到自己的记录（外壳还没写），1 = 已常显，2 = 刚改成常显。
unsafe fn promote_icon_once() -> u32 {
    let mut path = [0u16; 1024];
    let n = GetModuleFileNameW(std::ptr::null_mut(), path.as_mut_ptr(), path.len() as u32) as usize;
    if n == 0 {
        return 0;
    }
    let me = String::from_utf16_lossy(&path[..n]).to_lowercase();

    let root = wide("Control Panel\\NotifyIconSettings");
    let mut hkey: HKEY = std::ptr::null_mut();
    if RegOpenKeyExW(
        HKEY_CURRENT_USER,
        root.as_ptr(),
        0,
        KEY_ENUMERATE_SUB_KEYS | KEY_QUERY_VALUE,
        &mut hkey,
    ) != 0
    {
        return 0;
    }

    let want = wide("ExecutablePath");
    let promote = wide("IsPromoted");
    let mut changed = false;
    let mut found = false;
    let mut idx = 0u32;
    loop {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        let rc = RegEnumKeyExW(
            hkey,
            idx,
            name.as_mut_ptr(),
            &mut len,
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        if rc != 0 {
            break;
        }
        idx += 1;
        let mut sub: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(
            hkey,
            name.as_ptr(),
            0,
            KEY_QUERY_VALUE | KEY_SET_VALUE,
            &mut sub,
        ) != 0
        {
            continue;
        }
        let mut ty = 0u32;
        let mut buf = [0u16; 1024];
        let mut cb = (buf.len() * 2) as u32;
        let ok = RegQueryValueExW(
            sub,
            want.as_ptr(),
            std::ptr::null(),
            &mut ty,
            buf.as_mut_ptr() as *mut u8,
            &mut cb,
        ) == 0;
        if ok {
            let chars = (cb as usize / 2).saturating_sub(1).min(buf.len());
            let exe = String::from_utf16_lossy(&buf[..chars]).to_lowercase();
            if exe == me {
                found = true;
                let mut cur = 0u32;
                let mut cb2 = 4u32;
                let has = RegQueryValueExW(
                    sub,
                    promote.as_ptr(),
                    std::ptr::null(),
                    &mut ty,
                    &mut cur as *mut u32 as *mut u8,
                    &mut cb2,
                ) == 0;
                if !has || cur != 1 {
                    let one: u32 = 1;
                    if RegSetValueExW(
                        sub,
                        promote.as_ptr(),
                        0,
                        REG_DWORD,
                        &one as *const u32 as *const u8,
                        4,
                    ) == 0
                    {
                        changed = true;
                    }
                }
            }
        }
        RegCloseKey(sub);
    }
    RegCloseKey(hkey);
    if changed {
        2
    } else if found {
        1
    } else {
        0
    }
}

unsafe fn nid(slot: usize) -> NOTIFYICONDATAW {
    let mut n: NOTIFYICONDATAW = std::mem::zeroed();
    n.cbSize = NID_V2_SIZE;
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
    n.Anonymous.uVersion = ICON_VER;
    if n.hIcon.is_null() {
        ADD_NULLICON.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    SetLastError(0);
    // 托盘刚起来、Explorer 正忙的时候 NIM_ADD 会莫名失败，重试几次就好
    for attempt in 0..6u32 {
        if Shell_NotifyIconW(NIM_ADD, &n) != 0 {
            if attempt > 0 {
                ADD_RETRIES.store(attempt, std::sync::atomic::Ordering::Relaxed);
            }
            if Shell_NotifyIconW(NIM_SETVERSION, &n) != 0 {
                VERSION_OK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            // 「图标常显」默认不动：Win11 把第三方图标放进溢出面板（托盘小三角）
            // 是正常行为，只有显式 --promote 时才改（见 README）。
            if !PROMOTE_DONE && PROMOTE_ON_START {
                PROMOTE_DONE = true;
                if promote_icon_once() == 2 {
                    log_tray_line("promote: IsPromoted 0->1，重挂图标");
                    Shell_NotifyIconW(NIM_DELETE, &n);
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    if Shell_NotifyIconW(NIM_ADD, &n) != 0 {
                        Shell_NotifyIconW(NIM_SETVERSION, &n);
                    }
                }
            }
            return true;
        }
        ADD_ERR.store(GetLastError(), std::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    false
}

/// 屏幕坐标落在哪个槽位的托盘图标上（没点中返回 None）。
unsafe fn tray_slot_at(x: i32, y: i32) -> Option<usize> {
    let main = st().hwnd;
    if main.is_null() {
        return None;
    }
    for slot in 0..MAXTRAYITEMS {
        if st().items[slot].is_null() {
            continue;
        }
        let mut ident: NOTIFYICONIDENTIFIER = std::mem::zeroed();
        ident.cbSize = std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32;
        ident.hWnd = main;
        ident.uID = slot as u32;
        let mut r: RECT = std::mem::zeroed();
        if Shell_NotifyIconGetRect(&ident, &mut r) != 0 {
            continue;
        }
        // 图标矩形只有 48×48，手指/触控板落点常差几个像素，放宽 8px
        const PAD: i32 = 8;
        if x >= r.left - PAD && x < r.right + PAD && y >= r.top - PAD && y < r.bottom + PAD {
            return Some(slot);
        }
    }
    None
}

unsafe fn add_window_to_tray(hwnd: HWND) -> bool {
    // 注意：不能拿 index_of 找空位——它把 NULL 当「没有这个窗口」直接跳过
    let slot = match st().items.iter().position(|h| h.is_null()) {
        Some(i) => i,
        None => return false,
    };
    st().items[slot] = hwnd;
    if !add_to_tray(slot) {
        st().items[slot] = std::ptr::null_mut();
        return false;
    }
    // 图标顺序：外壳没给任何「追加到末尾」的接口，新收的必然出现在溢出面板最上面
    // （实测 uID 高低、删了重加都不影响——位置按图标第一次注册时定死）。
    // 所以这里只管挑空槽，顺序交给系统，用户想改就在面板里拖。
    true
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
    for i in 0..MAX_COMPANIONS {
        st().companions[slot][i] = std::ptr::null_mut();
    }
    true
}

static mut COMP_TARGET: HWND = std::ptr::null_mut();
static mut COMP_SLOT: usize = 0;
static mut COMP_N: usize = 0;

unsafe extern "system" fn comp_enum(hwnd: HWND, _l: LPARAM) -> i32 {
    if hwnd == COMP_TARGET || IsWindowVisible(hwnd) == 0 {
        return 1;
    }
    // 只看「owner 就是它」的顶层窗口：游戏自绘的外框条、启动器贴片都在这类里。
    // 真正的子窗口本来就跟着父窗口一起隐藏，不用管。
    if GetWindow(hwnd, GW_OWNER) != COMP_TARGET {
        return 1;
    }
    if COMP_N < MAX_COMPANIONS {
        st().companions[COMP_SLOT][COMP_N] = hwnd;
        COMP_N += 1;
    }
    1
}

unsafe fn hide_companions(target: HWND, slot: usize) {
    COMP_TARGET = target;
    COMP_SLOT = slot;
    COMP_N = 0;
    EnumWindows(Some(comp_enum), 0);
    for i in 0..COMP_N {
        let h = st().companions[slot][i];
        if !h.is_null() {
            ShowWindow(h, SW_HIDE);
        }
    }
}

unsafe fn show_companions(slot: usize) {
    for i in 0..MAX_COMPANIONS {
        let h = st().companions[slot][i];
        if !h.is_null() && IsWindow(h) != 0 {
            ShowWindow(h, SW_SHOWNA);
        }
        st().companions[slot][i] = std::ptr::null_mut();
    }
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
    if index_of(&st().items, target).is_none() {
        use std::sync::atomic::Ordering::Relaxed;
        if add_window_to_tray(target) {
            ADD_OK.fetch_add(1, Relaxed);
            let slot = index_of(&st().items, target).unwrap_or(0);
            log_tray_line(&format!("add ok slot=Some({slot}) win={target:?}"));
            hide_companions(target, slot);
        } else {
            ADD_FAIL.fetch_add(1, Relaxed);
            log_tray_line(&format!("add FAIL win={target:?}"));
            ShowWindow(target, SW_SHOW);
            SetForegroundWindow(target);
        }
    }
}

unsafe fn restore_from_tray(hwnd: HWND) {
    let slot = index_of(&st().items, hwnd);
    // 被最小化的用 SW_RESTORE；直接 SW_SHOW 会留下一个「还最小化着」的任务栏按钮
    if IsIconic(hwnd) != 0 {
        ShowWindow(hwnd, SW_RESTORE);
    } else {
        ShowWindow(hwnd, SW_SHOW);
    }
    if let Some(s) = slot {
        show_companions(s);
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

// ── 开机启动（计划任务，最高权限，登录时自动跑） ──────────────────────

const TASK_NAME: &str = "RBTray";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn run_schtasks(args: &[&str]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("schtasks")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("调用 schtasks 失败：{e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let msg = if err.is_empty() {
        format!("schtasks 返回代码 {}", out.status.code().unwrap_or(-1))
    } else {
        err
    };
    Err(msg)
}

fn autostart_enabled() -> bool {
    run_schtasks(&["/Query", "/TN", TASK_NAME]).is_ok()
}

fn set_autostart(on: bool) -> Result<(), String> {
    if on {
        let exe = std::env::current_exe().map_err(|e| format!("取不到程序路径：{e}"))?;
        let tr = format!("\"{}\"", exe.display());
        run_schtasks(&[
            "/Create", "/F", "/TN", TASK_NAME, "/SC", "ONLOGON", "/RL", "HIGHEST", "/TR", &tr,
        ])
    } else if !autostart_enabled() {
        Ok(())
    } else {
        run_schtasks(&["/Delete", "/TN", TASK_NAME, "/F"])
    }
}

/// 自己是不是管理员：直接试着按「可写」打开一个只有管理员能写的键，
/// 打开成功就算提权了（不写任何东西）。
unsafe fn is_elevated() -> bool {
    let path = wide("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System");
    let mut h: HKEY = std::ptr::null_mut();
    if RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_SET_VALUE, &mut h) == 0 {
        RegCloseKey(h);
        return true;
    }
    false
}

// ── 关于窗口 ─────────────────────────────────────────────────────────

const IDC_AUTOSTART: usize = 0x1201;
const IDC_CLOSE: usize = 0x1202;
const IDC_STATUS: usize = 0x1203;

static mut ABOUT_HWND: HWND = std::ptr::null_mut();
static mut ABOUT_BOX: HWND = std::ptr::null_mut();
static mut ABOUT_STATUS: HWND = std::ptr::null_mut();
static mut FONT_TEXT: HFONT = std::ptr::null_mut();
static mut FONT_TITLE: HFONT = std::ptr::null_mut();

/// 设计稿按 96dpi 排，实际按系统 DPI 等比放大（进程是 DPI-aware，必须自己缩）。
unsafe fn about_scale() -> f32 {
    let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForSystem();
    if dpi > 0 {
        dpi as f32 / 96.0
    } else {
        1.0
    }
}

unsafe fn ui_font(pt: i32) -> HFONT {
    let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForSystem().max(96) as i32;
    let h = CreateFontW(
        -((pt * dpi + 36) / 72),
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        134,
        0,
        0,
        5,
        0,
        wide("Microsoft YaHei UI").as_ptr(),
    );
    if h.is_null() {
        GetStockObject(DEFAULT_GUI_FONT) as HFONT
    } else {
        h
    }
}

unsafe fn font_text() -> HFONT {
    if FONT_TEXT.is_null() {
        FONT_TEXT = ui_font(9);
    }
    FONT_TEXT
}

unsafe fn font_title() -> HFONT {
    if FONT_TITLE.is_null() {
        FONT_TITLE = ui_font(12);
    }
    FONT_TITLE
}

/// 设计稿坐标（96dpi）→ 实际像素
unsafe fn ds(v: i32) -> i32 {
    (v as f32 * about_scale()).round() as i32
}

unsafe fn ctrl(parent: HWND, class: &str, text: &str, style: u32, id: usize, x: i32, y: i32, w: i32, h: i32) -> HWND {
    let cls = wide(class);
    let t = wide(text);
    let font = font_text();
    let hwnd = CreateWindowExW(
        0,
        cls.as_ptr(),
        t.as_ptr(),
        WS_CHILD | WS_VISIBLE | style,
        ds(x),
        ds(y),
        ds(w),
        ds(h),
        parent,
        id as HMENU,
        GetModuleHandleW(std::ptr::null()),
        std::ptr::null_mut(),
    );
    if !hwnd.is_null() && !font.is_null() {
        SendMessageW(hwnd, WM_SETFONT, font as WPARAM, 1);
    }
    hwnd
}

unsafe fn about_refresh_status() {
    if ABOUT_STATUS.is_null() {
        return;
    }
    let hk = if HOTKEY_LABEL.is_empty() {
        "未启用（被别的程序占用）"
    } else {
        HOTKEY_LABEL
    };
    let admin = if is_elevated() {
        "管理员 —— 提权程序（部分游戏、带反作弊的启动器）也能收"
    } else {
        "普通用户 —— 提权程序的窗口收不动，右键「以管理员身份运行」再开一次"
    };
    let auto = if autostart_enabled() {
        "已开启（登录时自动运行）"
    } else {
        "未开启"
    };
    let text = format!(
        "当前权限：{admin}\n开机启动：{auto}\n热键：{hk}"
    );
    let t = wide(&text);
    SetWindowTextW(ABOUT_STATUS, t.as_ptr());
    if !ABOUT_BOX.is_null() {
        SendMessageW(
            ABOUT_BOX,
            BM_SETCHECK,
            if autostart_enabled() { 1 } else { 0 },
            0,
        );
        InvalidateRect(ABOUT_BOX, std::ptr::null(), 1);
    }
}

unsafe extern "system" fn about_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            ABOUT_HWND = hwnd;
            let title = ctrl(hwnd, "STATIC", "RBTray 5.0（Rust 重写）", 0, 0, 20, 12, 480, 26);
            if !title.is_null() {
                SendMessageW(title, WM_SETFONT, font_title() as WPARAM, 1);
            }
            ctrl(
                hwnd,
                "STATIC",
                "右键窗口的最小化按钮 → 收进托盘\n\
                 Shift+右键标题栏 → 没有小按钮的窗口用这个\n\
                 Ctrl+Alt+↓ → 收前台窗口（游戏、无标题栏的程序用这个）\n\
                 托盘图标：左键还原，右键出菜单",
                0,
                0,
                20,
                50,
                480,
                78,
            );
            ABOUT_BOX = ctrl(
                hwnd,
                "BUTTON",
                "开机自动启动（计划任务，管理员权限，开机不弹 UAC）",
                BS_AUTOCHECKBOX as u32,
                IDC_AUTOSTART,
                20,
                132,
                480,
                22,
            );
            ABOUT_STATUS = ctrl(hwnd, "STATIC", "", 0, IDC_STATUS, 20, 156, 480, 58);
            ctrl(
                hwnd,
                "BUTTON",
                "关闭",
                BS_PUSHBUTTON as u32,
                IDC_CLOSE,
                404,
                216,
                96,
                28,
            );
            about_refresh_status();
            0
        }
        WM_COMMAND => {
            let id = wp & 0xFFFF;
            match id {
                IDC_AUTOSTART => {
                    let on = SendMessageW(ABOUT_BOX, BM_GETCHECK, 0, 0) == 1;
                    if let Err(e) = set_autostart(on) {
                        msgbox(&format!("设置开机启动失败：\n{e}"), MB_ICONERROR);
                    }
                    about_refresh_status();
                }
                IDC_CLOSE => {
                    DestroyWindow(hwnd);
                }
                _ => {}
            }
            0
        }
        WM_CTLCOLORSTATIC => {
            let hdc = wp as HDC;
            SetBkMode(hdc, TRANSPARENT as i32);
            (COLOR_BTNFACE + 1) as LRESULT
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            ABOUT_HWND = std::ptr::null_mut();
            ABOUT_BOX = std::ptr::null_mut();
            ABOUT_STATUS = std::ptr::null_mut();
            0
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn show_about() {
    if !ABOUT_HWND.is_null() {
        SetForegroundWindow(ABOUT_HWND);
        return;
    }
    let cls = wide("RBTrayAbout");
    let hinst = GetModuleHandleW(std::ptr::null());
    let mut wc: WNDCLASSW = std::mem::zeroed();
    wc.lpfnWndProc = Some(about_proc);
    wc.hInstance = hinst;
    wc.hCursor = LoadCursorW(std::ptr::null_mut(), IDC_ARROW);
    wc.hbrBackground = (COLOR_BTNFACE + 1) as HBRUSH;
    wc.lpszClassName = cls.as_ptr();
    RegisterClassW(&wc);
    let title = wide("关于 RBTray");
    // 固定客户区 520x300，不做 DPI 自绘缩放，交给系统按缩放比整体放大（和系统对话框一致）
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: ds(520),
        bottom: ds(272),
    };
    AdjustWindowRectEx(&mut rc, WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU, 0, 0);
    let ww = rc.right - rc.left;
    let wh = rc.bottom - rc.top;
    // 摆到鼠标所在那块屏幕的正中间（CW_USEDEFAULT 会贴着左上角，看着像没摆好）
    let mut pt: POINT = std::mem::zeroed();
    GetCursorPos(&mut pt);
    let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut mi: MONITORINFO = std::mem::zeroed();
    mi.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    let (mut x, mut y) = (CW_USEDEFAULT, CW_USEDEFAULT);
    if GetMonitorInfoW(mon, &mut mi) != 0 {
        let wk = mi.rcWork;
        x = wk.left + ((wk.right - wk.left) - ww) / 2;
        y = wk.top + ((wk.bottom - wk.top) - wh) / 2;
    }
    let hwnd = CreateWindowExW(
        0,
        cls.as_ptr(),
        title.as_ptr(),
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU,
        x,
        y,
        ww,
        wh,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        hinst,
        std::ptr::null_mut(),
    );
    if hwnd.is_null() {
        msgbox("打不开关于窗口。", MB_ICONERROR);
        return;
    }
    ShowWindow(hwnd, SW_SHOW);
    UpdateWindow(hwnd);
    SetForegroundWindow(hwnd);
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
            ADDTRAY_RECV.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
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
        WM_TRAYHIT => {
            // 钩子在托盘区自己抓到的点击：坐标是屏幕坐标，按每个槽位的
            // 图标矩形判断点没点中，点中了就自己干活，不等外壳回调。
            let ev = wp as u32;
            let x = (lp & 0xFFFF) as u16 as i16 as i32;
            let y = ((lp >> 16) & 0xFFFF) as u16 as i16 as i32;
            let hit = tray_slot_at(x, y);
            {
                let mut ident: NOTIFYICONIDENTIFIER = std::mem::zeroed();
                ident.cbSize = std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32;
                ident.hWnd = st().hwnd;
                ident.uID = 0;
                let mut r: RECT = std::mem::zeroed();
                let rc = Shell_NotifyIconGetRect(&ident, &mut r);
                log_tray_line(&format!(
                    "HITDBG x={x} y={y} ev=0x{ev:04X} hit={hit:?} item0={} rect_rc={rc} r={},{}",
                    !st().items[0].is_null(),
                    r.left,
                    r.top
                ));
            }
            if !HOOK_TRAY_ENABLED {
                return 0;
            }
            // 按下：记下这一下按在我们哪个图标上；抬起：用按下那一刻的结果动手。
            // 点一下可能让外壳弹出溢出面板，抬起时坐标已经不在图标上了。
            if ev == WM_LBUTTONDOWN || ev == WM_RBUTTONDOWN {
                HIT_DOWN = hit;
                return 0;
            }
            let slot = match HIT_DOWN.take().or(hit) {
                Some(s) => s,
                None => return 0,
            };
            {
                log_tray_event(slot, ev);
                TRAYCMD_RECV.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                TRAYCMD_LAST_EV.store(ev, std::sync::atomic::Ordering::Relaxed);
                LAST_LOCAL_TRAY = Some(std::time::Instant::now());
                let target = st().items[slot];
                if ev == WM_RBUTTONUP {
                    st().for_menu = target;
                    execute_menu();
                } else {
                    restore_from_tray(target);
                }
            }
            0
        }
        WM_TRAYCMD => {
            // 外壳也可能自己把点击送过来；刚由本地命中处理过的 300ms 内
            // 再来一次就是同一下点击，别把菜单弹两遍。
            if let Some(t) = LAST_LOCAL_TRAY {
                if t.elapsed() < std::time::Duration::from_millis(300) {
                    return 0;
                }
            }
            //   VERSION 4  → wParam = MAKEWPARAM(uID, 事件)，lParam = 光标坐标
            //   旧协议     → wParam = uID，lParam = 鼠标消息（WM_LBUTTONUP 之类）
            let lo = (wp & 0xFFFF) as usize;
            let hi = ((wp >> 16) & 0xFFFF) as u32;
            // 原版是按「wParam=槽位、lParam=事件」走的；新版外壳可能给
            // 「LOWORD(wParam)=槽位、HIWORD(wParam)=事件」。两种都认。
            let known = (0x0400..=0x04FF).contains(&hi) || hi == WM_CONTEXTMENU;
            let (uid, ev) = if hi != 0 && known {
                (lo, hi)
            } else {
                (wp, lp as u32)
            };
            TRAYCMD_RECV.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            TRAYCMD_LAST_EV.store(ev, std::sync::atomic::Ordering::Relaxed);
            log_tray_event(uid, ev);
            let slot = uid;
            if slot < MAXTRAYITEMS {
                let target = st().items[slot];
                if target.is_null() {
                    return 0;
                }
                // 照原版只认三种事件，别的一律不动。鼠标划过图标时外壳会送
                // WM_MOUSEMOVE(0x0200)，以前被当成左键，结果"还没点窗口就跳出来"。
                match ev {
                    // 原版这里只刷新图标/提示，绝不还原窗口
                    WM_MOUSEMOVE => refresh_in_tray(target),
                    // 左键：v3 协议下抬起后才补一个 NIN_SELECT，双击给 DBLCLK
                    NIN_SELECT_V4 | NIN_KEYSELECT | WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                        restore_from_tray(target)
                    }
                    // 右键：只认 WM_CONTEXTMENU（原版就是这一条）。外壳在 v3 下会
                    // 先送 WM_RBUTTONUP 再送 WM_CONTEXTMENU，两个都当菜单会弹两次
                    // ——TrackPopupMenu 是阻塞的，第二次要等第一次关掉才执行。
                    WM_CONTEXTMENU => {
                        st().for_menu = target;
                        execute_menu();
                    }
                    _ => {}
                }
            }
            0
        }
        WM_HOTKEY => {
            // 原版逻辑：前台窗口必须有最小化按钮才收（弹出的无边框窗口、
            // 对话框本来就没法最小化，强行隐藏会很意外）
            let fg = GetForegroundWindow();
            if !fg.is_null() && fg != st().hwnd {
                let style = GetWindowLongPtrW(fg, GWL_STYLE) as u32;
                if style & WS_MINIMIZEBOX != 0 {
                    minimize_to_tray(fg);
                }
            }
            0
        }
        WM_DESTROY => {
            for i in 0..MAXTRAYITEMS {
                if !st().items[i].is_null() {
                    // 必须先把图标撤掉：只还原窗口、不删图标，进程一退就留下
                    // 一个长得一模一样的僵尸图标——点它永远没反应，很容易
                    // 被误判成「托盘点击失效」。
                    remove_from_tray(i);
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

/// `--traydemo`：只挂一个自己的图标然后停住，方便对着屏幕看它到底落在托盘的哪个位置。
unsafe fn run_traydemo() {
    let hinst = GetModuleHandleW(std::ptr::null());
    let cls = wide(NAME);
    let mut wc: WNDCLASSW = std::mem::zeroed();
    wc.lpfnWndProc = Some(hook_wnd_proc);
    wc.hInstance = hinst;
    wc.hIcon = make_icon();
    APP_ICON = wc.hIcon;
    wc.lpszClassName = cls.as_ptr();
    RegisterClassW(&wc);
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
    let state = Box::new(State {
        hlib: std::ptr::null_mut(),
        hwnd,
        items: [std::ptr::null_mut(); MAXTRAYITEMS],
        companions: [[std::ptr::null_mut(); MAX_COMPANIONS]; MAXTRAYITEMS],
        for_menu: std::ptr::null_mut(),
        close_pending: 0,
        close_ticks: 0,
        taskbar_created: 0,
    });
    ST = Box::into_raw(state);

    let mut n = nid(0);
    n.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    n.uCallbackMessage = WM_TRAYCMD;
    n.hIcon = wc.hIcon;
    let tip = wide("RBTray 演示");
    for i in 0..tip.len().min(127) {
        n.szTip[i] = tip[i];
    }
    st().items[0] = hwnd;
    let added = Shell_NotifyIconW(NIM_ADD, &n);
    n.Anonymous.uVersion = 4;
    let ver = Shell_NotifyIconW(NIM_SETVERSION, &n);

    let mut ident: NOTIFYICONIDENTIFIER = std::mem::zeroed();
    ident.cbSize = std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32;
    ident.hWnd = hwnd;
    ident.uID = 1;
    let mut r: RECT = std::mem::zeroed();
    let rect_ok = Shell_NotifyIconGetRect(&ident, &mut r);

    let mut out = String::new();
    out.push_str(&format!(
        "arch={} add={added} setversion={ver} rect_ok={rect_ok} rect={},{},{},{}\n",
        std::env::consts::ARCH, r.left, r.top, r.right, r.bottom
    ));
    out.push_str(&format!("screen={}x{}\n", GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)));
    let _ = std::fs::write(exe_dir().join("rbtray-traydemo.txt"), &out);

    // 停 20 秒，够外面截图
    let start = std::time::Instant::now();
    let mut msg: MSG = std::mem::zeroed();
    while start.elapsed() < std::time::Duration::from_secs(20) {
        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Shell_NotifyIconW(NIM_DELETE, &n);
    DestroyWindow(hwnd);
    UnregisterClassW(cls.as_ptr(), hinst);
}

// ── 自测：真的右键一次最小化按钮 ─────────────────────────────────────

/// `--selftest`：装钩子 → 开一个自己的窗口 → 用 WM_NCHITTEST 找到最小化按钮 →
/// 注入一次右键 → 看窗口有没有被收走。整个链路断在哪一步都会写进结果。
/// 当前进程所在窗口站/桌面。托盘图标只能在交互桌面（WinSta0\Default）上挂出来。
unsafe fn desktop_name() -> String {
    use windows_sys::Win32::System::StationsAndDesktops::{
        GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW, UOI_NAME,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    let mut out = String::new();
    let mut buf = [0u16; 256];
    let mut need = 0u32;
    for (label, h) in [
        ("winsta", GetProcessWindowStation()),
        ("desktop", GetThreadDesktop(GetCurrentThreadId())),
    ] {
        if h.is_null() {
            out.push_str(&format!("{label}=?\n"));
            continue;
        }
        let ok = GetUserObjectInformationW(
            h,
            UOI_NAME,
            buf.as_mut_ptr() as *mut c_void,
            (buf.len() * 2) as u32,
            &mut need,
        );
        if ok == 0 {
            out.push_str(&format!("{label}=?\n"));
        } else {
            let n = (need as usize / 2).saturating_sub(1);
            out.push_str(&format!("{label}={}\n", String::from_utf16_lossy(&buf[..n])));
        }
    }
    out
}

unsafe fn run_selftest() -> String {
    let mut log = String::new();
    log.push_str(&format!("desktop={}\n", desktop_name()));
    let dll = hook_dll_path();
    log.push_str(&format!("dll_exists={}\n", dll.exists()));

    let dllw = wide(&dll.to_string_lossy());
    let hlib = LoadLibraryW(dllw.as_ptr());
    if hlib.is_null() {
        log.push_str(&format!("LoadLibrary_failed err={}\n", GetLastError()));
        return log;
    }

    let state = Box::new(State {
        hlib,
        hwnd: std::ptr::null_mut(),
        items: [std::ptr::null_mut(); MAXTRAYITEMS],
        companions: [[std::ptr::null_mut(); MAX_COMPANIONS]; MAXTRAYITEMS],
        for_menu: std::ptr::null_mut(),
        close_pending: 0,
        close_ticks: 0,
        taskbar_created: 0,
    });
    ST = Box::into_raw(state);

    if !register_hook() {
        log.push_str(&format!("register_hook_failed err={HOOK_ERR}\n"));
        return log;
    }
    log.push_str("register_hook=ok\n");

    type HitsFn = unsafe extern "C" fn() -> u32;
    let hits: Option<HitsFn> = GetProcAddress(hlib, c"HookHits".as_ptr() as *const u8)
        .map(|p| std::mem::transmute::<_, HitsFn>(p));
    log.push_str(&format!("hook_hits_entry={}\n", hits.is_some()));

    let icon = make_icon();
    APP_ICON = icon;
    log.push_str(&format!("icon_created={}\n", !icon.is_null()));

    // 主窗口必须和生产环境用同一个类名与窗口过程，钩子 DLL 才找得到它
    let hinst = GetModuleHandleW(std::ptr::null());
    let main_cls = wide(NAME);
    let mut wc: WNDCLASSW = std::mem::zeroed();
    wc.lpfnWndProc = Some(hook_wnd_proc);
    wc.hInstance = hinst;
    wc.hIcon = icon;
    wc.lpszClassName = main_cls.as_ptr();
    if RegisterClassW(&wc) == 0 {
        log.push_str(&format!("register_class_failed err={}\n", GetLastError()));
        return log;
    }
    let main = CreateWindowExW(
        0,
        main_cls.as_ptr(),
        main_cls.as_ptr(),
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
    if main.is_null() {
        log.push_str(&format!("create_main_failed err={}\n", GetLastError()));
        return log;
    }
    st().hwnd = main;

    // 被点的是另一个普通窗口，跟用户日常右键的第三方程序一样
    let tcls = wide("RBTraySelfTestTarget");
    let mut twc: WNDCLASSW = std::mem::zeroed();
    twc.lpfnWndProc = Some(DefWindowProcW);
    twc.hInstance = hinst;
    twc.lpszClassName = tcls.as_ptr();
    RegisterClassW(&twc);
    let title = wide("RBTray 自测窗口");
    let target = CreateWindowExW(
        0,
        tcls.as_ptr(),
        title.as_ptr(),
        WS_OVERLAPPEDWINDOW,
        300,
        300,
        420,
        260,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        hinst,
        std::ptr::null(),
    );
    if target.is_null() {
        log.push_str(&format!("create_target_failed err={}\n", GetLastError()));
        return log;
    }
    ShowWindow(target, SW_SHOW);
    SetForegroundWindow(target);
    std::thread::sleep(std::time::Duration::from_millis(250));

    // 找最小化按钮：从右上角往里扫，问窗口自己「这个点算什么」
    let mut rc: RECT = std::mem::zeroed();
    GetWindowRect(target, &mut rc);
    let mut hit_pt: Option<(i32, i32)> = None;
    'outer: for dx in 10..170 {
        for dy in 6..44 {
            let x = rc.right - dx;
            let y = rc.top + dy;
            let lp = (((y as isize) << 16) | (x as isize & 0xFFFF)) as LPARAM;
            if SendMessageW(target, WM_NCHITTEST, 0, lp) == HTMINBUTTON as LRESULT {
                hit_pt = Some((x, y));
                break 'outer;
            }
        }
    }
    let (x, y) = match hit_pt {
        Some(p) => p,
        None => {
            log.push_str("minbutton_not_found=1\n");
            return log;
        }
    };
    log.push_str(&format!("minbutton_point={x},{y}\n"));

    // 注入鼠标事件会被 UIPI 拦住（SendInput 返回 0），所以直接走 DLL 里的同一份判定
    if let Some(p) = GetProcAddress(hlib, c"HandleHit".as_ptr() as *const u8) {
        let f: unsafe extern "C" fn(u32, HWND, u32, i32) -> i32 = std::mem::transmute(p);
        // 原版是「按下只吞掉，抬起才真收窗口」，这里成对模拟
        let down = f(WM_NCRBUTTONDOWN, target, HTMINBUTTON as u32, 0);
        let up = f(WM_NCRBUTTONUP, target, HTMINBUTTON as u32, 0);
        log.push_str(&format!("handle_hit_ret={down},{up}\n"));
    } else {
        log.push_str("handle_hit_missing\n");
    }

    // 泵消息：ADDTRAY 是 Post 过来的，不进消息循环就不会被处理
    let start = std::time::Instant::now();
    let mut msg: MSG = std::mem::zeroed();
    while start.elapsed() < std::time::Duration::from_millis(900) {
        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    let in_tray = index_of(&st().items, target).is_some();
    if let Some(f) = hits {
        log.push_str(&format!("hook_hits={}\n", f()));
    }
    if let Some(p) = GetProcAddress(hlib, c"LastMouse".as_ptr() as *const u8) {
        let f: unsafe extern "C" fn() -> u64 = std::mem::transmute(p);
        let v = f();
        log.push_str(&format!(
            "last_msg=0x{:04X} last_hitcode={} last_hwnd_match={}\n",
            v >> 32,
            v & 0xFF,
            (v & 0xFFFF_FFFF) as u32 != 0
        ));
    }
    {
        use std::sync::atomic::Ordering::Relaxed;
        log.push_str(&format!(
            "addtray_recv={} add_ok={} add_fail={} err={} null_icon={} retries={}\n",
            ADDTRAY_RECV.load(Relaxed),
            ADD_OK.load(Relaxed),
            ADD_FAIL.load(Relaxed),
            ADD_ERR.load(Relaxed),
            ADD_NULLICON.load(Relaxed),
            ADD_RETRIES.load(Relaxed)
        ));
    }
    log.push_str(&format!("in_tray={in_tray}\n"));
    log.push_str(&format!("window_hidden={}\n", IsWindowVisible(target) == 0));

    // 真点一次自己刚加的托盘图标：先量位置，再确认落点下面是哪个类名的窗口
    if in_tray {
        let mut ident: NOTIFYICONIDENTIFIER = std::mem::zeroed();
        ident.cbSize = std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32;
        ident.hWnd = main;
        ident.uID = 0;
        let mut r: RECT = std::mem::zeroed();
        if Shell_NotifyIconGetRect(&ident, &mut r) != 0 {
            log.push_str("tray_rect_failed\n");
        } else {
            let cx = (r.left + r.right) / 2;
            let cy = (r.top + r.bottom) / 2;
            let under = WindowFromPoint(POINT { x: cx, y: cy });
            let mut cbuf = [0u16; 128];
            let n = if under.is_null() {
                0
            } else {
                GetClassNameW(under, cbuf.as_mut_ptr(), 128)
            };
            let cname = String::from_utf16_lossy(&cbuf[..n.max(0) as usize]);

            // 本机物理光标被接管着，SetCursorPos/SendInput 都动不了，
            // 改成把鼠标消息直接投给图标落点下面那个窗口（就是任务栏上的
            // 托盘按钮），Explorer 收到的效果和真点一下等价。
            let click_hwnd = if under.is_null() { main } else { under };
            let mut wr: RECT = std::mem::zeroed();
            GetWindowRect(click_hwnd, &mut wr);
            let cpt = POINT {
                x: cx - wr.left,
                y: cy - wr.top,
            };
            let before = TRAYCMD_RECV.load(std::sync::atomic::Ordering::Relaxed);
            let mk = ((cpt.y as isize) << 16) | (cpt.x as isize & 0xFFFF);
            PostMessageW(click_hwnd, WM_LBUTTONDOWN, 0x0001, mk as LPARAM);
            std::thread::sleep(std::time::Duration::from_millis(60));
            PostMessageW(click_hwnd, WM_LBUTTONUP, 0, mk as LPARAM);
            let start = std::time::Instant::now();
            while start.elapsed() < std::time::Duration::from_millis(1200) {
                while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let after = TRAYCMD_RECV.load(std::sync::atomic::Ordering::Relaxed);
            log.push_str(&format!(
                "tray_rect={},{},{},{} under={cname} posted_cb={} restored={}\n",
                r.left,
                r.top,
                r.right,
                r.bottom,
                after - before,
                IsWindowVisible(target) != 0
            ));
        }
    }

    // 外壳能不能把消息送到我们窗口？气球提示由外壳自己触发回调
    // （NIN_BALLOONSHOW / NIN_BALLOONTIMEOUT），不需要人手点，
    // 所以这一项就等于端到端投递测试。
    if in_tray {
        let mut n = nid(0);
        n.uFlags = NIF_INFO;
        n.Anonymous.uVersion = 4;
        n.dwInfoFlags = NIIF_INFO;
        let title: Vec<u16> = "RBTray".encode_utf16().collect();
        let body: Vec<u16> = "托盘投递自检".encode_utf16().collect();
        unsafe {
            let p = std::ptr::addr_of_mut!(n.szInfoTitle) as *mut u16;
            std::ptr::copy_nonoverlapping(title.as_ptr(), p, title.len());
            let p2 = std::ptr::addr_of_mut!(n.szInfo) as *mut u16;
            std::ptr::copy_nonoverlapping(body.as_ptr(), p2, body.len());
        }
        let modi = Shell_NotifyIconW(NIM_MODIFY, &n) != 0;
        let base = TRAYCMD_RECV.load(std::sync::atomic::Ordering::Relaxed);
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_millis(4000) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        let got = TRAYCMD_RECV.load(std::sync::atomic::Ordering::Relaxed) - base;
        log.push_str(&format!(
            "balloon_modify={modi} balloon_cb={got} last_ev=0x{:04X}\n",
            TRAYCMD_LAST_EV.load(std::sync::atomic::Ordering::Relaxed)
        ));
    }

    // 托盘回调：两种参数布局各模拟一次，必须都能把窗口叫回来
    if in_tray {
        let sel = ((NIN_SELECT_V4 as usize) << 16) | 0; // VERSION 4：LOWORD=uID, HIWORD=事件
        SendMessageW(main, WM_TRAYCMD, sel as WPARAM, 0);
        log.push_str(&format!(
            "restore_v4={} traycmd={}\n",
            IsWindowVisible(target) != 0,
            TRAYCMD_RECV.load(std::sync::atomic::Ordering::Relaxed)
        ));
    }
    // 再收一次，用旧协议的 WM_LBUTTONUP 验证
    if let Some(p) = GetProcAddress(hlib, c"HandleHit".as_ptr() as *const u8) {
        let f: unsafe extern "C" fn(u32, HWND, u32, i32) -> i32 = std::mem::transmute(p);
        f(WM_NCRBUTTONDOWN, target, HTMINBUTTON as u32, 0);
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_millis(400) {
            while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        if index_of(&st().items, target).is_some() {
            SendMessageW(main, WM_TRAYCMD, 0, WM_LBUTTONUP as LPARAM);
            log.push_str(&format!(
                "restore_legacy={} last_ev=0x{:04X} version_ok={}\n",
                IsWindowVisible(target) != 0,
                TRAYCMD_LAST_EV.load(std::sync::atomic::Ordering::Relaxed),
                VERSION_OK.load(std::sync::atomic::Ordering::Relaxed)
            ));
        }
    }

    if index_of(&st().items, target).is_some() {
        remove_window_from_tray(target);
    }
    ShowWindow(target, SW_SHOW);
    DestroyWindow(target);
    UnregisterClassW(tcls.as_ptr(), hinst);
    DestroyWindow(main);
    UnregisterClassW(main_cls.as_ptr(), hinst);
    unregister_hook();
    log
}

// ── 自检 ─────────────────────────────────────────────────────────────

/// `--diag`：不建窗口、不驻留，只把加载与挂钩的真实错误码写成一份文本。
unsafe fn run_diag() {
    let dll = hook_dll_path();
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

extern "system" {
    fn SetProcessDPIAware() -> i32;
}

fn main() {
    // 高 DPI 下不做感知会让窗口坐标被虚拟化，
    // 托盘图标矩形和 WindowFromPoint 对不上，自测直接失效。
    unsafe {
        SetProcessDPIAware();
    }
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
            if a == "--hooktray" {
                HOOK_TRAY_ENABLED = true;
            }
            if a == "--promote" {
                PROMOTE_ON_START = true;
            }
            if a == "--traydemo" {
                run_traydemo();
                return;
            }
            if a == "--diag" {
                run_diag();
                return;
            }
            if a == "--selftest" {
                let text = run_selftest();
                let f = exe_dir().join("rbtray-selftest.txt");
                let _ = std::fs::write(&f, &text);
                msgbox(&format!("自测结果：\n\n{text}"), MB_ICONINFORMATION);
                return;
            }
        }

        let cls = wide(NAME);
        let existing = FindWindowW(cls.as_ptr(), cls.as_ptr());
        if !existing.is_null() {
            if should_exit {
                SendMessageW(existing, WM_CLOSE, 0, 0);
                return;
            }
            // 换新版本时最容易被旧进程挡住：旧进程占着钩子和托盘图标，
            // 新进程只能报「已在运行中」然后退出，用户看到的还是旧图标。
            // 这里直接接替：让旧实例关掉，等它真的没了再继续。
            log_tray_line("start: takeover existing instance");
            SendMessageW(existing, WM_CLOSE, 0, 0);
            let t0 = std::time::Instant::now();
            while t0.elapsed() < std::time::Duration::from_secs(3) {
                if FindWindowW(cls.as_ptr(), cls.as_ptr()).is_null() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            log_tray_line(&format!(
                "takeover done in {}ms",
                t0.elapsed().as_millis()
            ));
        }
        // --exit 时没有实例在跑，就没有可关的东西，别顺手起一个新的
        if should_exit {
            return;
        }
        log_tray_line("start: new instance");

        let state = Box::new(State {
            hlib: std::ptr::null_mut(),
            hwnd: std::ptr::null_mut(),
            items: [std::ptr::null_mut(); MAXTRAYITEMS],
            companions: [[std::ptr::null_mut(); MAX_COMPANIONS]; MAXTRAYITEMS],
            for_menu: std::ptr::null_mut(),
            close_pending: 0,
            close_ticks: 0,
            taskbar_created: 0,
        });
        ST = Box::into_raw(state);

        if use_hook {
            let dll = hook_dll_path();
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

        // 外形要和原版一致：标准的、有正常尺寸的顶层窗口，只是一直不显示。
        // 和原版完全一致：0×0 的 WS_OVERLAPPED 顶层窗口，只是用来收托盘回调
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






