//! Single-writer workflow cache. Call record only after the driver verifies the
//! whole run. Only non-activating commands are eligible: text, pointer movement,
//! scrolling, launching and focusing. Replay still requires live checks; cached
//! keys, clicks and drags cannot establish fresh intent or a safe destination.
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
pub(crate) const MAX_SKILL_STEPS: usize = 6;
const ARG: &str = "{arg0}";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Skill {
    pub id: Uuid,
    pub pattern: String,
    pub app_id: Option<String>,
    pub steps: Vec<String>,
    pub hits: u32,
    pub failures: u32,
    pub last_used: u64,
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
}

fn clean(s: &str, limit: usize) -> bool {
    safe(s, limit)
        && !blocked(s)
        && !s.to_ascii_lowercase().contains("[redacted]")
        && !s.contains(ARG)
        && plain(s, limit) != "[redacted]"
}

fn input(step: &str) -> Option<&str> {
    step.strip_prefix("type ")
}

// Deliberately narrower than drive::Step: submit, all keys (including alternate
// send shortcuts), clicks and drags need the model's fresh screen/intent check.
// Validate again after substitution, including commands read from disk.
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
        ["move", x, y] => point(x) && point(y),
        ["scroll", x, y, n] => {
            point(x) && point(y) && matches!(n.parse::<i32>(), Ok(-5..=-1 | 1..=5))
        }
        ["workspace", n] => matches!(n.parse::<u8>(), Ok(1..=99)),
        ["focus", id] => id.parse::<u64>().is_ok(),
        ["launch", app] => valid_app(app),
        _ => false,
    }
}

fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn template(goal: &str, steps: &[String]) -> (String, Vec<String>) {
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
        return (normalize(&pattern), steps);
    }
    (normalize(goal), steps.to_vec())
}

impl Skill {
    fn instantiate(&self, goal: &str) -> Option<Vec<String>> {
        if !(1..=MAX_SKILL_STEPS).contains(&self.steps.len()) {
            return None;
        }
        let arg = if let Some((prefix, suffix)) = self.pattern.split_once(ARG) {
            // Match only fixed words with flexible spacing. Consume one separator
            // at each argument boundary; every remaining argument byte is data.
            let mut arg = goal;
            for word in prefix.split_whitespace() {
                arg = arg.trim_start();
                if !arg.get(..word.len())?.eq_ignore_ascii_case(word) {
                    return None;
                }
                arg = arg.get(word.len()..)?.strip_prefix(char::is_whitespace)?;
            }
            for word in suffix.split_whitespace().rev() {
                arg = arg.trim_end();
                let end = arg.len().checked_sub(word.len())?;
                if !arg.get(end..)?.eq_ignore_ascii_case(word) {
                    return None;
                }
                arg = arg.get(..end)?.strip_suffix(char::is_whitespace)?;
            }
            if !clean(arg, 512) {
                return None;
            }
            Some(arg)
        } else if self.pattern.eq_ignore_ascii_case(&normalize(goal)) {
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
        Ok(Self { path, skills })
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
        app_id: Option<&str>,
        steps: &[String],
    ) -> Result<Option<Uuid>> {
        if !clean(goal, 1024)
            || app_id.is_some_and(|a| !valid_app(a))
            || !(1..=MAX_SKILL_STEPS).contains(&steps.len())
            || !steps.iter().all(|s| valid_step(s))
        {
            return Ok(None);
        }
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

    pub fn match_goal(&self, goal: &str, focused_app_id: Option<&str>) -> Option<SkillMatch> {
        if !clean(goal, 1024) || focused_app_id.is_some_and(blocked) {
            return None;
        }
        self.skills
            .iter()
            .filter(|s| s.app_id.is_none() || s.app_id.as_deref() == focused_app_id)
            .filter_map(|s| Some((s, s.instantiate(goal)?)))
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

    #[test]
    fn parameterized_roundtrip_and_scope() {
        let (_dir, mut c) = cache();
        let app = Some("firefox");
        let id = c
            .record(
                "search youtube for cats",
                app,
                &steps(&["move 10 20", "type cats"]),
            )
            .unwrap()
            .unwrap();
        let raw = fs::read_to_string(&c.path).unwrap();
        assert!(!raw.contains("cats"));
        let mut c = SkillCache::open(c.path).unwrap();
        assert_eq!(c.skills[0].pattern, "search youtube for {arg0}");
        assert_eq!(c.skills[0].steps, ["move 10 20", "type {arg0}"]);
        let goal = "  SEARCH YouTube  for Happy Dogs  ";
        let hit = c.match_goal(goal, app).unwrap();
        assert_eq!(hit.skill_id, id);
        assert_eq!(hit.steps, ["move 10 20", "type Happy Dogs  "]);
        assert!(!hit.summary.contains("Dogs"));
        assert!(c.match_goal(goal, None).is_none());
        assert!(c.match_goal(goal, Some("chrome")).is_none());
        assert!(c.match_goal("search youtube for", app).is_none());
        assert_eq!(
            c.record("SEARCH youtube for Dogs", app, &steps(&["type Dogs"]))
                .unwrap(),
            Some(id)
        );
        assert_eq!(c.skills.len(), 1);
        assert_eq!(
            c.match_goal(goal, app).unwrap().steps,
            ["type Happy Dogs  "]
        );
    }

    #[test]
    fn parameterized_argument_bytes_survive_recording_and_lookup() {
        for (goal, original, next_goal, next) in [
            (
                "write a  b here",
                "a  b",
                "  WRITE Étoile  du\u{a0}soir here  ",
                "Étoile  du\u{a0}soir",
            ),
            ("write  a  b  here", " a  b ", "write  c  d  here", " c  d "),
            ("write a  b", "a  b", "WRITE c  d  ", "c  d  "),
            ("a  b here", "a  b", "  c  d here", "  c  d"),
        ] {
            let (_dir, mut c) = cache();
            c.record(goal, None, &[format!("type {original}")])
                .unwrap()
                .unwrap();
            let c = SkillCache::open(c.path).unwrap();
            assert_eq!(
                c.match_goal(goal, None).unwrap().steps,
                [format!("type {original}")]
            );
            assert_eq!(
                c.match_goal(next_goal, None).unwrap().steps,
                [format!("type {next}")]
            );
        }
    }

    #[test]
    fn typed_parameter_suffix_and_exact_precedence() {
        let (_dir, mut c) = cache();
        c.record("write cats here", None, &steps(&["type cats", "type cats"]))
            .unwrap()
            .unwrap();
        let goal = "write Étoile here";
        assert_eq!(
            c.match_goal(goal, None).unwrap().steps,
            ["type Étoile", "type Étoile"]
        );
        assert!(c.match_goal("write dog there", None).is_none());
        assert!(c.match_goal("write here", None).is_none());
        c.record(goal, None, &steps(&["move 10 20"]))
            .unwrap()
            .unwrap();
        c.record(goal, Some("editor"), &steps(&["move 20 30"]))
            .unwrap()
            .unwrap();
        assert_eq!(
            c.match_goal(goal, Some("editor")).unwrap().steps,
            ["move 20 30"]
        );
        assert_eq!(c.match_goal(goal, None).unwrap().steps, ["move 10 20"]);
        assert!(c.match_goal(goal, Some("Bitwarden")).is_none());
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
                c.record(goal, None, &steps(&["wait"])).unwrap(),
                None,
                "{goal}"
            );
        }
        for step in [
            "failed",
            "rejected",
            "no_effect",
            "launch org.gnome.Seahorse",
            "type [redacted]",
            "type secret",
            "type x\ny",
            "type javascript:alert(1)",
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
                c.record("do it", None, &steps(&["wait", step])).unwrap(),
                None,
                "{step}"
            );
        }
        assert!(
            c.record("go", Some("1password"), &steps(&["wait"]))
                .unwrap()
                .is_none()
        );
        for n in [0, 7, 8, 9] {
            assert!(
                c.record("go", None, &vec!["wait".into(); n])
                    .unwrap()
                    .is_none()
            );
        }
        assert!(!c.path.exists());
        c.record(
            "go",
            None,
            &steps(&[
                "launch firefox",
                "focus 2",
                "workspace 99",
                "move 0 999",
                "scroll 1 2 -5",
                "wait",
            ]),
        )
        .unwrap()
        .unwrap();
    }

    #[test]
    fn rejects_commits_and_pointer_activation_before_writing() {
        let (_dir, mut c) = cache();
        for action in [
            "submit hello",
            "key Return",
            "key Space",
            "key Ctrl+s",
            "key Ctrl+v",
            "click 20 30",
            "double 20 30",
            "right 20 30",
            "middle 20 30",
            "drag 20 30 40 50",
        ] {
            assert!(
                c.record(
                    "message Alice hello",
                    Some("firefox"),
                    &steps(&["type hello", action]),
                )
                .unwrap()
                .is_none(),
                "{action}"
            );
        }
        assert!(!c.path.exists());
    }

    #[test]
    fn mixed_legacy_cache_keeps_only_safe_replayable_entries() {
        let (_dir, mut c) = cache();
        c.record("wait briefly", None, &steps(&["wait"]))
            .unwrap()
            .unwrap();
        c.record("wait longer", None, &vec!["wait".into(); 6])
            .unwrap()
            .unwrap();
        let mut rejected = Vec::new();
        for (pattern, commands) in [
            ("seven steps", vec!["wait"; 7]),
            ("eight steps", vec!["wait"; 8]),
            ("submit message {arg0}", vec!["submit {arg0}"]),
            ("return message {arg0}", vec!["type {arg0}", "key Return"]),
            ("space activation", vec!["key Space"]),
            ("save shortcut", vec!["key Ctrl+s"]),
            ("click activation", vec!["click 20 30"]),
            ("double activation", vec!["double 20 30"]),
            ("right activation", vec!["right 20 30"]),
            ("middle activation", vec!["middle 20 30"]),
            ("drag activation", vec!["drag 20 30 40 50"]),
        ] {
            let goal = pattern.replace(ARG, "hello");
            rejected.push(goal);
            c.skills.push(Skill {
                id: Uuid::new_v4(),
                pattern: pattern.into(),
                app_id: Some("firefox".into()),
                steps: steps(&commands),
                hits: 0,
                failures: 0,
                last_used: 0,
            });
        }
        // Matching must refuse unsafe/oversized entries independently of loading.
        for goal in &rejected {
            assert!(c.match_goal(goal, Some("firefox")).is_none(), "{goal}");
        }
        fs::write(&c.path, serde_json::to_vec(&c.skills).unwrap()).unwrap();
        let c = SkillCache::open(c.path).unwrap();
        assert_eq!(c.skills.len(), 2);
        assert_eq!(c.match_goal("wait briefly", None).unwrap().steps, ["wait"]);
        assert_eq!(
            c.match_goal("wait longer", None).unwrap().steps,
            vec!["wait"; 6]
        );
        for goal in &rejected {
            assert!(c.match_goal(goal, Some("firefox")).is_none(), "{goal}");
        }
    }

    #[test]
    fn revalidates_captures_and_disk_entries() {
        let (_dir, mut c) = cache();
        c.record("search cats", None, &steps(&["type cats"]))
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
                c.match_goal(&format!("search {arg}"), None).is_none(),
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
        let id = c.record("save", None, &steps(&["wait"])).unwrap().unwrap();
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
        assert!(c.match_goal("save", None).is_some());
        c.record_failure(id).unwrap();
        assert!(SkillCache::open(c.path).unwrap().skills.is_empty());
    }

    #[test]
    fn write_failure_does_not_publish_in_memory() {
        let (dir, mut c) = cache();
        fs::write(dir.path().join("wisp"), "obstruction").unwrap();
        assert!(c.record("save", None, &steps(&["wait"])).is_err());
        assert!(c.skills.is_empty());
    }

    #[test]
    fn evicts_least_recently_used_across_restarts() {
        let (_dir, mut c) = cache();
        let commands = steps(&["wait"]);
        for i in 0..LIMIT {
            c.record(&format!("task {i}"), None, &commands)
                .unwrap()
                .unwrap();
        }
        c.record_hit(c.match_goal("task 0", None).unwrap().skill_id)
            .unwrap();
        let mut c = SkillCache::open(c.path).unwrap();
        c.record("another", None, &commands).unwrap().unwrap();
        let c = SkillCache::open(c.path).unwrap();
        assert_eq!(c.skills.len(), LIMIT);
        assert!(c.match_goal("task 0", None).is_some());
        assert!(c.match_goal("task 1", None).is_none());
        assert!(c.match_goal("another", None).is_some());
    }
}
