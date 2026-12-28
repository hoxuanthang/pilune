//! Hạn mức AI đọc từ trang "Hạn mức AI" (AI Usage Monitor) đang chạy trên máy này, thay cho việc hỏi từng công cụ.
//!
//! Trang trả gì thì giữ đúng vậy: thiếu số là thiếu, số cũ là cũ, qua mốc làm mới mà chưa xác nhận thì vẫn là số trước.

use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::QuotaBar;
use crate::data::{Quota, QuotaKind, QuotaSource, QuotaState, QuotaWindow, Tool, Unix};

pub const DEFAULT_ADDRESS: &str = "http://127.0.0.1:18765";
/// Trang coi số quá 15 phút là cũ. Pilune tự tính lại, vì giữa hai lần đọc số vẫn già đi.
const OLD_AFTER: Unix = 15 * 60;
const MAX_ACCOUNTS: usize = 32;
const MAX_WINDOWS: usize = 64;
const FIVE_HOURS: Unix = 5 * 3_600;
const WEEK: Unix = 7 * 86_400;
const TOOLS: [Tool; 5] = [Tool::Claude, Tool::Codex, Tool::Antigravity, Tool::OpenCode, Tool::Other];

/// Địa chỉ gọn của trang, chỉ khi nó nằm trên chính máy này. `None` là không được phép.
pub fn address(text: &str) -> Option<String> {
    const SCHEME: &str = "http://";
    let text = text.trim();
    let head = text.get(..SCHEME.len())?;
    if !head.eq_ignore_ascii_case(SCHEME) {
        return None;
    }
    let rest = &text[SCHEME.len()..];
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let (host, port) = match rest.split_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => (host, port.parse::<u16>().ok()?),
        Some(_) => return None,
        None => (rest, 80),
    };
    // Trang chỉ nhận `Host` là số IP, và tên `localhost` có thể bị trỏ đi nơi khác.
    let ip = if host.eq_ignore_ascii_case("localhost") { Ipv4Addr::LOCALHOST } else { host.parse().ok()? };
    if !ip.is_loopback() || port == 0 {
        return None;
    }
    Some(if port == 80 { format!("{SCHEME}{ip}") } else { format!("{SCHEME}{ip}:{port}") })
}

/// Một tài khoản đúng như trang báo.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    pub provider: String,
    pub account: String,
    pub status: String,
    /// Lần gần nhất nguồn có số.
    pub observed: Option<Unix>,
    /// Trang vẫn chạy nhưng lần này không đọc được tài khoản này. Các khoảng là của lần trước.
    pub failed: bool,
    pub windows: Vec<Window>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Window {
    pub bucket: String,
    pub window: String,
    pub seconds: Option<Unix>,
    /// Đã dùng, tính theo phần trăm của một phần trăm. `None` là trang không có số.
    pub used: Option<u16>,
    pub resets_at: Option<Unix>,
    pub observed: Option<Unix>,
    pub stale: bool,
    /// Đã qua mốc làm mới mà nguồn chưa xác nhận.
    pub waiting: bool,
    pub disabled: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Link {
    #[default]
    Waiting,
    Ok,
    Offline,
    /// Có trả lời nhưng không phải thứ trang này trả.
    Garbled,
    BadAddress,
}

/// Lần bấm Làm mới gần nhất.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Refresh {
    #[default]
    Idle,
    Running,
    /// Còn chừng này giây mới được làm mới tiếp.
    TooSoon(u32),
    /// Có tài khoản chưa lấy được số mới.
    Partial,
    /// Hết giờ chờ, trang vẫn đang lấy.
    Slow,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Update {
    Accounts(Vec<Account>),
    Link(Link),
    Refresh(Refresh),
}

/// Trả lời của `/v1/refresh`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Renewal {
    pub running: bool,
    pub started_at: Option<Unix>,
    pub retry_after: u32,
}

// ---- Đọc JSON ----

fn time(v: Option<&Value>) -> Option<Unix> {
    v?.as_f64().filter(|t| (1.0..1e11).contains(t)).map(|t| t as Unix)
}

fn name(o: &Map<String, Value>, key: &str) -> Option<String> {
    let s = o.get(key)?.as_str()?;
    (!s.is_empty() && s.len() <= 128 && !s.chars().any(char::is_control)).then(|| s.to_string())
}

fn source(v: &Value) -> Option<Account> {
    let o = v.as_object()?;
    Some(Account {
        provider: name(o, "provider")?,
        account: name(o, "account")?,
        status: name(o, "status")?,
        observed: time(o.get("last_observed")),
        failed: false,
        windows: vec![],
    })
}

/// Đọc `/v1/accounts`, xếp theo công cụ. `None` là không đúng dạng. Bỏ tài khoản có dữ liệu mô phỏng.
pub fn accounts(json: &str) -> Option<Vec<Account>> {
    let root: Value = serde_json::from_str(json).ok()?;
    let list = root.get("accounts")?.as_array()?;
    if list.len() > MAX_ACCOUNTS {
        return None;
    }
    let mut out: Vec<Account> = Vec::with_capacity(list.len());
    for item in list {
        let account = source(item)?;
        let sample = item.get("provenance").and_then(Value::as_str) == Some("sample");
        if !sample && !out.iter().any(|a| a.same(&account)) {
            out.push(account);
        }
    }
    out.sort_by_key(|a| TOOLS.iter().position(|t| *t == a.tool()));
    Some(out)
}

/// Đọc `/v1/latest` của tài khoản `want`. `None` là không đúng dạng hoặc của tài khoản khác.
pub fn latest(json: &str, want: &Account) -> Option<Account> {
    let root: Value = serde_json::from_str(json).ok()?;
    let mut account = source(root.get("source")?)?;
    if !account.same(want) {
        return None;
    }
    let list = root.get("buckets")?.as_array()?;
    if list.len() > MAX_WINDOWS {
        return None;
    }
    account.windows = list.iter().map(window).collect::<Option<_>>()?;
    account.windows.sort_by_key(|w| (account_group(&account.provider, &w.bucket).is_some(), w.seconds.unwrap_or(Unix::MAX)));
    Some(account)
}

fn window(v: &Value) -> Option<Window> {
    let o = v.as_object()?;
    let flag = |key| o.get(key).and_then(Value::as_bool).unwrap_or(false);
    let available = o.get("availability").and_then(Value::as_str) == Some("available");
    let disabled = flag("disabled");
    Some(Window {
        bucket: name(o, "bucket")?,
        window: name(o, "window")?,
        seconds: time(o.get("duration_seconds")),
        used: if available && !disabled { used(o) } else { None },
        resets_at: time(o.get("reset_at")),
        observed: time(o.get("observed_at")),
        stale: flag("stale"),
        waiting: flag("awaiting_reset_confirmation"),
        disabled,
    })
}

/// Codex và Claude báo phần đã dùng, Antigravity chỉ báo phần còn lại.
fn used(o: &Map<String, Value>) -> Option<u16> {
    let percent = |key| o.get(key).filter(|v| !v.is_null());
    let used = match percent("used_percent") {
        Some(v) => v.as_f64()?,
        None => 100.0 - percent("remaining_percent")?.as_f64()?,
    };
    if !(0.0..=100.0).contains(&used) {
        return None;
    }
    let n = (used * 100.0).round() as u16;
    // Còn chút xíu thì chưa phải là hết.
    Some(if used < 100.0 { n.min(9_999) } else { n })
}

/// Đọc trả lời của `/v1/refresh`.
pub fn renewal(json: &str) -> Option<Renewal> {
    let root: Value = serde_json::from_str(json).ok()?;
    Some(Renewal {
        running: root.get("running")?.as_bool()?,
        started_at: time(root.get("started_at")),
        retry_after: root.get("retry_after").and_then(Value::as_u64).map_or(0, |n| n.min(3_600) as u32),
    })
}

// ---- Tên và độ mới ----

/// Nhóm riêng của khoảng, `None` khi là hạn mức chính của công cụ.
fn account_group(provider: &str, bucket: &str) -> Option<String> {
    match provider {
        "codex" if bucket == "codex" => None,
        "claude-code" if bucket == "subscription" => None,
        "antigravity" if bucket.starts_with("gemini-") => None,
        "antigravity" if bucket.starts_with("3p-") => Some(crate::t!("Claude và GPT", "Claude and GPT").into()),
        _ => Some(bucket.into()),
    }
}

/// Độ dài của khoảng theo số giây trang báo, không đoán theo tên.
fn span(seconds: Unix) -> String {
    if seconds == WEEK {
        crate::t!("Tuần", "Week").into()
    } else if seconds % 86_400 == 0 {
        crate::tf!("{} ngày", "{} days", seconds / 86_400)
    } else if seconds % 3_600 == 0 {
        crate::tf!("{} giờ", "{}h", seconds / 3_600)
    } else {
        crate::tf!("{} phút", "{} min", seconds / 60)
    }
}

impl Window {
    fn waiting(&self, now: Unix) -> bool {
        !self.disabled && (self.waiting || self.resets_at.is_some_and(|at| at <= now))
    }

    /// Số không còn mới: trang nói vậy, đã quá lâu, hoặc đã qua mốc làm mới.
    pub fn old(&self, now: Unix) -> bool {
        self.stale || self.waiting(now) || self.observed.is_none_or(|at| now - at >= OLD_AFTER)
    }

    /// Vì sao không ghi giờ làm mới.
    pub fn note(&self, now: Unix) -> Option<&'static str> {
        if self.disabled {
            Some(crate::t!("đã tắt", "turned off"))
        } else if self.used.is_none() {
            Some(crate::t!("chưa có số", "no data"))
        } else if self.waiting(now) {
            Some(crate::t!("đã qua mốc, chờ xác nhận", "reset passed, not confirmed"))
        } else {
            None
        }
    }

    /// Phần đã dùng như trang ghi, tối đa hai chữ số lẻ, ví dụ `"92,5%"`.
    pub fn percent(&self) -> Option<String> {
        let n = self.used?;
        let mut s = format!("{}.{:02}", n / 100, n % 100);
        s.truncate(s.trim_end_matches('0').trim_end_matches('.').len());
        Some(format!("{}%", s.replace('.', crate::t!(",", "."))))
    }

    fn whole(&self) -> Option<u8> {
        self.used.map(|n| if n < 10_000 { ((n + 50) / 100).min(99) as u8 } else { 100 })
    }
}

impl Account {
    pub fn same(&self, other: &Self) -> bool {
        self.provider == other.provider && self.account == other.account
    }

    pub fn tool(&self) -> Tool {
        match self.provider.as_str() {
            "claude-code" => Tool::Claude,
            "codex" => Tool::Codex,
            "antigravity" => Tool::Antigravity,
            "opencode" => Tool::OpenCode,
            _ => Tool::Other,
        }
    }

    /// Phân biệt các tài khoản cùng [`Account::tool`].
    fn id(&self) -> String {
        if self.tool() == Tool::Other { format!("{}/{}", self.provider, self.account) } else { self.account.clone() }
    }

    /// Các khoảng người dùng không ẩn.
    pub fn shown<'a>(&'a self, c: &'a QuotaBar) -> impl Iterator<Item = &'a Window> {
        let tool = self.tool().key();
        self.windows.iter().filter(move |w| {
            !c.hidden.iter().any(|h| h.split_once('/').is_some_and(|(t, bucket)| t == tool && bucket == w.bucket))
        })
    }

    pub fn label(&self, w: &Window) -> String {
        let length = match (w.seconds, w.window.as_str()) {
            (Some(s), _) => span(s),
            (None, "five_hour") => span(FIVE_HOURS),
            (None, "seven_day") => span(WEEK),
            (None, "primary") => crate::t!("Khoảng chính", "Primary window").into(),
            (None, "secondary") => crate::t!("Khoảng phụ", "Secondary window").into(),
            (None, other) => other.into(),
        };
        match account_group(&self.provider, &w.bucket) {
            Some(group) => format!("{group} · {length}"),
            None => length,
        }
    }

    fn kind(&self, w: &Window) -> QuotaKind {
        let group = account_group(&self.provider, &w.bucket);
        let base = match w.seconds {
            Some(FIVE_HOURS) => QuotaKind::FiveHours,
            Some(WEEK) => QuotaKind::Week,
            _ => return QuotaKind::Other(self.label(w)),
        };
        match group {
            None => base,
            Some(_) if self.tool() == Tool::Antigravity && w.bucket.starts_with("3p-") => base.claude_gpt(),
            Some(_) => QuotaKind::Other(self.label(w)),
        }
    }

    /// Nguồn của tài khoản này đang gặp chuyện gì.
    pub fn trouble(&self) -> Option<&'static str> {
        if self.failed {
            return Some(crate::t!("không đọc được", "unavailable"));
        }
        Some(match self.status.as_str() {
            "ok" | "missing" => return None,
            "unauthorized" => crate::t!("cần đăng nhập lại", "sign in again"),
            "rate_limited" => crate::t!("bị giới hạn tần suất", "rate limited"),
            "service_unavailable" => crate::t!("nguồn không phản hồi", "source not responding"),
            "timeout" => crate::t!("nguồn quá giờ", "source timed out"),
            "account_mismatch" => crate::t!("sai tài khoản", "wrong account"),
            "cached" => crate::t!("nguồn trả số cũ", "source sent old data"),
            "unavailable" => crate::t!("chưa có số", "no data"),
            _ => crate::t!("trạng thái lạ", "unknown status"),
        })
    }

    /// Lúc đo số cũ nhất trong các số đang hiện.
    pub fn read_at(&self, c: &QuotaBar) -> Option<Unix> {
        self.shown(c).filter(|w| w.used.is_some()).filter_map(|w| w.observed).min().or(self.observed)
    }
}

/// Trang đang ra sao và các số đọc được gần nhất.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub accounts: Vec<Account>,
    pub link: Link,
    pub refresh: Refresh,
}

impl State {
    pub fn new(accounts: Vec<Account>) -> Self {
        Self { accounts, ..Self::default() }
    }

    /// Đang không đọc được trang, số trên màn hình là của lần trước.
    pub fn down(&self) -> bool {
        !matches!(self.link, Link::Ok | Link::Waiting)
    }

    pub fn problem(&self) -> Option<&'static str> {
        Some(match self.link {
            Link::Ok | Link::Waiting => return None,
            Link::Offline => crate::t!("Không kết nối được trang Hạn mức AI", "Cannot reach AI Usage Monitor"),
            Link::Garbled => crate::t!("Trang Hạn mức AI trả lời không đúng dạng", "AI Usage Monitor sent an unexpected reply"),
            Link::BadAddress => crate::t!("Địa chỉ trang Hạn mức AI phải ở trên máy này", "AI Usage Monitor must run on this PC"),
        })
    }

    /// Dạng dùng chung cho thanh và bảng. Số thiếu thì không có khoảng tương ứng.
    pub fn quotas(&self, c: &QuotaBar, now: Unix) -> Vec<Quota> {
        self.accounts
            .iter()
            .map(|a| {
                let windows = a.shown(c).filter_map(|w| {
                    let resets_at = w.resets_at.filter(|_| !w.waiting(now));
                    Some(QuotaWindow { kind: a.kind(w), used: w.whole()?, resets_at })
                });
                let old = self.down() || a.trouble().is_some() || a.shown(c).any(|w| w.used.is_some() && w.old(now));
                Quota {
                    tool: a.tool(),
                    account: a.id(),
                    plan: None,
                    windows: windows.collect(),
                    source: QuotaSource::Tool,
                    state: if old { QuotaState::Stale } else { QuotaState::Ok },
                    read_at: a.read_at(c).unwrap_or(0),
                }
            })
            .collect()
    }
}

/// Tên một tài khoản trong [`QuotaBar::names`], [`QuotaBar::show`] và [`QuotaBar::accounts`], ví dụ `"codex/work"`.
pub fn key(tool: Tool, account: &str) -> String {
    format!("{}/{account}", tool.key())
}

/// Ngược lại của [`key`]. `None` là không chỉ một tài khoản cụ thể.
pub fn parse_key(key: &str) -> Option<(Tool, &str)> {
    let (tool, account) = key.split_once('/')?;
    Some((*TOOLS.iter().find(|t| t.key() == tool)?, account)).filter(|x| !x.1.is_empty())
}

/// Tên dài nhất giữ lại khi đổi trong Cài đặt.
pub const NAME_MAX: usize = 40;

/// Tên người dùng gõ: bỏ ký tự điều khiển và khoảng trắng thừa, cắt cho vừa [`NAME_MAX`] chữ.
pub fn clean_name(text: &str) -> String {
    let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text.chars().take(NAME_MAX).collect::<String>().trim_end().into()
}

/// Tên người dùng đặt cho tài khoản có khoá `key`. Để trống là chưa đặt.
pub fn own_name<'a>(c: &'a QuotaBar, key: &str) -> Option<&'a str> {
    c.names.get(key).map(String::as_str).filter(|s| !s.trim().is_empty())
}

/// Tên để hiện: tên người dùng đặt, không thì mã của trang khi công cụ có nhiều tài khoản.
pub fn account_name<'a>(c: &'a QuotaBar, all: &'a [Quota], q: &'a Quota) -> Option<&'a str> {
    if let Some(name) = own_name(c, &key(q.tool, &q.account)) {
        return Some(name);
    }
    let several = all.iter().filter(|o| o.tool == q.tool).count() > 1;
    (several || q.tool == Tool::Other).then_some(q.account.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_names_are_cleaned_and_cut_by_letters() {
        assert_eq!(clean_name("  Thắng\t \r\n\"phụ\" 'x' \\ "), "Thắng \"phụ\" 'x' \\");
        assert_eq!(clean_name(" \u{7} "), "");
        assert_eq!(clean_name(&"ế".repeat(200)), "ế".repeat(NAME_MAX));
    }

    const NOW: Unix = 1_000_000_000;

    fn list() -> Vec<Account> {
        accounts(include_str!("../tests/fixtures/monitor-accounts.json")).unwrap()
    }

    fn read(name: &str, json: &str) -> Account {
        latest(json, list().iter().find(|a| a.provider == name).unwrap()).unwrap()
    }

    fn codex() -> Account {
        read("codex", include_str!("../tests/fixtures/monitor-codex.json"))
    }

    fn agy() -> Account {
        read("antigravity", include_str!("../tests/fixtures/monitor-antigravity.json"))
    }

    #[test]
    fn only_plain_loopback_addresses_are_accepted() {
        for (text, want) in [
            (DEFAULT_ADDRESS, DEFAULT_ADDRESS),
            (" HTTP://localhost:18765/ ", DEFAULT_ADDRESS),
            ("http://127.0.0.2", "http://127.0.0.2"),
            ("http://127.0.0.1:80", "http://127.0.0.1"),
        ] {
            assert_eq!(address(text).as_deref(), Some(want), "{text}");
        }
        for bad in [
            "",
            "127.0.0.1:18765",
            "https://127.0.0.1:18765",
            "http://example.com:18765",
            "http://192.168.1.2:18765",
            "http://0.0.0.0:18765",
            "http://127.0.0.1.example.com",
            "http://127.0.0.1@example.com",
            "http://127.0.0.1:18765@example.com",
            "http://127.0.0.1:18765/other",
            "http://localhost.example.com",
            "http://127.1:18765",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:+80",
            "http://127.0.0.1:",
            "http://[::1]:18765",
        ] {
            assert_eq!(address(bad), None, "{bad}");
        }
    }

    #[test]
    fn accounts_are_grouped_by_tool_and_samples_are_dropped() {
        let keys: Vec<_> = list().iter().map(|a| key(a.tool(), &a.id())).collect();
        assert_eq!(keys, ["claude/one", "codex/one", "codex/two", "antigravity/one", "other/newtool/one"]);
        assert_eq!(accounts(r#"{"accounts":[]}"#), Some(vec![]));
    }

    #[test]
    fn a_30_day_window_is_not_a_week_and_a_missing_one_has_no_number() {
        let a = codex();
        let labels: Vec<_> = a.windows.iter().map(|w| (a.label(w), w.percent())).collect();
        assert_eq!(labels, [("30 ngày".into(), Some("40%".into())), ("Khoảng phụ".into(), None)]);
        assert_eq!(a.windows[1].note(NOW), Some("chưa có số"));

        let q = State::new(vec![a]).quotas(&QuotaBar::default(), NOW).remove(0);
        assert_eq!(q.windows.len(), 1);
        assert_eq!((&q.windows[0].kind, q.windows[0].used), (&QuotaKind::Other("30 ngày".into()), 40));
        assert_eq!(q.state, QuotaState::Ok);
    }

    #[test]
    fn remaining_percent_becomes_used_and_hidden_buckets_disappear() {
        let a = agy();
        let mut c = QuotaBar::default();
        let kinds = |c: &QuotaBar| -> Vec<_> {
            State::new(vec![a.clone()]).quotas(c, NOW).remove(0).windows.into_iter().map(|w| (w.kind, w.used)).collect()
        };
        assert_eq!(
            kinds(&c),
            [
                (QuotaKind::FiveHours, 12),
                (QuotaKind::Week, 88),
                (QuotaKind::ClaudeGptFiveHours, 0),
                (QuotaKind::ClaudeGptWeek, 0),
            ]
        );
        assert_eq!(a.windows[1].percent().as_deref(), Some("87,68%"));
        c.hidden = vec!["antigravity/3p-5h".into(), "antigravity/3p-weekly".into()];
        assert_eq!(kinds(&c), [(QuotaKind::FiveHours, 12), (QuotaKind::Week, 88)]);
        assert_eq!(a.shown(&c).count(), 2);
    }

    #[test]
    fn damaged_answers_are_refused_and_damaged_numbers_are_missing() {
        for bad in ["", "[]", "{", "{}", r#"{"accounts":{}}"#, r#"{"accounts":[{"provider":"codex"}]}"#, r#"{"accounts":[1]}"#] {
            assert_eq!(accounts(bad), None, "{bad}");
        }
        let want = &list()[1];
        let source = r#""source":{"provider":"codex","account":"one","status":"ok"}"#;
        for bad in [
            "<html>".to_string(),
            format!("{{{source}}}"),
            format!(r#"{{{source},"buckets":[{{"bucket":"codex"}}]}}"#),
            r#"{"source":{"provider":"codex","account":"two","status":"ok"},"buckets":[]}"#.into(),
        ] {
            assert_eq!(latest(&bad, want), None, "{bad}");
        }
        for (numbers, used) in [
            (r#""used_percent":"12""#, None),
            (r#""used_percent":-1"#, None),
            (r#""used_percent":140"#, None),
            (r#""used_percent":null,"remaining_percent":null"#, None),
            (r#""remaining_percent":101"#, None),
            (r#""used_percent":0"#, Some(0)),
            (r#""remaining_percent":0.001"#, Some(9_999)),
            (r#""remaining_percent":0"#, Some(10_000)),
        ] {
            let json = format!(
                r#"{{{source},"buckets":[{{"bucket":"codex","window":"primary","availability":"available",{numbers}}}]}}"#
            );
            assert_eq!(latest(&json, want).unwrap().windows[0].used, used, "{numbers}");
        }
        let off = format!(
            r#"{{{source},"buckets":[{{"bucket":"codex","window":"primary","availability":"unavailable","used_percent":7}}]}}"#
        );
        assert_eq!(latest(&off, want).unwrap().windows[0].used, None);
        assert_eq!(renewal("{}"), None);
        assert_eq!(renewal(r#"{"running":true,"started_at":5,"retry_after":60}"#), Some(Renewal { running: true, started_at: Some(5), retry_after: 60 }));
    }

    #[test]
    fn a_passed_reset_keeps_the_old_number_and_marks_it_old() {
        let c = QuotaBar::default();
        let mut state = State::new(vec![agy()]);
        let reset = state.accounts[0].windows[0].resets_at.unwrap();
        // Trang chưa kịp nói gì thì Pilune cũng tự thấy đã qua mốc.
        for (now, confirmed) in [(reset, false), (NOW, true)] {
            state.accounts[0].windows[0].waiting = confirmed;
            let q = state.quotas(&c, now).remove(0);
            assert_eq!((q.state, q.windows[0].used, q.windows[0].resets_at), (QuotaState::Stale, 12, None));
            assert!(state.accounts[0].windows[0].note(now).is_some());
        }
    }

    #[test]
    fn old_numbers_failed_sources_and_a_closed_page_are_all_stale() {
        let c = QuotaBar::default();
        let state = |edit: &dyn Fn(&mut State)| {
            let mut s = State::new(vec![codex()]);
            edit(&mut s);
            s.quotas(&c, NOW)[0].state
        };
        assert_eq!(state(&|_| ()), QuotaState::Ok);
        assert_eq!(state(&|s| s.link = Link::Offline), QuotaState::Stale);
        assert_eq!(state(&|s| s.accounts[0].failed = true), QuotaState::Stale);
        assert_eq!(state(&|s| s.accounts[0].windows[0].stale = true), QuotaState::Stale);
        assert_eq!(state(&|s| s.accounts[0].windows[0].observed = Some(NOW - 900)), QuotaState::Stale);
        for status in ["unauthorized", "rate_limited", "service_unavailable", "timeout", "account_mismatch", "cached", "unavailable", "new"] {
            assert_eq!(state(&|s| s.accounts[0].status = status.into()), QuotaState::Stale, "{status}");
        }
        assert_eq!(state(&|s| s.accounts[0].status = "missing".into()), QuotaState::Ok);
    }
}
