//! The GUI's HTTP boundary. Any browser that reaches the GUI gets the viewer.
//! Actions act on this machine (an agent app, a folder dialog, a local
//! connection), so only a browser on this machine, at localhost, may run them.
//! No shell or generic file APIs.
use super::Session;
use crate::http::{Body, json};
use http_body_util::BodyExt;
use hyper::{Request, Response, StatusCode, body::Incoming};
use serde::Deserialize;
use serde_json::json;
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

const LOCAL_ONLY: &str =
    "This works only in a browser on the machine running Proofstorm, opened at localhost.";

fn constant_eq(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && left
            .bytes()
            .zip(right.bytes())
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

fn get<'a>(headers: &'a hyper::HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// The CLI's token from the record file; browsers never get it.
pub(super) fn bearer(headers: &hyper::HeaderMap, token: &str) -> bool {
    get(headers, "authorization")
        .strip_prefix("Bearer ")
        .is_some_and(|v| constant_eq(v, token))
}

/// A browser on this machine that reached the GUI by a loopback name. A
/// request through a proxy counts as remote, even from a proxy on this machine.
pub(super) fn local(headers: &hyper::HeaderMap, peer: SocketAddr) -> bool {
    let loopback_name = get(headers, "host")
        .parse::<hyper::http::uri::Authority>()
        .is_ok_and(|authority| {
            let host = authority.host();
            host.eq_ignore_ascii_case("localhost")
                || host
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<IpAddr>()
                    .is_ok_and(|address| address.is_loopback())
        });
    let forwarded = [
        "forwarded",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-real-ip",
    ]
    .iter()
    .any(|name| headers.contains_key(*name));
    peer.ip().to_canonical().is_loopback() && loopback_name && !forwarded
}

fn fail(status: StatusCode, message: &str) -> Response<Body> {
    json(status, &json!({"error":{"message":message}}))
}

async fn body<T: serde::de::DeserializeOwned>(
    request: &mut Request<Incoming>,
) -> anyhow::Result<T> {
    anyhow::ensure!(
        get(request.headers(), "content-type").split(';').next() == Some("application/json"),
        "JSON content type required"
    );
    let bytes = tokio::time::timeout(Duration::from_secs(3), async {
        let mut bytes = Vec::new();
        while let Some(frame) = request.body_mut().frame().await {
            if let Ok(data) = frame?.into_data() {
                anyhow::ensure!(bytes.len() + data.len() <= 8192, "request is too large");
                bytes.extend_from_slice(&data);
            }
        }
        Ok::<_, anyhow::Error>(bytes)
    })
    .await??;
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectRequest {
    project: PathBuf,
    #[serde(default)]
    harness: crate::harness::Harness,
    #[serde(default)]
    replace_connection: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Focus {
    generation: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FolderRequest {
    project: Option<PathBuf>,
}

/// Return None for reads the shared HTTP handler serves: views and assets.
/// The server loop has already refused requests from other sites.
#[allow(
    clippy::too_many_lines,
    reason = "keep the request checks next to the complete typed action allowlist"
)]
pub(crate) async fn route(
    request: &mut Request<Incoming>,
    peer: SocketAddr,
    session: Arc<Session>,
    cells: crate::cell::Cells,
    connections: Arc<super::connections::Connections>,
) -> Option<Response<Body>> {
    let path = request.uri().path().to_owned();
    let bearer = bearer(request.headers(), &session.record.token);
    let read = request.method() == hyper::Method::GET;
    // Everything under /v1/gui/ acts on or describes this machine, so only the
    // CLI or a browser on this machine gets it; other machines get the views.
    if path.starts_with("/v1/gui/") && !bearer && !local(request.headers(), peer) {
        return Some(fail(StatusCode::FORBIDDEN, LOCAL_ONLY));
    }
    // Actions are POSTs. A browser sends Origin with every one, so requiring it
    // keeps forms and other non-script requests out.
    if !read
        && (request.method() != hyper::Method::POST
            || !bearer && get(request.headers(), "origin").is_empty())
    {
        return Some(fail(StatusCode::FORBIDDEN, LOCAL_ONLY));
    }
    let response = match (request.method().as_str(), path.as_str()) {
        ("GET", "/v1/gui/connections") => {
            if cells
                .store
                .authorize(
                    &cells.workspace,
                    &cells.principal,
                    proofstorm_core::Capability::CellConnect,
                )
                .is_err()
            {
                fail(StatusCode::FORBIDDEN, "Local connection access denied")
            } else {
                json(StatusCode::OK, &connections.snapshot())
            }
        }
        ("GET", "/v1/gui/connections/events") => connection_events(&connections, cells),
        ("POST", "/v1/gui/connections/open") => {
            if session.stopping.load(std::sync::atomic::Ordering::SeqCst) {
                fail(StatusCode::CONFLICT, "GUI is stopping")
            } else {
                match body::<proofstorm_view::OpenLocalConnection>(request).await {
                    Ok(input) => match connections.open(cells, input) {
                        Ok(view) => json(StatusCode::OK, &view),
                        Err(error) => fail(StatusCode::CONFLICT, &error.to_string()),
                    },
                    Err(_) => fail(
                        StatusCode::BAD_REQUEST,
                        "A cell, incarnation and mint component are required",
                    ),
                }
            }
        }
        ("POST", "/v1/gui/connections/close") => {
            match body::<proofstorm_view::CloseLocalConnection>(request).await {
                Ok(input) => {
                    connections.close(&input.id).await;
                    json(StatusCode::OK, &serde_json::json!({"closed":true}))
                }
                Err(_) => fail(StatusCode::BAD_REQUEST, "A connection ID is required"),
            }
        }
        ("GET", "/v1/gui/health") if bearer => json(StatusCode::OK, &session.record.health()),
        ("GET", "/v1/gui/context") => {
            let s = session.clone();
            match tokio::task::spawn_blocking(move || s.context()).await {
                Ok(value) => json(StatusCode::OK, &value),
                Err(_) => fail(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Could not inspect this installation.",
                ),
            }
        }
        ("GET", "/v1/gui/activation") => {
            let activation = session.activation.lock().unwrap();
            json(
                StatusCode::OK,
                &json!({"generation":activation.generation,
                "project":(activation.created.elapsed()<Duration::from_secs(3)).then_some(&activation.project)}),
            )
        }
        ("POST", "/v1/gui/focus-ack") => match body::<Focus>(request).await {
            Ok(focus) => {
                let mut activation = session.activation.lock().unwrap();
                if activation.generation == focus.generation {
                    activation.focused = true;
                }
                json(StatusCode::OK, &json!({"acknowledged":true}))
            }
            Err(_) => fail(StatusCode::BAD_REQUEST, "Invalid focus acknowledgement."),
        },
        ("POST", "/v1/gui/activate") if bearer => match body::<ProjectRequest>(request).await {
            Ok(project) if project.project.is_absolute() => json(
                StatusCode::OK,
                &session.activate(&project.project.to_string_lossy()).await,
            ),
            _ => fail(
                StatusCode::BAD_REQUEST,
                "An absolute project folder is required.",
            ),
        },
        ("POST", "/v1/gui/stop") if bearer => {
            if let Ok(_permit) = session.actions.clone().try_acquire_owned() {
                session
                    .stopping
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                session.shutdown.notify_one();
                json(
                    StatusCode::OK,
                    &json!({"stopping":true,"cells_stopped":false}),
                )
            } else {
                fail(
                    StatusCode::CONFLICT,
                    "An attachment is still running. Retry afterward.",
                )
            }
        }
        ("POST", "/v1/gui/plan" | "/v1/gui/open" | "/v1/gui/pick-folder") => {
            let picking = path.ends_with("/pick-folder");
            let project = if picking {
                body::<FolderRequest>(request)
                    .await
                    .map(|folder| ProjectRequest {
                        project: folder.project.unwrap_or_default(),
                        harness: crate::harness::Harness::Codex,
                        replace_connection: None,
                    })
            } else {
                body::<ProjectRequest>(request).await
            };
            let Ok(project) = project else {
                return Some(fail(
                    StatusCode::BAD_REQUEST,
                    "Choose an absolute project folder; no other options are accepted.",
                ));
            };
            let Ok(permit) = session.actions.clone().try_acquire_owned() else {
                return Some(fail(
                    StatusCode::CONFLICT,
                    "Another attachment is being checked or applied. Retry shortly.",
                ));
            };
            if session.stopping.load(std::sync::atomic::Ordering::SeqCst) {
                return Some(fail(
                    StatusCode::CONFLICT,
                    &format!(
                        "GUI is stopping. Reopen it with {} gui.",
                        crate::command_name()
                    ),
                ));
            }
            let preview = path.ends_with("/plan");
            // Keep the operation alive if a browser disconnects after confirming it.
            let job = tokio::spawn(async move {
                let _permit = permit;
                if picking {
                    return session
                        .pick_folder(
                            (!project.project.as_os_str().is_empty()).then_some(project.project),
                        )
                        .await;
                }
                session
                    .open_project(
                        project.harness,
                        project.project,
                        preview,
                        project.replace_connection,
                    )
                    .await
            });
            match job.await {
                Ok(Ok(value)) => json(StatusCode::OK, &value),
                Ok(Err(error)) => {
                    if let Some(conflict) =
                        error.downcast_ref::<crate::harness::ConnectionConflict>()
                    {
                        json(
                            StatusCode::CONFLICT,
                            &json!({"error":{"message":error.to_string()},"connection_conflict":conflict}),
                        )
                    } else {
                        fail(StatusCode::CONFLICT, &format!("{error:#}"))
                    }
                }
                Err(_) => fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The operation was interrupted. Recheck the project before retrying.",
                ),
            }
        }
        _ if read && !path.starts_with("/v1/gui/") => return None,
        _ => fail(StatusCode::NOT_FOUND, "Unknown GUI action."),
    };
    Some(response)
}

pub(crate) fn secure(response: &mut Response<Body>) {
    for (name, value) in [
        ("referrer-policy", "no-referrer"),
        ("x-frame-options", "DENY"),
        (
            "content-security-policy",
            "default-src 'self'; script-src 'self' 'unsafe-inline' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; object-src 'none'; form-action 'self'",
        ),
        ("x-content-type-options", "nosniff"),
    ] {
        response
            .headers_mut()
            .insert(name, hyper::header::HeaderValue::from_static(value));
    }
}

fn connection_events(
    manager: &Arc<super::connections::Connections>,
    cells: crate::cell::Cells,
) -> Response<Body> {
    use http_body_util::StreamBody;
    use hyper::body::{Bytes, Frame};
    let can_connect = |cells: &crate::cell::Cells| {
        cells
            .store
            .authorize(
                &cells.workspace,
                &cells.principal,
                proofstorm_core::Capability::CellConnect,
            )
            .is_ok()
    };
    if !can_connect(&cells) {
        return fail(StatusCode::FORBIDDEN, "Local connection access denied");
    }
    let Ok(permit) = manager.streams.clone().try_acquire_owned() else {
        return fail(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many connection streams",
        );
    };
    let stream = futures::stream::unfold(
        (manager.subscribe(), true, cells, permit),
        move |(mut updates, first, cells, permit)| async move {
            let changed = if first {
                true
            } else {
                tokio::select! {
                    result = updates.changed() => { if result.is_err() { return None; } true },
                    () = tokio::time::sleep(Duration::from_secs(2)) => false,
                }
            };
            if !can_connect(&cells) {
                return None;
            }
            let data = if changed {
                format!(
                    "event: connections\ndata: {}\n\n",
                    serde_json::to_string(&*updates.borrow_and_update()).unwrap()
                )
            } else {
                ": keepalive\n\n".into()
            };
            Some((
                Ok::<_, std::convert::Infallible>(Frame::data(Bytes::from(data))),
                (updates, false, cells, permit),
            ))
        },
    );
    let mut response = Response::new(BodyExt::boxed(StreamBody::new(stream)));
    for (name, value) in [
        ("content-type", "text/event-stream"),
        ("cache-control", "no-store"),
        ("x-accel-buffering", "no"),
    ] {
        response
            .headers_mut()
            .insert(name, hyper::header::HeaderValue::from_static(value));
    }
    response
}
