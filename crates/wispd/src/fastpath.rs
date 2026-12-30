//! Pure intent resolution. The driver still owns permission and live focus checks.
use crate::{linux, provider::safe};
use reqwest::Url;

#[derive(Clone, Debug, Default)]
pub struct WindowInfo {
    pub id: u64,
    pub app_id: String,
    pub title: String,
    pub is_focused: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ControlInfo {
    pub name: String,
    pub role: String,
    #[allow(dead_code)]
    pub focused: bool,
    pub center: Option<[u32; 2]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FastAction {
    Launch(String),
    Focus(u64),
    Workspace(u8),
    Key(String),
    Text(String),
    Submit(String),
    Click(u32, u32),
    DoubleClick(u32, u32),
    RightClick(u32, u32),
    Scroll(u32, u32, i32),
}

impl FastAction {
    pub fn to_command(&self) -> String {
        match self {
            Self::Launch(app) => format!("launch {app}"),
            Self::Focus(id) => format!("focus {id}"),
            Self::Workspace(n) => format!("workspace {n}"),
            Self::Key(k) => format!("key {k}"),
            Self::Text(t) => format!("type {t}"),
            Self::Submit(t) => format!("submit {t}"),
            Self::Click(x, y) => format!("click {x} {y}"),
            Self::DoubleClick(x, y) => format!("double {x} {y}"),
            Self::RightClick(x, y) => format!("right {x} {y}"),
            Self::Scroll(x, y, n) => format!("scroll {x} {y} {n}"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct FastPlan {
    pub actions: Vec<FastAction>,
    pub summary: String,
}

pub(crate) fn blocked(s: &str) -> bool {
    let compact = s.to_ascii_lowercase().replace([' ', '.', '-', '_'], "");
    [
        "bitwarden",
        "keepass",
        "1password",
        "onepassword",
        "passwordsafe",
        "seahorse",
        "gnomeworldsecrets",
        "lastpass",
        "dashlane",
        "protonpass",
        "passwordmanager",
        "enpass",
    ]
    .iter()
    .any(|name| compact.contains(name))
        || compact == "secrets"
}

pub(crate) fn valid_app(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        && !blocked(s)
}

fn matches_app(id: &str, app: &str) -> bool {
    let id = id.strip_suffix(".desktop").unwrap_or(id);
    let aliases: &[&str] = match app {
        "chrome" => &["google-chrome", "com.google.Chrome", "google-chrome-stable"],
        "chromium" => &["org.chromium.Chromium"],
        "terminal" => &[
            "foot",
            "kitty",
            "Alacritty",
            "org.gnome.Ptyxis",
            "org.gnome.Terminal",
            "org.gnome.Console",
            "org.kde.konsole",
            "com.mitchellh.ghostty",
            "org.wezfurlong.wezterm",
        ],
        _ => linux::application(app).unwrap_or_default(),
    };
    id.eq_ignore_ascii_case(app) || aliases.iter().any(|a| id.eq_ignore_ascii_case(a))
}

fn browser(id: &str) -> bool {
    [
        "firefox",
        "zen",
        "brave",
        "chrome",
        "chromium",
        "vivaldi",
        "microsoft-edge",
        "librewolf",
    ]
    .iter()
    .any(|name| matches_app(id, name))
}

// Keep the user's path and query spelling. Reject URL parser repairs, credentials,
// arbitrary schemes and single-label input that an omnibox might search instead.
fn address(raw: &str) -> Option<String> {
    if raw.contains(char::is_whitespace) || raw.contains(['\\', '`', '|', ';', '$', '<', '>']) {
        return None;
    }
    let url = if raw.to_ascii_lowercase().starts_with("https://")
        || raw.to_ascii_lowercase().starts_with("http://")
    {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    let authority = url.split_once("://")?.1.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains(['@', '%', ':']) {
        return None;
    }
    let parsed = Url::parse(&url).ok()?;
    let host = parsed.domain()?;
    if !host.contains('.')
        || host.len() > 253
        || !host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return None;
    }
    safe(&url, 512).then_some(url)
}

fn shortcut(s: &str) -> Option<&'static str> {
    Some(match s {
        "new tab" => "Ctrl+t",
        "close tab" => "Ctrl+w",
        "reopen tab" => "Ctrl+Shift+t",
        "reload" | "refresh" => "Ctrl+r",
        "go back" => "Alt+Left",
        "go forward" => "Alt+Right",
        "copy" => "Ctrl+c",
        "paste" => "Ctrl+v",
        "undo" => "Ctrl+z",
        "redo" => "Ctrl+Shift+z",
        "save" => "Ctrl+s",
        "select all" => "Ctrl+a",
        "press enter" | "hit enter" => "Return",
        "press escape" | "hit escape" => "Escape",
        "next tab" => "Ctrl+Tab",
        "previous tab" => "Ctrl+Shift+Tab",
        "page down" => "Page_Down",
        "page up" => "Page_Up",
        _ => return None,
    })
}

fn label_chars(s: &str) -> impl Iterator<Item = char> + Clone {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
}

fn click_target(target: &str, controls: &[ControlInfo]) -> Option<[u32; 2]> {
    let target = label_chars(target);
    target.clone().next()?;
    let mut found = None;
    for control in controls {
        let Some([x @ 0..=999, y @ 0..=999]) = control.center else {
            continue;
        };
        let name = label_chars(&control.name);
        if name.clone().next().is_none() {
            continue;
        }
        // Only case and whitespace may differ; the role is the only allowed suffix.
        if name.clone().eq(target.clone())
            || name
                .clone()
                .chain(label_chars(&control.role))
                .eq(target.clone())
            || (control.role.eq_ignore_ascii_case("push button")
                && name.chain("button".chars()).eq(target.clone()))
        {
            if found.is_some() {
                return None;
            }
            found = Some([x, y]);
        }
    }
    found
}

/// Windows must belong to the current workspace. Never queue input behind a launch.
/// `desktop_id` checks exact installed IDs, not app aliases or display names.
pub fn resolve(
    goal: &str,
    windows: &[WindowInfo],
    controls: &[ControlInfo],
    desktop_id: &impl Fn(&str) -> bool,
) -> Option<FastPlan> {
    use FastAction::*;
    if !safe(goal, 1024) || blocked(goal) {
        return None;
    }
    let goal = goal.trim();
    let lower = goal.to_ascii_lowercase();
    let focused = windows.iter().find(|w| w.is_focused);
    if focused.is_some_and(|w| blocked(&w.app_id) || blocked(&w.title)) {
        return None;
    }
    let plan = |actions, summary: &str| {
        Some(FastPlan {
            actions,
            summary: summary.into(),
        })
    };
    let key = |k: &str| Key(k.into());
    let after = |prefix: &str| {
        lower
            .starts_with(prefix)
            .then(|| goal[prefix.len()..].trim())
    };
    for prefix in ["workspace ", "switch to workspace ", "go to workspace "] {
        if let Some(n) = after(prefix) {
            let n = n.parse::<u8>().ok()?;
            return (1..=99).contains(&n).then(|| FastPlan {
                actions: vec![Workspace(n)],
                summary: format!("Workspace {n}"),
            });
        }
    }
    if let Some(k) = shortcut(&lower) {
        if lower == "reopen tab" && !browser(&focused?.app_id) {
            return None;
        }
        return plan(vec![key(k)], &lower);
    }
    match lower.as_str() {
        "scroll down" => return plan(vec![Scroll(500, 500, 4)], &lower),
        "scroll up" => return plan(vec![Scroll(500, 500, -4)], &lower),
        _ => {}
    }
    if let Some(text) = after("type ") {
        focused?;
        let suffix = " and press enter";
        let submit = lower.ends_with(suffix);
        let text = if submit {
            text.get(..text.len().checked_sub(suffix.len())?)?
                .trim_end()
        } else {
            text
        };
        if !safe(text, 512) {
            return None;
        }
        return plan(
            vec![if submit {
                Submit(text.into())
            } else {
                Text(text.into())
            }],
            "Type text",
        );
    }
    if let Some(q) = after("find ") {
        if !browser(&focused?.app_id) || !safe(q, 512) {
            return None;
        }
        return plan(vec![key("Ctrl+f"), Submit(q.into())], "Find in page");
    }
    for prefix in ["double click ", "right click ", "click ", "press ", "tap "] {
        if let Some(target) = after(prefix) {
            let [x, y] = click_target(target, controls)?;
            return plan(
                vec![match prefix {
                    "double click " => DoubleClick(x, y),
                    "right click " => RightClick(x, y),
                    _ => Click(x, y),
                }],
                "Click control",
            );
        }
    }
    if let Some(q) = after("search for ").or_else(|| after("search ")) {
        if !browser(&focused?.app_id)
            || !safe(q, 512)
            || q.contains([':', '\\', '`', '|', ';', '$', '<', '>'])
        {
            return None;
        }
        return plan(vec![key("Ctrl+l"), Submit(q.into())], "Search browser");
    }
    if let Some((app, tail)) = lower.split_once(" and ") {
        let request = app
            .strip_prefix("open ")
            .or_else(|| app.strip_prefix("launch "))?;
        let w = focused?;
        let rest = &goal[app.len() + 5..];
        if !browser(&w.app_id)
            || !matches_app(&w.app_id, request)
            || !tail.starts_with("go to ") && !tail.starts_with("search ")
        {
            return None;
        }
        let navigation = resolve(rest, windows, controls, desktop_id)?;
        if navigation.actions.first() != Some(&key("Ctrl+l")) {
            return None;
        }
        return Some(navigation);
    }
    let desktop_app = after("open ").filter(|app| valid_app(app) && desktop_id(app));
    if let Some(raw) = after("go to ").or_else(|| after("open "))
        && (lower.starts_with("go to ") || raw.contains(['.', ':', '/']))
        && desktop_app.is_none()
    {
        if !browser(&focused?.app_id) {
            return None;
        }
        return plan(
            vec![key("Ctrl+l"), Submit(address(raw)?)],
            "Navigate browser",
        );
    }
    let app = ["open ", "launch ", "switch to ", "focus "]
        .into_iter()
        .find_map(after)?;
    let app = if let Some(id) = desktop_app {
        id.strip_suffix(".desktop").unwrap_or(id).to_owned()
    } else {
        match app.to_ascii_lowercase().as_str() {
            "zen browser" => "zen".to_owned(),
            "file manager" => "files".to_owned(),
            "google chrome" => "chrome".to_owned(),
            other => other.to_owned(),
        }
    };
    if !valid_app(&app) {
        return None;
    }
    let mut matches = windows.iter().filter(|w| matches_app(&w.app_id, &app));
    let actions = if let Some(w) = focused
        .filter(|w| matches_app(&w.app_id, &app))
        .or_else(|| matches.next())
    {
        if blocked(&w.app_id) || blocked(&w.title) || (!w.is_focused && matches.next().is_some()) {
            return None;
        }
        if w.is_focused {
            vec![]
        } else {
            vec![Focus(w.id)]
        }
    } else {
        vec![Launch(app.clone())]
    };
    plan(actions, &format!("Open {app}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(app: &str, focused: bool) -> WindowInfo {
        WindowInfo {
            id: 42,
            app_id: app.into(),
            is_focused: focused,
            ..Default::default()
        }
    }
    fn commands(goal: &str, windows: &[WindowInfo], controls: &[ControlInfo]) -> Vec<String> {
        let plan = resolve(goal, windows, controls, &|_| false)
            .unwrap_or_else(|| panic!("unresolved {goal}"));
        assert!(!plan.summary.is_empty());
        plan.actions.iter().map(FastAction::to_command).collect()
    }

    #[test]
    fn apps_and_aliases() {
        for (goal, app, id) in [
            ("Open Firefox", "firefox", "org.mozilla.Firefox"),
            ("launch calculator", "calculator", "org.gnome.Calculator"),
            ("switch to spotify", "spotify", "com.spotify.Client"),
            ("focus zen", "zen", "app.zen_browser.zen"),
            ("open Google Chrome", "chrome", "google-chrome-stable"),
            ("open file manager", "files", "thunar"),
        ] {
            assert_eq!(commands(goal, &[], &[]), [format!("launch {app}")]);
            assert_eq!(commands(goal, &[window(id, false)], &[]), ["focus 42"]);
        }
        let mut w = window("editor", false);
        w.title = "Firefox".into();
        assert_eq!(commands("open firefox", &[w], &[]), ["launch firefox"]);
        assert!(
            resolve(
                "focus zen",
                &[window("zen", false), window("zen-browser", false)],
                &[],
                &|_| false
            )
            .is_none()
        );
    }

    #[test]
    fn blocked_apps_and_invalid_goals() {
        for app in [
            "Bitwarden",
            "com.bitwarden.desktop",
            "KeePassXC",
            "org.keepassxc.keepassxc",
            "1Password",
            "com.1password.1password",
            "org.gnome.PasswordSafe",
            "seahorse",
            "org.gnome.Seahorse",
            "org.gnome.World.Secrets",
            "LastPass",
        ] {
            let windows = [window(app, true)];
            assert!(resolve(&format!("launch {app}"), &[], &[], &|_| false).is_none());
            assert!(resolve(&format!("focus {app}"), &windows, &[], &|_| false).is_none());
            assert!(resolve("paste", &windows, &[], &|_| false).is_none());
        }
        for goal in [
            "",
            "workspace 0",
            "workspace 100",
            "go to workspace foo",
            "open -flag",
            "open app;cmd",
            "open firefox && run",
            "launch foo\n",
            "something else",
        ] {
            assert!(resolve(goal, &[], &[], &|_| false).is_none(), "{goal}");
        }
    }

    #[test]
    fn shortcuts_and_workspace() {
        for (goal, expected) in [
            ("workspace 2", "workspace 2"),
            ("switch to workspace 3", "workspace 3"),
            ("go to workspace 1", "workspace 1"),
            ("workspace 99", "workspace 99"),
            ("new tab", "key Ctrl+t"),
            ("close tab", "key Ctrl+w"),
            ("refresh", "key Ctrl+r"),
            ("reload", "key Ctrl+r"),
            ("go back", "key Alt+Left"),
            ("go forward", "key Alt+Right"),
            ("copy", "key Ctrl+c"),
            ("paste", "key Ctrl+v"),
            ("undo", "key Ctrl+z"),
            ("redo", "key Ctrl+Shift+z"),
            ("save", "key Ctrl+s"),
            ("select all", "key Ctrl+a"),
            ("press enter", "key Return"),
            ("hit escape", "key Escape"),
            ("next tab", "key Ctrl+Tab"),
            ("previous tab", "key Ctrl+Shift+Tab"),
            ("scroll down", "scroll 500 500 4"),
            ("scroll up", "scroll 500 500 -4"),
            ("page down", "key Page_Down"),
            ("page up", "key Page_Up"),
        ] {
            assert_eq!(commands(goal, &[], &[]), [expected]);
        }
    }

    #[test]
    fn find_and_reopen_require_a_focused_browser() {
        for app in [
            "org.mozilla.Firefox",
            "app.zen_browser.zen",
            "google-chrome-stable",
            "org.chromium.Chromium",
        ] {
            let windows = [window(app, true)];
            assert_eq!(
                commands("find Café", &windows, &[]),
                ["key Ctrl+f", "submit Café"]
            );
            assert_eq!(commands("reopen tab", &windows, &[]), ["key Ctrl+Shift+t"]);
        }
        for windows in [
            vec![],
            vec![window("kitty", true)],
            vec![window("Code", true)],
            vec![window("firefox", false)],
            vec![window("firefox", false), window("kitty", true)],
        ] {
            for goal in ["find quarterly report", "reopen tab"] {
                assert!(resolve(goal, &windows, &[], &|_| false).is_none(), "{goal}");
            }
        }
    }

    #[test]
    fn already_focused_apps_are_satisfied() {
        let windows = [window("org.mozilla.Firefox", true)];
        assert!(commands("open firefox", &windows, &[]).is_empty());
        assert_eq!(
            commands("open firefox and search for cats", &windows, &[]),
            ["key Ctrl+l", "submit cats"]
        );
    }

    #[test]
    fn installed_desktop_ids_take_precedence_over_implicit_urls() {
        let windows = [window("firefox", true)];
        let installed =
            |id: &str| id.strip_suffix(".desktop").unwrap_or(id) == "org.gnome.Calculator";
        for goal in [
            "open org.gnome.Calculator",
            "open org.gnome.Calculator.desktop",
        ] {
            let plan = resolve(goal, &windows, &[], &installed).unwrap();
            assert_eq!(
                plan.actions,
                [FastAction::Launch("org.gnome.Calculator".into())]
            );
        }
        for (goal, url) in [
            ("go to org.gnome.Calculator", "https://org.gnome.Calculator"),
            (
                "open https://org.gnome.Calculator",
                "https://org.gnome.Calculator",
            ),
            (
                "open http://org.gnome.Calculator",
                "http://org.gnome.Calculator",
            ),
        ] {
            let plan = resolve(goal, &windows, &[], &installed).unwrap();
            assert_eq!(
                plan.actions,
                [
                    FastAction::Key("Ctrl+l".into()),
                    FastAction::Submit(url.into())
                ]
            );
        }
        assert_eq!(
            commands("open org.gnome.Calculator", &windows, &[]),
            ["key Ctrl+l", "submit https://org.gnome.Calculator"]
        );
    }

    #[test]
    fn typing_requires_focus_and_preserves_text() {
        let windows = [window("editor", true)];
        assert_eq!(
            commands("TYPE Hello  世界", &windows, &[]),
            ["type Hello  世界"]
        );
        assert_eq!(
            commands("type Hello and Press Enter", &windows, &[]),
            ["submit Hello"]
        );
        assert!(resolve("type Hello", &[window("editor", false)], &[], &|_| false).is_none());
        for goal in [
            "type a\nb",
            "type x\u{202e}",
            "type and press enter",
            &format!("type {}", "a".repeat(513)),
        ] {
            assert!(resolve(goal, &windows, &[], &|_| false).is_none());
        }
    }

    #[test]
    fn navigation_only_in_the_focused_browser() {
        let windows = [window("org.mozilla.firefox", true)];
        for (goal, expected) in [
            ("go to youtube.com", "submit https://youtube.com"),
            ("open github.com", "submit https://github.com"),
            (
                "open https://github.com/Rust-Lang",
                "submit https://github.com/Rust-Lang",
            ),
            ("search for Blue sky", "submit Blue sky"),
            ("search kittens", "submit kittens"),
        ] {
            assert_eq!(commands(goal, &windows, &[]), ["key Ctrl+l", expected]);
            assert!(resolve(goal, &[window("editor", true)], &[], &|_| false).is_none());
        }
        let goal = "open firefox and go to youtube.com";
        assert_eq!(
            commands(goal, &windows, &[]),
            ["key Ctrl+l", "submit https://youtube.com"]
        );
        assert!(resolve(goal, &[], &[], &|_| false).is_none());
        assert!(
            resolve(
                goal,
                &[window("firefox", false), window("chrome", true)],
                &[],
                &|_| false
            )
            .is_none()
        );
        for goal in [
            "go to javascript:alert(1)",
            "open file:///etc/passwd",
            "open shell:foo",
            "go to https:///abc.com",
            "go to user@site.com",
            "go to bad..com",
            "go to x.com;echo",
            "go to x.com/$(cmd)",
            "open firefox and go to workspace 3",
            "search javascript:alert(1)",
        ] {
            assert!(resolve(goal, &windows, &[], &|_| false).is_none(), "{goal}");
        }
    }

    fn control(name: &str, x: u32) -> ControlInfo {
        ControlInfo {
            name: name.into(),
            center: Some([x, 300]),
            ..Default::default()
        }
    }

    #[test]
    fn click_verbs_and_exact_names() {
        let button = ControlInfo {
            role: "push button".into(),
            ..control("Save", 53)
        };
        assert_eq!(
            commands("click Save button", &[], &[button]),
            ["click 53 300"]
        );
        let controls = [
            control("Open settings", 10),
            control("Settings menu", 20),
            control("SETTINGS", 500),
        ];
        for (verb, cmd) in [
            ("click", "click"),
            ("tap", "click"),
            ("press", "click"),
            ("double click", "double"),
            ("right click", "right"),
        ] {
            assert_eq!(
                commands(&format!("{verb} settings"), &[], &controls),
                [format!("{cmd} 500 300")]
            );
        }
        assert!(resolve("click settings", &[], &controls[..2], &|_| false).is_none());
        assert!(resolve("click settings", &[], &controls[..1], &|_| false).is_none());
        assert_eq!(
            commands("click sign in", &[], &[control("SignIn", 25)]),
            ["click 25 300"]
        );
    }

    #[test]
    fn click_rejects_added_scope_timing_and_actions() {
        for (goal, name) in [
            ("click delete", "Delete all"),
            ("click save", "Save and close"),
            ("click send", "Send later"),
            ("click send", "Do not send"),
            ("click sign in", "SignIns"),
            ("click sign in", "Sign-in"),
        ] {
            let button = ControlInfo {
                role: "push button".into(),
                ..control(name, 42)
            };
            assert!(
                resolve(goal, &[], &[button], &|_| false).is_none(),
                "{name}"
            );
        }
        let button = ControlInfo {
            role: "push button".into(),
            ..control("Delete", 42)
        };
        assert_eq!(
            commands("click Delete button", &[], &[button]),
            ["click 42 300"]
        );
    }

    #[test]
    fn click_rejects_ambiguity_and_weak_matches() {
        for controls in [
            vec![control("Save", 1), control("SAVE", 2)],
            vec![control("Save", 1), control("S a v e", 2)],
            vec![control("Save as", 1), control("Save all", 2)],
            vec![control("AutoSave", 3)],
            vec![control("Don't Save", 4)],
            vec![control("Save", 1000)],
            vec![ControlInfo {
                center: None,
                ..control("Save", 2)
            }],
        ] {
            assert!(resolve("click save", &[], &controls, &|_| false).is_none());
        }
        assert!(resolve("tap install", &[], &[control("Uninstall", 2)], &|_| false).is_none());
        assert!(resolve("click a", &[], &[control("Add", 2)], &|_| false).is_none());
    }
}
