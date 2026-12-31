//! Redacted progress events for desktop task observers.
//!
//! Producers must use the constructors and supply summaries without window
//! titles or typed text. Raw observations and action arguments belong in wispd.
use crate::privacy::{filtered_error, plain};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEvent {
    pub task_id: u64,
    pub step: u32,
    pub elapsed_ms: u64,
    pub kind: TaskEventKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TaskEventKind {
    ModelRequest {
        screen_version: u64,
    },
    ModelReply {
        screen_version: u64,
        kind: String,
        summary: String,
        actions: usize,
    },
    ActionAttempt {
        screen_version: u64,
        action: String,
    },
    ActionResult {
        screen_version: u64,
        action: String,
        status: String,
        note: String,
    },
    Retry {
        screen_version: u64,
        reason: String,
    },
    Error {
        message: String,
    },
    End {
        status: String,
        actions: usize,
        summary: String,
    },
}

fn redact(text: &str) -> String {
    // Check again for sensitive markers formed by removing control characters.
    plain(&plain(text, 200), 200)
}

fn action_name(action: &str) -> String {
    let mut name = redact(action);
    if let Some(i) = name.find(' ') {
        name.truncate(i);
    }
    name
}

impl TaskEvent {
    fn new(task_id: u64, step: u32, elapsed_ms: u64, kind: TaskEventKind) -> Self {
        Self {
            task_id,
            step,
            elapsed_ms,
            kind,
        }
    }

    pub fn model_request(task_id: u64, step: u32, elapsed_ms: u64, screen_version: u64) -> Self {
        Self::new(
            task_id,
            step,
            elapsed_ms,
            TaskEventKind::ModelRequest { screen_version },
        )
    }

    pub fn model_reply(
        task_id: u64,
        step: u32,
        elapsed_ms: u64,
        screen_version: u64,
        kind: &str,
        summary: &str,
        actions: usize,
    ) -> Self {
        Self::new(
            task_id,
            step,
            elapsed_ms,
            TaskEventKind::ModelReply {
                screen_version,
                kind: redact(kind),
                summary: redact(summary),
                actions,
            },
        )
    }

    pub fn action_attempt(
        task_id: u64,
        step: u32,
        elapsed_ms: u64,
        screen_version: u64,
        action: &str,
    ) -> Self {
        Self::new(
            task_id,
            step,
            elapsed_ms,
            TaskEventKind::ActionAttempt {
                screen_version,
                action: action_name(action),
            },
        )
    }

    pub fn action_result(
        task_id: u64,
        step: u32,
        elapsed_ms: u64,
        screen_version: u64,
        action: &str,
        status: &str,
        note: &str,
    ) -> Self {
        Self::new(
            task_id,
            step,
            elapsed_ms,
            TaskEventKind::ActionResult {
                screen_version,
                action: action_name(action),
                status: redact(status),
                note: redact(note),
            },
        )
    }

    pub fn retry(
        task_id: u64,
        step: u32,
        elapsed_ms: u64,
        screen_version: u64,
        reason: &str,
    ) -> Self {
        Self::new(
            task_id,
            step,
            elapsed_ms,
            TaskEventKind::Retry {
                screen_version,
                reason: redact(reason),
            },
        )
    }

    pub fn error(task_id: u64, step: u32, elapsed_ms: u64, message: &str) -> Self {
        Self::new(
            task_id,
            step,
            elapsed_ms,
            TaskEventKind::Error {
                message: filtered_error(message),
            },
        )
    }

    pub fn end(
        task_id: u64,
        step: u32,
        elapsed_ms: u64,
        status: &str,
        actions: usize,
        summary: &str,
    ) -> Self {
        Self::new(
            task_id,
            step,
            elapsed_ms,
            TaskEventKind::End {
                status: redact(status),
                actions,
                summary: redact(summary),
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_event_round_trips_as_one_json_line() {
        for (tag, event) in [
            ("model_request", TaskEvent::model_request(1, 2, 3, 4)),
            (
                "model_reply",
                TaskEvent::model_reply(1, 2, 3, 4, "plan", "open\napp", 1),
            ),
            (
                "action_attempt",
                TaskEvent::action_attempt(1, 2, 3, 4, "click"),
            ),
            (
                "action_result",
                TaskEvent::action_result(1, 2, 3, 4, "click", "ok", "window opened"),
            ),
            ("retry", TaskEvent::retry(1, 2, 3, 4, "scene changed")),
            ("error", TaskEvent::error(1, 2, 3, "failed\r\nto capture")),
            ("end", TaskEvent::end(1, 2, 3, "done", 1, "app opened")),
        ] {
            let line = serde_json::to_string(&event).unwrap();
            assert!(!line.contains(['\r', '\n']));
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&line).unwrap()["kind"]["type"],
                tag
            );
            assert_eq!(serde_json::from_str::<TaskEvent>(&line).unwrap(), event);
        }
    }

    #[test]
    fn credentials_are_filtered_in_every_text_field() {
        for planted in [
            "password daisy",
            "Bearer daisy",
            "sk-daisy",
            "ghp_daisy",
            "pass\0word daisy",
        ] {
            for event in [
                TaskEvent::model_reply(1, 2, 3, 4, planted, planted, 1),
                TaskEvent::action_attempt(1, 2, 3, 4, planted),
                TaskEvent::action_result(1, 2, 3, 4, planted, planted, planted),
                TaskEvent::retry(1, 2, 3, 4, planted),
                TaskEvent::error(1, 2, 3, planted),
                TaskEvent::end(1, 2, 3, planted, 1, planted),
            ] {
                let value = serde_json::to_value(event).unwrap();
                for (key, field) in value["kind"].as_object().unwrap() {
                    if key != "type" && field.is_string() {
                        let expected = if key == "message" {
                            crate::privacy::HIDDEN_ERROR
                        } else {
                            "[redacted]"
                        };
                        assert_eq!(field, expected, "{key}");
                    }
                }
            }
        }
    }

    #[test]
    fn action_arguments_stay_private() {
        assert_eq!(
            TaskEvent::action_attempt(1, 2, 3, 4, "type hello world"),
            TaskEvent::action_attempt(1, 2, 3, 4, "type")
        );
        assert_eq!(
            TaskEvent::action_result(1, 2, 3, 4, "submit hello world", "ok", ""),
            TaskEvent::action_result(1, 2, 3, 4, "submit", "ok", "")
        );
    }
}
