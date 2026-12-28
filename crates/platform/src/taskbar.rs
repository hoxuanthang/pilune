//! Ẩn taskbar của Windows an toàn, giữ chỗ ở mép trên và bản canh chừng luôn trả lại taskbar.

use pilune_core::{t, tf};
use std::cell::{Cell, RefCell};
use std::env;
use std::ffi::{OsString, c_void};
use std::fs;
use std::io::{self, BufRead, Write};
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use pilune_core::msg::{Emit, Event};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_CLASS_ALREADY_EXISTS, FILETIME, GetLastError, HANDLE, HWND, LPARAM, LRESULT, RECT,
    WAIT_ABANDONED, WAIT_EVENT, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    SetConsoleCtrlHandler,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, GetCurrentThreadId, GetProcessTimes, INFINITE, OpenEventW, OpenProcess,
    PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, ReleaseMutex, ResetEvent, SYNCHRONIZATION_SYNCHRONIZE, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::Shell::{
    ABE_BOTTOM, ABE_TOP, ABM_GETAUTOHIDEBAREX, ABM_GETSTATE, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS,
    ABM_SETSTATE, ABS_AUTOHIDE, APPBARDATA, FOLDERID_LocalAppData, KF_FLAG_DEFAULT,
    SHAppBarMessage, SHGetKnownFolderPath,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EVENT_OBJECT_SHOW,
    EnumWindows, GetClassNameW, GetShellWindow, GetWindowRect, GetWindowThreadProcessId, HWND_BROADCAST,
    IsWindowVisible, MSG, MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, PostMessageW, PostThreadMessageW, QS_ALLINPUT,
    RegisterClassW, RegisterWindowMessageW, SPI_SETWORKAREA, SW_HIDE, SW_SHOWNA, SWP_NOACTIVATE,
    SWP_HIDEWINDOW, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SendNotifyMessageW, SetWindowPos,
    ShowWindow, SystemParametersInfoW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP, WM_CLOSE,
    WM_DISPLAYCHANGE, WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC, WM_QUIT, WM_SETTINGCHANGE, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{BOOL, PCWSTR, PWSTR, w};

use crate::screens::{self, Screen};

const BUSY_CODE: u8 = 23;
const LIMIT_CODE: u8 = 4;
const LOCK_NAME: PCWSTR = w!("Local\\Pilune.Guard.Lock");
const WORKER_NAME: PCWSTR = w!("Local\\Pilune.Guard.Worker");
const STOP_NAME: PCWSTR = w!("Local\\Pilune.Guard.Stop");
const BAR_CLASS: PCWSTR = w!("Pilune.Taskbar.Bar");
const GUARD_PID_ENV: &str = "PILUNE_GUARD_PID";
const APPBAR_MSG: u32 = WM_APP + 3;

static GUARD_STOP_HANDLE: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static CREATED_MSG: Cell<u32> = const { Cell::new(0) };
    static REBUILD_PENDING: Cell<bool> = const { Cell::new(false) };
    static POS_PENDING: Cell<bool> = const { Cell::new(false) };
    static RECHECK: Cell<Option<Instant>> = const { Cell::new(None) };
    static TRAY_SHOWN: RefCell<Vec<HWND>> = const { RefCell::new(Vec::new()) };
}

// ---- Lưu trạng thái và giới hạn khởi động lại ----

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TaskbarState {
    autohide: bool,
    work_areas: Vec<(RECT, RECT)>,
}

/// Bản này do tiến trình canh mở, nên có chết đột ngột thì taskbar vẫn được trả lại.
pub fn has_guard() -> bool {
    env::var(GUARD_PID_ENV).ok().and_then(|s| s.parse::<u32>().ok()).is_some_and(|pid| pid != 0)
}

fn save_state(path: &Path, s: &TaskbarState) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let areas: Vec<[i32; 8]> = s
        .work_areas
        .iter()
        .map(|(m, r)| [m.left, m.top, m.right, m.bottom, r.left, r.top, r.right, r.bottom])
        .collect();
    let f = fs::File::create(&tmp)?;
    serde_json::to_writer(&f, &(s.autohide, areas))?;
    f.sync_all()?;
    drop(f);
    fs::rename(tmp, path)
}

fn load_state_strict(path: &Path) -> io::Result<TaskbarState> {
    let (autohide, areas): (bool, Vec<Vec<i32>>) = serde_json::from_reader(fs::File::open(path)?)?;
    if areas.is_empty() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut work_areas = Vec::new();
    for area in areas {
        match *area.as_slice() {
            // Bản cũ chỉ có vùng làm việc, để Explorer tự tính lại.
            [l, t, r, b] if l < r && t < b => {}
            [l, t, r, b, left, top, right, bottom]
                if l <= left && left < right && right <= r && t <= top && top < bottom && bottom <= b =>
            {
                work_areas.push((
                    RECT { left: l, top: t, right: r, bottom: b },
                    RECT { left, top, right, bottom },
                ));
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
    }
    Ok(TaskbarState { autohide, work_areas })
}

/// File trạng thái hỏng thì trả về mặc định (tắt tự ẩn, để Explorer tự đặt vùng làm việc) để không bao giờ kẹt mất taskbar.
fn load_state(path: &Path) -> TaskbarState {
    load_state_strict(path).unwrap_or_default()
}

#[derive(Default)]
struct Restarts(Vec<Instant>);

impl Restarts {
    fn allow(&mut self, now: Instant) -> bool {
        self.0
            .retain(|t| now.duration_since(*t) < Duration::from_secs(60));
        if self.0.len() >= 3 {
            return false;
        }
        self.0.push(now);
        true
    }
}

// ---- Xử lý hình học, nhận diện xung đột và kế hoạch khôi phục ----

/// Chiều cao âm là thanh nằm ở mép dưới màn hình.
fn physical_height(height: f32, scale: f32) -> i32 {
    let s = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let px = (height.abs() * s).round().max(1.0) as i32;
    if height < 0.0 { -px } else { px }
}

fn strip(mut r: RECT, height: i32) -> RECT {
    if height < 0 {
        r.top = r.bottom + height;
    } else {
        r.bottom = r.top + height;
    }
    r
}

/// Dải của thanh còn nằm sát mép màn hình, chưa bị thanh khác đẩy vào.
fn at_edge(r: RECT, monitor: RECT, height: i32) -> bool {
    if height < 0 { r.bottom == monitor.bottom } else { r.top == monitor.top }
}

fn occupied(m: RECT, work: RECT, auto: bool) -> bool {
    work.top > m.top || auto
}

fn matching_area(m: RECT, saved: &[(RECT, RECT)]) -> Option<RECT> {
    saved.iter().find_map(|&(monitor, work)| (monitor == m).then_some(work))
}

#[derive(Debug, PartialEq, Eq)]
enum Areas {
    Ready,
    Wait,
    Set(Vec<RECT>),
}

fn area_plan(screens: &[MONITORINFO], saved: &[(RECT, RECT)], elapsed: Duration) -> Areas {
    let mut wrong = Vec::new();
    for m in screens {
        if let Some(area) = matching_area(m.rcMonitor, saved)
            && area != m.rcWork
        {
            if elapsed < Duration::from_secs(1) {
                return Areas::Wait;
            }
            wrong.push(area);
        }
    }
    if wrong.is_empty() {
        Areas::Ready
    } else {
        Areas::Set(wrong)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Wake {
    LocalStop,
    Update,
    ParentExit,
    GlobalStop,
    ExplorerExit,
    Messages,
    Other,
}

fn classify_wake(result: WAIT_EVENT, has_guard: bool, watching_explorer: bool) -> Wake {
    let base = WAIT_OBJECT_0.0;
    let guard_count = if has_guard { 2 } else { 0 };
    let explorer_idx = base + 2 + guard_count;
    let msg_idx = explorer_idx + u32::from(watching_explorer);

    if result.0 == base {
        Wake::LocalStop
    } else if result.0 == base + 1 {
        Wake::Update
    } else if has_guard && result.0 == base + 2 {
        Wake::ParentExit
    } else if has_guard && result.0 == base + 3 {
        Wake::GlobalStop
    } else if watching_explorer && result.0 == explorer_idx {
        Wake::ExplorerExit
    } else if result.0 == msg_idx {
        Wake::Messages
    } else {
        Wake::Other
    }
}

fn exe_name_from_path(path: &str) -> Option<String> {
    let file = path.rsplit(['\\', '/']).next()?;
    let trimmed = file.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stem = if trimmed.len() > 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".exe") {
        &trimmed[..trimmed.len() - 4]
    } else {
        trimmed
    };
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_string())
    }
}

fn busy_reason(app: Option<&str>) -> String {
    match app {
        Some(name) if !name.is_empty() => tf!("{name} đang giữ chỗ taskbar", "{name} holds the taskbar space"),
        _ => t!("Một thanh khác đang giữ chỗ taskbar", "Another bar holds the taskbar space").to_string(),
    }
}

fn top_strip_score(win: RECT, monitor: RECT, work_top: i32) -> Option<i32> {
    let strip_h = work_top - monitor.top;
    if strip_h <= 0 || win.right <= win.left || win.bottom <= win.top {
        return None;
    }
    let overlap_w = win.right.min(monitor.right) - win.left.max(monitor.left);
    if overlap_w <= 0 {
        return None;
    }
    let win_h = win.bottom - win.top;
    if win.top < monitor.top - 4
        || win.top > work_top
        || win.bottom < monitor.top + 4
        || win.bottom > work_top + 16
        || win_h > strip_h + 32
    {
        return None;
    }
    let exact = if win.top == monitor.top && win.bottom == work_top {
        50_000
    } else {
        0
    };
    Some(exact + overlap_w)
}

// ---- Bọc handle Win32 để luôn giải phóng sạch ----

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: Handle thuộc quyền sở hữu của OwnedHandle và chỉ đóng một lần ở đây.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Handle sự kiện dùng chung giữa luồng giao diện và luồng ẩn taskbar; chỉ đóng sau khi đã `join`.
struct SyncEvent(OwnedHandle);

// SAFETY: Event handle của nhân Windows an toàn khi báo hiệu (`SetEvent`) từ luồng khác.
unsafe impl Send for SyncEvent {}
// SAFETY: Event handle của nhân Windows an toàn khi báo hiệu (`SetEvent`) từ luồng khác.
unsafe impl Sync for SyncEvent {}

impl SyncEvent {
    fn new(manual_reset: bool) -> Result<Self, String> {
        // SAFETY: Tạo sự kiện cục bộ không tên, ban đầu chưa báo hiệu.
        let h = unsafe { CreateEventW(None, manual_reset, false, None) }
            .map_err(|e| format!("CreateEventW: {e}"))?;
        Ok(Self(OwnedHandle(h)))
    }

    fn signal(&self) {
        // SAFETY: Handle sự kiện còn hiệu lực suốt vòng đời của SyncEvent.
        unsafe {
            let _ = SetEvent(self.0.raw());
        }
    }

    fn addr(&self) -> usize {
        self.0.raw().0 as usize
    }
}

struct MutexGuard(OwnedHandle);

impl Drop for MutexGuard {
    fn drop(&mut self) {
        // SAFETY: Luồng này đang giữ mutex này và thả nó trước khi OwnedHandle đóng handle.
        unsafe {
            let _ = ReleaseMutex(self.0.raw());
        }
    }
}

fn acquire_mutex(name: PCWSTR, timeout_ms: u32) -> Result<Option<MutexGuard>, String> {
    // SAFETY: Tạo hoặc mở mutex đặt tên trong phiên người dùng hiện tại.
    let raw =
        unsafe { CreateMutexW(None, false, name) }.map_err(|e| format!("CreateMutexW: {e}"))?;
    let handle = OwnedHandle(raw);
    // SAFETY: handle vừa tạo hợp lệ, chờ sở hữu trong giới hạn timeout_ms.
    let wait = unsafe { WaitForSingleObject(handle.raw(), timeout_ms) };
    match wait {
        WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(MutexGuard(handle))),
        WAIT_TIMEOUT => Ok(None),
        _ => Err(t!("WaitForSingleObject thất bại", "WaitForSingleObject failed").into()),
    }
}

struct CtrlGuard;

impl CtrlGuard {
    fn install(stop: HANDLE) -> Self {
        GUARD_STOP_HANDLE.store(stop.0 as usize, Ordering::Release);
        // SAFETY: ctrl_handler tĩnh, chỉ đặt sự kiện dừng khi GUARD_STOP_HANDLE khác 0.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(ctrl_handler), true);
        }
        Self
    }
}

impl Drop for CtrlGuard {
    fn drop(&mut self) {
        // SAFETY: Gỡ handler và xoá con trỏ handle trước khi đóng sự kiện dừng.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(ctrl_handler), false);
        }
        GUARD_STOP_HANDLE.store(0, Ordering::Release);
    }
}

unsafe extern "system" fn ctrl_handler(ctrl_type: u32) -> BOOL {
    match ctrl_type {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT
        | CTRL_SHUTDOWN_EVENT => {
            let addr = GUARD_STOP_HANDLE.load(Ordering::Acquire);
            if addr != 0 {
                // SAFETY: Handle còn sống cho tới khi CtrlGuard bị drop.
                unsafe {
                    let _ = SetEvent(HANDLE(addr as *mut c_void));
                }
                return BOOL(1);
            }
            BOOL(0)
        }
        _ => BOOL(0),
    }
}

// ---- Tiện ích Win32 cho taskbar và màn hình ----

fn state_path() -> Result<PathBuf, String> {
    // SAFETY: Sao chép chuỗi UTF-16 kết thúc bằng NUL do Shell cấp rồi giải phóng bằng CoTaskMemFree.
    unsafe {
        let p = SHGetKnownFolderPath(&FOLDERID_LocalAppData, KF_FLAG_DEFAULT, None)
            .map_err(|e| format!("SHGetKnownFolderPath: {e}"))?;
        let dir = PathBuf::from(OsString::from_wide(p.as_wide()));
        CoTaskMemFree(Some(p.0.cast()));
        Ok(dir.join("Pilune").join("guard.json"))
    }
}

fn process_image_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: Xin quyền đọc tối thiểu để lấy đường dẫn exe, luôn đóng handle ngay sau khi dùng.
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return None;
        };
        let _guard = OwnedHandle(process);
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
    }
}

fn window_app_name(h: HWND) -> Option<String> {
    let mut pid = 0u32;
    // SAFETY: pid là biến cục bộ hợp lệ trên stack.
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    let path = process_image_path(pid)?;
    exe_name_from_path(&path)
}

fn taskbar(h: HWND) -> bool {
    is_tray(h, false)
}

fn primary(bars: &[HWND]) -> bool {
    bars.iter().any(|&h| is_tray(h, true))
}

fn is_tray(h: HWND, primary_only: bool) -> bool {
    let mut class = [0u16; 64];
    let mut pid = 0u32;
    // SAFETY: Bộ đệm nằm trên stack, chỉ chấp nhận cửa sổ thuộc explorer.exe.
    unsafe {
        let n = GetClassNameW(h, &mut class) as usize;
        let name = String::from_utf16_lossy(&class[..n]);
        if name != "Shell_TrayWnd" && (primary_only || name != "Shell_SecondaryTrayWnd") {
            return false;
        }
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    process_image_path(pid).is_some_and(|path| {
        path.rsplit('\\')
            .next()
            .is_some_and(|s| s.eq_ignore_ascii_case("explorer.exe"))
    })
}

fn primary_explorer_pid(bars: &[HWND]) -> Option<u32> {
    let h = bars.iter().copied().find(|&h| is_tray(h, true))?;
    let mut pid = 0u32;
    // SAFETY: h là cửa sổ Shell_TrayWnd vừa xác minh; pid là biến cục bộ hợp lệ.
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    (pid != 0).then_some(pid)
}

fn taskbars() -> Result<Vec<HWND>, String> {
    unsafe extern "system" fn collect(h: HWND, p: LPARAM) -> BOOL {
        if taskbar(h) {
            // SAFETY: EnumWindows mượn vector đồng bộ trên cùng luồng.
            unsafe { (*(p.0 as *mut Vec<HWND>)).push(h) }
        }
        BOOL(1)
    }
    let mut bars = Vec::new();
    // SAFETY: Địa chỉ bars còn hiệu lực suốt lời gọi đồng bộ EnumWindows.
    unsafe { EnumWindows(Some(collect), LPARAM((&raw mut bars) as isize)) }
        .map_err(|e| format!("EnumWindows: {e}"))?;
    Ok(bars)
}

fn monitors() -> Result<Vec<MONITORINFO>, String> {
    unsafe extern "system" fn collect(h: HMONITOR, _: HDC, _: *mut RECT, p: LPARAM) -> BOOL {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: GDI cấp h hợp lệ và p trỏ tới vector đang sống của monitors().
        unsafe {
            if !GetMonitorInfoW(h, &mut info).as_bool() {
                return BOOL(0);
            }
            (*(p.0 as *mut Vec<MONITORINFO>)).push(info);
        }
        BOOL(1)
    }
    let mut list: Vec<MONITORINFO> = Vec::new();
    // SAFETY: EnumDisplayMonitors chạy đồng bộ trên cùng luồng, không giữ con trỏ sau khi trả về.
    unsafe {
        EnumDisplayMonitors(None, None, Some(collect), LPARAM((&raw mut list) as isize))
            .ok()
            .map_err(|e| format!("EnumDisplayMonitors: {e}"))?;
    }
    if list.is_empty() {
        return Err(t!("Không tìm thấy màn hình nào", "No display found").into());
    }
    list.sort_by_key(|m| (m.rcMonitor.left, m.rcMonitor.top));
    Ok(list)
}

fn shell(msg: u32, data: &mut APPBARDATA) -> usize {
    data.cbSize = size_of::<APPBARDATA>() as u32;
    // SAFETY: Cấu trúc APPBARDATA đã khởi tạo đủ cbSize hợp lệ.
    unsafe { SHAppBarMessage(msg, data) }
}

fn auto() -> bool {
    shell(ABM_GETSTATE, &mut APPBARDATA::default()) & ABS_AUTOHIDE as usize != 0
}

fn set_auto(on: bool) -> Result<(), String> {
    if auto() != on {
        let primary_hwnd = taskbars()?
            .into_iter()
            .find(|&h| is_tray(h, true))
            .ok_or_else(|| t!("Không tìm thấy taskbar của Windows", "Windows taskbar not found").to_string())?;
        let mut d = APPBARDATA {
            hWnd: primary_hwnd,
            lParam: LPARAM(if on { ABS_AUTOHIDE as isize } else { 0 }),
            ..Default::default()
        };
        shell(ABM_SETSTATE, &mut d);
    }
    Ok(())
}

fn visible(h: HWND) -> bool {
    // SAFETY: Handle cửa sổ lấy từ lượt duyệt hiện tại.
    unsafe { IsWindowVisible(h).as_bool() }
}

fn snapshot(ms: &[MONITORINFO]) -> TaskbarState {
    TaskbarState {
        autohide: auto(),
        work_areas: ms.iter().map(|m| (m.rcMonitor, m.rcWork)).collect(),
    }
}

/// Lật qua giữa màn hình, để mép dưới xét được như mép trên.
fn flip(r: RECT, monitor: RECT) -> RECT {
    let sum = monitor.top + monitor.bottom;
    RECT { top: sum - r.bottom, bottom: sum - r.top, ..r }
}

fn foreign_autohide_top(monitor: RECT, bars: &[HWND], own: &[HWND]) -> Option<HWND> {
    let mut d = APPBARDATA {
        rc: monitor,
        uEdge: ABE_TOP,
        ..Default::default()
    };
    let h = shell(ABM_GETAUTOHIDEBAREX, &mut d);
    if h == 0 {
        return None;
    }
    let hwnd = HWND(h as *mut c_void);
    if bars.contains(&hwnd) || own.contains(&hwnd) {
        return None;
    }
    Some(hwnd)
}

/// App đang chiếm dải giữa mép màn hình và `work`, ở mép dưới nếu `below`.
fn find_occupying_app(
    monitor: RECT,
    work: RECT,
    below: bool,
    autohide_hwnd: Option<HWND>,
    own: &[HWND],
) -> Option<String> {
    if let Some(h) = autohide_hwnd
        && let Some(name) = window_app_name(h)
    {
        return Some(name);
    }
    struct Search<'a> {
        monitor: RECT,
        work_top: i32,
        below: bool,
        own: &'a [HWND],
        best: Option<(i32, HWND)>,
    }
    unsafe extern "system" fn inspect(h: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam trỏ tới Search trên stack của find_occupying_app().
        let s = unsafe { &mut *(lparam.0 as *mut Search<'_>) };
        if s.own.contains(&h) || taskbar(h) {
            return BOOL(1);
        }
        let mut r = RECT::default();
        // SAFETY: Lấy hình chữ nhật cửa sổ từ handle do EnumWindows cung cấp.
        let ok = unsafe { GetWindowRect(h, &mut r).is_ok() };
        if !ok {
            return BOOL(1);
        }
        if s.below {
            r = flip(r, s.monitor);
        }
        if let Some(mut score) = top_strip_score(r, s.monitor, s.work_top) {
            if visible(h) {
                score += 10_000;
            }
            if s.best.is_none_or(|(best_score, _)| score > best_score) {
                s.best = Some((score, h));
            }
        }
        BOOL(1)
    }
    let mut search = Search {
        monitor,
        work_top: if below { flip(work, monitor).top } else { work.top }.max(monitor.top + 1),
        below,
        own,
        best: None,
    };
    // SAFETY: search sống suốt lời gọi đồng bộ EnumWindows.
    let _ = unsafe { EnumWindows(Some(inspect), LPARAM((&raw mut search) as isize)) };
    let (_, hwnd) = search.best?;
    window_app_name(hwnd)
}

/// Vùng làm việc đúng của màn hình này khi phần chừa ở mép không có thanh nào của Pilune hay của app khác, `None` nếu
/// không có gì thừa. `held` là mép trên và mép dưới Pilune đang giữ.
fn without_leftovers(monitor: RECT, work: RECT, held: [bool; 2], occupied: impl Fn(bool) -> bool) -> Option<RECT> {
    let mut fixed = work;
    if work.top > monitor.top && !held[0] && !occupied(false) {
        fixed.top = monitor.top;
    }
    if work.bottom < monitor.bottom && !held[1] && !occupied(true) {
        fixed.bottom = monitor.bottom;
    }
    (fixed != work).then_some(fixed)
}

/// Có thanh nào đang hiện trong dải giữa mép màn hình và `work` không. Thanh do bản Pilune cũ bỏ lại thì đóng luôn.
fn strip_in_use(monitor: RECT, work: RECT, below: bool, own: &[HWND]) -> bool {
    struct Search<'a> {
        monitor: RECT,
        work_top: i32,
        below: bool,
        own: &'a [HWND],
        used: bool,
    }
    unsafe extern "system" fn inspect(h: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam trỏ tới Search trên stack của strip_in_use().
        let s = unsafe { &mut *(lparam.0 as *mut Search<'_>) };
        let mut r = RECT::default();
        // SAFETY: Chỉ đọc khung cửa sổ từ handle do EnumWindows cung cấp.
        if s.own.contains(&h) || unsafe { GetWindowRect(h, &mut r) }.is_err() {
            return BOOL(1);
        }
        if s.below {
            r = flip(r, s.monitor);
        }
        if top_strip_score(r, s.monitor, s.work_top).is_none() {
            return BOOL(1);
        }
        let mut class = [0u16; 64];
        let (mut pid, mut cloaked) = (0u32, 0u32);
        // SAFETY: Mọi bộ đệm nằm trên stack và đúng kích thước đã khai.
        let len = unsafe {
            GetWindowThreadProcessId(h, Some(&mut pid));
            let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, (&raw mut cloaked).cast(), size_of::<u32>() as u32);
            GetClassNameW(h, &mut class) as usize
        };
        // SAFETY: Tên lớp là chuỗi tĩnh kết thúc bằng NUL.
        if class[..len] == *unsafe { BAR_CLASS.as_wide() } {
            // SAFETY: Chỉ gửi tin đóng, không chờ trả lời.
            let _ = unsafe { PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        } else if taskbar(h) || visible(h) && cloaked == 0 && pid != std::process::id() {
            s.used = true;
        }
        BOOL(1)
    }
    let work_top = if below { flip(work, monitor).top } else { work.top };
    let mut search = Search { monitor, work_top, below, own, used: false };
    // SAFETY: search sống suốt lời gọi đồng bộ EnumWindows.
    let _ = unsafe { EnumWindows(Some(inspect), LPARAM((&raw mut search) as isize)) };
    search.used
}

/// Vùng làm việc cần đặt lại vì còn chừa chỗ cho thanh đã đi khỏi.
fn leftovers(ms: &[MONITORINFO], bars: &[Bar]) -> Vec<RECT> {
    let own = own_hwnds(bars);
    ms.iter()
        .filter_map(|m| {
            let held = [false, true].map(|below| bars.iter().any(|b| b.monitor == m.rcMonitor && b.below() == below));
            without_leftovers(m.rcMonitor, m.rcWork, held, |below| strip_in_use(m.rcMonitor, m.rcWork, below, &own))
        })
        .collect()
}

/// Bản trước tắt ngang có thể để lại chỗ trống ở mép trên. Dọn trước khi chép vùng làm việc, nếu không lần nào trả lại
/// taskbar cũng trả luôn cả chỗ trống đó. Mép dưới thì taskbar của Windows đang ở đấy.
fn monitors_without_old_strips() -> Result<Vec<MONITORINFO>, String> {
    let ms = monitors()?;
    let old: Vec<RECT> = ms
        .iter()
        .filter_map(|m| {
            without_leftovers(m.rcMonitor, m.rcWork, [false, true], |below| strip_in_use(m.rcMonitor, m.rcWork, below, &[]))
        })
        .collect();
    if old.is_empty() {
        return Ok(ms);
    }
    for area in old {
        set_work_area(area)?;
    }
    thread::sleep(Duration::from_millis(100));
    monitors()
}

fn set_work_area(mut area: RECT) -> Result<(), String> {
    // SAFETY: area nằm trên stack và còn sống suốt lời gọi SPI_SETWORKAREA.
    unsafe {
        SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some((&raw mut area).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .map_err(|e| format!("SPI_SETWORKAREA: {e}"))
}

fn detect_conflict(ms: &[MONITORINFO], bars: &[HWND], own: &[HWND]) -> Option<String> {
    for m in ms {
        let auto_hwnd = foreign_autohide_top(m.rcMonitor, bars, own);
        if occupied(m.rcMonitor, m.rcWork, auto_hwnd.is_some()) {
            let app = find_occupying_app(m.rcMonitor, m.rcWork, false, auto_hwnd, own);
            return Some(busy_reason(app.as_deref()));
        }
    }
    None
}

// ---- Khôi phục taskbar: giữ đúng thứ tự đã chứng minh ở Đợt 0 ----

#[derive(Default)]
struct Recovery {
    shown: Option<Instant>,
    auto_ready: Option<Instant>,
    spi_calls: usize,
    changed: bool,
}

fn restore_with_stats(path: &Path, report: bool) -> Result<(), String> {
    if !path.try_exists().map_err(|e| format!("try_exists: {e}"))? {
        if report {
            let _ = writeln!(io::stdout(), "pending=0");
        }
        return Ok(());
    }
    let original = load_state(path);
    let start = Instant::now();
    let end = start + Duration::from_secs(3);
    let mut stats = Recovery::default();
    let result = loop {
        match restore_once(&original, &mut stats) {
            Ok(()) => break Ok(()),
            Err(e) => {
                let pause = Duration::from_millis(30);
                if end.saturating_duration_since(Instant::now()) <= pause {
                    break Err(e);
                }
                thread::sleep(pause);
                if Instant::now() >= end {
                    break Err(e);
                }
            }
        }
    };
    if stats.changed {
        // SAFETY: Ứng dụng tự phát WM_SETTINGCHANGE với wParam=0, lParam=0 (không con trỏ qua lời gọi bất đồng bộ).
        let sent =
            unsafe { SendNotifyMessageW(HWND_BROADCAST, WM_SETTINGCHANGE, WPARAM(0), LPARAM(0)) };
        if sent.is_err() {
            let _ = writeln!(io::stderr(), "notify_ok=0");
        }
    }
    if report {
        let now = Instant::now();
        let shown = stats.shown.unwrap_or(now);
        let auto_ready = stats.auto_ready.unwrap_or(now);
        let _ = writeln!(
            io::stdout(),
            "pending=1 show_ms={} autohide_ms={} work_area_ms={} spi_calls={} total_ms={}",
            (shown - start).as_millis(),
            (auto_ready - shown).as_millis(),
            (now - auto_ready).as_millis(),
            stats.spi_calls,
            (now - start).as_millis()
        );
    }
    result?;
    fs::remove_file(path).map_err(|e| format!("remove_file: {e}"))?;
    Ok(())
}

fn restore_once(original: &TaskbarState, stats: &mut Recovery) -> Result<(), String> {
    let bars = taskbars()?;
    if !primary(&bars) {
        return Err("explorer".into());
    }
    for h in bars {
        if taskbar(h) && !visible(h) {
            // SAFETY: Vừa xác nhận cửa sổ thuộc Explorer, chỉ hiện lại mà không cướp tiêu điểm.
            unsafe {
                let _ = ShowWindow(h, SW_SHOWNA);
            }
        }
    }
    stats.shown.get_or_insert_with(Instant::now);
    set_auto(original.autohide)?;
    if auto() != original.autohide {
        return Err("autohide".into());
    }
    let elapsed = stats.auto_ready.get_or_insert_with(Instant::now).elapsed();
    match area_plan(&monitors()?, &original.work_areas, elapsed) {
        Areas::Wait => return Err("layout".into()),
        Areas::Ready => {}
        Areas::Set(areas) => {
            for area in areas {
                stats.spi_calls += 1;
                set_work_area(area)?;
                stats.changed = true;
            }
        }
    }
    let bars = taskbars()?;
    if !primary(&bars)
        || !bars.iter().copied().all(visible)
        || auto() != original.autohide
        || area_plan(&monitors()?, &original.work_areas, Duration::ZERO) != Areas::Ready
    {
        return Err("restore".into());
    }
    Ok(())
}

// ---- Hook theo dõi Explorer và AppBar giữ chỗ ở mép trên ----

fn take_recheck(due: &Cell<Option<Instant>>, now: Instant) -> bool {
    due.get().is_some_and(|at| at <= now) && due.take().is_some()
}

unsafe extern "system" fn bar_wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // Dùng cờ thread-local thay vì PostThreadMessageW để không bị rớt tin và gộp nhiều cửa sổ cùng nhận TaskbarCreated.
    let created = CREATED_MSG.get();
    if created != 0 && msg == created {
        REBUILD_PENDING.set(true);
    } else if msg == WM_DISPLAYCHANGE || (msg == WM_POWERBROADCAST && w.0 == PBT_APMRESUMEAUTOMATIC as usize) {
        RECHECK.set(Some(Instant::now() + Duration::from_millis(1500)));
    } else if msg == WM_SETTINGCHANGE && w.0 == SPI_SETWORKAREA.0 as usize {
        POS_PENDING.set(true);
    }
    // SAFETY: Chuyển tiếp nguyên tham số cho DefWindowProcW.
    unsafe { DefWindowProcW(h, msg, w, l) }
}

fn hide_verified(h: HWND) {
    if !visible(h) { return; }
    // SAFETY: Bên gọi vừa xác minh chủ cửa sổ. Không kích hoạt cửa sổ kế tiếp khi ẩn.
    unsafe {
        let flags = SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER;
        if SetWindowPos(h, None, 0, 0, 0, 0, flags).is_err() {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

fn hide_all_taskbars() {
    if let Ok(bars) = taskbars() {
        for h in bars {
            if taskbar(h) { hide_verified(h); }
        }
    }
}

unsafe extern "system" fn on_window_shown(
    _: HWINEVENTHOOK,
    _: u32,
    h: HWND,
    object: i32,
    child: i32,
    _: u32,
    _: u32,
) {
    // Ẩn ngay trong callback khiến Explorer vừa hiện xong lại phải xử lý tin ẩn.
    if object == 0 && child == 0 && taskbar(h) && visible(h) {
        TRAY_SHOWN.with_borrow_mut(|list| {
            if !list.contains(&h) { list.push(h); }
        });
    }
}

/// Mỗi màn hình ẩn ngay lần đầu. Chỉ khi cùng một thanh vừa bị ẩn lại hiện
/// thì gộp các tin lặp, tối đa 32 ms tính từ lần ẩn trước. Không hẹn giờ khi rảnh.
struct TrayHide {
    hwnd: HWND,
    next: Instant,
    pending: bool,
}

fn hide_shown(recent: &mut Vec<TrayHide>, shown: &[HWND], now: Instant, hide: impl Fn(HWND)) -> Option<Instant> {
    recent.retain(|bar| bar.pending || bar.next > now);
    for &hwnd in shown {
        if let Some(bar) = recent.iter_mut().find(|bar| bar.hwnd == hwnd) {
            bar.pending = true;
        } else {
            recent.push(TrayHide { hwnd, next: now, pending: true });
        }
    }
    for bar in recent.iter_mut().filter(|bar| bar.pending && bar.next <= now) {
        hide(bar.hwnd);
        bar.pending = false;
        bar.next = now + Duration::from_millis(32);
    }
    recent.iter().filter(|bar| bar.pending).map(|bar| bar.next).min()
}

fn pump_messages() -> bool {
    let mut msg = MSG::default();
    // SAFETY: Chỉ đọc và phát tin nhắn thuộc hàng đợi của luồng này.
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == WM_QUIT {
                return false;
            }
            DispatchMessageW(&msg);
        }
    }
    true
}

struct ExplorerHook {
    hook: HWINEVENTHOOK,
    pid: u32,
    process: Option<OwnedHandle>,
}

impl Drop for ExplorerHook {
    fn drop(&mut self) {
        // SAFETY: Luồng đã đăng ký hook tự gỡ nó trước khi trả lại taskbar.
        unsafe {
            let _ = UnhookWinEvent(self.hook);
        }
    }
}

fn watch_explorer() -> Result<ExplorerHook, String> {
    let bars = taskbars()?;
    let pid = primary_explorer_pid(&bars)
        .ok_or_else(|| t!("Không tìm thấy taskbar của Windows", "Windows taskbar not found").to_string())?;
    install_hook(pid)
}

fn install_hook(pid: u32) -> Result<ExplorerHook, String> {
    // SAFETY: Callback tĩnh chạy trên luồng đăng ký, chỉ ẩn cửa sổ taskbar đã xác minh.
    let hook = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_SHOW,
            None,
            Some(on_window_shown),
            pid,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.0.is_null() {
        return Err(t!("SetWinEventHook thất bại", "SetWinEventHook failed").into());
    }
    let process = if pid != 0 {
        // SAFETY: Chỉ xin quyền chờ tiến trình Explorer kết thúc; OwnedHandle tự đóng khi gỡ hook.
        let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }
            .map_err(|e| format!("OpenProcess: {e}"))?;
        Some(OwnedHandle(raw))
    } else {
        None
    };
    Ok(ExplorerHook { hook, pid, process })
}

enum BarErr {
    Occupied,
    Failed(String),
}

/// Danh sách màn hình và chiều cao thanh mới nhất, chờ luồng ẩn taskbar lấy dùng.
type Pending = Arc<Mutex<Option<(Vec<Screen>, Vec<f32>)>>>;

/// Một thanh giữ chỗ đăng ký với Explorer. Chỉ sống trong tiến trình phụ, xem [`Keeper`].
struct Held {
    data: APPBARDATA,
    monitor: RECT,
    height: i32,
}

impl Drop for Held {
    fn drop(&mut self) {
        shell(ABM_REMOVE, &mut self.data);
        // SAFETY: Cửa sổ AppBar thuộc chính luồng này.
        unsafe {
            let _ = DestroyWindow(self.data.hWnd);
        }
    }
}

impl Held {
    fn new(monitor: RECT, height: i32) -> Result<Self, BarErr> {
        let data = APPBARDATA { hWnd: hidden_window(strip(monitor, height))?, uCallbackMessage: APPBAR_MSG, ..Default::default() };
        let mut bar = Self { data, monitor, height };
        if shell(ABM_NEW, &mut bar.data) == 0 {
            return Err(BarErr::Failed(t!("ABM_NEW thất bại", "ABM_NEW failed").into()));
        }
        bar.place(monitor, height)?;
        Ok(bar)
    }

    /// Đăng ký lại sau khi Explorer mở lại: gọi ABM_NEW trực tiếp, chỉ ABM_REMOVE khi bị từ chối vì đã đăng ký sẵn.
    fn register_again(&mut self) -> Result<(), BarErr> {
        if shell(ABM_NEW, &mut self.data) == 0 {
            self.data.rc = RECT::default();
            shell(ABM_REMOVE, &mut self.data);
            if shell(ABM_NEW, &mut self.data) == 0 {
                return Err(BarErr::Failed(t!("ABM_NEW thất bại", "ABM_NEW failed").into()));
            }
        }
        Ok(())
    }

    /// Đặt vào mép và chiều cao này. Đổi ngay tại chỗ chứ không bỏ rồi đăng ký lại, vì giữa hai việc đó Explorer trả
    /// vùng làm việc về hết màn hình và mọi cửa sổ phóng to tràn xuống dưới thanh.
    fn place(&mut self, monitor: RECT, height: i32) -> Result<(), BarErr> {
        let left_edge = self.monitor != monitor || (self.height < 0) != (height < 0);
        (self.monitor, self.height) = (monitor, height);
        self.data.uEdge = if height < 0 { ABE_BOTTOM } else { ABE_TOP };
        let placed = self.ask_for(monitor, height);
        if left_edge && placed.is_err() {
            // Mép mới chưa nhận thì Explorer vẫn giữ chỗ ở mép cũ, nơi không còn thanh nào.
            self.register_again()?;
        }
        placed
    }

    fn ask_for(&mut self, monitor: RECT, height: i32) -> Result<(), BarErr> {
        let mut d = APPBARDATA { rc: strip(monitor, height), ..self.data };
        shell(ABM_QUERYPOS, &mut d);
        if !at_edge(d.rc, monitor, height) {
            return Err(BarErr::Occupied);
        }
        d.rc = strip(d.rc, height);
        if shell(ABM_SETPOS, &mut d) == 0 || !at_edge(d.rc, monitor, height) {
            return Err(BarErr::Occupied);
        }
        self.data.rc = d.rc;
        let r = d.rc;
        // SAFETY: Cửa sổ thuộc luồng này và toạ độ do Shell xác nhận.
        unsafe {
            SetWindowPos(d.hWnd, None, r.left, r.top, r.right - r.left, height.abs(), SWP_NOACTIVATE | SWP_NOZORDER)
                .map_err(|e| BarErr::Failed(format!("SetWindowPos: {e}")))
        }
    }
}

/// Cửa sổ ẩn cấp cao nhất, thuộc luồng gọi, nên nhận được cả tin phát chung của Windows.
fn hidden_window(r: RECT) -> Result<HWND, BarErr> {
    // SAFETY: Lớp Pilune.Taskbar.Bar đã đăng ký trên luồng này.
    unsafe {
        let inst = GetModuleHandleW(None).map_err(|e| BarErr::Failed(e.to_string()))?;
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, BAR_CLASS, None, WS_POPUP, r.left, r.top, w, h, None, None, Some(inst.into()), None)
            .map_err(|e| BarErr::Failed(format!("CreateWindowExW: {e}")))
    }
}

/// Đối số để `pilune.exe` chạy làm tiến trình giữ chỗ.
pub const KEEP_ARG: &str = "--hold-space";

// Hai đầu ống dùng chung, để không bao giờ gửi một đằng hiểu một nẻo.
const SET: &str = "set";
const AGAIN: &str = "again";
const CLEAR: &str = "clear";

fn clear_line(id: u32) -> String {
    format!("{CLEAR} {id}")
}

/// Tiến trình phụ giữ chỗ: mỗi dòng ở stdin là một việc, trả một dòng ở stdout. Đầu kia đóng ống thì bỏ hết chỗ và thoát.
///
/// - [`SET`] `<mã> <trái> <trên> <phải> <dưới> <cao>`: thanh này nằm ở đây, chưa có thì tạo.
/// - [`AGAIN`] `<…>`: như [`SET`], nhưng đăng ký lại vì Explorer vừa mở lại.
/// - [`CLEAR`] `<mã>`: bỏ thanh.
pub fn keep_places() {
    screens::ensure_dpi_aware();
    if ensure_bar_class().is_err() {
        return;
    }
    // SAFETY: Chỉ đọc mã của chính luồng này.
    let me = unsafe { GetCurrentThreadId() };
    // Hàng đợi tin phải có trước khi luồng đọc gửi tin đánh thức.
    let _ = pump_messages();
    let (tx, rx) = mpsc::channel::<String>();
    let wake = move || {
        // SAFETY: Chỉ gửi mã tin để đánh thức vòng lặp bên dưới. Luồng đó đã thoát thì Windows trả lỗi, không sao.
        let _ = unsafe { PostThreadMessageW(me, WM_APP, WPARAM(0), LPARAM(0)) };
    };
    let read = move || {
        for line in io::stdin().lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                return;
            }
            wake();
        }
        drop(tx);
        wake();
    };
    if thread::Builder::new().name("read-todos".into()).spawn(read).is_err() {
        return;
    }
    let mut held: Vec<(u32, Held)> = vec![];
    loop {
        // SAFETY: Không chờ handle nào, chỉ ngủ tới khi luồng này có tin.
        unsafe { MsgWaitForMultipleObjects(None, false, INFINITE, QS_ALLINPUT) };
        if !pump_messages() {
            return;
        }
        loop {
            match rx.try_recv() {
                Ok(line) => {
                    let reply = match keep(&line, &mut held) {
                        Ok(h) => format!("ok {}", h.0 as isize),
                        Err(BarErr::Occupied) => "chiem".into(),
                        Err(BarErr::Failed(e)) => format!("hong {}", e.replace(['\r', '\n'], " ")),
                    };
                    let mut out = io::stdout();
                    if writeln!(out, "{reply}").and_then(|()| out.flush()).is_err() {
                        return;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
    }
}

fn keep(line: &str, held: &mut Vec<(u32, Held)>) -> Result<HWND, BarErr> {
    let mut words = line.split(' ');
    let what = words.next().unwrap_or_default();
    let n: Vec<i32> = words.map_while(|w| w.parse().ok()).collect();
    let at = |id: i32, held: &[(u32, Held)]| held.iter().position(|h| h.0 == id as u32);
    match (what, n.as_slice()) {
        (CLEAR, &[id]) => {
            held.retain(|h| h.0 != id as u32);
            Ok(HWND::default())
        }
        (SET | AGAIN, &[id, left, top, right, bottom, height]) => {
            let monitor = RECT { left, top, right, bottom };
            let i = match at(id, held) {
                Some(i) => {
                    if what == AGAIN {
                        held[i].1.register_again()?;
                    }
                    held[i].1.place(monitor, height)?;
                    i
                }
                None => {
                    held.push((id as u32, Held::new(monitor, height)?));
                    held.len() - 1
                }
            };
            Ok(held[i].1.data.hWnd)
        }
        _ => Err(BarErr::Failed("việc lạ".into())),
    }
}

/// Đầu dây bên Pilune của tiến trình giữ chỗ.
///
/// Đo trên Windows 11 26300: thanh do chính tiến trình đang ẩn taskbar đăng ký thì Explorer nhận lời ngay, nhưng gần một
/// giây sau mới đổi vùng làm việc, có khi không bao giờ, có khi ghi đè lại số cũ. Tiến trình khác đăng ký thì lần nào cũng
/// xong trong khoảng 10 ms và cửa sổ đang phóng to theo sau đúng một nhịp.
#[derive(Default)]
struct Keeper {
    child: Option<(Child, ChildStdin, mpsc::Receiver<String>)>,
    next_id: u32,
}

/// Explorer treo lâu hơn chừng này thì coi như tiến trình phụ hỏng, lần sau mở cái mới.
const KEEP_TIMEOUT: Duration = Duration::from_secs(5);

impl Keeper {
    fn start(&mut self) -> io::Result<()> {
        let mut child = Command::new(env::current_exe()?)
            .arg(KEEP_ARG)
            .env_remove(GUARD_PID_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let (Some(tell), Some(hear)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::ErrorKind::BrokenPipe.into());
        };
        let (tx, rx) = mpsc::channel();
        let read = move || io::BufReader::new(hear).lines().map_while(Result::ok).all(|line| tx.send(line).is_ok());
        thread::Builder::new().name("reserve".into()).spawn(read)?;
        self.child = Some((child, tell, rx));
        Ok(())
    }

    fn ask(&mut self, line: &str) -> Result<HWND, BarErr> {
        if self.child.is_none() {
            self.start().map_err(|e| BarErr::Failed(tf!("tiến trình giữ chỗ: {e}", "Bar helper: {e}")))?;
        }
        let Some((child, tell, hear)) = &mut self.child else { return Err(BarErr::Failed(t!("tiến trình giữ chỗ", "Bar helper").into())) };
        let start = Instant::now();
        let mut reply = None;
        if writeln!(tell, "{line}").and_then(|()| tell.flush()).is_ok() {
            // Explorer gửi tin cho cửa sổ của luồng này trong lúc làm, nên vừa chờ vừa phải nhận tin.
            while reply.is_none() && start.elapsed() < KEEP_TIMEOUT {
                match hear.recv_timeout(Duration::from_millis(2)) {
                    Ok(r) => reply = Some(r),
                    Err(mpsc::RecvTimeoutError::Timeout) => _ = pump_messages(),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        }
        let Some(reply) = reply else {
            let _ = child.kill();
            let _ = child.wait();
            self.child = None;
            return Err(BarErr::Failed(t!("tiến trình giữ chỗ không trả lời", "Bar helper unresponsive").into()));
        };
        match reply.split_once(' ') {
            Some(("ok", h)) => Ok(HWND(h.trim().parse::<isize>().unwrap_or(0) as _)),
            Some((_, why)) => Err(BarErr::Failed(why.into())),
            None => Err(BarErr::Occupied),
        }
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        if let Some((mut child, tell, _)) = self.child.take() {
            // Đóng ống là nó tự bỏ chỗ và thoát.
            drop(tell);
            let start = Instant::now();
            while matches!(child.try_wait(), Ok(None)) {
                if start.elapsed() > Duration::from_secs(1) {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                let _ = pump_messages();
                thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

/// Một dải chừa ở mép một màn hình, do tiến trình phụ giữ hộ.
struct Bar {
    keeper: Rc<RefCell<Keeper>>,
    id: u32,
    hwnd: HWND,
    monitor: RECT,
    height: i32,
}

impl Drop for Bar {
    fn drop(&mut self) {
        let _ = self.keeper.borrow_mut().ask(&clear_line(self.id));
    }
}

impl Bar {
    fn new(keeper: &Rc<RefCell<Keeper>>, monitor: RECT, height: i32) -> Result<Self, BarErr> {
        let id = {
            let mut k = keeper.borrow_mut();
            k.next_id += 1;
            k.next_id
        };
        let mut bar = Self { keeper: keeper.clone(), id, hwnd: HWND::default(), monitor, height };
        bar.position()?;
        Ok(bar)
    }

    /// Có thanh khác giữ thêm chỗ ở cùng mép.
    fn pushed(&self, work: RECT) -> bool {
        let want = strip(self.monitor, self.height);
        if self.height < 0 { work.bottom < want.top } else { work.top > want.bottom }
    }

    /// Vùng làm việc này đã chừa đúng chỗ cho thanh.
    fn reserved(&self, work: RECT) -> bool {
        let want = strip(self.monitor, self.height);
        if self.height < 0 { work.bottom == want.top } else { work.top == want.bottom }
    }

    fn below(&self) -> bool {
        self.height < 0
    }

    fn hwnd(&self) -> HWND {
        self.hwnd
    }

    fn tell(&mut self, what: &str) -> Result<(), BarErr> {
        let RECT { left, top, right, bottom } = self.monitor;
        let line = format!("{what} {} {left} {top} {right} {bottom} {}", self.id, self.height);
        self.hwnd = self.keeper.borrow_mut().ask(&line)?;
        Ok(())
    }

    fn ensure_registered(&mut self) -> Result<(), BarErr> {
        self.tell(AGAIN)
    }

    fn resize(&mut self, height: i32) -> Result<(), BarErr> {
        self.height = height;
        self.position()
    }

    fn position(&mut self) -> Result<(), BarErr> {
        self.tell(SET)
    }
}

fn ensure_bar_class() -> Result<(), String> {
    // SAFETY: Đăng ký thông điệp TaskbarCreated và lớp cửa sổ AppBar dùng hàm xử lý tĩnh.
    unsafe {
        let created = RegisterWindowMessageW(w!("TaskbarCreated"));
        if created == 0 {
            return Err(t!("RegisterWindowMessageW thất bại", "RegisterWindowMessageW failed").into());
        }
        CREATED_MSG.set(created);
        let inst = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW: {e}"))?;
        let class = WNDCLASSW {
            hInstance: inst.into(),
            lpfnWndProc: Some(bar_wndproc),
            lpszClassName: BAR_CLASS,
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(t!("RegisterClassW thất bại", "RegisterClassW failed").into());
        }
    }
    Ok(())
}

/// Mỗi màn hình với mỗi chiều cao trong `heights` là một dải cần chừa.
fn targets_from_screens(screens: &[Screen], heights: &[f32]) -> Result<Vec<(RECT, i32)>, String> {
    let all: Vec<(RECT, f32)> = if screens.is_empty() {
        monitors()?.into_iter().map(|m| (m.rcMonitor, 1.0)).collect()
    } else {
        screens.iter().map(|s| (screens::rect_to_win(s.info.rect), s.info.scale)).collect()
    };
    Ok(all.into_iter().flat_map(|(r, scale)| heights.iter().map(move |h| (r, physical_height(*h, scale)))).collect())
}

fn emit_busy(emit: &Emit, reported: &mut Option<String>, reason: String) {
    if reported.as_deref() != Some(reason.as_str()) {
        *reported = Some(reason.clone());
        emit(Event::TaskbarBusy(reason));
    }
}

/// `height` là chiều cao của thanh không đặt được, âm khi nó ở mép dưới.
fn reason_for_monitor(monitor: RECT, height: i32, own: &[HWND]) -> String {
    let below = height < 0;
    let tb = taskbars().unwrap_or_default();
    let ms = monitors().unwrap_or_default();
    let work = ms.iter().find(|m| m.rcMonitor == monitor).map_or(
        RECT { top: monitor.top + 48, bottom: monitor.bottom - 48, ..monitor },
        |m| m.rcWork,
    );
    // Ở mép dưới thì thanh tự ẩn luôn là taskbar của Windows.
    let auto_hwnd = if below { None } else { foreign_autohide_top(monitor, &tb, own) };
    let app = find_occupying_app(monitor, work, below, auto_hwnd, own);
    busy_reason(app.as_deref())
}

fn own_hwnds(bars: &[Bar]) -> Vec<HWND> {
    bars.iter().map(Bar::hwnd).collect()
}

fn bars_all_reserved(bars: &[Bar], ms: &[MONITORINFO]) -> bool {
    bars.iter().all(|bar| {
        ms.iter()
            .find(|m| m.rcMonitor == bar.monitor)
            .is_some_and(|m| bar.reserved(m.rcWork))
    })
}

fn reregister_missing_bars(
    bars: &mut [Bar],
    ms: &[MONITORINFO],
    force_all: bool,
    emit: &Emit,
    busy_reported: &mut Option<String>,
) -> bool {
    let mut all_ok = true;
    for i in 0..bars.len() {
        let already = !force_all
            && ms
                .iter()
                .find(|m| m.rcMonitor == bars[i].monitor)
                .is_some_and(|m| bars[i].reserved(m.rcWork));
        if already {
            continue;
        }
        match bars[i].ensure_registered() {
            Ok(()) => {}
            Err(BarErr::Occupied) => {
                all_ok = false;
                let own = own_hwnds(bars);
                let reason = reason_for_monitor(bars[i].monitor, bars[i].height, &own);
                emit_busy(emit, busy_reported, reason);
            }
            Err(BarErr::Failed(_)) => {
                all_ok = false;
            }
        }
        hide_all_taskbars();
        let _ = pump_messages();
    }
    if all_ok {
        *busy_reported = None;
    }
    all_ok
}

/// Đưa các thanh về đúng danh sách màn hình và chiều cao. Trả về lý do nếu còn màn nào chưa chừa được chỗ.
fn apply_screen_update(
    keeper: &Rc<RefCell<Keeper>>,
    bars: &mut Vec<Bar>,
    screens: &[Screen],
    heights: &[f32],
) -> Result<(), Option<String>> {
    let targets = targets_from_screens(screens, heights).map_err(|_| None)?;
    let work = |rect: RECT| monitors().ok().and_then(|ms| ms.iter().find(|m| m.rcMonitor == rect).map(|m| m.rcWork));
    let mut spare = std::mem::take(bars);
    // Thanh đúng mép thì giữ lại, thanh thừa trên cùng màn hình thì sang mép còn thiếu, còn nữa thì mới bỏ hay tạo.
    let mut take = |want: &dyn Fn(&Bar) -> bool| spare.iter().position(want).map(|i| spare.swap_remove(i));
    let mut pairs: Vec<((RECT, i32), Option<Bar>)> =
        targets.iter().map(|&(r, h)| ((r, h), take(&|b| b.monitor == r && b.below() == (h < 0)))).collect();
    for ((r, _), bar) in pairs.iter_mut().filter(|p| p.1.is_none()) {
        *bar = take(&|b| b.monitor == *r);
    }
    drop(spare);
    let mut result = Ok(());
    for ((rect, h_px), bar) in pairs {
        let done = match bar {
            Some(b) if b.height == h_px && work(rect).is_some_and(|w| b.reserved(w)) => {
                bars.push(b);
                continue;
            }
            Some(mut b) => {
                let done = b.resize(h_px);
                bars.push(b);
                done
            }
            None => Bar::new(keeper, rect, h_px).map(|b| bars.push(b)),
        };
        match done {
            Ok(()) => {}
            Err(BarErr::Occupied) => result = Err(Some(reason_for_monitor(rect, h_px, &own_hwnds(bars)))),
            Err(BarErr::Failed(_)) => result = result.and(Err(None)),
        }
        hide_all_taskbars();
        let _ = pump_messages();
    }
    hide_all_taskbars();
    result
}

/// Màn hình và chiều cao đang cần chừa, cùng số lần còn được thử khi Explorer chưa nhận.
struct Wanted {
    screens: Vec<Screen>,
    heights: Vec<f32>,
    tries: u8,
}

const RETRY_MS: u32 = 250;
const RETRIES: u8 = 12;

fn retry_warning(tries: u8, result: Result<(), Option<String>>) -> Option<String> {
    (tries == 0).then(|| result.err().flatten().unwrap_or_else(|| t!("Không giữ được chỗ cho thanh", "Cannot reserve bar space").into()))
}

impl Wanted {
    fn apply(&mut self, keeper: &Rc<RefCell<Keeper>>, bars: &mut Vec<Bar>, emit: &Emit, busy_reported: &mut Option<String>) {
        let result = apply_screen_update(keeper, bars, &self.screens, &self.heights);
        // Explorer có thể nhận lời rồi vẫn chưa đổi vùng làm việc, nên xem lại vùng đó chứ không chỉ tin kết quả trả về.
        let settled = result.is_ok() && monitors().is_ok_and(|ms| bars_all_reserved(bars, &ms));
        if settled {
            self.tries = 0;
            *busy_reported = None;
            return;
        }
        self.tries = self.tries.saturating_sub(1);
        // Chỉ báo có app khác chiếm chỗ khi đã thử đủ, để không báo nhầm lúc Explorer đang bận.
        if let Some(reason) = retry_warning(self.tries, result) {
            emit_busy(emit, busy_reported, reason);
        }
    }
}

/// Explorer áp dụng từng mép một và có thể trễ, nên chỗ thừa phải còn đó một lúc mới dọn.
const LEFTOVER_WAIT: Duration = Duration::from_millis(1_500);

/// Chỗ trống do thanh đã đi khỏi để lại, và số lần đã dọn từ lần đổi chỗ gần nhất.
#[derive(Default)]
struct Leftover {
    since: Option<Instant>,
    cleaned: u8,
}

impl Leftover {
    /// Tới lúc dọn chưa. Dọn vài lần không được thì thôi, để không giằng co với app khác.
    fn clean_now(&mut self, found: bool, now: Instant) -> bool {
        if !found || self.cleaned >= 3 {
            self.since = None;
            return false;
        }
        let ready = now.duration_since(*self.since.get_or_insert(now)) >= LEFTOVER_WAIT - Duration::from_millis(100);
        self.cleaned += u8::from(ready);
        ready
    }
}

enum ExitMode {
    LocalDrop,
    ParentExited,
    GlobalStopped,
}

fn open_guard_handles() -> Result<Option<(OwnedHandle, OwnedHandle)>, String> {
    let Ok(raw_pid) = env::var(GUARD_PID_ENV) else {
        return Ok(None);
    };
    let pid: u32 = raw_pid
        .parse()
        .map_err(|_| t!("PID tiến trình canh chừng không hợp lệ", "Invalid guard PID").to_string())?;
    if pid == 0 {
        return Ok(None);
    }
    // SAFETY: Mở handle chờ tiến trình cha và sự kiện dừng toàn phiên do guard tạo.
    unsafe {
        let parent = OwnedHandle(
            OpenProcess(PROCESS_SYNCHRONIZE, false, pid)
                .map_err(|e| format!("OpenProcess(guard): {e}"))?,
        );
        let stop = OwnedHandle(
            OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, STOP_NAME)
                .map_err(|e| format!("OpenEventW(stop): {e}"))?,
        );
        if WaitForSingleObject(parent.raw(), 0) != WAIT_TIMEOUT
            || WaitForSingleObject(stop.raw(), 0) != WAIT_TIMEOUT
        {
            return Err(t!("Phiên canh chừng đã dừng", "Guard stopped").into());
        }
        Ok(Some((parent, stop)))
    }
}

fn run_hidden_thread(
    initial_screens: Vec<Screen>,
    heights: Vec<f32>,
    emit: Emit,
    local_stop_addr: usize,
    update_addr: usize,
    pending: Pending,
    ready_tx: mpsc::SyncSender<Result<(), String>>,
) {
    REBUILD_PENDING.set(false);
    POS_PENDING.set(false);
    TRAY_SHOWN.with_borrow_mut(Vec::clear);

    let worker_guard = match acquire_mutex(WORKER_NAME, 3000) {
        Ok(Some(g)) => g,
        Ok(None) => {
            let _ = ready_tx.send(Err(t!("Đang có phiên ẩn taskbar khác chạy", "Another taskbar guard is running").into()));
            return;
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let guard_handles = match open_guard_handles() {
        Ok(h) => h,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let path = match state_path() {
        Ok(p) => p,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    // Nếu còn file trạng thái từ lần sập trước thì khôi phục xong rồi mới ghi trạng thái mới.
    if path.try_exists().unwrap_or(false)
        && let Err(e) = restore_with_stats(&path, false)
    {
        let _ = ready_tx.send(Err(e));
        return;
    }

    let ms = match monitors_without_old_strips() {
        Ok(m) => m,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    let tb = match taskbars() {
        Ok(b) => b,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };
    if !primary(&tb) {
        let _ = ready_tx.send(Err(t!("Không tìm thấy taskbar của Windows", "Windows taskbar not found").into()));
        return;
    }
    // Ở mép dưới thì taskbar của Windows đang chiếm chỗ, nên chỉ biết có thanh khác hay không sau khi đã ẩn nó.
    if heights.iter().any(|h| *h > 0.0)
        && let Some(reason) = detect_conflict(&ms, &tb, &[])
    {
        let _ = ready_tx.send(Err(reason));
        return;
    }

    let targets = match targets_from_screens(&initial_screens, &heights) {
        Ok(t) => t,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    if let Some(parent) = path.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        let _ = ready_tx.send(Err(format!("create_dir_all: {e}")));
        return;
    }
    if let Err(e) = save_state(&path, &snapshot(&ms)) {
        let _ = ready_tx.send(Err(format!("save_state: {e}")));
        return;
    }

    // Thứ tự chống nháy lúc mở: gắn hook -> ẩn taskbar trước -> bật tự ẩn -> ẩn và bơm tin -> đăng ký AppBar từng màn.
    let keeper = Rc::new(RefCell::new(Keeper::default()));
    let setup = (|| -> Result<(ExplorerHook, Vec<Bar>, HWND), String> {
        ensure_bar_class()?;
        // Nghe Explorer mở lại và vùng làm việc bị đổi.
        let ear = hidden_window(RECT::default()).map_err(|_| t!("Không tạo được cửa sổ nghe Explorer", "Cannot create Explorer listener").to_string())?;
        let hook = watch_explorer()?;
        hide_all_taskbars();
        set_auto(true)?;
        hide_all_taskbars();
        let _ = pump_messages();

        let mut bars = Vec::with_capacity(targets.len());
        for (rect, h_px) in targets {
            match Bar::new(&keeper, rect, h_px) {
                Ok(bar) => bars.push(bar),
                Err(BarErr::Occupied) => {
                    let own = own_hwnds(&bars);
                    return Err(reason_for_monitor(rect, h_px, &own));
                }
                Err(BarErr::Failed(e)) => return Err(e),
            }
            hide_all_taskbars();
            let _ = pump_messages();
        }
        Ok((hook, bars, ear))
    })();

    let (mut hook, mut bars, ear) = match setup {
        Ok(pair) => pair,
        Err(e) => {
            let _ = restore_with_stats(&path, false);
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let expected_taskbars = tb.len().max(1);
    let mut last_rebuilt_pid = Some(hook.pid);
    let mut awaiting_explorer = false;
    let mut hide_at = None;
    let mut recent = Vec::new();
    let mut early_attempted = false;
    let mut busy_reported: Option<String> = None;
    let mut leftover = Leftover::default();
    RECHECK.set(Some(Instant::now() + LEFTOVER_WAIT));

    if ready_tx.send(Ok(())).is_err() {
        drop(hook);
        drop(bars);
        let _ = restore_with_stats(&path, false);
        drop(worker_guard);
        return;
    }

    let local_stop = HANDLE(local_stop_addr as *mut c_void);
    let update_event = HANDLE(update_addr as *mut c_void);
    let has_guard = guard_handles.is_some();
    let mut wanted: Option<Wanted> = None;
    let mut wait_handles = Vec::with_capacity(5);

    let exit_mode = loop {
        wait_handles.clear();
        wait_handles.push(local_stop);
        wait_handles.push(update_event);
        if let Some((ref parent, ref gstop)) = guard_handles {
            wait_handles.push(parent.raw());
            wait_handles.push(gstop.raw());
        }
        let watching_explorer = hook.process.is_some();
        if let Some(ref proc_h) = hook.process {
            wait_handles.push(proc_h.raw());
        }

        let retrying = wanted.as_ref().is_some_and(|w| w.tries > 0);
        let mut limit = if retrying { RETRY_MS } else { INFINITE };
        // Lúc đăng ký AppBar cũng bơm tin, có thể đã nhận lần hiện cuối trước khi vào vòng chờ.
        if TRAY_SHOWN.with_borrow(|list| !list.is_empty()) { limit = 0; }
        for at in [RECHECK.get(), hide_at].into_iter().flatten() {
            limit = limit.min(at.saturating_duration_since(Instant::now()).as_millis().max(1) as u32);
        }
        // SAFETY: Mọi handle trong wait_handles đều đang mở và sống suốt lời gọi chờ.
        let wait =
            unsafe { MsgWaitForMultipleObjects(Some(&wait_handles), false, limit, QS_ALLINPUT) };
        if wait == WAIT_FAILED {
            break ExitMode::LocalDrop;
        }
        match classify_wake(wait, has_guard, watching_explorer) {
            _ if wait == WAIT_TIMEOUT => {
                if retrying && limit == RETRY_MS && let Some(w) = &mut wanted {
                    w.apply(&keeper, &mut bars, &emit, &mut busy_reported);
                }
            }
            Wake::LocalStop | Wake::Other => break ExitMode::LocalDrop,
            Wake::ParentExit => break ExitMode::ParentExited,
            Wake::GlobalStop => break ExitMode::GlobalStopped,
            Wake::Update => {
                let next = pending.lock().ok().and_then(|mut g| g.take());
                if let Some((screens, heights)) = next {
                    leftover = Leftover::default();
                    RECHECK.set(Some(Instant::now() + LEFTOVER_WAIT));
                    let mut w = Wanted { screens, heights, tries: RETRIES };
                    w.apply(&keeper, &mut bars, &emit, &mut busy_reported);
                    wanted = Some(w);
                }
            }
            Wake::ExplorerExit => {
                // Explorer vừa tắt: tạm nghe mọi PID để ẩn taskbar mới ngay trước khi TaskbarCreated tới.
                if let Ok(global_hook) = install_hook(0) {
                    hook = global_hook;
                }
                awaiting_explorer = true;
                early_attempted = false;
                hide_all_taskbars();
            }
            Wake::Messages => {}
        }

        if !pump_messages() {
            break ExitMode::LocalDrop;
        }

        let shown = TRAY_SHOWN.take();
        if awaiting_explorer && !shown.is_empty() {
            recent.clear();
            hide_at = None;
            hide_all_taskbars();
        } else if !shown.is_empty() || hide_at.is_some() {
            hide_at = hide_shown(&mut recent, &shown, Instant::now(), |h| {
                // HWND có thể đã đóng và được tái sử dụng trong lúc chờ.
                if taskbar(h) { hide_verified(h); }
            });
        }
        // Nếu đủ các taskbar của Explorer mới đã xuất hiện và bị ẩn, thử giữ chỗ sớm trước TaskbarCreated.
        if !shown.is_empty()
            && awaiting_explorer
            && !early_attempted
            && let Ok(cur_tb) = taskbars()
            && primary(&cur_tb)
            && cur_tb.len() >= expected_taskbars
        {
            early_attempted = true;
            if let Ok(new_hook) = watch_explorer() {
                let new_pid = new_hook.pid;
                hook = new_hook;
                let _ = set_auto(true);
                hide_all_taskbars();
                if let Ok(cur_ms) = monitors()
                    && reregister_missing_bars(&mut bars, &cur_ms, true, &emit, &mut busy_reported)
                {
                    last_rebuilt_pid = Some(new_pid);
                }
            }
        }

        if REBUILD_PENDING.replace(false)
            && let Ok(cur_tb) = taskbars()
            && let Some(cur_pid) = primary_explorer_pid(&cur_tb)
        {
            if hook.pid != cur_pid
                && let Ok(new_hook) = watch_explorer()
            {
                hook = new_hook;
            }
            hide_all_taskbars();
            let _ = set_auto(true);
            hide_all_taskbars();

            if let Ok(cur_ms) = monitors() {
                let already_ready =
                    last_rebuilt_pid == Some(cur_pid) && bars_all_reserved(&bars, &cur_ms);
                if !already_ready {
                    let force = last_rebuilt_pid != Some(cur_pid);
                    if reregister_missing_bars(&mut bars, &cur_ms, force, &emit, &mut busy_reported)
                    {
                        last_rebuilt_pid = Some(cur_pid);
                    }
                }
            }
            awaiting_explorer = false;
            early_attempted = true;
        }

        // Xét cả khi hàng đợi luôn có tin. Dùng lại đường kiểm vùng làm việc của SPI_SETWORKAREA.
        if RECHECK.with(|due| take_recheck(due, Instant::now())) {
            hide_all_taskbars();
            POS_PENDING.set(true);
        }

        // Đang đổi chỗ dở: Explorer áp dụng từng mép một, mép sau có thể trễ hơn nửa giây. Kết luận lúc này thì tưởng nhầm
        // phần chưa đổi là của app khác, nên để nhịp thử lại lo, xong xuôi mới xem.
        let moving = wanted.as_ref().is_some_and(|w| w.tries > 0);
        if !moving
            && hide_at.is_none()
            && RECHECK.get().is_none()
            && POS_PENDING.replace(false)
            && hook.process.is_some()
            && let (Ok(cur_ms), Ok(cur_tb)) = (monitors(), taskbars())
        {
            let own = own_hwnds(&bars);
            let mut any_conflict = false;
            for bar in &mut bars {
                let Some(m) = cur_ms.iter().find(|m| m.rcMonitor == bar.monitor) else {
                    continue;
                };
                let below = bar.height < 0;
                // Ở mép dưới thì thanh tự ẩn luôn là taskbar của Windows.
                let auto_hwnd = if below { None } else { foreign_autohide_top(m.rcMonitor, &cur_tb, &own) };
                if auto_hwnd.is_some() || bar.pushed(m.rcWork) {
                    any_conflict = true;
                    let app = find_occupying_app(m.rcMonitor, m.rcWork, below, auto_hwnd, &own);
                    emit_busy(&emit, &mut busy_reported, busy_reason(app.as_deref()));
                } else if !bar.reserved(m.rcWork) {
                    match bar.position() {
                        Ok(()) => {}
                        Err(BarErr::Occupied) => {
                            any_conflict = true;
                            let reason = reason_for_monitor(bar.monitor, bar.height, &own);
                            emit_busy(&emit, &mut busy_reported, reason);
                        }
                        Err(BarErr::Failed(_)) => {}
                    }
                }
            }
            if !any_conflict {
                busy_reported = None;
            }
            let areas = leftovers(&cur_ms, &bars);
            if leftover.clean_now(!areas.is_empty(), Instant::now()) {
                for area in areas {
                    let _ = set_work_area(area);
                }
            }
            if leftover.since.is_some() {
                RECHECK.set(Some(Instant::now() + LEFTOVER_WAIT));
            }
        }
    };

    // Luôn gỡ hook và AppBar trước khi khôi phục taskbar.
    drop(hook);
    drop(bars);
    drop(keeper);
    // SAFETY: Cửa sổ nghe thuộc chính luồng này.
    unsafe {
        let _ = DestroyWindow(ear);
    }

    match exit_mode {
        ExitMode::LocalDrop => {
            let _ = restore_with_stats(&path, false);
            drop(worker_guard);
        }
        ExitMode::ParentExited => {
            let orphan = guard_handles.as_ref().is_some_and(|(_, gstop)| {
                // SAFETY: Handle sự kiện dừng còn hiệu lực cho tới cuối hàm này.
                unsafe { WaitForSingleObject(gstop.raw(), 0) == WAIT_TIMEOUT }
            });
            if orphan {
                let _ = restore_with_stats(&path, false);
            }
            drop(worker_guard);
            std::process::exit(0);
        }
        ExitMode::GlobalStopped => {
            drop(worker_guard);
            std::process::exit(0);
        }
    }
}

// ---- Giao diện công khai ----

/// Giữ taskbar đang ẩn và vùng giữ chỗ trên các màn hình; `Drop` sẽ trả lại taskbar.
pub struct Hidden {
    stop: SyncEvent,
    update_event: SyncEvent,
    pending: Pending,
    thread: Option<JoinHandle<()>>,
}

impl Hidden {
    /// `heights` là chiều cao các dải giữ chỗ trên mỗi màn hình, mỗi mép nhiều nhất một dải. Số âm là giữ ở mép dưới.
    pub fn start(screens: &[Screen], heights: &[f32], emit: Emit) -> Result<Self, String> {
        // Lúc vừa đăng nhập, Explorer có taskbar rồi nhưng có thể chưa nhận thanh giữ chỗ.
        for _ in 0..10 {
            match Self::try_start(screens, heights, emit.clone()) {
                Err(_) if explorer_is_new() => thread::sleep(Duration::from_millis(500)),
                done => return done,
            }
        }
        Self::try_start(screens, heights, emit)
    }

    fn try_start(screens: &[Screen], heights: &[f32], emit: Emit) -> Result<Self, String> {
        screens::ensure_dpi_aware();
        let stop = SyncEvent::new(true)?;
        let update_event = SyncEvent::new(false)?;
        let pending = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::sync_channel(1);

        let (initial, heights) = (screens.to_vec(), heights.to_vec());
        let stop_addr = stop.addr();
        let update_addr = update_event.addr();
        let pending_clone = Arc::clone(&pending);

        let handle = thread::Builder::new()
            .name("taskbar".into())
            .spawn(move || {
                run_hidden_thread(
                    initial,
                    heights,
                    emit,
                    stop_addr,
                    update_addr,
                    pending_clone,
                    tx,
                );
            })
            .map_err(|e| tf!("Không tạo được luồng ẩn taskbar: {e}", "Cannot start taskbar thread: {e}"))?;

        match rx.recv() {
            Ok(Ok(())) => Ok(Self {
                stop,
                update_event,
                pending,
                thread: Some(handle),
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                Err(t!("Luồng ẩn taskbar thoát bất ngờ", "Taskbar thread stopped unexpectedly").into())
            }
        }
    }

    pub fn update(&mut self, screens: &[Screen], heights: &[f32]) {
        if let Ok(mut slot) = self.pending.lock() {
            *slot = Some((screens.to_vec(), heights.to_vec()));
        }
        self.update_event.signal();
    }
}

impl Drop for Hidden {
    fn drop(&mut self) {
        self.stop.signal();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Lúc đăng nhập Pilune có thể lên trước Explorer. Chờ tới khi có desktop và taskbar, quá hạn thì cứ chạy tiếp.
fn wait_explorer(ready: impl Fn() -> bool, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    while !ready() {
        if Instant::now() >= end {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
    true
}

fn explorer_ready() -> bool {
    // SAFETY: Không có tham số, chỉ đọc cửa sổ desktop của phiên này.
    !unsafe { GetShellWindow() }.is_invalid() && taskbars().is_ok_and(|bars| primary(&bars))
}

/// Explorer vừa mở chưa đầy một phút, có thể chưa kịp nhận thanh.
fn explorer_is_new() -> bool {
    let Some(pid) = taskbars().ok().and_then(|bars| primary_explorer_pid(&bars)) else { return false };
    let mut t = [FILETIME::default(); 4];
    // SAFETY: Chỉ xin quyền đọc, bốn mốc giờ nằm trên stack và handle tự đóng.
    let (now, read) = unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return false };
        let process = OwnedHandle(process);
        let [made, exit, kernel, user] = &mut t;
        let read = GetProcessTimes(process.raw(), made, exit, kernel, user);
        (GetSystemTimeAsFileTime(), read)
    };
    let ticks = |f: FILETIME| u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime);
    read.is_ok() && ticks(now).saturating_sub(ticks(t[0])) < 60 * 10_000_000
}

fn guard_inner(bar_args: &[&str]) -> Result<u8, String> {
    screens::ensure_dpi_aware();
    let Some(_session_lock) = acquire_mutex(LOCK_NAME, 0)? else {
        // Đã có bản canh chừng khác đang chạy thì thoát êm.
        return Ok(0);
    };
    wait_explorer(explorer_ready, Duration::from_secs(30));
    if crate::update::install_waiting() {
        return Ok(0);
    }
    // Chờ tiến trình con mồ côi (nếu có) hoàn tất trả taskbar trước khi kiểm tra trạng thái.
    let _ = acquire_mutex(WORKER_NAME, 3000)?;

    let path = state_path()?;
    restore_with_stats(&path, false)?;

    // SAFETY: Tạo sự kiện dừng thủ công dùng chung trong phiên và bảo đảm trạng thái ban đầu chưa bật.
    let stop = OwnedHandle(unsafe {
        let h = CreateEventW(None, true, false, STOP_NAME)
            .map_err(|e| format!("CreateEventW(stop): {e}"))?;
        let _ = ResetEvent(h);
        h
    });
    let _ctrl = CtrlGuard::install(stop.raw());

    let exe = env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut restarts = Restarts::default();

    loop {
        let mut child = Command::new(&exe)
            .args(bar_args)
            .env(GUARD_PID_ENV, std::process::id().to_string())
            .spawn()
            .map_err(|e| format!("spawn: {e}"))?;
        let child_handle = HANDLE(child.as_raw_handle());

        // SAFETY: child giữ handle còn sống suốt các lần chờ; stop sống đến hết hàm này.
        let (wait, stopped) = unsafe {
            let w = WaitForMultipleObjects(&[child_handle, stop.raw()], false, INFINITE);
            if w != WAIT_OBJECT_0 {
                let _ = SetEvent(stop.raw());
                if WaitForSingleObject(child_handle, 1500) != WAIT_OBJECT_0 {
                    let _ = child.kill();
                }
            }
            let s = w != WAIT_OBJECT_0 || WaitForSingleObject(stop.raw(), 0) == WAIT_OBJECT_0;
            (w, s)
        };
        let status = child.wait().map_err(|e| format!("wait: {e}"))?;
        if wait == WAIT_FAILED {
            let _ = restore_with_stats(&path, false);
            return Err(t!("WaitForMultipleObjects thất bại", "WaitForMultipleObjects failed").into());
        }

        restore_with_stats(&path, false)?;
        if stopped {
            crate::banners::restore();
            return Ok(0);
        }
        match status.code().unwrap_or(-1) {
            0 => return Ok(0),
            code if code == i32::from(BUSY_CODE) => return Ok(BUSY_CODE),
            _ => {
                let _ = writeln!(io::stdout(), "restored=1");
                let _ = io::stdout().flush();
                if !restarts.allow(Instant::now()) {
                    crate::banners::restore();
                    return Ok(LIMIT_CODE);
                }
            }
        }
    }
}

/// Mở chính exe hiện tại với `bar_args`, trông chừng và luôn trả taskbar khi tiến trình con kết thúc.
pub fn guard(bar_args: &[&str]) -> ExitCode {
    match guard_inner(bar_args) {
        Ok(code) => ExitCode::from(code),
        Err(_) => {
            let _ = writeln!(io::stderr(), "ok=0");
            ExitCode::from(1)
        }
    }
}

fn restore_inner() -> Result<(), String> {
    screens::ensure_dpi_aware();
    // SAFETY: Nếu đang có phiên canh chừng chạy, báo hiệu dừng trước khi chờ khoá.
    unsafe {
        if let Ok(stop) = OpenEventW(EVENT_MODIFY_STATE, false, STOP_NAME) {
            let _guard = OwnedHandle(stop);
            let _ = SetEvent(stop);
        }
    }
    let Some(_session_lock) = acquire_mutex(LOCK_NAME, 4000)? else {
        return Err("busy".into());
    };
    let Some(_worker_lock) = acquire_mutex(WORKER_NAME, 4000)? else {
        return Err("worker".into());
    };
    drop(_worker_lock);
    restore_with_stats(&state_path()?, true)
}

/// Luôn trả lại taskbar, trạng thái tự ẩn và vùng làm việc từ file đã lưu.
pub fn restore() -> ExitCode {
    match restore_inner() {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => {
            let _ = writeln!(io::stderr(), "ok=0");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bỏ thanh mà tiến trình giữ chỗ không hiểu thì phần màn hình đó trống mãi.
    #[test]
    fn dropping_a_bar_sends_a_command_the_keeper_understands() {
        let keep_line = |line: &str| keep(line, &mut vec![]).is_ok();
        assert!(!keep_line("unknown 7"));
        assert!(keep_line(&clear_line(7)));
    }

    #[test]
    fn starting_before_explorer_waits_for_it() {
        let asked = Cell::new(0);
        assert!(wait_explorer(|| asked.replace(asked.get() + 1) == 3, Duration::from_secs(5)));
        assert_eq!(asked.get(), 4);
        assert!(!wait_explorer(|| false, Duration::from_millis(60)), "không có Explorer thì vẫn phải chạy tiếp");
    }

    #[test]
    fn first_show_is_hidden_immediately_per_monitor_and_only_repeats_wait() {
        use windows::Win32::System::StationsAndDesktops::{CreateDesktopW, SetThreadDesktop};
        // SAFETY: Không chuyển desktop nhập liệu. Chỉ tạo, ẩn và hiện lại hai cửa sổ của bài thử.
        unsafe {
            let desk = CreateDesktopW(w!("PiluneThuAnThanh"), None, None, Default::default(), 0x1ff, None).unwrap();
            SetThreadDesktop(desk).unwrap();
            let make = || CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, w!("STATIC"), None, WS_POPUP,
                0, 0, 160, 32, None, None, None, None,
            ).unwrap();
            let pair = [make(), make()];
            let start = Instant::now();
            let mut recent = Vec::new();
            let at = |ms| start + Duration::from_millis(ms);
            let calls = Cell::new(0);
            let hide = |h| {
                calls.set(calls.get() + 1);
                hide_verified(h);
            };
            for (ms, h) in pair.into_iter().enumerate() {
                let _ = ShowWindow(h, SW_SHOWNA);
                assert!(visible(h));
                assert_eq!(hide_shown(&mut recent, &[h], at(ms as u64), hide), None);
                assert!(!visible(h));
            }
            assert_eq!(calls.get(), 2);
            for ms in [2, 4, 8, 13, 17, 24, 29, 31] {
                for h in pair { let _ = ShowWindow(h, SW_SHOWNA); }
                assert_eq!(hide_shown(&mut recent, &pair, at(ms), hide), Some(at(32)));
            }
            assert_eq!(calls.get(), 2);
            assert_eq!(hide_shown(&mut recent, &[], at(32), hide), Some(at(33)));
            assert_eq!(hide_shown(&mut recent, &[], at(33), hide), None);
            assert_eq!(calls.get(), 4);
            for h in pair {
                assert!(!visible(h));
                let _ = ShowWindow(h, SW_SHOWNA);
                assert_eq!(hide_shown(&mut recent, &[h], at(500), hide), None);
                assert!(!visible(h));
                let _ = ShowWindow(h, SW_SHOWNA);
                assert!(visible(h));
                DestroyWindow(h).unwrap();
            }
            assert_eq!(calls.get(), 6);
            assert_eq!(hide_shown(&mut recent, &[], at(600), hide), None);
            assert_eq!(calls.get(), 6);
        }
    }

    const MAIN: RECT = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    const WORK: RECT = RECT {
        bottom: 1032,
        ..MAIN
    };
    const LEFT: RECT = RECT {
        left: -1280,
        top: -200,
        right: 0,
        bottom: 824,
    };

    fn screen(bounds: RECT, work: RECT) -> MONITORINFO {
        MONITORINFO {
            rcMonitor: bounds,
            rcWork: work,
            ..Default::default()
        }
    }

    #[test]
    fn wake_check_once() {
        let now = Instant::now();
        let due = Cell::new(Some(now + Duration::from_millis(1500)));
        assert!(!take_recheck(&due, now + Duration::from_millis(1499)));
        assert!(take_recheck(&due, now + Duration::from_millis(1500)));
        assert!(!take_recheck(&due, now + Duration::from_secs(2)));
    }

    #[test]
    fn legacy_state_keeps_autohide() {
        let path = std::env::temp_dir().join(format!("pilune-guard-{}-legacy.json", std::process::id()));
        fs::write(&path, "[true,[[0,0,1920,1040]]]").unwrap();
        let state = load_state_strict(&path).unwrap();
        assert!(state.autohide && state.work_areas.is_empty());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn retry_exhaustion_reports_unsettled_and_failed() {
        assert!(retry_warning(1, Err(None)).is_none());
        assert!(retry_warning(0, Err(None)).is_some());
        assert!(retry_warning(0, Ok(())).is_some());
        assert_eq!(retry_warning(0, Err(Some("bận".into()))).as_deref(), Some("bận"));
    }

    #[test]
    fn state_round_trip() {
        let path =
            std::env::temp_dir().join(format!("pilune-guard-{}-round.json", std::process::id()));
        let s = TaskbarState {
            autohide: true,
            work_areas: vec![(LEFT, LEFT), (MAIN, WORK)],
        };
        save_state(&path, &s).unwrap();
        assert_eq!(load_state(&path), s);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn corrupt_state_returns_default() {
        let base = std::env::temp_dir();
        for (tag, bytes) in [
            ("truncated", &b"[true,[["[..]),
            ("garbage", &b"khong phai json"[..]),
            ("bad-rect", &b"[true,[[100,0,50,100]]]"[..]),
            ("empty-areas", &b"[true,[]]"[..]),
        ] {
            let path = base.join(format!("pilune-guard-{}-{tag}.json", std::process::id()));
            fs::write(&path, bytes).unwrap();
            assert_eq!(load_state(&path), TaskbarState::default(), "case {tag}");
            let _ = fs::remove_file(path);
        }
    }

    #[test]
    fn restarts_sliding_window() {
        let t = Instant::now();
        let mut r = Restarts::default();
        for i in [0, 10, 20] {
            assert!(r.allow(t + Duration::from_secs(i)));
        }
        assert!(!r.allow(t + Duration::from_secs(59)));
        assert!(r.allow(t + Duration::from_secs(60)));
        assert!(!r.allow(t + Duration::from_secs(61)));
    }

    #[test]
    fn explorer_can_finish_without_spi() {
        let screens = [screen(MAIN, MAIN), screen(LEFT, LEFT)];
        assert_eq!(
            area_plan(&screens, &[(MAIN, WORK), (LEFT, LEFT)], Duration::from_millis(999)),
            Areas::Wait
        );
        let ready = [screen(MAIN, WORK), screen(LEFT, LEFT)];
        assert_eq!(
            area_plan(&ready, &[(MAIN, WORK), (LEFT, LEFT)], Duration::from_millis(800)),
            Areas::Ready
        );
        assert_eq!(
            area_plan(&ready, &[(MAIN, WORK), (LEFT, LEFT)], Duration::from_secs(1)),
            Areas::Ready
        );
    }

    #[test]
    fn fallback_only_changes_still_wrong_matching_monitors() {
        let screens = [screen(LEFT, LEFT), screen(MAIN, MAIN)];
        assert_eq!(
            area_plan(&screens, &[(MAIN, WORK), (LEFT, LEFT)], Duration::from_secs(1)),
            Areas::Set(vec![WORK])
        );
        assert_eq!(
            area_plan(&screens, &[(LEFT, LEFT)], Duration::from_secs(1)),
            Areas::Ready
        );
    }

    #[test]
    fn wake_indices_track_guard_and_explorer_handles() {
        // Không có guard: [local_stop=0, update=1, explorer?=2]
        assert_eq!(classify_wake(WAIT_OBJECT_0, false, false), Wake::LocalStop);
        assert_eq!(classify_wake(WAIT_EVENT(1), false, false), Wake::Update);
        assert_eq!(classify_wake(WAIT_EVENT(2), false, false), Wake::Messages);
        assert_eq!(
            classify_wake(WAIT_EVENT(2), false, true),
            Wake::ExplorerExit
        );
        assert_eq!(classify_wake(WAIT_EVENT(3), false, true), Wake::Messages);

        // Có guard: [local_stop=0, update=1, parent=2, global_stop=3, explorer?=4]
        assert_eq!(classify_wake(WAIT_EVENT(2), true, true), Wake::ParentExit);
        assert_eq!(classify_wake(WAIT_EVENT(3), true, true), Wake::GlobalStop);
        assert_eq!(classify_wake(WAIT_EVENT(4), true, true), Wake::ExplorerExit);
        assert_eq!(classify_wake(WAIT_EVENT(5), true, true), Wake::Messages);
        assert_eq!(classify_wake(WAIT_EVENT(4), true, false), Wake::Messages);
        assert_eq!(classify_wake(WAIT_TIMEOUT, true, true), Wake::Other);
    }

    #[test]
    fn unplug_secondary_keeps_primary_area() {
        assert_eq!(matching_area(MAIN, &[(LEFT, LEFT), (MAIN, WORK)]), Some(WORK));
        assert_eq!(matching_area(MAIN, &[(LEFT, LEFT)]), None);
    }

    #[test]
    fn resolution_change_skips_old_area() {
        for m in [
            RECT { bottom: 1200, ..MAIN },
            RECT {
                right: 2560,
                ..MAIN
            },
            RECT {
                bottom: 900,
                ..MAIN
            },
            RECT { top: -10, ..MAIN },
            RECT { left: -10, ..MAIN },
        ] {
            assert_eq!(matching_area(m, &[(MAIN, WORK)]), None);
        }
    }

    #[test]
    fn negative_coordinates() {
        let saved = RECT {
            bottom: 776,
            ..LEFT
        };
        assert_eq!(matching_area(LEFT, &[(MAIN, WORK), (LEFT, saved)]), Some(saved));
    }

    #[test]
    fn bottom_taskbar_leaves_room() {
        assert_eq!(matching_area(MAIN, &[(MAIN, WORK)]), Some(WORK));
    }

    #[test]
    fn top_edge_on_negative_monitor() {
        let m = RECT {
            left: -1920,
            top: -400,
            right: 0,
            bottom: 680,
        };
        let mut work = m;
        assert!(!occupied(m, work, false));
        work.top += 48;
        assert!(occupied(m, work, false));
        assert!(occupied(m, m, true));
        assert_eq!(strip(m, 48).bottom, -352);
    }

    #[test]
    fn space_nobody_uses_is_given_back() {
        let screen = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let stuck = RECT { top: 60, bottom: 1032, ..screen };
        let fix = |held, used: [bool; 2]| without_leftovers(screen, stuck, held, |below| used[usize::from(below)]);
        assert_eq!(fix([false, true], [false, false]), Some(RECT { top: 0, ..stuck }), "thanh đã xuống dưới");
        assert_eq!(fix([true, false], [false, false]), Some(RECT { bottom: 1080, ..stuck }), "thanh đã lên trên");
        assert_eq!(fix([false, true], [true, false]), None, "thanh của app khác đang ở đó");
        assert_eq!(fix([true, true], [false, false]), None);
        assert_eq!(without_leftovers(screen, screen, [false, false], |_| false), None);
    }

    #[test]
    fn leftover_space_is_cleaned_after_a_wait_and_only_a_few_times() {
        let start = Instant::now();
        let at = |n: u32| start + LEFTOVER_WAIT * n;
        let mut l = Leftover::default();
        assert!(!l.clean_now(true, at(0)));
        assert!(!l.clean_now(false, at(1)) && l.since.is_none(), "Explorer tự trả thì thôi");
        assert!(!l.clean_now(true, at(2)));
        assert_eq!((3..10).filter(|n| l.clean_now(true, at(*n))).count(), 3);
        assert!(l.since.is_none(), "hết lượt thì không hẹn giờ nữa");
    }

    /// Màn hình phụ còn chừa vài điểm ảnh mà không có thanh nào ở đó.
    #[test]
    #[ignore = "đổi vùng làm việc thật của màn hình phụ"]
    fn stuck_space_is_given_back_on_a_real_screen() {
        screens::ensure_dpi_aware();
        let work = || monitors().unwrap().into_iter().find(|m| m.rcMonitor.left != 0).expect("cần màn hình phụ");
        let screen = work().rcMonitor;
        assert_eq!(work().rcWork, screen);
        set_work_area(strip(screen, 4 + screen.top - screen.bottom)).unwrap();
        assert_eq!(work().rcWork.top, screen.top + 4);
        for area in leftovers(&[work()], &[]) {
            set_work_area(area).unwrap();
        }
        thread::sleep(Duration::from_millis(1_000));
        assert_eq!(work().rcWork, screen);
    }

    /// Mép mới bị chiếm thì mép cũ vẫn phải được trả.
    #[test]
    #[ignore = "đổi vùng làm việc thật của màn hình phụ"]
    fn a_bar_that_cannot_move_still_frees_its_old_edge() {
        screens::ensure_dpi_aware();
        ensure_bar_class().unwrap();
        let work = || monitors().unwrap().into_iter().find(|m| m.rcMonitor.left != 0).expect("cần màn hình phụ");
        let screen = work().rcMonitor;
        let settle = || {
            let end = Instant::now() + Duration::from_millis(1_200);
            while Instant::now() < end {
                let _ = pump_messages();
                thread::sleep(Duration::from_millis(5));
            }
        };
        let other = Held::new(screen, -4).ok().expect("chừa được mép dưới");
        let mut bar = Held::new(screen, 4).ok().expect("chừa được mép trên");
        settle();
        println!("trước {:?}", work().rcWork);
        let moved = bar.place(screen, -4);
        settle();
        println!("sau, bị chiếm: {} {:?}", matches!(moved, Err(BarErr::Occupied)), work().rcWork);
        let top = work().rcWork.top;
        drop((bar, other));
        settle();
        assert_eq!((top, work().rcWork), (screen.top, screen));
    }

    /// Chừa một dải vài điểm ảnh ở màn hình phụ rồi đổi cỡ và đổi mép tại chỗ. Cửa sổ phóng to bên đó nhích theo.
    #[test]
    #[ignore = "đổi vùng làm việc thật của màn hình phụ"]
    fn a_bar_changes_height_and_edge_in_place() {
        screens::ensure_dpi_aware();
        ensure_bar_class().unwrap();
        let screen = monitors().unwrap().into_iter().find(|m| m.rcMonitor.left != 0).expect("cần màn hình phụ").rcMonitor;
        let mut bar = Held::new(screen, 4).ok().expect("chừa được chỗ");
        let reserved = |h: i32, w: RECT| if h < 0 { w.bottom == strip(screen, h).top } else { w.top == strip(screen, h).bottom };
        let work = || monitors().unwrap().into_iter().find(|m| m.rcMonitor == screen).unwrap().rcWork;
        let mut report = vec![];
        for height in [4, 6, 4, -4, -6, 4] {
            let start = Instant::now();
            let asked = bar.place(screen, height);
            let asked = match asked {
                Ok(()) => "nhận".to_string(),
                Err(BarErr::Occupied) => "bị chiếm".into(),
                Err(BarErr::Failed(e)) => e,
            };
            while !reserved(height, work()) && start.elapsed() < Duration::from_millis(1_500) {
                let _ = pump_messages();
                thread::sleep(Duration::from_millis(5));
            }
            report.push((height, asked, reserved(height, work()), start.elapsed().as_millis(), work().top, work().bottom));
        }
        for r in &report {
            println!("{r:?}");
        }
        assert!(report.iter().all(|r| r.2 && r.3 < 1_000), "{report:?}");
    }

    #[test]
    fn physical_height_scales_by_dpi() {
        assert_eq!(physical_height(48.0, 1.0), 48);
        assert_eq!(physical_height(48.0, 1.25), 60);
        assert_eq!(physical_height(48.0, 1.5), 72);
        assert_eq!(physical_height(48.0, 0.0), 48);
        assert_eq!(physical_height(-48.0, 1.5), -72);
        let screen = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert_eq!((strip(screen, 48).top, strip(screen, 48).bottom), (0, 48));
        assert_eq!((strip(screen, -48).top, strip(screen, -48).bottom), (1032, 1080));
        assert!(at_edge(strip(screen, -48), screen, -48) && !at_edge(strip(screen, 48), screen, -48));
    }

    #[test]
    fn busy_reason_extracts_exe_stem() {
        assert_eq!(
            exe_name_from_path(r"C:\Program Files\RustyFiles\RustyFiles.exe").as_deref(),
            Some("RustyFiles")
        );
        assert_eq!(
            busy_reason(exe_name_from_path(r"C:\Tools\RustyFiles.EXE").as_deref()),
            "RustyFiles đang giữ chỗ taskbar"
        );
        assert_eq!(busy_reason(None), "Một thanh khác đang giữ chỗ taskbar");
    }

    #[test]
    fn top_strip_matches_dock_and_ignores_fullscreen_windows() {
        let dock = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 48,
        };
        let full = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let bottom = RECT {
            left: 0,
            top: 1032,
            right: 1920,
            bottom: 1080,
        };
        assert!(top_strip_score(dock, MAIN, 48).is_some());
        assert!(top_strip_score(full, MAIN, 48).is_none());
        assert!(top_strip_score(bottom, MAIN, 48).is_none());
        assert!(top_strip_score(flip(bottom, MAIN), MAIN, 48).is_some(), "thanh ở dưới thì xét mép dưới");
    }
}
