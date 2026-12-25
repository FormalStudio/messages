//! A scripted HTTP/1.1 server on localhost for tests of the HTTP clients.

use std::sync::Arc;

use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    /// Path and query as sent.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Which connection it came over, counted from 0.
    pub connection: usize,
}

/// What the app reads, `*` for one segment. The server takes its queries as POSTs, and some
/// of its GETs do something, so nothing else counts as a read.
const READS: [(&str, &str); 12] = [
    ("GET", "server/info"),
    ("GET", "server/statistics/totals"),
    ("GET", "contact"),
    ("GET", "chat/*"),
    ("GET", "chat/*/message"),
    ("GET", "chat/*/icon"),
    ("GET", "message/schedule"),
    ("GET", "attachment/*/download"),
    ("GET", "handle/*/focus"),
    ("POST", "chat/query"),
    ("POST", "message/query"),
    ("POST", "handle/query"),
];

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
    }

    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }

    pub fn reads(&self) -> bool {
        let Some(path) = self.path().strip_prefix("/api/v1/") else { return false };
        let matches = |route: &str| {
            route.split('/').count() == path.split('/').count()
                && route.split('/').zip(path.split('/')).all(|(route, sent)| route == "*" || route == sent)
        };
        self.header("upgrade").is_none() && READS.iter().any(|(method, route)| *method == self.method && matches(route))
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    pub location: Option<String>,
    /// How much of the body is announced and never comes.
    pub missing: usize,
    /// Keeps the connection open and says nothing.
    pub silent: bool,
    /// The server's clock, as an HTTP date.
    pub date: Option<String>,
}

impl Response {
    pub fn json(status: u16, value: serde_json::Value) -> Self {
        Response { content_type: "application/json", ..Self::bytes(status, value.to_string().as_bytes()) }
    }

    pub fn bytes(status: u16, body: &[u8]) -> Self {
        Response {
            status,
            content_type: "application/octet-stream",
            body: body.to_vec(),
            location: None,
            missing: 0,
            silent: false,
            date: None,
        }
    }

    /// Hangs up without answering.
    pub fn lost() -> Self {
        Self::bytes(0, b"")
    }

    pub fn never() -> Self {
        Response { silent: true, ..Self::lost() }
    }

    pub fn redirect(status: u16, to: &str) -> Self {
        Response { location: Some(to.to_owned()), ..Self::bytes(status, b"") }
    }

    /// Hangs up halfway through the body.
    pub fn cut_short(self) -> Self {
        Response { missing: 100, ..self }
    }
}

pub struct Server {
    pub url: String,
    pub requests: Arc<Mutex<Vec<Request>>>,
}

/// Answers every request with `answer`, one connection per request, and records what was sent.
pub async fn serve(answer: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Server {
    listen(false, answer).await
}

/// As `serve`, with every connection left open for the next request, as the real server does.
pub async fn serve_kept_alive(answer: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Server {
    listen(true, answer).await
}

async fn listen(keep_alive: bool, answer: impl Fn(&Request) -> Response + Send + Sync + 'static) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests: Arc<Mutex<Vec<Request>>> = Arc::default();
    let log = requests.clone();
    let answer = Arc::new(answer);
    tokio::spawn(async move {
        for connection in 0.. {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let (log, answer) = (log.clone(), answer.clone());
            tokio::spawn(async move {
                while let Some(request) = read_request(&mut socket, connection).await {
                    let response = answer(&request);
                    log.lock().push(request);
                    if response.silent {
                        std::future::pending::<()>().await;
                    }
                    if response.status == 0 {
                        return;
                    }
                    let head = format!(
                        "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}{}{}\r\n",
                        response.status,
                        response.content_type,
                        response.body.len() + response.missing,
                        response.location.map(|to| format!("Location: {to}\r\n")).unwrap_or_default(),
                        response.date.map(|date| format!("Date: {date}\r\n")).unwrap_or_default(),
                        if keep_alive { "" } else { "Connection: close\r\n" }
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&response.body).await;
                    if !keep_alive || response.missing > 0 {
                        let _ = socket.shutdown().await;
                        return;
                    }
                }
            });
        }
    });
    Server { url, requests }
}

async fn read_request(socket: &mut TcpStream, connection: usize) -> Option<Request> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = socket.read(&mut chunk).await.ok().filter(|read| *read > 0)?;
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("").to_owned();
    let target = first.next().unwrap_or("/").to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let length = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    while buffer.len() < header_end + length {
        match socket.read(&mut chunk).await.ok()? {
            0 => break,
            read => buffer.extend_from_slice(&chunk[..read]),
        }
    }
    Some(Request { method, target, headers, body: buffer[header_end..].to_vec(), connection })
}

/// Stands in front of the real server at `upstream`, plain http, and lets through only what
/// reads. The rest is refused here, a WebSocket too, and `requests` has all of it.
pub async fn read_only(upstream: &str) -> Server {
    let host = upstream.strip_prefix("http://").expect("a server without TLS").trim_end_matches('/').to_owned();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests: Arc<Mutex<Vec<Request>>> = Arc::default();
    let log = requests.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let (log, host) = (log.clone(), host.clone());
            tokio::spawn(async move {
                let Some(request) = read_request(&mut socket, 0).await else { return };
                let reads = request.reads();
                log.lock().push(request.clone());
                if !reads {
                    let _ = socket.write_all(b"HTTP/1.1 403 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                    return;
                }
                let Ok(mut server) = TcpStream::connect(&host).await else { return };
                let mut head = format!("{} {} HTTP/1.1\r\n", request.method, request.target);
                for (key, value) in &request.headers {
                    match key.to_ascii_lowercase().as_str() {
                        "host" => head += &format!("Host: {host}\r\n"),
                        // One request per connection, so that none goes by unseen.
                        "connection" => {}
                        _ => head += &format!("{key}: {value}\r\n"),
                    }
                }
                head += "Connection: close\r\n\r\n";
                if server.write_all(head.as_bytes()).await.is_ok() && server.write_all(&request.body).await.is_ok() {
                    let _ = tokio::io::copy(&mut server, &mut socket).await;
                }
            });
        }
    });
    Server { url, requests }
}

/// A fresh directory under the system temp dir.
pub fn temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("messages-{label}-{}", fastrand::u64(..)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn the_relay_lets_the_reads_through_and_nothing_else() {
    let server = serve(|_| Response::json(200, serde_json::json!({}))).await;
    let relay = read_only(&server.url).await;
    let http = reqwest::Client::new();
    let ask = async |method: &str, path: &str, upgrade: bool| {
        let request = http.request(method.parse().unwrap(), format!("{}/{path}", relay.url));
        let request =
            if upgrade { request.header("Connection", "Upgrade").header("Upgrade", "websocket") } else { request };
        request.send().await.unwrap().status().as_u16()
    };
    for (method, route) in READS {
        assert_eq!(
            ask(method, &format!("api/v1/{}?password=p", route.replace('*', "any%3B-%3Ba")), false).await,
            200,
            "{method} {route}"
        );
    }
    let through = server.requests.lock().len();
    assert_eq!(through, READS.len());
    let changes = [
        ("GET", "api/v1/mac/imessage/restart"),
        ("GET", "api/v1/server/restart/soft"),
        ("GET", "api/v1/chat/a/message/more"),
        ("GET", "socket.io/?EIO=4&transport=polling"),
        ("POST", "api/v1/message/text"),
        ("POST", "api/v1/chat/new"),
        ("POST", "api/v1/chat/a/query"),
        ("POST", "api/v1/server/info"),
        ("PUT", "api/v1/chat/a"),
        ("DELETE", "api/v1/chat/a"),
    ];
    for (method, path) in changes {
        assert_eq!(ask(method, path, false).await, 403, "{method} {path}");
    }
    assert_eq!(ask("GET", "socket.io/?EIO=4&transport=websocket", true).await, 403);
    assert_eq!(ask("GET", "api/v1/server/info", true).await, 403);
    assert_eq!(server.requests.lock().len(), through);
}
