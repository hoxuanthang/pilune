//! Cấu hình viết từ bản 0.1.0 phải còn đọc đúng sau mỗi lần gộp bản gốc. Để riêng file này cho khỏi xung đột.

use pilune_core::config::{AutoHide, Edge, QuotaFrom, parse};

#[test]
fn a_bottom_bar_that_hides_under_maximized_windows_survives_the_merge() {
    let c = parse(
        "[bar]\nposition = \"bottom\"\nauto_hide = \"maximized\"\nleft = [\"machine\", \"project\"]\nright = [\"apps\"]\n\
         [calendar]\nsources = [\"Lịch mẫu\"]\n[updates]\nauto = false\n",
    )
    .unwrap();
    assert_eq!((c.bar.position, c.bar.auto_hide), (Edge::Bottom, AutoHide::Maximized));
    assert_eq!((c.bar.left, c.bar.right), (vec!["machine".to_owned(), "project".into()], vec!["apps".to_owned()]));
    assert_eq!(c.calendar.sources, ["Lịch mẫu"]);
    assert!(!c.updates.auto, "không được tự bật lại tự cập nhật");
}

#[test]
fn the_ai_usage_monitor_is_set_up_by_hand() {
    let c = parse(
        "[quota]\nsource = \"monitor\"\naddress = \"http://127.0.0.1:18765\"\nshow = [\"claude\", \"codex/one\"]\n\
         hidden = [\"antigravity/3p-5h\"]\n\n[quota.names]\n\"codex/one\" = \"Tên mẫu\"\n",
    )
    .unwrap()
    .quota;
    assert_eq!(c.source, QuotaFrom::Monitor);
    assert!(c.accounts.is_empty(), "bản 0.1.104 chưa có khoá này, thanh phải theo show như cũ");
    assert_eq!((c.show.len(), c.hidden.len(), c.names["codex/one"].as_str()), (2, 1, "Tên mẫu"));
}
