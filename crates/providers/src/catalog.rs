use std::fmt::Display;

use llm::ReasoningEffort;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderId(pub String);

impl ProviderId {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }
}

impl Display for ProviderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ApiId {
    ChatCompletions,
    AnthropicMessages,
    OpenAiResponses,
    Custom(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelCapabilities {
    pub streaming: bool,
    pub tools: bool,
    pub vision: bool,
    #[serde(default)]
    pub reasoning: Option<ReasoningEffort>,
}

/// The reasoning levels a model accepts, as its provider's catalog lists them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningSupport {
    /// Empty when the catalog lists no levels: any may be sent.
    pub efforts: Vec<ReasoningEffort>,
    /// The model always reasons, and rejects a request not to.
    pub mandatory: bool,
}

impl ReasoningSupport {
    /// The level to send when `wanted` is chosen: that level if the model
    /// accepts it, or else the nearest, the higher of two equally near.
    /// `None` means sending no level, which leaves the model on its default.
    pub fn resolve(&self, wanted: ReasoningEffort) -> Option<ReasoningEffort> {
        if wanted == ReasoningEffort::None && !self.mandatory {
            return Some(wanted);
        }
        let distance = |level: ReasoningEffort| (level as u8).abs_diff(wanted as u8);
        self.efforts
            .iter()
            .copied()
            // Turning reasoning off is not a nearby level, it is the opposite.
            .filter(|level| *level != ReasoningEffort::None)
            .min_by_key(|level| (distance(*level), std::cmp::Reverse(*level as u8)))
            .or((wanted != ReasoningEffort::None).then_some(wanted))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelPricing {
    pub input_cost_per_token: f64,
    pub output_cost_per_token: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelInfo {
    pub provider: ProviderId,
    pub id: String,
    pub name: String,
    pub pricing: Option<ModelPricing>,
    pub context_length: Option<u64>,
    /// `None` when the catalog says nothing about reasoning.
    #[serde(default)]
    pub reasoning: Option<ReasoningSupport>,
}

impl ModelInfo {
    pub fn new(model_id: &str, provider_id: ProviderId) -> Self {
        ModelInfo {
            provider: provider_id,
            id: model_id.into(),
            name: model_id.into(),
            pricing: Some(crate::ModelPricing::default()),
            context_length: None,
            reasoning: None,
        }
    }
}
