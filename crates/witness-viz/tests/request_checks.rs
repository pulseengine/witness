//! Who may ask the dashboard: it has no login, so a web page from somewhere else must not
//! be able to read it. Runs the real program and sends plain HTTP, so every header is ours.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

struct Server {
    child: Child,
    port: u16,
    address: String,
    reports: tempfile::TempDir,
}

impl Server {
    /// What the server wrote to stderr, for the message of a failed test.
    fn errors(&self) -> String {
        std::fs::read_to_string(self.reports.path().join("stderr.txt")).unwrap_or_default()
    }
}

/// A server that ended by itself fails the test, also if every answer before was right.
impl Drop for Server {
    fn drop(&mut self) {
        let ended = self.child.try_wait();
        let _ = self.child.kill();
        let _ = self.child.wait();
        let state = match ended {
            Ok(None) => "was still running".to_string(),
            ref other => format!("had ended by itself: {other:?}"),
        };
        if std::thread::panicking() {
            eprintln!("the server {state}; its stderr: {}", self.errors());
        } else {
            assert!(
                matches!(ended, Ok(None)),
                "the server {state}; its stderr: {}",
                self.errors()
            );
        }
    }
}

/// Start the server on a port the system picks for it, and read that port from its output.
/// A port looked up here beforehand could go to another test before the server listens on it.
fn start(bind: &str, reach: &str, extra: &[&str]) -> Server {
    let reports = tempfile::tempdir().unwrap();
    std::fs::create_dir(reports.path().join("alpha")).unwrap();
    std::fs::write(
        reports.path().join("alpha/report.json"),
        r#"{"schema":"s","witness_version":"0","module":"secret_module",
            "overall":{"decisions_total":0,"decisions_full_mcdc":0,"conditions_total":0,
            "conditions_proved":0,"conditions_gap":0,"conditions_dead":0},"decisions":[]}"#,
    )
    .unwrap();
    let stderr = std::fs::File::create(reports.path().join("stderr.txt")).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_witness-viz"))
        .args(["--reports-dir", reports.path().to_str().unwrap()])
        .args(["--bind", bind, "--port", "0"])
        .args(extra)
        .env("RUST_LOG", "witness_viz=info")
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    let mut server = Server {
        child,
        port: 0,
        address: reach.to_string(),
        reports,
    };
    // Reads until the server ends, so that its output never blocks it.
    let (found, port) = mpsc::channel();
    std::thread::spawn(move || {
        for line in output.lines().map_while(Result::ok) {
            if let Some((_, address)) = line.split_once("listening on http://") {
                let port = address.trim().rsplit(':').next().map(str::parse::<u16>);
                let _ = found.send(port.unwrap().unwrap());
            }
        }
    });
    match port.recv_timeout(Duration::from_secs(30)) {
        Ok(port) => server.port = port,
        Err(e) => panic!("the server did not say where it listens: {e}"),
    }
    server
}

impl Server {
    /// Send `head` (request line and headers, one per line) and return the whole answer.
    fn send(&self, head: &str, body: &str) -> String {
        let mut s = TcpStream::connect((self.address.as_str(), self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let head = head.replace("PORT", &self.port.to_string());
        let head = head.lines().map(str::trim).collect::<Vec<_>>().join("\r\n");
        let length = body.len();
        write!(
            s,
            "{head}\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n{body}"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    fn get(&self, host: &str) -> String {
        self.send(
            &format!("GET /api/v1/verdict/alpha HTTP/1.1\nHost: {host}"),
            "",
        )
    }
}

fn served(answer: &str) -> bool {
    answer.starts_with("HTTP/1.1 200") && answer.contains("secret_module")
}

fn refused(answer: &str) -> bool {
    answer.starts_with("HTTP/1.1 403") && !answer.contains("secret_module")
}

const LIST: &str = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;

#[test]
fn another_web_page_gets_no_permission_to_read() {
    let s = start("127.0.0.1", "127.0.0.1", &[]);
    for origin in ["https://foreign.example", "null", "http://localhost:1"] {
        for (request, body) in [
            ("GET /api/v1/verdict/alpha HTTP/1.1", ""),
            ("GET / HTTP/1.1", ""),
            ("POST /mcp HTTP/1.1\nContent-Type: application/json", LIST),
            (
                "OPTIONS /mcp HTTP/1.1\nAccess-Control-Request-Method: POST\n\
                 Access-Control-Request-Headers: content-type",
                "",
            ),
        ] {
            let a = s.send(
                &format!("{request}\nHost: 127.0.0.1:PORT\nOrigin: {origin}"),
                body,
            );
            let lower = a.to_lowercase();
            assert!(!lower.contains("access-control-allow"), "{request}: {a}");
        }
    }
}

#[test]
fn only_local_names_with_the_port_in_use_are_served() {
    let s = start("127.0.0.1", "127.0.0.1", &[]);
    for host in [
        "127.0.0.1:PORT",
        "localhost:PORT",
        "LocalHost:PORT",
        "[::1]:PORT",
    ] {
        let a = s.get(host);
        assert!(served(&a), "{host}: {a}");
    }
    for host in [
        "foreign.example",
        "foreign.example:PORT",
        "localhost",
        "localhost:1",
        "localhost.foreign.example:PORT",
        "127.0.0.1.foreign.example:PORT",
        "",
    ] {
        let a = s.get(host);
        assert!(refused(&a), "{host}: {a}");
    }
}

#[test]
fn every_route_checks_the_host() {
    let s = start("127.0.0.1", "127.0.0.1", &[]);
    for path in [
        "/",
        "/verdict/alpha",
        "/api/v1/summary",
        "/api/v1/verdicts",
        "/healthz",
        "/assets/styles.css",
        "/no-such-page",
    ] {
        let a = s.send(
            &format!("GET {path} HTTP/1.1\nHost: foreign.example:PORT"),
            "",
        );
        assert!(refused(&a), "{path}: {a}");
    }
    let a = s.send(
        "POST /mcp HTTP/1.1\nHost: foreign.example:PORT\nContent-Type: application/json",
        LIST,
    );
    assert!(refused(&a), "/mcp: {a}");
}

#[test]
fn a_missing_or_a_second_host_is_refused() {
    let s = start("127.0.0.1", "127.0.0.1", &[]);
    let get = "GET /api/v1/verdict/alpha";
    for request in [
        format!("{get} HTTP/1.0"),
        format!("{get} HTTP/1.1\nHost: localhost:PORT\nHost: foreign.example:PORT"),
        format!("{get} HTTP/1.1\nHost: foreign.example:PORT\nHost: localhost:PORT"),
    ] {
        let a = s.send(&request, "");
        assert!(!a.contains(" 200 ") && !a.contains("secret_module"), "{a}");
    }
}

#[test]
fn the_own_pages_and_an_mcp_client_work() {
    let s = start("127.0.0.1", "127.0.0.1", &[]);
    let a = s.send("GET / HTTP/1.1\nHost: 127.0.0.1:PORT", "");
    assert!(a.starts_with("HTTP/1.1 200") && a.contains("alpha"), "{a}");
    let a = s.send(
        "GET /assets/htmx.min.js HTTP/1.1\nHost: localhost:PORT\nOrigin: http://localhost:PORT",
        "",
    );
    assert!(a.starts_with("HTTP/1.1 200"), "{a}");
    let a = s.send(
        "POST /mcp HTTP/1.1\nHost: localhost:PORT\nContent-Type: application/json",
        LIST,
    );
    assert!(a.contains("find_missing_witness"), "{a}");
}

#[test]
fn a_name_given_on_purpose_is_served() {
    let extra = [
        "--allow-host",
        "viewer.example",
        "--allow-host",
        "proxy.example:8080",
    ];
    let s = start("127.0.0.1", "127.0.0.1", &extra);
    for host in [
        "viewer.example",
        "viewer.example:PORT",
        "proxy.example:8080",
        "localhost:PORT",
    ] {
        let a = s.get(host);
        assert!(served(&a), "{host}: {a}");
    }
    for host in ["viewer.example:1", "proxy.example", "other.example:PORT"] {
        let a = s.get(host);
        assert!(refused(&a), "{host}: {a}");
    }
}

/// Listening on every address opens the port, not the list of names.
#[test]
fn listening_on_every_address_does_not_accept_every_name() {
    let s = start("0.0.0.0", "127.0.0.1", &[]);
    assert!(served(&s.get("127.0.0.1:PORT")));
    for host in ["foreign.example:PORT", "0.0.0.0:PORT", "192.0.2.7:PORT"] {
        let a = s.get(host);
        assert!(refused(&a), "{host}: {a}");
    }
}

/// The machine's own address, if it has one besides the local one. Nothing is sent.
fn own_address() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then(|| ip.to_string())
}

/// Every address, IPv4 and IPv6: the machine's own address needs `--allow-host`.
#[test]
fn the_own_address_needs_a_name_when_listening_on_every_address() {
    let own = own_address().unwrap_or_else(|| "192.0.2.7".to_string());
    for (bind, reach) in [("0.0.0.0", "127.0.0.1"), ("[::]", "::1")] {
        let s = start(bind, reach, &[]);
        let a = s.get(&format!("{own}:PORT"));
        assert!(refused(&a), "{bind}: {a}");
        let s = start(bind, reach, &["--allow-host", &own]);
        let a = s.get(&format!("{own}:PORT"));
        assert!(served(&a), "{bind}: {a}");
    }
}

/// One certain address is answered without another option.
#[test]
fn the_address_given_with_bind_is_served() {
    let s = start("[::1]", "::1", &[]);
    assert!(served(&s.get("[::1]:PORT")));
    if let Some(own) = own_address() {
        let s = start(&own, &own, &[]);
        assert!(served(&s.get(&format!("{own}:PORT"))));
        assert!(refused(&s.get("foreign.example:PORT")));
    }
}

/// A name that can't be a host name stops the start, with a text that says what to write.
#[test]
fn a_wrong_name_is_refused_at_the_start() {
    let reports = tempfile::tempdir().unwrap();
    for name in [
        "",
        " ",
        "*",
        "*.example",
        "https://viewer.example",
        "viewer.example/",
        "viewer.example:",
        "viewer.example:port",
        "viewer.example:99999",
        "user@viewer.example",
        "a b",
        ":8080",
        "::1",
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_witness-viz"))
            .args(["--reports-dir", reports.path().to_str().unwrap()])
            .args(["--port", "0", "--allow-host", name])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ended = None;
        for _ in 0..40 {
            ended = child.try_wait().unwrap();
            if ended.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let text = String::from_utf8(child.wait_with_output().unwrap().stderr).unwrap();
        let ended = ended.unwrap_or_else(|| panic!("{name:?} was accepted: {text}"));
        assert!(!ended.success(), "{name:?}: {text}");
        assert!(text.contains("viewer.example:8080"), "{name:?}: {text}");
    }
}

/// HTTP/2 isn't switched on: a client that starts with it gets no answer with data.
#[test]
fn http2_is_not_spoken() {
    let s = start("127.0.0.1", "127.0.0.1", &[]);
    let mut c = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    // The fixed first bytes of HTTP/2 and an empty SETTINGS frame.
    c.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0")
        .unwrap();
    let mut out = Vec::new();
    let _ = c.read_to_end(&mut out);
    // A server that speaks it answers with a SETTINGS frame: type 4 in the fourth byte.
    assert_ne!(out.get(3), Some(&4), "{out:?}");
    assert!(!String::from_utf8_lossy(&out).contains(" 200 "), "{out:?}");
}

/// Without a Host header the name in the request line doesn't help either.
#[test]
fn a_name_in_the_request_line_alone_is_refused() {
    let s = start("127.0.0.1", "127.0.0.1", &[]);
    for request in [
        "GET http://localhost:PORT/api/v1/verdict/alpha HTTP/1.1",
        "GET http://localhost:PORT/api/v1/verdict/alpha HTTP/1.1\nHost: foreign.example:PORT",
    ] {
        let a = s.send(request, "");
        assert!(!a.contains("secret_module"), "{request}: {a}");
    }
}
