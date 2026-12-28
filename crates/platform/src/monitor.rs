//! Đọc trang "Hạn mức AI" (AI Usage Monitor) đang chạy trên máy này, trên một luồng riêng.
//!
//! Chỉ GET. Lệnh POST duy nhất là khi người dùng bấm Làm mới. Không gọi công cụ AI nào.

use std::io;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use pilune_core::config::{Config, QuotaFrom};
use pilune_core::data::{Saved, Unix};
use pilune_core::monitor::{self, Account, Link, Refresh, Update};
use pilune_core::msg::{Emit, Event, Why};

use crate::http::{Session, percent_encode};
use crate::quota::{Quotas, blocked};
use crate::worker::Worker;

/// Một tài khoản chỉ vài KB.
const LIMIT: usize = 256 * 1024;
const TIMEOUT: Duration = Duration::from_secs(3);
/// Mở rồi đóng thẻ liên tục thì không đọc lại.
const GAP: Duration = Duration::from_secs(5);
/// Trang cũng chờ 90 giây cho một lần làm mới.
const PATIENCE: Duration = Duration::from_secs(90);
const STEP: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 3_000 });

/// Nguồn hạn mức đang chọn.
pub enum Limits {
    Tools(Quotas),
    Monitor(Monitor),
}

impl Limits {
    pub fn start(worker: &Worker, c: &Config, saved: &Saved, emit: Emit) -> Self {
        match c.quota.source {
            QuotaFrom::Tools => Self::Tools(Quotas::start(worker, c.t3code.enabled, saved.quotas.clone(), emit)),
            QuotaFrom::Monitor => Self::Monitor(Monitor::start(&c.quota.address, saved.monitor.clone(), emit)),
        }
    }

    pub fn refresh(&self, why: Why) {
        match self {
            Self::Tools(quotas) => quotas.refresh(why),
            Self::Monitor(monitor) => _ = monitor.ask.send(why),
        }
    }
}

/// Bỏ đi là luồng tự thoát.
pub struct Monitor {
    ask: Sender<Why>,
}

impl Monitor {
    fn start(address: &str, known: Vec<Account>, emit: Emit) -> Self {
        let (ask, asks) = channel();
        let reader = Reader { base: monitor::address(address), known, emit, last: None };
        let spawned = thread::Builder::new().name("ai-usage".into()).spawn(move || reader.run(&asks));
        drop(spawned);
        Self { ask }
    }
}

struct Reader {
    /// `None` khi địa chỉ không nằm trên máy này: không kết nối đi đâu cả.
    base: Option<String>,
    known: Vec<Account>,
    emit: Emit,
    last: Option<Instant>,
}

impl Reader {
    fn run(mut self, asks: &Receiver<Why>) {
        while let Ok(why) = asks.recv() {
            if why == Why::Asked {
                let Some(result) = self.renew(asks) else { return };
                self.tell(Update::Refresh(result));
            } else if !blocked(why) && self.last.is_none_or(|t| t.elapsed() >= GAP) {
                self.read();
            }
        }
    }

    fn tell(&self, update: Update) {
        (self.emit)(Event::Monitor(update));
    }

    fn send(&self, method: &str, path: &str, headers: &[(&str, &str)]) -> Result<(u16, String), Link> {
        let base = self.base.as_ref().ok_or(Link::BadAddress)?;
        let reply = Session::direct()
            .and_then(|mut s| s.request(method, &format!("{base}{path}"), headers, LIMIT, TIMEOUT))
            .map_err(|e| if e.kind() == io::ErrorKind::InvalidData { Link::Garbled } else { Link::Offline })?;
        Ok((reply.status, String::from_utf8(reply.body).map_err(|_| Link::Garbled)?))
    }

    fn get(&self, path: &str) -> Result<String, Link> {
        match self.send("GET", path, &[])? {
            (200, body) => Ok(body),
            _ => Err(Link::Garbled),
        }
    }

    /// Đọc mọi tài khoản. Trang tắt thì giữ nguyên số đang có, `false`.
    fn read(&mut self) -> bool {
        self.last = Some(Instant::now());
        let list = self.get("/v1/accounts").and_then(|s| monitor::accounts(&s).ok_or(Link::Garbled));
        let mut list = match list {
            Ok(list) => list,
            Err(link) => {
                self.tell(Update::Link(link));
                return false;
            }
        };
        let mut lost = false;
        for account in &mut list {
            let path = format!(
                "/v1/latest?provider={}&account={}",
                percent_encode(&account.provider),
                percent_encode(&account.account)
            );
            // Trang vừa tắt giữa chừng thì không chờ thêm từng tài khoản còn lại.
            let fresh = if lost { Err(Link::Offline) } else { self.get(&path) };
            lost |= fresh == Err(Link::Offline);
            if let Some(fresh) = fresh.ok().and_then(|s| monitor::latest(&s, account)) {
                *account = fresh;
            } else {
                account.failed = true;
                if let Some(old) = self.known.iter().find(|old| old.same(account)) {
                    account.windows.clone_from(&old.windows);
                }
            }
        }
        self.known.clone_from(&list);
        self.tell(Update::Accounts(list));
        true
    }

    /// Nhờ trang lấy số mới rồi chờ. `None` khi chủ của luồng đã bỏ nguồn này.
    fn renew(&mut self, asks: &Receiver<Why>) -> Option<Refresh> {
        // Trang chỉ nhận yêu cầu có hai tiêu đề này, để website lạ không tự gửi được.
        let origin = self.base.clone().unwrap_or_default();
        let (status, body) = match self.send("POST", "/v1/refresh", &[("X-AIUM-Refresh", "1"), ("Origin", &origin)]) {
            Ok(reply) => reply,
            Err(link) => {
                self.tell(Update::Link(link));
                return Some(Refresh::Failed);
            }
        };
        let state = monitor::renewal(&body);
        let started = match (status, state) {
            // 409 là trang đang làm mới sẵn, chờ chung lượt đó.
            (202 | 409, Some(state)) => state.started_at,
            (429, state) => {
                self.read();
                return Some(Refresh::TooSoon(state.map_or(60, |s| s.retry_after.max(1))));
            }
            _ => None,
        };
        let Some(started) = started else {
            self.read();
            return Some(Refresh::Failed);
        };
        let end = Instant::now() + PATIENCE;
        loop {
            if asks.recv_timeout(STEP) == Err(RecvTimeoutError::Disconnected) {
                return None;
            }
            let running = self.get("/v1/refresh").ok().and_then(|s| monitor::renewal(&s)).is_none_or(|s| s.running);
            let read = self.read();
            if !running {
                return Some(if read { self.outcome(started) } else { Refresh::Failed });
            }
            if Instant::now() >= end {
                return Some(if read { Refresh::Slow } else { Refresh::Failed });
            }
        }
    }

    fn outcome(&self, started: Unix) -> Refresh {
        let fresh = |a: &Account| !a.failed && a.observed.is_some_and(|at| at >= started);
        if self.known.iter().all(fresh) { Refresh::Idle } else { Refresh::Partial }
    }
}

#[cfg(test)]
#[path = "../tests/monitor/check.rs"]
mod tests;
