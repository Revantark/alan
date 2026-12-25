//! `/subagents`: list the models subagents may use, and add or remove your own.

use super::{ChatView, settings_store, to_task};
use crate::core::SlashCommand;
use crate::core::settings::{self, Settings};
use crate::core::subagents::{describe_offer, is_preset};
use crate::root::AlanAction;
use crate::views::components::{SearchListEvent, SearchListOverlay};
use alan_tui::TaskError;
use alan_tui::context::Context;
use providers::{ProviderId, ProviderRegistry};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Add,
    Remove,
}

/// `/subagents`, `/subagents add` and `/subagents remove`, for the provider of
/// the current model.
pub(super) fn handle_subagents_command(
    view: &mut ChatView,
    text: &str,
    cx: &mut Context<'_, ChatView, AlanAction>,
) {
    let args = SlashCommand::parse_with_args(text).map_or("", |(_, args)| args);
    match args {
        "" => list_models(view, cx),
        "add" => open_picker(view, cx, Change::Add),
        "remove" => open_picker(view, cx, Change::Remove),
        _ => view
            .controller
            .push_info("usage: /subagents [add|remove]".to_owned()),
    }
}

fn list_models(view: &mut ChatView, cx: &mut Context<'_, ChatView, AlanAction>) {
    let agent = view.controller.agent();
    cx.spawn(
        async move {
            let settings = settings::get_settings().await.map_err(to_task)?;
            Ok(describe_offer(&agent.info().await.provider, &settings))
        },
        |result, view, cx| {
            view.controller.push_info(match result {
                Ok(text) => text,
                Err(error) => format!("unable to read the settings: {error}"),
            });
            cx.notify();
        },
    );
}

fn open_picker(view: &mut ChatView, cx: &mut Context<'_, ChatView, AlanAction>, change: Change) {
    let agent = view.controller.agent();
    let providers = Arc::clone(&view.providers);
    cx.spawn(
        async move {
            let provider = agent.info().await.provider;
            let settings = settings::get_settings().await.map_err(to_task)?;
            let models = match change {
                Change::Add => addable_models(&providers, &provider, &settings).await,
                Change::Remove => settings.added_subagent_models(&provider).to_vec(),
            };
            Ok::<_, TaskError>((provider, models))
        },
        move |result, view, cx| match result {
            Ok((provider, models)) => show_picker(cx, change, provider, models),
            Err(error) => {
                view.controller
                    .push_info(format!("unable to read the settings: {error}"));
                cx.notify();
            }
        },
    );
}

/// What the provider has and subagents cannot use yet.
async fn addable_models(
    providers: &ProviderRegistry,
    id: &ProviderId,
    settings: &Settings,
) -> Vec<String> {
    let Some(provider) = providers.get(id) else {
        return Vec::new();
    };
    if provider.models().is_empty()
        && let Err(error) = provider.fetch_models().await
    {
        tracing::warn!(%error, provider = %id, "failed to fetch models");
    }
    let added = settings.added_subagent_models(id);
    let models = provider.models().into_iter().map(|model| model.id);
    models
        .filter(|model| !is_preset(id, model) && !added.contains(model))
        .collect()
}

fn show_picker(
    cx: &mut Context<'_, ChatView, AlanAction>,
    change: Change,
    provider: ProviderId,
    models: Vec<String>,
) {
    let (title, when_empty) = match change {
        Change::Add => ("Add Subagent Model", "No models to add"),
        Change::Remove => ("Remove Subagent Model", "You have not added any models"),
    };
    let mut picker = SearchListOverlay::new(title, models.clone());
    if models.is_empty() {
        picker.set_empty_message(when_empty);
    }
    let picker = cx.open_overlay(picker);
    cx.subscribe_once::<SearchListEvent, SearchListOverlay, _>(
        picker,
        move |event, _view, _picker, cx| {
            if let SearchListEvent::Chosen(index) = *event
                && let Some(model) = models.get(index)
            {
                save_change(cx, change, provider.clone(), model.clone());
            }
        },
    );
}

fn save_change(
    cx: &mut Context<'_, ChatView, AlanAction>,
    change: Change,
    provider: ProviderId,
    model: String,
) {
    cx.spawn(
        async move {
            let id = model.clone();
            settings_store()?
                .update(move |mut settings| {
                    match change {
                        Change::Add => settings.add_subagent_model(&provider, &id),
                        Change::Remove => settings.remove_subagent_model(&provider, &id),
                    }
                    settings
                })
                .await
                .map_err(to_task)?;
            Ok(model)
        },
        move |result, view, cx| {
            view.controller.push_info(match (result, change) {
                (Ok(model), Change::Add) => {
                    format!("Subagents can use {model} from your next prompt on.")
                }
                (Ok(model), Change::Remove) => {
                    format!("Subagents can no longer use {model} from your next prompt on.")
                }
                (Err(error), _) => format!("failed to save the change: {error}"),
            });
            cx.notify();
        },
    );
}
