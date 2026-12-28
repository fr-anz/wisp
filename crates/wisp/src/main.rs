mod gnome;
mod models;
use anyhow::{Context, Result, bail, ensure};
use std::io::{self, Write};
use tokio::net::UnixStream;
use uuid::Uuid;
use wisp_protocol::{
    Command, Reply, Request, SpeechMode, VERSION, check_peer, read_with_timeout, socket_path, write,
};

const HELP: &str = "Wisp · local control

  wisp [--delay 1..5] GOAL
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
  wisp doctor
  wisp gnome install | uninstall   Set up Wisp on GNOME
  wisp color [RRGGBB|default]
  wisp models install [DIRECTORY] | verify
  wisp speech off | contextual | always
  wisp status
  wisp stop

Goals share full desktop images with the configured model and execute actions immediately.
Use wisp stop to cancel.";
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
            | "talk" | "live" | "login" | "logout" | "model" | "models" | "status" | "doctor"
            | "speech" | "stt" | "watch-control" | "watch-mic" | "mic" | "stop" | "listen"
            | "release" | "reset" | "help",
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

/// Read or set the HUD mascot color. The overlay watches this file.
fn color(dir: &std::path::Path, value: Option<&str>) -> Result<String> {
    const MINT: &str = "#6ce5b5";
    fn hex(text: &str) -> Option<String> {
        let digits = text.strip_prefix('#').unwrap_or(text);
        (digits.len() == 6 && digits.bytes().all(|c| c.is_ascii_hexdigit()))
            .then(|| format!("#{}", digits.to_ascii_lowercase()))
    }
    let path = dir.join("color");
    let Some(value) = value else {
        return match wisp_protocol::read_settings(&path) {
            Ok(text) => Ok(hex(text.trim()).unwrap_or(MINT.into())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(MINT.into()),
            Err(e) => Err(e.into()),
        };
    };
    let value = if value == "default" {
        MINT.into()
    } else {
        hex(value).context("Use six hex digits, such as `wisp color ff8a3d`, or default")?
    };
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    writeln!(file, "{value}")?;
    file.persist(path)?;
    Ok(value)
}

async fn check_python(script: &str, timeout: std::time::Duration) -> Result<()> {
    let mut helper = tokio::process::Command::new("/usr/bin/python3");
    helper
        .args(["-I", "-c", script, "--doctor"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let status = tokio::time::timeout(timeout, helper.status())
        .await
        .context("helper timed out")?
        .context("cannot start /usr/bin/python3")?;
    ensure!(status.success(), "helper exited unsuccessfully");
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        print_line(HELP)?;
        return Ok(());
    }
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    if app_args(&words) {
        use std::os::unix::process::CommandExt;
        let sibling = std::env::current_exe()?.with_file_name("wisp-app");
        let program = if sibling.is_file() {
            sibling
        } else {
            "wisp-app".into()
        };
        return Err(std::process::Command::new(program)
            .args(words.last().filter(|arg| **arg == "--smoke-test"))
            .exec())
        .context("Launch Wisp. Install wisp-app or build the workspace");
    }
    match words.as_slice() {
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
        ["color"] => return print_line(&color(&config_dir()?, None)?),
        ["color", value] => return print_line(&color(&config_dir()?, Some(value))?),
        ["doctor"] => {
            print_line("Desktop and voice setup")?;
            let helper = include_str!("../../wispd/src/engine/drive/context.py");
            match check_python(helper, std::time::Duration::from_millis(1500)).await {
                Ok(()) => print_line("AT-SPI password-field check (PyGObject): working")?,
                Err(error) => print_line(&format!(
                    "AT-SPI password-field check (PyGObject): failed ({error}). Install python-gobject and at-spi2-core and check your desktop accessibility bus."
                ))?,
            }
            if gnome::is_gnome() {
                for line in gnome::doctor() {
                    print_line(&line)?;
                }
                // The first GStreamer run builds its plugin registry, which can take seconds.
                let pipewire = "import gi; gi.require_version('Gst', '1.0'); from gi.repository import Gst; Gst.init(None); assert Gst.ElementFactory.find('pipewiresrc')";
                match check_python(pipewire, std::time::Duration::from_secs(10)).await {
                    Ok(()) => print_line("Screen capture (GStreamer pipewiresrc): working")?,
                    Err(error) => print_line(&format!(
                        "Screen capture (GStreamer pipewiresrc): failed ({error}). Install the GStreamer Python bindings and the PipeWire GStreamer plugin."
                    ))?,
                }
            }
            for name in [
                "curl",
                "sha256sum",
                "qs",
                "pw-record",
                "pactl",
                "pw-play",
                "whisper-cli",
            ] {
                let found = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                    .any(|p| p.join(name).is_file());
                print_line(&format!(
                    "{name}: {}",
                    if found { "found" } else { "missing" }
                ))?;
            }
            print_line(
                &models::run(false, None)
                    .unwrap_or_else(|e| format!("Managed models: {e}. Try wisp models install.")),
            )?;
            print_line(
                &models::parakeet(false, None).unwrap_or_else(|e| {
                    format!("Parakeet: {e}. Try wisp models install-parakeet.")
                }),
            )?;
            return print_line(&request(Command::Status, 0).await?);
        }
        _ => (),
    }
    let (delay_secs, rest) = match args.as_slice() {
        [flag, seconds, rest @ ..] if flag == "--delay" => {
            let n: u8 = seconds.parse().context("Expected seconds from 1 to 5")?;
            ensure!((1..=5).contains(&n), "Delay must be 1 to 5 seconds");
            (n, rest)
        }
        _ => (0, args.as_slice()),
    };
    let command = parse(rest)?;
    if delay_secs > 0 {
        ensure!(
            matches!(command, Command::Drive { .. }),
            "Use --delay with a desktop goal"
        );
        eprintln!("Switch to the target window within {delay_secs} seconds.");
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
            result = request(command, 0) => print_line(&result?),
            result = tokio::signal::ctrl_c() => Ok(result?),
        };
    }
    if let Command::Talk = command
        && rest[0] == "live"
    {
        if rest.len() == 1 && has_live_config() {
            eprintln!("Live duplex active (live.toml). Press Ctrl-C or run wisp stop to end.");
            return tokio::select! {
                result = request(Command::LiveDuplex, 0) => print_line(&result?),
                result = tokio::signal::ctrl_c() => Ok(result?),
            };
        }
        // Dropping the socket cancels this turn without stopping unrelated work.
        return tokio::select! {
            result=live()=>result,
            result=tokio::signal::ctrl_c()=>Ok(result?),
        };
    }
    if let Command::WatchControlJson { mut after_seq } = command {
        loop {
            let message = request(Command::WatchControlJson { after_seq }, 0).await?;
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
            let message = request(watch, 0).await?;
            let active = message == "on";
            if after != Some(active) {
                writeln!(io::stdout().lock(), "{message}")?;
                after = Some(active);
            }
        }
    }
    print_line(&request(command, delay_secs).await?)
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

async fn live() -> Result<()> {
    let token = request(Command::LiveToken, 0).await?.parse()?;
    eprintln!("Listening live. Say \"stop\" or press Ctrl-C to end.");
    loop {
        match live_turn(request(Command::LiveTurn { token }, 0).await)? {
            LiveTurn::Reply(message) => print_line(&message)?,
            LiveTurn::TaskError(message) => eprintln!("Error: {message}"),
            LiveTurn::Silence => continue,
            LiveTurn::Stop => return Ok(()),
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
}

async fn request(command: Command, delay_secs: u8) -> Result<String> {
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
    let id = Uuid::new_v4();
    write(
        &mut stream,
        &Request {
            version: VERSION,
            id,
            command,
            delay_secs,
        },
    )
    .await?;
    let reply: Reply = read_with_timeout(&mut stream, wait).await?;
    ensure!(
        reply.version == VERSION && reply.id == id,
        "Unexpected daemon response"
    );
    ensure!(reply.ok, "{}", reply.message);
    Ok(reply.message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn doctor_checks_isolated_helper_exit_status() {
        let timeout = std::time::Duration::from_millis(1500);
        check_python(
            "import sys; assert sys.flags.isolated and sys.argv[1:] == ['--doctor']",
            timeout,
        )
        .await
        .unwrap();
        assert!(
            check_python("raise ImportError('gi')", timeout)
                .await
                .is_err()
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
    fn mascot_color() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("wisp");
        assert_eq!(color(&config, None).unwrap(), "#6ce5b5");
        for (input, saved) in [
            ("FF8A3D", "#ff8a3d"),
            ("#112233", "#112233"),
            ("default", "#6ce5b5"),
        ] {
            assert_eq!(color(&config, Some(input)).unwrap(), saved);
            assert_eq!(color(&config, None).unwrap(), saved);
        }
        for bad in ["red", "#fff", "12345g", "ééé"] {
            assert!(color(&config, Some(bad)).is_err());
        }
        assert_eq!(color(&config, None).unwrap(), "#6ce5b5");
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
