use async_trait::async_trait;
use llm::ToolCall;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Permission {
    Allowed,
    Denied,
}

#[async_trait]
pub trait ToolPermissionManager: Send + Sync {
    /// `title` is the model's own description of the call. It is for display
    /// only: decide on `call`, which is what runs.
    async fn authorize(&self, call: &ToolCall, title: Option<&str>) -> Permission;
}

pub struct AllowAllPermissionManager;

#[async_trait]
impl ToolPermissionManager for AllowAllPermissionManager {
    async fn authorize(&self, _call: &ToolCall, _title: Option<&str>) -> Permission {
        Permission::Allowed
    }
}
