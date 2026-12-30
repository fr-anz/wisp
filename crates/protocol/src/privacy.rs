//! Shared filtering for untrusted daemon and app errors.
pub const HIDDEN_ERROR: &str =
    "Error: Wisp hid this message because it may contain private information.";

pub fn filtered_error(message: &str) -> String {
    let reply = plain(&format!("Error: {message}"), 200);
    if reply == "[redacted]" {
        return HIDDEN_ERROR.into();
    }
    // Keep the old pre-synthesis pass, including redaction of markers formed
    // by normalization. Display it too, so the bubble and voice agree.
    let reply = plain(&reply, 240);
    if reply == "[redacted]" {
        HIDDEN_ERROR.into()
    } else {
        reply
    }
}

fn date_like(group: &str) -> bool {
    let group = group.trim_matches(|c: char| !c.is_ascii_digit());
    let mut parts = group.split('-');
    let (Some(year), Some(month), Some(day), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    year.len() == 4
        && month.len() == 2
        && day.len() == 2
        && group.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        && matches!(month.parse::<u8>(), Ok(1..=12))
        && matches!(day.parse::<u8>(), Ok(1..=31))
}

fn sensitive_marker(text: &str) -> bool {
    // Keep compound labels such as accessToken and client_secret, but skip
    // ordinary continuations such as tokenizer and secretary.
    ["secret", "secrets", "token", "tokens", "otp", "pin"]
        .iter()
        .any(|label| {
            text.match_indices(label)
                .any(|(i, _)| !text[i + label.len()..].starts_with(char::is_alphabetic))
        })
        || text
            .match_indices("sk-")
            .any(|(i, _)| !text[..i].ends_with(char::is_alphanumeric))
}

pub fn plain(text: &str, limit: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = text.to_lowercase();
    if [
        "password",
        "passwd",
        "passcode",
        "api key",
        "api_key",
        "apikey",
        "private key",
        "bearer ",
        "ghp_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "passphrase",
        "one-time code",
        "verification code",
        "access key",
        "login code",
        "credential",
        "recovery phrase",
        "seed phrase",
        "authorization:",
    ]
    .iter()
    .any(|pat| lower.contains(pat))
        || sensitive_marker(&lower)
        // Keep spaced and punctuated codes together without adding counts
        // across unrelated words. Exempt only a complete date-shaped group.
        || lower.split(char::is_alphabetic).any(|group| {
            group.bytes().filter(u8::is_ascii_digit).count() >= 6 && !date_like(group)
        })
        || lower.split_whitespace().any(|w| {
            w.len() > 32
                || (w.contains("eyj") && w.matches('.').count() >= 2)
                || w.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| {
                    part.len() >= 20 && (part.starts_with("akia") || part.starts_with("asia"))
                })
                || w.contains(['=', '@'])
                || (w.len() >= 8
                    && w.contains(|c: char| c.is_ascii_digit())
                    && w.contains(|c: char| c.is_ascii_alphabetic()))
        })
    {
        return "[redacted]".into();
    }
    text.chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(limit)
        .collect()
}
