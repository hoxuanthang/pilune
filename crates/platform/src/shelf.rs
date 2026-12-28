//! Lưu trữ `%LOCALAPPDATA%\Pilune\shelf.json`, đọc thông tin và icon thật của file trên Kệ file.

use pilune_core::t;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use pilune_core::data::{Pic, ShelfItem};
use pilune_core::msg::{Emit, Event};
use pilune_core::shelf::{MAX_ITEMS, merge_paths, name_and_folder, remove_path, unique_paths};
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{DeleteObject, HBITMAP, HGDIOBJ};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_FLAGS_AND_ATTRIBUTES,
};
use windows::Win32::UI::Shell::{
    ILFree, IShellItemImageFactory, SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_ICON,
    SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SHOpenFolderAndSelectItems,
    SHParseDisplayName, SIIGBF_ICONONLY, SIIGBF_RESIZETOFIT, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, SW_SHOWNORMAL};
use windows::core::{HSTRING, PCWSTR, w};

use crate::icons::{ComGuard, encode_wide_nul, ensure_worker_com, from_hbitmap, from_hicon};
use crate::worker::Worker;

const ICON_PX: u32 = 48;

struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: HBITMAP thuộc quyền sở hữu riêng của `OwnedBitmap`.
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0.0));
            }
        }
    }
}

#[derive(Default)]
struct Inner {
    paths: Vec<String>,
    icons: HashMap<String, Option<Pic>>,
    /// Tăng mỗi lần danh sách đổi, để bản đọc dở của danh sách cũ không ghi đè lên giao diện.
    turn: u64,
    writable: bool,
    retry_until: Option<std::time::Instant>,
    dirty: bool,
    saving: bool,
    alternate: Option<PathBuf>,
    notified_error: bool,
    retrying: bool,
}

pub struct Shelf {
    worker: Worker,
    store: PathBuf,
    emit: Emit,
    inner: Arc<Mutex<Inner>>,
    save_cv: Arc<Condvar>,
}

fn read_shelf(path: &Path, emit: &dyn Fn(Event)) -> io::Result<Vec<String>> {
    crate::files::read_merged(path, emit, |mut old: Vec<String>, new| {
        merge_paths(&mut old, &new);
        old
    })
}

impl Shelf {
    pub fn start(worker: &Worker, store: PathBuf, emit: Emit) -> Self {
        let loaded = read_shelf(&store, &*emit);
        let writable = loaded.is_ok();
        let mut paths = loaded.unwrap_or_default();
        paths = unique_paths(&paths);
        paths.truncate(MAX_ITEMS);
        let shelf = Self {
            worker: worker.clone(),
            store,
            emit,
            inner: Arc::new(Mutex::new(Inner {
                paths,
                writable,
                retry_until: Some(std::time::Instant::now() + std::time::Duration::from_secs(30)),
                ..Inner::default()
            })),
            save_cv: Arc::new(Condvar::new()),
        };
        if !writable { shelf.save(); }
        shelf.schedule_sync(false);
        shelf
    }

    pub fn add(&self, incoming: Vec<String>) {
        {
            let mut st = self.inner.lock().unwrap();
            if merge_paths(&mut st.paths, &incoming) == 0 {
                return;
            }
            st.dirty = true;
            st.turn += 1;
        }
        self.save();
        self.schedule_sync(false);
    }

    pub fn remove(&self, path: String) {
        {
            let mut st = self.inner.lock().unwrap();
            if !remove_path(&mut st.paths, &path) {
                return;
            }
            st.icons.remove(&path.trim().to_lowercase());
            st.dirty = true;
            st.turn += 1;
        }
        self.save();
        self.schedule_sync(false);
    }

    pub fn clear(&self) {
        {
            let mut st = self.inner.lock().unwrap();
            st.paths.clear();
            st.icons.clear();
            st.dirty = true;
            st.turn += 1;
        }
        (self.emit)(Event::Shelf(Vec::new()));
        self.save();
    }

    /// Ghi danh sách hiện tại ở luồng nền; nếu lỗi thì giữ cờ bẩn để thử lại và xả đồng bộ khi thoát.
    fn save(&self) {
        let (inner, save_cv, store, emit) = (
            self.inner.clone(),
            self.save_cv.clone(),
            self.store.clone(),
            self.emit.clone(),
        );
        self.worker.run(move || {
            flush_save(&inner, &save_cv, &store, &emit, false);
            let mut st = inner.lock().unwrap();
            if (!st.dirty && st.writable) || st.retrying { return; }
            st.retrying = true;
            drop(st);
            let weak = Arc::downgrade(&inner);
            crate::worker::aside(move || loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let Some(inner) = weak.upgrade() else { return };
                flush_save(&inner, &save_cv, &store, &emit, false);
                let mut st = inner.lock().unwrap();
                if !st.dirty && (st.writable || st.retry_until.is_none_or(|end| std::time::Instant::now() >= end)) {
                    st.retrying = false;
                    return;
                }
            });
        });
    }

    pub fn refresh(&self) {
        let st = self.inner.lock().unwrap();
        let reload = st.dirty || !st.writable;
        drop(st);
        if reload {
            self.save();
        }
        self.schedule_sync(true);
    }

    fn schedule_sync(&self, recheck_icons: bool) {
        let inner = self.inner.clone();
        let emit = self.emit.clone();
        self.worker.run(move || sync_items(&inner, &emit, recheck_icons));
    }
}

fn sync_items(inner: &Mutex<Inner>, emit: &Emit, recheck_icons: bool) {
    ensure_worker_com();
    let (turn, snapshot) = {
        let st = inner.lock().unwrap();
        let known = |p: &String| if recheck_icons { None } else { st.icons.get(&p.to_lowercase()).cloned() };
        (st.turn, st.paths.iter().map(|p| (p.clone(), known(p))).collect::<Vec<_>>())
    };

    let mut updated_icons = Vec::new();
    let mut items = Vec::with_capacity(snapshot.len());
    for (path, cached_icon) in snapshot {
        let (name, folder) = name_and_folder(&path);
        let (exists, size) = match fs::metadata(&path) {
            Ok(meta) => (true, meta.is_file().then_some(meta.len())),
            Err(_) => (false, None),
        };
        let icon = if !exists {
            updated_icons.push((path.to_lowercase(), None));
            None
        } else if let Some(cached) = cached_icon {
            cached
        } else {
            let loaded = file_icon_in_com(&path, ICON_PX);
            updated_icons.push((path.to_lowercase(), loaded.clone()));
            loaded
        };
        items.push(ShelfItem { path, name, folder, size, exists, icon });
    }

    {
        let mut st = inner.lock().unwrap();
        let keep: std::collections::HashSet<String> =
            st.paths.iter().map(|p| p.to_lowercase()).collect();
        for (k, v) in updated_icons {
            if keep.contains(&k) {
                st.icons.insert(k, v);
            }
        }
        st.icons.retain(|k, _| keep.contains(k));
        if st.turn != turn {
            return;
        }
    }
    emit(Event::Shelf(items));
}

impl Drop for Shelf {
    fn drop(&mut self) {
        flush_save(&self.inner, &self.save_cv, &self.store, &self.emit, true);
    }
}

fn flush_save(inner: &Mutex<Inner>, save_cv: &Condvar, store: &Path, emit: &Emit, closing: bool) {
    loop {
        let mut st = inner.lock().unwrap();
        while st.saving {
            st = save_cv.wait(st).unwrap();
        }
        if !st.dirty && (st.writable || closing) { return; }
        st.saving = true;
        let retry_read = !st.writable;
        drop(st);
        let result = (|| -> io::Result<u64> {
            if retry_read {
                let (mut old, alternate) = match read_shelf(store, &**emit) {
                    Ok(paths) => (unique_paths(&paths), None),
                    Err(e) => {
                        let st = inner.lock().unwrap();
                        if !st.dirty || st.paths.is_empty() { return Ok(st.turn); }
                        if !closing && st.retry_until.is_some_and(|end| std::time::Instant::now() < end) {
                            return Err(e);
                        }
                        drop(st);
                        (vec![], Some(crate::files::separate_store(store, emit)?))
                    }
                };
                let mut st = inner.lock().unwrap();
                merge_paths(&mut old, &st.paths);
                old.truncate(MAX_ITEMS);
                st.paths = old;
                st.alternate = alternate;
                st.writable = true;
                st.turn += 1;
            }
            let st = inner.lock().unwrap();
            if !st.dirty { return Ok(st.turn); }
            let (paths, turn, alt) = (st.paths.clone(), st.turn, st.alternate.clone());
            drop(st);
            let bytes = serde_json::to_vec(&paths).map_err(io::Error::other)?;
            crate::files::write_atomic(alt.as_deref().unwrap_or(store), &bytes)?;
            Ok(turn)
        })();
        let mut st = inner.lock().unwrap();
        if retry_read && st.writable && !closing {
            drop(st);
            sync_items(inner, emit, false);
            st = inner.lock().unwrap();
        }
        st.saving = false;
        save_cv.notify_all();
        match result {
            Ok(turn) => {
                st.notified_error = false;
                st.dirty = st.turn != turn;
                if !st.dirty { return; }
            }
            Err(_) => {
                let notify = !std::mem::replace(&mut st.notified_error, true);
                drop(st);
                if notify { emit(Event::Say(t!("Không lưu được Kệ file, sẽ thử lại", "File shelf save failed. Retrying").into())); }
                return;
            }
        }
    }
}

/// Mở thư mục chứa file trong Explorer và chọn sẵn file đó. File không còn thì mở thư mục cha nếu còn.
pub fn reveal(path: &str) -> io::Result<()> {
    let _com = ComGuard::init();
    let wide = encode_wide_nul(path);
    let mut pidl = std::ptr::null_mut();
    // SAFETY: `wide` kết thúc bằng NUL, `pidl` được giải phóng bằng `ILFree` ngay sau lời gọi.
    let parsed = unsafe { SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut pidl, 0, None) };
    if parsed.is_ok() && !pidl.is_null() {
        // SAFETY: `pidl` là PIDL đầy đủ hợp lệ do `SHParseDisplayName` cấp phát.
        let opened = unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) };
        // SAFETY: Giải phóng đúng con trỏ do `SHParseDisplayName` cấp.
        unsafe { ILFree(Some(pidl)) };
        if opened.is_ok() {
            return Ok(());
        }
    }
    if let Some(parent) = Path::new(path).parent()
        && parent.is_dir()
    {
        let dir = HSTRING::from(parent);
        // SAFETY: Các chuỗi sống hết lời gọi `ShellExecuteW`.
        let r = unsafe { ShellExecuteW(None, w!("open"), &dir, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
        if r.0 as usize > 32 {
            return Ok(());
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, t!("không tìm thấy thư mục chứa file", "Parent folder missing")))
}

/// Lấy icon thật của một file hoặc thư mục đang tồn tại trên đĩa.
pub fn file_icon(path: &str, px: u32) -> Option<Pic> {
    let _com = ComGuard::init();
    file_icon_in_com(path, px)
}

/// Lấy icon thật của Windows cho loại file theo đuôi (ví dụ `".pdf"`, `".jpg"`) hoặc thư mục (`"__dir__"`),
/// không cần file thật tồn tại trên ổ đĩa.
pub fn type_icon(key: &str) -> Option<Pic> {
    let _com = ComGuard::init();
    type_icon_in_com(key)
}

/// Lấy hàng loạt icon loại file/thư mục trong cùng một phiên COM.
pub fn load_type_icons(keys: &[String]) -> HashMap<String, Pic> {
    let _com = ComGuard::init();
    let mut out = HashMap::with_capacity(keys.len());
    for k in keys {
        if let Some(p) = type_icon_in_com(k) {
            out.insert(k.clone(), p);
        }
    }
    out
}

fn type_icon_in_com(key: &str) -> Option<Pic> {
    let (sample, attrs) = if key == pilune_core::sort::ICON_DIR {
        ("folder".to_string(), FILE_ATTRIBUTE_DIRECTORY)
    } else if key.starts_with('.') && key.len() > 1 {
        (format!("a{key}"), FILE_ATTRIBUTE_NORMAL)
    } else {
        ("file".to_string(), FILE_ATTRIBUTE_NORMAL)
    };
    let wide = encode_wide_nul(&sample);
    let mut sfi = SHFILEINFOW::default();
    // SAFETY: `wide` kết thúc bằng NUL, `sfi` hợp lệ; cờ `SHGFI_USEFILEATTRIBUTES` không chạm đĩa, `hIcon` được huỷ ngay sau khi sao chép.
    let got = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attrs,
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON | SHGFI_USEFILEATTRIBUTES,
        )
    };
    if got != 0 && !sfi.hIcon.0.is_null() {
        let pic = from_hicon(sfi.hIcon.0 as isize);
        // SAFETY: `SHGFI_ICON` giao quyền huỷ `hIcon` cho người gọi.
        unsafe {
            let _ = DestroyIcon(sfi.hIcon);
        }
        return pic;
    }
    None
}

fn file_icon_in_com(path: &str, px: u32) -> Option<Pic> {
    if path.is_empty() || px == 0 || !Path::new(path).exists() {
        return None;
    }
    let wide = encode_wide_nul(path);
    // SAFETY: COM STA đã khởi tạo trên luồng hiện tại; `wide` kết thúc bằng NUL.
    if let Ok(factory) = unsafe { SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(PCWSTR(wide.as_ptr()), None) } {
        let size = SIZE { cx: px as i32, cy: px as i32 };
        // SAFETY: `factory` hợp lệ trên luồng hiện tại; HBITMAP trả về được dọn bởi `OwnedBitmap`.
        let hbm = unsafe {
            factory
                .GetImage(size, SIIGBF_ICONONLY)
                .or_else(|_| factory.GetImage(size, SIIGBF_RESIZETOFIT))
        };
        if let Ok(hbm) = hbm {
            let owned = OwnedBitmap(hbm);
            if let Some(pic) = from_hbitmap(owned.0) {
                return Some(pic);
            }
        }
    }

    let mut sfi = SHFILEINFOW::default();
    // SAFETY: `wide` kết thúc bằng NUL, `sfi` hợp lệ; nếu có `hIcon` thì huỷ ngay sau khi sao chép sang `Pic`.
    let got = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        )
    };
    if got != 0 && !sfi.hIcon.0.is_null() {
        let pic = from_hicon(sfi.hIcon.0 as isize);
        // SAFETY: `SHGFI_ICON` giao quyền huỷ `hIcon` cho người gọi.
        unsafe {
            let _ = DestroyIcon(sfi.hIcon);
        }
        return pic;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use pilune_core::msg::Event;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            static ID: AtomicUsize = AtomicUsize::new(0);
            let p = std::env::temp_dir().join(format!(
                "pilune-shelf-{}-{}",
                std::process::id(),
                ID.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn recv_shelf(rx: &mpsc::Receiver<Event>) -> Vec<ShelfItem> {
        let ev = rx.recv_timeout(Duration::from_secs(5)).expect("chờ Event::Shelf");
        match ev {
            Event::Shelf(items) => items,
            other => panic!("tin bất ngờ: {other:?}"),
        }
    }

    #[test]
    fn shelf_persists_loads_icons_detects_missing_and_clears() {
        let dir = TempDir::new();
        let store = dir.0.join("shelf.json");
        let file_a = dir.0.join("document.txt");
        fs::write(&file_a, b"xin chao pilune").unwrap();
        let missing = dir.0.join("deleted.pdf");
        let path_a = file_a.to_string_lossy().into_owned();
        let path_missing = missing.to_string_lossy().into_owned();

        let worker = Worker::start();
        let (tx, rx) = mpsc::channel();
        let emit: Emit = Arc::new(move |ev| {
            let _ = tx.send(ev);
        });

        let shelf = Shelf::start(&worker, store.clone(), emit.clone());
        assert!(recv_shelf(&rx).is_empty());

        shelf.add(vec![path_a.clone(), path_missing.clone()]);
        let items = recv_shelf(&rx);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "document.txt");
        assert!(items[0].exists);
        assert_eq!(items[0].size, Some(15));
        assert!(items[0].icon.is_some(), "file thật phải lấy được icon");
        assert_eq!(items[1].name, "deleted.pdf");
        assert!(!items[1].exists);
        assert_eq!(items[1].size, None);

        // Xoá file A trên đĩa rồi refresh -> dòng chuyển sang không còn.
        fs::remove_file(&file_a).unwrap();
        shelf.refresh();
        let refreshed = recv_shelf(&rx);
        assert!(!refreshed[0].exists);
        assert_eq!(refreshed[0].size, None);

        // Khởi tạo lại Shelf từ cùng file shelf.json -> khôi phục đủ danh sách đường dẫn.
        let shelf2 = Shelf::start(&worker, store.clone(), emit);
        let loaded = recv_shelf(&rx);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].path, path_a);

        // Bỏ 1 mục rồi bỏ hết.
        shelf2.remove(path_a);
        let after_rem = recv_shelf(&rx);
        assert_eq!(after_rem.len(), 1);
        assert_eq!(after_rem[0].path, path_missing);

        shelf2.clear();
        assert!(recv_shelf(&rx).is_empty());
        // Ổ đĩa được ghi ở luồng nền, theo thứ tự hàng đợi.
        let (done, wait) = mpsc::channel();
        worker.run(move || _ = done.send(()));
        wait.recv_timeout(Duration::from_secs(5)).unwrap();
        let saved: Vec<String> = serde_json::from_slice(&fs::read(&store).unwrap()).unwrap();
        assert!(saved.is_empty());
    }

    #[test]
    fn v37_shelf_backup() {
        let dir = TempDir::new();
        let store = dir.0.join("shelf.json");
        let alt = dir.0.join("shelf.new-1-2-3.json");
        fs::write(&store, br#"["a","b"]"#).unwrap();
        fs::write(&alt, br#"["B","c"]"#).unwrap();
        assert_eq!(read_shelf(&store, &|_| {}).unwrap(), ["B", "c", "a"]);
        assert!(!alt.exists());
        assert_eq!(read_shelf(&store, &|_| {}).unwrap(), ["B", "c", "a"]);
    }

    #[test]
    fn v37_refresh_unlocks_shelf() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = TempDir::new();
        let path = dir.0.join("shelf.json");
        let paths = vec![dir.0.join("a.txt")];
        fs::write(&path, serde_json::to_vec(&paths).unwrap()).unwrap();
        let lock = fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap();
        let worker = Worker::start();
        let (tx, rx) = mpsc::channel();
        let shelf = Shelf::start(&worker, path, Arc::new(move |e| { let _ = tx.send(e); }));
        assert!(recv_shelf(&rx).is_empty());
        drop(lock);
        shelf.refresh();
        assert_eq!(recv_shelf(&rx).len(), 1);
    }

    #[test]
    fn locked_shelf_at_start_is_not_overwritten() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = TempDir::new();
        let store = dir.0.join("shelf.json");
        let original = vec![dir.0.join("keep.txt").to_string_lossy().into_owned()];
        fs::write(&store, serde_json::to_vec(&original).unwrap()).unwrap();

        let lock = fs::OpenOptions::new().read(true).write(true).share_mode(0).open(&store).unwrap();
        let worker = Worker::start();
        let (tx, _rx) = mpsc::channel();
        let emit: Emit = Arc::new(move |ev| {
            let _ = tx.send(ev);
        });
        let shelf = Shelf::start(&worker, store.clone(), emit);
        drop(lock);
        shelf.add(vec![dir.0.join("new.txt").to_string_lossy().into_owned()]);
        drop(shelf);
        let (done, wait) = mpsc::channel();
        worker.run(move || _ = done.send(()));
        wait.recv_timeout(Duration::from_secs(5)).unwrap();

        let on_disk: Vec<String> = serde_json::from_slice(&fs::read(&store).unwrap()).unwrap();
        assert!(on_disk.contains(&original[0]) && on_disk.len() == 2);
    }

    #[test]
    fn shelf_drop_flushes_pending_save_while_worker_busy() {
        let dir = TempDir::new();
        let store = dir.0.join("shelf.json");
        let file_a = dir.0.join("just-added.txt");
        fs::write(&file_a, b"ok").unwrap();
        let path_a = file_a.to_string_lossy().into_owned();

        let worker = Worker::start();
        let (tx, _rx) = mpsc::channel();
        let emit: Emit = Arc::new(move |ev| {
            let _ = tx.send(ev);
        });
        let shelf = Shelf::start(&worker, store.clone(), emit);
        let (started_tx, started_rx) = mpsc::channel();
        worker.run(move || {
            let _ = started_tx.send(());
            std::thread::sleep(Duration::from_millis(400));
        });
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        shelf.add(vec![path_a.clone()]);
        drop(shelf);
        let saved: Vec<String> = serde_json::from_slice(&fs::read(&store).unwrap()).unwrap();
        assert_eq!(saved, vec![path_a]);
    }
}
