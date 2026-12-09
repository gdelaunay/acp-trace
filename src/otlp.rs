// OTLP/HTTP JSON export, without an SDK: batches of spans POSTed to `<endpoint>/v1/traces`, from
// a background thread. Plain `http://` only, as local collectors take it. The queue is bounded:
// a slow or absent collector loses spans, never stalls the reading of the flow.
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, channel, sync_channel};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::span::Span;

const QUEUE: usize = 4096;
const BATCH: usize = 512;
const TIMEOUT: Duration = Duration::from_secs(2);
/// How long the exit waits for what is still queued.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Exporter {
    queue: SyncSender<Span>,
    done: Receiver<()>,
    dropped: AtomicUsize,
}

/// Where to POST: host, port, path.
#[derive(Debug, PartialEq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Target {
    /// From `OTEL_EXPORTER_OTLP_ENDPOINT` (`http://host:port[/base]`).
    pub fn parse(endpoint: &str) -> Result<Target, String> {
        let rest = endpoint
            .strip_prefix("http://")
            .ok_or_else(|| format!("only http:// endpoints are supported: {endpoint}"))?;
        let (authority, base) = rest.split_once('/').map_or((rest, ""), |(a, b)| (a, b));
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (
                host,
                port.parse()
                    .map_err(|_| format!("bad port in {endpoint}"))?,
            ),
            None => (authority, 80),
        };
        if host.is_empty() {
            return Err(format!("no host in {endpoint}"));
        }
        let base = base.trim_end_matches('/');
        let path = if base.is_empty() {
            "/v1/traces".into()
        } else {
            format!("/{base}/v1/traces")
        };
        Ok(Target {
            host: host.into(),
            port,
            path,
        })
    }
}

impl Exporter {
    pub fn start(target: Target) -> Exporter {
        let (queue, spans) = sync_channel(QUEUE);
        let (finished, done) = channel();
        thread::spawn(move || {
            run(&target, &spans);
            let _ = finished.send(());
        });
        Exporter {
            queue,
            done,
            dropped: AtomicUsize::new(0),
        }
    }

    pub fn send(&self, span: Span) {
        if let Err(TrySendError::Full(_)) = self.queue.try_send(span) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Exports what is queued, for `CLOSE_TIMEOUT` at most.
    pub fn close(self) {
        let dropped = self.dropped.load(Ordering::Relaxed);
        if dropped > 0 {
            eprintln!("acp-trace: OTLP queue full, {dropped} spans dropped");
        }
        drop(self.queue);
        if self.done.recv_timeout(CLOSE_TIMEOUT).is_err() {
            eprintln!("acp-trace: OTLP export still pending at exit, abandoned");
        }
    }
}

fn run(target: &Target, spans: &Receiver<Span>) {
    while let Ok(first) = spans.recv() {
        let mut batch = vec![first];
        while batch.len() < BATCH {
            match spans.try_recv() {
                Ok(span) => batch.push(span),
                Err(_) => break,
            }
        }
        if let Err(error) = post(target, &body(&batch)) {
            eprintln!(
                "acp-trace: OTLP export failed, {} spans lost: {error}",
                batch.len()
            );
        }
    }
}

/// An `ExportTraceServiceRequest`: one resource per agent.
pub fn body(spans: &[Span]) -> Value {
    let mut services: Vec<&str> = spans.iter().map(|s| s.service.as_str()).collect();
    services.sort_unstable();
    services.dedup();
    let resource_spans: Vec<Value> = services
        .into_iter()
        .map(|service| {
            json!({
                "resource": { "attributes": [{ "key": "service.name", "value": { "stringValue": service } }] },
                "scopeSpans": [{
                    "scope": { "name": "acp-trace", "version": env!("CARGO_PKG_VERSION") },
                    "spans": spans.iter().filter(|s| s.service == service).map(Span::to_otlp).collect::<Vec<_>>(),
                }],
            })
        })
        .collect();
    json!({ "resourceSpans": resource_spans })
}

fn post(target: &Target, body: &Value) -> Result<(), String> {
    let body = body.to_string();
    let mut stream = connect(target)?;
    stream
        .set_read_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    let request = format!(
        "POST {} HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        target.path,
        target.host,
        target.port,
        body.len(),
        body
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut status = [0u8; 12]; // "HTTP/1.1 200"
    stream.read_exact(&mut status).map_err(|e| e.to_string())?;
    let code = String::from_utf8_lossy(&status[9..12]).to_string();
    if code.starts_with('2') {
        Ok(())
    } else {
        Err(format!("HTTP {code}"))
    }
}

/// Each resolved address in turn: `localhost` may resolve to `::1` first while the collector
/// listens on IPv4 only.
fn connect(target: &Target) -> Result<TcpStream, String> {
    let mut last = "no address".to_string();
    for address in (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
    {
        match TcpStream::connect_timeout(&address, TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = error.to_string(),
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    use serde_json::{Map, json};

    use super::*;

    fn span(service: &str, name: &'static str) -> Span {
        Span {
            service: service.into(),
            trace_id: "0".repeat(32),
            span_id: "1".repeat(16),
            parent_id: None,
            name,
            start: 1,
            end: 2,
            attributes: Map::from_iter([
                ("acp.model".into(), json!("sonnet")),
                ("acp.usage.inputTokens".into(), json!(10)),
            ]),
            events: vec![],
            error: false,
        }
    }

    #[test]
    fn parses_endpoints() {
        let target = |host: &str, port, path: &str| {
            Ok(Target {
                host: host.into(),
                port,
                path: path.into(),
            })
        };
        assert_eq!(
            Target::parse("http://localhost:4318"),
            target("localhost", 4318, "/v1/traces")
        );
        assert_eq!(
            Target::parse("http://collector/otlp/"),
            target("collector", 80, "/otlp/v1/traces")
        );
        assert!(Target::parse("https://collector:4318").is_err());
        assert!(Target::parse("http://:4318").is_err());
    }

    #[test]
    fn one_resource_per_agent() {
        let body = body(&[
            span("b", "acp.turn"),
            span("a", "acp.session"),
            span("b", "acp.tool_call"),
        ]);
        let resources = body["resourceSpans"].as_array().unwrap();
        assert_eq!(resources.len(), 2);
        assert_eq!(
            resources[1]["resource"]["attributes"][0]["value"]["stringValue"],
            "b"
        );
        let spans = &resources[1]["scopeSpans"][0]["spans"];
        assert_eq!(spans.as_array().unwrap().len(), 2);
        assert_eq!(
            spans[0]["attributes"][0],
            json!({ "key": "acp.model", "value": { "stringValue": "sonnet" } })
        );
        assert_eq!(
            spans[0]["attributes"][1]["value"],
            json!({ "intValue": "10" })
        );
        assert_eq!(spans[0]["startTimeUnixNano"], "1");
    }

    #[test]
    fn posts_to_a_collector() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let collector = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            (&stream)
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            (head, serde_json::from_slice::<Value>(&body).unwrap())
        });
        let exporter = Exporter::start(Target {
            host: "127.0.0.1".into(),
            port,
            path: "/v1/traces".into(),
        });
        exporter.send(span("agent", "acp.turn"));
        exporter.close();
        let (head, body) = collector.join().unwrap();
        assert!(head.starts_with("POST /v1/traces HTTP/1.1\r\n"), "{head}");
        assert_eq!(
            body["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["name"],
            "acp.turn"
        );
    }

    #[test]
    fn an_absent_collector_loses_spans_without_blocking() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port(); // closed again
        let exporter = Exporter::start(Target {
            host: "127.0.0.1".into(),
            port,
            path: "/v1/traces".into(),
        });
        exporter.send(span("agent", "acp.turn"));
        exporter.close();
    }
}
