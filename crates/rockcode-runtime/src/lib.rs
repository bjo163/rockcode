use rockcode_kernel::{
    transition, AgentContinuation, AgentRun, CancellationToken, ChatMessage, CompletionRequest,
    EventSink, KernelError, ModelGateway, RunStatus, ToolCall, ToolDecision, ToolDefinition,
    ToolInvoker, ToolPolicy,
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

const MAX_AGENT_TURNS: u8 = 16;

#[derive(Clone)]
pub struct Runtime {
    gateway: Arc<dyn ModelGateway>,
    sink: Arc<dyn EventSink>,
    tools: Option<Arc<dyn ToolInvoker>>,
    policy: Option<Arc<dyn ToolPolicy>>,
}

impl Runtime {
    pub fn new(gateway: Arc<dyn ModelGateway>, sink: Arc<dyn EventSink>) -> Self {
        Self {
            gateway,
            sink,
            tools: None,
            policy: None,
        }
    }

    pub fn with_tools(
        gateway: Arc<dyn ModelGateway>,
        sink: Arc<dyn EventSink>,
        tools: Arc<dyn ToolInvoker>,
        policy: Arc<dyn ToolPolicy>,
    ) -> Self {
        Self {
            gateway,
            sink,
            tools: Some(tools),
            policy: Some(policy),
        }
    }

    pub async fn run_once(&self, token: &CancellationToken) -> Result<RunStatus, KernelError> {
        let result = self
            .run_agent(vec![ChatMessage::user("ping")], Vec::new(), token, 1)
            .await?;
        Ok(result.status)
    }

    pub async fn run_agent(
        &self,
        messages: Vec<ChatMessage>,
        tool_definitions: Vec<ToolDefinition>,
        token: &CancellationToken,
        max_turns: u8,
    ) -> Result<AgentRun, KernelError> {
        if max_turns == 0 || max_turns > MAX_AGENT_TURNS {
            return Err(KernelError::InvalidTurnLimit);
        }

        transition(RunStatus::Pending, "start")?;
        self.emit_event(json!({"type": "run.started"})).await?;
        self.run_agent_loop(messages, tool_definitions, token, 0, max_turns, 0)
            .await
    }

    pub async fn resume_agent(
        &self,
        continuation: AgentContinuation,
        resolutions: Vec<(String, ToolDecision)>,
        token: &CancellationToken,
    ) -> Result<AgentRun, KernelError> {
        if continuation.max_turns == 0
            || continuation.max_turns > MAX_AGENT_TURNS
            || continuation.turns_used >= continuation.max_turns
            || continuation.tool_calls.len() != continuation.tool_decisions.len()
        {
            return Err(KernelError::Tool);
        }

        let pending_ids: HashSet<String> = continuation
            .tool_calls
            .iter()
            .zip(&continuation.tool_decisions)
            .filter(|(_, decision)| **decision == ToolDecision::ApprovalRequired)
            .map(|(call, _)| call.id.clone())
            .collect();
        if pending_ids.is_empty() {
            return Err(KernelError::Tool);
        }

        let mut resolved = HashMap::with_capacity(resolutions.len());
        for (tool_call_id, decision) in resolutions {
            if !pending_ids.contains(&tool_call_id)
                || decision == ToolDecision::ApprovalRequired
                || resolved.insert(tool_call_id, decision).is_some()
            {
                return Err(KernelError::Tool);
            }
        }
        if resolved.len() != pending_ids.len() {
            return Err(KernelError::Tool);
        }

        let mut decisions = continuation.tool_decisions.clone();
        for (index, call) in continuation.tool_calls.iter().enumerate() {
            if decisions[index] == ToolDecision::ApprovalRequired {
                let human_decision = resolved.remove(&call.id).ok_or(KernelError::Tool)?;
                let current_policy = match (&self.policy, &self.tools) {
                    (Some(policy), Some(_)) => policy.authorize(call).await?,
                    _ => ToolDecision::ApprovalRequired,
                };
                decisions[index] = match current_policy {
                    ToolDecision::Deny => ToolDecision::Deny,
                    ToolDecision::Allow | ToolDecision::ApprovalRequired => human_decision,
                };
                self.emit_event(json!({
                    "type": "tool.approval_resolved",
                    "tool_call_id": call.id,
                    "tool_name": call.name,
                    "decision": decisions[index]
                }))
                .await?;
            } else if decisions[index] == ToolDecision::Allow {
                let current_policy = match (&self.policy, &self.tools) {
                    (Some(policy), Some(_)) => policy.authorize(call).await?,
                    _ => ToolDecision::Deny,
                };
                if current_policy != ToolDecision::Allow {
                    return Err(KernelError::Tool);
                }
            }
        }

        let mut messages = continuation.messages;
        let mut executed_tools = continuation.executed_tools;
        let completed = self
            .execute_tool_batch(
                &mut messages,
                &continuation.tool_calls,
                &decisions,
                token,
                &mut executed_tools,
            )
            .await?;
        if !completed {
            return Ok(AgentRun {
                status: RunStatus::Cancelled,
                final_text: String::new(),
                executed_tools,
                pending_approvals: Vec::new(),
                continuation: None,
                messages,
            });
        }

        self.run_agent_loop(
            messages,
            continuation.tool_definitions,
            token,
            continuation.turns_used,
            continuation.max_turns,
            executed_tools,
        )
        .await
    }

    async fn run_agent_loop(
        &self,
        mut messages: Vec<ChatMessage>,
        tool_definitions: Vec<ToolDefinition>,
        token: &CancellationToken,
        turns_used: u8,
        max_turns: u8,
        mut executed_tools: usize,
    ) -> Result<AgentRun, KernelError> {
        for turn in turns_used..max_turns {
            if token.is_cancelled() {
                self.emit_event(json!({"type": "run.cancelled"})).await?;
                return Ok(AgentRun {
                    status: RunStatus::Cancelled,
                    final_text: String::new(),
                    executed_tools,
                    pending_approvals: Vec::new(),
                    continuation: None,
                    messages,
                });
            }

            let mut request = CompletionRequest::new(messages.clone());
            request.tools = tool_definitions.clone();
            let response = self.gateway.complete(request).await?;

            if response.tool_calls.is_empty() {
                self.emit_event(json!({"type": "run.succeeded"})).await?;
                let final_text = response.content;
                messages.push(ChatMessage::assistant(final_text.clone()));
                return Ok(AgentRun {
                    status: RunStatus::Succeeded,
                    final_text,
                    executed_tools,
                    pending_approvals: Vec::new(),
                    continuation: None,
                    messages,
                });
            }

            messages.push(ChatMessage::assistant_tool_calls(
                response.content,
                response.tool_calls.clone(),
            ));

            let decisions = self
                .authorize_tool_batch(&response.tool_calls, &tool_definitions)
                .await?;
            let mut pending_approvals = Vec::new();
            for (call, decision) in response.tool_calls.iter().zip(&decisions) {
                if *decision == ToolDecision::ApprovalRequired {
                    pending_approvals.push(call.id.clone());
                    self.emit_approval_required(call).await?;
                }
            }

            if !pending_approvals.is_empty() {
                if turn + 1 >= max_turns {
                    self.emit_event(json!({"type": "run.turn_limit_reached"}))
                        .await?;
                    return Ok(AgentRun {
                        status: RunStatus::Failed,
                        final_text: "The agent reached its turn limit before the pending approval could be resumed.".to_string(),
                        executed_tools,
                        pending_approvals: Vec::new(),
                        continuation: None,
                        messages,
                    });
                }
                transition(RunStatus::Running, "wait_approval")?;
                return Ok(AgentRun {
                    status: RunStatus::WaitingApproval,
                    final_text: String::new(),
                    executed_tools,
                    pending_approvals,
                    messages: messages.clone(),
                    continuation: Some(AgentContinuation {
                        messages,
                        tool_definitions,
                        tool_calls: response.tool_calls,
                        tool_decisions: decisions,
                        turns_used: turn + 1,
                        max_turns,
                        executed_tools,
                    }),
                });
            }

            let completed = self
                .execute_tool_batch(
                    &mut messages,
                    &response.tool_calls,
                    &decisions,
                    token,
                    &mut executed_tools,
                )
                .await?;
            if !completed {
                return Ok(AgentRun {
                    status: RunStatus::Cancelled,
                    final_text: String::new(),
                    executed_tools,
                    pending_approvals: Vec::new(),
                    continuation: None,
                    messages,
                });
            }
        }

        self.emit_event(json!({"type": "run.turn_limit_reached"}))
            .await?;
        Ok(AgentRun {
            status: RunStatus::Failed,
            final_text: "The agent reached its configured turn limit.".to_string(),
            executed_tools,
            pending_approvals: Vec::new(),
            continuation: None,
            messages,
        })
    }

    async fn execute_tool_batch(
        &self,
        messages: &mut Vec<ChatMessage>,
        calls: &[ToolCall],
        decisions: &[ToolDecision],
        token: &CancellationToken,
        executed_tools: &mut usize,
    ) -> Result<bool, KernelError> {
        if calls.len() != decisions.len() {
            return Err(KernelError::Tool);
        }
        for (call, decision) in calls.iter().zip(decisions) {
            if token.is_cancelled() {
                self.emit_event(json!({"type": "run.cancelled"})).await?;
                return Ok(false);
            }

            match decision {
                ToolDecision::Allow => {
                    let Some(invoker) = &self.tools else {
                        return Err(KernelError::Tool);
                    };
                    self.emit_event(json!({
                        "type": "tool.started",
                        "tool_call_id": call.id,
                        "tool_name": call.name
                    }))
                    .await?;

                    let output = invoker.invoke(&call.name, &call.arguments).await?;
                    *executed_tools += 1;
                    self.emit_event(json!({
                        "type": "tool.succeeded",
                        "tool_call_id": call.id,
                        "tool_name": call.name
                    }))
                    .await?;
                    messages.push(ChatMessage::tool_result(
                        call.id.clone(),
                        call.name.clone(),
                        output,
                    ));
                }
                ToolDecision::Deny => {
                    self.emit_event(json!({
                        "type": "tool.denied",
                        "tool_call_id": call.id,
                        "tool_name": call.name
                    }))
                    .await?;
                    messages.push(ChatMessage::tool_result(
                        call.id.clone(),
                        call.name.clone(),
                        "Tool call denied by policy.",
                    ));
                }
                ToolDecision::ApprovalRequired => return Err(KernelError::Tool),
            }
        }
        Ok(true)
    }

    async fn authorize_tool_batch(
        &self,
        calls: &[ToolCall],
        definitions: &[ToolDefinition],
    ) -> Result<Vec<ToolDecision>, KernelError> {
        let mut decisions = Vec::with_capacity(calls.len());
        for call in calls {
            let arguments =
                serde_json::from_str::<Value>(&call.arguments).map_err(|_| KernelError::Gateway)?;
            let Some(definition) = definitions
                .iter()
                .find(|definition| definition.name == call.name)
            else {
                decisions.push(ToolDecision::Deny);
                continue;
            };
            if !arguments.is_object() {
                decisions.push(ToolDecision::Deny);
                continue;
            }
            let schema = match jsonschema::JSONSchema::compile(&definition.parameters) {
                Ok(schema) => schema,
                Err(_) => {
                    decisions.push(ToolDecision::Deny);
                    continue;
                }
            };
            if schema.validate(&arguments).is_err() {
                decisions.push(ToolDecision::Deny);
                continue;
            }

            let decision = match (&self.policy, &self.tools) {
                (Some(policy), Some(_)) => policy.authorize(call).await?,
                _ => ToolDecision::ApprovalRequired,
            };
            decisions.push(decision);
        }
        Ok(decisions)
    }

    async fn emit_approval_required(&self, call: &ToolCall) -> Result<(), KernelError> {
        self.emit_event(json!({
            "type": "tool.approval_required",
            "tool_call_id": call.id,
            "tool_name": call.name
        }))
        .await
    }

    async fn emit_event(&self, event: Value) -> Result<(), KernelError> {
        let serialized = serde_json::to_string(&event).map_err(|_| KernelError::Tool)?;
        self.sink.emit(&serialized).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct FakeGateway {
        responses: Mutex<VecDeque<rockcode_kernel::CompletionResponse>>,
    }

    impl FakeGateway {
        fn new(responses: Vec<rockcode_kernel::CompletionResponse>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
            }
        }
    }

    #[async_trait]
    impl ModelGateway for FakeGateway {
        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<rockcode_kernel::CompletionResponse, KernelError> {
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .ok_or(KernelError::Gateway)
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl EventSink for RecordingSink {
        async fn emit(&self, event: &str) -> Result<(), KernelError> {
            self.events.lock().unwrap().push(event.to_string());
            Ok(())
        }
    }

    struct FakeTools {
        calls: AtomicUsize,
    }

    impl FakeTools {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl ToolInvoker for FakeTools {
        async fn invoke(&self, _name: &str, _args: &str) -> Result<String, KernelError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok("workspace file contents".to_string())
        }
    }

    struct FixedPolicy(ToolDecision);

    #[async_trait]
    impl ToolPolicy for FixedPolicy {
        async fn authorize(&self, _call: &ToolCall) -> Result<ToolDecision, KernelError> {
            Ok(self.0)
        }
    }

    struct SequencePolicy(Mutex<VecDeque<ToolDecision>>);

    #[async_trait]
    impl ToolPolicy for SequencePolicy {
        async fn authorize(&self, _call: &ToolCall) -> Result<ToolDecision, KernelError> {
            self.0.lock().unwrap().pop_front().ok_or(KernelError::Tool)
        }
    }

    fn read_file_call() -> rockcode_kernel::CompletionResponse {
        rockcode_kernel::CompletionResponse {
            content: String::new(),
            tool_calls: vec![ToolCall {
                id: "call_read_1".to_string(),
                name: "workspace.read_file".to_string(),
                arguments: "{\"path\":\"README.md\"}".to_string(),
            }],
            finish_reason: Some("tool_calls".to_string()),
        }
    }

    fn final_response() -> rockcode_kernel::CompletionResponse {
        rockcode_kernel::CompletionResponse {
            content: "The project readme describes RockCode.".to_string(),
            tool_calls: Vec::new(),
            finish_reason: Some("stop".to_string()),
        }
    }

    fn read_file_definition() -> ToolDefinition {
        ToolDefinition {
            name: "workspace.read_file".to_string(),
            description: "Read one file".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    #[tokio::test]
    async fn run_once_completes_and_emits_ordered_lifecycle_events() {
        let gateway = Arc::new(FakeGateway::new(vec![final_response()]));
        let sink = Arc::new(RecordingSink::default());
        let runtime = Runtime::new(gateway, sink.clone());

        let status = runtime.run_once(&CancellationToken::new()).await.unwrap();

        assert_eq!(status, RunStatus::Succeeded);
        assert_eq!(
            *sink.events.lock().unwrap(),
            vec![
                "{\"type\":\"run.started\"}".to_string(),
                "{\"type\":\"run.succeeded\"}".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn cancelled_run_does_not_call_provider() {
        let gateway = Arc::new(FakeGateway::new(vec![final_response()]));
        let sink = Arc::new(RecordingSink::default());
        let runtime = Runtime::new(gateway, sink.clone());
        let token = CancellationToken::new();
        token.cancel();

        let result = runtime
            .run_agent(vec![ChatMessage::user("ping")], Vec::new(), &token, 1)
            .await
            .unwrap();

        assert_eq!(result.status, RunStatus::Cancelled);
        assert_eq!(sink.events.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn policy_approved_tool_executes_and_returns_result_to_model() {
        let gateway = Arc::new(FakeGateway::new(vec![read_file_call(), final_response()]));
        let sink = Arc::new(RecordingSink::default());
        let tools = Arc::new(FakeTools::new());
        let policy = Arc::new(FixedPolicy(ToolDecision::Allow));
        let runtime = Runtime::with_tools(gateway, sink.clone(), tools.clone(), policy);

        let result = runtime
            .run_agent(
                vec![ChatMessage::user("Summarize README.md")],
                vec![read_file_definition()],
                &CancellationToken::new(),
                4,
            )
            .await
            .unwrap();

        assert_eq!(result.status, RunStatus::Succeeded);
        assert_eq!(result.final_text, "The project readme describes RockCode.");
        assert_eq!(result.executed_tools, 1);
        assert_eq!(tools.calls.load(Ordering::SeqCst), 1);
        let events = sink.events.lock().unwrap();
        assert!(events
            .iter()
            .any(|event| event.contains("\"type\":\"tool.started\"")));
        assert!(events
            .iter()
            .any(|event| event.contains("\"type\":\"tool.succeeded\"")));
    }

    #[tokio::test]
    async fn one_pending_approval_holds_the_entire_tool_batch() {
        let mut batch = read_file_call();
        batch.tool_calls.push(ToolCall {
            id: "call_write_2".to_string(),
            name: "workspace.write_file".to_string(),
            arguments: "{\"path\":\"README.md\",\"content\":\"updated\"}".to_string(),
        });
        let gateway = Arc::new(FakeGateway::new(vec![batch]));
        let sink = Arc::new(RecordingSink::default());
        let tools = Arc::new(FakeTools::new());
        let policy = Arc::new(SequencePolicy(Mutex::new(VecDeque::from([
            ToolDecision::Allow,
            ToolDecision::ApprovalRequired,
        ]))));
        let runtime = Runtime::with_tools(gateway, sink.clone(), tools.clone(), policy);

        let result = runtime
            .run_agent(
                vec![ChatMessage::user("Read and update README")],
                vec![
                    read_file_definition(),
                    ToolDefinition {
                        name: "workspace.write_file".to_string(),
                        description: "Write one file".to_string(),
                        parameters: json!({"type":"object"}),
                    },
                ],
                &CancellationToken::new(),
                2,
            )
            .await
            .unwrap();

        assert_eq!(result.status, RunStatus::WaitingApproval);
        assert_eq!(result.pending_approvals, vec!["call_write_2"]);
        assert_eq!(tools.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            sink.events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| event.contains("tool.approval_required"))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn approval_checkpoint_resumes_once_and_returns_updated_transcript() {
        let gateway = Arc::new(FakeGateway::new(vec![read_file_call(), final_response()]));
        let sink = Arc::new(RecordingSink::default());
        let tools = Arc::new(FakeTools::new());
        let policy = Arc::new(FixedPolicy(ToolDecision::ApprovalRequired));
        let runtime = Runtime::with_tools(gateway, sink, tools.clone(), policy);

        let waiting = runtime
            .run_agent(
                vec![ChatMessage::user("Summarize README")],
                vec![read_file_definition()],
                &CancellationToken::new(),
                4,
            )
            .await
            .unwrap();

        assert_eq!(waiting.status, RunStatus::WaitingApproval);
        let checkpoint = waiting
            .continuation
            .expect("waiting run must carry a checkpoint");
        let serialized = serde_json::to_string(&checkpoint).unwrap();
        let restored: AgentContinuation = serde_json::from_str(&serialized).unwrap();

        let resumed = runtime
            .resume_agent(
                restored,
                vec![("call_read_1".to_string(), ToolDecision::Allow)],
                &CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(resumed.status, RunStatus::Succeeded);
        assert_eq!(resumed.executed_tools, 1);
        assert_eq!(tools.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            resumed
                .messages
                .last()
                .map(|message| message.content.as_str()),
            Some("The project readme describes RockCode.")
        );
    }

    #[tokio::test]
    async fn policy_deny_on_resume_overrides_human_approval() {
        let gateway = Arc::new(FakeGateway::new(vec![read_file_call(), final_response()]));
        let sink = Arc::new(RecordingSink::default());
        let tools = Arc::new(FakeTools::new());
        let policy = Arc::new(SequencePolicy(Mutex::new(VecDeque::from([
            ToolDecision::ApprovalRequired,
            ToolDecision::Deny,
        ]))));
        let runtime = Runtime::with_tools(gateway, sink, tools.clone(), policy);

        let waiting = runtime
            .run_agent(
                vec![ChatMessage::user("Read README")],
                vec![read_file_definition()],
                &CancellationToken::new(),
                4,
            )
            .await
            .unwrap();
        let checkpoint = waiting.continuation.expect("waiting checkpoint expected");

        let resumed = runtime
            .resume_agent(
                checkpoint,
                vec![("call_read_1".to_string(), ToolDecision::Allow)],
                &CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(resumed.status, RunStatus::Succeeded);
        assert_eq!(resumed.executed_tools, 0);
        assert_eq!(tools.calls.load(Ordering::SeqCst), 0);
        assert!(resumed
            .messages
            .iter()
            .any(|message| message.content == "Tool call denied by policy."));
    }

    #[tokio::test]
    async fn approval_resume_requires_a_complete_exact_resolution_set() {
        let gateway = Arc::new(FakeGateway::new(vec![read_file_call()]));
        let sink = Arc::new(RecordingSink::default());
        let tools = Arc::new(FakeTools::new());
        let policy = Arc::new(FixedPolicy(ToolDecision::ApprovalRequired));
        let runtime = Runtime::with_tools(gateway, sink, tools, policy);

        let waiting = runtime
            .run_agent(
                vec![ChatMessage::user("Read README")],
                vec![read_file_definition()],
                &CancellationToken::new(),
                4,
            )
            .await
            .unwrap();
        let checkpoint = waiting.continuation.unwrap();

        assert!(matches!(
            runtime
                .resume_agent(checkpoint, Vec::new(), &CancellationToken::new())
                .await,
            Err(KernelError::Tool)
        ));
    }

    #[tokio::test]
    async fn missing_policy_defaults_to_approval_and_never_executes_tool() {
        let gateway = Arc::new(FakeGateway::new(vec![read_file_call()]));
        let sink = Arc::new(RecordingSink::default());
        let runtime = Runtime::new(gateway, sink.clone());

        let result = runtime
            .run_agent(
                vec![ChatMessage::user("Read README")],
                vec![read_file_definition()],
                &CancellationToken::new(),
                2,
            )
            .await
            .unwrap();

        assert_eq!(result.status, RunStatus::WaitingApproval);
        assert_eq!(result.pending_approvals.len(), 1);
    }

    #[tokio::test]
    async fn schema_invalid_arguments_are_denied_without_execution() {
        let mut invalid_call = read_file_call();
        invalid_call.tool_calls[0].arguments = "{\"path\":42}".to_string();
        let gateway = Arc::new(FakeGateway::new(vec![invalid_call, final_response()]));
        let sink = Arc::new(RecordingSink::default());
        let tools = Arc::new(FakeTools::new());
        let policy = Arc::new(FixedPolicy(ToolDecision::Allow));
        let runtime = Runtime::with_tools(gateway, sink.clone(), tools.clone(), policy);

        let result = runtime
            .run_agent(
                vec![ChatMessage::user("Read README")],
                vec![read_file_definition()],
                &CancellationToken::new(),
                3,
            )
            .await
            .unwrap();

        assert_eq!(result.status, RunStatus::Succeeded);
        assert_eq!(tools.calls.load(Ordering::SeqCst), 0);
        assert!(sink
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.contains("tool.denied")));
    }

    #[tokio::test]
    async fn unknown_tools_are_denied_without_execution() {
        let gateway = Arc::new(FakeGateway::new(vec![read_file_call(), final_response()]));
        let sink = Arc::new(RecordingSink::default());
        let tools = Arc::new(FakeTools::new());
        let policy = Arc::new(FixedPolicy(ToolDecision::Allow));
        let runtime = Runtime::with_tools(gateway, sink.clone(), tools.clone(), policy);

        let result = runtime
            .run_agent(
                vec![ChatMessage::user("Read README")],
                Vec::new(),
                &CancellationToken::new(),
                3,
            )
            .await
            .unwrap();

        assert_eq!(result.status, RunStatus::Succeeded);
        assert_eq!(tools.calls.load(Ordering::SeqCst), 0);
        assert!(sink
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event.contains("tool.denied")));
    }

    #[tokio::test]
    async fn invalid_turn_limit_is_rejected_before_model_call() {
        let gateway = Arc::new(FakeGateway::new(vec![final_response()]));
        let sink = Arc::new(RecordingSink::default());
        let runtime = Runtime::new(gateway, sink);

        assert!(matches!(
            runtime
                .run_agent(Vec::new(), Vec::new(), &CancellationToken::new(), 0)
                .await,
            Err(KernelError::InvalidTurnLimit)
        ));
    }
}
