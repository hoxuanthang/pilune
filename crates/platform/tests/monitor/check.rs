use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex, mpsc};

const ACCOUNTS: &str = r#"{"accounts":[
    {"provider":"codex","account":"one","status":"ok","last_observed":100},
    {"provider":"claude-code","account":"a b","status":"ok","last_observed":100}]}"#;

fn latest(provider: &str, account: &str, observed: i64, used: u8) -> String {
    format!(
        r#"{{"source":{{"provider":"{provider}","account":"{account}","status":"ok","last_observed":{observed}}},
        "buckets":[{{"bucket":"codex","window":"primary","duration_seconds":2592000,"used_percent":{used},"availability":"available"}}]}}"#
    )
}

/// Trang giả trên một cổng trống. Trả địa chỉ và các yêu cầu đã nhận.
fn page(reply: impl Fn(&str) -> (u16, String) + Send + 'static) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(vec![]));
    let log = seen.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { return };
            let mut request = vec![];
            let mut buf = [0u8; 2048];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut buf) {
                    Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                    _ => break,
                }
            }
            let request = String::from_utf8_lossy(&request).into_owned();
            let line = request.lines().next().unwrap_or_default().trim_end_matches(" HTTP/1.1").to_string();
            log.lock().unwrap().push(request);
            let (status, body) = reply(&line);
            // Với mã chuyển hướng thì `body` là đích.
            let extra = if status == 302 { format!("Location: {body}\r\n") } else { String::new() };
            let _ = write!(
                s,
                "HTTP/1.1 {status} X\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (base, seen)
}

fn reader(base: &str, known: Vec<Account>) -> (Reader, mpsc::Receiver<Event>) {
    let (tx, rx) = channel();
    let emit: Emit = Arc::new(move |e| _ = tx.send(e));
    (Reader { base: monitor::address(base), known, emit, last: None }, rx)
}

fn updates(rx: &mpsc::Receiver<Event>) -> Vec<Update> {
    rx.try_iter().map(|e| if let Event::Monitor(u) = e { u } else { panic!("{e:?}") }).collect()
}

fn answer(line: &str) -> (u16, String) {
    match line {
        "GET /v1/accounts" => (200, ACCOUNTS.into()),
        "GET /v1/latest?provider=codex&account=one" => (200, latest("codex", "one", 100, 40)),
        "GET /v1/latest?provider=claude-code&account=a%20b" => (200, latest("claude-code", "a b", 100, 7)),
        _ => (404, "{}".into()),
    }
}

#[test]
fn reads_every_account_with_get_only() {
    let (base, seen) = page(answer);
    let (mut r, rx) = reader(&base, vec![]);
    assert!(r.read());
    let got = updates(&rx);
    let [Update::Accounts(list)] = &got[..] else { panic!("{got:?}") };
    let used: Vec<_> = list.iter().map(|a| (a.provider.as_str(), a.failed, a.windows[0].used)).collect();
    assert_eq!(used, [("claude-code", false, Some(700)), ("codex", false, Some(4_000))]);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|r| r.starts_with("GET ")));
    // Server thật từ chối mọi `Host` khác số IP kèm cổng của nó.
    assert!(seen.iter().all(|r| r.contains(&format!("Host: {}\r\n", base.trim_start_matches("http://")))), "{seen:?}");
}

#[test]
fn one_broken_account_keeps_its_last_numbers() {
    let (base, _) = page(|line| if line.contains("account=one") { (200, "<html>".into()) } else { answer(line) });
    let mut old = monitor::accounts(ACCOUNTS).unwrap();
    old.retain(|a| a.provider == "codex");
    old[0] = monitor::latest(&latest("codex", "one", 50, 33), &old[0]).unwrap();
    let (mut r, rx) = reader(&base, old);
    assert!(r.read());
    let got = updates(&rx);
    let [Update::Accounts(list)] = &got[..] else { panic!("{got:?}") };
    assert_eq!((list[1].failed, list[1].windows[0].used), (true, Some(3_300)));
    assert!(!list[0].failed);
}

#[test]
fn a_closed_page_is_reported_and_nothing_is_cleared() {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let known = monitor::accounts(ACCOUNTS).unwrap();
    let (mut r, rx) = reader(&format!("http://127.0.0.1:{port}"), known.clone());
    assert!(!r.read());
    assert_eq!(updates(&rx), [Update::Link(Link::Offline)]);
    assert_eq!(r.known, known);
    let (_ask, asks) = channel();
    assert_eq!(r.renew(&asks), Some(Refresh::Failed));
}

#[test]
fn wrong_answers_and_huge_bodies_are_not_numbers() {
    for (status, body) in [(200, "<html>".to_string()), (200, "x".repeat(LIMIT + 1)), (500, ACCOUNTS.into()), (404, "{}".into())] {
        let (base, _) = page(move |_| (status, body.clone()));
        let (mut r, rx) = reader(&base, vec![]);
        assert!(!r.read());
        assert_eq!(updates(&rx), [Update::Link(Link::Garbled)], "{status}");
    }
}

#[test]
fn redirects_and_foreign_addresses_are_never_followed() {
    let (elsewhere, hits) = page(answer);
    let (base, _) = page(move |_| (302, format!("{elsewhere}/v1/accounts")));
    let (mut r, rx) = reader(&base, vec![]);
    assert!(!r.read());
    assert_eq!(updates(&rx), [Update::Link(Link::Garbled)]);
    assert!(hits.lock().unwrap().is_empty());

    let (mut r, rx) = reader("http://192.0.2.1:18765", vec![]);
    let started = Instant::now();
    assert!(!r.read());
    let (_ask, asks) = channel();
    assert_eq!(r.renew(&asks), Some(Refresh::Failed));
    assert_eq!(updates(&rx), [Update::Link(Link::BadAddress), Update::Link(Link::BadAddress)]);
    assert!(started.elapsed() < Duration::from_secs(1), "không được thử kết nối");
}

#[test]
fn a_click_posts_once_waits_and_tells_which_numbers_are_still_old() {
    for (observed, want) in [(200, Refresh::Idle), (150, Refresh::Partial)] {
        let polls = Mutex::new(0);
        let (base, seen) = page(move |line| match line {
            "POST /v1/refresh" => (202, r#"{"result":"started","running":true,"started_at":200,"retry_after":60}"#.into()),
            "GET /v1/refresh" => {
                let mut n = polls.lock().unwrap();
                *n += 1;
                (200, format!(r#"{{"running":{},"started_at":200,"retry_after":50}}"#, *n < 3))
            }
            "GET /v1/latest?provider=codex&account=one" => (200, latest("codex", "one", observed, 41)),
            "GET /v1/latest?provider=claude-code&account=a%20b" => (200, latest("claude-code", "a b", 200, 8)),
            _ => answer(line),
        });
        let (mut r, _rx) = reader(&base, vec![]);
        let (_ask, asks) = channel();
        assert_eq!(r.renew(&asks), Some(want));
        let seen = seen.lock().unwrap();
        let posts: Vec<_> = seen.iter().filter(|r| r.starts_with("POST ")).collect();
        assert_eq!(posts.len(), 1);
        assert!(posts[0].contains("X-AIUM-Refresh: 1\r\n") && posts[0].contains(&format!("Origin: {base}\r\n")), "{}", posts[0]);
    }
}

#[test]
fn a_second_click_too_soon_or_a_refusal_still_reads_the_page() {
    for (status, body, want) in [
        (429, r#"{"running":false,"started_at":1,"retry_after":42}"#, Refresh::TooSoon(42)),
        (403, r#"{"error":"forbidden"}"#, Refresh::Failed),
    ] {
        let (base, _) = page(move |line| if line.starts_with("POST") { (status, body.into()) } else { answer(line) });
        let (mut r, rx) = reader(&base, vec![]);
        let (_ask, asks) = channel();
        assert_eq!(r.renew(&asks), Some(want));
        assert!(matches!(&updates(&rx)[..], [Update::Accounts(list)] if list.len() == 2));
    }
}

#[test]
fn the_chosen_source_is_the_only_one_that_answers() {
    let (base, seen) = page(answer);
    let mut c = Config::default();
    c.quota.source = QuotaFrom::Monitor;
    c.quota.address = base;
    c.t3code.enabled = true;
    let (tx, rx) = channel();
    let limits = Limits::start(&Worker::start(), &c, &Saved::default(), Arc::new(move |e| _ = tx.send(e)));
    limits.refresh(Why::CardOpened);
    let first = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(matches!(first, Event::Monitor(Update::Accounts(_))), "{first:?}");
    // Mở thẻ lại ngay thì chưa cần đọc nữa, và không nguồn nào khác lên tiếng.
    limits.refresh(Why::CardOpened);
    assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    assert_eq!(seen.lock().unwrap().len(), 3);
}
