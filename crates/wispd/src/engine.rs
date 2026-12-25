use crate::action::{Action, Plan, parse};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::PathBuf,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::watch;
use uuid::Uuid;
use wisp_protocol::Command;

pub trait Desktop {
    fn capabilities(&self) -> String;
    async fn resolve(&self, action: &Action) -> Result<Plan>;
    async fn execute(&self, plan: &Plan, permit: Permit<'_>) -> Result<String>;
}

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grants {
    allow: BTreeSet<String>,
}
struct Pending {
    ticket: Uuid,
    action: Action,
    plan: Plan,
    expires: Instant,
}
struct State {
    pending: Option<Pending>,
    grants: Grants,
    epoch: u64,
}
pub struct Engine<D> {
    desktop: D,
    state: Mutex<State>,
    path: PathBuf,
    cancel: watch::Sender<u64>,
    busy: tokio::sync::Mutex<()>,
}

/// The last cancellation check and process spawn share the stop/revoke lock.
/// No lock is held while waiting for an external process or user.
pub struct Permit<'a> {
    state: &'a Mutex<State>,
    epoch: u64,
}
impl Permit<'_> {
    pub fn dispatch<T>(self, spawn: impl FnOnce() -> Result<T>) -> Result<T> {
        let state = self.state.lock().unwrap();
        ensure!(state.epoch == self.epoch, "Cancelled before dispatch");
        spawn()
    }
}
impl<D: Desktop> Engine<D> {
    pub fn new(desktop: D, path: PathBuf) -> Result<Self> {
        let grants = match fs::read_to_string(&path) {
            Ok(s) => toml::from_str(&s).context("Invalid grants file")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Grants::default(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            desktop,
            path,
            state: Mutex::new(State {
                pending: None,
                grants,
                epoch: 0,
            }),
            cancel: watch::channel(0).0,
            busy: tokio::sync::Mutex::new(()),
        })
    }
    fn update(&self, state: &mut State, grant: &str, allow: bool) -> Result<()> {
        let mut set = state.grants.allow.clone();
        if allow {
            set.insert(grant.into());
        } else if grant == "all" {
            set.clear();
        } else {
            ensure!(set.remove(grant), "No such grant");
        }
        let next = Grants { allow: set };
        let dir = self.path.parent().context("Missing config directory")?;
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(toml::to_string(&next)?.as_bytes())?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        state.grants = next;
        Ok(())
    }
    fn invalidate(&self, state: &mut State) {
        state.pending = None;
        state.epoch += 1;
        self.cancel.send_replace(state.epoch);
    }
    pub async fn handle(&self, command: Command) -> Result<String> {
        self.handle_delayed(command, 0).await
    }
    pub async fn handle_delayed(&self, command: Command, delay_secs: u8) -> Result<String> {
        use Command::*;
        ensure!(
            delay_secs == 0 || (delay_secs <= 5 && matches!(command, Ask { .. } | Allow { .. })),
            "Invalid command delay"
        );
        let mut rx = self.cancel.subscribe();
        let epoch = *rx.borrow_and_update();
        {
            let mut state = self.state.lock().unwrap();
            if state
                .pending
                .as_ref()
                .is_some_and(|p| p.expires <= Instant::now())
            {
                state.pending = None;
            }
            match command {
                Stop => {
                    self.invalidate(&mut state);
                    return Ok("Stopped. Already dispatched actions cannot be undone.".into());
                }
                Revoke { grant } => {
                    self.invalidate(&mut state);
                    self.update(&mut state, &grant, false)?;
                    return Ok(format!("Revoked {grant}"));
                }
                Deny { ticket } => {
                    ensure!(
                        state.pending.as_ref().is_some_and(|p| p.ticket == ticket),
                        "Unknown or expired approval"
                    );
                    self.invalidate(&mut state);
                    return Ok("Denied".into());
                }
                Status => {
                    let mode = if self.busy.try_lock().is_err() {
                        "busy"
                    } else {
                        "idle"
                    };
                    let pending = state
                        .pending
                        .as_ref()
                        .map(|p| {
                            format!("{}  {}  [{}]", p.ticket, p.plan.description, p.plan.grant)
                        })
                        .unwrap_or_else(|| "none".into());
                    return Ok(format!(
                        "Wisp {mode} · typed local mode\n{}\nPending: {pending}\nGrants: {}",
                        self.desktop.capabilities(),
                        state
                            .grants
                            .allow
                            .iter()
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                _ => (),
            }
        }
        let _busy = self
            .busy
            .try_lock()
            .context("Busy. Stop the current request first.")?;
        tokio::select! {
            biased;
            _=rx.changed()=>bail!("Cancelled"),
            result=async {
                if delay_secs>0 {
                    tokio::time::sleep(Duration::from_secs(delay_secs.into())).await;
                }
                self.run(command,epoch).await
            }=>result,
        }
    }
    async fn run(&self, command: Command, epoch: u64) -> Result<String> {
        let (action, plan, always) = match command {
            Command::Ask { text, preview } => {
                let action = parse(&text)?;
                let plan = self.desktop.resolve(&action).await?;
                let mut state = self.state.lock().unwrap();
                ensure!(state.epoch == epoch, "Cancelled");
                let summary = format!("{}  [{}]", plan.description, plan.grant);
                if preview {
                    return Ok(format!("Preview: {summary}"));
                }
                ensure!(
                    state.pending.is_none(),
                    "Another approval is pending. See wisp status or wisp stop."
                );
                if !state.grants.allow.contains(&plan.grant) {
                    let ticket = Uuid::new_v4();
                    state.pending = Some(Pending {
                        ticket,
                        action,
                        plan,
                        expires: Instant::now() + Duration::from_secs(60),
                    });
                    return Ok(format!(
                        "Approval required: {summary}\nAllow once: wisp allow {ticket}\nAlways: wisp allow {ticket} --always\nDeny: wisp deny {ticket}\nExpires in 60 seconds."
                    ));
                }
                (action, plan, false)
            }
            Command::Allow { ticket, always } => {
                let mut state = self.state.lock().unwrap();
                ensure!(state.epoch == epoch, "Cancelled");
                ensure!(
                    state
                        .pending
                        .as_ref()
                        .is_some_and(|p| p.ticket == ticket && p.expires > Instant::now()),
                    "Unknown or expired approval"
                );
                let p = state.pending.take().unwrap();
                (p.action, p.plan, always)
            }
            _ => unreachable!(),
        };
        let current = self.desktop.resolve(&action).await?;
        ensure!(current == plan, "Target changed. Submit a new request.");
        let outcome = self
            .desktop
            .execute(
                &plan,
                Permit {
                    state: &self.state,
                    epoch,
                },
            )
            .await?;
        // A failed or cancelled first dispatch must never create a standing grant.
        if always {
            let mut state = self.state.lock().unwrap();
            ensure!(
                state.epoch == epoch,
                "Cancelled after dispatch. Check the desktop."
            );
            self.update(&mut state, &plan.grant, true)
                .with_context(|| format!("{outcome}. Could not save permission"))?;
        }
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests;
