//! AIMP as a music source. AIMP 5 and 6 have no Windows media session, but answer the Remote API described in
//! `apiRemote.h` of the official AIMP SDK. Only its message numbers and memory layout are used here.
//!
//! One thread owns a hidden window that AIMP notifies, so nothing here ever runs on the UI thread. Everything AIMP
//! hands over is untrusted: any program of the same user can create a window or a mapping with these names.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::{Arc, Once, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use pilune_core::data::{MediaKey, Ms};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{FILE_MAP_READ, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetWindowThreadProcessId,
    HWND_MESSAGE, IsWindow, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
    PostMessageW, QS_ALLINPUT, RegisterClassW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_APP, WM_COPYDATA, WM_USER,
    WNDCLASSW,
};
use windows::core::{HSTRING, Owned, PCWSTR, w};

/// Class of AIMP's remote window, and also the name of its shared memory.
pub(crate) const REMOTE: &str = "AIMP2_RemoteInfo";
/// Id given to the rest of Pilune. Its stem matches the program name of any AIMP, portable or installed.
pub(crate) const APP_ID: &str = "AIMP.exe";

const COMMAND: u32 = WM_USER + 0x75;
const NOTIFY: u32 = WM_USER + 0x76;
const PROPERTY: u32 = WM_USER + 0x77;
const COVER_ID: usize = 0x4149_5043;

const PROP_MASK: u32 = 0xFFFF_FFF0;
const PROP_SET: u32 = 1;
const PROP_POSITION: u32 = 0x20;
const PROP_DURATION: u32 = 0x30;
const PROP_STATE: u32 = 0x40;

const CMD_REGISTER: u32 = 11;
const CMD_UNREGISTER: u32 = 12;
const CMD_PLAY_PAUSE: u32 = 14;
const CMD_NEXT: u32 = 17;
const CMD_PREV: u32 = 18;
const CMD_COVER: u32 = 29;

const NOTIFY_TRACK_INFO: usize = 1;
const NOTIFY_TRACK_START: usize = 2;
const NOTIFY_PROPERTY: usize = 3;

const MAP_SIZE: usize = 2048;
const HEADER_SIZE: usize = 88;
/// Offsets of the string lengths, in the order the strings are stored.
const LENGTHS: [usize; 6] = [40, 44, 48, 52, 56, 60];

/// AIMP does not announce itself, so look for its window this often. One lookup takes microseconds.
const LOOK: Duration = Duration::from_secs(3);
/// AIMP sends several notifications for one change.
const GATHER: Duration = Duration::from_millis(50);
/// Longest wait for one answer. A window Windows already knows to be hung fails at once.
const ANSWER_MS: u32 = 300;
const DRIFT_MS: Ms = 200;

const REFRESH: u32 = WM_APP + 1;
const STOP: u32 = WM_APP + 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Stopped,
    Paused,
    Playing,
}

// No `Debug`, so a title cannot slip into a log.
#[derive(Clone)]
pub(crate) struct Player {
    window: isize,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub cover: Option<Arc<[u8]>>,
    pub state: State,
    pub position: Ms,
    /// System time as FILETIME when `position` was read.
    pub at: i64,
    /// 0 for radio stations.
    pub length: Ms,
}

impl Player {
    pub fn playing(&self) -> bool {
        self.state == State::Playing
    }

    /// Never retried: after a timeout AIMP may still carry the command out.
    pub fn press(&self, key: MediaKey) {
        let command = match key {
            MediaKey::Prev => CMD_PREV,
            MediaKey::Toggle => CMD_PLAY_PAUSE,
            MediaKey::Next => CMD_NEXT,
        };
        let _ = send(window(self.window), COMMAND, command, 0);
    }

    pub fn seek(&self, at: Ms) {
        let _ = send(window(self.window), PROPERTY, PROP_POSITION | PROP_SET, at.min(self.length) as isize);
    }

    /// AIMP repeats the position every second, even while paused. Only what the music panel cannot work out is news.
    fn differs(&self, next: &Self) -> bool {
        let same_cover = match (&self.cover, &next.cover) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same_cover
            || (self.window, self.state, self.length) != (next.window, next.state, next.length)
            || (&self.title, &self.artist, &self.album) != (&next.title, &next.artist, &next.album)
        {
            return true;
        }
        let ran = if self.playing() { (next.at.saturating_sub(self.at) / 10_000).max(0) as Ms } else { 0 };
        next.position.abs_diff(self.position.saturating_add(ran)) >= DRIFT_MS
    }
}

/// Whether a Windows media session belongs to AIMP itself.
pub(crate) fn is_aimp(app: &str) -> bool {
    let leaf = app.rsplit(['\\', '/']).next().unwrap_or(app);
    leaf.get(..4).is_some_and(|start| start.eq_ignore_ascii_case("aimp"))
}

pub(crate) struct Watch {
    own: Option<isize>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Watch {
    /// `tell` gets the player after every change, and `None` once AIMP is gone.
    pub fn start(name: &'static str, tell: impl Fn(Option<Player>) + Send + 'static) -> Self {
        let (ready, window) = mpsc::channel();
        let thread = thread::Builder::new().name("aimp".into()).spawn(move || run(name, &ready, &tell)).ok();
        Self { own: thread.is_some().then(|| window.recv().ok()).flatten(), thread }
    }

    /// Reads the position again soon, after a command.
    pub fn refresh(&self) {
        self.post(REFRESH);
    }

    fn post(&self, msg: u32) {
        if let Some(own) = self.own {
            // SAFETY: Posting only queues a number for our own window. It fails harmlessly once the window is gone.
            let _ = unsafe { PostMessageW(Some(window(own)), msg, WPARAM(0), LPARAM(0)) };
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.post(STOP);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn window(raw: isize) -> HWND {
    HWND(raw as *mut c_void)
}

/// `None` when AIMP is gone, hung, or runs as administrator and refuses the message.
fn send(to: HWND, msg: u32, wp: u32, lp: isize) -> Option<u32> {
    let mut answer = 0usize;
    // SAFETY: Only numbers are sent, and `answer` outlives the call. SMTO_ABORTIFHUNG and the timeout bound the wait.
    let sent = unsafe {
        SendMessageTimeoutW(to, msg, WPARAM(wp as usize), LPARAM(lp), SMTO_ABORTIFHUNG, ANSWER_MS, Some(&mut answer))
    };
    (sent.0 != 0).then_some(answer as u32)
}

fn process_of(hwnd: HWND) -> u32 {
    let mut pid = 0;
    // SAFETY: An invalid window leaves `pid` at 0.
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

/// What the window procedure collects for the loop.
#[derive(Default)]
struct Inbox {
    stop: bool,
    dirty: bool,
    track: bool,
    /// Process of the AIMP being followed, 0 for none.
    pid: u32,
    /// A cover was requested and has not arrived.
    asked: bool,
    cover: Option<Arc<[u8]>>,
}

impl Inbox {
    fn notice(&mut self, kind: usize, value: isize) {
        match kind {
            NOTIFY_TRACK_INFO | NOTIFY_TRACK_START => (self.dirty, self.track) = (true, true),
            NOTIFY_PROPERTY => {
                self.dirty |= matches!(value as u32 & PROP_MASK, PROP_POSITION | PROP_DURATION | PROP_STATE);
            }
            _ => {}
        }
    }

    /// The SDK does not promise that AIMP names its window as the sender, so 0 passes while a cover is awaited.
    /// A window of any other process never does.
    fn accepts(&self, sender: Option<u32>, id: usize, len: usize) -> bool {
        self.asked
            && self.pid != 0
            && sender.is_none_or(|pid| pid == self.pid)
            && id == COVER_ID
            && (1..=crate::media::MAX_COVER_BYTES).contains(&len)
    }
}

thread_local! {
    static INBOX: RefCell<Inbox> = RefCell::default();
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        NOTIFY => INBOX.with_borrow_mut(|b| b.notice(wp.0, lp.0)),
        REFRESH => INBOX.with_borrow_mut(|b| b.dirty = true),
        STOP => INBOX.with_borrow_mut(|b| b.stop = true),
        WM_COPYDATA if lp.0 != 0 => {
            let sender = (wp.0 != 0).then(|| process_of(window(wp.0 as isize)));
            // SAFETY: Windows copies the structure and its data into this process for the length of the call.
            let data = unsafe { &*(lp.0 as *const COPYDATASTRUCT) };
            let len = data.cbData as usize;
            if data.lpData.is_null() || !INBOX.with_borrow(|b| b.accepts(sender, data.dwData, len)) {
                return LRESULT(0);
            }
            // SAFETY: `lpData` holds `cbData` bytes until this procedure returns, and is copied here.
            let bytes = unsafe { std::slice::from_raw_parts(data.lpData.cast::<u8>(), len) };
            INBOX.with_borrow_mut(|b| {
                b.cover = Some(bytes.into());
                (b.asked, b.dirty) = (false, true);
            });
            return LRESULT(1);
        }
        // SAFETY: Unhandled messages go to Windows unchanged.
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}

fn create_window() -> Option<HWND> {
    static CLASS: Once = Once::new();
    const NAME: PCWSTR = w!("PiluneAimp");
    // SAFETY: The class name and procedure live as long as the process. The window is message-only and never shown.
    unsafe {
        let instance = GetModuleHandleW(None).ok()?.into();
        CLASS.call_once(|| {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: NAME,
                ..Default::default()
            });
        });
        CreateWindowExW(
            Default::default(), NAME, None, Default::default(), 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(instance), None,
        )
        .ok()
    }
}

struct Link {
    player: HWND,
    /// Signalled when AIMP exits.
    process: Option<Owned<HANDLE>>,
}

fn attach(name: &HSTRING, own: HWND) -> Option<Link> {
    // SAFETY: `name` is a NUL-terminated string that outlives the call.
    let player = unsafe { FindWindowW(name, None) }.ok()?;
    send(player, COMMAND, CMD_REGISTER, own.0 as isize)?;
    let pid = process_of(player);
    INBOX.with_borrow_mut(|b| (b.pid, b.asked, b.cover) = (pid, false, None));
    // SAFETY: A successful call returns a new handle that `Owned` closes once.
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid).ok().map(|h| Owned::new(h)) };
    Some(Link { player, process })
}

fn run(name: &str, ready: &mpsc::Sender<isize>, tell: &dyn Fn(Option<Player>)) {
    let Some(own) = create_window() else { return };
    let _ = ready.send(own.0 as isize);
    let name = HSTRING::from(name);
    let mut link: Option<Link> = None;
    let mut last: Option<Player> = None;
    let mut track = false;
    let mut due: Option<Instant> = None;
    loop {
        if link.is_none() {
            link = attach(&name, own);
            if link.is_some() {
                (track, due) = (true, Some(Instant::now()));
            }
        }
        let exited = wait(link.as_ref(), due);
        // SAFETY: Only asks whether the handle still names a window.
        if link.as_ref().is_some_and(|l| exited || !unsafe { IsWindow(Some(l.player)) }.as_bool()) {
            (link, due) = (None, None);
            INBOX.with_borrow_mut(|b| (b.pid, b.asked, b.cover) = (0, false, None));
            if last.take().is_some() {
                tell(None);
            }
        }

        let (stop, dirty) = INBOX.with_borrow_mut(|b| {
            track |= std::mem::take(&mut b.track);
            (b.stop, std::mem::take(&mut b.dirty))
        });
        if stop {
            break;
        }
        let Some(l) = &link else { continue };
        let now = Instant::now();
        if dirty {
            due = Some(due.map_or(now + GATHER, |d| d.min(now + GATHER)));
        }
        if due.is_none_or(|d| now < d) {
            continue;
        }
        let Some(next) = read(&name, own, l.player, last.as_ref().filter(|_| !track)) else {
            due = Some(now + LOOK);
            continue;
        };
        track = false;
        // Notifications handled while waiting for answers no longer wake the loop by themselves.
        due = INBOX.with_borrow(|b| b.dirty).then(|| now + GATHER);
        if last.as_ref().is_none_or(|old| old.differs(&next)) {
            last = Some(next.clone());
            tell(Some(next));
        }
    }
    if let Some(l) = &link {
        let _ = send(l.player, COMMAND, CMD_UNREGISTER, own.0 as isize);
    }
    // SAFETY: The window was created on this thread.
    let _ = unsafe { DestroyWindow(own) };
}

/// Sleeps until a message, `due`, or the next look for AIMP. Returns true when AIMP has exited.
fn wait(link: Option<&Link>, due: Option<Instant>) -> bool {
    let left = due.map_or(LOOK, |d| d.saturating_duration_since(Instant::now()).min(LOOK));
    let process = link.and_then(|l| l.process.as_ref()).map(|p| [**p]);
    let handles = process.as_ref().map(|p| p.as_slice());
    // SAFETY: The handle in the slice is owned by `link` and stays open during the call.
    let woke = unsafe {
        MsgWaitForMultipleObjectsEx(handles, left.as_micros().div_ceil(1_000) as u32, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
    };
    let mut msg = MSG::default();
    // SAFETY: An ordinary message pump for the window of this thread. Sent messages are delivered here too.
    while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
        // SAFETY: `msg` was just filled in.
        unsafe { DispatchMessageW(&msg) };
    }
    handles.is_some() && woke == WAIT_OBJECT_0
}

/// `None` when AIMP did not answer. `same` is the last state when the track has not changed.
fn read(name: &HSTRING, own: HWND, player: HWND, same: Option<&Player>) -> Option<Player> {
    let state = match send(player, PROPERTY, PROP_STATE, 0)? {
        1 => State::Paused,
        2 => State::Playing,
        _ => State::Stopped,
    };
    let length = millis(send(player, PROPERTY, PROP_DURATION, 0)?);
    let mut next = match same {
        Some(old) => Player { state, length, ..old.clone() },
        None => {
            let track = shared(name).as_deref().and_then(parse).unwrap_or_default();
            INBOX.with_borrow_mut(|b| (b.asked, b.cover) = (true, None));
            // AIMP answers with WM_COPYDATA, which arrives while this call waits. After a timeout it may come later.
            if send(player, COMMAND, CMD_COVER, own.0 as isize) == Some(0) {
                INBOX.with_borrow_mut(|b| b.asked = false);
            }
            let Track { title, artist, album } = track;
            Player { window: player.0 as isize, title, artist, album, cover: None, state, position: 0, at: 0, length }
        }
    };
    if let Some(cover) = INBOX.with_borrow_mut(|b| b.cover.take()) {
        next.cover = Some(cover);
    }
    // Last, because a large cover can take a while.
    next.position = millis(send(player, PROPERTY, PROP_POSITION, 0)?);
    next.at = crate::media::now_filetime();
    Some(next)
}

/// Negative answers mean unknown.
fn millis(answer: u32) -> Ms {
    i32::try_from(answer).map_or(0, |ms| ms as Ms)
}

/// A private copy of AIMP's shared memory, so its size and contents cannot change while being read.
fn shared(name: &HSTRING) -> Option<Vec<u8>> {
    // SAFETY: A successful call returns a new handle that `Owned` closes once.
    let map = unsafe { Owned::new(OpenFileMappingW(FILE_MAP_READ.0, false, name).ok()?) };
    // SAFETY: `map` is open. Windows refuses a view larger than the mapping.
    let view = unsafe { MapViewOfFile(*map, FILE_MAP_READ, 0, 0, MAP_SIZE) };
    if view.Value.is_null() {
        return None;
    }
    let mut copy = vec![0u8; MAP_SIZE];
    // SAFETY: The view covers `MAP_SIZE` readable bytes, `copy` has the same size, and the view is released once.
    unsafe {
        std::ptr::copy_nonoverlapping(view.Value.cast::<u8>(), copy.as_mut_ptr(), MAP_SIZE);
        let _ = UnmapViewOfFile(view);
    }
    Some(copy)
}

#[derive(Debug, Default, PartialEq)]
struct Track {
    title: String,
    artist: String,
    album: String,
}

/// Header, then the strings as UTF-16 with nothing between them. Lengths are in characters.
fn parse(raw: &[u8]) -> Option<Track> {
    let units: Vec<u16> = raw.get(HEADER_SIZE..)?.as_chunks().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
    let lengths = LENGTHS.map(|at| u32::from_le_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]) as usize);
    // No string can be longer than the whole block. Together they may be, then the last ones are cut.
    if lengths.iter().any(|&n| n > units.len()) {
        return None;
    }
    let mut rest = units.as_slice();
    let [album, artist, _date, file, _genre, title] = lengths.map(|n| {
        let (text, after) = rest.split_at(n.min(rest.len()));
        rest = after;
        clean(text)
    });
    let title = if title.is_empty() { file_title(&file) } else { title };
    Some(Track { title, artist, album })
}

fn clean(text: &[u16]) -> String {
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    let text = String::from_utf16_lossy(&text[..end]).replace(char::is_control, " ");
    text.trim().to_string()
}

/// File name without folder and extension. Addresses also lose the login and the query, which can hold secrets.
fn file_title(file: &str) -> String {
    let leaf = if let Some((_, address)) = file.split_once("://") {
        let address = address.split(['?', '#']).next().unwrap_or_default();
        let (host, path) = address.split_once('/').unwrap_or((address, ""));
        match path.rsplit('/').find(|part| !part.is_empty()) {
            Some(leaf) => leaf,
            None => return host.rsplit('@').next().unwrap_or_default().to_string(),
        }
    } else {
        file.rsplit(['\\', '/']).next().unwrap_or_default()
    };
    match leaf.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.trim().to_string(),
        _ => leaf.trim().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
    use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_WRITE, PAGE_READWRITE};
    use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, PostQuitMessage, SendMessageW, WM_DESTROY};

    /// Strings in stored order: album, artist, date, file, genre, title.
    fn block(strings: [&str; 6]) -> Vec<u8> {
        let mut raw = vec![0u8; HEADER_SIZE];
        for (at, text) in LENGTHS.into_iter().zip(strings) {
            raw[at..at + 4].copy_from_slice(&(text.encode_utf16().count() as u32).to_le_bytes());
            raw.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        }
        raw.resize(raw.len().max(MAP_SIZE), 0);
        raw.truncate(MAP_SIZE);
        raw
    }

    fn track(title: &str, artist: &str, album: &str) -> Option<Track> {
        Some(Track { title: title.into(), artist: artist.into(), album: album.into() })
    }

    #[test]
    fn strings_follow_the_header_without_separators() {
        let raw = block(["Đĩa mẫu", "Ca sĩ 🎵", "2020", r"C:\Nhạc\tệp.flac", "Pop", "Bài mẫu"]);
        assert_eq!(parse(&raw), track("Bài mẫu", "Ca sĩ 🎵", "Đĩa mẫu"));
        // Files without tags have empty strings in the middle.
        assert_eq!(parse(&block(["", "", "", r"D:\x\one.wav", "", "One"])), track("One", "", ""));
    }

    #[test]
    fn a_missing_title_uses_the_file_name_alone() {
        assert_eq!(parse(&block(["", "", "", r"C:\Private\Bài 1.live.mp3", "", ""])), track("Bài 1.live", "", ""));
        assert_eq!(parse(&block(["", "", "", r"C:\Private\x.mp3", "", " \t"])), track("x", "", ""));
        for (file, title) in [
            ("song.ogg", "song"),
            (".hidden", ".hidden"),
            ("no extension", "no extension"),
            (r"\\server\share\a.b\track", "track"),
            ("https://host.example/live/jazz.mp3?token=abc#x", "jazz"),
            ("http://user:pass@radio.example:8000/?key=abc", "radio.example:8000"),
            ("http://radio.example", "radio.example"),
            ("", ""),
        ] {
            assert_eq!(file_title(file), title, "{file}");
        }
    }

    #[test]
    fn damaged_blocks_never_panic_or_read_past_the_end() {
        assert_eq!(parse(&[]), None);
        assert_eq!(parse(&[0; HEADER_SIZE - 1]), None);
        assert_eq!(parse(&[0; HEADER_SIZE]), track("", "", ""));
        assert_eq!(parse(&[0xFF; MAP_SIZE]), None);
        let mut raw = block(["A", "B", "", "f.mp3", "", "T"]);
        raw[60..64].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse(&raw), None);
        // Tags too long for the block: what fits is kept, the rest is cut.
        let long = "x".repeat(700);
        let got = parse(&block([&long, &long, "", "f.mp3", "", "T"])).unwrap();
        assert_eq!((got.album.len(), got.artist.len(), got.title.as_str()), (700, 280, ""));
        // A lone surrogate, a NUL and control characters.
        let mut raw = block(["", "", "", "", "", "abcdef"]);
        raw[HEADER_SIZE..HEADER_SIZE + 2].copy_from_slice(&0xD800u16.to_le_bytes());
        raw[HEADER_SIZE + 2..HEADER_SIZE + 4].copy_from_slice(&7u16.to_le_bytes());
        raw[HEADER_SIZE + 8..HEADER_SIZE + 10].copy_from_slice(&[0, 0]);
        assert_eq!(parse(&raw), track("\u{FFFD} cd", "", ""));
    }

    #[test]
    fn covers_are_taken_only_from_the_player_and_only_when_asked() {
        let max = crate::media::MAX_COVER_BYTES;
        let mut inbox = Inbox { pid: 7, asked: true, ..Default::default() };
        assert!(inbox.accepts(Some(7), COVER_ID, 1) && inbox.accepts(None, COVER_ID, max));
        assert!(!inbox.accepts(Some(8), COVER_ID, 1), "another process");
        assert!(!inbox.accepts(Some(0), COVER_ID, 1), "a window that does not exist");
        assert!(!inbox.accepts(Some(7), 1, 1), "another message");
        assert!(!inbox.accepts(Some(7), COVER_ID, 0) && !inbox.accepts(Some(7), COVER_ID, max + 1));
        inbox.asked = false;
        assert!(!inbox.accepts(Some(7), COVER_ID, 1), "not asked");
        inbox = Inbox { asked: true, ..Default::default() };
        assert!(!inbox.accepts(None, COVER_ID, 1), "no player");
    }

    #[test]
    fn repeated_positions_are_not_news() {
        let at = |position, seconds: i64, state| Player {
            window: 1, title: "T".into(), artist: String::new(), album: String::new(), cover: None, state, position,
            at: seconds * 10_000_000, length: 90_000,
        };
        let playing = at(5_000, 0, State::Playing);
        assert!(!playing.differs(&at(6_050, 1, State::Playing)));
        assert!(playing.differs(&at(30_000, 1, State::Playing)), "moved inside AIMP");
        assert!(playing.differs(&at(6_000, 1, State::Paused)));
        let paused = at(5_000, 0, State::Paused);
        assert!(!paused.differs(&at(5_000, 60, State::Paused)));
        assert_eq!((millis(1_500), millis(u32::MAX)), (1_500, 0));
        assert!(paused.differs(&Player { cover: Some([1u8].as_slice().into()), ..paused.clone() }));
    }

    #[test]
    fn only_aimp_itself_counts_as_its_windows_session() {
        assert!(is_aimp(APP_ID) && is_aimp("aimp") && is_aimp(r"D:\Apps\AIMP\AIMP.exe") && is_aimp("AIMP.Player"));
        assert!(!is_aimp("Spotify.exe") && !is_aimp(r"D:\AIMP\other.exe") && !is_aimp("ai") && !is_aimp("đĩa"));
    }

    // A stand-in for AIMP under another name, so a real one on this PC is never touched.
    const FAKE: &str = "PiluneFakeAimp";
    static LISTENER: AtomicIsize = AtomicIsize::new(0);
    static STATE: AtomicU32 = AtomicU32::new(2);
    static POSITION: AtomicU32 = AtomicU32::new(5_000);
    static HANG: AtomicBool = AtomicBool::new(false);
    static COMMANDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

    fn notify(kind: usize, value: isize) {
        // SAFETY: The listener is the window of the watch under test, which outlives the fake's commands.
        unsafe { SendMessageW(window(LISTENER.load(Ordering::SeqCst)), NOTIFY, Some(WPARAM(kind)), Some(LPARAM(value))) };
    }

    unsafe extern "system" fn fake_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match (msg, wp.0 as u32) {
            (PROPERTY, PROP_POSITION) => return LRESULT(POSITION.load(Ordering::SeqCst) as isize),
            (PROPERTY, PROP_DURATION) => return LRESULT(200_000),
            (PROPERTY, PROP_STATE) => return LRESULT(STATE.load(Ordering::SeqCst) as isize),
            (PROPERTY, 0x21) => {
                POSITION.store(lp.0 as u32, Ordering::SeqCst);
                return LRESULT(1);
            }
            (COMMAND, CMD_REGISTER) => LISTENER.store(lp.0, Ordering::SeqCst),
            (COMMAND, CMD_UNREGISTER) => LISTENER.store(0, Ordering::SeqCst),
            (COMMAND, CMD_COVER) => {
                let mut bytes = *b"cover";
                let data = COPYDATASTRUCT { dwData: COVER_ID, cbData: 5, lpData: bytes.as_mut_ptr().cast() };
                // SAFETY: `data` and `bytes` live until the receiver returns.
                unsafe {
                    SendMessageW(window(lp.0), WM_COPYDATA, Some(WPARAM(hwnd.0 as usize)), Some(LPARAM(&raw const data as isize)))
                };
                return LRESULT(1);
            }
            (COMMAND, command) => {
                if HANG.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(1_500));
                }
                COMMANDS.lock().unwrap().push(command);
                if command == CMD_PLAY_PAUSE {
                    STATE.fetch_xor(3, Ordering::SeqCst);
                    notify(NOTIFY_PROPERTY, PROP_STATE as isize);
                }
            }
            // SAFETY: Ends the message loop of the fake's own thread.
            (WM_DESTROY, _) => unsafe { PostQuitMessage(0) },
            // SAFETY: Unhandled messages go to Windows unchanged.
            _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
        LRESULT(0)
    }

    fn fake(ready: &mpsc::Sender<isize>) {
        let name = HSTRING::from(FAKE);
        let raw = block(["Album", "Singer", "", r"C:\Music\file.mp3", "", ""]);
        // SAFETY: The mapping has `MAP_SIZE` bytes, the class lives as long as the process, and the loop is this thread's.
        unsafe {
            let map = Owned::new(
                CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, MAP_SIZE as u32, &name).unwrap(),
            );
            let view = MapViewOfFile(*map, FILE_MAP_WRITE, 0, 0, MAP_SIZE);
            std::ptr::copy_nonoverlapping(raw.as_ptr(), view.Value.cast::<u8>(), MAP_SIZE);
            let instance = GetModuleHandleW(None).unwrap().into();
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(fake_proc),
                hInstance: instance,
                lpszClassName: PCWSTR(name.as_ptr()),
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                Default::default(), &name, None, Default::default(), 0, 0, 0, 0, None, None, Some(instance), None,
            )
            .unwrap();
            ready.send(hwnd.0 as isize).unwrap();
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                if msg.message == STOP {
                    let _ = DestroyWindow(hwnd);
                }
                DispatchMessageW(&msg);
            }
            let _ = UnmapViewOfFile(view);
        }
    }

    #[test]
    fn follows_and_controls_a_player_until_it_closes() {
        let wait = Duration::from_secs(10);
        let (tx, rx) = mpsc::channel();
        // The player opens after Pilune.
        let watch = Watch::start(FAKE, move |p| { let _ = tx.send(p); });
        let (ready, opened) = mpsc::channel();
        let player = thread::spawn(move || fake(&ready));
        let hwnd = opened.recv_timeout(wait).unwrap();

        let first = rx.recv_timeout(wait).unwrap().unwrap();
        assert_eq!((first.title.as_str(), first.artist.as_str(), first.album.as_str()), ("file", "Singer", "Album"));
        assert_eq!((first.state, first.position, first.length), (State::Playing, 5_000, 200_000));
        assert_eq!(first.cover.as_deref(), Some(b"cover".as_slice()));

        first.press(MediaKey::Toggle);
        assert_eq!(rx.recv_timeout(wait).unwrap().unwrap().state, State::Paused);
        first.press(MediaKey::Next);
        first.press(MediaKey::Prev);
        assert_eq!(*COMMANDS.lock().unwrap(), [CMD_PLAY_PAUSE, CMD_NEXT, CMD_PREV]);
        first.seek(900_000);
        watch.refresh();
        assert_eq!(rx.recv_timeout(wait).unwrap().unwrap().position, 200_000, "never past the end");

        HANG.store(true, Ordering::SeqCst);
        let start = Instant::now();
        first.press(MediaKey::Next);
        assert!(start.elapsed() < Duration::from_millis(1_200), "a busy player must not hold the caller");
        HANG.store(false, Ordering::SeqCst);

        // SAFETY: Posts a number to the fake's own window.
        unsafe { PostMessageW(Some(window(hwnd)), STOP, WPARAM(0), LPARAM(0)) }.unwrap();
        player.join().unwrap();
        while let Some(p) = rx.recv_timeout(wait).unwrap() {
            assert_eq!(p.title, "file");
        }
        drop(watch);
        assert_eq!(COMMANDS.lock().unwrap().len(), 4, "one press is one command");
    }
}
