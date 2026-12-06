//! A JSON-RPC endpoint for tests: a local HTTP server that answers each
//! request as a handler says and records every request it receives.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use serde_json::{Value, json};

/// One request that the stub received.
#[derive(Clone, Debug)]
pub struct Request {
    /// The request target: a path, or a whole URL when the stub serves as
    /// a proxy.
    pub target: String,
    /// The JSON-RPC method, or an empty string when the body is not JSON-RPC.
    pub method: String,
    pub params: Value,
}

/// How the stub answers one request.
pub enum Reply {
    /// HTTP 200 with a JSON-RPC result.
    Result(Value),
    /// HTTP 200 with a JSON-RPC error.
    Error(i64, String),
    /// Any status, body and extra headers.
    Http(u16, String, Vec<(String, String)>),
    /// Closes the connection without an answer.
    Close,
}

type Handler = dyn Fn(&Request) -> Reply + Send + Sync;

/// A running stub; it stops when dropped.
pub struct Stub {
    port: u16,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Stub {
    /// Starts a stub that answers with `handler`.
    pub fn start(handler: impl Fn(&Request) -> Reply + Send + Sync + 'static) -> Stub {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a local port is free");
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler: Arc<Handler> = Arc::new(handler);
        let thread = {
            let requests = Arc::clone(&requests);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Ok(stream) = stream {
                        serve(stream, &*handler, &requests);
                    }
                }
            })
        };
        Stub {
            port,
            requests,
            stop,
            thread: Some(thread),
        }
    }

    /// A stub of chain `chain_id` that answers `eth_chainId` and passes
    /// every other request to `handler`.
    pub fn chain(
        chain_id: u64,
        handler: impl Fn(&Request) -> Reply + Send + Sync + 'static,
    ) -> Stub {
        Stub::start(move |request| {
            if request.method == "eth_chainId" {
                Reply::Result(json!(format!("{chain_id:#x}")))
            } else {
                handler(request)
            }
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The URL of the stub.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    /// Every request received so far.
    pub fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }

    /// The JSON-RPC methods received so far, in order.
    pub fn methods(&self) -> Vec<String> {
        self.requests().into_iter().map(|r| r.method).collect()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the accept loop so that it sees the flag.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve(stream: TcpStream, handler: &Handler, requests: &Mutex<Vec<Request>>) {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut target = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    if request_line.starts_with("CONNECT ") {
        // A proxy tunnel: accept it, then serve the request inside it.
        if !skip_headers(&mut reader) {
            return;
        }
        let stream = reader.get_mut();
        if stream
            .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
            .is_err()
        {
            return;
        }
        request_line.clear();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            return;
        }
        let path = request_line.split_whitespace().nth(1).unwrap_or_default();
        target = format!("CONNECT {target} {path}");
    }
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let request = Request {
        target,
        method: parsed["method"].as_str().unwrap_or_default().to_owned(),
        params: parsed["params"].clone(),
    };
    requests.lock().unwrap().push(request.clone());
    let (status, body, headers) = match handler(&request) {
        Reply::Result(result) => (
            200,
            json!({"jsonrpc": "2.0", "id": 1, "result": result}).to_string(),
            Vec::new(),
        ),
        Reply::Error(code, message) => (
            200,
            json!({"jsonrpc": "2.0", "id": 1, "error": {"code": code, "message": message}})
                .to_string(),
            Vec::new(),
        ),
        Reply::Http(status, body, headers) => (status, body, headers),
        Reply::Close => return,
    };
    let mut response = format!(
        "HTTP/1.1 {status} Status\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    response.push_str(&body);
    let mut stream = reader.into_inner();
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// Reads header lines up to the empty line; `false` when the stream ends.
fn skip_headers(reader: &mut BufReader<TcpStream>) -> bool {
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return false;
        }
        if line.trim_end().is_empty() {
            return true;
        }
    }
}

/// A local URL on which nothing listens.
pub fn closed_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a local port is free");
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    format!("http://127.0.0.1:{port}/")
}
