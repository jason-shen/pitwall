//! Workflows: a trigger, agents run headless one after another, and what's
//! done with what they wrote. The daemon keeps and runs them; the window
//! edits them on a canvas.

use std::collections::{BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Workflow {
    pub id: String,
    pub name: String,
    /// Its schedules don't fire. Running it by hand still works.
    #[serde(default)]
    pub paused: bool,
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Node {
    pub id: u32,
    /// Top left on the canvas.
    pub x: f32,
    pub y: f32,
    pub step: Step,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Step {
    Trigger(Trigger),
    Agent(AgentStep),
    Output(Output),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Trigger {
    Manual,
    Schedule(Schedule),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Schedule {
    pub freq: Freq,
    /// Bit 0 is Monday, bit 6 Sunday.
    pub days: u8,
    /// Unused when hourly.
    pub hour: u8,
    pub minute: u8,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub enum Freq {
    Hourly,
    Daily,
}

pub const EVERY_DAY: u8 = 0x7f;
pub const WEEKDAYS: u8 = 0x1f;
pub const WEEKENDS: u8 = 0x60;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct AgentStep {
    /// `{input}` is replaced with what the steps before it wrote.
    pub prompt: String,
    /// The folder it runs in.
    pub dir: String,
    /// Key into `[agents]`: claude, codex or agy, the ones that run headless.
    pub agent: String,
    /// "" for the agent's own default.
    pub model: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Output {
    /// An empty body sends the input.
    Notify { title: String, body: String },
    /// `~/` works; a relative path is from your home folder.
    File { path: String, append: bool },
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct Edge {
    pub from: u32,
    pub to: u32,
}

/// One run, from a trigger or of a single step.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Run {
    pub id: u64,
    pub workflow: String,
    pub started: i64,
    /// 0 while it's running.
    pub finished: i64,
    /// Started on its schedule rather than by you.
    pub scheduled: bool,
    pub steps: Vec<StepRun>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct StepRun {
    pub node: u32,
    pub state: StepState,
    /// What it wrote, or why it failed.
    pub output: String,
    pub started: i64,
    pub finished: i64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepState {
    Waiting,
    Running,
    Done,
    Failed,
    Skipped,
}

/// Every workflow with its recent runs, and when each schedule fires next.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Book {
    pub workflows: Vec<Workflow>,
    /// Oldest first.
    pub runs: Vec<Run>,
    pub next: Vec<NextFire>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct NextFire {
    pub workflow: String,
    pub node: u32,
    pub at: i64,
}

impl Run {
    pub fn step(&self, node: u32) -> Option<&StepRun> {
        self.steps.iter().find(|s| s.node == node)
    }
    pub fn running(&self) -> bool {
        self.finished == 0
    }
    pub fn failed(&self) -> bool {
        self.steps.iter().any(|s| s.state == StepState::Failed)
    }
}

impl Workflow {
    /// A schedule, an agent and a notification, laid out left to right.
    pub fn starter(id: String, name: String, dir: String, agent: String) -> Workflow {
        Workflow {
            id,
            name,
            paused: false,
            nodes: vec![
                Node {
                    id: 1,
                    x: 0.0,
                    y: 40.0,
                    step: Step::Trigger(Trigger::Schedule(Schedule {
                        freq: Freq::Daily,
                        days: EVERY_DAY,
                        hour: 8,
                        minute: 0,
                    })),
                },
                Node {
                    id: 2,
                    x: 480.0,
                    y: 0.0,
                    step: Step::Agent(AgentStep {
                        prompt: String::new(),
                        dir,
                        agent,
                        model: String::new(),
                    }),
                },
                Node {
                    id: 3,
                    x: 960.0,
                    y: 40.0,
                    step: Step::Output(Output::Notify {
                        title: String::new(),
                        body: String::new(),
                    }),
                },
            ],
            edges: vec![Edge { from: 1, to: 2 }, Edge { from: 2, to: 3 }],
        }
    }

    pub fn node(&self, id: u32) -> Option<&Node> {
        self.nodes.iter().find(|n| n.id == id)
    }

    pub fn node_mut(&mut self, id: u32) -> Option<&mut Node> {
        self.nodes.iter_mut().find(|n| n.id == id)
    }

    pub fn next_id(&self) -> u32 {
        self.nodes.iter().map(|n| n.id).max().unwrap_or(0) + 1
    }

    /// Takes the node and its lines out.
    pub fn remove(&mut self, id: u32) {
        self.nodes.retain(|n| n.id != id);
        self.edges.retain(|e| e.from != id && e.to != id);
    }

    pub fn upstream(&self, id: u32) -> Vec<u32> {
        self.edges.iter().filter(|e| e.to == id).map(|e| e.from).collect()
    }

    fn downstream(&self, id: u32) -> impl Iterator<Item = u32> + '_ {
        self.edges.iter().filter(move |e| e.from == id).map(|e| e.to)
    }

    /// Why a line from `from` to `to` can't be drawn, if it can't.
    pub fn link_problem(&self, from: u32, to: u32) -> Option<&'static str> {
        let (Some(a), Some(b)) = (self.node(from), self.node(to)) else {
            return Some("that step is gone");
        };
        if from == to {
            return Some("a step can't feed itself");
        }
        if matches!(b.step, Step::Trigger(_)) {
            return Some("nothing runs before a trigger");
        }
        if matches!(a.step, Step::Output(_)) {
            return Some("an output is the last step");
        }
        if self.edges.contains(&Edge { from, to }) {
            return Some("they're already joined");
        }
        if self.reaches(to, from) {
            return Some("that would make a loop");
        }
        None
    }

    fn reaches(&self, from: u32, to: u32) -> bool {
        let mut seen = BTreeSet::new();
        let mut todo = vec![from];
        while let Some(n) = todo.pop() {
            if n == to {
                return true;
            }
            if seen.insert(n) {
                todo.extend(self.downstream(n));
            }
        }
        false
    }

    /// The steps a run from `start` goes through, each after every step
    /// before it that the run also reaches.
    pub fn order_from(&self, start: u32) -> Vec<u32> {
        let mut reach = BTreeSet::new();
        let mut todo = vec![start];
        while let Some(n) = todo.pop() {
            if self.node(n).is_some() && reach.insert(n) {
                todo.extend(self.downstream(n));
            }
        }
        // Kahn's, counting only lines inside the run: a second trigger
        // feeding the same agent isn't waited for.
        let mut waiting: std::collections::BTreeMap<u32, usize> = reach
            .iter()
            .map(|&n| (n, self.upstream(n).iter().filter(|u| reach.contains(u)).count()))
            .collect();
        let mut ready: VecDeque<u32> = waiting
            .iter()
            .filter(|(_, &c)| c == 0)
            .map(|(&n, _)| n)
            .collect();
        let mut out = vec![];
        while let Some(n) = ready.pop_front() {
            out.push(n);
            for d in self.downstream(n).collect::<Vec<_>>() {
                if let Some(c) = waiting.get_mut(&d) {
                    *c -= 1;
                    if *c == 0 {
                        ready.push_back(d);
                    }
                }
            }
        }
        out
    }

    pub fn triggers(&self) -> impl Iterator<Item = (u32, &Trigger)> {
        self.nodes.iter().filter_map(|n| match &n.step {
            Step::Trigger(t) => Some((n.id, t)),
            _ => None,
        })
    }
}

/// `{input}` filled in, or the input put after the text when it doesn't ask
/// for it anywhere.
pub fn fill(text: &str, input: &str) -> String {
    if text.contains("{input}") {
        return text.replace("{input}", input);
    }
    match (text.trim().is_empty(), input.trim().is_empty()) {
        (true, _) => input.to_string(),
        (false, true) => text.to_string(),
        (false, false) => format!("{text}\n\n{input}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain() -> Workflow {
        Workflow::starter("w".into(), "w".into(), "/tmp".into(), "claude".into())
    }

    #[test]
    fn a_run_goes_through_what_the_trigger_reaches_in_order() {
        let mut w = chain();
        // A second agent that also feeds the notification.
        w.nodes.push(Node {
            id: 4,
            x: 0.0,
            y: 0.0,
            step: Step::Agent(AgentStep::default()),
        });
        w.edges.push(Edge { from: 1, to: 4 });
        w.edges.push(Edge { from: 4, to: 3 });
        let order = w.order_from(1);
        assert_eq!(order[0], 1);
        assert_eq!(order.last(), Some(&3));
        assert_eq!(order.len(), 4);
        assert_eq!(w.order_from(2), vec![2, 3]);
    }

    #[test]
    fn lines_that_would_loop_or_run_backwards_are_refused() {
        let mut w = chain();
        assert!(w.link_problem(3, 2).is_some());
        assert!(w.link_problem(2, 1).is_some());
        assert!(w.link_problem(1, 2).is_some());
        w.nodes.push(Node {
            id: 4,
            x: 0.0,
            y: 0.0,
            step: Step::Agent(AgentStep::default()),
        });
        w.edges.push(Edge { from: 2, to: 4 });
        assert!(w.link_problem(4, 2).is_some());
        assert_eq!(w.link_problem(1, 4), None);
        w.remove(2);
        assert!(w.edges.iter().all(|e| e.from != 2 && e.to != 2));
    }

    #[test]
    fn the_input_goes_where_it_is_asked_for_or_last() {
        assert_eq!(fill("sum up: {input}.", "x"), "sum up: x.");
        assert_eq!(fill("sum up", "x"), "sum up\n\nx");
        assert_eq!(fill("sum up", ""), "sum up");
        assert_eq!(fill("", "x"), "x");
    }
}
