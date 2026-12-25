use anyhow::{Result, bail, ensure};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Github(String),
    Launch(String),
    Downloads,
    Scroll(bool),
    Tab(bool),
    Move(u8),
    Media(&'static str),
}
pub fn parse(text: &str) -> Result<Action> {
    use Action::*;
    ensure!(
        text.len() <= 256 && !text.chars().any(char::is_control),
        "Invalid command length or characters"
    );
    let normalized = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let text = normalized.as_str();
    Ok(match text {
        "open downloads" | "open my downloads" => Downloads,
        "scroll down" => Scroll(true),
        "scroll up" => Scroll(false),
        "next" | "next tab" => Tab(true),
        "previous" | "previous tab" => Tab(false),
        "play" | "play music" => Media("play"),
        "pause" | "pause music" => Media("pause"),
        "next track" => Media("next"),
        "previous track" => Media("previous"),
        _ if text.starts_with("move ") => {
            let (what, n) = text
                .split_once(" to workspace ")
                .ok_or_else(|| anyhow::anyhow!("Try move this to workspace 2"))?;
            ensure!(
                matches!(what, "move this" | "move this window" | "move window"),
                "Specify the focused window"
            );
            let index = match n {
                "one" => 1,
                "two" => 2,
                "three" => 3,
                "four" => 4,
                "five" => 5,
                _ => n.parse()?,
            };
            ensure!(index > 0, "Workspace numbering starts at 1");
            Move(index)
        }
        _ if text.starts_with("open ") => Launch(text[5..].into()),
        _ => bail!(
            "Unknown local command. Try open Downloads, scroll down, next tab, move this to workspace 2, or pause music."
        ),
    })
}

/// All fields participate in revalidation, including the resolved target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub grant: String,
    pub description: String,
    pub operation: Operation,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Operation {
    Github(String),
    Launch {
        desktop: String,
        directory: Option<String>,
    },
    Keys {
        window: u64,
        keys: Vec<&'static str>,
    },
    Move {
        window: u64,
        from: u64,
        to: u64,
        index: u8,
    },
    Media {
        player: String,
        command: &'static str,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routing() {
        assert_eq!(parse("  OPEN  Downloads ").unwrap(), Action::Downloads);
        assert_eq!(
            parse("move this to workspace two").unwrap(),
            Action::Move(2)
        );
        assert_eq!(parse("next track").unwrap(), Action::Media("next"));
        assert!(parse("move this to workspace 0").is_err());
        assert!(parse("scroll down\nrun command").is_err());
        assert!(parse("execute rm").is_err());
    }
}
