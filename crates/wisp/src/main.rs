mod models;
use anyhow::{Context, Result, bail, ensure};
use std::io::{self, Write};
use tokio::net::UnixStream;
use uuid::Uuid;
use wisp_protocol::{
    Command, Reply, Request, SpeechMode, VERSION, check_peer, read_with_timeout, socket_path, write,
};

const HELP: &str = "Wisp · local control

  wisp [--delay 1..5] ask [--preview] \"scroll down\"
  wisp [--delay 1..5] screen
  wisp [--delay 1..5] find HEADING [HEADING ...]
  wisp [--delay 1..5] assist --screen GOAL
  wisp login [--consent] | logout
  wisp model [SLUG]
  wisp assist --vision GOAL
  wisp [--delay 1..5] assist --drive [--mode manual|autonomous|session] GOAL
  wisp mode [manual|autonomous|session]
  wisp watch-control [--json]
  wisp [--delay 1..5] assist --visual GOAL BUTTON [BUTTON ...]
  wisp GOAL | assist GOAL
  wisp talk [--mode manual|autonomous|session]
  wisp live [--mode manual|autonomous|session]
  wisp reset
  wisp assist --text \"find wisp on GitHub\"
  wisp assist --demo \"find wisp\"
  wisp choose TICKET NUMBER
  wisp correct TICKET \"find bobble\"
  wisp listen
  wisp release
  wisp mic [SOURCE|default]
  wisp watch-mic
  wisp stt [auto|parakeet|whisper]
  wisp models install-parakeet [DIRECTORY] | verify-parakeet
  wisp doctor
  wisp models install [DIRECTORY] | verify
  wisp speech off | contextual | always
  wisp permissions
  wisp status
  wisp [--delay 1..5] allow TICKET [--always]
  wisp deny TICKET
  wisp revoke APP:CAPABILITY | session | all
  wisp stop

Drive defaults to autonomous (approve each task). Manual reviews each upload and action.
Session approval lasts until revoked or daemon exit. Sensitive steps still require review.
Check mode and live grant with wisp mode. Clear with wisp revoke session.
An unapproved request prints a ticket valid for 60 seconds.
Release submits one recording. Spoken goals may use desktop control. Stop discards capture.";

fn parse(args: &[String]) -> Result<Command> {
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    Ok(match words.as_slice() {
        ["screen"] => Command::Screen {
            goal: None,
            targets: vec![],
        },
        ["find", first, rest @ ..] => Command::Screen {
            goal: None,
            targets: std::iter::once(first)
                .chain(rest)
                .map(|s| s.to_string())
                .collect(),
        },
        ["stt"] => Command::Stt { backend: None },
        ["stt", backend] => Command::Stt {
            backend: Some(backend.parse()?),
        },
        ["mode"] => Command::Mode { mode: None },
        ["mode", mode] => Command::Mode {
            mode: Some(mode.parse()?),
        },
        ["watch-control", "--json"] => Command::WatchControlJson { after_seq: None },
        ["watch-control"] => Command::WatchControl { after: None },
        ["assist", "--drive", "--mode", mode, goal] => Command::Drive {
            goal: goal.to_string(),
            mode: Some(mode.parse()?),
        },
        ["assist", "--drive", goal] if *goal != "--mode" => Command::Drive {
            mode: None,
            goal: goal.to_string(),
        },
        ["assist", "--visual", goal, buttons @ ..] => Command::Visual {
            goal: goal.to_string(),
            buttons: buttons.iter().map(|s| s.to_string()).collect(),
        },
        ["assist", "--vision", goal] => Command::Vision {
            goal: goal.to_string(),
        },
        ["assist", "--screen", goal] => Command::Screen {
            goal: Some(goal.to_string()),
            targets: vec![],
        },
        ["login"] | ["login", "--consent"] => Command::Login {
            consent: words.len() == 2,
        },
        ["logout"] => Command::Logout,
        ["model"] => Command::Model { slug: None },
        ["model", slug] => Command::Model {
            slug: Some(slug.to_string()),
        },
        ["talk" | "live"] => Command::Talk { mode: None },
        ["talk" | "live", "--mode", mode] => Command::Talk {
            mode: Some(mode.parse()?),
        },
        ["reset"] => Command::Reset,
        ["assist", "--demo" | "--text", goal] => Command::Assist {
            goal: goal.to_string(),
            demo: words[1] == "--demo",
        },
        ["correct", ticket, goal] => Command::Correct {
            ticket: ticket.parse()?,
            goal: goal.to_string(),
        },
        ["choose", ticket, option] => Command::Choose {
            ticket: ticket.parse()?,
            option: option.parse()?,
        },
        ["mic"] => Command::AudioSource { source: None },
        ["mic", source] => Command::AudioSource {
            source: Some(source.to_string()),
        },
        ["watch-mic"] => Command::Mic { after: None },
        ["permissions"] => Command::Permissions,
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
        ["ask", "--preview", text] => Command::Ask {
            text: text.to_string(),
            preview: true,
        },
        ["ask", text] if !text.starts_with('-') => Command::Ask {
            text: text.to_string(),
            preview: false,
        },
        ["allow", ticket] | ["allow", ticket, "--always"] => Command::Allow {
            ticket: ticket.parse()?,
            always: words.len() == 3,
        },
        ["deny", ticket] => Command::Deny {
            ticket: ticket.parse()?,
        },
        ["revoke", grant] => Command::Revoke {
            grant: grant.to_string(),
        },
        ["listen"] => Command::Listen,
        ["release"] => Command::Release,
        [
            "toggle" | "ask" | "assist" | "allow" | "deny" | "revoke" | "speech" | "models"
            | "doctor" | "find" | "choose" | "correct" | "help",
        ] => bail!("{HELP}"),
        [goal] | ["assist", goal] if !goal.starts_with('-') && !goal.trim().is_empty() => {
            Command::Drive {
                goal: goal.to_string(),
                mode: None,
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        print_line(HELP)?;
        if let Ok(Ok(status)) = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            request(Command::Mode { mode: None }, 0),
        )
        .await
        {
            print_line(&status)?;
        }
        return Ok(());
    }
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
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
        ["doctor"] => {
            print_line("Local setup · no sign-in or microphone required for typed commands")?;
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
            matches!(
                command,
                Command::Ask { .. }
                    | Command::Allow { .. }
                    | Command::Screen { .. }
                    | Command::Drive { .. }
                    | Command::Visual { .. }
            ),
            "Use --delay with ask, screen, find, assist --screen, assist --visual, assist --drive or allow"
        );
        eprintln!("Switch to the target window within {delay_secs} seconds.");
    }
    if let Command::Talk { mode } = command
        && rest[0] == "live"
    {
        // Dropping the socket cancels this turn without stopping unrelated work.
        return tokio::select! {
            result=live(mode)=>result,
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

async fn live(mode: Option<wisp_protocol::ControlMode>) -> Result<()> {
    let token = request(Command::LiveToken, 0).await?.parse()?;
    loop {
        match request(Command::LiveTurn { mode, token }, 0).await {
            Ok(message) => {
                print_line(&message)?;
                if message.ends_with("\nCancelled") || message.contains("\nApproval required:") {
                    return Ok(());
                }
            }
            Err(e) if e.to_string() == "Cancelled" => return Ok(()),
            Err(e) if e.to_string() == "No speech detected" => (),
            Err(e) => return Err(e),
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
    use wisp_protocol::ControlMode;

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
    fn direct_and_voice() {
        let cmd = |a: &[&str]| parse(&a.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
        for args in [&["open firefox"][..], &["assist", "open firefox"]] {
            assert!(matches!(cmd(args),Command::Drive{goal,mode:None} if goal=="open firefox"));
        }
        assert!(matches!(
            cmd(&["assist", "--text", "find wisp"]),
            Command::Assist { demo: false, .. }
        ));
        for name in ["talk", "live"] {
            assert!(matches!(cmd(&[name]), Command::Talk { mode: None }));
            assert!(matches!(
                cmd(&[name, "--mode", "manual"]),
                Command::Talk {
                    mode: Some(ControlMode::Manual)
                }
            ));
        }
        assert!(matches!(cmd(&["reset"]), Command::Reset));
    }
    #[test]
    fn drive_modes() {
        let command = |s: &str| parse(&s.split_whitespace().map(str::to_owned).collect::<Vec<_>>());
        assert!(matches!(
            command("watch-control --json").unwrap(),
            Command::WatchControlJson { after_seq: None }
        ));
        assert!(matches!(
            command("watch-control").unwrap(),
            Command::WatchControl { after: None }
        ));
        assert_eq!(ControlMode::default(), ControlMode::Autonomous);
        assert!(matches!(
            command("mode").unwrap(),
            Command::Mode { mode: None }
        ));
        assert!(matches!(
            command("assist --drive test").unwrap(),
            Command::Drive { mode: None, .. }
        ));
        for expected in [
            ControlMode::Manual,
            ControlMode::Autonomous,
            ControlMode::Session,
        ] {
            assert!(matches!(command(&format!("mode {expected}")).unwrap(),
                Command::Mode { mode: Some(mode) } if mode == expected));
            assert!(
                matches!(command(&format!("assist --drive --mode {expected} test")).unwrap(),
                Command::Drive { mode: Some(mode), .. } if mode == expected)
            );
        }
        for bad in [
            "mode always",
            "assist --drive --mode",
            "assist --drive --mode yes test",
        ] {
            assert!(command(bad).is_err());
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
