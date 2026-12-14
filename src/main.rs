#![windows_subsystem = "windows"]

use std::collections::HashSet;
use std::ptr::{null, null_mut};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows_sys::core::PCWSTR;
use windows_sys::w;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT,
    POINT, WAIT_OBJECT_0, WPARAM,
};
use windows_sys::Win32::Storage::FileSystem::{
    FindFirstChangeNotificationW, FindNextChangeNotification, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, OpenProcess, QueryFullProcessImageNameW, WaitForSingleObject, INFINITE,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, HWINEVENTHOOK};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

struct Rule {
    exe: String,
    width: i32,
    height: i32,
    pos: Option<(i32, i32)>,
}

const TEMPLATE: &str = "\
# Format: program.exe width height [x y]
# Values are in pixels. If x y is omitted, the position is unchanged.
# Lines starting with # are ignored. Changes apply to windows opened after saving.
#
# notepad.exe 800 600
# calc.exe 400 600 100 100
";

static RULES: Mutex<Vec<Rule>> = Mutex::new(Vec::new());
static HANDLED: Mutex<Option<HashSet<isize>>> = Mutex::new(None);

// Tray icon: left click opens the rules file, right click shows a menu (Open settings / Exit).
const WM_TRAY: u32 = WM_APP + 1;
const ID_OPEN: usize = 1;
const ID_EXIT: usize = 2;
static SETTINGS_PATH: OnceLock<Vec<u16>> = OnceLock::new();
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

fn parse_rules(text: &str) -> Vec<Rule> {
    text.lines()
        .filter_map(|line| {
            let line = line.split('#').next()?.trim();
            let mut p = line.split_whitespace();
            let exe = p.next()?.to_lowercase();
            let width = p.next()?.parse().ok()?;
            let height = p.next()?.parse().ok()?;
            let pos = match (p.next(), p.next()) {
                (Some(x), Some(y)) => Some((x.parse().ok()?, y.parse().ok()?)),
                _ => None,
            };
            Some(Rule { exe, width, height, pos })
        })
        .collect()
}

unsafe fn exe_name(hwnd: HWND) -> Option<String> {
    let mut pid = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
    if process.is_null() {
        return None;
    }
    let mut buf = [0u16; 520];
    let mut len = buf.len() as u32;
    let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut len);
    CloseHandle(process);
    if ok == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&buf[..len as usize]);
    path.rsplit('\\').next().map(str::to_lowercase)
}

unsafe extern "system" fn on_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW || hwnd.is_null() {
        return;
    }
    let mut guard = HANDLED.lock().unwrap();
    let handled = guard.get_or_insert_with(HashSet::new);
    if event == EVENT_OBJECT_DESTROY {
        handled.remove(&(hwnd as isize));
        return;
    }

    // Top-level normal windows only: must have a caption, be resizable, and have no owner (e.g. dialogs)
    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
    if style & WS_CAPTION != WS_CAPTION
        || style & WS_THICKFRAME == 0
        || !GetWindow(hwnd, GW_OWNER).is_null()
    {
        return;
    }
    if !handled.insert(hwnd as isize) {
        return;
    }
    let Some(exe) = exe_name(hwnd) else { return };
    let rules = RULES.lock().unwrap();
    let Some(rule) = rules.iter().find(|r| r.exe == exe) else {
        return;
    };
    let (x, y, flags) = match rule.pos {
        Some((x, y)) => (x, y, SWP_NOZORDER | SWP_NOACTIVATE),
        None => (0, 0, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE),
    };
    SetWindowPos(hwnd, null_mut(), x, y, rule.width, rule.height, flags);
}

unsafe fn load_icon() -> windows_sys::Win32::UI::WindowsAndMessaging::HICON {
    // winres embeds assets/app.ico as resource ID 1.
    let hinst = GetModuleHandleW(null());
    let icon = LoadImageW(
        hinst,
        1usize as PCWSTR,
        IMAGE_ICON,
        GetSystemMetrics(SM_CXSMICON),
        GetSystemMetrics(SM_CYSMICON),
        LR_SHARED,
    );
    if icon.is_null() {
        LoadIconW(null_mut(), IDI_APPLICATION)
    } else {
        icon
    }
}

unsafe fn notify_data(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = load_icon();
    let mut tip = [0u16; 128];
    for (dst, src) in tip.iter_mut().zip("Hwize".encode_utf16()) {
        *dst = src;
    }
    nid.szTip = tip;
    nid
}

unsafe fn add_tray_icon(hwnd: HWND) {
    let nid = notify_data(hwnd);
    Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let nid = notify_data(hwnd);
    Shell_NotifyIconW(NIM_DELETE, &nid);
}

unsafe fn open_settings(hwnd: HWND) {
    let Some(path) = SETTINGS_PATH.get() else { return };
    let r = ShellExecuteW(hwnd, w!("open"), path.as_ptr(), null(), null(), SW_SHOWNORMAL);
    if (r as usize) <= 32 {
        // No default editor for .txt: fall back to Notepad.
        let mut params: Vec<u16> = vec![b'"' as u16];
        params.extend_from_slice(&path[..path.len() - 1]);
        params.push(b'"' as u16);
        params.push(0);
        ShellExecuteW(hwnd, w!("open"), w!("notepad.exe"), params.as_ptr(), null(), SW_SHOWNORMAL);
    }
}

unsafe fn show_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    AppendMenuW(menu, MF_STRING, ID_OPEN, w!("Open settings"));
    AppendMenuW(menu, MF_STRING, ID_EXIT, w!("Exit"));
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    // Required so the menu closes when the user clicks elsewhere.
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, null());
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    match cmd as usize {
        ID_OPEN => open_settings(hwnd),
        ID_EXIT => {
            DestroyWindow(hwnd);
        }
        _ => {}
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            match lparam as u32 {
                WM_LBUTTONUP => open_settings(hwnd),
                WM_RBUTTONUP => show_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_DESTROY => {
            remove_tray_icon(hwnd);
            PostQuitMessage(0);
            0
        }
        // Explorer restarted: the tray icon is gone, add it again.
        _ if msg == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            add_tray_icon(hwnd);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// Hidden top-level window (not message-only, so it still receives the TaskbarCreated broadcast).
unsafe fn create_tray_window() -> HWND {
    let hinst = GetModuleHandleW(null());
    let class = w!("HwizeTray");
    let mut wc: WNDCLASSW = std::mem::zeroed();
    wc.lpfnWndProc = Some(wnd_proc);
    wc.hInstance = hinst;
    wc.lpszClassName = class;
    RegisterClassW(&wc);
    CreateWindowExW(0, class, w!("Hwize"), 0, 0, 0, 0, 0, null_mut(), null_mut(), hinst, null())
}

// Blocks on a directory change notification and reloads the rules after each change.
fn watch_rules(dir: PathBuf, path: PathBuf) {
    let dir: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        let handle = FindFirstChangeNotificationW(
            dir.as_ptr(),
            0,
            FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE,
        );
        if handle == INVALID_HANDLE_VALUE {
            return;
        }
        while WaitForSingleObject(handle, INFINITE) == WAIT_OBJECT_0 {
            // Editors may save in several steps; wait until the write settles.
            std::thread::sleep(Duration::from_millis(200));
            if let Ok(text) = std::fs::read_to_string(&path) {
                *RULES.lock().unwrap() = parse_rules(&text);
            }
            FindNextChangeNotification(handle);
        }
    }
}

fn main() {
    unsafe {
        // Without this, Windows treats the sizes as DPI-scaled values instead of real pixels.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CreateMutexW(null(), 0, w!("Hwize"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }
    }
    let Some(appdata) = std::env::var_os("APPDATA") else { return };
    let dir = std::path::PathBuf::from(appdata).join("Hwize");
    let path = dir.join("HwizeRule.txt");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(&path, TEMPLATE);
        TEMPLATE.to_string()
    });
    *RULES.lock().unwrap() = parse_rules(&text);
    let _ = SETTINGS_PATH.set(path.as_os_str().encode_wide().chain(Some(0)).collect());
    std::thread::spawn(move || watch_rules(dir, path));

    unsafe {
        TASKBAR_CREATED.store(RegisterWindowMessageW(w!("TaskbarCreated")), Ordering::Relaxed);
        let tray = create_tray_window();
        if !tray.is_null() {
            add_tray_icon(tray);
        }
        SetWinEventHook(
            EVENT_OBJECT_DESTROY,
            EVENT_OBJECT_SHOW,
            null_mut(),
            Some(on_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        let mut msg = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
