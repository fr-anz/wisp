//! `wisp gnome install` and `wisp gnome uninstall`: the Wisp Shell extension, toolkit
//! accessibility and an F8 shortcut for `wisp stop`.
use anyhow::{Context, Result, bail, ensure};
use std::path::PathBuf;
use std::process::Command;

const UUID: &str = "wisp@fr-anz.github.io";
const FILES: [(&str, &str); 2] = [
    (
        "extension.js",
        include_str!("../../../gnome/wisp@fr-anz.github.io/extension.js"),
    ),
    (
        "metadata.json",
        include_str!("../../../gnome/wisp@fr-anz.github.io/metadata.json"),
    ),
];
const SHELL: &str = "org.gnome.shell";
const INTERFACE: &str = "org.gnome.desktop.interface";
const MEDIA_KEYS: &str = "org.gnome.settings-daemon.plugins.media-keys";
const SHORTCUT: &str =
    "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/wisp-stop/";
const RELOGIN: &str = "GNOME on Wayland loads a new extension only at login. Log out and back in once, then run wisp doctor.";

pub fn is_gnome() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| desktop.contains("GNOME"))
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    ensure!(
        output.status.success(),
        "{program} {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn get(schema: &str, key: &str) -> Result<String> {
    run("gsettings", &["get", schema, key])
}

fn set(schema: &str, key: &str, value: &str) -> Result<()> {
    run("gsettings", &["set", schema, key, value]).map(drop)
}

fn binding_schema(path: &str) -> String {
    format!("{MEDIA_KEYS}.custom-keybinding:{path}")
}

fn extension_dir() -> Result<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .map(|base| base.join("gnome-shell/extensions").join(UUID))
        .context("Set HOME or XDG_DATA_HOME")
}

/// Parses one GVariant string literal, as printed by `gsettings get`, from the front of `text`.
fn parse_string(text: &str) -> Result<(String, &str)> {
    let mut chars = text.char_indices();
    let Some((_, quote @ ('\'' | '"'))) = chars.next() else {
        bail!("expected a quoted string in {text:?}");
    };
    let mut value = String::new();
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => value.push(chars.next().context("unfinished escape")?.1),
            c if c == quote => return Ok((value, &text[at + 1..])),
            c => value.push(c),
        }
    }
    bail!("unterminated string in {text:?}")
}

fn parse_str(text: &str) -> Result<String> {
    let (value, rest) = parse_string(text.trim())?;
    ensure!(rest.trim().is_empty(), "unexpected {rest:?}");
    Ok(value)
}

/// Parses a GVariant string array, as printed by `gsettings get`.
fn parse_strv(text: &str) -> Result<Vec<String>> {
    let text = text.trim();
    let body = text
        .strip_prefix("@as ")
        .unwrap_or(text)
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .with_context(|| format!("expected a string list, got {text:?}"))?;
    let mut items = Vec::new();
    let mut rest = body.trim_start();
    while !rest.is_empty() {
        let (item, tail) = parse_string(rest)?;
        items.push(item);
        let tail = tail.trim_start();
        rest = match tail.strip_prefix(',') {
            Some(tail) => tail.trim_start(),
            None if tail.is_empty() => tail,
            None => bail!("expected a comma in {text:?}"),
        };
    }
    Ok(items)
}

fn format_str(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

fn format_strv(items: &[String]) -> String {
    let items = items
        .iter()
        .map(|item| format_str(item))
        .collect::<Vec<_>>();
    format!("[{}]", items.join(", "))
}

/// The list with `item` appended, or None when it is already there.
fn added(items: &[String], item: &str) -> Option<Vec<String>> {
    (!items.iter().any(|i| i == item)).then(|| [items, &[item.to_owned()]].concat())
}

/// The list without `item`, or None when it is absent.
fn removed(items: &[String], item: &str) -> Option<Vec<String>> {
    items
        .iter()
        .any(|i| i == item)
        .then(|| items.iter().filter(|i| *i != item).cloned().collect())
}

/// Applies `edit` to a string-list setting. Returns whether it changed.
fn edit_list(
    schema: &str,
    key: &str,
    item: &str,
    edit: fn(&[String], &str) -> Option<Vec<String>>,
) -> Result<bool> {
    let Some(list) = edit(&parse_strv(&get(schema, key)?)?, item) else {
        return Ok(false);
    };
    set(schema, key, &format_strv(&list))?;
    Ok(true)
}

/// `wisp stop` for this executable, as a command line GNOME can parse.
fn stop_command(exe: &str) -> String {
    if exe
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"/._-+".contains(&b))
    {
        format!("{exe} stop")
    } else {
        format!("'{}' stop", exe.replace('\'', r"'\''"))
    }
}

pub fn install() -> Result<String> {
    let mut report = Vec::new();
    let dir = extension_dir()?;
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let mut fresh = false;
    for (name, text) in FILES {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
            std::fs::write(&path, text)
                .with_context(|| format!("cannot write {}", path.display()))?;
            fresh = true;
        }
    }
    if fresh {
        report.push(format!("Installed the Wisp extension in {}", dir.display()));
    }
    if edit_list(SHELL, "enabled-extensions", UUID, added)? {
        fresh = true;
        report.push("Enabled the Wisp extension".into());
    }
    if edit_list(SHELL, "disabled-extensions", UUID, removed)? {
        fresh = true;
        report.push("Removed the Wisp extension from the disabled list".into());
    }
    if get(INTERFACE, "toolkit-accessibility")? != "true" {
        set(INTERFACE, "toolkit-accessibility", "true")?;
        report.push(
            "Turned on toolkit accessibility, so browsers show password fields to Wisp's safety check".into(),
        );
    }
    let exe = std::env::current_exe().context("cannot find the wisp executable")?;
    let command = stop_command(&exe.to_string_lossy());
    report.push(shortcut(&command)?);
    if fresh {
        report.push(RELOGIN.into());
    } else if report.len() == 1 {
        report.insert(0, "The Wisp extension is installed and enabled".into());
    }
    Ok(report.join("\n"))
}

fn shortcut(command: &str) -> Result<String> {
    let paths = parse_strv(&get(MEDIA_KEYS, "custom-keybindings")?)?;
    for path in paths.iter().filter(|path| *path != SHORTCUT) {
        let schema = binding_schema(path);
        if parse_str(&get(&schema, "binding")?)?.eq_ignore_ascii_case("F8") {
            let name = parse_str(&get(&schema, "name")?)?;
            return Ok(format!(
                "F8 already runs the custom shortcut “{name}”, so Wisp left your shortcuts alone. To stop Wisp from the keyboard, add a shortcut for `{command}` in Settings › Keyboard › Custom Shortcuts."
            ));
        }
    }
    let schema = binding_schema(SHORTCUT);
    let mut changed = false;
    for (key, value) in [
        ("name", "Wisp stop"),
        ("command", command),
        ("binding", "F8"),
    ] {
        let value = format_str(value);
        if get(&schema, key)? != value {
            set(&schema, key, &value)?;
            changed = true;
        }
    }
    changed |= edit_list(MEDIA_KEYS, "custom-keybindings", SHORTCUT, added)?;
    Ok(if changed {
        format!("Added the custom shortcut F8 → {command}")
    } else {
        format!("F8 already runs {command}")
    })
}

pub fn uninstall() -> Result<String> {
    let mut report = Vec::new();
    let dir = extension_dir()?;
    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .with_context(|| format!("cannot remove {}", dir.display()))?;
        report.push(format!("Removed {}", dir.display()));
    }
    if edit_list(SHELL, "enabled-extensions", UUID, removed)? {
        report.push("Disabled the Wisp extension".into());
    }
    if edit_list(MEDIA_KEYS, "custom-keybindings", SHORTCUT, removed)? {
        let schema = binding_schema(SHORTCUT);
        for key in ["name", "command", "binding"] {
            run("gsettings", &["reset", &schema, key])?;
        }
        report.push("Removed the F8 shortcut for wisp stop".into());
    }
    if report.is_empty() {
        report.push("The Wisp extension and its shortcut were not installed".into());
    }
    Ok(report.join("\n"))
}

// gdbus prints the single JSON string as a GVariant tuple. Never include
// the snapshot (which contains window titles) in diagnostic errors.
fn snapshot_pinning(reply: &str) -> Result<Option<bool>> {
    let tuple = reply.trim().strip_prefix('(').context("missing tuple")?;
    let (json, rest) = parse_string(tuple)?;
    ensure!(rest.trim() == ",)", "invalid tuple");
    let snapshot: serde_json::Value = serde_json::from_str(&json)?;
    ensure!(snapshot["version"] == 1, "unsupported snapshot version");
    snapshot
        .get("hud_pinning")
        .map(|value| value.as_bool().context("invalid HUD capability"))
        .transpose()
}

pub fn doctor() -> [String; 3] {
    let (extension, pinning) = match run(
        "gdbus",
        &[
            "call",
            "--session",
            "--timeout",
            "2",
            "--dest",
            "org.gnome.Shell",
            "--object-path",
            "/dev/wisp/Shell",
            "--method",
            "dev.wisp.Shell.Snapshot",
        ],
    ) {
        Ok(reply) => {
            let status = match snapshot_pinning(&reply) {
                Ok(Some(true)) => "supported",
                Ok(Some(false)) => "unavailable (Mutter 48 lacks public window type changes)",
                Ok(None) => {
                    "unknown (legacy extension). Run wisp gnome install, then log out and back in."
                }
                Err(_) => "unknown (invalid extension reply)",
            };
            ("GNOME Shell extension: answering".into(), status)
        }
        Err(error) => (
            format!(
                "GNOME Shell extension: not answering ({error}). Run wisp gnome install, then log out and back in."
            ),
            "unknown (extension unavailable)",
        ),
    };
    let accessibility = match get(INTERFACE, "toolkit-accessibility") {
        Ok(value) if value == "true" => "Toolkit accessibility: on".into(),
        Ok(_) => "Toolkit accessibility: off. Browsers hide password fields from Wisp's safety check. Run wisp gnome install.".into(),
        Err(error) => format!("Toolkit accessibility: unknown ({error})"),
    };
    [
        extension,
        format!("GNOME HUD pinning: {pinning}"),
        accessibility,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn reads_gdbus_snapshot_capability() {
        for supported in [true, false] {
            let json = serde_json::json!({"version": 1, "hud_pinning": supported,
                "windows": [{"title": "It's \"quoted\""}]});
            let reply = format!("({},)\n", format_str(&json.to_string()));
            assert_eq!(snapshot_pinning(&reply).unwrap(), Some(supported));
        }
        assert_eq!(snapshot_pinning(r#"('{"version":1}',)"#).unwrap(), None);
        for bad in [
            r#"('{"version":2,"hud_pinning":true}',)"#,
            r#"('{"version":1,"hud_pinning":"true"}',)"#,
            r#"('{"version":1}', 'extra')"#,
            "('invalid',)",
        ] {
            assert!(snapshot_pinning(bad).is_err());
        }
    }

    #[test]
    fn reads_gsettings_lists() {
        assert_eq!(parse_strv("@as []").unwrap(), Vec::<String>::new());
        assert_eq!(parse_strv("[]\n").unwrap(), Vec::<String>::new());
        assert_eq!(
            parse_strv(r#"['a@b.org', "it's", 'back\\slash', 'q\'uote']"#).unwrap(),
            strings(&["a@b.org", "it's", r"back\slash", "q'uote"])
        );
        for bad in ["", "['a'", "['a' 'b']", "[a]", "['a',]x", "['unterminated]"] {
            assert!(parse_strv(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_str("'F8'\n").unwrap(), "F8");
        assert!(parse_str("'F8' x").is_err());
    }

    #[test]
    fn written_lists_read_back_unchanged() {
        let items = strings(&["plain", "it's", r"a\b", "/org/x/custom0/"]);
        assert_eq!(parse_strv(&format_strv(&items)).unwrap(), items);
        assert_eq!(parse_strv(&format_strv(&[])).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn adding_keeps_other_entries_and_is_idempotent() {
        let before = strings(&["dash-to-dock@micxgx.gmail.com", "other@x"]);
        let after = added(&before, UUID).unwrap();
        assert_eq!(
            after,
            strings(&["dash-to-dock@micxgx.gmail.com", "other@x", UUID])
        );
        assert_eq!(added(&after, UUID), None);
        assert_eq!(added(&[], SHORTCUT).unwrap(), strings(&[SHORTCUT]));
    }

    #[test]
    fn removing_keeps_other_entries() {
        let before = strings(&["/custom0/", SHORTCUT, "/custom1/"]);
        let after = removed(&before, SHORTCUT).unwrap();
        assert_eq!(after, strings(&["/custom0/", "/custom1/"]));
        assert_eq!(removed(&after, SHORTCUT), None);
    }

    #[test]
    fn stop_command_survives_shell_parsing() {
        assert_eq!(stop_command("/usr/bin/wisp"), "/usr/bin/wisp stop");
        assert_eq!(
            stop_command("/home/me/My Code/it's/wisp"),
            r"'/home/me/My Code/it'\''s/wisp' stop"
        );
    }
}
