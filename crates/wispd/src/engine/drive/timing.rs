//! Timings printed to standard error when `WISP_PROFILE=1`. `scripts/measure-tasks.py` reads them.
//! They hold numbers, kinds of action and fixed reasons only: never goals, typed text, window titles or replies.
use serde_json::Value;
use tokio::time::Instant;

pub(super) fn enabled() -> bool {
    std::env::var("WISP_PROFILE").as_deref() == Ok("1")
}

pub(super) fn note(text: &str) {
    if enabled() {
        eprintln!("{text}");
    }
}

fn or_dash(ms: Option<u128>) -> String {
    ms.map_or("-".into(), |ms| ms.to_string())
}

/// One model request and the actions it led to.
#[derive(Default)]
pub(super) struct StepTiming {
    pub observe_ms: u128,
    pub encode_ms: u128,
    pub infer_ms: u128,
    /// From accepting an action to its input being sent, including `arrive_ms`.
    pub act_ms: u128,
    /// Waiting for the mascot to land and checking the screen again.
    pub arrive_ms: u128,
    pub reply: ReplyTiming,
    /// Each action's kind and result, such as `Click:changed`.
    pub steps: Vec<String>,
    /// When this step first sent an action to the desktop.
    pub first_input: Option<Instant>,
}
impl StepTiming {
    pub fn after_observing(observe_ms: u128) -> Self {
        let mut timing = Self::default();
        timing.observe_ms = observe_ms;
        timing
    }
    fn line(&self) -> String {
        format!(
            "drive observe_ms={} encode_ms={} infer_ms={} act_ms={} arrive_ms={} first_text_ms={} first_action_ms={} steps={}",
            self.observe_ms,
            self.encode_ms,
            self.infer_ms,
            self.act_ms,
            self.arrive_ms,
            or_dash(self.reply.first_text_ms),
            or_dash(self.reply.first_action_ms),
            self.steps.join(","),
        )
    }
}
impl Drop for StepTiming {
    fn drop(&mut self) {
        note(&self.line());
    }
}

/// How early a streamed reply could have been used. Stays empty when the provider does not stream.
#[derive(Default)]
pub(super) struct ReplyTiming {
    text: String,
    first_text_ms: Option<u128>,
    first_action_ms: Option<u128>,
}
impl ReplyTiming {
    pub fn push(&mut self, delta: &str, elapsed_ms: u128) {
        self.first_text_ms.get_or_insert(elapsed_ms);
        if self.first_action_ms.is_some() {
            return;
        }
        // A remark before the reply is not part of it.
        let delta = match delta.find('{') {
            Some(start) if self.text.is_empty() => &delta[start..],
            None if self.text.is_empty() => return,
            _ => delta,
        };
        let from = self.text.len();
        self.text.push_str(delta);
        // A command is complete at its closing quote. An action's `text` is only a note.
        let ready = delta.match_indices('"').any(|(i, _)| {
            let so_far = &self.text[..=from + i];
            let filled = |v: &Value| v.as_str().is_some_and(|s| !s.is_empty());
            let parse = |end| serde_json::from_str::<Value>(&format!("{so_far}{end}"));
            parse("]}").is_ok_and(|v| filled(&v["actions"][0]))
        });
        if ready {
            self.first_action_ms = Some(elapsed_ms);
            self.text = String::new();
        }
    }
}

/// A whole task. Prints when the task ends for any reason, including Stop.
pub(super) struct TaskTiming {
    started: Instant,
    first_input_ms: Option<u128>,
    pub requests: u32,
}
impl TaskTiming {
    pub fn start() -> Self {
        Self {
            started: Instant::now(),
            first_input_ms: None,
            requests: 0,
        }
    }
    pub fn input_at(&mut self, at: Option<Instant>) {
        if let Some(at) = at {
            self.first_input_ms
                .get_or_insert(at.duration_since(self.started).as_millis());
        }
    }
    fn line(&self) -> String {
        format!(
            "task total_ms={} first_input_ms={} requests={}",
            self.started.elapsed().as_millis(),
            or_dash(self.first_input_ms),
            self.requests
        )
    }
}
impl Drop for TaskTiming {
    fn drop(&mut self) {
        note(&self.line());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn feed(deltas: &[&str]) -> ReplyTiming {
        let mut reply = ReplyTiming::default();
        for (i, delta) in deltas.iter().enumerate() {
            reply.push(delta, i as u128);
        }
        reply
    }

    #[test]
    fn first_action_is_marked_when_its_command_is_complete() {
        let reply = feed(&[
            "{\"kind\":\"act",
            "ion\",\"text\":\"saw a, \\\"b\\\"",
            ", c",
            "\",\"actions\":[\"type a",
            "\"]}",
        ]);
        let actions_first = feed(&[
            "{\"actions\":[\"",
            "type a, \\\"b",
            "\\\"\",\"key Return",
            "\"],\"kind\":\"action\",\"text\":\"type a\"}",
        ]);
        assert_eq!(actions_first.first_action_ms, Some(2));
        assert_eq!(reply.first_text_ms, Some(0));
        assert_eq!(reply.first_action_ms, Some(4));
        let after_a_remark = feed(&["It shows ", "408. ", "{\"actions\":[\"wait\"]}"]);
        assert_eq!(after_a_remark.first_text_ms, Some(0));
        assert_eq!(after_a_remark.first_action_ms, Some(2));
        // The whole reply can also arrive at once.
        let whole =
            feed(&["{ \"kind\": \"action\", \"text\": \"wait\", \"actions\": [\"wait\"] }"]);
        assert_eq!(whole.first_action_ms, Some(0));
    }

    #[test]
    fn answers_and_cut_off_replies_have_no_first_action() {
        for deltas in [
            &[
                "{\"kind\":\"answer\",\"text\":\"Done, ok\",",
                "\"actions\":[]}",
            ][..],
            &["{\"kind\":\"action\",\"text\":\"click 1 2"][..],
            &["{\"actions\":[\"click 1 2"][..],
            &["{\"actions\":[],", "\"kind\":\"answer\",\"text\":\"Done\"}"][..],
        ] {
            let reply = feed(deltas);
            assert_eq!(reply.first_text_ms, Some(0));
            assert_eq!(reply.first_action_ms, None);
        }
    }

    #[test]
    fn printed_lines_hold_numbers_and_kinds_only() {
        let mut step = StepTiming::after_observing(3);
        step.infer_ms = 5;
        step.steps = vec!["Type:changed".into(), "Key:no_effect".into()];
        step.reply
            .push("{\"kind\":\"action\",\"actions\":[\"type hunter2\",", 4);
        assert_eq!(
            step.line(),
            "drive observe_ms=3 encode_ms=0 infer_ms=5 act_ms=0 arrive_ms=0 first_text_ms=4 first_action_ms=4 steps=Type:changed,Key:no_effect"
        );
        let mut task = TaskTiming::start();
        let first = task.started + Duration::from_millis(7);
        task.input_at(None);
        task.input_at(Some(first));
        task.input_at(Some(first + Duration::from_millis(9)));
        assert!(task.line().ends_with(" first_input_ms=7 requests=0"));
    }
}
