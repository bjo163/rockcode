use std::{env, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use axum::{
    extract::{rejection::JsonRejection, DefaultBodyLimit, Path, Query, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use rockcode_kernel::{
    AgentContinuation, CancellationToken, ChatMessage, EventSink, KernelError, RunStatus,
    ToolDecision,
};
use rockcode_policy::ReadOnlyWorkspacePolicy;
use rockcode_protocol::{ErrorBody, ErrorResp};
use rockcode_providers::OpenAiCompatibleGateway;
use rockcode_runtime::Runtime;
use rockcode_storage::{
    ApprovalDecision, ApprovalRecord, NewApproval, NewEvent, SessionRecord, SessionStore,
    StorageError,
};
use rockcode_tools::{workspace_tool_definitions, WorkspaceToolInvoker};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

const MAX_PROMPT_CHARS: usize = 20_000;
const MAX_AGENT_TURNS: u8 = 8;
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024;
const MAX_RUN_DURATION: Duration = Duration::from_secs(300);

#[derive(Clone)]
struct AgentApiState {
    runtime: Arc<Runtime>,
    provider: Arc<OpenAiCompatibleGateway>,
    workspace_tools: Arc<WorkspaceToolInvoker>,
    policy: Arc<ReadOnlyWorkspacePolicy>,
    store: Arc<SessionStore>,
    workspace_id: String,
    tool_definitions: Vec<rockcode_kernel::ToolDefinition>,
}

impl AgentApiState {
    fn runtime_for_session(&self, session_id: &str) -> Runtime {
        Runtime::with_tools(
            self.provider.clone(),
            Arc::new(SessionEventSink {
                store: self.store.clone(),
                session_id: session_id.to_string(),
            }),
            self.workspace_tools.clone(),
            self.policy.clone(),
        )
    }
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

#[derive(Clone)]
struct SessionEventSink {
    store: Arc<SessionStore>,
    session_id: String,
}

#[async_trait]
impl EventSink for SessionEventSink {
    async fn emit(&self, event: &str) -> Result<(), KernelError> {
        let payload: Value = serde_json::from_str(event).map_err(|_| KernelError::Tool)?;
        let event_type = payload
            .get("type")
            .and_then(Value::as_str)
            .ok_or(KernelError::Tool)?;
        if matches!(
            event_type,
            "run.started" | "run.succeeded" | "run.cancelled"
        ) {
            return Ok(());
        }

        let store = self.store.clone();
        let session_id = self.session_id.clone();
        let event_type = event_type.to_string();
        let correlation_id = format!("corr_{}", Uuid::now_v7().simple());
        tokio::task::spawn_blocking(move || {
            store.append_event(
                &session_id,
                NewEvent {
                    event_type,
                    correlation_id,
                    causation_id: None,
                    payload,
                },
            )
        })
        .await
        .map_err(|_| KernelError::Tool)?
        .map_err(|_| KernelError::Tool)?;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateSessionRequest {
    title: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TurnRequest {
    prompt: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovalDecisionRequest {
    decision: String,
    justification: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EventCursor {
    #[serde(default)]
    after_seq: i64,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
struct SessionListQuery {
    limit: Option<usize>,
}

#[derive(Debug, Serialize)]
struct SessionSnapshot {
    session: SessionRecord,
    snapshot_seq: i64,
    messages: Vec<ChatMessage>,
    events: Vec<rockcode_storage::EventRecord>,
}

#[derive(Debug, Serialize)]
struct SessionView {
    session: SessionRecord,
    messages: Vec<ChatMessage>,
}

#[derive(Debug, Serialize)]
struct SessionTurnResponse {
    session_id: String,
    run_id: String,
    status: &'static str,
    final_text: String,
    executed_tools: usize,
    approvals: Vec<ApprovalRecord>,
}

#[derive(Debug, Serialize)]
struct SessionEventList {
    items: Vec<rockcode_storage::EventRecord>,
    next_after_seq: i64,
}

async fn storage_task<T, F>(
    store: Arc<SessionStore>,
    operation: F,
) -> Result<T, (StatusCode, Json<ErrorResp>)>
where
    T: Send + 'static,
    F: FnOnce(Arc<SessionStore>) -> Result<T, StorageError> + Send + 'static,
{
    let result = tokio::task::spawn_blocking(move || operation(store))
        .await
        .map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The local storage operation could not be completed.",
            )
        })?;
    result.map_err(map_storage_error)
}

fn map_storage_error(error: StorageError) -> (StatusCode, Json<ErrorResp>) {
    match error {
        StorageError::NotFound => api_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "The requested session or approval does not exist.",
        ),
        StorageError::Conflict => api_error(
            StatusCode::CONFLICT,
            "state_conflict",
            "The resource state does not permit this operation.",
        ),
        StorageError::InvalidInput(_) => api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "The storage request is invalid.",
        ),
        _ => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The local storage operation could not be completed.",
        ),
    }
}

fn approval_request_for_call(call: &rockcode_kernel::ToolCall) -> NewApproval {
    let arguments: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
    let target = arguments
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("workspace");
    NewApproval {
        tool_call_id: call.id.clone(),
        request: json!({
            "title": format!("Review {}", call.name),
            "exact_action": format!("{}({})", call.name, call.arguments),
            "target": target,
            "risk": "medium",
            "capability": call.name,
            "policy_revision": "local-read-only-v1",
            "executor": {
                "executor_id": "exe_local_rockcode_agentd01",
                "kind": "local",
                "display_name": "Local workspace"
            },
            "allowed_decisions": ["approve_once", "deny"]
        }),
        expires_at: None,
    }
}

fn approval_decision(value: &str) -> Result<ApprovalDecision, (StatusCode, Json<ErrorResp>)> {
    match value {
        "approve_once" => Ok(ApprovalDecision::ApproveOnce),
        "approve_for_session" => Ok(ApprovalDecision::ApproveForSession),
        "deny" => Ok(ApprovalDecision::Deny),
        _ => Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Decision must be approve_once, approve_for_session, or deny.",
        )),
    }
}

fn approval_resolutions(
    continuation: &AgentContinuation,
    approvals: &[ApprovalRecord],
) -> Result<Vec<(String, ToolDecision)>, (StatusCode, Json<ErrorResp>)> {
    let mut resolutions = Vec::new();
    for (call, prior_decision) in continuation
        .tool_calls
        .iter()
        .zip(&continuation.tool_decisions)
    {
        if *prior_decision != ToolDecision::ApprovalRequired {
            continue;
        }
        let approval = approvals
            .iter()
            .find(|approval| approval.tool_call_id == call.id)
            .ok_or_else(|| {
                api_error(
                    StatusCode::CONFLICT,
                    "state_conflict",
                    "A tool approval record is missing from the persisted run.",
                )
            })?;
        let decision = match approval.status.as_str() {
            "approved" => ToolDecision::Allow,
            "denied" => ToolDecision::Deny,
            _ => {
                return Err(api_error(
                    StatusCode::CONFLICT,
                    "state_conflict",
                    "The run still has unresolved approvals.",
                ))
            }
        };
        resolutions.push((call.id.clone(), decision));
    }
    Ok(resolutions)
}

async fn persist_waiting_result(
    state: &AgentApiState,
    session_id: &str,
    run_id: &str,
    run: &rockcode_kernel::AgentRun,
) -> Result<Vec<ApprovalRecord>, (StatusCode, Json<ErrorResp>)> {
    let continuation = run.continuation.as_ref().ok_or_else(|| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The waiting run did not contain a resumable checkpoint.",
        )
    })?;
    let checkpoint = serde_json::to_value(continuation).map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The run checkpoint could not be serialized.",
        )
    })?;
    let approvals: Vec<NewApproval> = continuation
        .tool_calls
        .iter()
        .zip(&continuation.tool_decisions)
        .filter(|(_, decision)| **decision == ToolDecision::ApprovalRequired)
        .map(|(call, _)| approval_request_for_call(call))
        .collect();
    if approvals.is_empty() {
        return Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The waiting run did not contain any approval requests.",
        ));
    }
    let run_id = run_id.to_string();
    let session_id = session_id.to_string();
    storage_task(state.store.clone(), move |store| {
        let records = store.persist_waiting_state(&run_id, &checkpoint, approvals)?;
        let current = store.get_session(&session_id)?;
        if current.status != "waiting_approval" {
            return Err(StorageError::Conflict);
        }
        Ok(records)
    })
    .await
}

async fn finalize_run(
    state: &AgentApiState,
    run_id: &str,
    run: &rockcode_kernel::AgentRun,
) -> Result<(), (StatusCode, Json<ErrorResp>)> {
    let terminal = match run.status {
        RunStatus::Succeeded => "completed",
        RunStatus::Cancelled => "cancelled",
        RunStatus::Failed => "failed",
        _ => {
            return Err(api_error(
                StatusCode::CONFLICT,
                "state_conflict",
                "The run is not in a terminal state.",
            ))
        }
    };
    let context = serde_json::to_value(&run.messages).map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The session transcript could not be serialized.",
        )
    })?;
    let run_id = run_id.to_string();
    storage_task(state.store.clone(), move |store| {
        store.finish_run_with_context(&run_id, terminal, Some(&context))
    })
    .await?;
    Ok(())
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

async fn list_sessions(
    State(state): State<AgentApiState>,
    Query(query): Query<SessionListQuery>,
) -> Result<Json<Vec<SessionRecord>>, (StatusCode, Json<ErrorResp>)> {
    let limit = query.limit.unwrap_or(50).clamp(1, 100);
    let sessions =
        storage_task(state.store.clone(), move |store| store.list_sessions(limit)).await?;
    Ok(Json(sessions))
}

async fn create_session(
    State(state): State<AgentApiState>,
    request: Result<Json<CreateSessionRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<SessionRecord>), (StatusCode, Json<ErrorResp>)> {
    let Json(request) = request.map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Request body must be valid JSON.",
        )
    })?;
    let title = request.title.unwrap_or_else(|| "New session".to_string());
    if title.trim().is_empty() || title.chars().count() > 240 {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Session title must contain between 1 and 240 characters.",
        ));
    }

    let workspace_id = state.workspace_id.clone();
    let session = storage_task(state.store.clone(), move |store| {
        store.create_session(&workspace_id, &title, Some("local-user"))
    })
    .await?;
    Ok((StatusCode::CREATED, Json(session)))
}

async fn get_session(
    State(state): State<AgentApiState>,
    Path(session_id): Path<String>,
) -> Result<Json<SessionView>, (StatusCode, Json<ErrorResp>)> {
    let id = session_id.clone();
    let session = storage_task(state.store.clone(), move |store| store.get_session(&id)).await?;
    let context = if session.status == "waiting_approval" {
        if let Some(run_id) = session.current_run_id.clone() {
            let id = run_id;
            storage_task(state.store.clone(), move |store| {
                store.load_run_checkpoint(&id)
            })
            .await?
        } else {
            Value::Null
        }
    } else {
        let id = session_id;
        storage_task(state.store.clone(), move |store| {
            store.load_session_context(&id)
        })
        .await?
    };
    let messages = if context.is_null() {
        Vec::new()
    } else if session.status == "waiting_approval" {
        let continuation: AgentContinuation = serde_json::from_value(context).map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The stored agent continuation is invalid.",
            )
        })?;
        continuation.messages
    } else {
        serde_json::from_value(context).map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The stored session transcript is invalid.",
            )
        })?
    };
    Ok(Json(SessionView { session, messages }))
}

async fn list_session_events(
    State(state): State<AgentApiState>,
    Path(session_id): Path<String>,
    Query(cursor): Query<EventCursor>,
) -> Result<Json<SessionEventList>, (StatusCode, Json<ErrorResp>)> {
    if cursor.after_seq < 0 {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "after_seq must be non-negative.",
        ));
    }
    let limit = cursor.limit.unwrap_or(100).clamp(1, 500);
    let id = session_id;
    let after_seq = cursor.after_seq;
    let items = storage_task(state.store.clone(), move |store| {
        store.replay_events(&id, after_seq, limit)
    })
    .await?;
    let next_after_seq = items.last().map_or(cursor.after_seq, |event| event.seq);
    Ok(Json(SessionEventList {
        items,
        next_after_seq,
    }))
}

async fn get_session_snapshot(
    State(state): State<AgentApiState>,
    Path(session_id): Path<String>,
    Query(cursor): Query<EventCursor>,
) -> Result<Json<SessionSnapshot>, (StatusCode, Json<ErrorResp>)> {
    if cursor.after_seq < 0 {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "after_seq must be non-negative.",
        ));
    }
    let id = session_id.clone();
    let session = storage_task(state.store.clone(), move |store| store.get_session(&id)).await?;
    let context = if session.status == "waiting_approval" {
        if let Some(run_id) = session.current_run_id.clone() {
            let id = run_id;
            storage_task(state.store.clone(), move |store| {
                store.load_run_checkpoint(&id)
            })
            .await?
        } else {
            Value::Null
        }
    } else {
        let id = session_id.clone();
        storage_task(state.store.clone(), move |store| {
            store.load_session_context(&id)
        })
        .await?
    };
    let messages: Vec<ChatMessage> = if context.is_null() {
        Vec::new()
    } else if session.status == "waiting_approval" {
        let continuation: AgentContinuation = serde_json::from_value(context).map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The stored agent continuation is invalid.",
            )
        })?;
        continuation.messages
    } else {
        serde_json::from_value(context).map_err(|_| {
            api_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "The stored session transcript is invalid.",
            )
        })?
    };
    let limit = cursor.limit.unwrap_or(500).clamp(1, 1_000);
    let id = session_id;
    let after_seq = cursor.after_seq;
    let events = storage_task(state.store.clone(), move |store| {
        store.replay_events(&id, after_seq, limit)
    })
    .await?;
    Ok(Json(SessionSnapshot {
        snapshot_seq: session.last_event_seq,
        session,
        messages,
        events,
    }))
}

async fn list_session_approvals(
    State(state): State<AgentApiState>,
    Path(session_id): Path<String>,
) -> Result<Json<Vec<ApprovalRecord>>, (StatusCode, Json<ErrorResp>)> {
    let id = session_id;
    let approvals = storage_task(state.store.clone(), move |store| {
        store.list_pending_approvals(&id)
    })
    .await?;
    Ok(Json(approvals))
}

async fn submit_session_turn(
    State(state): State<AgentApiState>,
    Path(session_id): Path<String>,
    request: Result<Json<TurnRequest>, JsonRejection>,
) -> Result<Json<SessionTurnResponse>, (StatusCode, Json<ErrorResp>)> {
    let Json(request) = request.map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Request body must be valid JSON with a prompt field.",
        )
    })?;
    let prompt = validate_prompt(&request.prompt)
        .map_err(|message| api_error(StatusCode::BAD_REQUEST, "invalid_request", message))?;

    let id = session_id.clone();
    let run = storage_task(state.store.clone(), move |store| store.create_run(&id)).await?;
    let user_message = serde_json::to_value(ChatMessage::user(prompt)).map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The user message could not be serialized.",
        )
    })?;
    let id = session_id.clone();
    if let Err(error) = storage_task(state.store.clone(), move |store| {
        store.append_session_message(&id, &user_message)
    })
    .await
    {
        let run_id = run.run_id.clone();
        let _ = storage_task(state.store.clone(), move |store| {
            store.finish_run(&run_id, "failed")
        })
        .await;
        return Err(error);
    }

    let id = session_id.clone();
    let context = storage_task(state.store.clone(), move |store| {
        store.load_session_context(&id)
    })
    .await?;
    let messages: Vec<ChatMessage> = serde_json::from_value(context).map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The stored session transcript is invalid.",
        )
    })?;

    let runtime = state.runtime_for_session(&session_id);
    let cancellation = CancellationToken::new();
    let result = tokio::time::timeout(
        MAX_RUN_DURATION,
        runtime.run_agent(
            messages,
            state.tool_definitions.clone(),
            &cancellation,
            MAX_AGENT_TURNS,
        ),
    )
    .await;
    let result = match result {
        Ok(Ok(run)) => run,
        Ok(Err(_)) => {
            let run_id = run.run_id.clone();
            let _ = storage_task(state.store.clone(), move |store| {
                store.finish_run(&run_id, "failed")
            })
            .await;
            return Err(api_error(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                "The agent could not complete the request.",
            ));
        }
        Err(_) => {
            let run_id = run.run_id.clone();
            let _ = storage_task(state.store.clone(), move |store| {
                store.finish_run(&run_id, "failed")
            })
            .await;
            return Err(api_error(
                StatusCode::GATEWAY_TIMEOUT,
                "deadline_exceeded",
                "The agent run exceeded its time limit.",
            ));
        }
    };

    let response = process_session_run(&state, &session_id, &run.run_id, result).await?;
    Ok(Json(response))
}

async fn process_session_run(
    state: &AgentApiState,
    session_id: &str,
    run_id: &str,
    run: rockcode_kernel::AgentRun,
) -> Result<SessionTurnResponse, (StatusCode, Json<ErrorResp>)> {
    if run.status == RunStatus::WaitingApproval {
        let approvals = match persist_waiting_result(state, session_id, run_id, &run).await {
            Ok(approvals) => approvals,
            Err(error) => {
                let id = run_id.to_string();
                let _ = storage_task(state.store.clone(), move |store| {
                    store.finish_run(&id, "failed")
                })
                .await;
                return Err(error);
            }
        };
        return Ok(SessionTurnResponse {
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            status: "waiting_approval",
            final_text: String::new(),
            executed_tools: run.executed_tools,
            approvals,
        });
    }

    finalize_run(state, run_id, &run).await?;
    Ok(SessionTurnResponse {
        session_id: session_id.to_string(),
        run_id: run_id.to_string(),
        status: status_label(run.status),
        final_text: run.final_text,
        executed_tools: run.executed_tools,
        approvals: Vec::new(),
    })
}

async fn resume_persisted_run(
    state: &AgentApiState,
    session_id: &str,
    run_id: &str,
) -> Result<SessionTurnResponse, (StatusCode, Json<ErrorResp>)> {
    let id = session_id.to_string();
    let pending = storage_task(state.store.clone(), move |store| {
        store.list_pending_approvals(&id)
    })
    .await?;
    if !pending.is_empty() {
        return Ok(SessionTurnResponse {
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            status: "waiting_approval",
            final_text: String::new(),
            executed_tools: 0,
            approvals: pending,
        });
    }

    let id = run_id.to_string();
    let checkpoint = storage_task(state.store.clone(), move |store| {
        store.load_run_checkpoint(&id)
    })
    .await?;
    let continuation: AgentContinuation = serde_json::from_value(checkpoint).map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The stored agent continuation is invalid.",
        )
    })?;
    let id = run_id.to_string();
    let approvals = storage_task(state.store.clone(), move |store| {
        store.list_approvals_for_run(&id)
    })
    .await?;
    let resolutions = approval_resolutions(&continuation, &approvals)?;

    let id = run_id.to_string();
    let checkpoint = storage_task(state.store.clone(), move |store| {
        store.claim_run_checkpoint(&id)
    })
    .await?;
    let continuation: AgentContinuation = serde_json::from_value(checkpoint).map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The claimed agent continuation is invalid.",
        )
    })?;

    let runtime = state.runtime_for_session(session_id);
    let cancellation = CancellationToken::new();
    let result = tokio::time::timeout(
        MAX_RUN_DURATION,
        runtime.resume_agent(continuation, resolutions, &cancellation),
    )
    .await;
    let result = match result {
        Ok(Ok(run)) => run,
        Ok(Err(_)) => {
            let id = run_id.to_string();
            let _ = storage_task(state.store.clone(), move |store| {
                store.finish_run(&id, "failed")
            })
            .await;
            return Err(api_error(
                StatusCode::BAD_GATEWAY,
                "upstream_error",
                "The agent could not resume the approved operation.",
            ));
        }
        Err(_) => {
            let id = run_id.to_string();
            let _ = storage_task(state.store.clone(), move |store| {
                store.finish_run(&id, "failed")
            })
            .await;
            return Err(api_error(
                StatusCode::GATEWAY_TIMEOUT,
                "deadline_exceeded",
                "The resumed agent run exceeded its time limit.",
            ));
        }
    };

    process_session_run(state, session_id, run_id, result).await
}

async fn resume_session(
    State(state): State<AgentApiState>,
    Path(session_id): Path<String>,
) -> Result<Json<SessionTurnResponse>, (StatusCode, Json<ErrorResp>)> {
    let id = session_id.clone();
    let session = storage_task(state.store.clone(), move |store| store.get_session(&id)).await?;
    let run_id = session.current_run_id.ok_or_else(|| {
        api_error(
            StatusCode::CONFLICT,
            "state_conflict",
            "The session has no run available to resume.",
        )
    })?;
    if !matches!(session.status.as_str(), "waiting_approval" | "running") {
        return Err(api_error(
            StatusCode::CONFLICT,
            "state_conflict",
            "The session is not waiting for an approval recovery.",
        ));
    }
    let result = resume_persisted_run(&state, &session_id, &run_id).await?;
    Ok(Json(result))
}

async fn decide_session_approval(
    State(state): State<AgentApiState>,
    Path(approval_id): Path<String>,
    request: Result<Json<ApprovalDecisionRequest>, JsonRejection>,
) -> Result<Json<SessionTurnResponse>, (StatusCode, Json<ErrorResp>)> {
    let Json(request) = request.map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Request body must be valid JSON with a decision field.",
        )
    })?;
    let decision = approval_decision(&request.decision)?;
    if request
        .justification
        .as_ref()
        .is_some_and(|text| text.chars().count() > 2_000)
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Approval justification exceeds 2000 characters.",
        ));
    }

    storage_task(state.store.clone(), |store| {
        store.expire_pending_approvals()
    })
    .await?;
    let id = approval_id;
    let approval = storage_task(state.store.clone(), move |store| {
        store.decide_approval(
            &id,
            decision,
            "local-user",
            request.justification.as_deref(),
        )
    })
    .await?;
    let result = resume_persisted_run(&state, &approval.session_id, &approval.run_id).await?;
    Ok(Json(result))
}

fn open_session_store() -> Result<SessionStore, Box<dyn std::error::Error>> {
    let (database_path, private_parent) = if let Some(path) = env::var_os("ROCKCODE_DATABASE_PATH")
    {
        (PathBuf::from(path), false)
    } else {
        let (base, folder) = if let Some(app_data) = env::var_os("APPDATA") {
            (PathBuf::from(app_data), "RockCode")
        } else if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
            (PathBuf::from(home), ".rockcode")
        } else {
            return Err(
                "Set ROCKCODE_DATABASE_PATH or a home-directory environment variable".into(),
            );
        };
        (base.join(folder).join("rockcode.sqlite3"), true)
    };

    let parent = database_path
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(parent)?;
    #[cfg(unix)]
    if private_parent {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }

    let store = SessionStore::open(&database_path)?;
    let recovered_runs = store.recover_interrupted_runs()?;
    if recovered_runs > 0 {
        tracing::warn!(recovered_runs, "reconciled interrupted local agent runs");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&database_path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(store)
}

fn build_app(token: String, state: AgentApiState) -> Router {
    let agent_routes = Router::new()
        .route("/v1/agent/execute", post(execute_agent))
        .route("/v1/sessions", get(list_sessions).post(create_session))
        .route("/v1/sessions/:session_id", get(get_session))
        .route(
            "/v1/sessions/:session_id/snapshot",
            get(get_session_snapshot),
        )
        .route("/v1/sessions/:session_id/events", get(list_session_events))
        .route(
            "/v1/sessions/:session_id/approvals",
            get(list_session_approvals),
        )
        .route("/v1/sessions/:session_id/turns", post(submit_session_turn))
        .route("/v1/sessions/:session_id/resume", post(resume_session))
        .route(
            "/v1/approvals/:approval_id/decision",
            post(decide_session_approval),
        )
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
    let requested_workspace_root = match env::var_os("ROCKCODE_WORKSPACE_ROOT") {
        Some(path) => PathBuf::from(path),
        None => env::current_dir()?,
    };
    let workspace_root = std::fs::canonicalize(requested_workspace_root)?;
    let workspace_root_text = workspace_root.to_string_lossy().to_string();
    let workspace_tools = Arc::new(WorkspaceToolInvoker::new(&workspace_root)?);
    let policy = Arc::new(ReadOnlyWorkspacePolicy);
    let runtime = Arc::new(Runtime::with_tools(
        provider.clone(),
        Arc::new(TracingEventSink),
        workspace_tools.clone(),
        policy.clone(),
    ));
    let store = Arc::new(open_session_store()?);
    let workspace_id = store.get_or_create_workspace_id(&workspace_root_text)?;

    let state = AgentApiState {
        runtime,
        provider,
        workspace_tools,
        policy,
        store,
        workspace_id,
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
    fn approval_resolutions_include_only_calls_in_the_current_waiting_batch() {
        let continuation = AgentContinuation {
            messages: Vec::new(),
            tool_definitions: Vec::new(),
            tool_calls: vec![
                rockcode_kernel::ToolCall {
                    id: "call_pending_1234567890".to_string(),
                    name: "workspace.write_file".to_string(),
                    arguments: "{}".to_string(),
                },
                rockcode_kernel::ToolCall {
                    id: "call_already_allowed_1234".to_string(),
                    name: "workspace.read_file".to_string(),
                    arguments: "{}".to_string(),
                },
            ],
            tool_decisions: vec![ToolDecision::ApprovalRequired, ToolDecision::Allow],
            turns_used: 1,
            max_turns: MAX_AGENT_TURNS,
            executed_tools: 0,
        };
        let approvals = vec![ApprovalRecord {
            approval_id: "apr_0123456789abcdef".to_string(),
            session_id: "ses_0123456789abcdef".to_string(),
            run_id: "run_0123456789abcdef".to_string(),
            tool_call_id: "call_pending_1234567890".to_string(),
            status: "approved".to_string(),
            request: json!({"title":"Approve one write"}),
            decision: Some(ApprovalDecision::ApproveOnce),
            actor_id: Some("local-user".to_string()),
            justification: None,
            requested_at: "2026-11-29T00:00:00.000Z".to_string(),
            decided_at: Some("2026-11-29T00:01:00.000Z".to_string()),
            expires_at: None,
        }];

        let resolutions = approval_resolutions(&continuation, &approvals).unwrap();
        assert_eq!(
            resolutions,
            vec![("call_pending_1234567890".to_string(), ToolDecision::Allow)]
        );
    }

    #[test]
    fn approval_request_preview_contains_exact_action_and_target() {
        let call = rockcode_kernel::ToolCall {
            id: "call_write_1234567890".to_string(),
            name: "workspace.write_file".to_string(),
            arguments: r#"{"path":"src/main.rs","content":"example"}"#.to_string(),
        };
        let approval = approval_request_for_call(&call);
        assert_eq!(approval.request["target"], "src/main.rs");
        assert!(approval.request["exact_action"]
            .as_str()
            .unwrap()
            .contains("example"));
        assert_eq!(approval.tool_call_id, call.id);
    }

    #[test]
    fn serializes_run_status_names_consistently() {
        assert_eq!(status_label(RunStatus::WaitingApproval), "waiting_approval");
        assert_eq!(status_label(RunStatus::Succeeded), "succeeded");
    }
}
