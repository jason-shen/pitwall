//! Keeps the workflows, fires their schedules and runs them. Each agent step
//! runs headless the way the reviewer does, reading files and the web but
//! changing nothing, and hands what it wrote to the steps after it.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Datelike, Local, TimeZone};
use pitwall_core::proto::Push;
use pitwall_core::workflow::{
    fill, Book, Freq, NextFire, Output, Run, Schedule, Step, StepRun, StepState, Trigger, Workflow,
};
use pitwall_core::{now_unix, paths};
use serde::{Deserialize, Serialize};

use super::review::{headless, kind_of, Headless};
use super::Daemon;

const KEPT_RUNS: usize = 60;
const KEPT_OUTPUT: usize = 40_000;
/// A slot missed while the machine slept still runs when it wakes, if it
/// wakes within this long. Yesterday's morning brief at teatime is no use.
const CATCH_UP: i64 = 6 * 3600;

#[derive(Serialize, Deserialize, Default)]
struct Stored {
    workflows: Vec<Workflow>,
    runs: Vec<Run>,
    /// The last slot each schedule ("workflow/node") came due at.
    #[serde(default)]
    fired: BTreeMap<String, i64>,
}

pub struct Keeper {
    path: PathBuf,
    st: Mutex<Stored>,
    /// Workflows running now, so one can be stopped and isn't started twice.
    running: Mutex<HashMap<String, tokio::task::AbortHandle>>,
    next_run: AtomicU64,
}

impl Keeper {
    pub fn load(path: PathBuf) -> Keeper {
        let mut st: Stored = match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                // Moved aside, or the next save would write over every workflow.
                let bad = path.with_extension("json.bad");
                tracing::warn!("{} won't read ({e}); kept as {}", path.display(), bad.display());
                let _ = std::fs::rename(&path, &bad);
                Stored::default()
            }),
            Err(_) => Stored::default(),
        };
        // Runs the daemon was in the middle of when it stopped.
        for r in st.runs.iter_mut().filter(|r| r.running()) {
            r.finished = r.started.max(1);
            end_unfinished(r, "pitwall stopped before this ran");
        }
        let next = st.runs.iter().map(|r| r.id).max().unwrap_or(0) + 1;
        Keeper {
            path,
            st: Mutex::new(st),
            running: Mutex::new(HashMap::new()),
            next_run: AtomicU64::new(next),
        }
    }

    fn save(&self, st: &Stored) {
        let write = || -> Result<()> {
            if let Some(dir) = self.path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = self.path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(st)?)?;
            std::fs::rename(&tmp, &self.path)?;
            Ok(())
        };
        if let Err(e) = write() {
            tracing::warn!("couldn't save the workflows: {e:#}");
        }
    }

    pub fn book(&self) -> Book {
        let st = self.st.lock().unwrap();
        let now = Local::now();
        let next = st
            .workflows
            .iter()
            .filter(|w| !w.paused)
            .flat_map(|w| {
                w.triggers().filter_map(move |(node, t)| match t {
                    Trigger::Schedule(s) => next_slot(s, now).map(|at| NextFire {
                        workflow: w.id.clone(),
                        node,
                        at,
                    }),
                    Trigger::Manual => None,
                })
            })
            .collect();
        Book {
            workflows: st.workflows.clone(),
            runs: st.runs.clone(),
            next,
        }
    }

    pub fn save_workflow(&self, w: Workflow) -> Result<()> {
        if w.id.trim().is_empty() {
            bail!("a workflow needs an id");
        }
        let mut st = self.st.lock().unwrap();
        // Counted from now: moving 09:00 to 08:30 at 08:45 shouldn't run it
        // straight away for the slot that's just gone.
        let prefix = format!("{}/", w.id);
        st.fired.retain(|k, _| !k.starts_with(&prefix));
        for (node, t) in w.triggers() {
            if let Trigger::Schedule(s) = t {
                let at = last_slot(s, Local::now()).unwrap_or_else(now_unix);
                st.fired.insert(format!("{}/{node}", w.id), at);
            }
        }
        match st.workflows.iter_mut().find(|x| x.id == w.id) {
            Some(x) => *x = w,
            None => st.workflows.push(w),
        }
        self.save(&st);
        Ok(())
    }

    pub fn delete(&self, id: &str) {
        if let Some(h) = self.running.lock().unwrap().remove(id) {
            h.abort();
        }
        let mut st = self.st.lock().unwrap();
        st.workflows.retain(|w| w.id != id);
        st.runs.retain(|r| r.workflow != id);
        let prefix = format!("{id}/");
        st.fired.retain(|k, _| !k.starts_with(&prefix));
        self.save(&st);
    }

    fn get(&self, id: &str) -> Result<Workflow> {
        self.st
            .lock()
            .unwrap()
            .workflows
            .iter()
            .find(|w| w.id == id)
            .cloned()
            .ok_or_else(|| anyhow!("no workflow {id}"))
    }

    /// What each step wrote the last time it got that far.
    fn last_outputs(&self, w: &Workflow) -> HashMap<u32, String> {
        let st = self.st.lock().unwrap();
        let mut out = HashMap::new();
        for r in st.runs.iter().rev().filter(|r| r.workflow == w.id) {
            for s in r.steps.iter().filter(|s| s.state == StepState::Done) {
                out.entry(s.node).or_insert_with(|| s.output.clone());
            }
        }
        out
    }

    /// Keep the run as it stands now; written out once it's over.
    fn keep(&self, run: &Run) {
        let mut st = self.st.lock().unwrap();
        match st.runs.iter_mut().find(|r| r.id == run.id) {
            Some(r) => *r = run.clone(),
            None => st.runs.push(run.clone()),
        }
        let extra = st.runs.len().saturating_sub(KEPT_RUNS);
        st.runs.drain(..extra);
        if !run.running() {
            self.save(&st);
        }
    }

    /// Schedules whose latest slot came since they last fired.
    fn due(&self, now: DateTime<Local>) -> Vec<(String, u32)> {
        let mut st = self.st.lock().unwrap();
        let Stored {
            workflows, fired, ..
        } = &mut *st;
        let mut out = vec![];
        let mut changed = false;
        for w in workflows.iter().filter(|w| !w.paused) {
            for (node, t) in w.triggers() {
                let Trigger::Schedule(s) = t else { continue };
                let Some(slot) = last_slot(s, now) else { continue };
                let key = format!("{}/{node}", w.id);
                match fired.get(&key) {
                    Some(&f) if slot <= f => {}
                    // First seen: from here on, not the slot that's gone.
                    None => {
                        fired.insert(key, slot);
                        changed = true;
                    }
                    Some(_) => {
                        fired.insert(key, slot);
                        changed = true;
                        if now.timestamp() - slot <= CATCH_UP {
                            out.push((w.id.clone(), node));
                        }
                    }
                }
            }
        }
        if changed {
            self.save(&st);
        }
        out
    }
}

fn end_unfinished(r: &mut Run, why: &str) {
    for s in r.steps.iter_mut() {
        match s.state {
            StepState::Running => {
                s.state = StepState::Failed;
                s.output = why.to_string();
                s.finished = r.finished;
            }
            StepState::Waiting => s.state = StepState::Skipped,
            _ => {}
        }
    }
}

/// Every time the schedule comes due within about a week either side.
fn slots(s: &Schedule, around: DateTime<Local>) -> Vec<i64> {
    let today = around.date_naive();
    let mut out = vec![];
    for off in -8..=8 {
        let date = today + chrono::Duration::days(off);
        if s.days & (1 << date.weekday().num_days_from_monday()) == 0 {
            continue;
        }
        let hours = match s.freq {
            Freq::Hourly => 0..24,
            Freq::Daily => s.hour as u32..s.hour as u32 + 1,
        };
        for h in hours {
            // A time the clocks skip over doesn't come at all that day.
            if let Some(t) = date
                .and_hms_opt(h, s.minute as u32, 0)
                .and_then(|n| Local.from_local_datetime(&n).earliest())
            {
                out.push(t.timestamp());
            }
        }
    }
    out
}

fn last_slot(s: &Schedule, now: DateTime<Local>) -> Option<i64> {
    slots(s, now).into_iter().filter(|&t| t <= now.timestamp()).max()
}

fn next_slot(s: &Schedule, now: DateTime<Local>) -> Option<i64> {
    slots(s, now).into_iter().filter(|&t| t > now.timestamp()).min()
}

pub async fn ticker(d: Arc<Daemon>) {
    let mut every = tokio::time::interval(Duration::from_secs(20));
    loop {
        every.tick().await;
        for (id, node) in d.workflows.due(Local::now()) {
            if let Err(e) = start(&d, &id, node, false, true) {
                tracing::info!("workflow {id} didn't run on its schedule: {e:#}");
            }
        }
    }
}

/// Run `id` from `node`, or only that step, in the background.
pub fn start(d: &Arc<Daemon>, id: &str, node: u32, only: bool, scheduled: bool) -> Result<()> {
    let k = &d.workflows;
    let w = k.get(id)?;
    if w.node(node).is_none() {
        bail!("that step isn't in {} any more", w.name);
    }
    let mut running = k.running.lock().unwrap();
    if running.contains_key(id) {
        bail!("{} is already running", w.name);
    }
    let order = if only { vec![node] } else { w.order_from(node) };
    // A step run on its own is fed what came in last time; a whole run
    // only what it makes itself.
    let earlier = if only { k.last_outputs(&w) } else { HashMap::new() };
    let run = Run {
        id: k.next_run.fetch_add(1, Ordering::Relaxed),
        workflow: w.id.clone(),
        started: now_unix(),
        finished: 0,
        scheduled,
        steps: order
            .into_iter()
            .map(|node| StepRun {
                node,
                state: StepState::Waiting,
                output: String::new(),
                started: 0,
                finished: 0,
            })
            .collect(),
    };
    let d2 = d.clone();
    // It takes itself out of `running` when it ends, which waits for this
    // lock, so the handle is always in before that.
    let h = tokio::spawn(async move { execute(&d2, w, run, earlier).await });
    running.insert(id.to_string(), h.abort_handle());
    Ok(())
}

pub fn stop(d: &Daemon, id: &str) -> Result<()> {
    let Some(h) = d.workflows.running.lock().unwrap().remove(id) else {
        bail!("it isn't running");
    };
    h.abort();
    let run = {
        let st = d.workflows.st.lock().unwrap();
        st.runs.iter().rev().find(|r| r.workflow == id && r.running()).cloned()
    };
    if let Some(mut r) = run {
        r.finished = now_unix();
        end_unfinished(&mut r, "stopped");
        report(d, &r);
    }
    Ok(())
}

fn report(d: &Daemon, run: &Run) {
    d.workflows.keep(run);
    d.emit(Push::WorkflowRun(run.clone()));
}

async fn execute(d: &Arc<Daemon>, w: Workflow, mut run: Run, earlier: HashMap<u32, String>) {
    report(d, &run);
    for i in 0..run.steps.len() {
        let id = run.steps[i].node;
        let Some(node) = w.node(id) else { continue };
        let mut input = vec![];
        let mut blocked = false;
        for up in w.upstream(id) {
            match run.step(up) {
                Some(s) if s.state == StepState::Done => input.push(s.output.clone()),
                Some(_) => blocked = true,
                None => input.extend(earlier.get(&up).cloned()),
            }
        }
        if blocked {
            run.steps[i].state = StepState::Skipped;
            report(d, &run);
            continue;
        }
        run.steps[i].state = StepState::Running;
        run.steps[i].started = now_unix();
        report(d, &run);
        let input: Vec<String> = input.into_iter().filter(|s| !s.trim().is_empty()).collect();
        let r = step(d, &w, &node.step, &input.join("\n\n")).await;
        let s = &mut run.steps[i];
        s.finished = now_unix();
        match r {
            Ok(out) => {
                s.state = StepState::Done;
                s.output = cap(out);
            }
            Err(e) => {
                s.state = StepState::Failed;
                s.output = format!("{e:#}");
            }
        }
        report(d, &run);
    }
    run.finished = now_unix();
    // Before the run is reported over, or Run now pressed straight after
    // would find it still running.
    d.workflows.running.lock().unwrap().remove(&w.id);
    report(d, &run);
}

fn cap(mut s: String) -> String {
    if s.len() > KEPT_OUTPUT {
        let mut cut = KEPT_OUTPUT;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
        s.push_str("\n…");
    }
    s
}

async fn step(d: &Daemon, w: &Workflow, step: &Step, input: &str) -> Result<String> {
    match step {
        Step::Trigger(_) => Ok(String::new()),
        Step::Agent(a) => {
            let prompt = fill(&a.prompt, input);
            if prompt.trim().is_empty() {
                bail!("the agent has nothing to do: write it a prompt");
            }
            let dir = if a.dir.trim().is_empty() {
                paths::expand("~")
            } else {
                paths::expand(a.dir.trim())
            };
            if !dir.is_dir() {
                bail!("{} isn't a folder", dir.display());
            }
            let name = if a.agent.is_empty() { "claude" } else { a.agent.as_str() };
            let agent = d
                .cfg
                .agents
                .get(name)
                .cloned()
                .or_else(|| pitwall_core::config::installed_agent(name))
                .ok_or_else(|| anyhow!("there's no agent called {name}"))?;
            let kind = kind_of(&agent.command).ok_or_else(|| {
                anyhow!("{name} can't run without a window; pick claude, codex or agy")
            })?;
            static AT_ONCE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);
            let _turn = AT_ONCE.acquire().await?;
            let how = Headless {
                model: Some(a.model.trim().to_string()).filter(|m| !m.is_empty()),
                web: true,
                what: "finish",
            };
            headless(name, &agent, kind, &dir, &prompt, &how).await
        }
        Step::Output(Output::Notify { title, body }) => {
            let title = if title.trim().is_empty() {
                w.name.clone()
            } else {
                title.trim().to_string()
            };
            let body = fill(body, input);
            if body.trim().is_empty() {
                bail!("there's nothing to send: nothing came in and the message is empty");
            }
            d.notify(title, body.clone());
            Ok(body)
        }
        Step::Output(Output::File { path, append }) => {
            if path.trim().is_empty() {
                bail!("pick a file to write to");
            }
            if input.trim().is_empty() {
                bail!("nothing came in to write");
            }
            let mut p = paths::expand(path.trim());
            if p.is_relative() {
                p = paths::expand("~").join(p);
            }
            write_out(&p, input, *append)
                .with_context(|| format!("couldn't write {}", p.display()))?;
            Ok(input.to_string())
        }
    }
}

fn write_out(p: &Path, text: &str, append: bool) -> Result<()> {
    use std::io::Write;
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if !append {
        std::fs::write(p, text)?;
        return Ok(());
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p)?;
    let head = Local::now().format("%Y-%m-%d %H:%M");
    write!(f, "## {head}\n\n{}\n\n", text.trim_end())?;
    Ok(())
}

/// With no window open to post it as Pitwall.app.
pub fn notify_system(title: &str, body: &str) {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("osascript");
        // As arguments, so quotes in them can't end the script early.
        c.args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
            title,
            body,
        ]);
        c
    };
    #[cfg(not(target_os = "macos"))]
    let mut cmd = {
        let mut c = std::process::Command::new("notify-send");
        c.args(["--app-name=pitwall", title, body]);
        c
    };
    let child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if let Ok(mut c) = child {
        std::thread::spawn(move || c.wait());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pitwall_core::workflow::{EVERY_DAY, WEEKDAYS};

    fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Local> {
        Local.with_ymd_and_hms(y, m, d, h, min, 0).earliest().unwrap()
    }

    #[test]
    fn a_daily_schedule_comes_due_at_its_time_on_its_days() {
        let s = Schedule {
            freq: Freq::Daily,
            days: WEEKDAYS,
            hour: 8,
            minute: 0,
        };
        // Wednesday 9 December 2026.
        let wed = at(2026, 12, 9, 9, 30);
        assert_eq!(last_slot(&s, wed), Some(at(2026, 12, 9, 8, 0).timestamp()));
        assert_eq!(next_slot(&s, wed), Some(at(2026, 12, 10, 8, 0).timestamp()));
        // Friday after eight: next is Monday.
        let fri = at(2026, 12, 11, 8, 1);
        assert_eq!(next_slot(&s, fri), Some(at(2026, 12, 14, 8, 0).timestamp()));
    }

    #[test]
    fn an_hourly_schedule_comes_due_each_hour_at_its_minute() {
        let s = Schedule {
            freq: Freq::Hourly,
            days: EVERY_DAY,
            hour: 0,
            minute: 15,
        };
        let now = at(2026, 12, 9, 9, 30);
        assert_eq!(last_slot(&s, now), Some(at(2026, 12, 9, 9, 15).timestamp()));
        assert_eq!(next_slot(&s, now), Some(at(2026, 12, 9, 10, 15).timestamp()));
    }

    #[test]
    fn a_schedule_fires_once_per_slot_and_not_for_the_one_before_it_was_seen() {
        let dir = std::env::temp_dir().join(format!("pitwall-wf-{}", std::process::id()));
        let k = Keeper::load(dir.join("workflows.json"));
        let w = Workflow::starter("w".into(), "w".into(), "/tmp".into(), "claude".into());
        k.st.lock().unwrap().workflows.push(w);
        // 08:00 daily: seen first at 09:00, then 08:00 the next day comes.
        assert!(k.due(at(2026, 12, 9, 9, 0)).is_empty());
        assert!(k.due(at(2026, 12, 9, 9, 1)).is_empty());
        assert_eq!(k.due(at(2026, 12, 10, 8, 0)), vec![("w".to_string(), 1)]);
        assert!(k.due(at(2026, 12, 10, 8, 1)).is_empty());
        // Asleep through it and woken too late to bother.
        assert!(k.due(at(2026, 12, 11, 20, 0)).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
