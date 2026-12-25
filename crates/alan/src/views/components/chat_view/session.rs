//! Session lifecycle commands: `/new`, `/fork`, `/effort`, `/rename`,
//! `/summarize-new`, and the steering flow.

use super::{ChatView, models};
use crate::core::effort::effort_message;
use crate::root::AlanAction;
use crate::views::components::{SearchListEvent, SearchListOverlay, derive_checkpoints};
use alan_tui::context::Context;
use std::sync::Arc;

/// `/new`: reset to a fresh, empty session.
pub(crate) fn start_new_session(view: &mut ChatView, cx: &mut Context<'_, ChatView, AlanAction>) {
    if view.controller.is_busy() {
        return;
    }
    let agent = view.controller.agent();
    cx.spawn(
        async move {
            agent
                .reset_session()
                .await
                .map_err(|error| alan_tui::TaskError(Box::new(error)))
        },
        move |result, view, cx| match result {
            Ok(()) => {
                view.controller.clear_transcript();
                view.controller.push_info("Started a new session.");
                cx.notify();
            }
            Err(error) => view
                .controller
                .push_info(format!("failed to start new session: {error}")),
        },
    );
}

/// `/fork`: open the fork overlay.
pub(crate) fn request_fork(
    view: &mut ChatView,
    text: &str,
    cx: &mut Context<'_, ChatView, AlanAction>,
) {
    if view.controller.is_busy() {
        view.controller
            .push_info("cannot fork while a response is streaming".to_owned());
        return;
    }
    if let Some((_, args)) = crate::core::SlashCommand::parse_with_args(text)
        && !args.trim().is_empty()
    {
        view.controller.push_info("usage: /fork".to_owned());
        return;
    }
    open_fork_overlay(view, cx);
}

/// `/fork-command`: persist the whole conversation to a new session file and
/// print the command to open it in another terminal.
pub(crate) fn request_fork_command(
    view: &mut ChatView,
    text: &str,
    cx: &mut Context<'_, ChatView, AlanAction>,
) {
    if view.controller.is_busy() {
        view.controller
            .push_info("cannot fork while a response is streaming".to_owned());
        return;
    }
    if let Some((_, args)) = crate::core::SlashCommand::parse_with_args(text)
        && !args.trim().is_empty()
    {
        view.controller.push_info("usage: /fork-command".to_owned());
        return;
    }
    let agent = view.controller.agent();
    cx.spawn(
        async move {
            let forked = agent
                .fork_session_new()
                .await
                .map_err(|error| alan_tui::TaskError(Box::new(error)))?;
            Ok::<_, alan_tui::TaskError>(forked.id)
        },
        move |result, view, cx| match result {
            Ok(id) => {
                view.controller.push_info(format!(
                    "Forked the whole session into a new file. Open it in a new terminal:\n\nALAN_SESSION={id} alan"
                ));
                cx.notify();
            }
            Err(error) => {
                view.controller
                    .push_info(format!("failed to fork: {error}"));
                cx.notify();
            }
        },
    );
}

/// `/effort`: set the reasoning effort.
pub(crate) fn apply_effort(
    view: &mut ChatView,
    text: &str,
    cx: &mut Context<'_, ChatView, AlanAction>,
) {
    if view.controller.is_busy() {
        return;
    }
    let agent = view.controller.agent();

    let effort = match crate::core::SlashCommand::parse_with_args(text).map(|(_, args)| args) {
        Some(args) => match crate::core::SlashCommand::parse_effort(args) {
            Some(effort) => effort,
            None => {
                view.controller.push_info(
                    "usage: /effort <none|minimal|low|medium|high|xhigh|max>".to_owned(),
                );
                return;
            }
        },
        None => return,
    };

    let agent = agent.clone();
    let providers = Arc::clone(&view.providers);
    cx.spawn(
        async move {
            agent
                .set_reasoning_effort(effort)
                .await
                .map_err(|error| alan_tui::TaskError(Box::new(error)))?;

            super::persist_reasoning_effort(effort)
                .await
                .map_err(|error| alan_tui::TaskError(error.into()))?;

            let support = models::reasoning_support(&providers, &agent.info().await);
            Ok::<_, alan_tui::TaskError>(effort_message(effort, support.as_ref()))
        },
        move |result, view, cx| match result {
            Ok(msg) => {
                view.controller.set_reasoning_effort(effort);
                view.controller.push_info(msg);
                cx.notify();
            }
            Err(error) => {
                view.controller
                    .push_info(format!("failed to set reasoning effort: {error}"));
                cx.notify();
            }
        },
    );
}

/// `/rename`: rename the current session.
pub(crate) fn rename_session(
    view: &mut ChatView,
    cx: &mut Context<'_, ChatView, AlanAction>,
    text: &str,
) {
    let args = crate::core::SlashCommand::parse_with_args(text)
        .map(|(_, args)| args.trim().to_owned())
        .filter(|args| !args.is_empty());
    let name = match args {
        Some(name) => name,
        None => {
            view.controller
                .push_info("usage: /rename <name>".to_owned());
            return;
        }
    };
    let agent = view.controller.agent();
    cx.spawn(
        async move {
            agent
                .rename_session(&name)
                .await
                .map_err(|error| alan_tui::TaskError(Box::new(error)))?;

            Ok::<_, alan_tui::TaskError>(format!("Session renamed to {name}"))
        },
        move |result, view, cx| match result {
            Ok(msg) => {
                view.controller.push_info(msg);
                cx.notify();
            }
            Err(error) => {
                view.controller
                    .push_info(format!("failed to rename session: {error}"));
                cx.notify();
            }
        },
    );
}

/// `/summarize-new`: summarize the session into a new one.
pub(crate) fn start_summarize_new(
    view: &mut ChatView,
    cx: &mut Context<'_, ChatView, AlanAction>,
    text: &str,
) {
    if view.controller.is_busy() {
        return;
    }
    let agent = view.controller.agent();
    let focus = crate::core::SlashCommand::parse_with_args(text)
        .map(|(_, args)| args.trim().to_owned())
        .filter(|args| !args.is_empty());

    view.controller.set_loading(Some("summarizing".to_owned()));
    view.sync_status(cx);

    cx.spawn(
        async move {
            let summary = agent
                .summarize(focus.as_deref())
                .await
                .map_err(|error| alan_tui::TaskError(Box::new(error)))?;
            let seed = vec![agent::AgentMessage::user(format!(
                "Session handoff — continue from this state:\n\n{summary}"
            ))];
            agent
                .reset_session_with(seed)
                .await
                .map_err(|error| alan_tui::TaskError(Box::new(error)))?;
            Ok::<(), alan_tui::TaskError>(())
        },
        move |result, view, cx| {
            view.controller.set_loading(None);
            view.controller.clear_transcript();
            match result {
                Ok(()) => view.controller.push_info("Summarized into a new session."),
                Err(error) => view
                    .controller
                    .push_info(format!("failed to summarize session: {error}")),
            }
            view.sync_status(cx);
        },
    );
}

/// Open the `/fork` picker.
pub(crate) fn open_fork_overlay(view: &mut ChatView, cx: &mut Context<'_, ChatView, AlanAction>) {
    let agent = view.controller.agent();
    cx.spawn(
        async move {
            let messages = agent.messages().await;
            Ok::<_, alan_tui::TaskError>(derive_checkpoints(&messages))
        },
        move |result, _view, cx| {
            let mut end_indices = Vec::new();
            let mut labels = Vec::new();
            let empty_message = match result {
                Ok(checkpoints) if !checkpoints.is_empty() => {
                    for checkpoint in checkpoints {
                        end_indices.push(checkpoint.end_index);
                        labels.push(checkpoint.label);
                    }
                    None
                }

                Ok(_) => Some("No checkpoints to fork from".to_owned()),
                Err(error) => Some(format!("failed to load conversation: {error}")),
            };

            let mut picker = SearchListOverlay::new("Fork Session", labels);
            if let Some(message) = empty_message {
                picker.set_empty_message(message);
            }
            let popup = cx.open_overlay(picker);
            cx.subscribe_once::<SearchListEvent, SearchListOverlay, _>(
                popup,
                move |event, view, _picker, cx| {
                    let SearchListEvent::Chosen(index) = *event else {
                        return;
                    };
                    if let Some(&end_index) = end_indices.get(index) {
                        fork_from(view, end_index, cx);
                    }
                },
            );
        },
    );
}

/// Run the fork at `end_index` and apply the result to the view.
fn fork_from(view: &mut ChatView, end_index: usize, cx: &mut Context<'_, ChatView, AlanAction>) {
    let agent = view.controller.agent();
    cx.spawn(
        async move {
            agent
                .fork_session(end_index)
                .await
                .map_err(|error| alan_tui::TaskError(Box::new(error)))?;
            let messages = agent.messages().await;
            Ok::<_, alan_tui::TaskError>(messages)
        },
        move |result, view, cx| {
            match result {
                Ok(messages) => {
                    view.controller.apply_restored(
                        messages,
                        llm::Usage::default(),
                        view.controller.model_name(),
                        view.controller.max_context(),
                    );
                    view.controller.push_info("forked session".to_owned());
                    if let Some(editor) = view.editor {
                        let prompts = super::recall_prompts(view.controller.entries());
                        cx.update(editor, |e| e.seed_history(prompts));
                    }
                }
                Err(error) => {
                    view.controller
                        .push_info(format!("failed to fork: {error}"));
                }
            }
            cx.notify();
        },
    );
}
