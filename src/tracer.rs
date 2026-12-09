// Spans from the copies of the flow, as a pure function of the messages and their arrival times.
// Version-agnostic: v1 ends a turn with the `session/prompt` response, v2 with `state_update`
// `idle`; both are read, whatever was negotiated, so a tap attached mid-connection still traces.
use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::span::{Span, random_id};

/// The port a copy arrived on (spec §7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Port {
    /// Copies of messages travelling toward the agent.
    Client,
    /// Copies of messages travelling toward the client.
    Agent,
}

/// A span not ended yet.
struct OpenSpan {
    span_id: String,
    parent_id: Option<String>,
    start: u64,
    attributes: Map<String, Value>,
    error: bool,
}

impl OpenSpan {
    fn new(parent_id: Option<&str>, start: u64) -> Self {
        OpenSpan {
            span_id: random_id(8),
            parent_id: parent_id.map(String::from),
            start,
            attributes: Map::new(),
            error: false,
        }
    }

    fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.attributes.insert(key.into(), value.into());
    }
}

/// One trace: the session span and what is open under it.
struct Session {
    trace_id: String,
    span: OpenSpan,
    turn: Option<OpenSpan>,
    tools: HashMap<String, OpenSpan>,
    ended_tools: HashSet<String>,
}

impl Session {
    fn new(id: &str, start: u64) -> Self {
        let mut span = OpenSpan::new(None, start);
        span.set("acp.session.id", id);
        Session {
            trace_id: random_id(16),
            span,
            turn: None,
            tools: HashMap::new(),
            ended_tools: HashSet::new(),
        }
    }

    /// The span new children go under: the turn in progress, else the session.
    fn current_span(&self) -> &str {
        self.turn.as_ref().unwrap_or(&self.span).span_id.as_str()
    }

    /// A span of this trace, ended.
    fn close(&self, span: OpenSpan, name: &'static str, end: u64) -> Span {
        finished(&self.trace_id, span, name, end)
    }

    fn start_turn(&mut self, time: u64) {
        self.turn = Some(OpenSpan::new(Some(&self.span.span_id), time));
    }

    /// Ends the turn, and the tool calls it left open (a cancelled turn may never complete them).
    fn end_turn(
        &mut self,
        time: u64,
        stop: Option<&str>,
        usage: &Value,
        failed: bool,
    ) -> Vec<Span> {
        let Some(mut turn) = self.turn.take() else {
            return vec![];
        };
        let left: Vec<String> = self
            .tools
            .iter()
            .filter(|(_, t)| t.parent_id.as_deref() == Some(&turn.span_id))
            .map(|(id, _)| id.clone())
            .collect();
        let mut out: Vec<Span> = left
            .into_iter()
            .map(|id| self.end_tool(&id, None, time))
            .collect();
        if let Some(stop) = stop {
            turn.set("acp.stop_reason", stop);
        }
        for (key, value) in usage.as_object().into_iter().flatten() {
            if value.is_number() {
                turn.set(&format!("acp.usage.{key}"), value.clone());
            }
        }
        turn.error = failed;
        out.push(self.close(turn, "acp.turn", time));
        out
    }

    /// Ends an open tool call: with its final status, or incomplete.
    fn end_tool(&mut self, id: &str, status: Option<&str>, time: u64) -> Span {
        let mut tool = self.tools.remove(id).expect("an open tool call");
        self.ended_tools.insert(id.into());
        match status {
            Some(status) => {
                tool.set("acp.tool.status", status);
                tool.error = status == "failed";
            }
            None => tool.set("acp.incomplete", true),
        }
        self.close(tool, "acp.tool_call", time)
    }

    /// The session ends: what is still open ends with it, incomplete.
    fn end(mut self, time: u64) -> Vec<Span> {
        let ids: Vec<String> = self.tools.keys().cloned().collect();
        let mut out: Vec<Span> = ids.iter().map(|id| self.end_tool(id, None, time)).collect();
        if let Some(mut turn) = self.turn.take() {
            turn.set("acp.incomplete", true);
            out.push(self.close(turn, "acp.turn", time));
        }
        out.push(finished(&self.trace_id, self.span, "acp.session", time));
        out
    }
}

/// An ended span. The tracer fills in the service.
fn finished(trace_id: &str, span: OpenSpan, name: &'static str, end: u64) -> Span {
    Span {
        service: String::new(),
        trace_id: trace_id.into(),
        span_id: span.span_id,
        parent_id: span.parent_id,
        name,
        start: span.start,
        end,
        attributes: span.attributes,
        error: span.error,
    }
}

/// A client request, until its response.
struct Request {
    method: String,
    session_id: Option<String>,
    /// `session/set_model`: the model asked for.
    model: Option<String>,
    time: u64,
}

/// An agent's permission request, until the client's (or an `act` extension's) answer.
struct Permission {
    session_id: String,
    span: OpenSpan,
    /// optionId -> kind (`allow_once`, `reject_always`…).
    options: HashMap<String, String>,
}

#[derive(Default)]
pub struct Tracer {
    agent: Option<String>,
    version: Option<i64>,
    requests: HashMap<String, Request>,
    permissions: HashMap<String, Permission>,
    sessions: HashMap<String, Session>,
    /// Sessions under `session/load` or `session/resume` until the response: what they replay
    /// is past work, not traced.
    replaying: HashSet<String>,
    /// Sessions ended by `session/close`: late messages do not reopen them.
    closed: HashSet<String>,
}

const TRACKED: [&str; 9] = [
    "initialize",
    "session/new",
    "session/load",
    "session/resume",
    "session/fork",
    "session/prompt",
    "session/close",
    "session/set_model",
    "session/set_config_option",
];

impl Tracer {
    /// One copy, received at `time` (Unix ns). Returns the spans it ended.
    pub fn handle(&mut self, port: Port, time: u64, message: &Value) -> Vec<Span> {
        let mut out = vec![];
        let method = message.get("method").and_then(Value::as_str);
        let id = message
            .get("id")
            .filter(|id| !id.is_null())
            .map(Value::to_string);
        let params = &message["params"];
        match (port, method, id) {
            (Port::Client, Some(method), Some(id)) => self.client_request(method, id, params, time),
            (Port::Agent, None, Some(id)) => {
                if let Some(request) = self.requests.remove(&id) {
                    self.response(request, message, time, &mut out);
                }
            }
            (Port::Agent, Some("session/request_permission"), Some(id)) => {
                self.permission_request(id, params, time)
            }
            (Port::Client, None, Some(id)) => {
                if let Some(permission) = self.permissions.remove(&id) {
                    out.extend(self.permission_answer(permission, message, time));
                }
            }
            (Port::Agent, Some("session/update"), None) => self.update(params, time, &mut out),
            _ => {}
        }
        self.stamp(out)
    }

    /// The connection is over: everything still open ends now.
    pub fn finish(&mut self, time: u64) -> Vec<Span> {
        let mut out = vec![];
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        for id in ids {
            self.end_session(&id, time, &mut out);
        }
        self.stamp(out)
    }

    /// The service of every span: the agent, as it names itself in `initialize`.
    fn stamp(&self, mut spans: Vec<Span>) -> Vec<Span> {
        let service = self.agent.as_deref().unwrap_or("acp-agent");
        for span in &mut spans {
            span.service = service.into();
        }
        spans
    }

    fn client_request(&mut self, method: &str, id: String, params: &Value, time: u64) {
        if !TRACKED.contains(&method) {
            return;
        }
        let session_id = params["sessionId"].as_str().map(String::from);
        if let Some(sid) = &session_id {
            match method {
                "session/load" | "session/resume" => {
                    self.closed.remove(sid);
                    self.replaying.insert(sid.clone());
                }
                "session/prompt" => {
                    if let Some(session) = self.live_session(sid, time)
                        && session.turn.is_none()
                    {
                        session.start_turn(time);
                    }
                }
                _ => {}
            }
        }
        let model = params["modelId"].as_str().map(String::from);
        let request = Request {
            method: method.into(),
            session_id,
            model,
            time,
        };
        self.requests.insert(id, request);
    }

    fn response(&mut self, request: Request, message: &Value, time: u64, out: &mut Vec<Span>) {
        let result = &message["result"];
        let failed = message.get("error").is_some();
        let sid = request.session_id.as_deref();
        let method = request.method.as_str();
        if let (Some(sid), "session/load" | "session/resume") = (sid, method) {
            self.replaying.remove(sid);
        }
        match method {
            "initialize" => {
                self.version = result["protocolVersion"].as_i64();
                self.agent = result["agentInfo"]["name"]
                    .as_str()
                    .or(result["info"]["name"].as_str())
                    .map(String::from);
            }
            "session/new" | "session/fork" | "session/load" | "session/resume" if !failed => {
                let id = match method {
                    "session/new" | "session/fork" => result["sessionId"].as_str(),
                    _ => sid,
                };
                let Some(id) = id else { return };
                let version = self.version;
                let session = self.session(id, request.time);
                let origin = method.trim_start_matches("session/");
                session
                    .span
                    .attributes
                    .entry("acp.session.origin")
                    .or_insert(json!(origin));
                if let (Some(source), "session/fork") = (sid, method) {
                    session.span.set("acp.session.forked_from", source);
                }
                if let Some(version) = version {
                    session.span.set("acp.protocol.version", version);
                }
                if let Some(model) = model_of(result) {
                    session.span.set("acp.model", model);
                }
            }
            "session/prompt" => {
                // v1: the response ends the turn. v2: an ack, without a stop reason.
                let stop = result["stopReason"].as_str();
                if (stop.is_some() || failed)
                    && let Some(session) = sid.and_then(|sid| self.sessions.get_mut(sid))
                {
                    out.extend(session.end_turn(time, stop, &result["usage"], failed));
                }
            }
            "session/set_model" | "session/set_config_option" if !failed => {
                let model = model_of(result).map(String::from).or(request.model);
                if let (Some(model), Some(session)) =
                    (model, sid.and_then(|sid| self.sessions.get_mut(sid)))
                {
                    session.span.set("acp.model", model);
                }
            }
            "session/close" if !failed => {
                if let Some(sid) = sid {
                    self.end_session(sid, time, out);
                    self.closed.insert(sid.into());
                }
            }
            _ => {}
        }
    }

    fn permission_request(&mut self, id: String, params: &Value, time: u64) {
        let Some(sid) = params["sessionId"].as_str() else {
            return;
        };
        let tool_call = if params["toolCall"].is_object() {
            &params["toolCall"]
        } else {
            &params["subject"]["toolCall"]
        };
        let tool_id = tool_call["toolCallId"].as_str();
        let Some(session) = self.live_session(sid, time) else {
            return;
        };
        let parent = tool_id
            .and_then(|t| session.tools.get(t))
            .map_or(session.current_span(), |t| &t.span_id);
        let span = OpenSpan::new(Some(parent), time);
        let options = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| Some((o["optionId"].as_str()?.into(), o["kind"].as_str()?.into())))
            .collect();
        let permission = Permission {
            session_id: sid.into(),
            span,
            options,
        };
        self.permissions.insert(id, permission);
    }

    fn permission_answer(
        &self,
        permission: Permission,
        message: &Value,
        time: u64,
    ) -> Option<Span> {
        let Permission {
            session_id,
            mut span,
            options,
        } = permission;
        let outcome = &message["result"]["outcome"];
        let label = if message.get("error").is_some() {
            span.error = true;
            "error".to_string()
        } else if outcome["outcome"] == "selected" {
            let option = outcome["optionId"].as_str().unwrap_or_default();
            options
                .get(option)
                .cloned()
                .unwrap_or_else(|| "selected".into())
        } else {
            outcome["outcome"].as_str().unwrap_or("unknown").to_string()
        };
        span.set("acp.permission.outcome", label);
        Some(
            self.sessions
                .get(&session_id)?
                .close(span, "acp.permission", time),
        )
    }

    fn update(&mut self, params: &Value, time: u64, out: &mut Vec<Span>) {
        let (Some(sid), update) = (params["sessionId"].as_str(), &params["update"]) else {
            return;
        };
        let Some(session) = self.live_session(sid, time) else {
            return;
        };
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" | "agent_message" => {
                if let Some(turn) = session.turn.as_mut()
                    && !turn.attributes.contains_key("acp.turn.first_text_ms")
                {
                    let delay = time.saturating_sub(turn.start) as f64 / 1e6;
                    turn.set("acp.turn.first_text_ms", delay);
                }
            }
            "tool_call" | "tool_call_update" => {
                let Some(id) = update["toolCallId"].as_str() else {
                    return;
                };
                if session.ended_tools.contains(id) {
                    return;
                }
                if !session.tools.contains_key(id) {
                    let tool = OpenSpan::new(Some(session.current_span()), time);
                    session.tools.insert(id.into(), tool);
                }
                if let Some(kind) = update["kind"].as_str() {
                    session
                        .tools
                        .get_mut(id)
                        .unwrap()
                        .set("acp.tool.kind", kind);
                }
                if let Some(status @ ("completed" | "failed")) = update["status"].as_str() {
                    out.push(session.end_tool(id, Some(status), time));
                }
            }
            "state_update" => match update["state"].as_str() {
                Some("running" | "requires_action") if session.turn.is_none() => {
                    session.start_turn(time)
                }
                Some("idle") => {
                    let stop = update["stopReason"].as_str();
                    out.extend(session.end_turn(time, stop, &update["usage"], false));
                }
                _ => {}
            },
            "usage_update" => {
                for (key, attribute) in [("used", "acp.context.used"), ("size", "acp.context.size")]
                {
                    if let Some(n) = update[key].as_u64() {
                        session.span.set(attribute, n);
                    }
                }
                let cost = &update["cost"];
                if let (Some(amount), Some(currency)) =
                    (cost["amount"].as_f64(), cost["currency"].as_str())
                {
                    session.span.set("acp.cost.amount", amount);
                    session.span.set("acp.cost.currency", currency);
                }
            }
            "current_model_update" => {
                if let Some(model) = update["currentModelId"].as_str() {
                    session.span.set("acp.model", model);
                }
            }
            "config_option_update" => {
                if let Some(model) = model_of(update) {
                    session.span.set("acp.model", model);
                }
            }
            _ => {}
        }
    }

    /// A session, opened on first sight if the tap missed its start.
    fn session(&mut self, id: &str, time: u64) -> &mut Session {
        self.sessions
            .entry(id.to_string())
            .or_insert_with(|| Session::new(id, time))
    }

    /// A session doing live work: not replaying, not closed.
    fn live_session(&mut self, id: &str, time: u64) -> Option<&mut Session> {
        if self.replaying.contains(id) || self.closed.contains(id) {
            return None;
        }
        Some(self.session(id, time))
    }

    fn end_session(&mut self, id: &str, time: u64, out: &mut Vec<Span>) {
        let Some(session) = self.sessions.remove(id) else {
            return;
        };
        let held: Vec<String> = self
            .permissions
            .iter()
            .filter(|(_, p)| p.session_id == id)
            .map(|(key, _)| key.clone())
            .collect();
        for key in held {
            let mut span = self.permissions.remove(&key).unwrap().span;
            span.set("acp.incomplete", true);
            out.push(session.close(span, "acp.permission", time));
        }
        out.extend(session.end(time));
    }
}

/// The current model, from the legacy `models` state or the `model` config option.
fn model_of(source: &Value) -> Option<&str> {
    source["models"]["currentModelId"].as_str().or_else(|| {
        source["configOptions"]
            .as_array()?
            .iter()
            .find(|o| o["category"] == "model")?["currentValue"]
            .as_str()
    })
}

#[cfg(test)]
mod tests;
