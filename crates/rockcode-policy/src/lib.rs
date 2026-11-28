use async_trait::async_trait;
use rockcode_kernel::{KernelError, ToolCall, ToolDecision, ToolPolicy};

const READ_ONLY_TOOL_NAMES: [&str; 2] = ["workspace.read_file", "workspace.list_files"];

#[derive(Debug, Clone, Copy, Default)]
pub struct ReadOnlyWorkspacePolicy;

#[async_trait]
impl ToolPolicy for ReadOnlyWorkspacePolicy {
    async fn authorize(&self, call: &ToolCall) -> Result<ToolDecision, KernelError> {
        let decision = if READ_ONLY_TOOL_NAMES.contains(&call.name.as_str()) {
            ToolDecision::Allow
        } else {
            ToolDecision::Deny
        };

        Ok(decision)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str) -> ToolCall {
        ToolCall {
            id: "call_test".to_string(),
            name: name.to_string(),
            arguments: "{}".to_string(),
        }
    }

    #[tokio::test]
    async fn allows_only_read_only_workspace_tools() {
        let policy = ReadOnlyWorkspacePolicy;

        assert_eq!(
            policy
                .authorize(&call("workspace.read_file"))
                .await
                .unwrap(),
            ToolDecision::Allow
        );
        assert_eq!(
            policy
                .authorize(&call("workspace.list_files"))
                .await
                .unwrap(),
            ToolDecision::Allow
        );
        assert_eq!(
            policy
                .authorize(&call("workspace.write_file"))
                .await
                .unwrap(),
            ToolDecision::Deny
        );
        assert_eq!(
            policy
                .authorize(&call("workspace.execute"))
                .await
                .unwrap(),
            ToolDecision::Deny
        );
    }
}
