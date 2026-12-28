use super::*;

#[test]
fn partial_names_find_one_app_or_list_close_ones() {
    let dir = tempfile::tempdir().unwrap();
    let (user, system) = (dir.path().join("user"), dir.path().join("system"));
    let add = |base: &Path, id: &str, body: &str| {
        let apps = base.join("applications");
        std::fs::create_dir_all(&apps).unwrap();
        std::fs::write(
            apps.join(format!("{id}.desktop")),
            format!("[Desktop Entry]\n{body}\n[Desktop Action new]\nName=Secret Action\n"),
        )
        .unwrap();
    };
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
    let find = |name: &str| similar(menu_apps(&[user.clone(), system.clone()]), name);

    for name in ["gnome-terminal", "GNOME.Terminal", "ptyxis"] {
        assert_eq!(find(name).unwrap().0, "org.gnome.Ptyxis", "{name}");
    }
    let error = find("terminator").unwrap_err().to_string();
    assert!(error.contains("Terminal (org.gnome.Ptyxis)"), "{error}");
    assert!(error.contains("Alacritty (Alacritty)"), "{error}");
    assert!(!error.contains("Calculator") && !error.contains("Console"));
    // Several apps match, so none is chosen.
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
