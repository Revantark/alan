//! Which models subagents may use: a few good and mostly cheap ones per
//! provider, plus what the user added with `/subagents add`.

use super::settings::{Settings, SettingsStore};
use agent::{SubagentCatalog, SubagentModel};
use async_trait::async_trait;
use providers::{Model, ModelOptions, ProviderId, ProviderRegistry, bind_model};
use std::sync::Arc;

/// A model offered without the user adding it. The note tells the main agent
/// what to use it for.
struct Preset {
    id: &'static str,
    note: &'static str,
}

const fn preset(id: &'static str, note: &'static str) -> Preset {
    Preset { id, note }
}

const OPENROUTER: &[Preset] = &[
    preset(
        "~deepseek/deepseek-flash-latest",
        "very cheap; searching, reading and routine edits",
    ),
    preset(
        "tencent/hy4.1-flash",
        "very cheap; searching, reading and routine edits, also from images",
    ),
    preset(
        "~z-ai/glm-flash-latest",
        "cheap; small, well-described coding tasks",
    ),
    preset("mistralai/mistral-5-flash", "cheap; everyday coding"),
    preset("tencent/hy4", "mid-priced; everyday coding and longer work"),
    preset("minimax/minimax-m4", "strong; demanding coding"),
    preset(
        "~z-ai/glm-latest",
        "strong and the most expensive of these; hard problems",
    ),
];

const CHATGPT: &[Preset] = &[
    preset(
        "gpt-6-luna",
        "the lightest and fastest; searching, reading and simple edits",
    ),
    preset("gpt-6.1-terra", "everyday coding"),
    preset("gpt-6.2-sol", "strong; demanding coding"),
    preset(
        "gpt-6.3-astra",
        "the strongest, and uses up the most of the user's plan; the hardest problems",
    ),
];

fn presets(provider: &ProviderId) -> &'static [Preset] {
    match provider.0.as_str() {
        "openrouter" => OPENROUTER,
        "chatgpt" => CHATGPT,
        _ => &[],
    }
}

/// Whether subagents can use `model` without the user adding it.
pub fn is_preset(provider: &ProviderId, model: &str) -> bool {
    presets(provider).iter().any(|preset| preset.id == model)
}

/// The ids subagents may use at `provider`, with their notes.
fn offered(provider: &ProviderId, settings: &Settings) -> Vec<(String, &'static str)> {
    let presets = presets(provider)
        .iter()
        .map(|preset| (preset.id.to_owned(), preset.note));
    let added = settings
        .added_subagent_models(provider)
        .iter()
        .filter(|id| !is_preset(provider, id))
        .map(|id| (id.clone(), "added by the user"));
    presets.chain(added).collect()
}

/// Markdown for `/subagents`.
pub fn describe_offer(provider: &ProviderId, settings: &Settings) -> String {
    let mut text = format!(
        "**Subagent models for {provider}**\n\n- the model of the main agent, when it names no other"
    );
    for (id, note) in offered(provider, settings) {
        text.push_str(&format!("\n- `{id}` — {note}"));
    }
    text.push_str("\n\n`/subagents add` offers one more, `/subagents remove` takes it back.");
    text
}

/// Offers the presets and the user's own models to the main agent. Settings are
/// read for every run, so a change applies from the next prompt on.
pub struct SubagentModels {
    providers: Arc<ProviderRegistry>,
    settings: SettingsStore,
}

impl SubagentModels {
    pub fn new(providers: Arc<ProviderRegistry>, settings: SettingsStore) -> Self {
        Self {
            providers,
            settings,
        }
    }
}

#[async_trait]
impl SubagentCatalog for SubagentModels {
    async fn models(&self, main: &Model) -> Vec<SubagentModel> {
        let provider_id = &main.info().provider;
        let Some(provider) = self.providers.get(provider_id) else {
            return Vec::new();
        };
        let settings = match self.settings.load().await {
            Ok(settings) => settings.unwrap_or_default(),
            Err(error) => {
                tracing::warn!(%error, "cannot read settings; subagents get the preset models only");
                Settings::default()
            }
        };

        let mut models = Vec::new();
        for (id, note) in offered(provider_id, &settings) {
            let options = ModelOptions {
                reasoning_effort: main.reasoning_effort(),
                extensions: settings.extensions(&id),
            };
            match bind_model(provider.as_ref(), &id, options) {
                Ok(model) => models.push(SubagentModel {
                    model,
                    note: note.to_owned(),
                }),
                Err(error) => tracing::warn!(%error, %id, "subagents cannot use this model"),
            }
        }
        models
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::custom_providers::tests::provider;
    use std::path::PathBuf;

    fn openrouter() -> ProviderId {
        ProviderId::new("openrouter")
    }

    fn settings_file(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "alan-subagents-{}-{label}.json",
            std::process::id()
        ))
    }

    fn main_model(registry: &ProviderRegistry, provider: &str) -> Model {
        let provider = registry.get(&ProviderId::new(provider)).unwrap();
        let options = ModelOptions {
            reasoning_effort: llm::ReasoningEffort::High,
            ..ModelOptions::default()
        };
        bind_model(provider.as_ref(), "main", options).unwrap()
    }

    fn ids(models: &[SubagentModel]) -> Vec<&str> {
        models.iter().map(|m| m.model.info().id.as_str()).collect()
    }

    #[tokio::test]
    async fn the_main_agents_provider_decides_what_is_offered() {
        let registry = Arc::new(ProviderRegistry::new([]));
        for id in ["openrouter", "chatgpt", "own"] {
            registry.insert(provider(id, &[]));
        }
        let catalog = SubagentModels::new(
            Arc::clone(&registry),
            SettingsStore::new(settings_file("none")),
        );

        let openrouter = catalog.models(&main_model(&registry, "openrouter")).await;
        let chatgpt = catalog.models(&main_model(&registry, "chatgpt")).await;
        let own = catalog.models(&main_model(&registry, "own")).await;

        assert_eq!(
            ids(&openrouter),
            [
                "~deepseek/deepseek-flash-latest",
                "tencent/hy4.1-flash",
                "~z-ai/glm-flash-latest",
                "mistralai/mistral-5-flash",
                "tencent/hy4",
                "minimax/minimax-m4",
                "~z-ai/glm-latest",
            ]
        );
        assert_eq!(
            ids(&chatgpt),
            [
                "gpt-6-luna",
                "gpt-6.1-terra",
                "gpt-6.2-sol",
                "gpt-6.3-astra"
            ]
        );
        assert!(own.is_empty());
        for offered in openrouter.iter().chain(&chatgpt) {
            assert!(!offered.note.is_empty());
            assert_eq!(offered.model.reasoning_effort(), llm::ReasoningEffort::High);
        }
    }

    #[tokio::test]
    async fn added_models_are_offered_from_the_next_run_on() {
        let path = settings_file("added");
        let registry = Arc::new(ProviderRegistry::new([]));
        registry.insert(provider("own", &["m1", "m2"]));
        let catalog = SubagentModels::new(Arc::clone(&registry), SettingsStore::new(&path));
        let main = main_model(&registry, "own");
        assert!(catalog.models(&main).await.is_empty());

        let store = SettingsStore::new(&path);
        let change = |add: bool| {
            store.update(move |mut settings| {
                let own = ProviderId::new("own");
                if add {
                    settings.add_subagent_model(&own, "m2");
                } else {
                    settings.remove_subagent_model(&own, "m2");
                }
                settings
            })
        };
        change(true).await.unwrap();
        assert_eq!(ids(&catalog.models(&main).await), ["m2"]);
        change(false).await.unwrap();
        assert!(catalog.models(&main).await.is_empty());

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}.lock", path.display()));
    }

    #[test]
    fn the_list_shows_presets_and_additions_once() {
        let mut settings = Settings::default();
        settings.add_subagent_model(&openrouter(), "vendor/mine");
        settings.add_subagent_model(&openrouter(), "tencent/hy4");
        settings.add_subagent_model(&ProviderId::new("own"), "elsewhere");

        let text = describe_offer(&openrouter(), &settings);

        assert!(
            text.contains("- `vendor/mine` — added by the user"),
            "{text}"
        );
        assert_eq!(text.matches("`tencent/hy4`").count(), 1, "{text}");
        assert!(!text.contains("elsewhere"), "{text}");
    }
}
