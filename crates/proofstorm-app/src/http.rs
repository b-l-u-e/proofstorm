//! Read-only HTTP transport for any host that reaches it. Uses the same
//! workspace/principal as the CLI; the caller chooses where it listens.
use crate::{Error, cell::Cells};
use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::body::Frame;
use tokio::sync::{Semaphore, watch};
pub(crate) type Body = BoxBody<Bytes, Infallible>;
use proofstorm_view::{ObserverStatus, SystemView};
use std::sync::{Arc, RwLock};
include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::{convert::Infallible, time::Duration};
use tokio::{net::TcpListener, task::JoinSet};

/// Serve an already-bound listener, also used by transport contract tests.
pub async fn serve_listener(cells: Cells, listener: TcpListener) -> Result<(), Error> {
    serve_inner(cells, listener, None).await
}

pub(crate) async fn serve_managed(
    cells: Cells,
    listener: TcpListener,
    session: Arc<crate::gui::Session>,
) -> Result<(), Error> {
    serve_inner(cells, listener, Some(session)).await
}

async fn serve_inner(
    cells: Cells,
    listener: TcpListener,
    managed: Option<Arc<crate::gui::Session>>,
) -> Result<(), Error> {
    let connections = crate::gui::connections::Connections::new();
    let observer = crate::observer::Observer::start(cells.clone());
    let events = crate::events::Events::start(cells.clone(), observer.status.clone());
    let telemetry = crate::telemetry::Telemetry::start(cells.clone());
    let streams = Arc::new(Semaphore::new(8));
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            _=tokio::signal::ctrl_c()=>{ connections.shutdown().await; return Ok(()); },
            ()=async { if let Some(session)=&managed { session.shutdown.notified().await; } else { std::future::pending::<()>().await; } }=>{ connections.shutdown().await; return Ok(()); },
            accepted=listener.accept(),if tasks.len()<16=> {
                let (socket,peer)=accepted.map_err(|e|Error::failure(e.to_string(),None))?;
                let cells=cells.clone();
                let status=observer.status.clone();
                let events=events.receiver.clone();
                let telemetry=telemetry.receiver.clone();
                let streams=streams.clone();
                let managed=managed.clone();
                let connections=connections.clone();
                tasks.spawn(async move {
                    let service=service_fn(move |mut request| {
                        let (cells,status,events,telemetry,streams,managed)=(cells.clone(),status.clone(),events.clone(),telemetry.clone(),streams.clone(),managed.clone());
                        let connections=connections.clone();
                        async move {
                            if from_other_site(request.headers()) {
                                let mut response=error(StatusCode::FORBIDDEN,"other_site");
                                if managed.is_some() { crate::gui::transport::secure(&mut response); }
                                return Ok::<_,Infallible>(response);
                            }
                            if let Some(session)=&managed {
                                if let Some(mut response)=crate::gui::transport::route(&mut request,peer,session.clone(),cells.clone(),connections).await {
                                    crate::gui::transport::secure(&mut response);
                                    return Ok(response);
                                }
                                if request.method() == hyper::Method::GET && !request.uri().path().starts_with("/v1/")
                                    && let Some(root) = &session.web_dist {
                                        let mut response = checkout_asset(root, request.uri().path()).await;
                                        crate::gui::transport::secure(&mut response);
                                        return Ok(response);
                                    }
                            }
                            let mut response=handle(cells,status,events,telemetry,streams,request).await?;
                            if managed.is_some() { crate::gui::transport::secure(&mut response); }
                            Ok(response)
                        }
                    });
                    let _=http1::Builder::new().timer(TokioTimer::new()).header_read_timeout(Duration::from_secs(10)).keep_alive(false).max_buf_size(8192).serve_connection(TokioIo::new(socket),service).await;
                });
            },
            _=tasks.join_next(),if !tasks.is_empty()=>{}
        }
    }
}
/// A request another site's page sent: an Origin that isn't the host the
/// browser asked for, or a cross-site fetch. Every route refuses these, so
/// no other site can send requests here.
pub(crate) fn from_other_site(headers: &hyper::HeaderMap) -> bool {
    let host = headers
        .get("host")
        .and_then(|host| host.to_str().ok())
        .unwrap_or("");
    let foreign_origin = headers.get_all("origin").iter().any(|origin| {
        host.is_empty()
            || origin.to_str().ok().and_then(|origin| {
                origin
                    .strip_prefix("http://")
                    .or_else(|| origin.strip_prefix("https://"))
            }) != Some(host)
    });
    foreign_origin
        || matches!(
            headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()),
            Some("cross-site" | "same-site")
        )
}

async fn handle(
    cells: Cells,
    observer: Arc<RwLock<ObserverStatus>>,
    events: watch::Receiver<u64>,
    telemetry: watch::Receiver<SystemView>,
    streams: Arc<Semaphore>,
    request: Request<Incoming>,
) -> Result<Response<Body>, Infallible> {
    if request.method() != hyper::Method::GET {
        return Ok(error(StatusCode::METHOD_NOT_ALLOWED, "read_only"));
    }
    match request.uri().path() {
        "/v1/catalog" | "/v1/candidates" | "/v1/candidate" => Ok(catalog_route(
            &cells,
            request.uri().path(),
            request.uri().query().unwrap_or_default(),
        )),
        "/v1/events" => Ok(event_stream(cells, events, telemetry, streams)),
        "/v1/system" => {
            if !can_observe(&cells) {
                return Ok(error(StatusCode::FORBIDDEN, "access_denied"));
            }
            let mut snapshot = telemetry.borrow().clone();
            if cells
                .store
                .authorize(
                    &cells.workspace,
                    &cells.principal,
                    proofstorm_core::Capability::ComponentExecLive,
                )
                .is_err()
            {
                for cell in &mut snapshot.cells {
                    cell.balances.clear();
                }
            }
            Ok(json(StatusCode::OK, &snapshot))
        }
        "/v1/environment" => {
            let Ok(query) = serde_urlencoded::from_str::<crate::environment::EnvironmentReadQuery>(
                request.uri().query().unwrap_or_default(),
            ) else {
                return Ok(error(StatusCode::BAD_REQUEST, "invalid_query"));
            };
            Ok(read_response(
                cells.environment_read(&query, 24 * 1024).await,
            ))
        }
        "/v1/board" => Ok(query_response(&request, |query| cells.board(query))),
        "/v1/board/post" => Ok(query_response(&request, |query| cells.board_post(query))),
        "/v1/observer" => {
            if cells
                .store
                .authorize(
                    &cells.workspace,
                    &cells.principal,
                    proofstorm_core::Capability::ActivityRead,
                )
                .is_err()
            {
                return Ok(error(StatusCode::FORBIDDEN, "access_denied"));
            }
            Ok(observer.read().map_or_else(
                |_| error(StatusCode::SERVICE_UNAVAILABLE, "observer_unavailable"),
                |s| json(StatusCode::OK, &*s),
            ))
        }
        "/v1/environment/schema" => {
            // Schema contains no workspace data. It is the exact shared read-model contract.
            Ok(json(
                StatusCode::OK,
                &schemars::schema_for!(crate::environment::EnvironmentView),
            ))
        }
        path => Ok(asset(path)),
    }
}
fn error(status: StatusCode, code: &str) -> Response<Body> {
    json(status, &serde_json::json!({"error":{"code":code}}))
}
pub(crate) fn json(status: StatusCode, value: &impl serde::Serialize) -> Response<Body> {
    let bytes = serde_json::to_vec(value)
        .unwrap_or_else(|_| b"{\"error\":{\"code\":\"serialization_failed\"}}".to_vec());
    let mut response = Response::new(Full::new(Bytes::from(bytes)).boxed());
    *response.status_mut() = status;
    response.headers_mut().insert(
        "content-type",
        hyper::header::HeaderValue::from_static("application/json"),
    );
    response.headers_mut().insert(
        "cache-control",
        hyper::header::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        "x-content-type-options",
        hyper::header::HeaderValue::from_static("nosniff"),
    );
    response
}

async fn checkout_asset(root: &std::path::Path, path: &str) -> Response<Body> {
    let name = if proofstorm_view::AppRoute::parse(path).is_some() {
        "index.html"
    } else {
        path.trim_start_matches('/')
    };
    if name.is_empty()
        || name.starts_with('.')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    {
        return error(StatusCode::NOT_FOUND, "not_found");
    }
    let mime = match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript",
        Some("wasm") => "application/wasm",
        Some("css") => "text/css",
        Some("woff2") => "font/woff2",
        _ => return error(StatusCode::NOT_FOUND, "not_found"),
    };
    let root = root.to_owned();
    let name = name.to_owned();
    let bytes = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<u8>> {
        use std::io::Read;
        if !std::fs::symlink_metadata(&root)?.is_dir() {
            return Err(std::io::Error::other("linked web output refused"));
        }
        let path = root.join(name);
        let metadata = std::fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.len() > 64 * 1024 * 1024 {
            return Err(std::io::Error::other("invalid web artifact"));
        }
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(64 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 64 * 1024 * 1024 {
            return Err(std::io::Error::other("web artifact too large"));
        }
        Ok(bytes)
    })
    .await;
    let Ok(Ok(bytes)) = bytes else {
        return error(StatusCode::NOT_FOUND, "not_found");
    };
    let mut response = Response::new(Full::new(Bytes::from(bytes)).boxed());
    response.headers_mut().insert(
        "content-type",
        hyper::header::HeaderValue::from_static(mime),
    );
    response.headers_mut().insert(
        "cache-control",
        hyper::header::HeaderValue::from_static("no-store"),
    );
    response
}

fn asset(path: &str) -> Response<Body> {
    let name = if proofstorm_view::AppRoute::parse(path).is_some() {
        "index.html"
    } else {
        path.trim_start_matches('/')
    };
    if let Some((_, mime, data)) = WEB_ASSETS.iter().find(|(file, _, _)| *file == name) {
        let mut response = Response::new(Full::new(Bytes::from_static(data)).boxed());
        response.headers_mut().insert(
            "content-type",
            hyper::header::HeaderValue::from_static(mime),
        );
        response.headers_mut().insert(
            "cache-control",
            hyper::header::HeaderValue::from_static("no-cache"),
        );
        response.headers_mut().insert(
            "x-content-type-options",
            hyper::header::HeaderValue::from_static("nosniff"),
        );
        response
    } else if name == "index.html" {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "web_assets_missing_run_make_web_then_rebuild",
        )
    } else {
        error(StatusCode::NOT_FOUND, "not_found")
    }
}

fn can_observe(cells: &Cells) -> bool {
    [
        proofstorm_core::Capability::CellRead,
        proofstorm_core::Capability::CellStatus,
        proofstorm_core::Capability::ActivityRead,
    ]
    .into_iter()
    .all(|cap| {
        cells
            .store
            .authorize(&cells.workspace, &cells.principal, cap)
            .is_ok()
    })
}
fn event_stream(
    cells: Cells,
    events: watch::Receiver<u64>,
    telemetry: watch::Receiver<SystemView>,
    streams: Arc<Semaphore>,
) -> Response<Body> {
    if !can_observe(&cells) {
        return error(StatusCode::FORBIDDEN, "access_denied");
    }
    let Ok(permit) = streams.try_acquire_owned() else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "stream_limit");
    };
    // Notifications are invalidations, not a durable event log. Always refresh on connect,
    // including reconnects carrying Last-Event-ID. No history buffer or replay required.
    let stream = futures::stream::unfold(
        (events, telemetry, true, cells, permit),
        |(mut events, mut telemetry, first, cells, permit)| async move {
            let changed = if first {
                1
            } else {
                tokio::select! {
                    result = events.changed() => { if result.is_err() { return None; } 1 },
                    result = telemetry.changed() => { if result.is_err() { return None; } 2 },
                    () = tokio::time::sleep(Duration::from_secs(2)) => 0,
                }
            };
            if !can_observe(&cells) {
                return None;
            }
            let bytes = if changed == 1 {
                let version = *events.borrow_and_update();
                format!("event: environment\nid: {version}\ndata: {{\"refresh\":true}}\n\n")
            } else if changed == 2 {
                telemetry.borrow_and_update();
                "event: telemetry\ndata: {\"refresh\":true}\n\n".into()
            } else {
                ": keepalive\n\n".into()
            };
            Some((
                Ok::<_, Infallible>(Frame::data(Bytes::from(bytes))),
                (events, telemetry, false, cells, permit),
            ))
        },
    );
    let mut response = Response::new(BodyExt::boxed(StreamBody::new(stream)));
    for (name, value) in [
        ("content-type", "text/event-stream"),
        ("cache-control", "no-store"),
        ("x-accel-buffering", "no"),
        ("x-content-type-options", "nosniff"),
    ] {
        response
            .headers_mut()
            .insert(name, hyper::header::HeaderValue::from_static(value));
    }
    response
}

fn catalog_route(cells: &Cells, path: &str, query: &str) -> Response<Body> {
    match path {
        "/v1/catalog" => read_response(crate::catalog::http_read(cells, query)),
        "/v1/candidates" => {
            read_response(crate::catalog::http_selectors(query).and_then(|query| {
                crate::candidate::directory(
                    &cells.store,
                    &cells.workspace,
                    &cells.principal,
                    &query,
                    32 * 1024,
                )
            }))
        }
        _ => read_response(crate::catalog::http_selectors(query).and_then(|query| {
            crate::candidate::read(&cells.store, &cells.workspace, &cells.principal, &query)
        })),
    }
}

/// Parse the query string into `Q` and answer with what `read` returns.
fn query_response<Q: serde::de::DeserializeOwned, T: serde::Serialize>(
    request: &Request<Incoming>,
    read: impl FnOnce(&Q) -> Result<T, crate::Error>,
) -> Response<Body> {
    serde_urlencoded::from_str::<Q>(request.uri().query().unwrap_or_default()).map_or_else(
        |_| error(StatusCode::BAD_REQUEST, "invalid_query"),
        |query| read_response(read(&query)),
    )
}

fn read_response<T: serde::Serialize>(result: Result<T, crate::Error>) -> Response<Body> {
    match result {
        Ok(value) => json(StatusCode::OK, &value),
        Err(e) => {
            let code = e
                .details
                .as_ref()
                .and_then(|v| v["code"].as_str())
                .unwrap_or("read_unavailable");
            let status = if code == "access_denied" {
                StatusCode::FORBIDDEN
            } else {
                match e.kind {
                    crate::ErrorKind::Invalid => StatusCode::BAD_REQUEST,
                    crate::ErrorKind::Missing => StatusCode::NOT_FOUND,
                    crate::ErrorKind::Failure => StatusCode::SERVICE_UNAVAILABLE,
                }
            };
            error(status, code)
        }
    }
}

#[cfg(test)]
mod checkout_asset_tests {
    use super::*;

    #[tokio::test]
    async fn page_reload_serves_the_same_shell_as_home() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("index.html"), "app shell").unwrap();
        for path in [
            "/catalog",
            "/catalog/builds",
            "/system",
            "/cells/cell-1",
            "/cells/cell-1/components/mint%2Fdb",
        ] {
            let response = checkout_asset(root.path(), path).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                response.headers()["content-type"],
                "text/html; charset=utf-8"
            );
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                "app shell"
            );

            // Embedded bundles use the same fallback, including when no web
            // build was supplied to the test binary.
            let home = asset("/");
            let page = asset(path);
            assert_eq!(page.status(), home.status(), "{path}");
            assert_eq!(page.headers(), home.headers(), "{path}");
            assert_eq!(
                page.into_body().collect().await.unwrap().to_bytes(),
                home.into_body().collect().await.unwrap().to_bytes()
            );
        }
        for path in ["/v1/missing", "/missing.js", "/unknown", "/cells/%GG"] {
            assert_eq!(
                checkout_asset(root.path(), path).await.status(),
                StatusCode::NOT_FOUND,
                "{path}"
            );
            assert_eq!(asset(path).status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[tokio::test]
    async fn serves_bundled_brand_font_with_font_content_type() {
        let root = tempfile::tempdir().unwrap();
        let font = include_bytes!("../../proofstorm-web/assets/inter-variable.woff2");
        std::fs::write(root.path().join("inter-variable.woff2"), font).unwrap();
        let response = checkout_asset(root.path(), "/inter-variable.woff2").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "font/woff2");
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(
            response.into_body().collect().await.unwrap().to_bytes(),
            font.as_slice()
        );
    }

    #[tokio::test]
    async fn serves_rebuilt_assets_without_restarting_and_without_caching() {
        let root = tempfile::tempdir().unwrap();
        for contents in ["first build", "second build"] {
            std::fs::write(root.path().join("index.html"), contents).unwrap();
            let response = checkout_asset(root.path(), "/").await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(response.headers()["cache-control"], "no-store");
            assert_eq!(
                response.headers()["content-type"],
                "text/html; charset=utf-8"
            );
            assert_eq!(
                response.into_body().collect().await.unwrap().to_bytes(),
                contents
            );
        }
    }

    #[tokio::test]
    async fn refuses_traversal_links_hidden_and_non_asset_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("private.json"), "secret").unwrap();
        std::fs::write(root.path().join(".private.html"), "secret").unwrap();
        std::os::unix::fs::symlink(
            root.path().join("private.json"),
            root.path().join("linked.js"),
        )
        .unwrap();
        for path in [
            "/../private.html",
            "/%2e%2e/private.html",
            "/nested/file.js",
            "/private.json",
            "/.private.html",
            "/linked.js",
            "/missing.wasm",
        ] {
            assert_eq!(
                checkout_asset(root.path(), path).await.status(),
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
    }
}
