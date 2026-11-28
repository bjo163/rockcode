use std::{env, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::{
    extract::{rejection::JsonRejection, DefaultBodyLimit, State},
    http::StatusCode,
    routing::post,
    Json, Router,
};
use rockcode_kernel::{CancellationToken, ChatMessage, EventSink, KernelError, RunStatus};
use rockcode_policy::ReadOnlyWorkspacePolicy;
use rockcode_protocol::{ErrorBody, ErrorResp};
use rockcode_providers::OpenAiCompatibleGateway;
use rockcode_runtime::Runtime;
use rockcode_tools::{workspace_tool_definitions, WorkspaceToolInvoker};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_PROMPT_CHARS: usize = 20_000;
const MAX_AGENT_TURNS: u8 = 8;
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024;
const MAX_RUN_DURATION: Duration = Duration::from_secs(300);

#[derive(Clone)]
struct AgentApiState {
    runtime: Arc<Runtime>,
    tool_definitions: Vec<rockcode_kernel::ToolDefinition>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecuteRequest {
    prompt: String,
}

#[derive(Debug, Serialize)]
struct ExecuteResponse {
    status: &'static str,
    final_text: String,
    executed_tools: usize,
    pending_approvals: Vec<String>,
}

#[derive(Default)]
struct TracingEventSink;

#[async_trait]
impl EventSink for TracingEventSink {
    async fn emit(&self, event: &str) -> Result<(), KernelError> {
        tracing::info!(event = %event, "rockcode agent event");
        Ok(())
    }
}

fn api_error(status: StatusCode, code: &str, message: &str) -> (StatusCode, Json<ErrorResp>) {
    (
        status,
        Json(ErrorResp {
            error: ErrorBody {
                code: code.to_string(),
                message: message.to_string(),
                retryable: status.is_server_error(),
                request_id: format!("req_{}", Uuid::new_v4().simple()),
            },
        }),
    )
}

fn validate_prompt(prompt: &str) -> Result<&str, &'static str> {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return Err("Prompt must not be empty.");
    }
    if trimmed.chars().count() > MAX_PROMPT_CHARS {
        return Err("Prompt exceeds the 20000 character limit.");
    }
    Ok(trimmed)
}

fn status_label(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Pending => "pending",
        RunStatus::Running => "running",
        RunStatus::WaitingApproval => "waiting_approval",
        RunStatus::Succeeded => "succeeded",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
    }
}

async fn execute_agent(
    State(state): State<AgentApiState>,
    request: Result<Json<ExecuteRequest>, JsonRejection>,
) -> Result<Json<ExecuteResponse>, (StatusCode, Json<ErrorResp>)> {
    let Json(request) = request.map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Request body must be valid JSON with a prompt field.",
        )
    })?;
    let prompt = validate_prompt(&request.prompt)
        .map_err(|message| api_error(StatusCode::BAD_REQUEST, "invalid_request", message))?;

    let cancellation = CancellationToken::new();
    let run = tokio::time::timeout(
        MAX_RUN_DURATION,
        state.runtime.run_agent(
            vec![ChatMessage::user(prompt)],
            state.tool_definitions.clone(),
            &cancellation,
            MAX_AGENT_TURNS,
        ),
    )
    .await
    .map_err(|_| {
        api_error(
            StatusCode::GATEWAY_TIMEOUT,
            "deadline_exceeded",
            "The agent run exceeded its time limit.",
        )
    })?
    .map_err(|_| {
        api_error(
            StatusCode::BAD_GATEWAY,
            "upstream_error",
            "The agent could not complete the request.",
        )
    })?;

    Ok(Json(ExecuteResponse {
        status: status_label(run.status),
        final_text: run.final_text,
        executed_tools: run.executed_tools,
        pending_approvals: run.pending_approvals,
    }))
}

fn build_app(token: String, state: AgentApiState) -> Router {
    let agent_routes = Router::new()
        .route("/v1/agent/execute", post(execute_agent))
        .with_state(state)
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES));

    let routes = rockcode_server::routes().merge(agent_routes);
    rockcode_server::protect_router(routes, token)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    let token = env::var("ROCKCODE_API_TOKEN")
        .map_err(|_| "ROCKCODE_API_TOKEN is required (use at least 32 characters)")?;
    if token.len() < 32 {
        return Err("ROCKCODE_API_TOKEN must contain at least 32 characters".into());
    }

    let bind_address =
        env::var("ROCKCODE_BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:43170".to_string());
    let address: SocketAddr = bind_address.parse()?;
    if !address.ip().is_loopback() {
        return Err("agentd only supports loopback binding until TLS is implemented".into());
    }

    let provider = Arc::new(OpenAiCompatibleGateway::from_env()?);
    let workspace_root = match env::var_os("ROCKCODE_WORKSPACE_ROOT") {
        Some(path) => PathBuf::from(path),
        None => env::current_dir()?,
    };
    let workspace_tools = Arc::new(WorkspaceToolInvoker::new(workspace_root)?);
    let policy = Arc::new(ReadOnlyWorkspacePolicy);
    let events = Arc::new(TracingEventSink);
    let runtime = Arc::new(Runtime::with_tools(
        provider,
        events,
        workspace_tools,
        policy,
    ));

    let state = AgentApiState {
        runtime,
        tool_definitions: workspace_tool_definitions(),
    };

    let listener = tokio::net::TcpListener::bind(address).await?;
    let local_address = listener.local_addr()?;
    tracing::info!(
        address = %local_address,
        read_only_tools = state.tool_definitions.len(),
        "RockCode agent server started"
    );

    let app = build_app(token, state);
    axum::serve(listener, app).await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_prompt_boundaries() {
        assert_eq!(
            validate_prompt("  summarize this repository  ").unwrap(),
            "summarize this repository"
        );
        assert_eq!(
            validate_prompt(" \n\t ").unwrap_err(),
            "Prompt must not be empty."
        );
        assert_eq!(
            validate_prompt(&"x".repeat(MAX_PROMPT_CHARS + 1)).unwrap_err(),
            "Prompt exceeds the 20000 character limit."
        );
    }

    #[test]
    fn serializes_run_status_names_consistently() {
        assert_eq!(status_label(RunStatus::WaitingApproval), "waiting_approval");
        assert_eq!(status_label(RunStatus::Succeeded), "succeeded");
    }
}
