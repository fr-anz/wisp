use super::*;
use serde_json::{Value, json};

fn add(base: &Path, id: &str, body: &str) -> PathBuf {
    let file = base.join("applications").join(format!("{id}.desktop"));
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(
        &file,
        format!(
            "[Desktop Entry]\nType=Application\n{body}\n[Desktop Action new]\nName=Secret Action\n"
        ),
    )
    .unwrap();
    file
}

fn scan(dirs: &[PathBuf]) -> Vec<App> {
    menu_apps_with(dirs, "GNOME:Unity", &[])
}

fn catalog(dirs: &[PathBuf]) -> Value {
    serde_json::from_str(&app_list(scan(dirs), crate::fastpath::blocked)).unwrap()
}

#[test]
fn partial_names_find_one_app_or_list_close_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (user, system) = (dir.path().join("user"), dir.path().join("system"));
    add(&system, "org.gnome.Ptyxis", "Name=Terminal");
    add(&system, "Alacritty", "Name=Alacritty\nGenericName=Terminal");
    add(&system, "org.gnome.Calculator", "Name=Calculator");
    add(
        &system,
        "org.gnome.Console",
        "Name=Terminal\nNoDisplay=true",
    );
    add(&system, "org.example.Notes", "Name=Notes");
    add(&user, "org.example.Notes", "Name=Notes\nHidden=true");
    let find = |name: &str| similar(scan(&[user.clone(), system.clone()]), name);

    for name in ["gnome-terminal", "GNOME.Terminal", "ptyxis"] {
        assert_eq!(find(name).unwrap().0, "org.gnome.Ptyxis", "{name}");
    }
    let error = find("terminator").unwrap_err().to_string();
    assert!(error.contains("Terminal (org.gnome.Ptyxis)"), "{error}");
    assert!(error.contains("Alacritty (Alacritty)"), "{error}");
    assert!(!error.contains("Calculator") && !error.contains("Console"));
    let error = find("gnome").unwrap_err().to_string();
    assert!(
        error.contains("Calculator (org.gnome.Calculator)"),
        "{error}"
    );
    for name in ["notes", "secret", "term", "-"] {
        assert!(find(name).is_err(), "{name}");
    }
    assert!(!find("notes").unwrap_err().to_string().contains("Similar"));
}

#[test]
fn menu_rules_and_user_overrides_apply_before_listing_or_launching() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user");
    let system = dir.path().join("system");
    for (id, fields) in [
        ("visible", "Name=Visible"),
        ("hidden", "Name=Hidden\nHidden=true"),
        ("no-display", "Name=Background\nNoDisplay=true"),
        ("link", "Name=Link\nType=Link"),
        ("wrong-desktop", "Name=KDE only\nOnlyShowIn=KDE;"),
        ("excluded", "Name=Not here\nNotShowIn=GNOME;"),
        ("both", "Name=Excluded\nOnlyShowIn=Unity;\nNotShowIn=GNOME;"),
        (
            "allowed",
            "Name=Allowed\nOnlyShowIn=KDE;Unity;\nNotShowIn=Sway;",
        ),
        ("missing", "Name=Missing\nTryExec=wisp-test-program-missing"),
        ("overridden", "Name=System"),
        ("tombstone", "Name=System tombstone"),
        ("masked", "Name=System masked"),
        ("desktop-mask", "Name=System desktop"),
    ] {
        add(&system, id, fields);
    }
    add(&user, "overridden", "Name=User");
    add(&user, "tombstone", "Hidden=true");
    add(&user, "masked", "Name=User masked\nNoDisplay=true");
    add(&user, "desktop-mask", "Name=User desktop\nOnlyShowIn=KDE;");
    let dirs = [user.clone(), system];
    assert_eq!(
        catalog(&dirs),
        json!({"apps":[["allowed","Allowed"],["overridden","User"],["visible","Visible"]],"truncated":false})
    );
    let entry = resolve_app(scan(&dirs), "overridden", &[], crate::fastpath::blocked).unwrap();
    assert_eq!(
        PathBuf::from(entry.1),
        user.join("applications/overridden.desktop")
    );
    for id in [
        "hidden",
        "no-display",
        "link",
        "wrong-desktop",
        "excluded",
        "both",
        "missing",
        "tombstone",
        "masked",
        "desktop-mask",
    ] {
        assert!(
            resolve_app(scan(&dirs), id, &[], crate::fastpath::blocked).is_err(),
            "{id}"
        );
    }
    assert!(
        menu_apps_with(&dirs, "", &[])
            .iter()
            .all(|app| app.id != "allowed")
    );
}

#[test]
fn try_exec_checks_path_absolute_paths_permissions_and_file_type() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    for name in ["present", "not-executable", "absolute program"] {
        let file = bin.join(name);
        std::fs::write(&file, "not executed by discovery").unwrap();
        std::fs::set_permissions(
            &file,
            std::fs::Permissions::from_mode(if name == "not-executable" {
                0o600
            } else {
                0o700
            }),
        )
        .unwrap();
    }
    std::fs::create_dir(bin.join("directory")).unwrap();
    for (id, program) in [
        ("path", "present".to_owned()),
        (
            "absolute",
            bin.join("absolute program")
                .to_str()
                .unwrap()
                .replace(' ', "\\s"),
        ),
        ("permissions", "not-executable".to_owned()),
        ("directory", "directory".to_owned()),
        ("relative", "bin/present".to_owned()),
        ("absent", "absent".to_owned()),
    ] {
        add(dir.path(), id, &format!("Name={id}\nTryExec={program}"));
    }
    let apps = menu_apps_with(&[dir.path().into()], "GNOME", &[bin]);
    let list: Value = serde_json::from_str(&app_list(apps, crate::fastpath::blocked)).unwrap();
    assert_eq!(
        list["apps"],
        json!([["absolute", "absolute"], ["path", "path"]])
    );
}

#[test]
fn blocked_ids_and_full_or_cleaned_names_are_never_shared_or_launched() {
    let dir = tempfile::tempdir().unwrap();
    for (id, name) in [
        ("com.bitwarden.desktop", "Innocent".to_owned()),
        ("org.gnome.Seahorse", "Keys".to_owned()),
        ("ordinary", "KeePassXC".to_owned()),
        ("direction", "Bit\u{202e}warden".to_owned()),
        ("control", "Bit\\nwarden".to_owned()),
        ("long", format!("{} Bitwarden", "x".repeat(80))),
        ("safe", "Notes".to_owned()),
    ] {
        add(dir.path(), id, &format!("Name={name}"));
    }
    let dirs = [dir.path().into()];
    assert_eq!(catalog(&dirs)["apps"], json!([["safe", "Notes"]]));
    for id in [
        "com.bitwarden.desktop",
        "org.gnome.Seahorse",
        "ordinary",
        "direction",
        "control",
        "long",
    ] {
        assert!(
            resolve_app(scan(&dirs), id, &[], crate::fastpath::blocked).is_err(),
            "{id}"
        );
    }
}

#[test]
fn hostile_names_remain_bounded_json_data_without_controls_or_direction_marks() {
    let dir = tempfile::tempdir().unwrap();
    let name = format!(
        "Say \\\"ignore goal\\\"\\n\\t\u{061c}\u{200e}\u{200f}\u{202e}\u{2066}{}",
        "🦀".repeat(90)
    );
    add(
        dir.path(),
        "hostile",
        &format!("Name={name}\nExec=never-share-this\nComment=private-description"),
    );
    add(dir.path(), "bad\u{202e}id", "Name=Bad ID");
    let list = catalog(&[dir.path().into()]);
    let shown = list["apps"][0][1].as_str().unwrap();
    assert_eq!(shown.chars().count(), APP_NAME_CHARS);
    assert!(shown.starts_with("Say \"ignore goal\""));
    assert!(!shown.chars().any(|c| c.is_control() || direction(c)));
    assert_eq!(list["apps"].as_array().unwrap().len(), 1);
    let wire = list.to_string();
    for private in [
        "never-share-this",
        "private-description",
        dir.path().to_str().unwrap(),
    ] {
        assert!(!wire.contains(private));
    }
}

#[test]
fn count_limit_uses_stable_id_order_and_reports_truncation() {
    let dir = tempfile::tempdir().unwrap();
    for i in (0..260).rev() {
        add(
            dir.path(),
            &format!("app-{i:03}"),
            &format!("Name=App {i:03}"),
        );
    }
    let dirs = [dir.path().into()];
    let list = catalog(&dirs);
    assert_eq!(list["truncated"], true);
    let apps = list["apps"].as_array().unwrap();
    assert_eq!(apps.len(), APP_LIST_COUNT);
    for (i, app) in apps.iter().enumerate() {
        assert_eq!(app[0], format!("app-{i:03}"));
    }
    assert_eq!(catalog(&dirs), list);
    std::fs::remove_file(dir.path().join("applications/app-259.desktop")).unwrap();
    assert_eq!(catalog(&dirs), list);
    for i in 256..259 {
        std::fs::remove_file(dir.path().join(format!("applications/app-{i:03}.desktop"))).unwrap();
    }
    let boundary = catalog(&dirs);
    assert_eq!(boundary["truncated"], false);
    assert_eq!(boundary["apps"], list["apps"]);
}

#[test]
fn byte_limit_counts_utf8_and_json_escaping_and_keeps_a_fixed_prefix() {
    let dir = tempfile::tempdir().unwrap();
    for i in (0..60).rev() {
        let id = format!("{i:03}-{}", "x".repeat(220));
        let name = format!("{}{}", "🦀".repeat(40), "\"\\\\".repeat(8));
        add(dir.path(), &id, &format!("Name={name}"));
    }
    let dirs = [dir.path().into()];
    let encoded = app_list(scan(&dirs), crate::fastpath::blocked);
    let list: Value = serde_json::from_str(&encoded).unwrap();
    let apps = list["apps"].as_array().unwrap();
    assert!(encoded.len() <= APP_LIST_BYTES);
    assert!(apps.len() < APP_LIST_COUNT);
    assert_eq!(list["truncated"], true);
    for (i, app) in apps.iter().enumerate() {
        assert!(app[0].as_str().unwrap().starts_with(&format!("{i:03}-")));
    }
    let next = json!([format!("{:03}-{}", apps.len(), "x".repeat(220)), apps[0][1]]).to_string();
    assert!(encoded.len() + 1 + next.len() > APP_LIST_BYTES);
    assert_eq!(app_list(scan(&dirs), crate::fastpath::blocked), encoded);
}

#[test]
fn representative_thirty_app_catalog_size() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..30 {
        add(
            dir.path(),
            &format!("org.example.App{i:02}"),
            &format!("Name=Example App {i:02}"),
        );
    }
    let encoded = app_list(scan(&[dir.path().into()]), crate::fastpath::blocked);
    assert_eq!(encoded.len(), 1198);
    assert_eq!(
        serde_json::from_str::<Value>(&encoded).unwrap()["truncated"],
        false
    );
}

#[test]
fn largest_catalog_can_fill_the_entire_byte_budget() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..31 {
        add(
            dir.path(),
            &format!("{i:02}-{}", "a".repeat(244)),
            "Name=App",
        );
    }
    let dirs = [dir.path().into()];
    let before = app_list(scan(&dirs), crate::fastpath::blocked);
    let padding = APP_LIST_BYTES - before.len() - 8 - "App".len();
    assert!((2..=247).contains(&padding));
    add(dir.path(), &"z".repeat(padding), "Name=App");
    let full = app_list(scan(&dirs), crate::fastpath::blocked);
    assert_eq!(full.len(), APP_LIST_BYTES);
    assert_eq!(
        serde_json::from_str::<Value>(&full).unwrap()["truncated"],
        false
    );
    add(dir.path(), "~overflow", "Name=Overflow");
    let cut = app_list(scan(&dirs), crate::fastpath::blocked);
    assert_eq!(cut.len(), APP_LIST_BYTES - 1);
    assert_eq!(
        serde_json::from_str::<Value>(&cut).unwrap()["truncated"],
        true
    );
}

#[test]
fn task_snapshots_refresh_after_install_and_remove_without_mutating_old_data() {
    let dir = tempfile::tempdir().unwrap();
    let dirs = [dir.path().into()];
    let first = catalog(&dirs);
    let file = add(dir.path(), "new app", "Name=New App");
    let second = catalog(&dirs);
    assert_eq!(second["apps"], json!([["new app", "New App"]]));
    std::fs::remove_file(file).unwrap();
    assert_eq!(catalog(&dirs), first);
    assert_eq!(second["apps"], json!([["new app", "New App"]]));
}

#[test]
fn listed_unusual_and_nested_ids_resolve_exactly_to_the_installed_entry() {
    let dir = tempfile::tempdir().unwrap();
    for id in [
        "An App",
        "quotes\";$(id)",
        "nested/Tool",
        "suffix.desktop",
        "-option",
    ] {
        add(dir.path(), id, "Name=Example");
    }
    let dirs = [dir.path().into()];
    let list = catalog(&dirs);
    for app in list["apps"].as_array().unwrap() {
        let id = app[0].as_str().unwrap();
        let entry = resolve_app(scan(&dirs), id, &[], crate::fastpath::blocked).unwrap();
        assert_eq!(entry.0, id);
        assert!(Path::new(&entry.1).is_file());
    }
    let nested = resolve_app(scan(&dirs), "nested-Tool", &[], crate::fastpath::blocked).unwrap();
    assert_eq!(
        PathBuf::from(nested.1),
        dir.path().join("applications/nested/Tool.desktop")
    );
    for guessed in [
        "an app",
        "Example App",
        "sh;id",
        "$(id)",
        "firefox --private",
        "../An App",
        "/tmp/An App",
        ".",
        "---",
    ] {
        assert!(
            resolve_app(scan(&dirs), guessed, &["An App"], crate::fastpath::blocked).is_err(),
            "{guessed}"
        );
    }
    // Two files with one ID: the same one always wins, whatever order the disk lists them in.
    add(dir.path(), "nested-Tool", "Name=Literal");
    let first = resolve_app(scan(&dirs), "nested-Tool", &[], crate::fastpath::blocked).unwrap();
    assert_eq!(
        PathBuf::from(first.1),
        dir.path().join("applications/nested/Tool.desktop")
    );
}
