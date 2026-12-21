//! HTTP surface of the MCP adapter: `/mcp`, `/connector/control` and `/connector/files`.
use super::{Adapter, handler::Handler};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, Request as HttpRequest, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response as HttpResponse},
    routing::{post, put},
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde_json::{Value, json};
use std::sync::{Arc, atomic::AtomicBool};
use windows_tools_core::{Control, Response, RpcError, Target, files::MAX_BYTES, invalid};

pub fn router(adapter: Arc<Adapter>) -> Router {
    let handler = Handler {
        adapter: adapter.clone(),
    };
    let host = adapter
        .origin
        .strip_prefix("https://")
        .unwrap_or("")
        .to_owned();
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_max_request_body_bytes(1024 * 1024)
            .with_allowed_hosts(vec![host])
            .with_allowed_origins(vec![adapter.origin.clone()]),
    );
    Router::new()
        .nest_service("/mcp", service)
        .route(
            "/connector/control",
            post(control).layer(DefaultBodyLimit::max(16 * 1024)),
        )
        .route(
            "/connector/files",
            put(place)
                .get(take)
                .layer(DefaultBodyLimit::max(MAX_BYTES as usize)),
        )
        .with_state(adapter.clone())
        .layer(middleware::from_fn_with_state(adapter, guard))
}

/// Browser Origins are refused, requests must name the address the host serves on, and every
/// route needs the token.
async fn guard(
    State(adapter): State<Arc<Adapter>>,
    request: HttpRequest,
    next: Next,
) -> HttpResponse {
    let headers = request.headers();
    if headers
        .get(header::ORIGIN)
        .is_some_and(|v| v.to_str().ok() != Some(adapter.origin.as_str()))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    if host != adapter.origin.strip_prefix("https://") {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match bearer(request.headers()) {
        None => challenge(None),
        Some(token) if !adapter.authenticated(token) => challenge(Some("invalid_token")),
        Some(_) => next.run(request).await,
    }
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

/// RFC 6750 challenge. The token is provisioned on the machine, so no OAuth resource metadata
/// is advertised.
fn challenge(error: Option<&str>) -> HttpResponse {
    let mut value = String::from(r#"Bearer realm="windows-tools""#);
    if let Some(error) = error {
        value.push_str(&format!(r#", error="{error}""#));
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, value)],
    )
        .into_response()
}

/// A lease call, as a connector posts it.
#[derive(serde::Deserialize)]
struct Request {
    version: u32,
    id: String,
    method: String,
    target: Option<Target>,
    #[serde(default)]
    args: Value,
}

/// Lease lifecycle for the connector, outside the model's tool list.
async fn control(
    State(adapter): State<Arc<Adapter>>,
    Json(request): Json<Request>,
) -> Result<Json<Response>, StatusCode> {
    let valid = request.version == 1
        && !request.id.trim().is_empty()
        && request.id.len() <= 128
        && request.args == json!({});
    let result = match (valid, Control::named(&request.method), request.target) {
        (true, Some(control), Some(target)) => {
            tokio::task::spawn_blocking(move || adapter.tools.control(control, &target))
                .await
                .unwrap_or_else(|_| {
                    Err(RpcError::unknown(
                        "internal_error",
                        "Control outcome is unknown; describe the session.",
                    ))
                })
        }
        _ => Err(RpcError::unsent(
            "invalid_arguments",
            "Connector control requires version 1, a request ID, a selected target, empty args and a lifecycle method.",
        )),
    };
    Ok(Json(Response::new(request.id, result)))
}

/// A file to place or take: where, and for which session and lease. A request missing any but the
/// name gets HTTP 400 before this runs. A PUT without a name makes the folder.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Filing {
    folder: String,
    name: Option<String>,
    host_instance: String,
    control_epoch: u64,
}

impl Filing {
    fn target(&self) -> Target {
        Target {
            host_instance: self.host_instance.clone(),
            control_epoch: self.control_epoch,
        }
    }
}

/// Places the body as a file, or makes the folder, only under the lease and one action at a time,
/// like a command. A file already there is kept; the result says so.
async fn place(
    State(adapter): State<Arc<Adapter>>,
    Query(filing): Query<Filing>,
    body: Bytes,
) -> Json<Response> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let result = tokio::task::spawn_blocking(move || {
        let left = AtomicBool::new(false);
        adapter
            .tools
            .gated(Some(filing.target()), &left, |_| match &filing.name {
                Some(name) => adapter.files.put(&filing.folder, name, &body),
                None if body.is_empty() => adapter.files.folder(&filing.folder),
                None => Err(invalid(
                    "A file needs a name; a request without one only makes the folder.",
                )),
            })
    })
    .await
    .unwrap_or_else(|_| {
        Err(RpcError::unknown(
            "internal_error",
            "The outcome is unknown; check whether the file is there.",
        ))
    });
    Json(Response::new(id, result))
}

/// A file's bytes, only under the lease and one action at a time: HTTP 200 with the bytes, or 422
/// with the lease call's envelope saying why not.
async fn take(State(adapter): State<Arc<Adapter>>, Query(filing): Query<Filing>) -> HttpResponse {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let taken = tokio::task::spawn_blocking(move || {
        let left = AtomicBool::new(false);
        adapter
            .tools
            .gated(Some(filing.target()), &left, |_| match &filing.name {
                Some(name) => adapter.files.get(&filing.folder, name),
                None => Err(invalid("Name the file to take.")),
            })
    })
    .await
    .unwrap_or_else(|_| {
        Err(RpcError::unsent(
            "internal_error",
            "The file was not taken.",
        ))
    });
    match taken {
        Ok(data) => data.into_response(), // application/octet-stream
        Err(error) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(Response::new(id, Err(error))),
        )
            .into_response(),
    }
}
