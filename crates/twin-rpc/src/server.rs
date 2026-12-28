//! Twin's HTTP server: JSON-RPC at `/`, the friendbot and the trace viewer.

use crate::origins::{self, Origins};
use anyhow::Result;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use stellar_twin_core::{FriendbotOutcome, Twin};

#[derive(Clone)]
struct App {
    twin: Arc<Twin>,
}

pub fn router(twin: Arc<Twin>, origins: Origins) -> Router {
    Router::new()
        .route("/", post(rpc).get(index))
        .route("/trace", get(trace_page))
        .route("/friendbot", get(friendbot).post(friendbot))
        .route("/friendbot/", get(friendbot).post(friendbot))
        .with_state(App { twin })
        .layer(axum::middleware::from_fn_with_state(
            origins,
            origins::check,
        ))
}

pub async fn serve(twin: Arc<Twin>, addr: SocketAddr, origins: Origins) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(twin, origins))
        .with_graceful_shutdown(stopped())
        .await?;
    Ok(())
}

/// Returns on Ctrl-C, or when asked to stop, as `kill` and `docker stop` do.
async fn stopped() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn index(State(app): State<App>) -> Json<Value> {
    Json(json!({
        "twin": env!("CARGO_PKG_VERSION"),
        "about": "A writable copy of a Stellar network. POST JSON-RPC here.",
        "traces": "/trace",
        "info": app.twin.info().unwrap_or_default(),
    }))
}

/// The trace viewer: a page that reads this Twin's transactions over its own
/// JSON-RPC. The policy lets it talk to nothing else.
async fn trace_page() -> impl IntoResponse {
    let policy = "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
                  connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_SECURITY_POLICY, policy),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("trace.html"),
    )
}

async fn rpc(State(app): State<App>, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    match crate::answer(&app.twin, Some(&host_of(&headers)), &body).await {
        Some(reply) => Json(reply).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

#[derive(Deserialize)]
struct FriendbotQuery {
    addr: Option<String>,
}

async fn friendbot(State(app): State<App>, Query(q): Query<FriendbotQuery>) -> Response {
    let Some(addr) = q.addr else {
        return problem(StatusCode::BAD_REQUEST, "missing ?addr= parameter");
    };
    let twin = app.twin.clone();
    let address = addr.clone();
    let outcome = tokio::task::spawn_blocking(move || twin.friendbot(&address)).await;
    match outcome {
        Ok(Ok(FriendbotOutcome::Funded(hash))) => {
            let chain = app.twin.chain();
            let Some(tx) = chain.tx(&hash) else {
                return problem(StatusCode::INTERNAL_SERVER_ERROR, "transaction not found");
            };
            // Field names as Horizon's, which testnet's friendbot answers with.
            let base64 = base64::engine::general_purpose::STANDARD;
            Json(json!({
                "successful": true,
                "hash": hex::encode(hash),
                "ledger": tx.ledger,
                "envelope_xdr": base64.encode(&tx.envelope),
                "result_xdr": base64.encode(&tx.result),
                "result_meta_xdr": base64.encode(&tx.meta),
            }))
            .into_response()
        }
        // The wording matches testnet's friendbot, which the Stellar CLI
        // treats as success.
        Ok(Ok(FriendbotOutcome::AlreadyFunded)) => problem(
            StatusCode::BAD_REQUEST,
            "account already funded to starting balance",
        ),
        Ok(Err(e)) => problem(StatusCode::BAD_REQUEST, &format!("{e:#}")),
        Err(e) => problem(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

fn problem(status: StatusCode, detail: &str) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        json!({"status": status.as_u16(), "detail": detail}).to_string(),
    )
        .into_response()
}

fn host_of(headers: &HeaderMap) -> String {
    headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("127.0.0.1:8000")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the page shows comes from contracts, so it must never be read as
    /// HTML, and the page must work without the internet.
    #[tokio::test]
    async fn the_trace_page_is_self_contained_and_sets_only_text() {
        let response = trace_page().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let policy = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(policy.starts_with("default-src 'none'"), "{policy}");

        let page = include_str!("trace.html");
        for unsafe_or_remote in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
            "http://",
            "https://",
            " src=",
        ] {
            assert!(!page.contains(unsafe_or_remote), "{unsafe_or_remote}");
        }
    }
}
