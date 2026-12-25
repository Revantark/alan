use async_trait::async_trait;
use llm::ToolCall;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Permission {
    Allowed,
    Denied,
}

/// A tool call that needs a decision before it runs.
#[derive(Debug, Clone, Copy)]
pub struct ToolAuthorization<'a> {
    /// What runs, and so what to decide on.
    pub call: &'a ToolCall,
    /// The model's own description of the call, for display only.
    pub title: Option<&'a str>,
    /// The subagent that wants to run it, or `None` for the main agent.
    pub subagent: Option<&'a str>,
}

#[async_trait]
pub trait ToolPermissionManager: Send + Sync {
    /// Several agents may wait here at once. The future is dropped when the
    /// agent is stopped, and the answer is no longer needed then.
    async fn authorize(&self, request: ToolAuthorization<'_>) -> Permission;
}

pub struct AllowAllPermissionManager;

#[async_trait]
impl ToolPermissionManager for AllowAllPermissionManager {
    async fn authorize(&self, _request: ToolAuthorization<'_>) -> Permission {
        Permission::Allowed
    }
}
