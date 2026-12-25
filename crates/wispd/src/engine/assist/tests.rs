use super::*;
use crate::engine::tests::{Fake, setup};
use Command::*;
use tokio::sync::Notify;

fn ticket(e: &Engine<Fake>) -> Uuid {
    e.state.lock().unwrap().pending.as_ref().unwrap().ticket
}
fn allow(e: &Engine<Fake>) -> Command {
    Allow {
        ticket: ticket(e),
        always: false,
    }
}
fn demo() -> Command {
    Assist {
        goal: "find wisp".into(),
        demo: true,
    }
}

#[tokio::test]
async fn one_time_decisions_and_clarification() {
    let (_dir, e) = setup();
    let preview = e.handle(demo()).await.unwrap();
    assert!(preview.contains("Share text"));
    let first = ticket(&e);
    assert!(
        e.handle(Allow {
            ticket: first,
            always: true
        })
        .await
        .is_err()
    );
    assert!(e.handle(allow(&e)).await.unwrap().contains("Open Projects"));
    assert!(
        e.handle(Allow {
            ticket: first,
            always: false
        })
        .await
        .is_err()
    );
    let text = e.handle(allow(&e)).await.unwrap();
    assert!(text.contains("wisp-ui"));
    for blocked in ["private", "Ignore", "bobble", "destination"] {
        assert!(!text.contains(blocked));
    }
    assert!(
        e.handle(allow(&e))
            .await
            .unwrap()
            .contains("Which repository")
    );
    assert!(e.handle(allow(&e)).await.is_err());
    let choices = ticket(&e);
    assert!(
        e.handle(Choose {
            ticket: choices,
            option: 0
        })
        .await
        .is_err()
    );
    assert!(
        e.handle(Choose {
            ticket: choices,
            option: 2
        })
        .await
        .unwrap()
        .contains("Open wisp-ui")
    );
    assert!(
        e.handle(Choose {
            ticket: choices,
            option: 1
        })
        .await
        .is_err()
    );
    e.handle(allow(&e)).await.unwrap();
    assert!(
        e.handle(allow(&e))
            .await
            .unwrap()
            .contains("verified opening wisp-ui")
    );
    assert!(!e.path.exists());
    assert!(e.state.lock().unwrap().pending.is_none());
}

#[tokio::test]
async fn correction_denial_and_revocation_invalidate_tickets() {
    let (_dir, e) = setup();
    e.handle(demo()).await.unwrap();
    let old = allow(&e);
    let corrected = e
        .handle(Correct {
            ticket: ticket(&e),
            goal: "find bobble".into(),
        })
        .await
        .unwrap();
    assert!(corrected.contains("find bobble"));
    assert!(e.handle(old).await.is_err());
    let old = allow(&e);
    e.handle(Deny { ticket: ticket(&e) }).await.unwrap();
    assert!(e.handle(old).await.is_err());
    e.handle(demo()).await.unwrap();
    let old = allow(&e);
    e.handle(Revoke {
        grant: "all".into(),
    })
    .await
    .unwrap();
    assert!(e.handle(old).await.is_err());
}

struct Reply(&'static str);
impl Planner for Reply {
    async fn start(&self, _: &ContextText) -> Result<Vec<u8>> {
        match self.0 {
            "offline" | "authorization expired" => bail!("{}", self.0),
            "oversized" => Ok(vec![b' '; 1025]),
            raw => Ok(raw.as_bytes().to_vec()),
        }
    }
}

#[tokio::test]
async fn reject_invalid_unverified_or_failed_proposals() {
    let (_dir, e) = setup();
    for raw in [
        "offline",
        "authorization expired",
        "oversized",
        "not JSON",
        r#"{"kind":"shell","command":"anything"}"#,
        r#"{"kind":"capture"}"#,
        r#"{"kind":"clarify","extra":"redirect"}"#,
        r#"[{"kind":"clarify"},{"kind":"complete"}]"#,
        r#"{"kind":"complete"}"#,
        r#"{"kind":"open","target":"00000000-0000-0000-0000-000000000000"}"#,
    ] {
        let task = Task::new("find wisp").unwrap();
        assert!(e.plan_step(task, 0, &Reply(raw)).await.is_err(), "{raw}");
        assert!(e.state.lock().unwrap().pending.is_none());
    }
    e.handle(Ask {
        text: "scroll down".into(),
        preview: true,
    })
    .await
    .unwrap();
}

struct Delayed {
    started: Notify,
    finish: Notify,
}
impl Planner for Delayed {
    async fn start(&self, context: &ContextText) -> Result<Vec<u8>> {
        self.started.notify_one();
        self.finish.notified().await;
        Offline.start(context).await
    }
}

#[tokio::test]
async fn late_result_cannot_replace_new_work() {
    let (_dir, e) = setup();
    let planner = Delayed {
        started: Notify::new(),
        finish: Notify::new(),
    };
    let task = Task::new("find bobble").unwrap();
    let (late, new_ticket) = tokio::join!(e.plan_step(task, 0, &planner), async {
        planner.started.notified().await;
        e.handle(Stop).await.unwrap();
        e.handle(demo()).await.unwrap();
        planner.finish.notify_one();
        ticket(&e)
    });
    assert!(late.is_err());
    assert_eq!(ticket(&e), new_ticket);
}

#[tokio::test]
async fn changed_target_failed_verification_repetition_and_budget() {
    let (_dir, e) = setup();
    let mut task = Task::new("find wisp").unwrap();
    let old = task.context.options[0].id;
    task.page = Page::Projects;
    assert!(task.check_observation().is_err());
    assert!(task.verify(Page::Home).is_err());
    task.verify(Page::Projects).unwrap();
    assert!(task.current(old).is_err());
    assert!(task.verify(Page::Projects).is_err());
    task.seen.push(Page::Projects);
    task.phase = Phase::Open(task.context.options[0].id);
    let approval = Allow {
        ticket: Uuid::new_v4(),
        always: false,
    };
    assert!(
        e.advance(task, approval, 0)
            .await
            .unwrap_err()
            .to_string()
            .contains("budget")
    );
}
