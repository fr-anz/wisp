use super::*;
use crate::action::Operation;
use Command::*;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use tokio::sync::Notify;

#[derive(Default)]
struct Fake {
    focus: AtomicU64,
    count: AtomicU64,
    ready: Notify,
    hold: std::sync::atomic::AtomicBool,
}
impl Desktop for Fake {
    fn capabilities(&self) -> String {
        "fake".into()
    }
    async fn resolve(&self, _: &Action) -> Result<Plan> {
        Ok(Plan {
            grant: "zen:scroll".into(),
            description: "scroll".into(),
            operation: Operation::Keys {
                window: self.focus.load(SeqCst),
                keys: vec!["Page_Down"],
            },
        })
    }
    async fn execute(&self, _: &Plan, permit: Permit<'_>) -> Result<String> {
        if self.hold.load(SeqCst) {
            self.ready.notify_one();
            std::future::pending::<()>().await;
        }
        permit.dispatch(|| {
            self.count.fetch_add(1, SeqCst);
            Ok("sent".into())
        })
    }
}
fn ask() -> Command {
    Ask {
        text: "scroll down".into(),
        preview: false,
    }
}
async fn request(e: &Engine<Fake>) -> Uuid {
    e.handle(ask()).await.unwrap();
    e.state.lock().unwrap().pending.as_ref().unwrap().ticket
}
fn setup() -> (tempfile::TempDir, Engine<Fake>) {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::new(Fake::default(), dir.path().join("grants.toml")).unwrap();
    (dir, e)
}
#[tokio::test]
async fn focus_change_denial_stop_expiry() {
    let (_dir, e) = setup();
    e.handle(Ask {
        text: "scroll down".into(),
        preview: true,
    })
    .await
    .unwrap();
    let ticket = request(&e).await;
    e.desktop.focus.store(2, SeqCst);
    assert!(
        e.handle(Allow {
            ticket,
            always: true
        })
        .await
        .is_err()
    );
    assert!(!e.path.exists());
    for i in 0..3 {
        let ticket = request(&e).await;
        match i {
            0 => {
                e.handle(Deny { ticket }).await.unwrap();
            }
            1 => {
                e.handle(Stop).await.unwrap();
            }
            _ => e.state.lock().unwrap().pending.as_mut().unwrap().expires = Instant::now(),
        }
        assert!(
            e.handle(Allow {
                ticket,
                always: false
            })
            .await
            .is_err()
        );
    }
    assert_eq!(e.desktop.count.load(SeqCst), 0)
}
#[tokio::test]
async fn grant_lifecycle() {
    let (_dir, e) = setup();
    let ticket = request(&e).await;
    e.handle(Allow {
        ticket,
        always: false,
    })
    .await
    .unwrap();
    assert!(
        e.handle(Allow {
            ticket,
            always: false
        })
        .await
        .is_err()
    );
    let ticket = request(&e).await;
    e.handle(Allow {
        ticket,
        always: true,
    })
    .await
    .unwrap();
    assert_eq!(e.desktop.count.load(SeqCst), 2);
    let e = Engine::new(Fake::default(), e.path).unwrap();
    e.handle(ask()).await.unwrap();
    e.handle(Revoke {
        grant: "zen:scroll".into(),
    })
    .await
    .unwrap();
    request(&e).await;
    assert_eq!(e.desktop.count.load(SeqCst), 1)
}
#[tokio::test]
async fn stop_while_blocked() {
    let (_dir, e) = setup();
    let ticket = request(&e).await;
    e.desktop.hold.store(true, SeqCst);
    let (result, ()) = tokio::join!(
        e.handle(Allow {
            ticket,
            always: true
        }),
        async {
            e.desktop.ready.notified().await;
            e.handle(Stop).await.unwrap();
        }
    );
    assert!(result.is_err());
    assert!(!e.path.exists());
    assert_eq!(e.desktop.count.load(SeqCst), 0)
}

#[tokio::test]
async fn revoke_during_automatic_action() {
    let (_dir, e) = setup();
    let ticket = request(&e).await;
    e.handle(Allow {
        ticket,
        always: true,
    })
    .await
    .unwrap();
    e.desktop.hold.store(true, SeqCst);
    let (result, ()) = tokio::join!(e.handle(ask()), async {
        e.desktop.ready.notified().await;
        e.handle(Revoke {
            grant: "all".into(),
        })
        .await
        .unwrap();
    });
    assert!(result.is_err());
    request(&e).await;
    assert_eq!(e.desktop.count.load(SeqCst), 1);
}
#[tokio::test]
async fn unrelated_ticket_cannot_approve_or_discard() {
    let (_dir, e) = setup();
    let ticket = request(&e).await;
    assert!(
        e.handle(Allow {
            ticket: Uuid::new_v4(),
            always: true
        })
        .await
        .is_err()
    );
    assert!(
        e.handle(Deny {
            ticket: Uuid::new_v4()
        })
        .await
        .is_err()
    );
    assert!(e.handle(ask()).await.is_err());
    e.handle(Deny { ticket }).await.unwrap();
    assert_eq!(e.desktop.count.load(SeqCst), 0);
}
