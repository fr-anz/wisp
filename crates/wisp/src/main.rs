use anyhow::{Context, Result, bail, ensure};
use std::io::{self, Write};
use tokio::net::UnixStream;
use uuid::Uuid;
use wisp_protocol::{Command, Reply, Request, VERSION, check_peer, read, socket_path, write};

const HELP: &str = "Wisp · typed local control

  wisp [--delay 1..5] ask [--preview] \"scroll down\"
  wisp status
  wisp [--delay 1..5] allow TICKET [--always]
  wisp deny TICKET
  wisp revoke APP:CAPABILITY | all
  wisp stop

An unapproved request prints a ticket valid for 60 seconds.
Voice activation is planned for M2.";

fn parse(args: &[String]) -> Result<Command> {
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    Ok(match words.as_slice() {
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
        ["listen" | "release" | "toggle"] => {
            bail!("Voice activation is unavailable in M1. Use wisp ask.")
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
        return print_line(HELP);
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
            matches!(command, Command::Ask { .. } | Command::Allow { .. }),
            "Only ask and allow support --delay"
        );
        eprintln!("Switch to the target window within {delay_secs} seconds.");
    }
    let mut stream = UnixStream::connect(socket_path()?)
        .await
        .context("Cannot reach wispd. Start it in the same user session.")?;
    check_peer(&stream)?;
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
    let reply: Reply = read(&mut stream).await?;
    ensure!(
        reply.version == VERSION && reply.id == id,
        "Unexpected daemon response"
    );
    ensure!(reply.ok, "{}", reply.message);
    print_line(&reply.message)
}
