//! Which addresses the dashboard answers to.
//!
//! The server has no login. A web page can point a name of its own at this machine, and the
//! browser then treats the dashboard as a part of that page. The `Host` header still carries
//! the foreign name, so every request with a name that isn't on the list is refused.

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;
use std::sync::Arc;

/// The accepted values of the `Host` header, in lower case.
#[derive(Clone, Debug)]
pub struct AllowedHosts(Arc<[String]>);

impl AllowedHosts {
    /// The local names with the port in use, the address itself if the server listens on one
    /// certain address, and `named`: what the user allows on purpose. A name without a port
    /// is accepted alone and with the port in use.
    #[must_use]
    pub fn new(listening: SocketAddr, named: &[String]) -> Self {
        let port = listening.port();
        let mut list = Vec::new();
        for name in ["localhost", "127.0.0.1", "[::1]"] {
            list.push(format!("{name}:{port}"));
            // Browsers leave out port 80.
            if port == 80 {
                list.push(name.to_string());
            }
        }
        if !listening.ip().is_unspecified() {
            list.push(listening.to_string());
        }
        for name in named {
            let name = name.to_lowercase();
            list.push(format!("{name}:{port}"));
            list.push(name);
        }
        Self(list.into())
    }

    fn accepts(&self, request: &Request) -> bool {
        let mut hosts = request.headers().get_all(header::HOST).iter();
        // Exactly one header: this server speaks HTTP/1 only, where it's required.
        let (Some(host), None) = (hosts.next(), hosts.next()) else {
            return false;
        };
        host.to_str()
            .is_ok_and(|n| self.0.iter().any(|a| a.eq_ignore_ascii_case(n)))
    }
}

/// Check a name given with `--allow-host`: a host name or an address, with or without a port.
///
/// # Errors
/// What to write instead, if the text can't be the value of a `Host` header.
pub fn parse_name(text: &str) -> Result<String, String> {
    let (name, port) = match text.rfind(':') {
        // The last colon of `[::1]` belongs to the address.
        Some(at) if !text.ends_with(']') => (&text[..at], Some(&text[at + 1..])),
        _ => (text, None),
    };
    let address = name.strip_prefix('[').and_then(|n| n.strip_suffix(']'));
    let name_fits = match address {
        Some(a) => a.parse::<std::net::Ipv6Addr>().is_ok(),
        None => {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        }
    };
    let port_fits = port.is_none_or(|p| {
        p.chars().all(|c| c.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|n| n > 0)
    });
    if name_fits && port_fits {
        return Ok(text.to_string());
    }
    Err(
        "write only the name or address, with a port if it's another one: `viewer.example`, \
         `viewer.example:8080` or `[2001:db8::1]`. No `https://`, no path, no `*`"
            .to_string(),
    )
}

/// Refuse a request that isn't addressed to a name on the list.
pub async fn check(State(hosts): State<AllowedHosts>, request: Request, next: Next) -> Response {
    if hosts.accepts(&request) {
        return next.run(request).await;
    }
    (
        StatusCode::FORBIDDEN,
        "witness-viz doesn't answer to this address. To allow it, start witness-viz with \
         --allow-host <name>.\n",
    )
        .into_response()
}
