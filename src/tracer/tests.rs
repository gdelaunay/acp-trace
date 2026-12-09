use serde_json::{Value, json};

use super::*;

const MS: u64 = 1_000_000;

/// A tracer fed one copy per millisecond.
struct Run {
    tracer: Tracer,
    time: u64,
    spans: Vec<Span>,
}

impl Run {
    fn new() -> Self {
        Run {
            tracer: Tracer::default(),
            time: 0,
            spans: vec![],
        }
    }

    fn copy(&mut self, port: Port, message: Value) -> &mut Self {
        self.time += MS;
        let spans = self.tracer.handle(port, self.time, &message);
        self.spans.extend(spans);
        self
    }

    /// Toward the agent.
    fn client(&mut self, message: Value) -> &mut Self {
        self.copy(Port::Client, message)
    }

    /// Toward the client.
    fn agent(&mut self, message: Value) -> &mut Self {
        self.copy(Port::Agent, message)
    }

    fn update(&mut self, session: &str, update: Value) -> &mut Self {
        self.agent(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": session, "update": update } }))
    }

    fn finish(&mut self) -> &mut Self {
        self.time += MS;
        let spans = self.tracer.finish(self.time);
        self.spans.extend(spans);
        self
    }

    fn named(&self, name: &str) -> Vec<&Span> {
        self.spans.iter().filter(|s| s.name == name).collect()
    }

    fn one(&self, name: &str) -> &Span {
        let spans = self.named(name);
        assert_eq!(spans.len(), 1, "one {name}: {:?}", self.spans);
        spans[0]
    }
}

fn request(id: u64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

fn response(id: impl Into<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.into(), "result": result })
}

fn ms(span: &Span) -> u64 {
    (span.end - span.start) / MS
}

#[test]
fn v1_turn_with_a_tool_call_and_a_permission() {
    let mut run = Run::new();
    run.client(request(1, "initialize", json!({ "protocolVersion": 1 })))
        .agent(response(1, json!({ "protocolVersion": 1, "agentInfo": { "name": "claude-agent-acp" } })))
        .client(request(2, "session/new", json!({ "cwd": "/", "mcpServers": [] })))
        .agent(response(2, json!({ "sessionId": "s1", "models": { "currentModelId": "sonnet" } })))
        .client(request(3, "session/prompt", json!({ "sessionId": "s1", "prompt": [] })))
        .update("s1", json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "Hi" } }))
        .update("s1", json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "!" } }))
        .update("s1", json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit", "kind": "edit", "status": "pending" }))
        .agent(request(
            0,
            "session/request_permission",
            json!({ "sessionId": "s1", "toolCall": { "toolCallId": "t1" },
                    "options": [{ "optionId": "yes", "kind": "allow_once" }, { "optionId": "no", "kind": "reject_once" }] }),
        ))
        .client(response(0, json!({ "outcome": { "outcome": "selected", "optionId": "yes" } })))
        .update("s1", json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed" }))
        .update("s1", json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed" })) // late duplicate
        .agent(response(3, json!({ "stopReason": "end_turn", "usage": { "inputTokens": 10, "outputTokens": 5, "totalTokens": 15 } })))
        .finish();

    let session = run.one("acp.session");
    let turn = run.one("acp.turn");
    let tool = run.one("acp.tool_call");
    let permission = run.one("acp.permission");
    assert_eq!(session.service, "claude-agent-acp");
    assert_eq!(session.attributes["acp.session.id"], "s1");
    assert_eq!(session.attributes["acp.session.origin"], "new");
    assert_eq!(session.attributes["acp.protocol.version"], 1);
    assert_eq!(session.attributes["acp.model"], "sonnet");
    assert_eq!(session.parent_id, None);
    assert_eq!(
        ms(session),
        11,
        "from the session/new request to the connection end"
    );

    assert_eq!(turn.parent_id.as_ref(), Some(&session.span_id));
    assert_eq!(ms(turn), 8);
    assert_eq!(turn.attributes["acp.stop_reason"], "end_turn");
    assert_eq!(turn.attributes["acp.usage.inputTokens"], 10);
    assert_eq!(turn.attributes["acp.turn.first_text_ms"], 1.0);

    assert_eq!(tool.parent_id.as_ref(), Some(&turn.span_id));
    assert_eq!(tool.attributes["acp.tool.kind"], "edit");
    assert_eq!(tool.attributes["acp.tool.status"], "completed");
    assert_eq!(ms(tool), 3);

    assert_eq!(permission.parent_id.as_ref(), Some(&tool.span_id));
    assert_eq!(
        permission.attributes["acp.permission.outcome"],
        "allow_once"
    );
    assert_eq!(ms(permission), 1);

    assert!(
        run.spans
            .iter()
            .all(|s| s.trace_id == session.trace_id && !s.error)
    );
    assert!(
        !run.spans
            .iter()
            .any(|s| s.attributes.contains_key("acp.incomplete"))
    );
}

#[test]
fn v2_turn_ends_with_idle_and_tool_calls_upsert() {
    let mut run = Run::new();
    run.client(request(1, "initialize", json!({ "protocolVersion": 2 })))
        .agent(response(1, json!({ "protocolVersion": 2, "info": { "name": "agent-v2" } })))
        .client(request(2, "session/new", json!({ "cwd": "/" })))
        .agent(response(2, json!({ "sessionId": "s1" })))
        .client(request(3, "session/prompt", json!({ "sessionId": "s1", "prompt": [] })))
        .agent(response(3, json!({ "messageId": "u1" }))) // an ack: the turn goes on
        .update("s1", json!({ "sessionUpdate": "state_update", "state": "running" }))
        .update("s1", json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "kind": "read", "status": "in_progress" }))
        .update("s1", json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "failed" }))
        .update("s1", json!({ "sessionUpdate": "agent_message", "messageId": "a1", "content": [] }))
        .update("s1", json!({ "sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn", "usage": { "outputTokens": 7 } }))
        .update("s1", json!({ "sessionUpdate": "state_update", "state": "idle" })); // a repeated snapshot

    let turn = run.one("acp.turn");
    assert_eq!(ms(turn), 6, "from the prompt to idle");
    assert_eq!(turn.attributes["acp.usage.outputTokens"], 7);
    assert_eq!(turn.attributes["acp.turn.first_text_ms"], 5.0);
    let tool = run.one("acp.tool_call");
    assert!(tool.error);
    assert_eq!(tool.attributes["acp.tool.kind"], "read");
    assert_eq!(run.spans.len(), 2, "the session is still open");
    run.finish();
    assert_eq!(run.one("acp.session").service, "agent-v2");
}

#[test]
fn v2_permission_subject_and_cancelled_outcome() {
    let mut run = Run::new();
    run.client(request(1, "session/prompt", json!({ "sessionId": "s1", "prompt": [] })))
        .agent(request(
            7,
            "session/request_permission",
            json!({ "sessionId": "s1", "subject": { "type": "tool_call", "toolCall": { "toolCallId": "t9" } }, "options": [] }),
        ))
        .client(response(7, json!({ "outcome": { "outcome": "cancelled" } })));
    let permission = run.one("acp.permission");
    assert_eq!(permission.attributes["acp.permission.outcome"], "cancelled");
    assert_eq!(
        permission.parent_id.as_ref(),
        Some(&run.tracer.sessions["s1"].turn.as_ref().unwrap().span_id)
    );
}

#[test]
fn attached_mid_connection_sessions_open_on_first_sight() {
    let mut run = Run::new();
    run.update(
        "s1",
        json!({ "sessionUpdate": "state_update", "state": "running" }),
    )
    .update(
        "s1",
        json!({ "sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn" }),
    )
    .client(request(
        5,
        "session/prompt",
        json!({ "sessionId": "s2", "prompt": [] }),
    ))
    .agent(response(5, json!({ "stopReason": "cancelled" })))
    .finish();
    assert_eq!(run.named("acp.turn").len(), 2);
    assert_eq!(run.named("acp.session").len(), 2);
    assert!(
        run.named("acp.session")
            .iter()
            .all(|s| s.service == "acp-agent")
    );
}

#[test]
fn fork_load_resume_and_close() {
    let mut run = Run::new();
    run.client(request(
        1,
        "session/fork",
        json!({ "sessionId": "s1", "cwd": "/" }),
    ))
    .agent(response(1, json!({ "sessionId": "s2" })))
    .client(request(
        2,
        "session/load",
        json!({ "sessionId": "s3", "cwd": "/" }),
    ))
    .agent(
        json!({ "jsonrpc": "2.0", "id": 2, "error": { "code": -32002, "message": "not found" } }),
    )
    .client(request(
        3,
        "session/resume",
        json!({ "sessionId": "s4", "cwd": "/" }),
    ))
    .agent(response(3, json!({})))
    .client(request(4, "session/close", json!({ "sessionId": "s2" })))
    .agent(response(4, json!({})));
    let fork = run.one("acp.session");
    assert_eq!(fork.attributes["acp.session.origin"], "fork");
    assert_eq!(fork.attributes["acp.session.forked_from"], "s1");
    assert_eq!(ms(fork), 7, "from the fork request to the close response");
    run.finish();
    let origins: Vec<&Value> = run
        .named("acp.session")
        .iter()
        .map(|s| &s.attributes["acp.session.origin"])
        .collect();
    assert_eq!(
        origins,
        [&json!("fork"), &json!("resume")],
        "a failed load opens nothing"
    );
}

#[test]
fn connection_end_closes_what_is_open_as_incomplete() {
    let mut run = Run::new();
    run.client(request(
        1,
        "session/prompt",
        json!({ "sessionId": "s1", "prompt": [] }),
    ))
    .update(
        "s1",
        json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "status": "pending" }),
    )
    .agent(request(
        2,
        "session/request_permission",
        json!({ "sessionId": "s1", "toolCall": { "toolCallId": "t1" }, "options": [] }),
    ))
    .finish();
    for name in ["acp.turn", "acp.tool_call", "acp.permission"] {
        assert_eq!(run.one(name).attributes["acp.incomplete"], true, "{name}");
    }
    assert!(
        !run.one("acp.session")
            .attributes
            .contains_key("acp.incomplete")
    );
}

#[test]
fn usage_and_model_updates_land_on_the_session() {
    let mut run = Run::new();
    run.update("s1", json!({ "sessionUpdate": "usage_update", "used": 1200, "size": 200000, "cost": { "amount": 0.25, "currency": "USD" } }))
        .update("s1", json!({ "sessionUpdate": "current_model_update", "currentModelId": "opus" }))
        .update("s1", json!({ "sessionUpdate": "config_option_update", "configOptions": [{ "category": "model", "currentValue": "haiku" }] }))
        .finish();
    let session = run.one("acp.session");
    assert_eq!(session.attributes["acp.context.used"], 1200);
    assert_eq!(session.attributes["acp.context.size"], 200000);
    assert_eq!(session.attributes["acp.cost.amount"], 0.25);
    assert_eq!(session.attributes["acp.model"], "haiku");
}

#[test]
fn error_responses_end_the_turn_as_an_error() {
    let mut run = Run::new();
    run.client(request(
        1,
        "session/prompt",
        json!({ "sessionId": "s1", "prompt": [] }),
    ))
    .agent(json!({ "jsonrpc": "2.0", "id": 1, "error": { "code": -32603, "message": "boom" } }));
    assert!(run.one("acp.turn").error);
}

#[test]
fn model_changes_follow_set_model_and_set_config_option() {
    let mut run = Run::new();
    run.client(request(1, "session/new", json!({ "cwd": "/" })))
        .agent(response(
            1,
            json!({ "sessionId": "s1", "models": { "currentModelId": "opus" } }),
        ))
        .client(request(
            2,
            "session/set_model",
            json!({ "sessionId": "s1", "modelId": "haiku" }),
        ))
        .agent(response(2, json!({})));
    assert_eq!(
        run.tracer.sessions["s1"].span.attributes["acp.model"],
        "haiku"
    );
    run.client(request(
        3,
        "session/set_config_option",
        json!({ "sessionId": "s1", "configId": "model", "value": "sonnet" }),
    ))
    .agent(response(
        3,
        json!({ "configOptions": [{ "category": "model", "currentValue": "sonnet" }] }),
    ))
    .finish();
    assert_eq!(run.one("acp.session").attributes["acp.model"], "sonnet");
}

#[test]
fn a_replay_is_past_work_and_traces_nothing() {
    let mut run = Run::new();
    run.client(request(1, "session/load", json!({ "sessionId": "s1", "cwd": "/" })))
        .update("s1", json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "hi" } }))
        .update("s1", json!({ "sessionUpdate": "tool_call", "toolCallId": "old", "status": "completed" }))
        .update("s1", json!({ "sessionUpdate": "state_update", "state": "idle" }))
        .agent(response(1, json!({})))
        .update("s1", json!({ "sessionUpdate": "tool_call", "toolCallId": "new", "status": "pending" }))
        .update("s1", json!({ "sessionUpdate": "tool_call_update", "toolCallId": "new", "status": "completed" }))
        .finish();
    assert_eq!(run.named("acp.tool_call").len(), 1, "only the live one");
    let session = run.one("acp.session");
    assert_eq!(session.attributes["acp.session.origin"], "load");
    assert_eq!(ms(session), 7, "from the load request");
}

#[test]
fn the_end_of_a_turn_ends_its_tool_calls() {
    let mut run = Run::new();
    run.client(request(
        1,
        "session/prompt",
        json!({ "sessionId": "s1", "prompt": [] }),
    ))
    .update(
        "s1",
        json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "status": "in_progress" }),
    )
    .agent(response(1, json!({ "stopReason": "cancelled" })))
    .update(
        "s1",
        json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed" }),
    ); // too late
    let tool = run.one("acp.tool_call");
    assert_eq!(tool.attributes["acp.incomplete"], true);
    assert_eq!(tool.end, run.one("acp.turn").end, "within its turn");
}

#[test]
fn late_messages_do_not_reopen_a_closed_session() {
    let mut run = Run::new();
    run.client(request(1, "session/new", json!({ "cwd": "/" })))
        .agent(response(1, json!({ "sessionId": "s1" })))
        .client(request(2, "session/close", json!({ "sessionId": "s1" })))
        .agent(response(2, json!({})))
        .update(
            "s1",
            json!({ "sessionUpdate": "usage_update", "used": 1, "size": 2 }),
        )
        .agent(request(
            3,
            "session/request_permission",
            json!({ "sessionId": "s1", "toolCall": { "toolCallId": "t1" }, "options": [] }),
        ))
        .client(response(
            3,
            json!({ "outcome": { "outcome": "cancelled" } }),
        ))
        .finish();
    assert_eq!(run.named("acp.session").len(), 1);
    assert!(run.named("acp.permission").is_empty());
}
