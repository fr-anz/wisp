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

const MATH: [char; 5] = ['×', '÷', '*', '+', '='];

/// Writes out math signs that stand between two plain numbers, so that `12 × 34 = 408` is three
/// numbers and not one long code. Dashes, dots, slashes and spaces still join digits, because
/// real codes and card numbers use them.
fn spell_out_math(text: &str) -> String {
    let end = |c: char| c.is_whitespace() || MATH.contains(&c);
    let number = |word: Option<&str>| {
        word.is_some_and(|word| {
            word.contains(|c: char| c.is_ascii_digit())
                && word
                    .chars()
                    .all(|c| c.is_ascii_digit() || matches!(c, '.' | ','))
        })
    };
    let mut out = String::with_capacity(text.len());
    for (i, c) in text.char_indices() {
        if MATH.contains(&c)
            && number(text[..i].trim_end().rsplit(end).next())
            && number(text[i + c.len_utf8()..].trim_start().split(end).next())
        {
            out.push_str(" and ");
        } else {
            out.push(c);
        }
    }
    out
}

fn sensitive(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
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
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clip(text: &str, limit: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .take(limit)
        .collect()
}

pub fn plain(text: &str, limit: usize) -> String {
    let text = one_line(text);
    if sensitive(&text) {
        return "[redacted]".into();
    }
    clip(&text, limit)
}

/// Like `plain`, for a note that goes back only to the model that wrote it. A calculation stays
/// readable. Everything else is hidden as usual, including each number of six or more digits.
pub fn plain_note(text: &str, limit: usize) -> String {
    let text = one_line(text);
    if sensitive(&spell_out_math(&text)) {
        return "[redacted]".into();
    }
    clip(&text, limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_keep_calculations_but_no_codes() {
        for note in [
            "The calculator shows 12 × 34 = 408.",
            "12*34=408",
            "1,200 + 3,450.5 = 4,650.5",
            "99 ÷ 3 = 33 is visible",
        ] {
            assert_eq!(plain_note(note, 200), note);
            // Everything shown, spoken or remembered keeps the stricter rule.
            assert_eq!(plain(note, 200), "[redacted]");
        }
        for note in [
            "123456",
            "123 456",
            "123-456",
            "4111 1111 1111 1111",
            "1 + 1 = 123456",
            "1 + 4111 1111 1111 1111",
            "password is 12 + 34",
            "pin=1234",
            "pin = 12 = 34",
            "key1=2345",
            "a=1+2",
            "token 12*34=408",
            "sk-12*34",
        ] {
            assert_eq!(plain_note(note, 200), "[redacted]", "{note}");
        }
    }
}
