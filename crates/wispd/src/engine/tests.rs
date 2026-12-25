use super::*;
use Command::*;

fn setup() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    (dir, Engine::new(path).unwrap())
}

#[tokio::test]
async fn legacy_control_ignored_and_speech_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    fs::write(&path, "control = 'manual'\nspeech = 'always'").unwrap();
    let engine = Engine::new(path.clone()).unwrap();
    assert_eq!(
        engine.state.lock().unwrap().settings.speech,
        SpeechMode::Always
    );
    engine
        .handle(AudioSource {
            source: Some("default".into()),
        })
        .await
        .unwrap();
    assert!(!fs::read_to_string(&path).unwrap().contains("control"));
    let engine = Engine::new(path).unwrap();
    assert_eq!(
        engine.state.lock().unwrap().settings.speech,
        SpeechMode::Always
    );
}

#[tokio::test]
async fn stop_invalidates_dispatch() {
    let (_dir, e) = setup();
    let permit = Permit {
        state: &e.state,
        epoch: 0,
    };
    e.handle(Stop).await.unwrap();
    assert!(
        permit
            .dispatch(|| -> Result<()> { panic!("dispatched after stop") })
            .is_err()
    );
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
        _=e.handle(Talk)=>panic!("must wait for previous task"),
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
            e.spoken(word.into(), 0)
                .await
                .unwrap()
                .ends_with("Cancelled")
        );
    }
    let token = e.handle(LiveToken).await.unwrap().parse().unwrap();
    e.handle(Stop).await.unwrap();
    assert_eq!(
        e.handle(LiveTurn { token }).await.unwrap_err().to_string(),
        "Cancelled"
    );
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
    let mut e = Engine::new(dir.path().join("config.toml")).unwrap();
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
        engine = Engine::new(dir.path().join("config.toml")).unwrap();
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
