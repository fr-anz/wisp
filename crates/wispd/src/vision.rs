use anyhow::{Context, Result, bail, ensure};
use std::process::Stdio;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

pub async fn review(provider: &str, goal: &str) -> Result<Vec<u8>> {
    let mut child = Command::new("/usr/bin/python3")
        .args(["-I", "-c", include_str!("vision.py")])
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Vision requires Python, PyGObject, GTK 3 and GStreamer")?;
    let args = serde_json::to_vec(&serde_json::json!({"provider":provider,"goal":goal}))?;
    child.stdin.take().unwrap().write_all(&args).await?;
    let mut png = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(2_097_153)
        .read_to_end(&mut png)
        .await?;
    ensure!(png.len() <= 2_097_152, "Image too large");
    match child.wait().await?.code() {
        Some(0) => ensure!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "Missing image"),
        Some(10) => bail!("Cancelled. No image shared."),
        Some(12) => bail!("Install gst-plugin-pipewire to capture a window"),
        _ => bail!("No image shared. Check portal consent, window capture, GTK 3 and GStreamer."),
    }
    Ok(png)
}

use crate::provider::{Input, Kind, Provider, safe};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};

fn validate(goal: &str, buttons: &[String]) -> Result<()> {
    ensure!(safe(goal, 1024), "Expected a plain text goal");
    ensure!(
        (1..=12).contains(&buttons.len())
            && buttons
                .iter()
                .enumerate()
                .all(|(i, b)| safe(b, 64) && b.trim() == b && !buttons[..i].contains(b)),
        "Specify 1–12 unique button labels, up to 64 bytes each"
    );
    Ok(())
}

fn authorize(button: &str, buttons: &[String], clicked: &[String]) -> Result<()> {
    ensure!(clicked.len() < 4, "Stopped at four clicks");
    ensure!(
        buttons.iter().any(|b| b == button) && !clicked.iter().any(|b| b == button),
        "Unapproved or repeated button"
    );
    Ok(())
}

pub async fn run(
    provider: &mut Provider,
    goal: &str,
    buttons: &[String],
    check: impl Fn() -> Result<()>,
) -> Result<String> {
    validate(goal, buttons)?;
    let window = crate::linux::focus_id()
        .await
        .context("Focus a Niri window")?;
    let model = provider.vision_model().await?;
    check()?;
    let mut child = Command::new("/usr/bin/python3")
        .args([
            "-I",
            "-c",
            concat!(include_str!("vision.py"), "\n", include_str!("visual.py")),
            "visual",
        ])
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Cannot start visual helper")?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut command = json!({"goal":goal,"provider":model,"buttons":buttons,"window":window});
    let mut clicked = Vec::new();
    loop {
        check()?;
        input.write_all(format!("{command}\n").as_bytes()).await?;
        let mut header = String::new();
        ensure!(
            output.read_line(&mut header).await? > 0,
            "Visual helper stopped. Check Niri, AT-SPI, GTK and PipeWire."
        );
        if let Some(reason) = header.strip_prefix("stop ") {
            bail!("Stopped: {}", reason.trim());
        }
        let len = header.trim().parse::<usize>()?;
        ensure!((8..=2_097_152).contains(&len), "Invalid frame size");
        let mut png = vec![0; len];
        output.read_exact(&mut png).await?;
        ensure!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "Missing frame");
        let context = json!({"goal":goal,"buttons":buttons,"clicked":clicked}).to_string();
        let reply = provider
            .infer(
                Input::Visual {
                    goal: &context,
                    png: &png,
                },
                &check,
            )
            .await?;
        check()?;
        match reply.kind {
            Kind::Action => {
                authorize(&reply.text, buttons, &clicked)?;
                command = json!({"click":reply.text});
                clicked.push(reply.text);
            }
            Kind::Answer | Kind::Clarify => {
                input.write_all(b"{}\n").await?;
                header.clear();
                output.read_line(&mut header).await?;
                ensure!(
                    header == "verified\n",
                    "Window changed before final verification"
                );
                check()?;
                return Ok(format!(
                    "{model} · Clicked {} · {}",
                    json!(clicked),
                    reply.text
                ));
            }
            _ => bail!("Unsupported visual proposal"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn visual_scope_is_exact_and_bounded() {
        let buttons = vec!["Next".into(), "Done".into()];
        validate("quiz", &buttons).unwrap();
        assert!(validate("quiz", &[]).is_err());
        assert!(validate("quiz", &["X".into(), "X".into()]).is_err());
        authorize("Next", &buttons, &[]).unwrap();
        for label in ["next", "Next ", "Delete", "Next\nDone"] {
            assert!(authorize(label, &buttons, &[]).is_err());
        }
        assert!(authorize("Next", &buttons, &buttons).is_err());
        assert!(authorize("Done", &buttons, &vec!["X".into(); 4]).is_err());
    }
}
