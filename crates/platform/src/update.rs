//! Tự cập nhật: hỏi GitHub mỗi ngày một lần, tải bộ cài ở nền, kiểm tra rồi để dành tới lần mở Pilune sau.
//!
//! Chỉ bản chạy từ đúng nơi cài mới tự cập nhật. Bộ cài đã thử một lần mà không xong thì không tự chạy lại,
//! để một bản hỏng không làm Pilune mở mãi không lên.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use pilune_core::msg::{Emit, Event};
use pilune_core::update::{self, Release, Update};
use pilune_core::{t, tf};
use windows::Win32::Security::Cryptography::{
    BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHashData,
};

use crate::http::{self, Redirects};
use crate::install::Target;
use crate::worker::{self, PollHandle, Worker};

const CURRENT: &str = env!("CARGO_PKG_VERSION");
const SETUP: &str = "Pilune-Setup.exe";
const DAY: Duration = Duration::from_secs(24 * 3600);
/// Nhịp xem đã tới giờ hỏi chưa, tính theo nhịp 2 giây của [`Worker`].
const HOUR: u32 = 1800;
/// Để máy mở xong xuôi rồi mới ra mạng.
const FIRST: Duration = Duration::from_secs(90);

struct Sha(BCRYPT_HASH_HANDLE);

impl Sha {
    fn new() -> io::Result<Self> {
        let mut hash = BCRYPT_HASH_HANDLE::default();
        // SAFETY: Handle giả của SHA-256 luôn có, `hash` được đóng khi thả.
        unsafe { BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &mut hash, None, None, 0) }.ok()?;
        Ok(Self(hash))
    }

    fn add(&mut self, data: &[u8]) -> io::Result<()> {
        // SAFETY: Handle đang mở, lát cắt sống suốt lời gọi.
        Ok(unsafe { BCryptHashData(self.0, data, 0) }.ok()?)
    }

    fn hex(self) -> io::Result<String> {
        let mut out = [0u8; 32];
        // SAFETY: `out` đúng 32 byte của SHA-256.
        unsafe { BCryptFinishHash(self.0, &mut out, 0) }.ok()?;
        Ok(out.iter().map(|b| format!("{b:02x}")).collect())
    }
}

impl Drop for Sha {
    fn drop(&mut self) {
        // SAFETY: Handle tạo trong `new`, chỉ đóng một lần.
        let _ = unsafe { BCryptDestroyHash(self.0) };
    }
}

/// Bộ cài đã tải xong, ghi trong `san-sang.json` cạnh nó.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Kept {
    version: String,
    sha256: String,
    /// Đã tự cài một lần.
    tried: bool,
}

impl Kept {
    fn read(dir: &Path) -> Option<Self> {
        let v: serde_json::Value = serde_json::from_slice(&fs::read(dir.join("ready.json")).ok()?).ok()?;
        // Bản gốc JunnDung/pilune dùng chung thư mục này và không ghi nguồn. Bộ cài nó tải sẵn không được đè lên bản fork.
        if v["source"] != update::DOWNLOADS {
            return None;
        }
        Some(Self { version: v["version"].as_str()?.into(), sha256: v["sha256"].as_str()?.into(), tried: v["tried"].as_bool()? })
    }

    fn write(&self, dir: &Path) -> io::Result<()> {
        let v = serde_json::json!({
            "source": update::DOWNLOADS, "version": self.version, "sha256": self.sha256, "tried": self.tried
        });
        fs::write(dir.join("ready.json"), v.to_string())
    }

    /// Bộ cài đang chờ, mới hơn bản `current`.
    fn waiting(dir: &Path, current: &str) -> Option<Self> {
        Self::read(dir).filter(|k| update::newer(&k.version, current) && dir.join(SETUP).is_file())
    }

    /// Đọc lại cả file trước khi chạy, phòng khi nó hỏng trên ổ đĩa.
    fn setup(&self, dir: &Path) -> io::Result<PathBuf> {
        let path = dir.join(SETUP);
        let (mut file, mut sha, mut buf) = (File::open(&path)?, Sha::new()?, vec![0; 64 << 10]);
        loop {
            match file.read(&mut buf)? {
                0 => break,
                n => sha.add(&buf[..n])?,
            }
        }
        if sha.hex()? == self.sha256 { Ok(path) } else { Err(damaged()) }
    }
}

fn damaged() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, t!("file tải về không khớp mã kiểm tra", "The download failed its integrity check"))
}

fn folder(local: &Path) -> PathBuf {
    local.join("updates")
}

fn installed(target: &Target) -> bool {
    std::env::current_exe().is_ok_and(|exe| exe.as_os_str().eq_ignore_ascii_case(target.exe_path().as_os_str()))
}

fn run_setup(path: &Path, arg: &str) -> io::Result<()> {
    let null = Stdio::null;
    Command::new(path).arg(arg).stdin(null()).stdout(null()).stderr(null()).spawn().map(drop)
}

/// Gọi lúc Pilune vừa mở, trước khi ẩn taskbar. `true` là bộ cài đã chạy và sẽ tự mở bản mới, tiến trình này nên thoát.
pub(crate) fn install_waiting() -> bool {
    let Ok(target) = Target::real() else { return false };
    if !installed(&target) {
        return false;
    }
    let auto = || {
        let text = fs::read_to_string(target.roaming_dir.join("config.toml")).unwrap_or_default();
        pilune_core::config::parse(&text).is_ok_and(|c| c.updates.auto)
    };
    install_from(&folder(&target.local_dir), CURRENT, auto, |setup| run_setup(setup, "--silent"))
}

fn install_from(dir: &Path, current: &str, auto: impl Fn() -> bool, run: impl Fn(&Path) -> io::Result<()>) -> bool {
    let Some(mut kept) = Kept::waiting(dir, current).filter(|k| !k.tried) else { return false };
    if !auto() {
        return false;
    }
    let Ok(setup) = kept.setup(dir) else {
        let _ = fs::remove_dir_all(dir);
        return false;
    };
    kept.tried = true;
    // Không ghi được dấu thì thôi, nếu không bộ cài hỏng sẽ chạy lại mãi.
    kept.write(dir).is_ok() && run(&setup).is_ok()
}

/// `None` là chưa có bản phát hành nào.
fn latest(url: &str) -> io::Result<Option<Release>> {
    let headers = [("Accept", "application/vnd.github+json")];
    let reply = http::send("GET", url, &headers, None, 1 << 20, Duration::from_secs(20), Redirects::SameHost)?;
    match reply.status {
        404 => Ok(None),
        200 => update::parse(&reply.body)
            .map(Some)
            .ok_or_else(|| io::Error::other(t!("bản phát hành thiếu bộ cài", "The release has no usable installer"))),
        status => Err(io::Error::other(tf!("GitHub trả mã {status}", "GitHub returned HTTP {status}"))),
    }
}

fn download(r: &Release, dir: &Path, percent: impl Fn(u8)) -> io::Result<()> {
    let _ = fs::remove_dir_all(dir);
    fs::create_dir_all(dir)?;
    let part = dir.join("Pilune-Setup.part");
    let cancel = AtomicBool::new(false);
    let mut from = crate::dl::net::open_stream(&r.url, None, &cancel)?;
    if from.status != 200 {
        return Err(io::Error::other(tf!("GitHub trả mã {}", "GitHub returned HTTP {}", from.status)));
    }
    let (mut file, mut sha, mut buf) = (File::create(&part)?, Sha::new()?, vec![0; 64 << 10]);
    let (mut got, mut told) = (0u64, 0);
    loop {
        let n = from.read_chunk(&mut buf, &cancel)?;
        if n == 0 {
            break;
        }
        got += n as u64;
        if got > r.size {
            return Err(damaged());
        }
        sha.add(&buf[..n])?;
        file.write_all(&buf[..n])?;
        let now = (got * 20 / r.size) as u8 * 5;
        if now > told {
            told = now;
            percent(now);
        }
    }
    file.sync_all()?;
    drop(file);
    if got != r.size || sha.hex()? != r.sha256 {
        let _ = fs::remove_file(&part);
        return Err(damaged());
    }
    fs::rename(&part, dir.join(SETUP))?;
    Kept { version: r.version.clone(), sha256: r.sha256.clone(), tried: false }.write(dir)
}

type Log = Box<dyn Fn(&str, &str) + Send + Sync>;

struct Inner {
    dir: PathBuf,
    auto: AtomicBool,
    busy: AtomicBool,
    /// Lần cuối hỏi được GitHub.
    asked: Mutex<Option<SystemTime>>,
    emit: Emit,
    log: Log,
}

impl Inner {
    fn tell(&self, state: Update) {
        (self.emit)(Event::Update(state));
    }

    /// Người dùng tự bấm thì báo từng bước, còn chạy ngầm thì chỉ lên tiếng khi có bản mới.
    fn check(&self, asked: bool) {
        if self.busy.swap(true, Ordering::AcqRel) {
            return;
        }
        let done = self.look(asked);
        self.busy.store(false, Ordering::Release);
        match done {
            Ok(state) => {
                *self.asked.lock().unwrap() = Some(SystemTime::now());
                self.tell(state);
            }
            Err(e) => {
                (self.log)("cap-nhat", &e.to_string());
                self.tell(match Kept::waiting(&self.dir, CURRENT) {
                    Some(k) => Update::Ready(k.version),
                    None if asked => Update::Failed(e.to_string()),
                    None => Update::Idle,
                });
            }
        }
    }

    fn look(&self, asked: bool) -> io::Result<Update> {
        if asked {
            self.tell(Update::Checking);
        }
        let Some(r) = latest(update::LATEST)? else { return Ok(Update::NoRelease) };
        if !update::newer(&r.version, CURRENT) {
            return Ok(Update::Latest);
        }
        if Kept::waiting(&self.dir, CURRENT).is_none_or(|k| k.sha256 != r.sha256) {
            download(&r, &self.dir, |percent| self.tell(Update::Getting { version: r.version.clone(), percent }))?;
        }
        Ok(Update::Ready(r.version))
    }
}

pub struct Updater {
    /// Trống khi bản này không nằm ở nơi cài.
    inner: Option<Arc<Inner>>,
    _poll: Option<PollHandle>,
}

impl Updater {
    pub fn start(worker: &Worker, auto: bool, emit: Emit, log: impl Fn(&str, &str) + Send + Sync + 'static) -> Self {
        let Some(target) = Target::real().ok().filter(installed) else {
            emit(Event::Update(Update::NotInstalled));
            return Self { inner: None, _poll: None };
        };
        let inner = Arc::new(Inner {
            dir: folder(&target.local_dir),
            auto: auto.into(),
            busy: false.into(),
            asked: Mutex::default(),
            emit,
            log: Box::new(log),
        });
        let mut first = true;
        let poll = {
            let inner = inner.clone();
            worker.every(HOUR, move || {
                let wait = if std::mem::take(&mut first) {
                    match Kept::waiting(&inner.dir, CURRENT) {
                        Some(k) => inner.tell(Update::Ready(k.version)),
                        None if Kept::read(&inner.dir).is_some_and(|k| k.version == CURRENT) => {
                            (inner.emit)(Event::Say(tf!("Đã cập nhật lên Pilune {CURRENT}", "Updated to Pilune {CURRENT}")));
                        }
                        None => {}
                    }
                    FIRST
                } else {
                    Duration::ZERO
                };
                let due = inner.asked.lock().unwrap().is_none_or(|at| at.elapsed().is_ok_and(|e| e >= DAY));
                if !due {
                    return;
                }
                let inner = inner.clone();
                worker::aside(move || {
                    std::thread::sleep(wait);
                    // Bộ cài của bản đang chạy đã xong việc.
                    if Kept::waiting(&inner.dir, CURRENT).is_none() && !inner.busy.load(Ordering::Acquire) {
                        let _ = fs::remove_dir_all(&inner.dir);
                    }
                    if inner.auto.load(Ordering::Acquire) {
                        inner.check(false);
                    }
                });
            })
        };
        Self { inner: Some(inner), _poll: Some(poll) }
    }

    pub fn auto(&self, on: bool) {
        if let Some(inner) = &self.inner {
            inner.auto.store(on, Ordering::Release);
        }
    }

    pub fn check(&self) {
        if let Some(inner) = self.inner.clone() {
            worker::aside(move || inner.check(true));
        }
    }

    /// Mở bộ cài đã tải. Nó tự dừng Pilune, thay file rồi mở lại.
    pub fn install(&self) {
        if let Some(inner) = self.inner.clone() {
            worker::aside(move || {
                let opened = Kept::waiting(&inner.dir, CURRENT)
                    .ok_or_else(damaged)
                    .and_then(|k| k.setup(&inner.dir))
                    .and_then(|setup| run_setup(&setup, "--update"));
                if let Err(e) = opened {
                    (inner.log)("cap-nhat", &e.to_string());
                    let _ = fs::remove_dir_all(&inner.dir);
                    inner.tell(Update::Failed(e.to_string()));
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    struct Dir(PathBuf);
    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("pilune-update-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Trả lời đúng một lần rồi đóng.
    fn serve(status: &'static str, body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/ban-moi", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(s.try_clone().unwrap()).lines();
            while lines.next().is_some_and(|l| l.is_ok_and(|l| !l.is_empty())) {}
            let _ = write!(s, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = s.write_all(&body);
        });
        url
    }

    fn release(body: &[u8]) -> Release {
        let mut sha = Sha::new().unwrap();
        sha.add(body).unwrap();
        Release {
            version: "9.0.0".into(),
            url: serve("200 OK", body.to_vec()),
            size: body.len() as u64,
            sha256: sha.hex().unwrap(),
        }
    }

    #[test]
    fn sha_matches_the_known_value() {
        let mut sha = Sha::new().unwrap();
        sha.add(b"a").unwrap();
        sha.add(b"bc").unwrap();
        assert_eq!(sha.hex().unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn missing_release_is_not_an_error() {
        assert_eq!(latest(&serve("404 Not Found", b"{}".to_vec())).unwrap(), None);
        assert!(latest(&serve("403 Forbidden", b"{}".to_vec())).is_err());
        assert!(latest(&serve("200 OK", b"{}".to_vec())).is_err());
    }

    #[test]
    fn a_good_download_installs_once_and_a_failed_one_never_loops() {
        let dir = Dir::new("tot");
        let body: Vec<u8> = (0..500_000u32).map(|n| n as u8).collect();
        let seen = RefCell::new(vec![]);
        download(&release(&body), &dir.0, |p| seen.borrow_mut().push(p)).unwrap();
        assert_eq!(seen.borrow().last(), Some(&100));
        assert_eq!(fs::read(dir.0.join(SETUP)).unwrap(), body);

        let runs = Cell::new(0);
        let run = |setup: &Path| {
            assert_eq!(setup, dir.0.join(SETUP));
            runs.set(runs.get() + 1);
            Ok(())
        };
        assert!(!install_from(&dir.0, "0.1.0", || false, run), "đã tắt tự cập nhật");
        assert!(!install_from(&dir.0, "9.0.0", || true, run), "đang chạy đúng bản đó rồi");
        assert!(install_from(&dir.0, "0.1.0", || true, run));
        assert!(!install_from(&dir.0, "0.1.0", || true, run), "đã thử một lần thì chờ người dùng bấm");
        assert_eq!(runs.get(), 1);
        assert!(Kept::waiting(&dir.0, "0.1.0").is_some_and(|k| k.tried));
    }

    #[test]
    fn an_installer_left_by_the_original_pilune_is_never_run() {
        let dir = Dir::new("ban-goc");
        let r = release(b"bo cai goc");
        download(&r, &dir.0, |_| {}).unwrap();
        assert!(Kept::waiting(&dir.0, "0.1.0").is_some());

        let ready = |source: Option<&str>| {
            let mut v = serde_json::json!({ "version": r.version, "sha256": r.sha256, "tried": false });
            if let Some(source) = source {
                v["source"] = source.into();
            }
            fs::write(dir.0.join("ready.json"), v.to_string()).unwrap();
        };
        for source in [None, Some("https://github.com/JunnDung/pilune/releases/download/")] {
            ready(source);
            assert_eq!(Kept::waiting(&dir.0, "0.1.0"), None);
            assert!(!install_from(&dir.0, "0.1.0", || true, |_| panic!("không được chạy bộ cài của bản gốc")));
        }
    }

    #[test]
    fn a_wrong_file_is_never_run() {
        let dir = Dir::new("broken");
        let mut r = release(b"bo cai");
        r.sha256 = "0".repeat(64);
        assert!(download(&r, &dir.0, |_| {}).is_err());
        assert!(!dir.0.join(SETUP).exists() && Kept::read(&dir.0).is_none());

        let mut r = release(b"bo cai dai hon");
        r.size = 6;
        assert!(download(&r, &dir.0, |_| {}).is_err());

        download(&release(b"bo cai"), &dir.0, |_| {}).unwrap();
        fs::write(dir.0.join(SETUP), b"bi doi").unwrap();
        assert!(!install_from(&dir.0, "0.1.0", || true, |_| panic!("không được chạy file đã bị đổi")));
    }
}
