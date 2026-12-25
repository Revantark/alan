//! Subagents: agents the main agent starts for work of their own.
//!
//! A subagent is an ordinary [`Agent`] with its own conversation and tool loop.
//! [`Subagents`] starts them, passes messages on, stops them, and collects their
//! reports for the main agent's loop to pick up.
//!
//! Everything that changes while they work lives in one [`State`] behind one
//! lock. "Is anything still running?" and "is a report waiting?" are therefore
//! answered together, and a report cannot slip in between.

mod report;
mod tools;

#[cfg(test)]
mod tests;

pub use report::{SubagentOutcome, SubagentReport};
pub use tools::is_subagent_tool;

use crate::agent::{AgentEvent, Mode, ToolPermissionManager};
use crate::{Agent, AgentError, AgentMessage, AgentTool, SessionManager};
use ::tools::ToolError;
use async_trait::async_trait;
use providers::Model;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// How many subagents may work at the same time.
pub const MAX_RUNNING_SUBAGENTS: usize = 5;

/// A model a subagent can use in place of the main agent's.
#[derive(Clone)]
pub struct SubagentModel {
    pub model: Model,
    /// Tells the main agent when to pick this model. May be empty.
    pub note: String,
}

impl SubagentModel {
    fn id(&self) -> &str {
        &self.model.info().id
    }
}

/// Knows which models subagents may use. Which ones to offer is up to the
/// application; this crate only runs them.
#[async_trait]
pub trait SubagentCatalog: Send + Sync {
    /// The models to offer beside `main`, the main agent's own.
    async fn models(&self, main: &Model) -> Vec<SubagentModel>;
}

/// What a running subagent is doing, for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentStatus {
    pub name: String,
    pub model: String,
    /// The title of its latest tool call, once it made one.
    pub step: Option<String>,
    pub elapsed: Duration,
}

/// The parts of the main agent a new subagent takes over.
pub(crate) struct MainAgent {
    pub model: Model,
    pub tools: Vec<AgentTool>,
    pub mode: Mode,
    pub max_tool_rounds: usize,
    pub working_directory: Option<PathBuf>,
    pub permissions: Arc<dyn ToolPermissionManager>,
    pub session_id: String,
}

/// What the main agent asks for when it starts a subagent.
pub(crate) struct NewSubagent {
    pub name: String,
    pub system_prompt: String,
    pub task: String,
    pub model: Option<String>,
}

/// Whether a message reached a subagent at work or set an idle one to work.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    Queued,
    Woken,
}

struct Subagent {
    name: String,
    agent: Arc<Agent>,
    model: String,
    /// `Some` while it works.
    run: Option<Run>,
    /// The part of its cost already passed on to the main agent.
    billed: f64,
}

struct Run {
    stop: watch::Sender<bool>,
    started: Instant,
    step: Option<String>,
}

impl Run {
    fn new() -> Self {
        Self {
            stop: watch::Sender::new(false),
            started: Instant::now(),
            step: None,
        }
    }
}

#[derive(Default)]
struct State {
    /// Set at the start of every run of the main agent.
    main: Option<(MainAgent, Vec<SubagentModel>)>,
    subagents: Vec<Subagent>,
    reports: Vec<SubagentReport>,
    unbilled: f64,
}

impl State {
    fn running(&self) -> usize {
        self.subagents.iter().filter(|s| s.run.is_some()).count()
    }

    fn find(&mut self, name: &str) -> Option<&mut Subagent> {
        self.subagents.iter_mut().find(|s| s.name == name)
    }

    fn known(&mut self, name: &str) -> Result<&mut Subagent, ToolError> {
        let names: Vec<_> = self.subagents.iter().map(|s| s.name.clone()).collect();
        self.find(name).ok_or_else(|| {
            ToolError(match names.as_slice() {
                [] => format!("there is no subagent \"{name}\": none was started in this session"),
                names => format!(
                    "there is no subagent \"{name}\"; you have: {}",
                    names.join(", ")
                ),
            })
        })
    }

    fn check_capacity(&self) -> Result<(), ToolError> {
        if self.running() < MAX_RUNNING_SUBAGENTS {
            return Ok(());
        }
        Err(ToolError(format!(
            "{MAX_RUNNING_SUBAGENTS} subagents are already running, which is the limit. \
             Try again after one reports back, or do this part yourself."
        )))
    }
}

/// The subagents of one main agent.
pub(crate) struct Subagents {
    catalog: Arc<dyn SubagentCatalog>,
    /// Keeps their conversations, apart from the main agent's sessions.
    sessions: Arc<SessionManager>,
    state: watch::Sender<State>,
}

impl Subagents {
    pub(crate) fn new(catalog: Arc<dyn SubagentCatalog>, sessions: Arc<SessionManager>) -> Self {
        Self {
            catalog,
            sessions,
            state: watch::Sender::new(State::default()),
        }
    }

    /// Note what subagents started during this run take over from `main`, and
    /// return the tools the main agent manages them with.
    pub(crate) async fn begin_run(self: &Arc<Self>, mut main: MainAgent) -> Vec<AgentTool> {
        // Subagents cannot start their own, so they never get these tools.
        main.tools.retain(|tool| !is_subagent_tool(tool.id()));
        let models = self.catalog.models(&main.model).await;
        let tools = tools::subagent_tools(self, &models);
        self.update(|state| state.main = Some((main, models)));
        tools
    }

    /// Start a subagent on its task and return without waiting for it. The
    /// result is the model it runs on.
    pub(crate) fn start(self: &Arc<Self>, new: NewSubagent) -> Result<String, ToolError> {
        let NewSubagent {
            name,
            system_prompt,
            task,
            model,
        } = new;
        check_name(&name)?;
        self.update(|state| {
            if state.find(&name).is_some() {
                return Err(ToolError(format!(
                    "there already is a subagent \"{name}\". Message it to give it more work, \
                     or pick another name."
                )));
            }
            state.check_capacity()?;
            let (main, models) = state
                .main
                .as_ref()
                .ok_or_else(|| ToolError("subagents can only be started during a run".into()))?;

            let model = match &model {
                Some(id) => pick_model(models, id)?,
                None => main.model.clone(),
            };
            let model_id = model.info().id.clone();
            let agent = Agent::builder(model)
                .subagent_of(&main.session_id, &name)
                .system_prompt(system_prompt)
                .with_tools(main.tools.iter().cloned())
                .working_directory(main.working_directory.clone())
                .max_tool_rounds(main.max_tool_rounds)
                .permission_manager(Arc::clone(&main.permissions))
                .session_manager(Arc::clone(&self.sessions))
                .build()
                .map_err(|error| ToolError(error.to_string()))?;
            agent.set_mode(main.mode);

            let agent = Arc::new(agent);
            let run = Run::new();
            self.spawn_work(&name, &agent, task, &run);
            state.subagents.push(Subagent {
                name: name.clone(),
                agent,
                model: model_id.clone(),
                run: Some(run),
                billed: 0.0,
            });
            Ok(model_id)
        })
    }

    /// Pass `text` to a subagent: at its next step when it works, otherwise as
    /// a new task on top of everything it did so far.
    pub(crate) fn message(
        self: &Arc<Self>,
        name: &str,
        text: String,
    ) -> Result<Delivery, ToolError> {
        self.update(|state| {
            if let Subagent {
                agent,
                run: Some(_),
                ..
            } = state.known(name)?
            {
                // The agent holds one message; add to it instead of replacing it.
                let text = match agent.take_pending_steer() {
                    Some(waiting) => format!("{}\n\n{text}", waiting.text),
                    None => text,
                };
                agent.steer(text, Vec::new());
                return Ok(Delivery::Queued);
            }

            state.check_capacity()?;
            let mode = state.main.as_ref().map(|(main, _)| main.mode);
            let subagent = state.known(name)?;
            if let Some(mode) = mode {
                subagent.agent.set_mode(mode);
            }
            let run = Run::new();
            self.spawn_work(name, &subagent.agent, text, &run);
            subagent.run = Some(run);
            Ok(Delivery::Woken)
        })
    }

    /// Stop a subagent and wait until it has. Its conversation stays, so it can
    /// still be messaged. Returns whether it was running.
    pub(crate) async fn stop(&self, name: &str) -> Result<bool, ToolError> {
        let was_running = self.update(|state| {
            let subagent = state.known(name)?;
            if let Some(run) = &subagent.run {
                run.stop.send_replace(true);
            }
            Ok(subagent.run.is_some())
        })?;
        self.until(|state| {
            let mut subagents = state.subagents.iter();
            !subagents.any(|s| s.name == name && s.run.is_some())
        })
        .await;
        Ok(was_running)
    }

    /// Stop every subagent and wait until all of them have.
    pub(crate) async fn stop_all(&self) {
        self.update(|state| {
            for run in state.subagents.iter().filter_map(|s| s.run.as_ref()) {
                run.stop.send_replace(true);
            }
        });
        self.until(|state| state.running() == 0).await;
    }

    /// Forget every subagent: they belong to the conversation they were started
    /// in.
    pub(crate) async fn clear(&self) {
        self.stop_all().await;
        self.update(|state| *state = State::default());
    }

    /// Whether the main agent still has something to wait for or to read.
    pub(crate) fn is_active(&self) -> bool {
        let state = self.state.borrow();
        state.running() > 0 || !state.reports.is_empty()
    }

    /// Resolves once a report is waiting to be taken.
    pub(crate) async fn reported(&self) {
        self.until(|state| !state.reports.is_empty()).await;
    }

    pub(crate) fn take_report(&self) -> Option<SubagentReport> {
        self.update(|state| (!state.reports.is_empty()).then(|| state.reports.remove(0)))
    }

    /// The cost of subagents since the last call.
    pub(crate) fn take_cost(&self) -> f64 {
        self.update(|state| std::mem::take(&mut state.unbilled))
    }

    /// The subagents at work, in the order they were started.
    pub(crate) fn running(&self) -> Vec<SubagentStatus> {
        let state = self.state.borrow();
        let running = state.subagents.iter().filter_map(|subagent| {
            let run = subagent.run.as_ref()?;
            Some(SubagentStatus {
                name: subagent.name.clone(),
                model: subagent.model.clone(),
                step: run.step.clone(),
                elapsed: run.started.elapsed(),
            })
        });
        running.collect()
    }

    fn update<T>(&self, change: impl FnOnce(&mut State) -> T) -> T {
        let mut result = None;
        self.state.send_modify(|state| result = Some(change(state)));
        result.expect("send_modify runs the closure")
    }

    async fn until(&self, condition: impl FnMut(&State) -> bool) {
        // Only fails once the sender is gone, and `self` holds it.
        let _ = self.state.subscribe().wait_for(condition).await;
    }

    fn spawn_work(self: &Arc<Self>, name: &str, agent: &Arc<Agent>, task: String, run: &Run) {
        let subagents = Arc::clone(self);
        let worker = Worker {
            name: name.to_owned(),
            agent: Arc::clone(agent),
            stop: run.stop.subscribe(),
        };
        tokio::spawn(async move { subagents.work(worker, task).await });
    }

    /// Run a subagent until it has nothing left to do, then file its report.
    async fn work(&self, mut worker: Worker, task: String) {
        let mut next = Some(task);
        let mut texts = Vec::new();
        while let Some(task) = next {
            let (outcome, text) = worker.run(self, task).await;
            if !text.trim().is_empty() {
                texts.push(text);
            }
            // The run has let go of its context by now, so this does not wait.
            let cost = worker.agent.usage().await.cost.unwrap_or_default();
            next = self.settle(&worker, outcome, &texts, cost);
        }
    }

    /// Decide what follows a run, in one step with everything else that looks
    /// at the state: carry on with a message that came too late for the run, or
    /// report back.
    fn settle(
        &self,
        worker: &Worker,
        outcome: SubagentOutcome,
        texts: &[String],
        cost: f64,
    ) -> Option<String> {
        self.update(|state| {
            let subagent = state.find(&worker.name)?;
            let new_cost = cost - subagent.billed;
            subagent.billed = cost;

            let can_continue = match outcome {
                SubagentOutcome::Finished | SubagentOutcome::Unfinished => !*worker.stop.borrow(),
                SubagentOutcome::Failed(_) | SubagentOutcome::Stopped => false,
            };
            let next = match outcome {
                // A stopped subagent is not to act on what it was told before.
                SubagentOutcome::Stopped => worker.agent.take_pending_steer().and(None),
                _ if can_continue => worker.agent.take_pending_steer(),
                // Left for the next message to pick up.
                _ => None,
            };
            if next.is_none() {
                subagent.run = None;
                state.reports.push(SubagentReport {
                    name: worker.name.clone(),
                    outcome,
                    text: texts.join("\n\n"),
                });
            }
            state.unbilled += new_cost;
            next.map(|steer| steer.text)
        })
    }

    fn note_step(&self, name: &str, step: String) {
        self.update(|state| {
            if let Some(run) = state.find(name).and_then(|s| s.run.as_mut()) {
                run.step = Some(step);
            }
        });
    }
}

/// One subagent at work.
struct Worker {
    name: String,
    agent: Arc<Agent>,
    stop: watch::Receiver<bool>,
}

impl Worker {
    /// One run of the agent loop. Returns how it ended and what was written.
    async fn run(&mut self, subagents: &Subagents, task: String) -> (SubagentOutcome, String) {
        let history = self.agent.messages().await.len();
        let error = match self.follow(subagents, task).await {
            Ok(text) => return (SubagentOutcome::Finished, text),
            Err(error) => error,
        };
        let outcome = match error {
            AgentError::Aborted => SubagentOutcome::Stopped,
            AgentError::MaxToolRounds => SubagentOutcome::Unfinished,
            error => SubagentOutcome::Failed(error.to_string()),
        };
        let messages = self.agent.messages().await;
        (outcome, last_text(&messages[history..]))
    }

    async fn follow(&mut self, subagents: &Subagents, task: String) -> Result<String, AgentError> {
        let mut stream = self.agent.ask(self.agent.prompt().content(task))?;
        let mut stopping = false;
        loop {
            let event = tokio::select! {
                biased;
                _ = self.stop.wait_for(|stop| *stop), if !stopping => {
                    stream.abort();
                    stopping = true;
                    continue;
                }
                event = stream.recv() => event,
            };
            match event {
                Some(Ok(AgentEvent::ToolCallStarted { name, title, .. })) => {
                    subagents.note_step(&self.name, title.unwrap_or(name));
                }
                Some(Ok(AgentEvent::Finished { response, .. })) => return Ok(response.text()),
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error),
                None => return Err(AgentError::EventStreamClosed),
            }
        }
    }
}

/// The last thing an agent wrote, to report how far it got.
fn last_text(messages: &[AgentMessage]) -> String {
    let texts = messages.iter().rev().filter_map(|message| match message {
        AgentMessage::Assistant(response) => Some(response.text()),
        _ => None,
    });
    texts
        .into_iter()
        .find(|text| !text.trim().is_empty())
        .unwrap_or_default()
}

fn pick_model(models: &[SubagentModel], id: &str) -> Result<Model, ToolError> {
    if let Some(found) = models.iter().find(|model| model.id() == id) {
        return Ok(found.model.clone());
    }
    let ids: Vec<_> = models.iter().map(SubagentModel::id).collect();
    Err(ToolError(format!(
        "subagents cannot use the model \"{id}\". Leave it out to use your own model{}",
        match ids.as_slice() {
            [] => ".".to_owned(),
            ids => format!(", or use one of: {}", ids.join(", ")),
        }
    )))
}

/// Names are shown in the terminal and written into reports, so they stay plain.
fn check_name(name: &str) -> Result<(), ToolError> {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if (1..=40).contains(&name.len()) && name.chars().all(is_plain) {
        return Ok(());
    }
    Err(ToolError(
        "a subagent's name is 1 to 40 letters, digits, dashes or underscores".into(),
    ))
}
