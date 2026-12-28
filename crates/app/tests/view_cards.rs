//! So ảnh các thẻ và menu với mockup, và các trạng thái không có trong mockup.

use pilune::view::{self, Cx};
use pilune_core::app::App;
use pilune_core::config::QuotaFrom;
use pilune_core::data::{Bitmap, Detail, MonitorInfo, Quota, QuotaKind, QuotaState, QuotaWindow, Rect, Tokens, Tool};
use pilune_core::monitor::{Account, Link, Refresh, Update, Window};
use pilune_core::msg::{Action, Card, Event, Menu, Msg, Tab};
use pilune_core::sample;
use pilune_ui::node::{Kind, Node};
use pilune_ui::{Diff, Ink, Laid, compare_with, layout, paint, sample_pic, save_png};

/// Chữ của Chrome dùng ClearType, nên vùng chữ luôn lệch dù đúng chỗ.
fn tolerance(_name: &str) -> Diff {
    Diff { mean: 7.5, edge: 1.0 }
}

fn app(ink: &Ink) -> App {
    let mut app = sample::app(&|name| sample_pic(ink, name));
    app.monitors.push(MonitorInfo { rect: Rect { x: 1920, y: 0, w: 1920, h: 1080 }, scale: 1.0, hz: 60 });
    app
}

fn draw(ink: &Ink, node: &Node<Action>) -> (Laid, Bitmap) {
    let laid = layout(ink, node, 600.0, 2000.0);
    let bmp = paint(ink, node, &laid, 1.0);
    (laid, bmp)
}

fn words(n: &Node<Action>) -> Vec<String> {
    match &n.kind {
        Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) => k.iter().flat_map(words).collect(),
        Kind::Text(s, _) => vec![s.clone()],
        _ => vec![],
    }
}

fn all(n: &Node<Action>) -> String {
    words(n).join("|")
}

fn targets(n: &Node<Action>, l: &Laid, out: &mut Vec<(f32, f32, String)>) {
    if !n.on.is_empty() {
        out.push((l.rect.w, l.rect.h, n.label.clone().unwrap_or_default()));
    }
    if let Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) = &n.kind {
        for (n, l) in k.iter().zip(&l.kids) {
            targets(n, l, out);
        }
    }
}

#[test]
fn cards_match_the_mockup() {
    let ink = Ink::new().unwrap();
    let pic = |name: &str| sample_pic(&ink, name);
    let cases = [
        ("card-ai", None, Ok(Card::Quota)),
        ("card-pc-cpu", None, Ok(Card::Machine(Tab::Cpu))),
        ("card-pc-gpu", Some(sample::detail_gpu(&pic)), Ok(Card::Machine(Tab::Gpu))),
        ("card-pc-ram", Some(sample::detail_ram(&pic)), Ok(Card::Machine(Tab::Ram))),
        ("card-pc-clean", Some(sample::detail_clean()), Ok(Card::Machine(Tab::Clean))),
        ("card-tray", None, Ok(Card::Tray)),
        ("card-windows", None, Ok(Card::Windows("vscode".into()))),
        ("menu-app", None, Err(Menu::App("vscode".into()))),
        ("menu-pill", None, Err(Menu::Pill)),
    ];
    let mut bad = Vec::new();
    for (name, detail, what) in cases {
        let mut app = app(&ink);
        app.detail = detail.or(app.detail);
        app.config.apps.pinned = Some(vec!["vscode".into()]);
        let cx = Cx::new(&app, 0, &ink);
        let node = match what {
            Ok(card) => view::card(&cx, &card),
            Err(menu) => view::menu(&cx, &menu),
        };
        let (laid, bmp) = draw(&ink, &node);
        let result = compare_with(name, &bmp, tolerance(name));
        println!("{name}: {:.2}x{:.2} {result:?}", laid.rect.w, laid.rect.h);
        if let Err(e) = result {
            bad.push(format!("{name}: {e}"));
        }
        let mut hits = vec![];
        targets(&node, &laid, &mut hits);
        assert!(!hits.is_empty() || name == "card-ai", "{name}: không có vùng bấm");
        for (w, h, label) in hits {
            assert!(w >= 28.0 && h >= 28.0, "{name}: vùng bấm '{label}' nhỏ hơn 28 px: {w}x{h}");
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

#[test]
fn machine_without_gpu_or_with_sleeping_gpu() {
    let ink = Ink::new().unwrap();
    let mut app = app(&ink);
    app.sample.gpu = None;
    let text = all(&view::card(&Cx::new(&app, 0, &ink), &Card::Machine(Tab::Cpu)));
    assert!(!text.contains("GPU"), "{text}");

    app.sample.gpu = Some(3);
    let Detail::Gpu { mut gpus, top } = sample::detail_gpu(&|n| sample_pic(&ink, n)) else { unreachable!() };
    gpus[1].percent = None;
    app.detail = Some(Detail::Gpu { gpus, top });
    let text = all(&view::card(&Cx::new(&app, 0, &ink), &Card::Machine(Tab::Gpu)));
    assert!(text.contains("đang ngủ"), "{text}");
}

#[test]
fn card_keeps_its_height_while_numbers_are_loading() {
    let ink = Ink::new().unwrap();
    let mut app = app(&ink);
    let height = |app: &App| draw(&ink, &view::card(&Cx::new(app, 0, &ink), &Card::Machine(Tab::Cpu))).0.rect.h;
    let full = height(&app);
    app.detail = None;
    assert_eq!(full, height(&app));
}

#[test]
fn quota_states_and_many_accounts_fit_a_small_screen() {
    let ink = Ink::new().unwrap();
    let mut app = app(&ink);
    app.monitors[0].rect = Rect { x: 0, y: 0, w: 1366, h: 706 };
    app.quotas[0].state = QuotaState::Stale;
    app.quotas[1].state = QuotaState::Unreadable;
    let one = app.quotas[0].clone();
    app.quotas.retain(|q| q.tool != Tool::Antigravity);
    app.quotas.extend((1..=4).map(|i| Quota {
        tool: Tool::Antigravity,
        account: format!("account-{i}"),
        state: if i == 4 { QuotaState::NotSignedIn } else { QuotaState::Ok },
        ..one.clone()
    }));
    let claude_gpt = QuotaWindow { kind: QuotaKind::ClaudeGptWeek, used: 37, resets_at: None };
    app.quotas.iter_mut().filter(|q| q.account != "account-4").filter(|q| q.tool == Tool::Antigravity).for_each(|q| q.windows.push(claude_gpt.clone()));
    app.quotas.extend([Quota { tool: Tool::OpenCode, windows: vec![], state: QuotaState::Unreadable, ..one.clone() }]);
    app.quotas.extend([Quota { tool: Tool::Other, ..one }]);
    let node = view::card(&Cx::new(&app, 0, &ink), &Card::Quota);
    let text = all(&node);
    for want in ["số lúc 14:02", "không đọc được, số lúc 14:02", "4 tài khoản", "chưa đăng nhập", "account-3", "Claude và GPT|Tuần 37%"] {
        assert!(text.contains(want), "thiếu '{want}': {text}");
    }
    let (laid, _) = draw(&ink, &node);
    assert!(laid.rect.h <= 706.0 - 52.0 - 14.0 + 0.5, "cao {}", laid.rect.h);

    app.quotas[0].state = QuotaState::Ok;
    app.quotas[0].read_at -= 600;
    let text = all(&view::card(&Cx::new(&app, 0, &ink), &Card::Quota));
    assert!(text.contains("Số mới nhất lúc 14:02"), "{text}");

    app.quotas.clear();
    assert!(all(&view::card(&Cx::new(&app, 0, &ink), &Card::Quota)).contains("Chưa thấy công cụ AI"));
}

/// Năm tài khoản như trang Hạn mức AI thật, số và tên đều bịa.
fn monitored(ink: &Ink) -> App {
    let mut app = app(ink);
    let now = app.unix();
    let window = |bucket: &str, window: &str, seconds: i64, used: u16| Window {
        bucket: bucket.into(),
        window: window.into(),
        seconds: Some(seconds),
        used: Some(used),
        resets_at: Some(now + seconds / 2),
        observed: Some(now - 60),
        ..Window::default()
    };
    let account = |provider: &str, account: &str, windows| Account {
        provider: provider.into(),
        account: account.into(),
        status: "ok".into(),
        observed: Some(now - 60),
        failed: false,
        windows,
    };
    let missing = Window { bucket: "codex".into(), window: "secondary".into(), ..Window::default() };
    let gemini = |used| vec![window("gemini-5h", "five_hour", 18_000, 1_100), window("gemini-weekly", "seven_day", 604_800, used)];
    let list = vec![
        account("claude-code", "a", vec![window("subscription", "five_hour", 18_000, 2_200), window("subscription", "seven_day", 604_800, 3_300)]),
        account("codex", "a", vec![window("codex", "primary", 2_592_000, 4_400), missing.clone()]),
        account("codex", "b", vec![missing]),
        account("antigravity", "a", gemini(5_555)),
        account("antigravity", "b", gemini(6_600)),
    ];
    app.config.quota.source = QuotaFrom::Monitor;
    app.config.quota.names = [("codex/a".to_string(), "Mẫu".to_string())].into();
    app.coding.tokens = Some(Tokens { used: 4_200_000, cached: 61_800_000, from: now - 14 * 3_600 - 300 });
    app.coding.tokens_at = Some(now - 120);
    app.on(0, Msg::Event(Event::Monitor(Update::Accounts(list))));
    app
}

#[test]
fn every_monitored_account_shows_its_own_numbers() {
    let ink = Ink::new().unwrap();
    let mut app = monitored(&ink);
    app.monitors[0].rect = Rect { x: 0, y: 0, w: 1366, h: 706 };
    let node = view::card(&Cx::new(&app, 0, &ink), &Card::Quota);
    let text = all(&node);
    for want in [
        "5 giờ 22%", "Tuần 33%", "Codex|Mẫu|", "30 ngày 44%|làm mới 14:05 08/01", "Khoảng phụ|chưa có số", "Codex|b|",
        "Antigravity|a|", "Tuần 55,55%", "Tuần 66%", "Trang Hạn mức AI, số lúc 14:04", "Làm mới",
    ] {
        assert!(text.contains(want), "thiếu '{want}': {text}");
    }
    assert!(!text.contains("Tuần 44%") && !text.contains("Đã dùng 0%"), "{text}");
    let (laid, _) = draw(&ink, &node);
    assert!(laid.rect.h <= 706.0 - 52.0 - 14.0 + 0.5, "cao {}", laid.rect.h);

    // Đang làm mới thì không còn nút để bấm thêm.
    app.on(0, Msg::Event(Event::Monitor(Update::Refresh(Refresh::Running))));
    let text = all(&view::card(&Cx::new(&app, 0, &ink), &Card::Quota));
    assert!(text.contains("Đang lấy số mới") && !text.contains("Làm mới"), "{text}");
}

#[test]
fn claude_tokens_stay_in_the_card_with_the_monitor_on_or_off() {
    let ink = Ink::new().unwrap();
    let mut app = monitored(&ink);
    let tokens = "|Đã dùng|4,2 triệu|Đọc từ bộ đệm|61,8 triệu|Số mới nhất lúc 14:03";
    let text = all(&view::card(&Cx::new(&app, 0, &ink), &Card::Quota));
    assert!(text.contains("Token Claude") && text.contains(tokens), "{text}");

    app.on(0, Msg::Event(Event::Monitor(Update::Link(Link::Offline))));
    let text = all(&view::card(&Cx::new(&app, 0, &ink), &Card::Quota));
    assert!(text.contains("Không kết nối được trang Hạn mức AI, đang hiện số cũ"), "{text}");
    assert!(text.contains("30 ngày 44%") && text.contains("số lúc 14:04"), "giữ số lần trước: {text}");
    assert!(text.contains("Token Claude") && text.contains(tokens), "{text}");

    // Chưa từng đọc được trang lần nào.
    app.monitor.accounts.clear();
    app.quotas.clear();
    let text = all(&view::card(&Cx::new(&app, 0, &ink), &Card::Quota));
    assert!(text.contains("Không kết nối được trang Hạn mức AI|") && text.contains(tokens), "{text}");
}

#[test]
fn the_bar_names_accounts_of_one_tool_and_never_invents_a_zero() {
    let ink = Ink::new().unwrap();
    let mut app = monitored(&ink);
    app.config.quota.show = vec!["codex".into(), "antigravity/b".into()];
    let bar = |app: &App| words(&view::cluster(&Cx::new(app, 0, &ink), view::Cluster::Quota)).concat();
    assert_eq!(bar(&app), "Mẫu44%b–66%");
    app.config.quota.show = vec!["codex/a".into()];
    assert_eq!(bar(&app), "Mẫu44%", "tên tự đặt thì luôn hiện");
    app.config.quota.show = vec!["codex/b".into()];
    assert_eq!(bar(&app), "–", "chưa đặt tên và chỉ có một tài khoản thì không ghi mã");
}

#[test]
fn picked_accounts_follow_the_users_order_and_stay_in_the_card() {
    let ink = Ink::new().unwrap();
    let mut app = monitored(&ink);
    let before = all(&view::card(&Cx::new(&app, 0, &ink), &Card::Quota));
    let bar = |app: &App| words(&view::cluster(&Cx::new(app, 0, &ink), view::Cluster::Quota)).concat();
    app.config.quota.accounts = ["antigravity/b", "codex/gone", "codex/a", "claude/a"].map(String::from).into();
    assert_eq!(bar(&app), "66%Mẫu44%33%", "đúng thứ tự, bỏ qua tài khoản trang không có");
    assert_eq!(all(&view::card(&Cx::new(&app, 0, &ink), &Card::Quota)), before, "thẻ vẫn đủ mọi tài khoản");

    // Mỗi tài khoản kéo được, bấm vẫn mở thẻ. Còn một tài khoản thì kéo cả cụm như trước.
    fn accounts(n: &Node<Action>) -> usize {
        let open = Action::Toggle(pilune_core::msg::Place::Card(Card::Quota));
        let own = usize::from(n.sort.as_ref().is_some_and(|s| s.group != 0) && n.on.iter().any(|(_, a)| *a == open));
        match &n.kind {
            Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) => own + k.iter().map(accounts).sum::<usize>(),
            _ => own,
        }
    }
    let count = |app: &App| accounts(&view::cluster(&Cx::new(app, 0, &ink), view::Cluster::Quota));
    assert_eq!(count(&app), 3);
    app.config.quota.accounts.truncate(1);
    assert_eq!(count(&app), 0);
    app.config.quota.source = QuotaFrom::Tools;
    assert_eq!(count(&app), 0);
}

#[test]
fn too_many_picked_accounts_are_cut_instead_of_covering_other_clusters() {
    use pilune::frames;
    use pilune_core::config::PillEdge;
    use pilune_ui::node::Key;
    let ink = Ink::new().unwrap();
    let mut app = monitored(&ink);
    app.open = None;
    let mut list = app.monitor.accounts.clone();
    for i in 0..6 {
        list.push(Account { account: format!("account-{i}"), ..list[1].clone() });
    }
    app.on(0, Msg::Event(Event::Monitor(Update::Accounts(list))));
    app.config.quota.accounts = app.quotas.iter().map(|q| pilune_core::monitor::key(q.tool, &q.account)).collect();
    assert_eq!(app.config.quota.accounts.len(), 11);
    let sides = [(vec!["machine", "quota"], vec!["apps"]), (vec!["machine"], vec!["quota", "apps"]), (vec!["machine"], vec!["apps", "quota"])];
    for edge in [PillEdge::Bar, PillEdge::Bottom] {
        for (left, right) in &sides {
            app.config.pill.edge = edge;
            app.config.bar.left = left.iter().map(|s| s.to_string()).collect();
            app.config.bar.right = right.iter().map(|s| s.to_string()).collect();
            for w in [1280.0, 1536.0, 1920.0, 3840.0] {
                app.monitors[0].rect.w = w as i32;
                let tag = format!("{edge:?} {left:?} {right:?} {w}");
                let (shown, places) = frames::bar(&Cx::new(&app, 0, &ink), w);
                for two in places.windows(2) {
                    assert!(two[1].1.x >= two[0].1.x + two[0].1.w, "{tag}: đè nhau {places:?}");
                }
                let last = places.last().unwrap().1;
                assert!(places[0].1.x >= 0.0 && last.x + last.w <= w, "{tag}: tràn màn hình");
                let Some(quota) = shown.iter().find(|f| f.id == Key::at("cluster", "quota")) else {
                    // Chỉ được vắng khi một tài khoản cũng không vừa.
                    let mut one = Cx::new(&app, 0, &ink);
                    one.quota_cap = Some(1);
                    let pill_w = layout(&ink, &view::pill(&one), w, 100.0).rect.w;
                    let pill_w = if one.apart() { 0.0 } else { pill_w };
                    assert!(!view::bar(&one, w, pill_w).iter().any(|p| p.0 == view::Cluster::Quota), "{tag}: cụm biến mất");
                    continue;
                };
                let text = words(&quota.content).concat();
                assert!(layout(&ink, &quota.content, w, 100.0).rect.w <= quota.rect.w + 0.01, "{tag}: chữ tràn cụm");
                if w == 1280.0 {
                    assert!(text.contains('+'), "{tag}: phải gộp bớt: {text}");
                }
            }
        }
    }
    // Đặt cạnh pill ở màn hình 1280 thì cụm vẫn còn.
    app.config.pill.edge = PillEdge::Bar;
    app.config.bar.left = vec!["quota".into()];
    app.config.bar.right = vec!["apps".into()];
    app.monitors[0].rect.w = 1280;
    let places = frames::bar(&Cx::new(&app, 0, &ink), 1280.0).1;
    assert!(places.iter().any(|p| p.0 == view::Cluster::Quota) && places.iter().any(|p| p.0 == view::Cluster::Apps), "{places:?}");
}

#[test]
fn settings_list_every_account_and_only_shown_ones_can_be_dragged() {
    use pilune_core::settings::{Do, Tab as Page};
    let ink = Ink::new().unwrap();
    let mut app = monitored(&ink);
    app.config.quota.accounts = ["codex/b", "codex/gone", "codex/a"].map(String::from).into();
    app.on(10, Msg::Do(0, Action::Settings(Do::Open(Page::Ai))));
    fn dragged(n: &Node<Action>, out: &mut Vec<String>) {
        if n.sort.is_some() {
            out.push(words(n).concat());
        } else if let Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) = &n.kind {
            k.iter().for_each(|n| dragged(n, out));
        }
    }
    let node = view::settings::settings(&Cx::new(&app, 0, &ink), app.settings.as_ref().unwrap());
    let mut rows = vec![];
    dragged(&node, &mut rows);
    assert_eq!(rows, ["Codex bĐổi tên", "Codex goneTrang đang không có, vẫn giữ chỗĐổi tên", "Codex MẫuĐổi tên"]);
    let text = all(&node);
    for want in ["Tài khoản hiện trên thanh", "Antigravity a", "Antigravity b", "|Claude|"] {
        assert!(text.contains(want), "thiếu '{want}': {text}");
    }
}

#[test]
fn a_renamed_account_changes_everywhere_at_once() {
    use pilune_core::settings::{Do, Slot, Tab as Page};
    use pilune_ui::node::Gesture;
    let ink = Ink::new().unwrap();
    let mut app = monitored(&ink);
    app.config.quota.accounts = ["claude/a", "codex/a", "codex/b"].map(String::from).into();
    let run = |app: &mut App, what: Do| {
        app.on(app.now + 1, Msg::Do(0, Action::Settings(what)));
    };
    let settings = |app: &App| view::settings::settings(&Cx::new(app, 0, &ink), app.settings.as_ref().unwrap());
    let bar = |app: &App| words(&view::cluster(&Cx::new(app, 0, &ink), view::Cluster::Quota)).concat();
    fn actions(n: &Node<Action>, out: &mut Vec<Action>) {
        out.extend(n.on.iter().map(|(_, a)| a.clone()));
        if let Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) = &n.kind {
            k.iter().for_each(|n| actions(n, out));
        }
    }
    fn sorts(n: &Node<Action>) -> usize {
        let (Kind::Row(k) | Kind::Col(k) | Kind::Stack(k)) = &n.kind else { return 0 };
        usize::from(n.sort.is_some()) + k.iter().map(sorts).sum::<usize>()
    }
    let edit = |key: &str| Do::Edit(Some(Slot::AccountName(key.into())));
    run(&mut app, Do::Open(Page::Ai));
    assert_eq!(bar(&app), "33%Mẫu44%b–");

    // Tài khoản nào cũng có nút đổi tên, kể cả Claude và tài khoản đang tắt.
    let mut before = vec![];
    actions(&settings(&app), &mut before);
    for key in ["claude/a", "codex/a", "codex/b", "antigravity/a", "antigravity/b"] {
        assert!(before.contains(&Action::Settings(edit(key))), "{key} không đổi tên được");
    }
    let switches = |list: &[Action]| list.iter().filter(|a| matches!(a, Action::Settings(Do::Part("quota", _)))).count();
    assert_eq!((switches(&before), sorts(&settings(&app))), (5, 3));

    // Dòng đang gõ chỉ còn ô nhập, không có công tắc và không kéo được.
    run(&mut app, edit("claude/a"));
    let node = settings(&app);
    let mut typing = vec![];
    actions(&node, &mut typing);
    assert_eq!((switches(&typing), sorts(&node)), (4, 2));
    assert!(typing.contains(&Action::Settings(Do::Blur)));
    fn field(n: &Node<Action>) -> bool {
        match &n.kind {
            Kind::Input { .. } => n.on.iter().any(|(g, _)| *g == Gesture::Blur) && n.sort.is_none(),
            Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) => k.iter().any(field),
            _ => false,
        }
    }
    assert!(field(&node));

    let name = "Thắng \"chính\" 'nhà'";
    run(&mut app, Do::Typing(name.into()));
    run(&mut app, Do::Blur);
    assert_eq!(bar(&app), format!("{name}33%Mẫu44%b–"));
    let cx = Cx::new(&app, 0, &ink);
    assert!(all(&view::card(&cx, &Card::Quota)).contains(&format!("|{name}|")));
    assert!(all(&settings(&app)).contains(&format!("Claude {name}|")));
    let menu = Menu::Cluster("quota");
    assert!(all(&view::menu(&cx, &menu)).contains(&format!("Claude {name}")));

    // Tên dài nhất vẫn không làm cụm rộng quá, và để trống thì về như cũ.
    let width = |app: &App| layout(&ink, &view::cluster(&Cx::new(app, 0, &ink), view::Cluster::Quota), 2000.0, 60.0).rect.w;
    let short = width(&app);
    run(&mut app, edit("claude/a"));
    run(&mut app, Do::Typed("ế".repeat(300)));
    assert!(width(&app) <= short + 64.0, "{} so với {short}", width(&app));
    run(&mut app, edit("claude/a"));
    run(&mut app, Do::Typed(String::new()));
    assert_eq!(bar(&app), "33%Mẫu44%b–");
}

#[test]
fn empty_tray_and_overflowing_apps() {
    let ink = Ink::new().unwrap();
    let mut app = app(&ink);
    app.tray_hidden.clear();
    let card = view::card(&Cx::new(&app, 0, &ink), &Card::Tray);
    assert!(all(&card).contains("Không có biểu tượng ẩn"));
    assert!(card.accept.is_some(), "ghim hết icon vẫn phải có chỗ thả để ẩn lại");

    let one = app.apps[0].clone();
    app.apps = (0..15).map(|i| { let mut a = one.clone(); a.id = format!("a{i}"); a.name = format!("App {i}"); a }).collect();
    app.config.apps.pinned = Some(vec![]);
    let text = all(&view::card(&Cx::new(&app, 0, &ink), &Card::Windows(String::new())));
    assert_eq!(text, "Ứng dụng khác|App 12|App 13|App 14");
}

#[test]
fn tray_selected_and_kill_menu_render_cleanly() {
    let ink = Ink::new().unwrap();
    let mut app = app(&ink);
    app.tray_picked = Some(2);
    let card = view::card(&Cx::new(&app, 0, &ink), &Card::Tray);
    let (laid, bmp) = draw(&ink, &card);
    assert!(all(&card).contains("Docker: 2 container đang chạy"));
    assert_eq!(laid.rect.w, 236.0);

    // Trỏ vào icon nào thì dòng dưới nói về icon đó, dài ngắn thế nào thẻ cũng không đổi cỡ.
    app.tray_picked = None;
    let (rest, _) = draw(&ink, &view::card(&Cx::new(&app, 0, &ink), &Card::Tray));
    let (id, name) = (app.tray_hidden[3].id, app.tray_hidden[3].app.clone());
    app.tray_hidden[3].tip = "Bộ giám sát phần cứng\r\nCPU 54 °C, GPU 47 °C, quạt 1.200 vòng mỗi phút, nguồn 82 W".into();
    app.tray_over = Some(id);
    let card_over = view::card(&Cx::new(&app, 0, &ink), &Card::Tray);
    let (laid_over, bmp_over) = draw(&ink, &card_over);
    assert!(all(&card_over).contains("CPU 54 °C") && !all(&card_over).contains("Kéo lên thanh"));
    assert_eq!((laid.rect.h, laid_over.rect.h), (rest.rect.h, rest.rect.h));
    app.tray_hidden[3].tip.clear();
    assert!(all(&view::card(&Cx::new(&app, 0, &ink), &Card::Tray)).contains(&name), "app không ghi gì thì hiện tên của nó");
    app.tray_over = None;

    let menu_normal = view::menu(&Cx::new(&app, 0, &ink), &Menu::Tray(4));
    let (laid_mn, bmp_mn) = draw(&ink, &menu_normal);
    assert!(all(&menu_normal).contains("Docker|Ẩn khỏi khay|Tắt hẳn Docker"), "{}", all(&menu_normal));
    let mut hits = vec![];
    targets(&menu_normal, &laid_mn, &mut hits);
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|&(w, h, _)| w >= 28.0 && h >= 28.0));

    app.tray_kill_confirm = Some(4);
    let menu_sure = view::menu(&Cx::new(&app, 0, &ink), &Menu::Tray(4));
    let (_, bmp_ms) = draw(&ink, &menu_sure);
    assert!(all(&menu_sure).contains("Docker|Ẩn khỏi khay|Bấm lần nữa để tắt"), "{}", all(&menu_sure));

    // Tiến trình trong thư mục Windows (can_kill = false): không có dòng "Tắt hẳn".
    app.tray_hidden[12].can_kill = false;
    let menu_win = view::menu(&Cx::new(&app, 0, &ink), &Menu::Tray(14));
    let (_, bmp_mw) = draw(&ink, &menu_win);
    assert!(!all(&menu_win).contains("Tắt hẳn"), "{}", all(&menu_win));

    if let Ok(dir) = std::env::var("PILUNE_OUT") {
        let dir = std::path::Path::new(&dir);
        std::fs::create_dir_all(dir).unwrap();
        save_png(&bmp, &dir.join("card-tray-picked.png")).unwrap();
        save_png(&bmp_over, &dir.join("card-tray-hover.png")).unwrap();
        save_png(&bmp_mn, &dir.join("menu-tray-off.png")).unwrap();
        save_png(&bmp_ms, &dir.join("menu-tray-confirm.png")).unwrap();
        save_png(&bmp_mw, &dir.join("menu-tray-windows.png")).unwrap();
    }
}

fn has_color_text(n: &Node<Action>, want: &str, color: pilune_core::color::Color) -> bool {
    let mut found = false;
    fn walk(n: &Node<Action>, inherited: Option<pilune_core::color::Color>, want: &str, target: pilune_core::color::Color, found: &mut bool) {
        let cur = n.color.or(inherited);
        if let Kind::Text(s, _) = &n.kind
            && s == want
            && cur == Some(target)
        {
            *found = true;
        }
        if let Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) = &n.kind {
            for kid in k {
                walk(kid, cur, want, target, found);
            }
        }
    }
    walk(n, None, want, color, &mut found);
    found
}

fn has_action(n: &Node<Action>, pred: &impl Fn(&Action) -> bool) -> bool {
    if n.on.iter().any(|(_, a)| pred(a)) {
        return true;
    }
    if let Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) = &n.kind {
        return k.iter().any(|kid| has_action(kid, pred));
    }
    false
}

#[test]
fn app_menu_shows_header_windows_hung_actions_and_force_kill_confirm() {
    use pilune_core::color::{BAD, WARN};
    use pilune_core::data::AppWindow;

    let ink = Ink::new().unwrap();
    let mut app = app(&ink);
    app.config.apps.pinned = Some(vec!["vscode".into()]);
    let entry = app.apps.iter_mut().find(|a| a.id == "vscode").unwrap();
    entry.windows = (1..=10)
        .map(|i| AppWindow {
            id: i as isize * 10,
            title: format!("Cửa sổ số {i} với tiêu đề rất dài để kiểm tra cắt bằng dấu ba chấm"),
            monitor: 0,
            minimized: false,
            active: i == 1,
            attention: false,
            used: 10 - i as u64,
        })
        .collect();
    app.menu_hung = vec![20];

    let node = view::menu(&Cx::new(&app, 0, &ink), &Menu::App("vscode".into()));
    let txt = all(&node);
    for want in [
        "Visual Studio Code",
        "Cửa sổ số 1",
        "Cửa sổ số 8",
        "Không trả lời",
        "Cửa sổ mới",
        "Bỏ ghim khỏi thanh",
        "Ẩn khỏi thanh",
        "Đổi icon",
        "Đóng tất cả cửa sổ",
        "Buộc tắt",
    ] {
        assert!(txt.contains(want), "thiếu '{want}' trong: {txt}");
    }
    assert!(!txt.contains("Cửa sổ số 9"), "chỉ hiện tối đa 8 cửa sổ: {txt}");
    assert!(!txt.contains("Về icon gốc"), "chưa đổi icon thì chưa hiện Về icon gốc: {txt}");
    assert!(has_color_text(&node, "Không trả lời", WARN), "chữ treo phải màu WARN");
    assert!(has_color_text(&node, "Buộc tắt", BAD), "Buộc tắt phải chữ đỏ BAD");
    assert!(has_action(&node, &|a| *a == Action::WindowClick(20)));
    assert!(has_action(&node, &|a| *a == Action::AppHide("vscode".into(), true)));
    assert!(has_action(&node, &|a| *a == Action::AppPickIcon("vscode".into())));
    assert!(has_action(&node, &|a| *a == Action::AppKill("vscode".into())));

    let (laid, _) = draw(&ink, &node);
    assert!(laid.rect.w <= 300.0, "menu quá rộng: {}", laid.rect.w);
    let mut hits = vec![];
    targets(&node, &laid, &mut hits);
    for (w, h, label) in hits {
        assert!(w >= 28.0 && h >= 28.0, "vùng bấm '{label}' nhỏ hơn 28 px: {w}x{h}");
    }

    // Đã đổi icon và đang chờ xác nhận buộc tắt.
    app.config.apps.icons.insert("vscode".into(), "abc.png".into());
    app.app_kill_confirm = Some("vscode".into());
    let node2 = view::menu(&Cx::new(&app, 0, &ink), &Menu::App("vscode".into()));
    let txt2 = all(&node2);
    assert!(txt2.contains("Về icon gốc"), "{txt2}");
    assert!(txt2.contains("Bấm lần nữa để tắt"), "{txt2}");
    assert!(has_color_text(&node2, "Bấm lần nữa để tắt", BAD));
    assert!(has_action(&node2, &|a| *a == Action::AppResetIcon("vscode".into())));

    // App hệ thống không được phép buộc tắt -> ẩn hẳn mục Buộc tắt.
    app.menu_no_kill = true;
    let node3 = view::menu(&Cx::new(&app, 0, &ink), &Menu::App("vscode".into()));
    let txt3 = all(&node3);
    assert!(!txt3.contains("Buộc tắt") && !txt3.contains("Bấm lần nữa để tắt"), "{txt3}");
}

#[test]
fn settings_apps_tab_lists_hidden_apps_and_custom_icons() {
    use pilune_core::settings::{Settings, Tab as SetTab};
    let ink = Ink::new().unwrap();
    let mut app = app(&ink);
    app.config.apps.hidden = vec!["vscode".into()];
    app.config.apps.icons.insert("t3".into(), "icon123.png".into());
    let s = Settings { tab: SetTab::Apps, ..Settings::default() };
    let node = view::settings::settings(&Cx::new(&app, 0, &ink), &s);
    let txt = all(&node);
    for want in ["App đang ẩn", "Visual Studio Code", "Hiện lại", "App đã đổi icon", "T3 Code", "Về icon gốc"] {
        assert!(txt.contains(want), "thiếu '{want}' trong: {txt}");
    }
    assert!(has_action(&node, &|a| *a == Action::AppHide("vscode".into(), false)));
    assert!(has_action(&node, &|a| *a == Action::AppResetIcon("t3".into())));
    let laid = layout(&ink, &node, view::settings::SIZE.0, view::settings::SIZE.1);
    assert_eq!((laid.rect.w, laid.rect.h), view::settings::SIZE);
}

#[test]
fn app_preview_fits_when_the_bar_is_at_the_bottom() {
    use pilune_core::settings::{Settings, Tab as SetTab};
    let ink = Ink::new().unwrap();
    let mut app = app(&ink);
    app.config.bar.position = pilune_core::config::Edge::Bottom;
    app.config.bar.height = 30;
    app.config.bar.icon_size = 23;
    let node = view::settings::settings(&Cx::new(&app, 0, &ink), &Settings { tab: SetTab::Apps, ..Settings::default() });
    let laid = layout(&ink, &node, view::settings::SIZE.0, view::settings::SIZE.1);
    if let Ok(dir) = std::env::var("PILUNE_OUT") {
        save_png(&paint(&ink, &node, &laid, 1.0), &std::path::Path::new(&dir).join("settings-apps-bottom-bar.png")).unwrap();
    }
    let mut tallest = 0f32;
    walk_model(&node, &laid, &mut tallest);
    assert!(tallest > 0. && tallest <= 30.5, "ô app cao {tallest}, tràn khỏi cụm");
}

/// Ô cao nhất trong cụm app mẫu: hàng cao đúng bằng thanh, bo tròn hai đầu, có từ năm ô.
fn walk_model(n: &pilune_ui::node::Node<Action>, l: &pilune_ui::Laid, tallest: &mut f32) {
    use pilune_ui::node::Kind;
    if let Kind::Row(kids) | Kind::Col(kids) | Kind::Stack(kids) = &n.kind {
        for (k, kl) in kids.iter().zip(&l.kids) {
            if kids.len() >= 5 && l.rect.h == 30. && n.radius == 15. {
                *tallest = tallest.max(kl.rect.h);
            }
            walk_model(k, kl, tallest);
        }
    }
}

#[test]
fn dot6_app_row_and_menu_scenes_render_cleanly() {
    use pilune_core::color::Color;
    use pilune_core::data::{AppEntry, AppWindow};
    use pilune_core::msg::{Msg, Sorted};
    use pilune_core::settings::{Settings, Tab as SetTab, code};
    use pilune_ui::node::{pic, row, stack};
    use pilune_ui::save_png;

    let ink = Ink::new().unwrap();
    let frame_on_bg = |node: Node<Action>, pad: f32| {
        let wrapped = row([node]).pad(pad, pad, pad, pad).bg(Color::rgb(0x121318));
        let laid = layout(&ink, &wrapped, 2000.0, 1200.0);
        paint(&ink, &wrapped, &laid, 2.0)
    };

    // 1. Hàng app có ô hổ phách (không còn chấm ở góc).
    let mut app_amber = app(&ink);
    app_amber.apps[3].windows[0].attention = true;
    let cx_amber = Cx::new(&app_amber, 0, &ink);
    let bmp_amber = frame_on_bg(view::cluster(&cx_amber, view::Cluster::Apps), 20.0);
    assert!(bmp_amber.w > 0 && bmp_amber.h > 0);

    // 2. Đang kéo một icon trong hàng app (ô nguồn mờ 0,3 + icon đang bám theo con trỏ).
    let mut app_drag = app(&ink);
    let dragged_icon = app_drag
        .apps
        .iter()
        .find(|a| a.id == "vscode")
        .and_then(|a| a.icon.clone())
        .unwrap();
    app_drag.on(10, Msg::Do(0, Action::AppSort(code("vscode"), Sorted::Start)));
    app_drag.on(20, Msg::Do(0, Action::AppSort(code("vscode"), Sorted::Near(code("t3"), true))));
    let cx_drag = Cx::new(&app_drag, 0, &ink);
    let drag_cluster = view::cluster(&cx_drag, view::Cluster::Apps);
    let floating = row([pic(&dragged_icon, 24.0, 24.0)]).pad(122.0, 2.0, 0.0, 0.0);
    let bmp_drag = frame_on_bg(stack([drag_cluster, floating]), 20.0);
    assert!(bmp_drag.w > 0 && bmp_drag.h > 0);

    // 3. Menu app có hai cửa sổ trong đó một cái treo ("Không trả lời" màu WARN).
    let mut app_menu = app(&ink);
    app_menu.config.apps.pinned = Some(vec!["vscode".into()]);
    app_menu.config.apps.icons.insert("vscode".into(), "color.png".into());
    let entry = app_menu.apps.iter_mut().find(|a| a.id == "vscode").unwrap();
    entry.windows = vec![
        AppWindow {
            id: 101,
            title: "pilune, crates/app/src/view/cards.rs (Visual Studio Code)".into(),
            monitor: 0,
            minimized: false,
            active: true,
            attention: false,
            used: 2,
        },
        AppWindow {
            id: 102,
            title: "Bản dựng rất dài đang đứng hình không nhận tín hiệu từ Windows".into(),
            monitor: 0,
            minimized: false,
            active: false,
            attention: false,
            used: 1,
        },
    ];
    app_menu.menu_hung = vec![102];
    let bmp_menu = frame_on_bg(view::menu(&Cx::new(&app_menu, 0, &ink), &Menu::App("vscode".into())), 24.0);
    assert!(bmp_menu.w > 0 && bmp_menu.h > 0);

    // 4. Hàng app nhiều app có nút "…" (và app tràn có attention nên nút "…" màu hổ phách).
    let mut app_more = app(&ink);
    let sample_icons: Vec<_> = app_more.apps.iter().filter_map(|a| a.icon.clone()).collect();
    app_more.config.apps.pinned = Some(vec!["a0".into(), "a1".into(), "a2".into()]);
    app_more.apps = (0..18)
        .map(|i| AppEntry {
            id: format!("a{i}"),
            name: format!("App {i}"),
            icon: Some(sample_icons[i % sample_icons.len()].clone()),
            windows: vec![AppWindow {
                id: i as isize + 1,
                title: format!("Cửa sổ {i}"),
                monitor: 0,
                minimized: false,
                active: i == 0,
                attention: i == 17,
                used: 0,
            }],
        })
        .collect();
    let cx_more = Cx { apps_cap: Some(12), ..Cx::new(&app_more, 0, &ink) };
    let bmp_more = frame_on_bg(view::cluster(&cx_more, view::Cluster::Apps), 20.0);
    assert!(bmp_more.w > 0 && bmp_more.h > 0);

    // 5. Trang Cài đặt -> Ứng dụng có app đang ẩn và app đã đổi icon.
    let mut app_set = app(&ink);
    app_set.config.apps.hidden = vec!["vscode".into()];
    app_set.config.apps.icons.insert("t3".into(), "icon123.png".into());
    let set_node = view::settings::settings(&Cx::new(&app_set, 0, &ink), &Settings { tab: SetTab::Apps, ..Settings::default() });
    let set_laid = layout(&ink, &set_node, view::settings::SIZE.0, view::settings::SIZE.1);
    let bmp_set = paint(&ink, &set_node, &set_laid, 1.5);
    assert!(bmp_set.w > 0 && bmp_set.h > 0);

    if let Ok(dir) = std::env::var("PILUNE_OUT") {
        let dir = std::path::Path::new(&dir);
        save_png(&bmp_amber, &dir.join("app-row-amber.png")).unwrap();
        save_png(&bmp_drag, &dir.join("app-row-dragging.png")).unwrap();
        save_png(&bmp_menu, &dir.join("menu-app-treo.png")).unwrap();
        save_png(&bmp_more, &dir.join("app-row-add.png")).unwrap();
        save_png(&bmp_set, &dir.join("settings-apps.png")).unwrap();
    }
}

#[test]
fn tray_dark_monochrome_icons_adapt_on_card_and_bar_with_hover_and_border() {
    use std::sync::Arc;
    use pilune::frames;
    use pilune_core::color::{Color, WHITE};
    use pilune_core::data::{Pic, TrayIcon};
    use pilune_core::msg::Place;
    use pilune_ui::RectF;
    use pilune_ui::node::{Key, Shape};

    let ink = Ink::new().unwrap();
    let mut app = app(&ink);

    let make = |f: &dyn Fn(u32, u32) -> [u8; 4]| -> Pic {
        let mut px = Vec::with_capacity(20 * 20 * 4);
        for y in 0..20 {
            for x in 0..20 {
                px.extend_from_slice(&f(x, y));
            }
        }
        Pic(Arc::new(Bitmap { w: 20, h: 20, px }))
    };
    let dark_stroke = make(&|x, y| {
        if (8..12).contains(&x) && (3..17).contains(&y) { [8, 8, 8, 255] } else { [0, 0, 0, 0] }
    });
    let mega_like = make(&|x, y| {
        let dx = x as f32 - 9.5;
        let dy = y as f32 - 9.5;
        if dx * dx + dy * dy > 8.5 * 8.5 {
            return [0, 0, 0, 0];
        }
        let in_m = ((6..=7).contains(&x) || (12..=13).contains(&x)) && (6..=13).contains(&y);
        if in_m { [64, 64, 64, 255] } else { [8, 8, 8, 255] }
    });
    let colorful = make(&|x, y| {
        if (3..17).contains(&x) && (3..17).contains(&y) { [240, 120, 30, 255] } else { [0, 0, 0, 0] }
    });

    app.tray_hidden = vec![
        TrayIcon { id: 101, key: "dropbox.exe:1".into(), app: "Dropbox".into(), tip: "Dropbox".into(), icon: Some(dark_stroke.clone()), can_kill: true },
        TrayIcon { id: 102, key: "megasync.exe:1".into(), app: "MEGA".into(), tip: "MEGA".into(), icon: Some(mega_like.clone()), can_kill: true },
        TrayIcon { id: 103, key: "icloud.exe:1".into(), app: "iCloud".into(), tip: "iCloud".into(), icon: Some(colorful.clone()), can_kill: true },
    ];
    app.tray_pinned = vec![
        TrayIcon { id: 201, key: "claude.exe:1".into(), app: "Claude".into(), tip: "Claude".into(), icon: Some(dark_stroke.clone()), can_kill: true },
        TrayIcon { id: 202, key: "icloud.exe:2".into(), app: "iCloud".into(), tip: "iCloud".into(), icon: Some(colorful.clone()), can_kill: true },
    ];

    fn pic_for_key(n: &Node<Action>, key: Key) -> Option<Pic> {
        if n.key == Some(key) {
            return first_pic(n);
        }
        if let Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) = &n.kind {
            for kid in k {
                if let Some(p) = pic_for_key(kid, key) {
                    return Some(p);
                }
            }
        }
        None
    }
    fn first_pic(n: &Node<Action>) -> Option<Pic> {
        if let Kind::Pic(p) = &n.kind {
            return Some(p.clone());
        }
        if let Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) = &n.kind {
            for kid in k {
                if let Some(p) = first_pic(kid) {
                    return Some(p);
                }
            }
        }
        None
    }
    fn has_key(n: &Node<Action>, key: Key) -> bool {
        if n.key == Some(key) {
            return true;
        }
        if let Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) = &n.kind {
            return k.iter().any(|kid| has_key(kid, key));
        }
        false
    }
    fn cell_has_edge(n: &Node<Action>, key: Key) -> bool {
        fn any_edge(n: &Node<Action>) -> bool {
            if matches!(n.kind, Kind::Shape(Shape::Edge { .. })) {
                return true;
            }
            if let Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) = &n.kind {
                return k.iter().any(any_edge);
            }
            false
        }
        if n.key == Some(key) {
            return any_edge(n);
        }
        if let Kind::Row(k) | Kind::Col(k) | Kind::Stack(k) = &n.kind {
            return k.iter().any(|kid| cell_has_edge(kid, key));
        }
        false
    }

    // 1. Trên nền tối mặc định: icon tối trong cả bảng khay ẩn lẫn thanh đều sáng lên; icon màu giữ nguyên.
    let card_node = view::card(&Cx::new(&app, 0, &ink), &Card::Tray);
    let dropbox_pic = pic_for_key(&card_node, view::tray_key(101)).expect("phải có ảnh Dropbox");
    let mega_pic = pic_for_key(&card_node, view::tray_key(102)).expect("phải có ảnh MEGA");
    let icloud_pic = pic_for_key(&card_node, view::tray_key(103)).expect("phải có ảnh iCloud");
    assert_ne!(dropbox_pic, dark_stroke);
    assert_ne!(mega_pic, mega_like);
    assert_eq!(icloud_pic, colorful);

    // Lần dựng tiếp theo tái dùng đúng cùng con trỏ Arc đã cache.
    let card_node2 = view::card(&Cx::new(&app, 0, &ink), &Card::Tray);
    assert_eq!(pic_for_key(&card_node2, view::tray_key(101)), Some(dropbox_pic.clone()));

    let status_node = view::cluster(&Cx::new(&app, 0, &ink), view::Cluster::Status);
    let claude_bar_pic = pic_for_key(&status_node, view::tray_key(201)).expect("phải có ảnh Claude ghim");
    let icloud_bar_pic = pic_for_key(&status_node, view::tray_key(202)).expect("phải có ảnh iCloud ghim");
    assert_eq!(claude_bar_pic, dropbox_pic, "cùng đường xử lý và cache cho bảng khay lẫn thanh");
    assert_eq!(icloud_bar_pic, colorful);

    // 2. Ô đang rê chuột có vòng viền sáng nhẹ, ô không rê chuột không có.
    app.tray_over = Some(102);
    let hovered_card = view::card(&Cx::new(&app, 0, &ink), &Card::Tray);
    assert!(cell_has_edge(&hovered_card, view::tray_key(102)));
    assert!(!cell_has_edge(&hovered_card, view::tray_key(101)));
    app.tray_over = None;

    // 3. Khung thẻ khay có viền tách nền tinh tế khi `thin_border = false`, và không vẽ chồng khi `thin_border = true`.
    let anchor = RectF { x: 1700.0, y: 10.0, w: 28.0, h: 34.0 };
    let pop_default = frames::pop(&Cx::new(&app, 0, &ink), &Place::Card(Card::Tray), 1920.0, anchor).unwrap();
    assert!(has_key(&pop_default.content, Key::of("tray-border")));

    app.themes[0].surface.thin_border = true;
    let pop_thin = frames::pop(&Cx::new(&app, 0, &ink), &Place::Card(Card::Tray), 1920.0, anchor).unwrap();
    assert!(!has_key(&pop_thin.content, Key::of("tray-border")));
    app.themes[0].surface.thin_border = false;

    // 4. Khi nền đích là nền sáng: icon đen không bị đảo thành trắng.
    app.themes[0].top = Color::rgb(0xf2f2f2);
    app.themes[0].deep = Color::rgb(0xe8e8e8);
    app.themes[0].surface.bottom = WHITE;
    let light_card = view::card(&Cx::new(&app, 0, &ink), &Card::Tray);
    let light_status = view::cluster(&Cx::new(&app, 0, &ink), view::Cluster::Status);
    assert_eq!(pic_for_key(&light_card, view::tray_key(101)), Some(dark_stroke.clone()));
    assert_eq!(pic_for_key(&light_card, view::tray_key(102)), Some(mega_like));
    assert_eq!(pic_for_key(&light_status, view::tray_key(201)), Some(dark_stroke));
}
