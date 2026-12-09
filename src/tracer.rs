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
struct Open {
    span_id: String,
    parent_id: Option<String>,
    start: u64,
    attributes: Map<String, Value>,
    events: Vec<(&'static str, u64)>,
    error: bool,
}

impl Open {
    fn new(parent_id: Option<&str>, start: u64) -> Self {
        Open {
            span_id: random_id(8),
            parent_id: parent_id.map(String::from),
            start,
            attributes: Map::new(),
            events: vec![],
            error: false,
        }
    }

    fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.attributes.insert(key.into(), value.into());
    }
}

struct Turn {
    open: Open,
    first_text: bool,
}

struct Session {
    trace_id: String,
    open: Open,
    turn: Option<Turn>,
    tools: HashMap<String, Open>,
    ended_tools: HashSet<String>,
}

impl Session {
    /// The span new children go under: the turn in progress, else the session.
    fn current_span(&self) -> &str {
        self.turn
            .as_ref()
            .map_or(&self.open.span_id, |t| &t.open.span_id)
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
    open: Open,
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
    /// Sessions being replayed by `session/load` or `session/resume`: past work, not traced.
    replaying: HashSet<String>,
    /// Sessions ended by `session/close`: late updates do not reopen them.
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
                    out.push(self.permission_answer(permission, message, time));
                }
            }
            (Port::Agent, Some("session/update"), None) => self.update(params, time, &mut out),
            _ => {}
        }
        out
    }

    /// The connection is over: everything still open ends now.
    pub fn finish(&mut self, time: u64) -> Vec<Span> {
        let mut out = vec![];
        let ids: Vec<String> = self.sessions.keys().cloned().collect();
        for id in ids {
            self.end_session(&id, time, &mut out);
        }
        out
    }

    fn client_request(&mut self, method: &str, id: String, params: &Value, time: u64) {
        if !TRACKED.contains(&method) {
            return;
        }
        let session_id = params["sessionId"].as_str().map(String::from);
        if matches!(method, "session/load" | "session/resume")
            && let Some(sid) = &session_id
        {
            self.closed.remove(sid);
            self.replaying.insert(sid.clone());
        }
        if method == "session/prompt"
            && let Some(sid) = &session_id
            && !self.closed.contains(sid)
        {
            let session = self.session(sid, time);
            if session.turn.is_none() {
                start_turn(session, time);
            }
        }
        self.requests.insert(
            id,
            Request {
                method: method.into(),
                session_id,
                model: params["modelId"].as_str().map(String::from),
                time,
            },
        );
    }

    fn response(&mut self, request: Request, message: &Value, time: u64, out: &mut Vec<Span>) {
        let result = &message["result"];
        let failed = message.get("error").is_some();
        let sid = request.session_id.as_deref();
        if let (Some(sid), "session/load" | "session/resume") = (sid, request.method.as_str()) {
            self.replaying.remove(sid);
        }
        match request.method.as_str() {
            "initialize" => {
                self.version = result["protocolVersion"].as_i64();
                self.agent = result["agentInfo"]["name"]
                    .as_str()
                    .or(result["info"]["name"].as_str())
                    .map(String::from);
            }
            "session/new" | "session/fork" | "session/load" | "session/resume" => {
                let created = matches!(request.method.as_str(), "session/new" | "session/fork");
                let Some(id) = (if created {
                    result["sessionId"].as_str()
                } else {
                    sid
                }) else {
                    return;
                };
                if failed {
                    return;
                }
                let version = self.version;
                let session = self.session(id, request.time);
                let origin = request.method.trim_start_matches("session/");
                session
                    .open
                    .attributes
                    .entry("acp.session.origin")
                    .or_insert(json!(origin));
                if request.method == "session/fork"
                    && let Some(source) = sid
                {
                    session.open.set("acp.session.forked_from", source);
                }
                if let Some(version) = version {
                    session.open.set("acp.protocol.version", version);
                }
                if let Some(model) = model_of(result) {
                    session.open.set("acp.model", model);
                }
            }
            "session/prompt" => {
                // v1: the response ends the turn. v2: an ack, without a stop reason.
                let stop = result["stopReason"].as_str();
                if (stop.is_some() || failed)
                    && let Some(sid) = sid
                {
                    let service = self.service();
                    if let Some(session) = self.sessions.get_mut(sid) {
                        out.extend(end_turn(
                            session,
                            &service,
                            time,
                            stop,
                            &result["usage"],
                            failed,
                        ));
                    }
                }
            }
            "session/set_model" | "session/set_config_option" if !failed => {
                let model = model_of(result).map(String::from).or(request.model);
                if let (Some(sid), Some(model)) = (sid, model)
                    && let Some(session) = self.sessions.get_mut(sid)
                {
                    session.open.set("acp.model", model);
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
        let session = self.session(sid, time);
        let parent = tool_id
            .and_then(|t| session.tools.get(t))
            .map_or(session.current_span(), |t| &t.span_id);
        let open = Open::new(Some(parent), time);
        let options = params["options"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|o| {
                Some((
                    o["optionId"].as_str()?.to_string(),
                    o["kind"].as_str()?.to_string(),
                ))
            })
            .collect();
        self.permissions.insert(
            id,
            Permission {
                session_id: sid.into(),
                open,
                options,
            },
        );
    }

    fn permission_answer(&mut self, permission: Permission, message: &Value, time: u64) -> Span {
        let Permission {
            session_id,
            mut open,
            options,
        } = permission;
        let outcome = &message["result"]["outcome"];
        let label = if message.get("error").is_some() {
            open.error = true;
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
        open.set("acp.permission.outcome", label);
        let trace_id = self
            .sessions
            .get(&session_id)
            .map_or_else(|| random_id(16), |s| s.trace_id.clone());
        close(open, &self.service(), &trace_id, "acp.permission", time)
    }

    fn update(&mut self, params: &Value, time: u64, out: &mut Vec<Span>) {
        let (Some(sid), update) = (params["sessionId"].as_str(), &params["update"]) else {
            return;
        };
        if self.replaying.contains(sid) || self.closed.contains(sid) {
            return;
        }
        let service = self.service();
        let session = self.session(sid, time);
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" | "agent_message" => {
                if let Some(turn) = session.turn.as_mut().filter(|t| !t.first_text) {
                    turn.first_text = true;
                    turn.open.events.push(("first_text", time));
                    turn.open.set(
                        "acp.turn.first_text_ms",
                        time.saturating_sub(turn.open.start) as f64 / 1e6,
                    );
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
                    let tool = Open::new(Some(session.current_span()), time);
                    session.tools.insert(id.into(), tool);
                }
                let tool = session.tools.get_mut(id).unwrap();
                if let Some(kind) = update["kind"].as_str() {
                    tool.set("acp.tool.kind", kind);
                }
                if let Some(status @ ("completed" | "failed")) = update["status"].as_str() {
                    let mut tool = session.tools.remove(id).unwrap();
                    session.ended_tools.insert(id.into());
                    tool.set("acp.tool.status", status);
                    tool.error = status == "failed";
                    out.push(close(
                        tool,
                        &service,
                        &session.trace_id,
                        "acp.tool_call",
                        time,
                    ));
                }
            }
            "state_update" => match update["state"].as_str() {
                Some("running" | "requires_action") if session.turn.is_none() => {
                    start_turn(session, time)
                }
                Some("idle") => out.extend(end_turn(
                    session,
                    &service,
                    time,
                    update["stopReason"].as_str(),
                    &update["usage"],
                    false,
                )),
                _ => {}
            },
            "usage_update" => {
                for (key, attribute) in [("used", "acp.context.used"), ("size", "acp.context.size")]
                {
                    if let Some(n) = update[key].as_u64() {
                        session.open.set(attribute, n);
                    }
                }
                if let (Some(amount), Some(currency)) = (
                    update["cost"]["amount"].as_f64(),
                    update["cost"]["currency"].as_str(),
                ) {
                    session.open.set("acp.cost.amount", amount);
                    session.open.set("acp.cost.currency", currency);
                }
            }
            "current_model_update" => {
                if let Some(model) = update["currentModelId"].as_str() {
                    session.open.set("acp.model", model);
                }
            }
            "config_option_update" => {
                if let Some(model) = model_of(update) {
                    session.open.set("acp.model", model);
                }
            }
            _ => {}
        }
    }

    /// A session, opened on first sight if the tap missed its start.
    fn session(&mut self, id: &str, time: u64) -> &mut Session {
        self.sessions.entry(id.to_string()).or_insert_with(|| {
            let mut open = Open::new(None, time);
            open.set("acp.session.id", id);
            Session {
                trace_id: random_id(16),
                open,
                turn: None,
                tools: HashMap::new(),
                ended_tools: HashSet::new(),
            }
        })
    }

    fn end_session(&mut self, id: &str, time: u64, out: &mut Vec<Span>) {
        let Some(mut session) = self.sessions.remove(id) else {
            return;
        };
        let service = self.service();
        let held: Vec<String> = self
            .permissions
            .iter()
            .filter(|(_, p)| p.session_id == id)
            .map(|(k, _)| k.clone())
            .collect();
        for key in held {
            let mut permission = self.permissions.remove(&key).unwrap();
            permission.open.set("acp.incomplete", true);
            out.push(close(
                permission.open,
                &service,
                &session.trace_id,
                "acp.permission",
                time,
            ));
        }
        for (_, mut tool) in session.tools.drain() {
            tool.set("acp.incomplete", true);
            out.push(close(
                tool,
                &service,
                &session.trace_id,
                "acp.tool_call",
                time,
            ));
        }
        if let Some(mut turn) = session.turn.take() {
            turn.open.set("acp.incomplete", true);
            out.push(close(
                turn.open,
                &service,
                &session.trace_id,
                "acp.turn",
                time,
            ));
        }
        out.push(close(
            session.open,
            &service,
            &session.trace_id,
            "acp.session",
            time,
        ));
    }

    fn service(&self) -> String {
        self.agent.clone().unwrap_or_else(|| "acp-agent".into())
    }
}

fn start_turn(session: &mut Session, time: u64) {
    let open = Open::new(Some(&session.open.span_id), time);
    session.turn = Some(Turn {
        open,
        first_text: false,
    });
}

/// Ends the turn, and the tool calls it left open (a cancelled turn may never complete them).
fn end_turn(
    session: &mut Session,
    service: &str,
    time: u64,
    stop: Option<&str>,
    usage: &Value,
    failed: bool,
) -> Vec<Span> {
    let Some(turn) = session.turn.take() else {
        return vec![];
    };
    let mut turn = turn.open;
    let left: Vec<String> = session
        .tools
        .iter()
        .filter(|(_, t)| t.parent_id.as_deref() == Some(&turn.span_id))
        .map(|(id, _)| id.clone())
        .collect();
    let mut out = vec![];
    for id in left {
        let mut tool = session.tools.remove(&id).unwrap();
        session.ended_tools.insert(id);
        tool.set("acp.incomplete", true);
        out.push(close(
            tool,
            service,
            &session.trace_id,
            "acp.tool_call",
            time,
        ));
    }
    if let Some(stop) = stop {
        turn.set("acp.stop_reason", stop);
    }
    for (key, value) in usage.as_object().into_iter().flatten() {
        if value.is_number() {
            turn.set(&format!("acp.usage.{key}"), value.clone());
        }
    }
    turn.error = failed;
    out.push(close(turn, service, &session.trace_id, "acp.turn", time));
    out
}

fn close(open: Open, service: &str, trace_id: &str, name: &'static str, end: u64) -> Span {
    Span {
        service: service.into(),
        trace_id: trace_id.into(),
        span_id: open.span_id,
        parent_id: open.parent_id,
        name,
        start: open.start,
        end,
        attributes: open.attributes,
        events: open.events,
        error: open.error,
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
#[path = "tracer_tests.rs"]
mod tests;
