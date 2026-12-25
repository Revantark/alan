use super::*;
use crate::agent::{Permission, ToolAuthorization};
use crate::{AgentMessage, AgentStream, Session, SessionRecord};
use ::tools::{ToolExecutor, ToolOutput};
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use llm::{LlmApi, LlmError, LlmEvent, Message, StopReason, ToolCall, ToolDefinition, Usage};
use providers::{ModelInfo, ModelOptions, OpenRouterProvider, ProviderId};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use tokio::sync::{Barrier, Notify, Semaphore};

const MAIN: &str = "You are the main agent.";

/// Every test fails instead of hanging when something is never woken.
const PATIENCE: Duration = Duration::from_secs(20);

/// One request as the model server sees it.
#[derive(Clone, Debug)]
struct Request {
    model: String,
    effort: llm::ReasoningEffort,
    messages: Vec<Message>,
    tools: Vec<ToolDefinition>,
}

impl Request {
    fn system(&self) -> &str {
        match self.messages.first() {
            Some(first) if first.role == llm::Role::System => {
                first.content.as_deref().unwrap_or_default()
            }
            _ => "",
        }
    }

    /// How many times this agent has answered before.
    fn round(&self) -> usize {
        let is_answer = |m: &&Message| m.role == llm::Role::Assistant;
        self.messages.iter().filter(is_answer).count()
    }

    fn text(&self) -> String {
        let contents = self.messages.iter().filter_map(|m| m.content.clone());
        contents.collect::<Vec<_>>().join("\n")
    }

    fn tool_names(&self) -> Vec<&str> {
        self.tools.iter().map(|tool| tool.name.as_str()).collect()
    }
}

type Reply = Result<Vec<LlmEvent>, LlmError>;

type Script = dyn Fn(Request) -> BoxFuture<'static, Reply> + Send + Sync;

/// A model that answers through a closure, which may wait before it does.
struct ScriptedApi {
    script: Box<Script>,
    requests: Arc<Mutex<Vec<Request>>>,
}

#[async_trait]
impl LlmApi for ScriptedApi {
    async fn stream(&self, request: llm::LlmRequest<'_>) -> Result<llm::LlmStream, LlmError> {
        let tools = request.tools.iter().filter_map(|tool| match tool {
            llm::ToolSpec::Function(definition) => Some(definition.clone()),
            llm::ToolSpec::Server(_) => None,
        });
        let request = Request {
            model: request.model_id.to_owned(),
            effort: request.reasoning_effort,
            messages: request.messages.to_vec(),
            tools: tools.collect(),
        };
        self.requests.lock().unwrap().push(request.clone());
        let events = (self.script)(request).await?;
        Ok(Box::pin(futures_util::stream::iter(
            events.into_iter().map(Ok),
        )))
    }
}

fn done(stop_reason: StopReason) -> LlmEvent {
    LlmEvent::Done {
        stop_reason,
        usage: None,
        model: None,
    }
}

fn say(text: impl Into<String>) -> Reply {
    Ok(vec![
        LlmEvent::TextDelta { text: text.into() },
        done(StopReason::Stop),
    ])
}

/// Text, if any, and then tool calls.
fn say_and_call(text: &str, calls: &[(&str, Value)]) -> Reply {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    let mut events = Vec::new();
    if !text.is_empty() {
        events.push(LlmEvent::TextDelta { text: text.into() });
    }
    for (index, (name, arguments)) in calls.iter().enumerate() {
        events.push(LlmEvent::ToolCallDelta {
            index,
            id: Some(format!("call-{}", NEXT.fetch_add(1, Ordering::SeqCst))),
            name: Some((*name).to_owned()),
            arguments: arguments.to_string(),
            signature: None,
        });
    }
    events.push(done(StopReason::ToolUse));
    Ok(events)
}

fn call(calls: &[(&str, Value)]) -> Reply {
    say_and_call("", calls)
}

fn spawn(name: &str) -> (&'static str, Value) {
    let arguments = json!({
        "name": name,
        "system_prompt": format!("You are {name}."),
        "task": format!("Do the work of {name}."),
    });
    ("spawn_agent", arguments)
}

fn message(name: &str, text: &str) -> (&'static str, Value) {
    ("message_agent", json!({"name": name, "message": text}))
}

fn stop(name: &str) -> (&'static str, Value) {
    ("stop_agent", json!({"name": name}))
}

fn bind(api: &Arc<ScriptedApi>, id: &str) -> Model {
    let provider = OpenRouterProvider::builder("key")
        .with_models([ModelInfo::new(id, ProviderId::new("openrouter"))])
        .with_api(api.clone())
        .build()
        .unwrap();
    let options = ModelOptions {
        reasoning_effort: llm::ReasoningEffort::High,
        ..ModelOptions::default()
    };
    providers::bind_model(&provider, id, options).unwrap()
}

struct Catalog(Vec<SubagentModel>);

#[async_trait]
impl SubagentCatalog for Catalog {
    async fn models(&self, _main: &Model) -> Vec<SubagentModel> {
        self.0.clone()
    }
}

/// A tool that runs a closure.
struct FnTool<F>(F);

#[async_trait]
impl<F> ToolExecutor for FnTool<F>
where
    F: Fn(&ToolCall) -> BoxFuture<'static, Result<ToolOutput, ToolError>> + Send + Sync,
{
    async fn execute(&self, call: &ToolCall) -> Result<ToolOutput, ToolError> {
        (self.0)(call).await
    }
}

fn tool<F>(name: &str, run: F) -> AgentTool
where
    F: Fn(&ToolCall) -> BoxFuture<'static, Result<ToolOutput, ToolError>> + Send + Sync + 'static,
{
    let definition = ToolDefinition {
        name: name.into(),
        description: String::new(),
        parameters: json!({"type": "object"}),
    };
    AgentTool::new(definition, FnTool(run))
}

fn ok_tool(name: &str) -> AgentTool {
    tool(name, |_| {
        Box::pin(async { Ok(ToolOutput::Text("ok".into())) })
    })
}

struct Setup {
    directory: PathBuf,
    requests: Arc<Mutex<Vec<Request>>>,
    main: Arc<Agent>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

impl Setup {
    fn new<F>(script: F) -> Self
    where
        F: Fn(Request) -> BoxFuture<'static, Reply> + Send + Sync + 'static,
    {
        Self::with(script, |builder| builder)
    }

    fn with<F>(
        script: F,
        configure: impl FnOnce(crate::AgentBuilder) -> crate::AgentBuilder,
    ) -> Self
    where
        F: Fn(Request) -> BoxFuture<'static, Reply> + Send + Sync + 'static,
    {
        let directory =
            std::env::temp_dir().join(format!("alan-subagents-{}", uuid::Uuid::new_v4()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let api = Arc::new(ScriptedApi {
            script: Box::new(script),
            requests: Arc::clone(&requests),
        });
        let catalog = Catalog(vec![SubagentModel {
            model: bind(&api, "small/flash"),
            note: "quick and cheap".into(),
        }]);
        let builder = Agent::builder(bind(&api, "big/main"))
            .system_prompt(MAIN)
            .session_manager(Arc::new(SessionManager::new(directory.join("sessions"))))
            .with_subagents(
                Arc::new(catalog),
                Arc::new(SessionManager::new(directory.join("subagents"))),
            );
        Self {
            directory,
            requests,
            main: Arc::new(configure(builder).build().unwrap()),
        }
    }

    fn ask(&self, prompt: &str) -> AgentStream {
        let prompt = self.main.prompt().content(prompt).stream(true);
        self.main.ask(prompt).unwrap()
    }

    /// Run a prompt to its end and return the final answer.
    async fn run(&self, prompt: &str) -> String {
        let answer = tokio::time::timeout(PATIENCE, self.ask(prompt).into_response());
        answer.await.expect("the run hangs").unwrap().text()
    }

    /// The requests of the agent with this system prompt.
    fn requests_of(&self, system: &str) -> Vec<Request> {
        let requests = self.requests.lock().unwrap();
        let own = requests.iter().filter(|r| r.system() == system);
        own.cloned().collect()
    }

    async fn reports(&self) -> Vec<SubagentReport> {
        let messages = self.main.messages().await;
        let reports = messages.into_iter().filter_map(|message| match message {
            AgentMessage::SubagentReport(report) => Some(report),
            _ => None,
        });
        reports.collect()
    }

    async fn tool_results(&self) -> Vec<String> {
        let messages = self.main.messages().await;
        let results = messages.into_iter().filter_map(|message| match message {
            AgentMessage::ToolResult { content, .. } => Some(content),
            _ => None,
        });
        results.collect()
    }
}

fn finished(name: &str, text: &str) -> SubagentReport {
    SubagentReport {
        name: name.into(),
        outcome: SubagentOutcome::Finished,
        text: text.into(),
    }
}

/// Read events until `wanted` arrives.
async fn wait_for(stream: &mut AgentStream, wanted: impl Fn(&AgentEvent) -> bool) {
    let search = async {
        loop {
            let event = stream.recv().await.expect("the run ended").unwrap();
            if wanted(&event) {
                return;
            }
        }
    };
    let found = tokio::time::timeout(PATIENCE, search).await;
    found.expect("the event never came");
}

async fn eventually(condition: impl Fn() -> bool) {
    let check = async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let met = tokio::time::timeout(PATIENCE, check).await;
    met.expect("the condition was never met");
}

fn is_waiting(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::WaitingForSubagents)
}

// ---------------------------------------------------------------------------
// Parallel, and limited
// ---------------------------------------------------------------------------

/// Nobody passes the barrier before all five have reached it, so this only ends
/// when they really work at the same time.
#[tokio::test(flavor = "multi_thread")]
async fn five_subagents_work_at_once_and_a_sixth_is_refused() {
    let barrier = Arc::new(Barrier::new(MAX_RUNNING_SUBAGENTS));
    let setup = Setup::new(move |request| {
        let barrier = Arc::clone(&barrier);
        Box::pin(async move {
            if request.system() != MAIN {
                barrier.wait().await;
                return say(format!("done: {}", request.system()));
            }
            match request.round() {
                0 => call(&["a", "b", "c", "d", "e", "f"].map(spawn)),
                _ => say("all in"),
            }
        })
    });

    assert_eq!(setup.run("go").await, "all in");

    let results = setup.tool_results().await;
    assert!(
        results[..5].iter().all(|r| r.starts_with("Started")),
        "{results:?}"
    );
    assert!(
        results[5].contains("5 subagents are already running"),
        "{results:?}"
    );
    let mut names: Vec<_> = setup.reports().await.into_iter().map(|r| r.name).collect();
    names.sort();
    assert_eq!(names, ["a", "b", "c", "d", "e"]);
}

#[tokio::test]
async fn a_finished_subagent_makes_room_for_another() {
    let setup = Setup::new(|request| {
        Box::pin(async move {
            if request.system() != MAIN {
                return say("done");
            }
            // Every report is a round of its own at the latest.
            let reports = request.text().matches("<subagent_report").count();
            match (request.round(), reports) {
                (0, _) => call(&["a", "b", "c", "d", "e"].map(spawn)),
                (_, 5) if !request.text().contains("Started \"f\"") => call(&[spawn("f")]),
                _ => say("waiting"),
            }
        })
    });

    setup.run("go").await;

    assert_eq!(setup.reports().await.len(), 6);
}

#[tokio::test]
async fn waking_a_finished_subagent_counts_against_the_limit() {
    let release = Arc::new(Semaphore::new(0));
    let setup = {
        let release = Arc::clone(&release);
        Setup::new(move |request| {
            let release = Arc::clone(&release);
            Box::pin(async move {
                if request.system() == "You are early." {
                    return say("early");
                }
                if request.system() != MAIN {
                    let _released = release.acquire().await.unwrap();
                    return say("done");
                }
                let text = request.text();
                if request.round() == 0 {
                    call(&[spawn("early")])
                } else if !text.contains("subagent_report") {
                    say("waiting")
                } else if !text.contains("Started \"e\"") {
                    call(&["a", "b", "c", "d", "e"].map(spawn))
                } else if was_messaged(&text) {
                    release.add_permits(1);
                    say("ok")
                } else {
                    call(&[message("early", "more")])
                }
            })
        })
    };

    setup.run("go").await;

    let results = setup.tool_results().await;
    let refused = results.last().unwrap();
    assert!(
        refused.contains("5 subagents are already running"),
        "{results:?}"
    );
    assert_eq!(setup.requests_of("You are early.").len(), 1);
}

/// Whether "early" was messaged, whatever came of it.
fn was_messaged(text: &str) -> bool {
    text.contains("already running") || text.contains("again")
}

// ---------------------------------------------------------------------------
// Independent
// ---------------------------------------------------------------------------

/// The subagent cannot answer before the main agent has used its tool three
/// times, so spawning must not hold the main agent up.
#[tokio::test]
async fn the_main_agent_keeps_working_while_a_subagent_does() {
    let probes = Arc::new(Semaphore::new(0));
    let probe = {
        let probes = Arc::clone(&probes);
        tool("probe", move |_| {
            probes.add_permits(1);
            Box::pin(async { Ok(ToolOutput::Text("probed".into())) })
        })
    };
    let setup = Setup::with(
        move |request| {
            let probes = Arc::clone(&probes);
            Box::pin(async move {
                if request.system() != MAIN {
                    let _three = probes.acquire_many(3).await.unwrap();
                    return say("the main agent was busy");
                }
                match request.round() {
                    0 => call(&[spawn("helper")]),
                    1..=3 => call(&[("probe", json!({}))]),
                    _ => say("finished"),
                }
            })
        },
        |builder| builder.with_tools([probe]),
    );

    assert_eq!(setup.run("go").await, "finished");
    assert_eq!(
        setup.reports().await,
        [finished("helper", "the main agent was busy")]
    );
}

#[tokio::test]
async fn a_clone_gets_the_written_prompt_and_nothing_of_the_conversation() {
    let system = "You are a careful reader.\n  Keep \"quotes\" and ünïcode. ";
    let setup = Setup::with(
        move |request| {
            Box::pin(async move {
                match (request.system(), request.round()) {
                    (MAIN, 0) => call(&[
                        ("look", json!({"path": "secret-argument"})),
                        (
                            "spawn_agent",
                            json!({"name": "reader", "system_prompt": system, "task": "Read a.rs."}),
                        ),
                    ]),
                    (MAIN, _) => say("ok"),
                    _ => say("read"),
                }
            })
        },
        |builder| {
            builder
                .with_directory("/work/project")
                .with_tools([ok_tool("look")])
        },
    );

    setup.run("the secret prompt").await;

    let requests = setup.requests_of(system);
    let request = &requests[0];
    assert_eq!(request.system(), system, "word for word");
    assert_eq!(request.messages.len(), 2);
    let task = request.messages[1].content.as_deref().unwrap();
    assert!(task.starts_with("Read a.rs.\n"), "{task}");
    assert!(task.contains("/work/project"), "{task}");
    assert!(!format!("{request:?}").contains("secret"), "{request:?}");

    // A clone: the same model, effort and tools, minus the power to start more.
    let main = &setup.requests_of(MAIN)[0];
    assert_eq!(request.model, main.model);
    assert_eq!(request.effort, main.effort);
    assert_eq!(request.tool_names(), ["look"]);
    assert_eq!(
        main.tool_names(),
        ["look", "spawn_agent", "message_agent", "stop_agent"]
    );
}

/// The main agent has the tools from its first run on, so a later one could pass
/// them down.
#[tokio::test]
async fn subagents_never_get_the_tools_to_start_their_own() {
    let setup = Setup::new(|request| {
        Box::pin(async move {
            let text = request.text();
            match request.system() {
                MAIN if text.contains("Started") => say("ok"),
                MAIN if text.contains("second prompt") => call(&[spawn("late")]),
                _ => say("done"),
            }
        })
    });

    setup.run("first prompt").await;
    setup.run("second prompt").await;

    let requests = setup.requests_of("You are late.");
    let names = requests[0].tool_names();
    assert!(names.is_empty(), "{names:?}");
}

#[tokio::test]
async fn a_subagent_runs_on_the_model_it_was_given() {
    let setup = Setup::new(|request| {
        Box::pin(async move {
            let on = |name: &str, model: Value| {
                let (tool, mut arguments) = spawn(name);
                arguments["model"] = model;
                (tool, arguments)
            };
            match (request.system(), request.round()) {
                (MAIN, 0) => call(&[
                    on("cheap", json!("small/flash")),
                    on("wrong", json!("huge/unknown")),
                    on("empty", json!("")),
                    on("null", json!(null)),
                ]),
                (MAIN, _) => say("ok"),
                _ => say("done"),
            }
        })
    });

    setup.run("go").await;

    let model_of = |name: &str| {
        let requests = setup.requests_of(&format!("You are {name}."));
        requests.first().map(|request| request.model.clone())
    };
    assert_eq!(model_of("cheap").as_deref(), Some("small/flash"));
    assert_eq!(model_of("empty").as_deref(), Some("big/main"));
    assert_eq!(model_of("null").as_deref(), Some("big/main"));
    assert_eq!(model_of("wrong"), None);
    let results = setup.tool_results().await;
    assert!(results[1].contains("huge/unknown"), "{results:?}");
    assert!(results[1].contains("small/flash"), "{results:?}");
}

#[tokio::test]
async fn the_models_are_offered_with_their_notes() {
    let setup = Setup::new(|_| Box::pin(async { say("hi") }));
    setup.run("go").await;

    let main = &setup.requests_of(MAIN)[0];
    let spawn = main.tools.iter().find(|t| t.name == "spawn_agent").unwrap();

    assert!(spawn.description.contains("- small/flash: quick and cheap"));
    let offered = &spawn.parameters["properties"]["model"]["enum"];
    assert_eq!(offered, &json!(["small/flash"]));
}

// ---------------------------------------------------------------------------
// Long work
// ---------------------------------------------------------------------------

/// The subagent only starts its 150 rounds once the main agent has gone quiet.
#[tokio::test]
async fn a_subagent_keeps_working_long_after_the_main_agent_went_quiet() {
    let quiet = Arc::new(Semaphore::new(0));
    let rounds = Arc::new(AtomicUsize::new(0));
    let setup = {
        let (quiet, rounds) = (Arc::clone(&quiet), Arc::clone(&rounds));
        Setup::with(
            move |request| {
                let (quiet, rounds) = (Arc::clone(&quiet), Arc::clone(&rounds));
                Box::pin(async move {
                    match (request.system(), request.round()) {
                        (MAIN, 0) => call(&[spawn("marathon")]),
                        (MAIN, 1) => say("nothing left for me"),
                        (MAIN, _) => say("it is done"),
                        (_, 150) => say("150 rounds later"),
                        _ => {
                            let _quiet = quiet.acquire().await.unwrap();
                            rounds.fetch_add(1, Ordering::SeqCst);
                            call(&[("step", json!({}))])
                        }
                    }
                })
            },
            |builder| builder.with_tools([ok_tool("step")]),
        )
    };

    let mut stream = setup.ask("go");
    wait_for(&mut stream, is_waiting).await;
    assert_eq!(rounds.load(Ordering::SeqCst), 0);
    assert_eq!(setup.main.running_subagents().len(), 1);
    quiet.add_permits(1);

    let answer = tokio::time::timeout(PATIENCE, stream.into_response());
    assert_eq!(answer.await.unwrap().unwrap().text(), "it is done");
    assert_eq!(rounds.load(Ordering::SeqCst), 150);
    assert_eq!(
        setup.reports().await,
        [finished("marathon", "150 rounds later")]
    );
}

#[tokio::test]
async fn a_subagent_at_its_limit_reports_and_continues_when_told() {
    let setup = Setup::with(
        |request| {
            Box::pin(async move {
                if request.system() != MAIN {
                    return match request.round() {
                        12 => say("finally done"),
                        round => say_and_call(&format!("step {round}"), &[("step", json!({}))]),
                    };
                }
                let text = request.text();
                match request.round() {
                    0 => call(&[spawn("long")]),
                    _ if text.contains("finally done") => say("good"),
                    _ if text.contains("used up its tool rounds") && !text.contains("again") => {
                        call(&[message("long", "carry on")])
                    }
                    _ => say("waiting"),
                }
            })
        },
        |builder| builder.max_tool_rounds(8).with_tools([ok_tool("step")]),
    );

    assert_eq!(setup.run("go").await, "good");

    assert_eq!(
        setup.reports().await,
        [
            SubagentReport {
                name: "long".into(),
                outcome: SubagentOutcome::Unfinished,
                text: "step 7".into(),
            },
            finished("long", "finally done"),
        ]
    );
    // It went on with everything it had, not from the start.
    let requests = setup.requests_of("You are long.");
    let last = requests.last().unwrap().text();
    assert!(last.contains("Do the work of long."), "{last}");
    assert!(
        last.contains("step 0") && last.contains("carry on"),
        "{last}"
    );
}

/// Run `attempt` many times, each with a slightly different delay in
/// microseconds.
async fn race<F: Future<Output = ()>>(attempt: impl Fn(u64) -> F) {
    futures_util::stream::iter((0..100).map(|n| n * 30))
        .for_each_concurrent(8, attempt)
        .await;
}

/// The timer only counts milliseconds, which would skip over most moments.
async fn pause(microseconds: u64) {
    let end = Instant::now() + Duration::from_micros(microseconds);
    while Instant::now() < end {
        tokio::task::yield_now().await;
    }
}

/// The last answers of the subagent and of the main agent set off together, and
/// the main agent's comes a little later each time.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_that_lands_as_the_main_agent_finishes_still_arrives() {
    race(|delay| async move {
        let start = Arc::new(Barrier::new(2));
        let setup = Setup::new(move |request| {
            let start = Arc::clone(&start);
            Box::pin(async move {
                if request.system() != MAIN {
                    start.wait().await;
                    return say("late news");
                }
                match request.round() {
                    0 => call(&[spawn("racer")]),
                    1 => {
                        start.wait().await;
                        pause(delay).await;
                        say("answer")
                    }
                    _ => say("read it"),
                }
            })
        });

        assert_eq!(setup.run("go").await, "read it", "delay {delay}");
        assert_eq!(setup.reports().await, [finished("racer", "late news")]);
    })
    .await;
}

/// The moment the test above may miss: the report is there, and nobody works any
/// more, when the main agent gives what would be its last answer.
#[tokio::test]
async fn a_report_that_came_during_the_last_answer_is_read() {
    let subagents: Arc<OnceLock<Arc<Subagents>>> = Arc::default();
    let setup = {
        let subagents = Arc::clone(&subagents);
        Setup::new(move |request| {
            let subagents = Arc::clone(&subagents);
            Box::pin(async move {
                match (request.system(), request.round()) {
                    (MAIN, 0) => call(&[spawn("racer")]),
                    (MAIN, 1) => {
                        subagents.get().unwrap().reported().await;
                        say("answer")
                    }
                    (MAIN, _) => say("read it"),
                    _ => say("news"),
                }
            })
        })
    };
    let _ = subagents.set(setup.main.subagents.clone().unwrap());

    assert_eq!(setup.run("go").await, "read it");
    assert_eq!(setup.reports().await, [finished("racer", "news")]);
}

/// Like above, with a message sent around the moment a subagent finishes: it is
/// either read by the running subagent or wakes it up again.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_as_a_subagent_finishes_still_arrives() {
    race(|delay| async move {
        let start = Arc::new(Barrier::new(2));
        let setup = Setup::new(move |request| {
            let start = Arc::clone(&start);
            Box::pin(async move {
                match (request.system(), request.round()) {
                    (MAIN, 0) => call(&[spawn("busy")]),
                    (MAIN, 1) => {
                        start.wait().await;
                        pause(delay).await;
                        call(&[message("busy", "one more thing")])
                    }
                    (MAIN, _) => say("ok"),
                    (_, 0) => {
                        start.wait().await;
                        say("did one")
                    }
                    _ if request.text().contains("one more thing") => say("did both"),
                    _ => say("was not told"),
                }
            })
        });

        setup.run("go").await;

        let reports = setup.reports().await;
        let texts: Vec<_> = reports.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts.join("\n\n"), "did one\n\ndid both", "delay {delay}");
    })
    .await;
}

#[tokio::test]
async fn two_quick_messages_both_reach_a_working_subagent() {
    let (started, both_sent) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let setup = Setup::new(move |request| {
        let (started, both_sent) = (Arc::clone(&started), Arc::clone(&both_sent));
        Box::pin(async move {
            match (request.system(), request.round()) {
                (MAIN, 0) => call(&[spawn("worker")]),
                (MAIN, 1) => {
                    started.notified().await;
                    call(&[
                        message("worker", "first message"),
                        message("worker", "second message"),
                    ])
                }
                (MAIN, 2) => {
                    both_sent.notify_one();
                    say("sent")
                }
                (MAIN, _) => say("ok"),
                (_, 0) => {
                    started.notify_one();
                    both_sent.notified().await;
                    say("first answer")
                }
                _ => say("second answer"),
            }
        })
    });

    setup.run("go").await;

    let requests = setup.requests_of("You are worker.");
    let last = requests.last().unwrap().text();
    assert!(last.contains("first message\n\nsecond message"), "{last}");
    // One report with everything it wrote: the messages came while it worked.
    assert_eq!(
        setup.reports().await,
        [finished("worker", "first answer\n\nsecond answer")]
    );
}

#[tokio::test]
async fn a_finished_subagent_takes_more_work_with_its_history() {
    let setup = Setup::new(|request| {
        Box::pin(async move {
            if request.system() != MAIN {
                return say(match request.round() {
                    0 => "the bug is in a.rs",
                    _ => "fixed it",
                });
            }
            let text = request.text();
            match request.round() {
                0 => call(&[spawn("fixer")]),
                _ if text.contains("fixed it") => say("thanks"),
                _ if text.contains("in a.rs") && !text.contains("again") => {
                    call(&[message("fixer", "Now fix it.")])
                }
                _ => say("waiting"),
            }
        })
    });

    assert_eq!(setup.run("go").await, "thanks");

    let requests = setup.requests_of("You are fixer.");
    let texts: Vec<_> = requests[1]
        .messages
        .iter()
        .map(|m| m.content.clone().unwrap_or_default())
        .collect();
    assert_eq!(
        texts,
        [
            "You are fixer.",
            "Do the work of fixer.",
            "the bug is in a.rs",
            "Now fix it."
        ]
    );
}

/// In the next prompt too, not only while the first is running.
#[tokio::test]
async fn a_subagent_can_be_messaged_in_a_later_prompt() {
    let setup = Setup::new(|request| {
        Box::pin(async move {
            if request.system() != MAIN {
                return say(format!("answer {}", request.round()));
            }
            let text = request.text();
            if text.contains("second prompt") && !text.contains("is working again") {
                return call(&[message("helper", "again")]);
            }
            match request.round() {
                0 => call(&[spawn("helper")]),
                _ => say("ok"),
            }
        })
    });

    setup.run("first prompt").await;
    setup.run("second prompt").await;

    let texts: Vec<_> = setup.reports().await.into_iter().map(|r| r.text).collect();
    assert_eq!(texts, ["answer 0", "answer 1"]);
}

// ---------------------------------------------------------------------------
// The user stays in charge
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_user_can_talk_to_the_main_agent_while_it_waits() {
    let release = Arc::new(Notify::new());
    let setup = {
        let release = Arc::clone(&release);
        Setup::new(move |request| {
            let release = Arc::clone(&release);
            Box::pin(async move {
                if request.system() != MAIN {
                    release.notified().await;
                    return say("report");
                }
                match request.round() {
                    0 => call(&[spawn("slow")]),
                    _ if request.text().contains("how is it going") => say("still working on it"),
                    _ => say("waiting"),
                }
            })
        })
    };

    let mut stream = setup.ask("go");
    wait_for(&mut stream, is_waiting).await;
    setup.main.steer("how is it going?".into(), Vec::new());

    // Answered while the subagent is still at work.
    wait_for(
        &mut stream,
        |e| matches!(e, AgentEvent::TextDelta(text) if text == "still working on it"),
    )
    .await;
    assert_eq!(setup.main.running_subagents().len(), 1);
    release.notify_one();
    tokio::time::timeout(PATIENCE, stream.into_response())
        .await
        .unwrap()
        .unwrap();
}

/// A message the user takes back must not send the model an empty turn.
#[tokio::test]
async fn a_message_taken_back_while_waiting_is_not_answered() {
    let release = Arc::new(Notify::new());
    let setup = {
        let release = Arc::clone(&release);
        Setup::new(move |request| {
            let release = Arc::clone(&release);
            Box::pin(async move {
                match (request.system(), request.round()) {
                    (MAIN, 0) => call(&[spawn("slow")]),
                    (MAIN, _) => say("ok"),
                    _ => {
                        release.notified().await;
                        say("report")
                    }
                }
            })
        })
    };

    let mut stream = setup.ask("go");
    wait_for(&mut stream, is_waiting).await;
    for _ in 0..50 {
        setup.main.steer("never mind".into(), Vec::new());
        setup.main.take_pending_steer();
        tokio::task::yield_now().await;
    }
    release.notify_one();
    tokio::time::timeout(PATIENCE, stream.into_response())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(setup.requests_of(MAIN).len(), 3);
}

/// One subagent waits for its model, one runs a tool and one waits for a
/// permission. None of them may be left behind.
#[tokio::test]
async fn cancelling_the_main_agent_stops_every_subagent() {
    struct NeverAnswers;

    #[async_trait]
    impl ToolPermissionManager for NeverAnswers {
        async fn authorize(&self, request: ToolAuthorization<'_>) -> Permission {
            if request.subagent == Some("asker") {
                std::future::pending::<()>().await;
            }
            Permission::Allowed
        }
    }

    let stuck = tool("stuck", |_| Box::pin(std::future::pending()));
    let setup = Setup::with(
        |request| {
            Box::pin(async move {
                match (request.system(), request.round()) {
                    (MAIN, 0) => call(&["thinker", "runner", "asker"].map(spawn)),
                    (MAIN, _) if request.text().contains("second prompt") => say("still fine"),
                    (MAIN, _) => say("waiting"),
                    ("You are thinker.", _) => std::future::pending().await,
                    _ => say_and_call("on it", &[("stuck", json!({}))]),
                }
            })
        },
        |builder| {
            builder
                .with_tools([stuck])
                .permission_manager(Arc::new(NeverAnswers))
        },
    );

    let mut stream = setup.ask("go");
    wait_for(&mut stream, is_waiting).await;
    let steps = || {
        let running = setup.main.running_subagents();
        running.iter().filter(|s| s.step.is_some()).count()
    };
    eventually(|| steps() == 2).await;
    drop(stream);

    eventually(|| setup.main.running_subagents().is_empty()).await;

    // The next prompt works, and the main agent learns what became of them.
    assert_eq!(setup.run("second prompt").await, "still fine");
    let mut reports = setup.reports().await;
    reports.sort_by(|a, b| a.name.cmp(&b.name));
    let stopped = |name: &str, text: &str| SubagentReport {
        name: name.into(),
        outcome: SubagentOutcome::Stopped,
        text: text.into(),
    };
    assert_eq!(
        reports,
        [
            stopped("asker", "on it"),
            stopped("runner", "on it"),
            stopped("thinker", "")
        ]
    );
}

#[tokio::test]
async fn one_subagent_can_be_stopped_and_messaged_again() {
    // From then on the subagent reads no more messages.
    let is_stuck = Arc::new(Notify::new());
    let stuck = {
        let is_stuck = Arc::clone(&is_stuck);
        tool("stuck", move |_| {
            is_stuck.notify_one();
            Box::pin(std::future::pending())
        })
    };
    let setup = Setup::with(
        move |request| {
            let is_stuck = Arc::clone(&is_stuck);
            Box::pin(async move {
                match (request.system(), request.round()) {
                    (MAIN, 0) => call(&[spawn("other"), spawn("stray")]),
                    (MAIN, 1) => {
                        is_stuck.notified().await;
                        call(&[message("stray", "dropped with the stop"), stop("stray")])
                    }
                    (MAIN, 2) => call(&[message("stray", "do this instead")]),
                    (MAIN, _) => say("ok"),
                    ("You are stray.", _) if request.text().contains("instead") => say("better"),
                    ("You are stray.", _) => say_and_call("wandering", &[("stuck", json!({}))]),
                    _ => say("unharmed"),
                }
            })
        },
        |builder| builder.with_tools([stuck]),
    );

    setup.run("go").await;

    let reports = setup.reports().await;
    assert!(
        reports.contains(&finished("other", "unharmed")),
        "{reports:?}"
    );
    assert!(
        reports.contains(&finished("stray", "better")),
        "{reports:?}"
    );
    let was_stopped = |r: &&SubagentReport| r.outcome == SubagentOutcome::Stopped;
    assert_eq!(reports.iter().filter(was_stopped).count(), 1);
    // Every call has a result, or the API would refuse the conversation.
    let requests = setup.requests_of("You are stray.");
    let last = requests.last().unwrap();
    assert!(!last.text().contains("dropped with the stop"));
    let calls: usize = last
        .messages
        .iter()
        .map(|m| m.tool_calls.as_ref().map_or(0, Vec::len))
        .sum();
    let results = last.messages.iter().filter(|m| m.role == llm::Role::Tool);
    assert_eq!(calls, results.count());
}

#[tokio::test]
async fn a_new_session_leaves_the_subagents_behind() {
    let setup = Setup::new(|request| {
        Box::pin(async move {
            let text = request.text();
            match request.system() {
                MAIN if text.contains("Started") || text.contains("no subagent") => say("ok"),
                MAIN if text.contains("old") => call(&[spawn("helper")]),
                MAIN => call(&[message("helper", "hello?")]),
                _ => say("done"),
            }
        })
    });

    setup.run("old conversation").await;
    setup.main.reset_session().await.unwrap();
    setup.run("new conversation").await;

    let results = setup.tool_results().await;
    assert!(
        results[0].contains("there is no subagent \"helper\""),
        "{results:?}"
    );
}

// ---------------------------------------------------------------------------
// When things go wrong
// ---------------------------------------------------------------------------

#[tokio::test]
async fn failures_of_one_subagent_leave_the_others_alone() {
    let bomb = tool("bomb", |_| panic!("this panic is part of a test"));
    let setup = Setup::with(
        |request| {
            Box::pin(async move {
                match (request.system(), request.round()) {
                    (MAIN, 0) => call(&["crashes", "loses", "works"].map(spawn)),
                    (MAIN, _) => say("ok"),
                    ("You are crashes.", _) => say_and_call("boom next", &[("bomb", json!({}))]),
                    ("You are loses.", _) => Err(LlmError::Http {
                        status: 500,
                        body: "the server fell over".into(),
                    }),
                    _ => say("fine"),
                }
            })
        },
        |builder| builder.with_tools([bomb]),
    );

    assert_eq!(setup.run("go").await, "ok");

    let reports = setup.reports().await;
    let report = |name: &str| reports.iter().find(|r| r.name == name).unwrap();
    assert_eq!(report("works"), &finished("works", "fine"));
    assert!(matches!(
        &report("crashes").outcome,
        SubagentOutcome::Failed(_)
    ));
    assert_eq!(report("crashes").text, "boom next");
    assert!(matches!(
        &report("loses").outcome,
        SubagentOutcome::Failed(error) if error.contains("the server fell over")
    ));
}

#[tokio::test]
async fn a_failure_of_the_main_agent_stops_the_subagents() {
    let setup = Setup::new(|request| {
        Box::pin(async move {
            match (request.system(), request.round()) {
                (MAIN, 0) => call(&[spawn("helper")]),
                (MAIN, _) if request.text().contains("again") => say("back"),
                (MAIN, _) => Err(LlmError::InvalidResponse("no luck".into())),
                _ => std::future::pending().await,
            }
        })
    });

    let failed = setup.ask("go").into_response();
    assert!(
        tokio::time::timeout(PATIENCE, failed)
            .await
            .unwrap()
            .is_err()
    );
    assert!(setup.main.running_subagents().is_empty());
    assert_eq!(setup.run("again").await, "back");
}

/// Small models make up tools. That must neither end the work nor leave a call
/// without a result.
#[tokio::test]
async fn an_unknown_tool_is_reported_to_the_subagent() {
    let setup = Setup::new(|request| {
        Box::pin(async move {
            match (request.system(), request.round()) {
                (MAIN, 0) => call(&[spawn("dreamer")]),
                (MAIN, _) => say("ok"),
                (_, 0) => call(&[("grep_everything", json!({}))]),
                _ if request.text().contains("tool not found: grep_everything") => {
                    say("found another way")
                }
                _ => say("was not told"),
            }
        })
    });

    setup.run("go").await;

    assert_eq!(
        setup.reports().await,
        [finished("dreamer", "found another way")]
    );
}

#[tokio::test]
async fn bad_requests_are_explained() {
    let setup = Setup::new(|request| {
        Box::pin(async move {
            match (request.system(), request.round()) {
                (MAIN, 0) => call(&[
                    spawn("same"),
                    spawn("same"),
                    spawn("not a name"),
                    message("nobody", "hi"),
                    stop("nobody"),
                    (
                        "spawn_agent",
                        json!({"name": "x", "system_prompt": " ", "task": "t"}),
                    ),
                    ("message_agent", json!({"name": "same"})),
                ]),
                (MAIN, _) => say("ok"),
                _ => say("done"),
            }
        })
    });

    setup.run("go").await;

    let results = setup.tool_results().await;
    let expected = [
        "Started \"same\"",
        "there already is a subagent \"same\"",
        "1 to 40 letters",
        "no subagent \"nobody\"; you have: same",
        "no subagent \"nobody\"; you have: same",
        "system_prompt must not be empty",
        "missing or invalid string argument: message",
    ];
    for (result, expected) in results.iter().zip(expected) {
        assert!(result.contains(expected), "{result:?} lacks {expected:?}");
    }
}

// ---------------------------------------------------------------------------
// Permissions, modes, cost and saved conversations
// ---------------------------------------------------------------------------

#[tokio::test]
async fn permission_requests_say_who_is_asking() {
    #[derive(Default)]
    struct Recorder(Mutex<Vec<(Option<String>, String)>>);

    #[async_trait]
    impl ToolPermissionManager for Recorder {
        async fn authorize(&self, request: ToolAuthorization<'_>) -> Permission {
            let asked = (
                request.subagent.map(str::to_owned),
                request.call.name.clone(),
            );
            self.0.lock().unwrap().push(asked);
            Permission::Denied
        }
    }

    let recorder = Arc::new(Recorder::default());
    let setup = Setup::with(
        |request| {
            Box::pin(async move {
                match (request.system(), request.round()) {
                    (_, 0) => call(&[("touch", json!({}))]),
                    _ => say("denied"),
                }
            })
        },
        |builder| {
            builder
                .with_tools([ok_tool("touch")])
                .permission_manager(recorder.clone())
        },
    );
    // Asked for directly: the recorder would deny the spawn as well.
    setup.run("go").await;
    let subagents = setup.main.subagents.clone().unwrap();
    subagents
        .start(NewSubagent {
            name: "helper".into(),
            system_prompt: "You help.".into(),
            task: "touch it".into(),
            model: None,
        })
        .unwrap();
    tokio::time::timeout(PATIENCE, subagents.reported())
        .await
        .unwrap();

    assert_eq!(
        *recorder.0.lock().unwrap(),
        [
            (None, "touch".to_owned()),
            (Some("helper".to_owned()), "touch".to_owned())
        ]
    );
}

#[tokio::test]
async fn plan_mode_holds_for_subagents() {
    let writes = Arc::new(AtomicUsize::new(0));
    let write = {
        let writes = Arc::clone(&writes);
        tool("write", move |_| {
            writes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(ToolOutput::Text("written".into())) })
        })
    };
    let setup = Setup::with(
        |request| {
            Box::pin(async move {
                let text = request.text();
                match (request.system(), request.round()) {
                    (MAIN, 0) => call(&[spawn("writer")]),
                    (MAIN, _) if text.contains("now for real") && !text.contains("again") => {
                        call(&[message("writer", "try it now")])
                    }
                    (MAIN, _) => say("ok"),
                    (_, 0 | 2) => call(&[("write", json!({}))]),
                    _ => say("tried"),
                }
            })
        },
        |builder| builder.with_tools([write]),
    );

    setup.main.set_mode(Mode::Plan);
    setup.run("go").await;

    assert_eq!(writes.load(Ordering::SeqCst), 0);
    let requests = setup.requests_of("You are writer.");
    assert!(requests[0].text().contains("read-only for now"));
    assert!(!requests[0].text().contains("Plan mode is on"));
    assert!(requests[1].text().contains("\"write\" is not available"));

    // The mode of the moment counts, not the one it was started in.
    setup.main.set_mode(Mode::Normal);
    setup.run("now for real").await;
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn the_cost_of_subagents_joins_the_total_but_their_tokens_do_not() {
    fn with_usage(reply: Reply, tokens: u64, cost: f64) -> Reply {
        let mut events = reply?;
        let usage = Usage {
            input_tokens: tokens,
            cost: Some(cost),
            ..Usage::default()
        };
        events.insert(0, LlmEvent::Usage { usage });
        Ok(events)
    }
    let setup = Setup::new(|request| {
        Box::pin(async move {
            let text = request.text();
            match (request.system(), request.round()) {
                (MAIN, 0) => with_usage(call(&[spawn("a"), spawn("b")]), 10, 0.001),
                (MAIN, _) if text.contains("more") && !text.contains("again") => {
                    call(&[message("a", "once more")])
                }
                (MAIN, _) => say("ok"),
                _ => with_usage(say("done"), 9000, 0.25),
            }
        })
    });

    setup.run("go").await;
    let usage = setup.main.usage().await;
    assert!((usage.cost.unwrap() - 0.501).abs() < 1e-9, "{usage:?}");
    assert_eq!(usage.input_tokens, 10);

    // A second task adds only its own cost.
    setup.run("more").await;
    let usage = setup.main.usage().await;
    assert!((usage.cost.unwrap() - 0.751).abs() < 1e-9, "{usage:?}");
}

#[tokio::test]
async fn conversations_are_saved_apart_and_reports_survive_a_restart() {
    let setup = Setup::new(|request| {
        Box::pin(async move {
            match (request.system(), request.round()) {
                (MAIN, 0) => call(&[spawn("scribe")]),
                (MAIN, _) => say("ok"),
                _ => say("written down"),
            }
        })
    });
    setup.run("go").await;

    let here = std::env::current_dir().unwrap();
    let main: Session = SessionManager::new(setup.directory.join("sessions"))
        .latest_session(&here)
        .await
        .unwrap()
        .unwrap();
    let subagent: Session = SessionManager::new(setup.directory.join("subagents"))
        .latest_session(&here)
        .await
        .unwrap()
        .unwrap();

    // `--continue` looks for the latest session and must find the main one.
    assert_eq!(Some(main.id.clone()), setup.main.session_id().await);
    assert_eq!(main.messages, setup.main.messages().await);
    assert!(
        main.messages
            .contains(&AgentMessage::SubagentReport(finished(
                "scribe",
                "written down"
            )))
    );
    assert_eq!(subagent.name.as_deref(), Some("scribe"));
    assert_eq!(subagent.parent, Some(main.id));
    assert_eq!(subagent.messages.len(), 2);
}

#[test]
fn a_report_keeps_its_form_on_disk() {
    let line = r#"{"type":"message","message":{"kind":"subagent_report","report":{"name":"a","outcome":{"failed":"HTTP 500"},"text":"so far"}},"timestamp_ms":1}"#;
    let record = SessionRecord::parse(line).unwrap();
    let report = SubagentReport {
        name: "a".into(),
        outcome: SubagentOutcome::Failed("HTTP 500".into()),
        text: "so far".into(),
    };
    assert_eq!(
        record,
        SessionRecord::Message {
            message: AgentMessage::SubagentReport(report),
            timestamp_ms: 1,
        }
    );
    assert_eq!(serde_json::to_string(&record).unwrap(), line);
}

#[test]
fn the_tools_leave_the_title_field_to_the_agent() {
    for name in ["spawn_agent", "message_agent", "stop_agent"] {
        assert!(is_subagent_tool(name));
    }
    assert!(!is_subagent_tool("bash"));
}
