use super::*;
use crate::action::Operation;
use Command::*;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use tokio::sync::Notify;

#[derive(Default)]
pub(super) struct Fake {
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
pub(super) fn setup() -> (tempfile::TempDir, Engine<Fake>) {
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

#[tokio::test]
async fn voice_requires_original_focus_and_uses_typed_approval() {
    let (_dir, e) = setup();
    for window in [None, Some(42)] {
        assert!(e.submit(ask(), 0, Origin::Voice { window }).await.is_err());
        assert!(e.state.lock().unwrap().pending.is_none());
    }
    let approval = e
        .submit(ask(), 0, Origin::Voice { window: Some(0) })
        .await
        .unwrap();
    assert!(approval.contains("Approval required"));
    assert_eq!(e.desktop.count.load(SeqCst), 0);
    let ticket = e.state.lock().unwrap().pending.as_ref().unwrap().ticket;
    e.handle(Allow {
        ticket,
        always: false,
    })
    .await
    .unwrap();
    assert_eq!(e.desktop.count.load(SeqCst), 1);
}

#[tokio::test]
async fn chatgpt_requires_fresh_one_time_approval_even_with_grant() {
    let (_dir, e) = setup();
    e.state
        .lock()
        .unwrap()
        .grants
        .allow
        .insert("zen:scroll".into());
    let proposal = || provider::Proposal {
        kind: Kind::Action,
        text: "scroll down".into(),
    };
    assert!(
        e.review_step(proposal(), "scroll", Some(1), 0)
            .await
            .is_err()
    );
    for stale in [true, false] {
        e.desktop.focus.store(0, SeqCst);
        e.review_step(proposal(), "scroll", Some(0), 0)
            .await
            .unwrap();
        let ticket = e.state.lock().unwrap().pending.as_ref().unwrap().ticket;
        assert!(
            e.handle(Allow {
                ticket,
                always: true
            })
            .await
            .is_err()
        );
        assert_eq!(e.desktop.count.load(SeqCst), 0);
        if stale {
            e.desktop.focus.store(1, SeqCst);
        }
        assert_eq!(
            e.handle(Allow {
                ticket,
                always: false
            })
            .await
            .is_err(),
            stale
        );
    }
    assert_eq!(e.desktop.count.load(SeqCst), 1);
    e.handle(Stop).await.unwrap();
    assert!(
        e.review_step(proposal(), "scroll", Some(0), 0)
            .await
            .is_err()
    );
    assert!(e.state.lock().unwrap().pending.is_none());
}

#[tokio::test]
async fn chatgpt_sharing_denial_and_logout_clear_work() {
    let (_dir, e) = setup();
    for (epoch, logout) in [false, true].into_iter().enumerate() {
        let ticket = Uuid::new_v4();
        e.pending_chat(
            epoch as u64,
            ticket,
            Decision::Share {
                model: "test".into(),
                goal: "private".into(),
                focus: None,
            },
        )
        .unwrap();
        assert!(
            e.handle(Allow {
                ticket,
                always: true
            })
            .await
            .is_err()
        );
        if logout {
            e.handle(Logout).await.unwrap();
        } else {
            e.handle(Deny { ticket }).await.unwrap();
        }
        assert!(
            e.handle(Allow {
                ticket,
                always: false
            })
            .await
            .is_err()
        );
        assert!(!e.handle(Status).await.unwrap().contains("private"));
    }
}

#[tokio::test]
async fn github_search_is_url_encoded_and_only_from_goal() {
    let dir = tempfile::tempdir().unwrap();
    let e = Engine::new(crate::linux::Linux, dir.path().join("grants.toml")).unwrap();
    let proposal = |text: &str| provider::Proposal {
        kind: Kind::Github,
        text: text.into(),
    };
    for query in ["elsewhere", "https://example.org", "a&b", ""] {
        assert!(
            e.review_step(proposal(query), "find fr-anz/wisp", None, 0)
                .await
                .is_err()
        );
    }
    let prompt = e
        .review_step(proposal("fr-anz/wisp"), "find fr-anz/wisp", None, 0)
        .await
        .unwrap();
    assert!(prompt.contains("https://github.com/search?type=repositories&q=fr-anz%2Fwisp"));
    e.handle(Stop).await.unwrap();
}

#[tokio::test]
async fn drive_preferences_survive_restart_but_session_consent_does_not() {
    let (_dir, e) = setup();
    let set = |mode| Mode { mode: Some(mode) };
    assert!(
        e.handle(Mode { mode: None })
            .await
            .unwrap()
            .contains("mode: autonomous")
    );
    for mode in [ControlMode::Manual, ControlMode::Autonomous] {
        e.handle(set(mode)).await.unwrap();
        e.handle(set(ControlMode::Session)).await.unwrap();
        assert!(!e.state.lock().unwrap().session);
        e.state.lock().unwrap().session = true;
        e.handle(Speech {
            mode: SpeechMode::Off,
        })
        .await
        .unwrap();
        let saved = fs::read_to_string(e.path.with_file_name("config.toml")).unwrap();
        assert!(!saved.contains("session"));
        let fresh = Engine::new(Fake::default(), e.path.clone()).unwrap();
        {
            let state = fresh.state.lock().unwrap();
            assert_eq!(state.mode, mode);
            assert!(!state.session);
        }
        e.handle(set(mode)).await.unwrap();
        assert!(!e.state.lock().unwrap().session);
    }
    for grant in ["all", "session"] {
        e.state.lock().unwrap().session = true;
        e.control.send_modify(|s| {
            s.active = true;
            s.mode = Some(ControlMode::Session);
        });
        let json = e
            .handle(WatchControlJson { after_seq: None })
            .await
            .unwrap();
        assert!(
            serde_json::from_str::<wisp_protocol::ControlState>(&json)
                .unwrap()
                .active
        );
        e.handle(Revoke {
            grant: grant.into(),
        })
        .await
        .unwrap();
        assert!(!e.state.lock().unwrap().session);
        assert_eq!(e.handle(WatchControl { after: None }).await.unwrap(), "off");
    }
}

pub(super) fn turn(goal: &str) -> Turn {
    Turn {
        goal: plain(goal, 120),
        status: "running",
        summary: String::new(),
        actions: 2,
    }
}

#[tokio::test]
async fn memory_bounds_reset_and_logout() {
    let (_dir, e) = setup();
    for clear in [Reset, Logout] {
        {
            let mut state = e.state.lock().unwrap();
            for i in 0..10 {
                state.current = Some(turn(&format!("open page {i}")));
                state.remember("done", "password is private");
            }
            assert_eq!(state.memory.len(), 8);
            assert_eq!(state.memory[0].goal, "open page 2");
            assert_eq!(state.memory[7].summary, "[redacted]");
            assert_eq!(turn("token=private").goal, "[redacted]");
        }
        e.handle(clear).await.unwrap();
        assert!(e.state.lock().unwrap().memory.is_empty());
    }
}

#[tokio::test]
async fn talk_redirects_before_reacquiring_busy_lock() {
    let (_dir, e) = setup();
    let busy = e.busy.lock().await;
    let mut cancelled = e.cancel.subscribe();
    e.state.lock().unwrap().current = Some(turn("open the issues"));
    tokio::select! {
        biased;
        _=e.handle(Talk{mode:None})=>panic!("must wait for previous task"),
        _=cancelled.changed()=>{}
    }
    drop(busy);
    let state = e.state.lock().unwrap();
    assert_eq!(state.epoch, 1);
    assert_eq!(state.memory[0].status, "redirected");
    assert_eq!(state.memory[0].goal, "open the issues");
}

#[tokio::test]
async fn spoken_stop_and_live_cancellation() {
    let (_dir, e) = setup();
    for word in ["Stop", "CANCEL", "never mind", "quit", "exit"] {
        assert!(
            e.spoken(word.into(), None, None, 0)
                .await
                .unwrap()
                .ends_with("Cancelled")
        );
    }
    let token = e.handle(LiveToken).await.unwrap().parse().unwrap();
    e.handle(Stop).await.unwrap();
    assert_eq!(
        e.handle(LiveTurn { mode: None, token })
            .await
            .unwrap_err()
            .to_string(),
        "Cancelled"
    );
    assert_eq!(e.desktop.count.load(SeqCst), 0);
}

#[tokio::test]
async fn microphone_preference_and_override() {
    let (dir, mut e) = setup();
    e.source_override = None;
    let set = |name: &str| AudioSource {
        source: Some(name.to_owned()),
    };
    assert_eq!(
        e.handle(set("clear_voice_laptop")).await.unwrap(),
        "Microphone: clear_voice_laptop"
    );
    assert!(e.handle(set("bad name")).await.is_err());
    e.handle(Speech {
        mode: SpeechMode::Off,
    })
    .await
    .unwrap();
    let mut e = Engine::new(Fake::default(), dir.path().join("grants.toml")).unwrap();
    e.source_override = None;
    assert!(
        e.handle(Status)
            .await
            .unwrap()
            .contains("Microphone: clear_voice_laptop")
    );
    e.source_override = Some("Micstream".into());
    assert!(
        e.handle(set("default"))
            .await
            .unwrap()
            .contains("Microphone: Micstream")
    );
    e.source_override = None;
    assert!(
        e.handle(Status)
            .await
            .unwrap()
            .contains("Microphone: default")
    );
    let saved = fs::read_to_string(dir.path().join("config.toml")).unwrap();
    assert!(!saved.contains("audio_source"));
}

#[tokio::test]
async fn stt_persists_across_restarts() {
    let (dir, mut engine) = setup();
    let query = || Stt { backend: None };
    assert!(engine.handle(query()).await.unwrap().contains("STT auto"));
    for backend in [SttBackend::Parakeet, SttBackend::Whisper, SttBackend::Auto] {
        engine
            .handle(Stt {
                backend: Some(backend),
            })
            .await
            .unwrap();
        engine = Engine::new(Fake::default(), dir.path().join("grants.toml")).unwrap();
        let expected = format!("STT {backend}");
        for cmd in [query(), Status] {
            let report = engine.handle(cmd).await.unwrap();
            assert!(
                report.contains(&expected)
                    && report.contains("Parakeet:")
                    && report.contains("Whisper:")
            );
        }
    }
}
