//! Single-writer workflow cache. Call record only after the driver verifies the
//! whole run. Replay is a proposal and still requires the driver's live checks.
use crate::{
    fastpath::{blocked, valid_app},
    provider::safe,
    speech::plain,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    io::{ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;
use uuid::Uuid;

const LIMIT: usize = 128;
const ARG: &str = "{arg0}";

#[derive(Clone, Copy, Default)]
pub struct SkillScope<'a> {
    pub app_id: Option<&'a str>,
    pub window_id: Option<u64>,
    pub window_title: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SessionBinding {
    epoch: u64,
    window_id: u64,
    window_title: String,
}

impl SkillScope<'_> {
    fn binding(self, epoch: u64) -> Option<SessionBinding> {
        self.app_id?;
        let window_title = normalize(self.window_title?);
        if window_title.is_empty() {
            return None;
        }
        Some(SessionBinding {
            epoch,
            window_id: self.window_id?,
            window_title,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Skill {
    pub id: Uuid,
    pub pattern: String,
    pub app_id: Option<String>,
    pub steps: Vec<String>,
    pub hits: u32,
    pub failures: u32,
    pub last_used: u64,
    // Window titles are private and window IDs can be reused across sessions.
    #[serde(skip)]
    session: Option<SessionBinding>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct SkillMatch {
    pub skill_id: Uuid,
    pub steps: Vec<String>,
    pub summary: String,
}

pub struct SkillCache {
    path: PathBuf,
    skills: Vec<Skill>,
    session_epoch: u64,
}

fn clean(s: &str, limit: usize) -> bool {
    safe(s, limit)
        && !blocked(s)
        && !s.to_ascii_lowercase().contains("[redacted]")
        && !s.contains(ARG)
        && plain(s, limit) != "[redacted]"
}

fn valid_key(key: &str) -> bool {
    matches!(
        key,
        "Return"
            | "Escape"
            | "Tab"
            | "Shift+Tab"
            | "BackSpace"
            | "Delete"
            | "Space"
            | "Up"
            | "Down"
            | "Left"
            | "Right"
            | "Page_Up"
            | "Page_Down"
            | "Home"
            | "End"
            | "F1"
            | "F2"
            | "F3"
            | "F4"
            | "F5"
            | "F6"
            | "F7"
            | "F8"
            | "F9"
            | "F10"
            | "F11"
            | "F12"
            | "Ctrl+a"
            | "Ctrl+c"
            | "Ctrl+v"
            | "Ctrl+x"
            | "Ctrl+z"
            | "Ctrl+Shift+z"
            | "Ctrl+y"
            | "Ctrl+f"
            | "Ctrl+l"
            | "Ctrl+t"
            | "Ctrl+w"
            | "Ctrl+r"
            | "Ctrl+n"
            | "Ctrl+s"
            | "Ctrl+k"
            | "Ctrl+Tab"
            | "Ctrl+Shift+Tab"
            | "Alt+Left"
            | "Alt+Right"
    )
}

fn input(step: &str) -> Option<&str> {
    step.strip_prefix("type ")
        .or_else(|| step.strip_prefix("submit "))
}

// Keep this grammar in sync with drive::Step. Validate again after substitution,
// including commands read from disk.
fn valid_step(step: &str) -> bool {
    if !safe(step, 519) {
        return false;
    }
    if let Some(text) = input(step) {
        let lower = text.trim().to_ascii_lowercase();
        return clean(text, 512)
            && !["javascript:", "data:", "file:", "shell:"]
                .iter()
                .any(|s| lower.starts_with(s));
    }
    let point = |s: &str| s.parse::<u32>().is_ok_and(|n| n < 1000);
    match step.split(' ').collect::<Vec<_>>().as_slice() {
        ["wait"] => true,
        ["move" | "click" | "double" | "right" | "middle", x, y] => point(x) && point(y),
        ["drag", x, y, u, v] => point(x) && point(y) && point(u) && point(v),
        ["scroll", x, y, n] => {
            point(x) && point(y) && matches!(n.parse::<i32>(), Ok(-5..=-1 | 1..=5))
        }
        ["workspace", n] => matches!(n.parse::<u8>(), Ok(1..=99)),
        ["key", k] => valid_key(k),
        ["focus", id] => id.parse::<u64>().is_ok(),
        ["launch", app] => valid_app(app),
        _ => false,
    }
}

fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_committing(step: &str) -> bool {
    step.starts_with("submit ")
        || matches!(
            step,
            "key Return"
                | "key Delete"
                | "key BackSpace"
                | "key Ctrl+w"
                | "key Ctrl+x"
                | "key Ctrl+s"
        )
}

fn consequential(step: &str) -> bool {
    is_committing(step)
        || matches!(
            step.split_once(' '),
            Some(("type" | "click" | "double" | "right" | "middle" | "drag", _))
                | Some((
                    "key",
                    "Space" | "Ctrl+v" | "Ctrl+z" | "Ctrl+Shift+z" | "Ctrl+y" | "Ctrl+a"
                ))
        )
}

fn instruction_in_argument(arg: &str) -> bool {
    let lower = arg.to_ascii_lowercase().replace('’', "'");
    let mut previous = "";
    for word in lower
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
    {
        let word = word.trim_matches('\'');
        if matches!(
            word,
            "not"
                | "don't"
                | "dont"
                | "without"
                | "instead"
                | "but"
                | "cancel"
                | "stop"
                | "never"
                | "only"
                | "draft"
                | "except"
                | "unless"
                | "abort"
        ) || (previous == "hold" && word == "off")
        {
            return true;
        }
        previous = word;
    }
    false
}

fn template(goal: &str, steps: &[String]) -> (String, Vec<String>) {
    // A new argument must never authorize a commit, even via a later key.
    if steps.iter().any(|s| is_committing(s)) {
        return (goal.into(), steps.to_vec());
    }
    let goal = normalize(goal);
    // Generalize one entire, uniquely located input. Never infer a parameter
    // from part of a word or substitute into a command name or coordinate.
    let mut inputs = steps.iter().filter_map(|s| input(s));
    if let Some(arg) = inputs.next()
        && inputs.all(|other| other == arg)
        && goal != arg
        && goal.matches(arg).count() == 1
        && let Some((before, after)) = goal.split_once(arg)
        && (before.is_empty() || before.ends_with(' '))
        && (after.is_empty() || after.starts_with(' '))
    {
        let pattern = format!("{before}{ARG}{after}");
        let steps = steps
            .iter()
            .map(|s| match input(s) {
                Some(_) => format!("{} {ARG}", s.split_once(' ').unwrap().0),
                None => s.clone(),
            })
            .collect();
        return (pattern, steps);
    }
    (goal, steps.to_vec())
}

impl Skill {
    fn instantiate(&self, goal: &str) -> Option<Vec<String>> {
        let arg = if let Some((prefix, suffix)) = self.pattern.split_once(ARG) {
            let end = goal.len().checked_sub(suffix.len())?;
            if !goal.get(..prefix.len())?.eq_ignore_ascii_case(prefix)
                || !goal.get(end..)?.eq_ignore_ascii_case(suffix)
            {
                return None;
            }
            let arg = goal.get(prefix.len()..end)?;
            if !clean(arg, 512) || instruction_in_argument(arg) {
                return None;
            }
            Some(arg)
        } else if self.pattern.eq_ignore_ascii_case(goal) {
            None
        } else {
            return None;
        };
        self.steps
            .iter()
            .map(|s| {
                let step = if input(s) == Some(ARG) {
                    s.replace(ARG, arg?)
                } else {
                    s.clone()
                };
                valid_step(&step).then_some(step)
            })
            .collect()
    }

    fn valid(&self) -> bool {
        let sample = self.pattern.replace(ARG, "sample");
        self.failures < 2
            && !(self.pattern.contains(ARG) && self.steps.iter().any(|s| is_committing(s)))
            && (1..=8).contains(&self.steps.len())
            && self.app_id.as_deref().is_none_or(valid_app)
            && self.pattern != ARG
            && self.pattern.matches(ARG).count() <= 1
            && self.pattern.contains(ARG) == self.steps.iter().any(|s| input(s) == Some(ARG))
            && clean(&sample, 1024)
            && self.instantiate(&sample).is_some()
    }
}

impl SkillCache {
    pub fn load() -> Result<Self> {
        let root = env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
            .context("Missing state directory")?;
        ensure!(root.is_absolute(), "Expected absolute state directory");
        Self::open(root.join("wisp/skills.json"))
    }

    pub fn open(path: PathBuf) -> Result<Self> {
        let mut skills: Vec<Skill> = match fs::File::open(&path) {
            Ok(file) => {
                ensure!(
                    file.metadata()?.len() <= 4 * 1024 * 1024,
                    "Oversized skill cache"
                );
                serde_json::from_reader(file)?
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e.into()),
        };
        skills.retain(Skill::valid);
        skills.sort_by_key(|s| std::cmp::Reverse(s.last_used));
        skills.truncate(LIMIT);
        Ok(Self {
            path,
            skills,
            session_epoch: 0,
        })
    }

    pub fn reset_session(&mut self) {
        self.session_epoch = self.session_epoch.wrapping_add(1);
        for skill in &mut self.skills {
            skill.session = None;
        }
    }

    fn now(&self) -> u64 {
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        unix_ms.max(
            self.skills
                .iter()
                .map(|s| s.last_used)
                .max()
                .unwrap_or(0)
                .saturating_add(1),
        )
    }

    // Publish in memory only after the same-directory rename succeeds.
    fn persist(&mut self, skills: Vec<Skill>) -> Result<()> {
        let dir = self.path.parent().context("Missing cache directory")?;
        fs::create_dir_all(dir)?;
        let mut temp = NamedTempFile::new_in(dir)?;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        serde_json::to_writer(&mut temp, &skills)?;
        temp.flush()?;
        temp.as_file().sync_all()?;
        temp.persist(&self.path)?;
        self.skills = skills;
        Ok(())
    }

    /// Pass only successful, verified runs. Returns None for ineligible input.
    pub fn record(
        &mut self,
        goal: &str,
        scope: SkillScope<'_>,
        steps: &[String],
    ) -> Result<Option<Uuid>> {
        let app_id = scope.app_id;
        if !clean(goal, 1024)
            || app_id.is_some_and(|a| !valid_app(a))
            || !(1..=8).contains(&steps.len())
            || !steps.iter().all(|s| valid_step(s))
        {
            return Ok(None);
        }
        let session = if steps.iter().any(|s| consequential(s)) {
            let Some(binding) = scope.binding(self.session_epoch) else {
                return Ok(None);
            };
            Some(binding)
        } else {
            None
        };
        let (pattern, steps) = template(goal, steps);
        let mut skills = self.skills.clone();
        let existing = skills
            .iter()
            .position(|s| s.pattern.eq_ignore_ascii_case(&pattern) && s.app_id.as_deref() == app_id)
            .map(|i| skills.remove(i));
        let id = existing.as_ref().map_or_else(Uuid::new_v4, |s| s.id);
        let skill = Skill {
            id,
            pattern,
            steps,
            app_id: app_id.map(str::to_owned),
            hits: existing.map_or(0, |s| s.hits),
            failures: 0,
            last_used: self.now(),
            session,
        };
        if !skill.valid() {
            return Ok(None);
        }
        if skills.len() == LIMIT {
            let oldest = skills
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.last_used)
                .unwrap()
                .0;
            skills.remove(oldest);
        }
        skills.push(skill);
        self.persist(skills)?;
        Ok(Some(id))
    }

    pub fn match_goal(&self, goal: &str, scope: SkillScope<'_>) -> Option<SkillMatch> {
        if !clean(goal, 1024) || scope.app_id.is_some_and(blocked) {
            return None;
        }
        let normalized = normalize(goal);
        let live = scope.binding(self.session_epoch);
        self.skills
            .iter()
            .filter(|s| {
                if s.steps.iter().any(|step| consequential(step)) {
                    s.app_id.as_deref() == scope.app_id && live.is_some() && s.session == live
                } else {
                    s.app_id.is_none() || s.app_id.as_deref() == scope.app_id
                }
            })
            .filter_map(|s| {
                // Case and spacing can be part of the message itself.
                let requested = if s.steps.iter().any(|step| is_committing(step)) {
                    (s.pattern == goal).then_some(goal)?
                } else {
                    &normalized
                };
                Some((s, s.instantiate(requested)?))
            })
            .max_by_key(|(s, _)| {
                (
                    !s.pattern.contains(ARG),
                    s.app_id.is_some(),
                    s.pattern.len(),
                    s.last_used,
                )
            })
            .map(|(s, steps)| SkillMatch {
                skill_id: s.id,
                summary: format!("Replay {} saved steps", steps.len()),
                steps,
            })
    }

    pub fn record_hit(&mut self, id: Uuid) -> Result<()> {
        self.feedback(id, true)
    }
    pub fn record_failure(&mut self, id: Uuid) -> Result<()> {
        self.feedback(id, false)
    }

    fn feedback(&mut self, id: Uuid, success: bool) -> Result<()> {
        let Some(index) = self.skills.iter().position(|s| s.id == id) else {
            return Ok(());
        };
        let mut skills = self.skills.clone();
        let skill = &mut skills[index];
        if success {
            skill.hits = skill.hits.saturating_add(1);
            skill.failures = 0;
            skill.last_used = self.now();
        } else {
            skill.failures += 1;
            if skill.failures >= 2 {
                skills.remove(index);
            }
        }
        self.persist(skills)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use tempfile::{TempDir, tempdir};

    fn cache() -> (TempDir, SkillCache) {
        let dir = tempdir().unwrap();
        let cache = SkillCache::open(dir.path().join("wisp/skills.json")).unwrap();
        (dir, cache)
    }
    fn steps(commands: &[&str]) -> Vec<String> {
        commands.iter().map(|s| s.to_string()).collect()
    }

    const FIREFOX: SkillScope<'static> = SkillScope {
        app_id: Some("firefox"),
        window_id: Some(7),
        window_title: Some("Alice"),
    };

    #[test]
    fn committing_workflows_require_exact_intent_and_a_live_binding() {
        let (_dir, mut c) = cache();
        let goal = "message Alice hello";
        let commands = steps(&["submit hello"]);
        let id = c.record(goal, FIREFOX, &commands).unwrap().unwrap();
        assert_eq!(c.skills[0].pattern, goal);
        assert_eq!(c.match_goal(goal, FIREFOX).unwrap().steps, commands);
        for changed in [
            "message Alice later",
            "message Alice HELLO",
            "message Alice  hello",
            "message Alice later but do not send",
            "message Alice hold off on hello",
        ] {
            assert!(c.match_goal(changed, FIREFOX).is_none());
        }
        for scope in [
            SkillScope {
                app_id: None,
                ..FIREFOX
            },
            SkillScope {
                app_id: Some("chrome"),
                ..FIREFOX
            },
            SkillScope {
                window_id: None,
                ..FIREFOX
            },
            SkillScope {
                window_id: Some(8),
                ..FIREFOX
            },
            SkillScope {
                window_title: None,
                ..FIREFOX
            },
            SkillScope {
                window_title: Some("  "),
                ..FIREFOX
            },
            SkillScope {
                window_title: Some("Bob"),
                ..FIREFOX
            },
        ] {
            assert!(c.match_goal(goal, scope).is_none());
        }
        assert!(
            c.match_goal(
                goal,
                SkillScope {
                    window_title: Some(" Alice "),
                    ..FIREFOX
                }
            )
            .is_some()
        );
        let cold = SkillCache::open(c.path.clone()).unwrap();
        assert!(cold.match_goal(goal, FIREFOX).is_none());
        c.reset_session();
        assert!(c.match_goal(goal, FIREFOX).is_none());
        assert_eq!(c.record(goal, FIREFOX, &commands).unwrap(), Some(id));
        assert!(c.match_goal(goal, FIREFOX).is_some());
    }

    #[test]
    fn consequential_steps_require_a_bound_window_even_after_navigation() {
        let (_dir, mut c) = cache();
        let other = SkillScope {
            window_id: Some(8),
            ..FIREFOX
        };
        for step in [
            "type hello",
            "submit hello",
            "click 1 2",
            "double 1 2",
            "right 1 2",
            "middle 1 2",
            "drag 1 2 3 4",
            "key Return",
            "key Delete",
            "key BackSpace",
            "key Space",
            "key Ctrl+s",
            "key Ctrl+w",
            "key Ctrl+x",
            "key Ctrl+v",
            "key Ctrl+z",
            "key Ctrl+Shift+z",
            "key Ctrl+y",
            "key Ctrl+a",
        ] {
            let commands = steps(&["move 1 2", step]);
            assert!(
                c.record("task", SkillScope::default(), &commands)
                    .unwrap()
                    .is_none(),
                "{step}"
            );
            c.record("task", FIREFOX, &commands).unwrap().unwrap();
            assert_eq!(c.match_goal("task", FIREFOX).unwrap().steps, commands);
            assert!(c.match_goal("task", other).is_none(), "{step}");
        }
    }

    #[test]
    fn legacy_committing_templates_are_discarded() {
        let (_dir, mut c) = cache();
        c.record("message Alice hello", FIREFOX, &steps(&["type hello"]))
            .unwrap()
            .unwrap();
        for commands in [
            steps(&["submit {arg0}"]),
            steps(&["type {arg0}", "key Return"]),
        ] {
            c.skills[0].steps = commands;
            fs::write(&c.path, serde_json::to_vec(&c.skills).unwrap()).unwrap();
            let cold = SkillCache::open(c.path.clone()).unwrap();
            assert!(cold.skills.is_empty());
            assert!(
                cold.match_goal("message Alice later but do not send", FIREFOX)
                    .is_none()
            );
        }
        for key in [
            "Return",
            "Delete",
            "BackSpace",
            "Ctrl+w",
            "Ctrl+x",
            "Ctrl+s",
        ] {
            let commands = steps(&["type hello", &format!("key {key}")]);
            assert_eq!(
                template("message Alice hello", &commands).0,
                "message Alice hello"
            );
        }
    }

    #[test]
    fn parameterized_roundtrip_and_scope() {
        let (_dir, mut c) = cache();
        let id = c
            .record(
                "search youtube for cats",
                FIREFOX,
                &steps(&["key Ctrl+k", "type cats"]),
            )
            .unwrap()
            .unwrap();
        let raw = fs::read_to_string(&c.path).unwrap();
        assert!(!raw.contains("cats") && !raw.contains("Alice") && !raw.contains("session"));
        let cold = SkillCache::open(c.path.clone()).unwrap();
        assert_eq!(cold.skills[0].pattern, "search youtube for {arg0}");
        assert_eq!(cold.skills[0].steps, ["key Ctrl+k", "type {arg0}"]);
        let goal = "  SEARCH YouTube  for Happy Dogs  ";
        assert!(cold.match_goal(goal, FIREFOX).is_none());
        let hit = c.match_goal(goal, FIREFOX).unwrap();
        assert_eq!(hit.skill_id, id);
        assert_eq!(hit.steps, ["key Ctrl+k", "type Happy Dogs"]);
        assert!(!hit.summary.contains("Dogs"));
        assert!(c.match_goal("search youtube for", FIREFOX).is_none());
        assert_eq!(
            c.record("SEARCH youtube for Dogs", FIREFOX, &steps(&["type Dogs"]))
                .unwrap(),
            Some(id)
        );
        assert_eq!(c.skills.len(), 1);
        assert_eq!(
            c.match_goal(goal, FIREFOX).unwrap().steps,
            ["type Happy Dogs"]
        );
        for arg in [
            "later, BUT do not send",
            "don't",
            "don’t",
            "dont",
            "without",
            "instead",
            "cancel",
            "stop!",
            "never",
            "only",
            "draft",
            "except",
            "unless",
            "abort",
            "hold off on hello",
        ] {
            assert!(
                c.match_goal(&format!("search youtube for {arg}"), FIREFOX)
                    .is_none(),
                "{arg}"
            );
        }
    }

    #[test]
    fn typed_parameter_suffix_and_exact_precedence() {
        let (_dir, mut c) = cache();
        c.record("write cats here", FIREFOX, &steps(&["type cats"]))
            .unwrap()
            .unwrap();
        let goal = "write Étoile here";
        assert_eq!(c.match_goal(goal, FIREFOX).unwrap().steps, ["type Étoile"]);
        assert!(c.match_goal("write dog there", FIREFOX).is_none());
        assert!(c.match_goal("write here", FIREFOX).is_none());
        c.record(goal, SkillScope::default(), &steps(&["key Ctrl+f"]))
            .unwrap()
            .unwrap();
        let clicks = steps(&["click 20 30", "click 50 60"]);
        c.record(goal, FIREFOX, &clicks).unwrap().unwrap();
        assert_eq!(c.match_goal(goal, FIREFOX).unwrap().steps, clicks);
        assert_eq!(
            c.match_goal(goal, SkillScope::default()).unwrap().steps,
            ["key Ctrl+f"]
        );
        assert!(
            c.match_goal(
                goal,
                SkillScope {
                    app_id: Some("Bitwarden"),
                    ..FIREFOX
                }
            )
            .is_none()
        );
    }

    #[test]
    fn ambiguous_or_partial_arguments_stay_literal() {
        for (goal, commands) in [
            ("cats cats", vec!["type cats"]),
            ("show cats", vec!["type cat"]),
            ("cats", vec!["type cats"]),
            ("write cats then dogs", vec!["type cats", "type dogs"]),
        ] {
            let commands = steps(&commands);
            assert_eq!(template(goal, &commands), (goal.to_string(), commands));
        }
    }

    #[test]
    fn rejects_bad_runs_and_private_data_before_writing() {
        let (_dir, mut c) = cache();
        for goal in [
            "",
            "my password",
            "token=foo",
            "[REDACTED]",
            "open KeePassXC",
            "api key",
            "a@b.test",
            "write {arg0}",
            "go\nnow",
        ] {
            assert_eq!(
                c.record(goal, FIREFOX, &steps(&["key Return"])).unwrap(),
                None,
                "{goal}"
            );
        }
        for step in [
            "failed",
            "rejected",
            "no_effect",
            "launch org.gnome.Seahorse",
            "submit [redacted]",
            "type secret",
            "submit x\ny",
            "submit javascript:alert(1)",
            "workspace 0",
            "key Ctrl+q",
            "click 1000 0",
            "scroll 1 1 6",
            "scroll 1 1 0",
            "focus abc",
            "run echo",
            "type ",
        ] {
            assert_eq!(
                c.record("do it", FIREFOX, &steps(&["key Return", step]))
                    .unwrap(),
                None,
                "{step}"
            );
        }
        assert!(
            c.record(
                "go",
                SkillScope {
                    app_id: Some("1password"),
                    ..FIREFOX
                },
                &steps(&["key Return"])
            )
            .unwrap()
            .is_none()
        );
        for n in [0, 9] {
            assert!(
                c.record("go", FIREFOX, &vec!["wait".into(); n])
                    .unwrap()
                    .is_none()
            );
        }
        assert!(!c.path.exists());
        c.record(
            "go",
            FIREFOX,
            &steps(&[
                "launch firefox",
                "focus 2",
                "workspace 99",
                "drag 0 0 999 1",
                "scroll 1 2 -5",
                "double 1 2",
                "right 1 2",
                "wait",
            ]),
        )
        .unwrap()
        .unwrap();
    }

    #[test]
    fn revalidates_captures_and_disk_entries() {
        let (_dir, mut c) = cache();
        c.record("search cats", FIREFOX, &steps(&["type cats"]))
            .unwrap()
            .unwrap();
        for arg in [
            "hello\nkey Return",
            "\u{202e}",
            "password",
            "[redacted]",
            "{arg0}",
            "javascript:foo",
            &"a ".repeat(260),
        ] {
            assert!(
                c.match_goal(&format!("search {arg}"), FIREFOX).is_none(),
                "{arg}"
            );
        }
        c.skills[0].steps.push("launch bitwarden".into());
        fs::write(&c.path, serde_json::to_vec(&c.skills).unwrap()).unwrap();
        assert!(SkillCache::open(c.path.clone()).unwrap().skills.is_empty());
        fs::write(&c.path, "{").unwrap();
        assert!(SkillCache::open(c.path).is_err());
    }

    #[test]
    fn consecutive_failures_only_and_atomic_replacement() {
        let (_dir, mut c) = cache();
        let id = c
            .record("save", FIREFOX, &steps(&["key Ctrl+f"]))
            .unwrap()
            .unwrap();
        let old = fs::File::open(&c.path).unwrap();
        c.record_failure(id).unwrap();
        let meta = fs::metadata(&c.path).unwrap();
        assert_ne!(old.metadata().unwrap().ino(), meta.ino());
        assert_eq!(meta.mode() & 0o777, 0o600);
        assert_eq!(fs::read_dir(c.path.parent().unwrap()).unwrap().count(), 1);
        let original: Vec<Skill> = serde_json::from_reader(old).unwrap();
        assert_eq!(original[0].failures, 0);
        let mut c = SkillCache::open(c.path).unwrap();
        assert_eq!(c.skills[0].failures, 1);
        c.record_hit(id).unwrap();
        assert_eq!((c.skills[0].hits, c.skills[0].failures), (1, 0));
        c.record_failure(id).unwrap();
        assert!(c.match_goal("save", FIREFOX).is_some());
        c.record_failure(id).unwrap();
        assert!(SkillCache::open(c.path).unwrap().skills.is_empty());
    }

    #[test]
    fn write_failure_does_not_publish_in_memory() {
        let (dir, mut c) = cache();
        fs::write(dir.path().join("wisp"), "obstruction").unwrap();
        assert!(c.record("save", FIREFOX, &steps(&["key Ctrl+f"])).is_err());
        assert!(c.skills.is_empty());
    }

    #[test]
    fn evicts_least_recently_used_across_restarts() {
        let (_dir, mut c) = cache();
        let commands = steps(&["key Ctrl+f"]);
        for i in 0..LIMIT {
            c.record(&format!("task {i}"), FIREFOX, &commands)
                .unwrap()
                .unwrap();
        }
        c.record_hit(c.match_goal("task 0", FIREFOX).unwrap().skill_id)
            .unwrap();
        let mut c = SkillCache::open(c.path).unwrap();
        c.record("another", FIREFOX, &commands).unwrap().unwrap();
        let c = SkillCache::open(c.path).unwrap();
        assert_eq!(c.skills.len(), LIMIT);
        assert!(c.match_goal("task 0", FIREFOX).is_some());
        assert!(c.match_goal("task 1", FIREFOX).is_none());
        assert!(c.match_goal("another", FIREFOX).is_some());
    }
}
