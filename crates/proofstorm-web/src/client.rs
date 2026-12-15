use crate::model::merge_resources;
use gloo_net::http::Request;
use proofstorm_view::{EnvironmentCell, EnvironmentView, ObserverStatus};
use std::collections::BTreeSet;

async fn get<T: serde::de::DeserializeOwned>(url: &str) -> Result<T, String> {
    let controller = web_sys::AbortController::new().map_err(|_| "Browser request unavailable")?;
    let abort = controller.clone();
    let _timeout = gloo_timers::callback::Timeout::new(15_000, move || abort.abort());
    let response = Request::get(url)
        .abort_signal(Some(&controller.signal()))
        .send()
        .await
        .map_err(|_| "The server could not be reached. Keeping the last snapshot.".to_owned())?;
    if !response.ok() {
        let status = response.status();
        let body = response.json::<serde_json::Value>().await.ok();
        let code = body
            .as_ref()
            .and_then(|body| body["error"]["code"].as_str());
        return Err(match (status, code) {
            (403, _) => "Access denied. Check the server's workspace permissions.".into(),
            (_, Some("store_failure")) => {
                "The server could not read the workspace database. Check the server terminal."
                    .into()
            }
            (_, Some("stored_record_incompatible")) => {
                "A stored workspace record is incompatible with this version of Proofstorm.".into()
            }
            (_, Some("runtime_failure")) => "The current cluster could not be read. Check the cluster connection; keeping the last snapshot.".into(),
            (_, Some("cell_not_in_cluster")) => "This cell has been removed from the cluster. Refreshing the cell list.".into(),
            _ => format!("Server returned HTTP {status}. Check the server terminal."),
        });
    }
    response
        .json()
        .await
        .map_err(|_| "The server returned an incompatible view.".into())
}
pub async fn environment() -> Result<EnvironmentView, String> {
    let mut view: EnvironmentView = get("/v1/environment?limit=50").await?;
    let mut seen = BTreeSet::new();
    while let Some(cursor) = view.cells.next_cursor.take() {
        if !seen.insert(cursor.clone()) {
            return Err("Cell pagination did not advance.".into());
        }
        let page: EnvironmentView = get(&format!(
            "/v1/environment?limit=50&cursor={}",
            encode(&cursor)
        ))
        .await?;
        view.cells.items.extend(page.cells.items);
        view.cells.next_cursor = page.cells.next_cursor;
        view.observation_finished_at_unix = page.observation_finished_at_unix;
    }
    view.cells
        .items
        .sort_by_key(|cell| (crate::model::cell_name(cell), cell.id.clone()));
    view.cells.items.dedup_by(|a, b| a.id == b.id);
    Ok(view)
}
pub async fn observer() -> Result<ObserverStatus, String> {
    get("/v1/observer").await
}
pub async fn catalog(
    query: &proofstorm_view::CatalogListRequest,
) -> Result<proofstorm_view::CatalogPage, String> {
    let selectors = serde_json::to_string(query).map_err(|e| e.to_string())?;
    get(&format!("/v1/catalog?selectors={}", encode(&selectors))).await
}
pub async fn builds(query: &proofstorm_view::DirectoryQuery) -> Result<serde_json::Value, String> {
    let selectors = serde_json::to_string(query).map_err(|e| e.to_string())?;
    get(&format!("/v1/candidates?selectors={}", encode(&selectors))).await
}
pub async fn candidate(
    id: &str,
    path: &str,
    offset: usize,
    digest: Option<String>,
) -> Result<serde_json::Value, String> {
    let selectors =
        serde_json::json!({"id":id,"path":path,"offset":offset,"expected_digest":digest})
            .to_string();
    get(&format!("/v1/candidate?selectors={}", encode(&selectors))).await
}
pub async fn system() -> Result<proofstorm_view::SystemView, String> {
    get("/v1/system").await
}
pub async fn cell(id: &str, history_pages: usize) -> Result<EnvironmentCell, String> {
    let base = format!("/v1/environment?limit=20&instance_id={}", encode(id));
    let view: EnvironmentView = get(&base).await?;
    let mut cell = view
        .cells
        .items
        .into_iter()
        .next()
        .ok_or("Cell is no longer available")?;
    for section in ["component", "link", "agent", "activity"] {
        let mut seen = BTreeSet::new();
        let mut pages = 1;
        loop {
            let cursor = match section {
                "component" => cell.components.next_cursor.take(),
                "link" => cell.links.next_cursor.take(),
                "agent" => cell.agents.next_cursor.clone(),
                _ => cell.activity.next_cursor.clone(),
            };
            if pages >= history_pages && matches!(section, "agent" | "activity") {
                break;
            }
            let Some(cursor) = cursor else {
                break;
            };
            if !seen.insert(cursor.clone()) {
                return Err("Section pagination did not advance.".into());
            }
            let page: EnvironmentView =
                get(&format!("{base}&{section}_cursor={}", encode(&cursor))).await?;
            let page = page
                .cells
                .items
                .into_iter()
                .next()
                .ok_or("Cell changed during refresh")?;
            if page.revision_digest != cell.revision_digest {
                return Err("Cell changed during refresh; refreshing again.".into());
            }
            match section {
                "component" => {
                    cell.components.items.extend(page.components.items);
                    cell.components.next_cursor = page.components.next_cursor;
                    merge_resources(&mut cell.resources, page.resources);
                    if page.resource_error.is_some() {
                        cell.resource_error = page.resource_error;
                    }
                }
                "link" => {
                    cell.links.items.extend(page.links.items);
                    cell.links.next_cursor = page.links.next_cursor;
                }
                "agent" => {
                    cell.agents.items.extend(page.agents.items);
                    cell.agents.next_cursor = page.agents.next_cursor;
                }
                _ => {
                    cell.activity.items.extend(page.activity.items);
                    cell.activity.next_cursor = page.activity.next_cursor;
                }
            }
            pages += 1;
        }
    }
    cell.components.items.sort_by(|a, b| a.id.cmp(&b.id));
    cell.components.items.dedup_by(|a, b| a.id == b.id);
    cell.links.items.sort_by(|a, b| a.id.cmp(&b.id));
    cell.links.items.dedup_by(|a, b| a.id == b.id);
    Ok(cell)
}
/// A cell's board, `pages` pages deep, following `next_before`.
pub async fn board(
    query: &proofstorm_view::BoardQuery,
    pages: usize,
) -> Result<proofstorm_view::BoardView, String> {
    let mut query = query.clone();
    let mut view: proofstorm_view::BoardView = get(&board_url(&query)).await?;
    let mut seen = BTreeSet::new();
    for _ in 1..pages {
        let Some(before) = view.next_before else {
            break;
        };
        if !seen.insert(before) {
            return Err("Board pagination did not advance.".into());
        }
        query.before = Some(before);
        let page: proofstorm_view::BoardView = get(&board_url(&query)).await?;
        view.posts.extend(page.posts);
        view.next_before = page.next_before;
    }
    Ok(view)
}
fn board_url(query: &proofstorm_view::BoardQuery) -> String {
    use std::fmt::Write;
    let mut url = format!(
        "/v1/board?instance_id={}&limit={}",
        encode(&query.instance_id),
        query.limit
    );
    if let Some(topic) = &query.topic {
        let _ = write!(url, "&topic={}", encode(topic));
    }
    if let Some(audience) = query.audience {
        let _ = write!(url, "&audience={}", audience.as_str());
    }
    if let Some(text) = query.query.as_ref().filter(|text| !text.is_empty()) {
        let _ = write!(url, "&query={}", encode(text));
    }
    if let Some(before) = query.before {
        let _ = write!(url, "&before={before}");
    }
    url
}
/// One post whole, its thread and who read it.
pub async fn board_post(
    instance_id: &str,
    post: u64,
) -> Result<proofstorm_view::BoardPostView, String> {
    get(&format!(
        "/v1/board/post?instance_id={}&post={post}",
        encode(instance_id)
    ))
    .await
}
fn encode(value: &str) -> String {
    value.bytes().fold(String::new(), |mut out, b| {
        use std::fmt::Write;
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
        out
    })
}
