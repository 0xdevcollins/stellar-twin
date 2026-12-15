//! Which web pages may call Twin.
//!
//! A browser lets any page send requests to localhost, and Twin's methods
//! have no authentication. So Twin answers pages served from this computer,
//! where a dapp under development runs, and refuses other sites unless
//! `--allow-origin` names them. Requests from anything but a browser carry
//! no Origin header and are not affected.

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

/// Origins allowed besides this computer's own; `*` allows every site.
#[derive(Debug, Clone, Default)]
pub struct Origins(Arc<Vec<String>>);

impl Origins {
    pub fn new(allowed: Vec<String>) -> Self {
        Self(Arc::new(allowed))
    }

    fn allows(&self, origin: &str) -> bool {
        is_local(origin)
            || self
                .0
                .iter()
                .any(|o| o == "*" || o.trim_end_matches('/').eq_ignore_ascii_case(origin))
    }
}

/// Whether `origin` (`scheme://host[:port]`) is a page this computer serves.
fn is_local(origin: &str) -> bool {
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        _ => authority,
    };
    matches!(host, "localhost" | "127.0.0.1" | "[::1]") || host.ends_with(".localhost")
}

/// Refuses pages that are not allowed, and tells browsers about those that
/// are (CORS).
pub async fn check(State(origins): State<Origins>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let Some(origin) = headers.get(header::ORIGIN).cloned() else {
        return next.run(request).await;
    };
    let name = origin.to_str().unwrap_or("an unreadable origin");
    if !origins.allows(name) {
        return (
            StatusCode::FORBIDDEN,
            format!(
                "Twin does not answer web pages from {name}. Start it with \
                 --allow-origin {name} to allow them.\n"
            ),
        )
            .into_response();
    }
    let preflight = request.method() == Method::OPTIONS
        && headers.contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let asked_headers = headers.get(header::ACCESS_CONTROL_REQUEST_HEADERS).cloned();
    let mut response = if preflight {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(request).await
    };
    let out = response.headers_mut();
    out.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    out.append(header::VARY, HeaderValue::from_static("Origin"));
    if preflight {
        out.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        if let Some(asked) = asked_headers {
            out.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, asked);
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_pages_from_this_computer_only() {
        let origins = Origins::default();
        for local in [
            "http://localhost:3000",
            "https://localhost",
            "http://127.0.0.1:5173",
            "http://[::1]:8080",
            "http://app.localhost:3000",
        ] {
            assert!(origins.allows(local), "{local}");
        }
        for other in [
            "https://example.com",
            "http://localhost.example.com",
            "http://localhost:3000.example.com",
            "http://127.0.0.1.example.com:80",
            "http://notlocalhost",
            "null",
            "",
        ] {
            assert!(!origins.allows(other), "{other}");
        }
    }

    #[test]
    fn allows_the_origins_it_is_given() {
        let origins = Origins::new(vec!["https://app.example.com/".into()]);
        assert!(origins.allows("https://app.example.com"));
        assert!(!origins.allows("https://example.com"));
        assert!(Origins::new(vec!["*".into()]).allows("https://example.com"));
    }
}
