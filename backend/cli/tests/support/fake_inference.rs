//! A fake inference API for `dotc` process tests, answering every request on a loopback port with
//! one scripted answer and recording each request line.

use std::{
    io::{BufRead, BufReader, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use serde_json::json;

/// A running fake, stopped on drop.
pub struct FakeInference {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    authorizations: Arc<Mutex<Vec<Option<String>>>>,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeInference {
    /// Serves a successful model listing of `routes`.
    pub fn with_routes(routes: &[&str]) -> Self {
        let models = routes
            .iter()
            .map(|route| json!({ "id": route, "object": "model", "created": 0 }))
            .collect::<Vec<_>>();
        Self::answering(
            200,
            &json!({ "object": "list", "data": models }).to_string(),
        )
    }

    /// Answers every request with `status` and `body`.
    pub fn answering(status: u16, body: &str) -> Self {
        Self::with_answer(status, "", body)
    }

    /// Redirects a caller to another HTTP endpoint.
    pub fn redirecting(location: &str) -> Self {
        Self::with_answer(302, &format!("Location: {location}\r\n"), "")
    }

    fn with_answer(status: u16, headers: &str, body: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake inference API");
        let address = listener.local_addr().expect("fake inference address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let authorizations = Arc::new(Mutex::new(Vec::new()));
        let stopped = Arc::new(AtomicBool::new(false));
        let response = format!(
            "HTTP/1.1 {status} Scripted\r\n{headers}Content-Type: application/json\r\nContent-Length: \
             {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );

        let thread = thread::spawn({
            let requests = requests.clone();
            let authorizations = authorizations.clone();
            let stopped = stopped.clone();
            move || {
                for stream in listener.incoming() {
                    if stopped.load(Ordering::SeqCst) {
                        return;
                    }
                    let stream = stream.expect("accept fake inference connection");
                    answer(stream, &response, &requests, &authorizations);
                }
            }
        });

        Self {
            address,
            requests,
            authorizations,
            stopped,
            thread: Some(thread),
        }
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The origin a client is pointed at.
    pub fn origin(&self) -> String {
        format!("http://{}", self.address)
    }

    /// The OpenAI-compatible base URL a coding agent receives.
    pub fn base_url(&self) -> String {
        format!("{}/v1", self.origin())
    }

    /// The request lines received so far, in order.
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("requests").clone()
    }

    /// The authorization headers seen on those requests.
    pub fn authorizations(&self) -> Vec<Option<String>> {
        self.authorizations.lock().expect("authorizations").clone()
    }
}

impl Drop for FakeInference {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        // Wakes the blocking accept so the thread sees the stop.
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Reads one request head, records its request line and writes `response`.
fn answer(
    stream: TcpStream,
    response: &str,
    requests: &Mutex<Vec<String>>,
    authorizations: &Mutex<Vec<Option<String>>>,
) {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    reader
        .read_line(&mut request_line)
        .expect("read request line");

    let mut authorization = None;
    let mut header = String::new();
    while reader.read_line(&mut header).expect("read header") > 0 && header != "\r\n" {
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("authorization")
        {
            authorization = Some(value.trim().to_owned());
        }
        header.clear();
    }

    // Recorded before answering, so a client that got its answer sees its request recorded.
    authorizations
        .lock()
        .expect("authorizations")
        .push(authorization);
    requests
        .lock()
        .expect("requests")
        .push(request_line.trim_end().to_owned());
    reader
        .get_mut()
        .write_all(response.as_bytes())
        .expect("write fake inference response");
}
