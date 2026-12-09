// acp-trace: a `read` ACP extension. It reads the copies of the flow on its two ports (stdin, and
// the endpoint in ACP_EXTENSION_AGENT_PORT), writes nothing back, and records spans: JSONL files,
// and OTLP when OTEL_EXPORTER_OTLP_ENDPOINT is set.
mod otlp;
mod span;
mod tracer;

use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::exit;
use std::sync::mpsc::{Sender, channel};
use std::thread;

use span::{Span, now};
use tracer::{Port, Tracer};

enum Event {
    Line(Port, u64, Vec<u8>),
    Closed,
}

fn main() {
    let Some(agent_port) = std::env::var_os("ACP_EXTENSION_AGENT_PORT") else {
        eprintln!("acp-trace: ACP_EXTENSION_AGENT_PORT is not set");
        exit(1);
    };
    let agent_port = match connect(&PathBuf::from(agent_port)) {
        Ok(port) => port,
        Err(error) => {
            eprintln!("acp-trace: cannot connect the agent port: {error}");
            exit(1);
        }
    };

    let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
        .ok()
        .filter(|e| !e.is_empty());
    let exporter = endpoint.as_deref().and_then(|endpoint| {
        otlp::Target::parse(endpoint)
            .map(otlp::Exporter::start)
            .map_err(|e| eprintln!("acp-trace: OTLP disabled, {e}"))
            .ok()
    });
    let dir = trace_dir();
    let otlp = (exporter.as_ref().and(endpoint.as_deref()))
        .map(|endpoint| format!(", and OTLP to {endpoint}"))
        .unwrap_or_default();
    eprintln!("acp-trace: spans to {}{otlp}", dir.display());
    let mut jsonl = Jsonl::new(dir);

    // Readers never wait on the tracer (§8.5): the channel is unbounded.
    let (events, received) = channel();
    read(Port::Client, std::io::stdin(), events.clone());
    read(Port::Agent, agent_port, events);

    let mut tracer = Tracer::default();
    let mut record = |spans: Vec<Span>| {
        for span in spans {
            jsonl.write(&span);
            if let Some(exporter) = &exporter {
                exporter.send(span);
            }
        }
    };
    // One port closed: the connection is over (§10).
    while let Ok(Event::Line(port, time, line)) = received.recv() {
        // Not JSON-RPC, or not ours to read: ignored.
        if let Ok(message) = serde_json::from_slice(&line) {
            record(tracer.handle(port, time, &message));
        }
    }
    record(tracer.finish(now()));
    drop(record);
    if let Some(exporter) = exporter {
        exporter.close();
    }
    exit(0); // the other reader may still be blocked
}

fn read(port: Port, input: impl Read + Send + 'static, events: Sender<Event>) {
    thread::spawn(move || {
        let mut input = BufReader::new(input);
        let mut line = Vec::new();
        loop {
            line.clear();
            match input.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if events.send(Event::Line(port, now(), line.clone())).is_err() {
                        return;
                    }
                }
            }
        }
        let _ = events.send(Event::Closed);
    });
}

#[cfg(windows)]
fn connect(path: &std::path::Path) -> std::io::Result<File> {
    // A named pipe opens like a file.
    fs::OpenOptions::new().read(true).write(true).open(path)
}

#[cfg(unix)]
fn connect(path: &std::path::Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    std::os::unix::net::UnixStream::connect(path)
}

/// ACP_TRACE_DIR, else `~/.acp-trace`.
fn trace_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("ACP_TRACE_DIR").filter(|d| !d.is_empty()) {
        return dir.into();
    }
    let home =
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default();
    PathBuf::from(home).join(".acp-trace")
}

/// One file per connection, created with its first span. Best effort: after an I/O error, spans
/// are no longer written to a file.
struct Jsonl {
    dir: PathBuf,
    file: Option<BufWriter<File>>,
    failed: bool,
}

impl Jsonl {
    fn new(dir: PathBuf) -> Self {
        Jsonl {
            dir,
            file: None,
            failed: false,
        }
    }

    fn write(&mut self, span: &Span) {
        if self.failed {
            return;
        }
        if let Err(error) = self.try_write(span) {
            eprintln!("acp-trace: cannot write to {}: {error}", self.dir.display());
            self.failed = true;
        }
    }

    fn try_write(&mut self, span: &Span) -> std::io::Result<()> {
        if self.file.is_none() {
            fs::create_dir_all(&self.dir)?;
            let name = format!("{}-{}.jsonl", now() / 1_000_000, std::process::id());
            self.file = Some(BufWriter::new(File::create(self.dir.join(name))?));
        }
        let file = self.file.as_mut().unwrap();
        writeln!(file, "{}", span.to_jsonl())?;
        file.flush()
    }
}
