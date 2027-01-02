use super::*;
use Command::*;

fn setup() -> (tempfile::TempDir, Engine) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let sessions = crate::chatgpt::Sessions::isolated();
    (dir, Engine::with_sessions(path, sessions).unwrap())
}

#[test]
fn every_safe_message_survives_the_task_reply_path_whole() {
    use crate::safe_message::SafeMessage;

    for &message in SafeMessage::ALL {
        let expected = format!("Error: {message}");
        // Stay within the existing display budget, including the Error prefix.
        assert!(expected.chars().count() <= 200, "{message}");
        for error in [
            anyhow::Error::new(message),
            anyhow::Error::new(message).context("password=private context"),
        ] {
            let result = Err(error);
            let (phase, reply) = task_reply(&result, None);
            assert_eq!(phase, "error");
            assert_eq!(reply, expected);
        }
    }
}

#[test]
fn task_reply_keeps_untrusted_successes_and_errors_filtered() {
    for secret in [
        "password=planted-password",
        "token=planted-token",
        "sk-planted-key",
    ] {
        for message in [secret.to_owned(), format!("Heard: open files\n{secret}")] {
            let result = Ok(message);
            assert_eq!(task_reply(&result, None), ("done", "[redacted]".into()));
        }
        let mut current = turn("open files");
        current.summary = secret.into();
        assert_eq!(
            task_reply(&Ok("done".into()), Some(&current)),
            ("done", "[redacted]".into())
        );
        let result = Err(anyhow::anyhow!(secret.to_owned()));
        let (phase, reply) = task_reply(&result, None);
        assert_eq!(phase, "error");
        assert_eq!(
            reply,
            "Error: Wisp hid this message because it may contain private information."
        );
    }
    assert_eq!(
        task_reply(
            &Ok("Heard: open files\nOpened Files.\nDetails".into()),
            None
        ),
        ("done", "Opened Files.".into())
    );
}

#[tokio::test]
async fn failed_task_publishes_an_error_but_only_remembers_task_failed() {
    let (_dir, engine) = setup();
    engine.state.lock().unwrap().current = Some(turn("open files"));
    // Rejected before compositor, capture, microphone, or provider access.
    let result = engine
        .handle(Drive {
            goal: String::new(),
        })
        .await;
    assert!(result.is_err());
    let control = engine.control.borrow();
    assert_eq!(control.phase, "error");
    assert_eq!(control.reply, "Error: Expected a plain text goal");
    let state = engine.state.lock().unwrap();
    assert!(state.current.is_none());
    let saved = state.memory.last().unwrap();
    assert_eq!(saved.status, "error");
    assert_eq!(saved.summary, "Task failed");
}

#[test]
fn settings_writes_replace_links_without_touching_their_targets() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("other");
    fs::write(&target, "original").unwrap();
    for name in ["provider.toml", "config.toml"] {
        let path = dir.path().join(name);
        symlink(&target, &path).unwrap();
        assert!(wisp_protocol::read_settings(&path).is_err());
        Engine::save(&path, &Settings::default()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");
    }
}

fn assert_voice_settings(
    engine: &Engine,
    stt: SttBackend,
    source: Option<&str>,
    speech: SpeechMode,
) {
    let state = engine.state.lock().unwrap();
    assert_eq!(state.settings.stt, stt);
    assert_eq!(state.settings.audio_source.as_deref(), source);
    assert_eq!(state.settings.speech, speech);
    assert!(
        state
            .speech
            .status()
            .starts_with(&format!("Spoken replies: {speech:?} ·")),
        "running speech output must match the saved preference"
    );
}

#[tokio::test]
async fn voice_settings_invalid_source_preserves_file_and_running_state() -> Result<()> {
    let (_dir, engine) = setup();
    Engine::save(&engine.path, &engine.state.lock().unwrap().settings)?;
    let before = fs::read(&engine.path)?;
    assert!(
        engine
            .handle(VoiceSettings {
                stt: SttBackend::Whisper,
                audio_source: "invalid@source".into(),
                speech: SpeechMode::Always,
            })
            .await
            .is_err()
    );
    assert_eq!(fs::read(&engine.path)?, before);
    assert_voice_settings(&engine, SttBackend::Auto, None, SpeechMode::Off);
    Ok(())
}

#[tokio::test]
async fn voice_settings_save_failure_preserves_file_and_running_state() -> Result<()> {
    let (_dir, mut engine) = setup();
    Engine::save(&engine.path, &engine.state.lock().unwrap().settings)?;
    let path = engine.path.clone();
    let before = fs::read(&path)?;
    // A regular file as the parent makes persistence fail even when running as root.
    engine.path = path.join("config.toml");
    assert!(
        engine
            .handle(VoiceSettings {
                stt: SttBackend::Whisper,
                audio_source: "usb".into(),
                speech: SpeechMode::Always,
            })
            .await
            .is_err()
    );
    assert_eq!(fs::read(&path)?, before);
    assert_voice_settings(&engine, SttBackend::Auto, None, SpeechMode::Off);
    Ok(())
}

#[tokio::test]
async fn voice_settings_success_persists_all_values_and_updates_running_state() -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let (_dir, engine) = setup();
    {
        let mut state = engine.state.lock().unwrap();
        state.settings.reasoning_effort = Some("high".into());
        state.settings.chatgpt_model = Some("saved-model".into());
        Engine::save(&engine.path, &state.settings)?;
    }
    let inode = fs::metadata(&engine.path)?.ino();
    engine
        .handle(VoiceSettings {
            stt: SttBackend::Whisper,
            audio_source: "usb".into(),
            speech: SpeechMode::Always,
        })
        .await?;
    assert_ne!(fs::metadata(&engine.path)?.ino(), inode);
    assert_voice_settings(
        &engine,
        SttBackend::Whisper,
        Some("usb"),
        SpeechMode::Always,
    );
    let saved: Settings = toml::from_str(&fs::read_to_string(&engine.path)?)?;
    assert_eq!(saved.stt, SttBackend::Whisper);
    assert_eq!(saved.audio_source.as_deref(), Some("usb"));
    assert_eq!(saved.speech, SpeechMode::Always);
    assert_eq!(saved.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(saved.chatgpt_model.as_deref(), Some("saved-model"));

    engine
        .handle(VoiceSettings {
            stt: SttBackend::Auto,
            audio_source: "default".into(),
            speech: SpeechMode::Off,
        })
        .await?;
    assert_voice_settings(&engine, SttBackend::Auto, None, SpeechMode::Off);
    let saved: Settings = toml::from_str(&fs::read_to_string(&engine.path)?)?;
    assert!(saved.audio_source.is_none());
    assert_eq!(saved.stt, SttBackend::Auto);
    assert_eq!(saved.speech, SpeechMode::Off);
    Ok(())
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
async fn stop_interrupts_provider_backoff() -> Result<()> {
    let (_dir, engine) = setup();
    let mut cancel = engine.cancel.subscribe();
    let delay = crate::provider::retry_delay(&mut cancel, std::time::Duration::from_secs(60));
    tokio::pin!(delay);
    tokio::select! {
        biased;
        _ = &mut delay => panic!("delay finished before Stop"),
        result = engine.handle(Stop) => { result?; }
    }
    let result = tokio::time::timeout(std::time::Duration::from_secs(1), delay).await?;
    assert_eq!(result.unwrap_err().to_string(), "Cancelled");
    Ok(())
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

fn legacy_message_cache(dir: &std::path::Path) -> SkillCache {
    let entry = |pattern: &str, steps: &[&str]| {
        serde_json::json!({
            "id": uuid::Uuid::new_v4(),
            "pattern": pattern,
            "app_id": "firefox",
            "steps": steps,
            "hits": 0,
            "failures": 0,
            "last_used": 0,
        })
    };
    let entries = [
        entry("wait locally", &["wait"]),
        entry("message Alice {arg0}", &["submit {arg0}"]),
        entry("message Alice {arg0}", &["type {arg0}", "key Return"]),
        entry("message Alice {arg0}", &["click 20 30", "type {arg0}"]),
    ];
    let path = dir.join("legacy-skills.json");
    std::fs::write(&path, serde_json::to_vec(&entries).unwrap()).unwrap();
    SkillCache::open(path).unwrap()
}

#[tokio::test]
async fn reset_does_not_restore_committing_replay_for_changed_instructions() {
    let (dir, e) = setup();
    *e.skills.lock().unwrap() = Some(legacy_message_cache(dir.path()));
    // Only the instruction changes; the focused app/window stays the same.
    for reset in [false, true] {
        if reset {
            e.state
                .lock()
                .unwrap()
                .memory
                .push(turn("message Alice hello"));
            e.handle(Reset).await.unwrap();
            assert!(e.state.lock().unwrap().memory.is_empty());
        }
        let skills = e.skills.lock().unwrap();
        let cache = skills.as_ref().unwrap();
        assert!(cache.match_goal("wait locally", Some("firefox")).is_some());
        assert!(
            cache
                .match_goal("message Alice hello", Some("firefox"))
                .is_none()
        );
        assert!(
            cache
                .match_goal("message Alice later but do not send", Some("firefox"))
                .is_none()
        );
    }
}

#[tokio::test]
async fn reset_does_not_restore_committing_replay_for_changed_window() {
    let (dir, e) = setup();
    *e.skills.lock().unwrap() = Some(legacy_message_cache(dir.path()));
    let original = crate::linux::desktop::Window {
        id: 7,
        pid: 6,
        app_id: "firefox".into(),
        title: "Alice".into(),
        is_focused: true,
        workspace_id: 1,
        layout: serde_json::Value::Null,
    };
    let mut changed = original.clone();
    changed.id = 8;
    // Only the window changes; the app and instruction stay identical.
    for reset in [false, true] {
        if reset {
            e.handle(Reset).await.unwrap();
        }
        let skills = e.skills.lock().unwrap();
        let cache = skills.as_ref().unwrap();
        assert!(cache.match_goal("wait locally", Some("firefox")).is_some());
        for window in [&original, &changed] {
            assert!(
                cache
                    .match_goal("message Alice hello", Some(&window.app_id))
                    .is_none(),
                "window {}",
                window.id
            );
        }
    }
}

#[tokio::test]
async fn talk_and_ptt_redirect_before_reacquiring_busy_lock() {
    for command in [Talk, Ptt] {
        let (_dir, e) = setup();
        let busy = e.busy.lock().await;
        let mut cancelled = e.cancel.subscribe();
        e.state.lock().unwrap().current = Some(turn("open the issues"));
        tokio::select! {
            biased;
            _=e.handle(command)=>panic!("must wait for previous task"),
            _=cancelled.changed()=>{}
        }
        drop(busy);
        let state = e.state.lock().unwrap();
        assert_eq!(state.epoch, 1);
        assert_eq!(state.memory[0].status, "redirected");
        assert_eq!(state.memory[0].goal, "open the issues");
    }
}

#[tokio::test]
async fn spoken_stop_and_live_cancellation() {
    let (_dir, e) = setup();
    for word in ["Stop", "CANCEL", "never mind", "nevermind", "quit", "exit"] {
        for focus in [
            None,
            Some(voice::Focus {
                id: 7,
                app_id: "firefox".into(),
            }),
        ] {
            assert!(
                e.spoken((word.into(), focus), 0)
                    .await
                    .unwrap()
                    .ends_with("Cancelled")
            );
        }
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
    assert!(e.handle(set("12")).await.is_err());
    let status = e
        .handle(Speech {
            mode: SpeechMode::Always,
        })
        .await
        .unwrap();
    assert!(status.contains("native audio"));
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

// Isolate the Whisper fixture and model overrides from other tests.
#[tokio::test]
async fn ptt_toggle_release_and_discard() {
    use std::os::unix::fs::PermissionsExt;
    if std::env::var_os("WISP_TEST_PTT_CHILD").is_none() {
        let fixture = tempfile::tempdir().unwrap();
        let dir = fixture.path();
        let file = dir.join("whisper-cli");
        fs::write(
            &file,
            "#!/bin/sh\n/usr/bin/cat >/dev/null; echo 'Never mind.'\n",
        )
        .unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "engine::tests::ptt_toggle_release_and_discard"])
            .env("WISP_TEST_PTT_CHILD", "1")
            .env("PATH", dir)
            .env("WISP_MODEL", dir.join("whisper-cli"))
            .env("WISP_VAD_MODEL", dir.join("whisper-cli"))
            .env_remove("WISP_AUDIO_SOURCE")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let (_dir, engine) = setup();
    engine.state.lock().unwrap().settings.stt = SttBackend::Whisper;
    for (start, end) in [(Ptt, Ptt), (Ptt, Release), (Listen, Release), (Ptt, Stop)] {
        let mut events = engine.control.subscribe();
        assert!(engine.handle(start).await.unwrap().contains("Listening"));
        tokio::time::timeout(
            Duration::from_secs(1),
            events.wait_for(|s| s.phase == "listening" && s.level > 0.),
        )
        .await
        .unwrap()
        .unwrap();
        let discard = matches!(end, Stop);
        let reply = engine.handle(end).await.unwrap();
        assert!(engine.state.lock().unwrap().recording.is_none());
        if discard {
            assert_eq!(engine.control.borrow().phase, "idle");
            assert!(engine.handle(Release).await.is_err());
        } else {
            assert!(reply.contains("Heard: Never mind"));
        }
    }
}

#[test]
fn permission_prompt_restores_the_interrupted_phase() {
    let mut state = ControlState {
        active: true,
        phase: "observing".into(),
        ..ControlState::idle(4)
    };
    let mut before = None;
    assert!(!permission_state(&mut state, &mut before, None));
    assert!(permission_state(&mut state, &mut before, Some(false)));
    assert_eq!((state.phase.as_str(), state.seq), ("permission", 5));
    let first = state.action.clone();
    assert!(permission_state(&mut state, &mut before, Some(true)));
    assert!(state.action != first && state.action.contains("Allow Remote Interaction"));
    assert!(permission_state(&mut state, &mut before, None));
    assert_eq!(
        (state.phase.as_str(), state.action.as_str()),
        ("observing", "")
    );
    // A stop while the dialog is open wins over the interrupted phase.
    permission_state(&mut state, &mut before, Some(false));
    state = ControlState::idle(9);
    assert!(!permission_state(&mut state, &mut before, None));
    assert_eq!(state.phase, "idle");
}

#[tokio::test]
async fn disabled_provider_preserves_validation_across_startup_reload_and_tasks() {
    use crate::{provider::Input, safe_message::SafeMessage};
    let (dir, engine) = setup();
    for (text, expected) in [
        (
            "endpoint='not a URL'\nmodel='test'",
            SafeMessage::PROVIDER_URL,
        ),
        (
            "endpoint='http://example.org/chat/completions'\nmodel='test'",
            SafeMessage::PROVIDER_URL,
        ),
        (
            "endpoint='https://example.org/chat/completions'\nmodel='test'\nmax_tokens=0",
            SafeMessage::PROVIDER_TOKEN_LIMIT,
        ),
        (
            "endpoint='token=planted-token",
            SafeMessage::PROVIDER_CONFIG,
        ),
    ] {
        fs::write(dir.path().join("provider.toml"), text).unwrap();
        let startup = Engine::new(dir.path().join("config.toml")).unwrap();
        let check = |error: anyhow::Error| {
            assert_eq!(
                error.downcast_ref::<SafeMessage>().unwrap().to_string(),
                expected.to_string()
            );
            assert!(!format!("{error:#}").contains("planted-token"));
            assert_eq!(
                task_reply(&Err(error), None).1,
                format!("Error: {expected}")
            );
        };
        check(engine.handle(ReloadProvider).await.unwrap_err());
        for current in [&engine, &startup] {
            check(current.handle(Model { slug: None }).await.unwrap_err());
            let mut provider = current.provider.lock().await;
            assert_eq!(provider.status_snapshot().summary, expected.to_string());
            check(provider.vision_model().await.unwrap_err());
            check(
                provider
                    .infer(
                        Input::Drive {
                            goal: "test",
                            png: &[],
                        },
                        || Ok(()),
                        tokio::sync::watch::channel(0).1,
                        |_| (),
                    )
                    .await
                    .err()
                    .expect("disabled provider inferred"),
            );
        }
    }
}

#[tokio::test]
async fn provider_changes_are_live_private_and_persistent() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, e) = setup();
    let path = dir.path().join("provider.toml");
    let effort = |s: &str| Effort {
        effort: Some(s.into()),
    };
    e.handle(effort("high")).await.unwrap();
    assert!(
        Engine::new(dir.path().join("config.toml"))
            .unwrap()
            .provider
            .lock()
            .await
            .status()
            .contains("effort high")
    );
    fs::write(&path, "endpoint='https://example.org/v1/chat/completions'\nmodel='first'\nkeyring=true\nvision=true\nmax_tokens=99").unwrap();
    let token = e.handle(LiveToken).await.unwrap();
    assert!(e.handle(ReloadProvider).await.unwrap().contains("first"));
    assert_ne!(token, e.handle(LiveToken).await.unwrap());
    assert_eq!(
        e.handle(Model {
            slug: Some("second".into())
        })
        .await
        .unwrap(),
        "* second"
    );
    assert_eq!(e.handle(effort("low")).await.unwrap(), "effort low");
    assert!(
        e.provider
            .lock()
            .await
            .status()
            .contains("second · vision true · effort low")
    );
    let text = fs::read_to_string(&path).unwrap();
    let saved: toml::Table = toml::from_str(&text).unwrap();
    assert_eq!(saved["model"].as_str(), Some("second"));
    assert_eq!(saved["keyring"].as_bool(), Some(true));
    assert_eq!(saved["max_tokens"].as_integer(), Some(99));
    assert_eq!(saved["reasoning_effort"].as_str(), Some("low"));
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(e.handle(effort("bogus")).await.is_err());
    assert!(
        e.handle(Model {
            slug: Some("\n".into())
        })
        .await
        .is_err()
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), text);
    e.handle(effort("default")).await.unwrap();
    assert!(
        !fs::read_to_string(&path)
            .unwrap()
            .contains("reasoning_effort")
    );
    fs::write(&path, "invalid").unwrap();
    assert!(e.handle(ReloadProvider).await.is_err());
    assert!(e.handle(Model { slug: None }).await.is_err());
    fs::remove_file(path).unwrap();
    assert!(
        e.handle(ReloadProvider)
            .await
            .unwrap()
            .contains("effort high")
    );
    e.handle(effort("none")).await.unwrap();
    assert!(
        !fs::read_to_string(dir.path().join("config.toml"))
            .unwrap()
            .contains("reasoning_effort")
    );
}

#[tokio::test]
async fn chatgpt_model_is_saved_beside_other_settings() {
    let (dir, e) = setup();
    let models = [("gpt-a", "GPT-A"), ("gpt-b", "GPT-B")];
    e.handle(Effort {
        effort: Some("low".into()),
    })
    .await
    .unwrap();
    *e.provider.lock().await =
        Provider::ChatGpt(crate::chatgpt::Account::with_models(&models, None));
    let path = dir.path().join("config.toml");
    let before = fs::read_to_string(&path).unwrap();
    let choose = |slug: &str| {
        e.handle(Model {
            slug: Some(slug.into()),
        })
    };
    assert!(choose("gpt-x").await.is_err());
    e.handle(Model { slug: None }).await.unwrap_err(); // Signed out, so it cannot refresh.
    assert_eq!(fs::read_to_string(&path).unwrap(), before);

    assert!(choose("GPT-B").await.unwrap().starts_with("* GPT-B"));
    let restarted = Engine::new(path).unwrap();
    let provider = restarted.provider.lock().await;
    let Provider::ChatGpt(account) = &*provider else {
        panic!("expected ChatGPT")
    };
    assert_eq!(account.preferred.as_deref(), Some("gpt-b"));
    assert_eq!(account.effort.as_deref(), Some("low"));
}

#[tokio::test]
async fn compatible_catalog_and_offline_fallback() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (dir, e) = setup();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    fs::write(
        dir.path().join("provider.toml"),
        format!(
            "endpoint='http://{}/api/v1/chat/completions'\nmodel='selected'",
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    e.handle(ReloadProvider).await.unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = String::new();
        BufReader::new(&mut stream)
            .read_line(&mut request)
            .await
            .unwrap();
        assert_eq!(request, "GET /api/v1/models HTTP/1.1\r\n");
        let body = r#"{"data":[{"id":"other"},{"id":"selected"},{"id":"bad\nname"}]}"#;
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    });
    assert_eq!(
        e.handle(Model { slug: None }).await.unwrap(),
        "* selected\n  other"
    );
    server.await.unwrap();
    assert_eq!(e.handle(Model { slug: None }).await.unwrap(), "* selected");
}

impl Engine {
    pub(crate) fn is_busy(&self) -> bool {
        self.busy.try_lock().is_err()
    }

    pub(crate) fn assert_idle(&self, seq: u64) {
        assert!(!self.is_busy());
        assert_eq!(
            serde_json::to_value(&*self.control.borrow()).unwrap(),
            serde_json::to_value(ControlState::idle(seq)).unwrap()
        );
    }
}

fn delayed_drive(engine: &Engine) -> impl Future<Output = Result<String>> + '_ {
    engine.handle_delayed(
        Drive {
            goal: "open files".into(),
        },
        5,
    )
}

#[tokio::test]
async fn dropping_delayed_drive_releases_busy_and_clears_control() {
    let (_dir, engine) = setup();
    {
        let mut drive = std::pin::pin!(delayed_drive(&engine));
        tokio::select! {
            biased;
            result = &mut drive => panic!("drive completed before delay: {result:?}"),
            _ = std::future::ready(()) => {}
        }
        assert!(engine.is_busy());
        assert!(!engine.control.borrow().active);
    }
    engine.assert_idle(1);
}

#[tokio::test]
async fn stop_cancels_delayed_drive_and_resets_active_control() -> Result<()> {
    let (_dir, engine) = setup();
    let mut drive = std::pin::pin!(delayed_drive(&engine));
    tokio::select! {
        biased;
        result = &mut drive => panic!("drive completed before delay: {result:?}"),
        _ = std::future::ready(()) => {}
    }
    assert!(engine.is_busy());
    engine.control.send_replace(ControlState {
        active: true,
        phase: "acting".into(),
        ..ControlState::idle(7)
    });
    let budget = Duration::from_millis(25);
    let start = std::time::Instant::now();
    tokio::time::timeout(budget, engine.handle(Stop)).await??;
    assert!(start.elapsed() < budget);
    assert_eq!(engine.state.lock().unwrap().epoch, 1);
    assert_eq!(
        tokio::time::timeout(Duration::from_millis(200), drive)
            .await?
            .unwrap_err()
            .to_string(),
        "Cancelled"
    );
    engine.assert_idle(8);
    Ok(())
}

#[test]
fn memory_redacts_goals_and_summaries_without_losing_ordinary_replies() {
    let (_dir, engine) = setup();
    let mut state = engine.state.lock().unwrap();
    let reply = "Opened the disk-usage report.";
    for secret in [
        "Bearer example",
        "sk-example",
        "password=example",
        "api_key=example",
        "token=example",
        "123456",
        "OTP 123 456",
        "Verification code 123-456",
    ] {
        assert_eq!(plain(secret, 120), "[redacted]");
        state.current = Some(turn(secret));
        state.remember("done", reply);
        let saved = state.memory.last().unwrap();
        assert_eq!(saved.goal, "[redacted]");
        assert!(saved.summary.is_empty());

        state.current = Some(turn("open files"));
        state.remember("done", secret);
        assert_eq!(state.memory.last().unwrap().summary, "[redacted]");
    }
    state.current = Some(turn("open files"));
    state.remember("done", reply);
    let saved = state.memory.last().unwrap();
    assert_eq!(saved.goal, "open files");
    assert_eq!(saved.summary, reply);
}

#[test]
fn hud_freezes_pose_for_screen_comparisons() {
    let state = include_str!("../../../ui/src/hud_state.rs");
    assert!(state.contains("self.freeze_requested.is_some()"));
    assert!(state.contains("still: self.still()"));
    let avatar = include_str!("../../../ui/src/avatar.rs");
    assert!(avatar.contains("if motion.still"));
    assert!(avatar.contains("if self.still"));
    assert!(avatar.contains(r#"include_str!("wisp.wgsl")"#));
    let shader = include_str!("../../../ui/src/wisp.wgsl");
    assert!(shader.contains("@fragment fn fs_main"));
}

#[tokio::test]
async fn lost_sharing_ends_the_task_before_its_reason_is_known() {
    for stopped in [true, false] {
        let (_dir, engine) = setup();
        let mut rx = engine.cancel.subscribe();
        let other = engine.cancel.subscribe();
        let (token, epoch) = {
            let state = engine.state.lock().unwrap();
            (state.live_token, state.epoch)
        };
        engine.control.send_modify(|s| {
            s.active = true;
            s.phase = "acting".into();
            s.heard = "open files".into();
        });
        let (tell, why) = oneshot::channel();
        let why = async { (why.await.unwrap(), anyhow::anyhow!("ended")) };
        let mut ending = Box::pin(engine.sharing_lost(epoch, why, &mut rx));
        assert!(ending.as_mut().now_or_never().is_none());
        // Nothing may act, and a live voice session may not go on.
        assert!(other.has_changed().unwrap());
        assert_ne!(engine.state.lock().unwrap().live_token, token);
        assert!(!engine.control.borrow().active);
        tell.send(stopped).unwrap();
        match ending.now_or_never().unwrap() {
            Ok((epoch, _)) => {
                assert!(!stopped);
                assert_eq!(epoch, engine.state.lock().unwrap().epoch);
                assert_eq!(engine.control.borrow().heard, "open files");
            }
            Err(error) => assert!(stopped && error.to_string() == "ended"),
        }
    }
}

#[tokio::test]
async fn stop_interrupts_the_wait_for_why_sharing_ended() {
    let (_dir, engine) = setup();
    let mut rx = engine.cancel.subscribe();
    let epoch = engine.state.lock().unwrap().epoch;
    let mut ending = Box::pin(engine.sharing_lost(epoch, std::future::pending(), &mut rx));
    assert!(ending.as_mut().now_or_never().is_none());
    engine.handle(Command::Stop).await.unwrap();
    let error = ending.now_or_never().unwrap().unwrap_err();
    assert_eq!(error.to_string(), "Cancelled");
}

#[tokio::test]
async fn a_stop_before_lost_sharing_is_handled_wins() {
    let (_dir, engine) = setup();
    let mut rx = engine.cancel.subscribe();
    let epoch = engine.state.lock().unwrap().epoch;
    engine.handle(Command::Stop).await.unwrap();
    // The next request already owns the state.
    let next = {
        let mut state = engine.state.lock().unwrap();
        state.current = Some(turn("open files"));
        (state.epoch, state.live_token)
    };
    let fault = async { (false, anyhow::anyhow!("ended")) };
    let error = engine
        .sharing_lost(epoch, fault, &mut rx)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Cancelled");
    let state = engine.state.lock().unwrap();
    assert_eq!((state.epoch, state.live_token), next);
    assert!(state.current.is_some());
}
