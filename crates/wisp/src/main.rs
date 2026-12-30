mod gnome;
mod install;
mod models;
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use std::io::{self, Write};
use std::time::Duration;
use tokio::net::UnixStream;
use wisp_protocol::{
    Command, Reply, Request, RequestOwnership, SpeechMode, VERSION, check_peer, mascot_color,
    read_with_timeout, request_sync, socket_path, status_sync, write,
};

const HELP: &str = "Wisp · local control

  wisp [--smoke-test]      Open settings on Wayland or run the headless UI check
  wisp daemon
  wisp install --user       Install desktop files, user service and matching compositor bridge
  wisp uninstall --user     Remove unchanged files installed by Wisp
  wisp hud [--software] [--smoke-test]
  wisp [--detached] [--delay 1..5] GOAL
  wisp login [--consent] | logout
  wisp app [--smoke-test]   Open Wisp (aliases: setup, settings, onboarding)
  wisp model [SLUG]
  wisp effort [default|low|medium|high|max|xhigh]
  wisp reload-provider
  wisp watch-control [--json]
  wisp ptt      Tap to record, tap again to send. Stop discards.
  wisp talk     Hands-free command, auto-stop on silence
  wisp live [--duplex|--local]  Continuous hands-free conversation (auto-duplex when live.toml exists)
  wisp reset
  wisp listen
  wisp release
  wisp mic [SOURCE|default]
  wisp watch-mic
  wisp stt [auto|parakeet|whisper]
  wisp models install-parakeet [DIRECTORY] | verify-parakeet
  wisp doctor [--json]
  wisp gnome install | uninstall   Set up Wisp on GNOME
  wisp color [RRGGBB|default]
  wisp models install [DIRECTORY] | verify
  wisp speech off | contextual | always
  wisp status
  wisp stop

Goals share full desktop images with the configured model and execute actions immediately.
Use --detached before a goal or voice command to keep it running after disconnect.
ptt, listen and release are detached by default. Use wisp stop to cancel.";
fn parse(args: &[String]) -> Result<Command> {
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    Ok(match words.as_slice() {
        ["stt"] => Command::Stt { backend: None },
        ["stt", backend] => Command::Stt {
            backend: Some(backend.parse()?),
        },
        ["watch-control", "--json"] => Command::WatchControlJson { after_seq: None },
        ["watch-control"] => Command::WatchControl { after: None },
        ["login"] | ["login", "--consent"] => Command::Login {
            consent: words.len() == 2,
        },
        ["logout"] => Command::Logout,
        ["reload-provider"] => Command::ReloadProvider,
        ["effort"] => Command::Effort { effort: None },
        ["effort", value] => {
            wisp_protocol::validate_effort(value)?;
            Command::Effort {
                effort: Some(value.to_string()),
            }
        }
        ["model"] => Command::Model { slug: None },
        ["model", slug] => Command::Model {
            slug: Some(slug.to_string()),
        },
        ["ptt"] => Command::Ptt,
        ["talk" | "live"] => Command::Talk,
        ["live", "--duplex"] => Command::LiveDuplex,
        ["live", "--local"] => Command::Talk,
        ["reset"] => Command::Reset,
        ["mic"] => Command::AudioSource { source: None },
        ["mic", source] => Command::AudioSource {
            source: Some(source.to_string()),
        },
        ["watch-mic"] => Command::Mic { after: None },
        ["speech", mode] => Command::Speech {
            mode: match *mode {
                "off" => SpeechMode::Off,
                "contextual" => SpeechMode::Contextual,
                "always" => SpeechMode::Always,
                _ => bail!("Choose off, contextual or always"),
            },
        },
        ["status"] => Command::Status,
        ["stop"] => Command::Stop,
        ["listen"] => Command::Listen,
        ["release"] => Command::Release,
        [
            "app" | "setup" | "settings" | "onboarding" | "effort" | "reload-provider" | "ptt"
            | "hud" | "talk" | "live" | "login" | "logout" | "model" | "models" | "status"
            | "doctor" | "speech" | "stt" | "watch-control" | "watch-mic" | "mic" | "stop"
            | "listen" | "release" | "reset" | "help" | "daemon" | "color" | "install"
            | "uninstall",
            ..,
        ] => bail!("{HELP}"),
        [_, ..]
            if words
                .iter()
                .all(|word| !word.starts_with('-') && !word.trim().is_empty()) =>
        {
            Command::Drive {
                goal: words.join(" "),
            }
        }
        _ => bail!("{HELP}"),
    })
}
fn print_line(message: &str) -> Result<()> {
    match writeln!(io::stdout().lock(), "{message}") {
        Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.into()),
        _ => Ok(()),
    }
}

fn app_args(words: &[&str]) -> bool {
    matches!(
        words,
        ["--smoke-test"]
            | ["app" | "setup" | "settings" | "onboarding"]
            | ["app" | "setup" | "settings" | "onboarding", "--smoke-test"]
    )
}

#[derive(Debug, PartialEq)]
enum Entry {
    Help,
    App(bool),
    Daemon,
    Install,
    Uninstall,
    Cli,
}

fn entry(program: &str, words: &[&str], wayland: bool) -> Result<Entry> {
    if matches!(words.first(), Some(&("-h" | "--help"))) {
        return Ok(Entry::Help);
    }
    match (program, words) {
        ("wispd", []) | (_, ["daemon"]) => Ok(Entry::Daemon),
        ("wisp-app" | "wisp-setup", []) => Ok(Entry::App(false)),
        (_, args) if app_args(args) => Ok(Entry::App(args.last() == Some(&"--smoke-test"))),
        ("wispd" | "wisp-app" | "wisp-setup", _) => bail!("{HELP}"),
        (_, ["install", "--user"]) => Ok(Entry::Install),
        (_, ["uninstall", "--user"]) => Ok(Entry::Uninstall),
        (_, ["install" | "uninstall", ..]) => bail!("{HELP}"),
        (_, []) if wayland => Ok(Entry::App(false)),
        (_, []) => Ok(Entry::Help),
        _ => Ok(Entry::Cli),
    }
}

async fn check_helper(mut helper: tokio::process::Command, timeout: Duration) -> Result<()> {
    helper
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let status = tokio::time::timeout(timeout, helper.status())
        .await
        .context("helper timed out")?
        .context("cannot start helper")?;
    ensure!(status.success(), "helper failed with {status}");
    Ok(())
}

async fn check_atspi() -> Result<()> {
    let mut worker = tokio::process::Command::new(std::env::current_exe()?);
    worker.args(["--internal-atspi-worker", "--doctor"]);
    check_helper(worker, Duration::from_millis(1500)).await
}

fn hud_options(flags: &[&str]) -> Result<wisp_ui::HudOptions> {
    let mut options = wisp_ui::HudOptions::default();
    for flag in flags {
        match *flag {
            "--software" if !options.software => options.software = true,
            "--smoke-test" if !options.smoke_test => options.smoke_test = true,
            _ => bail!("{HELP}"),
        }
    }
    Ok(options)
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    if wispd::capture_worker_args(&words)? {
        return wispd::start_capture_worker();
    }
    if let Some((dir, lib)) = wispd::stt_worker_args(&words)? {
        return wispd::run_stt_worker(dir, lib);
    }
    if let Some(doctor) = wispd::atspi_worker_args(&words)? {
        return wispd::start_atspi_worker(doctor);
    }
    let exe = std::env::args_os().next().unwrap_or_default();
    let program = std::path::Path::new(&exe)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    match entry(program, &words, wayland)? {
        Entry::Help => return print_line(HELP),
        Entry::App(smoke) => return wisp_ui::run_app(smoke),
        Entry::Install => return install::install(),
        Entry::Uninstall => return install::uninstall(),
        Entry::Cli => {}
        Entry::Daemon => {
            return tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()?
                .block_on(wispd::run_daemon());
        }
    }
    match words.as_slice() {
        ["stop"] => {
            return print_line(&request_sync(
                Command::Stop,
                0,
                RequestOwnership::Connection,
            )?);
        }
        ["hud", flags @ ..] => {
            let options = hud_options(flags)?;
            return tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(wisp_ui::run_hud(options));
        }
        ["daemon", ..] => bail!("{HELP}"),
        ["models", "verify"] => return print_line(&models::run(false, None)?),
        ["models", "install"] => return print_line(&models::run(true, None)?),
        ["models", "install", dir] => {
            return print_line(&models::run(true, Some(std::path::Path::new(dir)))?);
        }
        ["models", "install-parakeet", source @ ..] if source.len() <= 1 => {
            return print_line(&models::parakeet(
                true,
                source.first().map(std::path::Path::new),
            )?);
        }
        ["models", "verify-parakeet"] => return print_line(&models::parakeet(false, None)?),
        ["gnome", "install"] => return print_line(&gnome::install()?),
        ["gnome", "uninstall"] => return print_line(&gnome::uninstall()?),
        ["color"] => return print_line(&mascot_color(&config_dir()?, None)?),
        ["color", value] => return print_line(&mascot_color(&config_dir()?, Some(value))?),
        _ => (),
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(dispatch(&args))
}

async fn doctor(json_output: bool) -> Result<()> {
    let mut lines = vec!["Desktop and voice setup".to_owned()];
    let atspi = check_atspi().await;
    let atspi_summary = match &atspi {
        Ok(()) => "AT-SPI password-field check (native Rust): working".to_owned(),
        Err(error) => format!(
            "AT-SPI password-field check (native Rust): failed ({error}). Ensure at-spi2-core is running on your desktop accessibility bus."
        ),
    };
    lines.push(atspi_summary.clone());
    let backend = wispd::probe_backend();
    let availability = |available| {
        if available {
            "available"
        } else {
            "unavailable"
        }
    };
    lines.push(format!(
        "Audio backend (native PipeWire / PulseAudio fallback): {} / {}",
        availability(backend.pipewire_library),
        availability(backend.pulseaudio_fallback)
    ));
    let gnome = if gnome::is_gnome() {
        let [extension, hud, accessibility] = gnome::doctor().await;
        lines.extend([extension.clone(), hud.clone(), accessibility.clone()]);
        lines.push(format!(
            "Screen capture (native PipeWire dlopen): {}",
            availability(backend.pipewire_library)
        ));
        Some(json!({
            "extension": extension,
            "hud": hud,
            "accessibility": accessibility,
            "pipewire_library": backend.pipewire_library,
            "capture_error": (!backend.pipewire_library).then_some("libpipewire-0.3.so.0 unavailable"),
        }))
    } else {
        None
    };
    let mut tools = serde_json::Map::new();
    lines.push("Mascot HUD: built-in (wisp hud)".into());
    for name in ["curl", "sha256sum", "whisper-cli"] {
        use std::os::unix::fs::PermissionsExt;
        let found = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|p| {
            p.join(name)
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        });
        lines.push(format!(
            "{name}: {}",
            if found { "found" } else { "missing" }
        ));
        tools.insert(name.into(), json!(found));
    }
    let whisper = models::run(false, None);
    let parakeet = models::parakeet(false, None);
    let model_status = |result: &Result<String>| {
        json!({
            "ok": result.is_ok(),
            "summary": result.as_ref().ok(),
            "error": result.as_ref().err().map(ToString::to_string),
        })
    };
    let models = json!({
        "whisper": model_status(&whisper),
        "parakeet": model_status(&parakeet),
    });
    lines
        .push(whisper.unwrap_or_else(|e| format!("Managed models: {e}. Try wisp models install.")));
    lines.push(
        parakeet.unwrap_or_else(|e| format!("Parakeet: {e}. Try wisp models install-parakeet.")),
    );
    if json_output {
        let daemon = status_sync();
        return print_line(
            &json!({
                "atspi":{"ok":atspi.is_ok(),"summary":atspi_summary,"error":atspi.err().map(|e|e.to_string())},
                "audio":{"pipewire_library":backend.pipewire_library,"pulseaudio_fallback":backend.pulseaudio_fallback},
                "mascot_hud":"built-in (wisp hud)", "gnome":gnome, "tools":tools, "models":models,
                "daemon_online":daemon.is_ok(), "daemon":daemon.as_ref().ok(),
                "daemon_error":daemon.as_ref().err().map(|e|format!("{e:#}")),
            })
            .to_string(),
        );
    }
    print_line(&lines.join("\n"))?;
    print_line(&request(Command::Status, 0, RequestOwnership::Connection).await?)
}

fn parse_request(args: &[String]) -> Result<(Command, u8, RequestOwnership, &[String])> {
    let mut rest = args;
    let mut delay_secs = 0;
    let mut detached = false;
    loop {
        match rest {
            [flag, tail @ ..] if flag == "--detached" && !detached => {
                detached = true;
                rest = tail;
            }
            [flag, seconds, tail @ ..] if flag == "--delay" && delay_secs == 0 => {
                delay_secs = seconds.parse().context("Expected seconds from 1 to 5")?;
                ensure!(
                    (1..=5).contains(&delay_secs),
                    "Delay must be 1 to 5 seconds"
                );
                rest = tail;
            }
            _ => break,
        }
    }
    if let [tail @ .., flag] = rest
        && flag == "--detached"
        && !detached
    {
        detached = true;
        rest = tail;
    }
    let command = parse(rest)?;
    ensure!(
        delay_secs == 0 || matches!(command, Command::Drive { .. }),
        "Use --delay with a desktop goal"
    );
    let ownership = if detached {
        ensure!(
            matches!(
                command,
                Command::Drive { .. }
                    | Command::Talk
                    | Command::LiveDuplex
                    | Command::Ptt
                    | Command::Listen
                    | Command::Release
            ),
            "{HELP}"
        );
        RequestOwnership::Detached
    } else {
        command.default_ownership()
    };
    Ok((command, delay_secs, ownership, rest))
}

async fn dispatch(args: &[String]) -> Result<()> {
    if args[0] == "doctor" {
        return match &args[1..] {
            [] => doctor(false).await,
            [flag] if flag == "--json" => doctor(true).await,
            _ => bail!("{HELP}"),
        };
    }
    let (command, delay_secs, ownership, rest) = parse_request(args)?;
    if delay_secs > 0 {
        eprintln!("Switch to the target window within {delay_secs} seconds.");
    }
    if ownership == RequestOwnership::Detached && rest[0] == "live" {
        eprintln!("Detached Live work can continue after Ctrl-C. Run wisp stop to cancel.");
    }
    if let Command::LiveDuplex = command {
        let command = match std::env::var_os(wisp_protocol::LIVE_CONFIRMATION_ENV) {
            Some(origin) => Command::LiveDuplexAt {
                origin: origin
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("Invalid Live origin"))?,
            },
            None => Command::LiveDuplex,
        };
        return tokio::select! {
            result = request(command, 0, ownership) => print_line(&result?),
            result = tokio::signal::ctrl_c() => Ok(result?),
        };
    }
    if let Command::Talk = command
        && rest[0] == "live"
    {
        if rest.len() == 1 && has_live_config() {
            eprintln!("Live duplex active (live.toml). Run wisp stop to end.");
            return tokio::select! {
                result = request(Command::LiveDuplex, 0, ownership) => print_line(&result?),
                result = tokio::signal::ctrl_c() => Ok(result?),
            };
        }
        return tokio::select! {
            result=live(ownership)=>result,
            result=tokio::signal::ctrl_c()=>Ok(result?),
        };
    }
    if let Command::WatchControlJson { mut after_seq } = command {
        loop {
            let message = request(Command::WatchControlJson { after_seq }, 0, ownership).await?;
            let state: wisp_protocol::ControlState = serde_json::from_str(&message)?;
            if after_seq != Some(state.seq) {
                writeln!(io::stdout().lock(), "{message}")?;
                after_seq = Some(state.seq);
            }
        }
    }
    if matches!(command, Command::Mic { .. } | Command::WatchControl { .. }) {
        let mut after = None;
        loop {
            let watch = if matches!(command, Command::Mic { .. }) {
                Command::Mic { after }
            } else {
                Command::WatchControl { after }
            };
            let message = request(watch, 0, ownership).await?;
            let active = message == "on";
            if after != Some(active) {
                writeln!(io::stdout().lock(), "{message}")?;
                after = Some(active);
            }
        }
    }
    print_line(&request(command, delay_secs, ownership).await?)
}

fn config_dir() -> Result<std::path::PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))
        .map(|base| base.join("wisp"))
        .context("Set HOME or XDG_CONFIG_HOME")
}

fn has_live_config() -> bool {
    config_dir().is_ok_and(|dir| dir.join("live.toml").is_file())
}

#[derive(Debug, PartialEq)]
enum LiveTurn {
    Reply(String),
    TaskError(String),
    Silence,
    Stop,
}

fn live_turn(result: Result<String>) -> Result<LiveTurn> {
    match result {
        Ok(message) if message.ends_with("\nCancelled") => {
            print_line(&message)?;
            Ok(LiveTurn::Stop)
        }
        Ok(message) => Ok(LiveTurn::Reply(message)),
        Err(error) => {
            let message = error.to_string();
            // Engine::spoken adds the heard transcript as context only around drive().
            // Capture, transcription and IPC failures must not start a retry loop.
            match message.as_str() {
                "Cancelled" => Ok(LiveTurn::Stop),
                "No speech detected" => Ok(LiveTurn::Silence),
                s if s.starts_with("Heard: ") => Ok(LiveTurn::TaskError(message)),
                _ => Err(error),
            }
        }
    }
}

async fn live(ownership: RequestOwnership) -> Result<()> {
    let token = request(Command::LiveToken, 0, ownership).await?.parse()?;
    eprintln!("Listening live. Say \"stop\" or run wisp stop to end.");
    loop {
        match live_turn(request(Command::LiveTurn { token }, 0, ownership).await)? {
            LiveTurn::Reply(message) => print_line(&message)?,
            LiveTurn::TaskError(message) => eprintln!("Error: {message}"),
            LiveTurn::Silence => continue,
            LiveTurn::Stop => return Ok(()),
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

async fn request(command: Command, delay_secs: u8, ownership: RequestOwnership) -> Result<String> {
    let mut stream = UnixStream::connect(socket_path()?)
        .await
        .context("Cannot reach wispd. Start it in the same user session.")?;
    check_peer(&stream)?;
    if matches!(command, Command::Login { .. }) {
        eprintln!(
            "Continue with ChatGPT in your browser. Tokens stay in this daemon session. Run wisp stop to cancel."
        );
    }
    let wait = command.timeout() + std::time::Duration::from_secs(2);
    let req = Request::with_ownership(command, delay_secs, ownership);
    write(&mut stream, &req).await?;
    let reply: Reply = read_with_timeout(&mut stream, wait).await?;
    ensure!(
        reply.version == VERSION && reply.id == req.id,
        "Unexpected daemon response"
    );
    ensure!(reply.ok, "{}", reply.message);
    Ok(reply.message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_install_commands_are_local_and_require_exact_arguments() {
        for (verb, expected) in [("install", Entry::Install), ("uninstall", Entry::Uninstall)] {
            assert_eq!(entry("wisp", &[verb, "--user"], true).unwrap(), expected);
            for args in [
                vec![verb],
                vec![verb, "foo"],
                vec![verb, "--system"],
                vec![verb, "--user", "extra"],
            ] {
                assert!(entry("wisp", &args, false).is_err());
                assert!(parse(&args.into_iter().map(String::from).collect::<Vec<_>>()).is_err());
            }
            assert!(parse_request(&["--detached".into(), verb.into(), "foo".into()]).is_err());
        }
    }

    #[test]
    fn internal_worker_flags_are_exclusive() {
        let capture = "--internal-capture-worker";
        assert!(wispd::capture_worker_args(&[capture]).unwrap());
        assert!(!wispd::capture_worker_args(&["doctor"]).unwrap());
        for extra in ["foo", "--doctor", "--detached"] {
            assert!(wispd::capture_worker_args(&[capture, extra]).is_err());
            assert!(parse_request(&[capture.into(), extra.into()]).is_err());
        }
        let stt = "--internal-stt-worker";
        assert_eq!(
            wispd::stt_worker_args(&[stt, "models", "/lib/ort"]).unwrap(),
            Some((
                std::path::Path::new("models"),
                std::path::Path::new("/lib/ort")
            ))
        );
        assert_eq!(wispd::stt_worker_args(&["daemon"]).unwrap(), None);
        for words in [
            &[stt][..],
            &[stt, "models"],
            &[stt, "", "lib"],
            &[stt, "models", "lib", "extra"],
        ] {
            assert!(wispd::stt_worker_args(words).is_err());
            assert!(
                parse_request(&words.iter().copied().map(String::from).collect::<Vec<_>>())
                    .is_err()
            );
        }
        let worker = "--internal-atspi-worker";
        assert_eq!(wispd::atspi_worker_args(&[worker]).unwrap(), Some(false));
        assert_eq!(
            wispd::atspi_worker_args(&[worker, "--doctor"]).unwrap(),
            Some(true)
        );
        assert_eq!(wispd::atspi_worker_args(&["doctor"]).unwrap(), None);
        for words in [
            &[worker, "extra"][..],
            &[worker, "--bad"],
            &[worker, "--doctor", "--detached"],
        ] {
            assert!(wispd::atspi_worker_args(words).is_err());
            assert!(
                parse_request(&words.iter().copied().map(String::from).collect::<Vec<_>>())
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn doctor_checks_helper_exit_and_deadline() {
        let timeout = Duration::from_millis(1500);
        check_helper(tokio::process::Command::new("/bin/true"), timeout)
            .await
            .unwrap();
        assert!(
            check_helper(tokio::process::Command::new("/bin/false"), timeout)
                .await
                .is_err()
        );
        let mut slow = tokio::process::Command::new("/bin/sleep");
        slow.arg("10");
        assert_eq!(
            check_helper(slow, Duration::from_millis(20))
                .await
                .unwrap_err()
                .to_string(),
            "helper timed out"
        );
    }

    #[test]
    fn live_continues_after_task_errors_and_silence() {
        let failure = "Heard: open calendar: window not found";
        assert_eq!(
            live_turn(Err(anyhow::anyhow!(failure))).unwrap(),
            LiveTurn::TaskError(failure.into())
        );
        assert_eq!(
            live_turn(Err(anyhow::anyhow!("No speech detected"))).unwrap(),
            LiveTurn::Silence
        );
        assert_eq!(
            live_turn(Ok("Heard: hello\nHi".into())).unwrap(),
            LiveTurn::Reply("Heard: hello\nHi".into())
        );
    }

    #[test]
    fn live_stops_on_cancellation_or_spoken_stop() {
        assert_eq!(
            live_turn(Err(anyhow::anyhow!("Cancelled"))).unwrap(),
            LiveTurn::Stop
        );
        assert_eq!(
            live_turn(Ok("Heard: stop\nCancelled".into())).unwrap(),
            LiveTurn::Stop
        );
    }

    #[test]
    fn live_propagates_capture_and_connection_failures() {
        for failure in [
            "No microphone available",
            "Cannot reach wispd. Start it in the same user session.",
            "Unexpected daemon response",
            "Transcription timed out",
        ] {
            assert_eq!(
                live_turn(Err(anyhow::anyhow!(failure)))
                    .unwrap_err()
                    .to_string(),
                failure
            );
        }
    }

    #[test]
    fn hud_flags_are_independent_and_exclusive() {
        for flags in [
            vec![],
            vec!["--software"],
            vec!["--smoke-test"],
            vec!["--software", "--smoke-test"],
            vec!["--smoke-test", "--software"],
        ] {
            let opts = hud_options(&flags).unwrap();
            assert_eq!(opts.software, flags.contains(&"--software"));
            assert_eq!(opts.smoke_test, flags.contains(&"--smoke-test"));
        }
        for flags in [
            vec!["foo"],
            vec!["--software", "--software"],
            vec!["--smoke-test", "extra"],
        ] {
            assert!(hud_options(&flags).is_err());
        }
    }

    #[test]
    fn desktop_and_compatibility_entry_points() -> Result<()> {
        assert_eq!(entry("wisp", &[], false)?, Entry::Help);
        assert_eq!(entry("wisp", &[], true)?, Entry::App(false));
        assert_eq!(entry("wispd", &[], true)?, Entry::Daemon);
        assert_eq!(entry("wisp", &["daemon"], false)?, Entry::Daemon);
        for name in ["wisp-setup", "wisp-app", "wisp"] {
            for flag in ["-h", "--help"] {
                assert_eq!(entry(name, &[flag], true)?, Entry::Help);
            }
            assert_eq!(entry(name, &["--smoke-test"], false)?, Entry::App(true));
            if name != "wisp" {
                assert_eq!(entry(name, &[], false)?, Entry::App(false));
                assert!(entry(name, &["oops"], true).is_err());
            }
        }
        for alias in ["app", "setup", "settings", "onboarding"] {
            assert_eq!(entry("wisp", &[alias], false)?, Entry::App(false));
            assert_eq!(
                entry("wisp", &[alias, "--smoke-test"], false)?,
                Entry::App(true)
            );
        }
        Ok(())
    }

    #[test]
    fn app_and_provider_commands() {
        assert!(app_args(&["--smoke-test"]));
        for alias in ["app", "setup", "settings", "onboarding"] {
            assert!(app_args(&[alias]));
            assert!(app_args(&[alias, "--smoke-test"]));
            assert!(!app_args(&[alias, "oops"]));
            assert!(parse(&[alias.into(), "oops".into()]).is_err());
        }
        assert!(matches!(
            parse(&["reload-provider".into()]),
            Ok(Command::ReloadProvider)
        ));
        assert!(matches!(
            parse(&["effort".into()]),
            Ok(Command::Effort { effort: None })
        ));
        for value in ["default", "low", "medium", "high", "max", "xhigh"] {
            assert!(
                matches!(parse(&["effort".into(),value.into()]),Ok(Command::Effort{effort:Some(e)}) if e==value)
            );
        }
        assert!(parse(&["effort".into(), "bad".into()]).is_err());
    }
    #[test]
    fn microphone_commands() {
        for name in [None, Some("clear_voice_laptop"), Some("default")] {
            let mut args = vec!["mic".to_string()];
            args.extend(name.map(str::to_owned));
            assert!(
                matches!(parse(&args).unwrap(), Command::AudioSource { source } if source.as_deref() == name)
            );
        }
    }

    #[test]
    fn former_commands_can_start_unquoted_goals() {
        for expected in [
            "choose the first result",
            "assist with editing",
            "mode settings",
            "allow notifications",
            "deny access",
            "revoke access",
            "correct the spelling",
            "permissions for this file",
            "ask for feedback",
            "screen sharing settings",
            "gnome settings please",
            "gnome install the update",
        ] {
            let args = expected
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>();
            assert!(
                matches!(parse(&args), Ok(Command::Drive { goal }) if goal == expected),
                "{expected}"
            );
        }
    }

    #[test]
    fn mascot_color_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("wisp");
        assert_eq!(mascot_color(&config, None).unwrap(), "#6ce5b5");
        for (input, saved) in [
            ("FF8A3D", "#ff8a3d"),
            ("#112233", "#112233"),
            ("default", "#6ce5b5"),
        ] {
            assert_eq!(mascot_color(&config, Some(input)).unwrap(), saved);
            assert_eq!(mascot_color(&config, None).unwrap(), saved);
        }
        for bad in ["red", "#fff", "12345g", "ééé"] {
            assert!(mascot_color(&config, Some(bad)).is_err());
        }
        assert_eq!(mascot_color(&config, None).unwrap(), "#6ce5b5");
    }

    #[test]
    fn daemon_and_invalid_options_never_become_goals() {
        for args in [
            "daemon",
            "daemon extra",
            "--detached daemon",
            "--delay 1 daemon extra",
            "--detached stop",
            "doctor --bad",
            "hud foo",
            "hud --bad",
            "--detached",
            "--detached --detached talk",
        ] {
            let args = args
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>();
            assert!(parse_request(&args).is_err());
        }
    }

    #[test]
    fn ownership_and_delay() {
        for (args, expected, seconds) in [
            ("ptt", RequestOwnership::Detached, 0),
            ("listen", RequestOwnership::Detached, 0),
            ("release", RequestOwnership::Detached, 0),
            ("open files", RequestOwnership::Connection, 0),
            ("talk", RequestOwnership::Connection, 0),
            ("live", RequestOwnership::Connection, 0),
            ("watch-control", RequestOwnership::Connection, 0),
            ("stop", RequestOwnership::Connection, 0),
            (
                "--detached --delay 2 open files",
                RequestOwnership::Detached,
                2,
            ),
            (
                "--delay 3 --detached open files",
                RequestOwnership::Detached,
                3,
            ),
            ("live --duplex --detached", RequestOwnership::Detached, 0),
            ("--detached talk", RequestOwnership::Detached, 0),
        ] {
            let args = args
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>();
            let (_, delay, ownership, _) = parse_request(&args).unwrap();
            assert_eq!((ownership, delay), (expected, seconds));
        }
    }

    #[test]
    fn stop_with_extra_arguments_shows_help() {
        let error = parse(&["stop".into(), "now".into()]).unwrap_err();
        assert_eq!(error.to_string(), HELP);
    }

    #[test]
    fn direct_and_voice() {
        for args in [vec!["open firefox"], vec!["open", "firefox"]] {
            assert!(
                matches!(parse(&args.into_iter().map(String::from).collect::<Vec<_>>()),Ok(Command::Drive{goal}) if goal=="open firefox")
            );
        }
        assert!(matches!(parse(&["ptt".into()]), Ok(Command::Ptt)));
        assert!(matches!(parse(&["talk".into()]), Ok(Command::Talk)));
        assert!(matches!(
            parse(&["live".into(), "--duplex".into()]),
            Ok(Command::LiveDuplex)
        ));
        assert!(matches!(
            parse(&["live".into(), "--local".into()]),
            Ok(Command::Talk)
        ));
        for args in [["talk", "--mode"], ["assist", "--drive"], ["--foo", "bar"]] {
            assert!(parse(&args.map(String::from)).is_err());
        }
    }
    #[test]
    fn parse_stt() {
        assert!(matches!(
            parse(&["stt".into()]).unwrap(),
            Command::Stt { backend: None }
        ));
        for name in ["auto", "whisper", "parakeet"] {
            let cmd = parse(&["stt".into(), name.into()]).unwrap();
            let bytes = serde_json::to_vec(&cmd).unwrap();
            assert!(
                matches!(serde_json::from_slice(&bytes).unwrap(), Command::Stt{backend:Some(b)} if b.to_string()==name)
            );
        }
        assert!(parse(&["stt".into(), "invalid".into()]).is_err());
    }
}
