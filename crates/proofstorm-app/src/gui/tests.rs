use super::*;

#[test]
fn startup_recovery_hints_keep_the_invoked_command_in_parent_and_worker() {
    for (hint, expected) in [
        ("storm", "storm"),
        ("proofstorm", "proofstorm"),
        ("untrusted command", "proofstorm"),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "gui::tests::failed_startup_fixture",
                "--ignored",
                "--nocapture",
            ])
            .env("PROOFSTORM_GUI_FAILURE_FIXTURE", "1")
            .env("PROOFSTORM_CLI_NAME", hint)
            .env("PROOFSTORM_PRINCIPAL", "must-not-forward")
            .env("PROOFSTORM_KUBECONFIG", "/must-not-forward")
            .output()
            .unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{stderr}");
        assert!(
            stderr.contains(&format!("worker command: {expected}")),
            "{stderr}"
        );
        assert!(
            stderr.contains(&format!("Run {expected} doctor, then retry {expected} gui")),
            "{stderr}"
        );
        assert!(
            stderr.contains(&format!("use {expected} agent configure")),
            "{stderr}"
        );
    }
}

#[tokio::test]
#[ignore = "child fixture for startup command-name and environment isolation checks"]
async fn failed_startup_fixture() {
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::env::var("PROOFSTORM_GUI_FAILURE_FIXTURE").as_deref(),
        Ok("1")
    );
    let root = tempfile::tempdir().unwrap();
    let installation = Installation::initialize(&root.path().join("home"), None, None).unwrap();
    let executable = root.path().join("worker");
    std::fs::write(
        &executable,
        r#"#!/bin/sh
if [ -n "${PROOFSTORM_PRINCIPAL+x}${PROOFSTORM_KUBECONFIG+x}" ]; then
  printf 'runtime override leaked\n' >&2
  exit 1
fi
printf 'worker command: %s\n' "$PROOFSTORM_CLI_NAME" >&2
printf 'Error: principal "developer" lacks CellStatus in workspace "local-cell"\n' >&2
exit 1
"#,
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let verified = crate::artifacts::Verified {
        installation,
        root: root.path().into(),
        executable,
        executable_sha256: "a".repeat(64),
        allow_development: true,
        controller_sha256: None,
    };
    let error = tokio::time::timeout(Duration::from_secs(5), start(&verified, &|_| {}))
        .await
        .unwrap()
        .err()
        .expect("fixture worker must fail")
        .to_string();
    assert!(!error.contains("runtime override leaked"), "{error}");
    assert!(error.contains("lacks CellStatus"), "{error}");
    eprintln!("{error}");
    eprintln!(
        "{}",
        crate::harness::launch::require_terminal().unwrap_err()
    );
}

#[tokio::test]
async fn status_does_not_create_locks_or_remove_stale_records() {
    let root = tempfile::tempdir().unwrap();
    let installation = Installation::initialize(&root.path().join("home"), None, None).unwrap();
    let files = || {
        let mut names = std::fs::read_dir(&installation.home)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let before = files();
    assert_eq!(
        status(&installation.home).await.unwrap()["state"],
        "stopped"
    );
    assert_eq!(files(), before);
    let record = Record {
        format_version: 1,
        installation_id: installation.id.clone(),
        instance: "a".repeat(32),
        token: "b".repeat(64),
        executable: "/fixture/bin/proofstorm".into(),
        build_sha256: None,
        pid: 0,
        address: std::net::Ipv4Addr::LOCALHOST.into(),
        port: 0,
    };
    state::save(&installation.home.join(RECORD), &record).unwrap();
    let before = files();
    let result = status(&installation.home).await.unwrap();
    assert_eq!(result["state"], "unresponsive");
    assert!(!result.to_string().contains(&record.token));
    assert_eq!(files(), before);
    assert_eq!(
        state::record(&installation.home, &installation.id)
            .unwrap()
            .unwrap()
            .health(),
        record.health()
    );
}

#[test]
fn managed_environment_sets_operator_and_private_paths_explicitly() {
    let root = tempfile::tempdir().unwrap();
    let installation = Installation::initialize(&root.path().join("home"), None, None).unwrap();
    let environment = server::environment(&installation).unwrap();
    assert_eq!(environment.principal, "developer");
    assert_eq!(environment.workspace, crate::config::DEFAULT_WORKSPACE);
    assert_eq!(environment.mode, crate::config::Mode::Connected);
    assert_eq!(environment.database, installation.database());
    assert_eq!(environment.kubeconfig, Some(installation.kubeconfig()));
    assert_eq!(environment.context, installation.context());
}

#[test]
fn private_records_and_lifetime_leases_refuse_foreign_state() {
    let root = tempfile::tempdir().unwrap();
    let record = Record {
        format_version: 1,
        installation_id: "fixture".into(),
        instance: "a".repeat(32),
        token: "b".repeat(64),
        executable: "/fixture/bin/proofstorm".into(),
        build_sha256: None,
        pid: 1,
        address: std::net::Ipv4Addr::LOCALHOST.into(),
        port: 12345,
    };
    state::save(&root.path().join(RECORD), &record).unwrap();
    assert!(state::record(root.path(), "foreign").is_err());
    assert_eq!(
        state::record(root.path(), "fixture")
            .unwrap()
            .unwrap()
            .health(),
        record.health()
    );
    let held = state::lease(root.path(), "lease.sqlite3").unwrap();
    assert!(state::lease(root.path(), "lease.sqlite3").is_err());
    drop(held);
    assert!(state::lease(root.path(), "lease.sqlite3").is_ok());
    let link = root.path().join("linked.json");
    std::os::unix::fs::symlink(root.path().join(RECORD), &link).unwrap();
    assert!(state::read(&link).is_err());
    assert!(state::save(&link, &record).is_err());
    let mut other = record.clone();
    other.instance = "c".repeat(32);
    state::remove_owned(root.path(), &other).unwrap();
    assert!(root.path().join(RECORD).exists());
    state::remove_owned(root.path(), &record).unwrap();
    assert!(!root.path().join(RECORD).exists());
}

#[tokio::test]
async fn stop_confirms_owned_exit_when_the_last_http_response_is_lost() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let root = tempfile::tempdir().unwrap();
    let installation = Installation::initialize(&root.path().join("home"), None, None).unwrap();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let record = Record {
        format_version: 1,
        installation_id: installation.id.clone(),
        instance: "a".repeat(32),
        token: "b".repeat(64),
        executable: "/fixture/bin/proofstorm".into(),
        build_sha256: None,
        pid: std::process::id(),
        address: std::net::Ipv4Addr::LOCALHOST.into(),
        port: listener.local_addr().unwrap().port(),
    };
    state::save(&installation.home.join(RECORD), &record).unwrap();
    let lifetime = state::lease(&installation.home, "gui-runtime-lock.sqlite3").unwrap();
    let task = tokio::spawn(async move {
        for path in ["/v1/gui/health", "/v1/gui/stop"] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.contains(path));
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            if path.ends_with("health") {
                let body = record.health().to_string();
                reader.get_mut().write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
            // A shutdown can close the socket without returning a response.
        }
        drop(lifetime);
    });
    let result = stop(&installation.home).await.unwrap();
    task.await.unwrap();
    assert_eq!(result["stopped"], true);
    assert_eq!(result["cells_stopped"], false);
    assert!(!installation.home.join(RECORD).exists());
}

#[test]
fn actions_need_the_cli_token_or_a_browser_on_this_machine_at_localhost() {
    let mut headers = hyper::HeaderMap::new();
    assert!(!transport::bearer(&headers, "secret"));
    headers.insert("authorization", "Bearer wrong".parse().unwrap());
    assert!(!transport::bearer(&headers, "secret"));
    headers.insert("authorization", "Bearer secret".parse().unwrap());
    assert!(transport::bearer(&headers, "secret"));

    let here: std::net::SocketAddr = "127.0.0.1:50000".parse().unwrap();
    let mapped: std::net::SocketAddr = "[::ffff:127.0.0.1]:50000".parse().unwrap();
    let elsewhere: std::net::SocketAddr = "192.0.2.7:50000".parse().unwrap();
    let with_host = |host: &str| {
        let mut headers = hyper::HeaderMap::new();
        headers.insert("host", host.parse().unwrap());
        headers
    };
    for host in [
        "localhost:7867",
        "LOCALHOST:7867",
        "127.0.0.1:7867",
        "127.0.0.2:7867",
        "[::1]:7867",
    ] {
        assert!(transport::local(&with_host(host), here), "{host}");
        assert!(transport::local(&with_host(host), mapped), "{host}");
        // Another machine can send any Host header.
        assert!(!transport::local(&with_host(host), elsewhere), "{host}");
    }
    for host in [
        "",
        "proofnode.lab:7867",
        "192.0.2.1:7867",
        "localhost.evil.example",
        "0.0.0.0:7867",
    ] {
        assert!(!transport::local(&with_host(host), here), "{host}");
    }
    // A proxy on this machine forwards other machines' browsers.
    for header in [
        "forwarded",
        "x-forwarded-for",
        "x-forwarded-host",
        "x-real-ip",
    ] {
        let mut proxied = with_host("127.0.0.1:7867");
        proxied.insert(header, "192.0.2.7".parse().unwrap());
        assert!(!transport::local(&proxied, here), "{header}");
    }

    let mut origin = with_host("proofnode.lab:7867");
    assert!(!crate::http::from_other_site(&origin));
    for (value, other) in [
        ("http://proofnode.lab:7867", false),
        ("https://proofnode.lab:7867", false),
        ("http://proofnode.lab", true),
        ("https://evil.example", true),
        ("null", true),
    ] {
        origin.insert("origin", value.parse().unwrap());
        assert_eq!(crate::http::from_other_site(&origin), other, "{value}");
    }
    // Every Origin counts, and cross-site fetches are refused even without one.
    origin.insert("origin", "http://proofnode.lab:7867".parse().unwrap());
    origin.append("origin", "https://evil.example".parse().unwrap());
    assert!(crate::http::from_other_site(&origin));
    let mut fetch = with_host("proofnode.lab:7867");
    fetch.insert("sec-fetch-site", "cross-site".parse().unwrap());
    assert!(crate::http::from_other_site(&fetch));
}

async fn transport_fixture() -> (
    tempfile::TempDir,
    std::sync::Arc<Session>,
    tokio::task::JoinHandle<()>,
) {
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let record = Record {
        format_version: 1,
        installation_id: "fixture".into(),
        instance: "a".repeat(32),
        token: "b".repeat(64),
        executable: "/fixture/bin/proofstorm".into(),
        build_sha256: None,
        pid: std::process::id(),
        address: std::net::Ipv4Addr::LOCALHOST.into(),
        port: listener.local_addr().unwrap().port(),
    };
    let session = std::sync::Arc::new(Session::new(
        record,
        root.path().into(),
        root.path().join("bundle"),
        true,
    ));
    let store = proofstorm_store::Store::memory().unwrap();
    crate::developer::configure(&store, "test", "test").unwrap();
    store
        .grant("test", "test", proofstorm_core::Capability::CellConnect)
        .unwrap();
    let runtime = crate::Runtime {
        revisions: std::sync::Arc::default(),
        client: kube::Client::new(
            tower::service_fn(|_: http::Request<kube::client::Body>| async {
                Ok::<_, std::io::Error>(
                    http::Response::builder()
                        .status(503)
                        .body(kube::client::Body::empty())
                        .unwrap(),
                )
            }),
            "default",
        ),
        control_namespace: "default".into(),
        cluster_source: "fixture".into(),
    };
    let cells = crate::cell::Cells::new(store, runtime, "test".into(), "test".into());
    let connections = super::connections::Connections::new();
    let state = session.clone();
    let task = tokio::spawn(async move {
        loop {
            let (socket, peer) = listener.accept().await.unwrap();
            let state = state.clone();
            let cells = cells.clone();
            let connections = connections.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |mut request| {
                    let state = state.clone();
                    let cells = cells.clone();
                    let connections = connections.clone();
                    // The same order as the server loop in http.rs.
                    async move {
                        if crate::http::from_other_site(request.headers()) {
                            return Ok::<_, std::convert::Infallible>(crate::http::json(
                                hyper::StatusCode::FORBIDDEN,
                                &json!({"error":{"code":"other_site"}}),
                            ));
                        }
                        Ok(
                            transport::route(&mut request, peer, state, cells, connections)
                                .await
                                .unwrap_or_else(|| {
                                    crate::http::json(
                                        hyper::StatusCode::OK,
                                        &json!({"read_only":true}),
                                    )
                                }),
                        )
                    }
                });
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(socket), service)
                    .await;
            });
        }
    });
    (root, session, task)
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "exercise the whole browser boundary with real HTTP requests"
)]
async fn any_host_gets_the_viewer_but_only_a_local_browser_runs_actions() {
    let (root, session, task) = transport_fixture().await;
    let client = client().unwrap();
    let base = session.record.url();
    let origin = base.clone();
    let token = &session.record.token;
    let elsewhere = "proofnode.lab:7867";
    // No sign-in: views reach the shared read handler by any name.
    for host in [None, Some(elsewhere)] {
        let mut request = client.get(format!("{base}/v1/environment"));
        if let Some(host) = host {
            request = request.header("Host", host);
        }
        assert_eq!(
            request.send().await.unwrap().json::<Value>().await.unwrap(),
            json!({"read_only":true})
        );
    }
    // Another machine learns nothing about this one and gets no launcher.
    for path in [
        "/v1/gui/context",
        "/v1/gui/activation",
        "/v1/gui/connections",
        "/v1/gui/connections/events",
    ] {
        let remote = client
            .get(format!("{base}{path}"))
            .header("Host", elsewhere)
            .send()
            .await
            .unwrap();
        assert_eq!(remote.status(), 403, "{path}");
    }
    let health = client
        .get(format!("{base}/v1/gui/health"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        health.json::<Value>().await.unwrap(),
        session.record.health()
    );
    assert_eq!(
        client
            .get(format!("{base}/v1/gui/health"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let command = || {
        client
            .post(format!("{base}/v1/gui/open"))
            .json(&json!({"project":root.path()}))
    };
    // Without Origin: a form or a client that isn't a browser page.
    assert_eq!(command().send().await.unwrap().status(), 403);
    assert_eq!(
        command()
            .header("Origin", "https://evil.invalid")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    for (name, value) in [
        ("Sec-Fetch-Site", "cross-site"),
        ("X-Forwarded-For", "192.0.2.7"),
    ] {
        assert_eq!(
            command()
                .header("Origin", &origin)
                .header(name, value)
                .send()
                .await
                .unwrap()
                .status(),
            403,
            "{name}"
        );
    }
    // Another machine's name, even with its own matching origin.
    assert_eq!(
        command()
            .header("Host", elsewhere)
            .header("Origin", format!("http://{elsewhere}"))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        client
            .put(format!("{base}/v1/gui/open"))
            .header("Origin", &origin)
            .json(&json!({"project":root.path()}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let browser = |path: &str| {
        client
            .post(format!("{base}{path}"))
            .header("Origin", &origin)
    };
    // The same request by localhost is a local browser too.
    let localhost = format!("localhost:{}", session.record.port);
    assert_eq!(
        client
            .post(format!("{base}/v1/gui/open"))
            .header("Host", &localhost)
            .header("Origin", format!("http://{localhost}"))
            .json(&json!({"project":root.path(),"command":"anything"}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    // Native UI is user-triggered and shares the same local-browser rule.
    // Invalid inputs must fail before opening any OS window in this test.
    assert_eq!(
        client
            .post(format!("{base}/v1/gui/pick-folder"))
            .json(&json!({"project":root.path()}))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        browser("/v1/gui/pick-folder")
            .json(&json!({"project":root.path(),"script":"anything"}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        browser("/v1/gui/pick-folder")
            .json(&json!({"project":"relative"}))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(
        browser("/v1/gui/open")
            .json(&json!({"project":root.path(),"command":"anything"}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        browser("/v1/gui/open")
            .json(&json!({"project":"x".repeat(9000)}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(browser("/v1/gui/stop").send().await.unwrap().status(), 404);
    assert_eq!(
        browser("/v1/gui/open")
            .json(&json!({"project":root.path(),"replace_connection":true}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        browser("/v1/gui/plan")
            .json(&json!({"project":root.path(),"harness":"arbitrary-command"}))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    for harness in ["opencode", "claude", "claude-code"] {
        assert_eq!(
            browser("/v1/gui/plan")
                .json(&json!({"project":root.path(),"harness":harness}))
                .send()
                .await
                .unwrap()
                .status(),
            409
        );
    }
    assert_eq!(
        browser("/v1/gui/plan")
            .json(&json!({"project":root.path()}))
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    assert!(!root.path().join(".codex").exists() && !root.path().join("attachments").exists());
    let held = session.actions.clone().acquire_owned().await.unwrap();
    assert_eq!(
        client
            .post(format!("{base}/v1/gui/stop"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status(),
        409
    );
    drop(held);
    assert_eq!(
        client
            .post(format!("{base}/v1/gui/stop"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    tokio::time::timeout(Duration::from_millis(100), session.shutdown.notified())
        .await
        .unwrap();
    task.abort();
}

#[tokio::test]
async fn browser_activation_requires_a_fresh_acknowledgement() {
    let (_root, session, task) = transport_fixture().await;
    let client = client().unwrap();
    let base = session.record.url();
    let token = session.record.token.clone();
    let request = client
        .post(format!("{base}/v1/gui/activate"))
        .bearer_auth(&token)
        .json(&json!({"project":"/project with spaces"}));
    let activating =
        tokio::spawn(async move { request.send().await.unwrap().json::<Value>().await.unwrap() });
    for _ in 0..100 {
        if session.activation.lock().unwrap().generation > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let generation = session.activation.lock().unwrap().generation;
    assert!(generation > 0);
    let ack = client
        .post(format!("{base}/v1/gui/focus-ack"))
        .bearer_auth(token)
        .json(&json!({"generation":generation}))
        .send()
        .await
        .unwrap();
    assert_eq!(ack.status(), 200);
    assert_eq!(activating.await.unwrap()["focused"], true);
    assert_eq!(session.activate("/next project").await["focused"], false);
    task.abort();
}
#[test]
fn startup_progress_only_relays_complete_known_status_lines() {
    // A failure says only what went wrong; the status lines were progress.
    assert_eq!(
        super::startup_failure(
            "proofstorm-gui-startup:Checking runtime ownership\nError: the GUI can't listen\n  Can't assign requested address\n"
        ),
        "the GUI can't listen\n  Can't assign requested address"
    );
    assert_eq!(
        super::startup_progress(b"proofstorm-gui-startup:Checking controller health\n"),
        Some("Checking controller health")
    );
    assert_eq!(
        super::startup_progress(b"proofstorm-gui-startup:Checking controller health"),
        None
    );
    assert_eq!(
        super::startup_progress(
            b"private error details\nproofstorm-gui-startup:untrusted message\n"
        ),
        None
    );
    assert_eq!(super::startup_progress(b"proofstorm-gui-startup:Verifying GUI server files\nproofstorm-gui-startup:Checking runtime ownership\n"),
        Some("Checking runtime ownership"));
}

#[test]
fn project_links_roundtrip_paths_and_carry_no_credentials() {
    let record = Record {
        format_version: 1,
        installation_id: "fixture".into(),
        instance: "a".repeat(32),
        token: "b".repeat(64),
        executable: "/fixture".into(),
        build_sha256: None,
        pid: 1,
        address: std::net::Ipv4Addr::LOCALHOST.into(),
        port: 1234,
    };
    let project = Path::new("/tmp/project with spaces & # ü");
    let link = project_url(&record, project).unwrap();
    let (base, fragment) = link.split_once('#').unwrap();
    assert_eq!(base, "http://127.0.0.1:1234/");
    let parameters: std::collections::BTreeMap<String, String> =
        serde_urlencoded::from_str(fragment).unwrap();
    assert_eq!(parameters.len(), 1);
    assert_eq!(parameters["project"], project.to_str().unwrap());
    assert!(!link.contains(&record.token));
    // This machine reaches a GUI on every address through loopback.
    for (address, url) in [
        ("0.0.0.0", "http://127.0.0.1:1234"),
        ("::", "http://[::1]:1234"),
        ("192.0.2.7", "http://192.0.2.7:1234"),
    ] {
        let record = Record {
            address: address.parse().unwrap(),
            ..record.clone()
        };
        assert_eq!(record.url(), url);
    }
    // A record from an earlier release has no address; it listened on loopback.
    let mut earlier = serde_json::to_value(&record).unwrap();
    earlier.as_object_mut().unwrap().remove("address");
    let earlier: Record = serde_json::from_value(earlier).unwrap();
    assert_eq!(earlier.listen().to_string(), "127.0.0.1:1234");
}

#[test]
fn a_chosen_listen_address_is_kept_privately_and_a_broken_file_is_refused() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(state::chosen_listen(home.path()).unwrap(), None);
    let chosen = "0.0.0.0:8080".parse().unwrap();
    state::choose_listen(home.path(), Some(chosen)).unwrap();
    assert_eq!(state::chosen_listen(home.path()).unwrap(), Some(chosen));
    state::choose_listen(home.path(), None).unwrap();
    assert_eq!(state::chosen_listen(home.path()).unwrap(), None);
    state::choose_listen(home.path(), None).unwrap();
    state::choose_listen(home.path(), Some(chosen)).unwrap();
    std::fs::write(
        home.path().join(state::SETTINGS),
        b"{\"listen\":\"nowhere\"}",
    )
    .unwrap();
    assert!(
        state::chosen_listen(home.path())
            .unwrap_err()
            .to_string()
            .contains("gui start --listen")
    );
}

async fn serve_gui_lifecycle(
    listener: tokio::net::TcpListener,
    record: Record,
    old: bool,
    busy: bool,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let count = if old { 3 } else { 1 };
    for i in 0..count {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let stopping = old && i == 2;
        assert!(line.contains(if stopping {
            "/v1/gui/stop"
        } else {
            "/v1/gui/health"
        }));
        let mut headers = String::new();
        loop {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        assert!(headers.contains(&record.token));
        let (status, body) = if stopping {
            (if busy { "409 Conflict" } else { "200 OK" }, "{}".into())
        } else {
            ("200 OK", record.health().to_string())
        };
        reader
            .get_mut()
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn older_gui_restarts_under_the_control_lock_but_current_and_busy_guis_are_preserved() {
    use std::os::unix::fs::PermissionsExt;
    for (old, busy, moved) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (false, false, true),
    ] {
        let restarts = old || moved;
        let root = tempfile::tempdir().unwrap();
        let installation = Installation::initialize(&root.path().join("home"), None, None).unwrap();
        let executable = root.path().join("replacement");
        std::fs::write(
            &executable,
            "#!/bin/sh\necho started >> \"$0.starts\"\necho replacement-started >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let verified = crate::artifacts::Verified {
            installation,
            root: root.path().into(),
            executable: executable.clone(),
            executable_sha256: "a".repeat(64),
            allow_development: true,
            controller_sha256: None,
        };
        let record = Record {
            format_version: 1,
            installation_id: verified.installation.id.clone(),
            instance: "a".repeat(32),
            token: "b".repeat(64),
            executable,
            build_sha256: Some(if old { "c" } else { "a" }.repeat(64)),
            pid: std::process::id(),
            address: std::net::Ipv4Addr::LOCALHOST.into(),
            port: listener.local_addr().unwrap().port(),
        };
        state::save(&verified.installation.home.join(RECORD), &record).unwrap();
        let lifetime =
            state::lease(&verified.installation.home, "gui-runtime-lock.sqlite3").unwrap();
        let _control =
            state::lease(&verified.installation.home, "gui-control-lock.sqlite3").unwrap();
        let owned = record.clone();
        let server = tokio::spawn(async move {
            serve_gui_lifecycle(listener, owned, restarts, busy).await;
            lifetime
        });
        // In the replacement case, release the lifetime lease when stop completes.
        let releaser = tokio::spawn(async move {
            let lease = server.await.unwrap();
            if restarts && !busy {
                drop(lease);
                None
            } else {
                Some(lease)
            }
        });
        // The GUI listens where it was chosen to; moving it is a new choice.
        let home = &verified.installation.home;
        state::choose_listen(home, Some(record.listen())).unwrap();
        let elsewhere = "127.0.0.1:1".parse().unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), async {
            if moved {
                move_service(&verified, elsewhere, &|_| {}).await
            } else {
                ensure_service(&verified, &|_| {}).await
            }
        })
        .await
        .unwrap();
        let _lease = releaser.await.unwrap();
        let current =
            state::record(&verified.installation.home, &verified.installation.id).unwrap();
        if !restarts {
            assert!(result.unwrap().1);
            assert_eq!(current.unwrap().instance, record.instance);
        } else if busy {
            assert!(result.err().unwrap().to_string().contains("busy"));
            assert_eq!(current.unwrap().instance, record.instance);
        } else {
            let error = format!("{:#}", result.err().unwrap());
            assert!(error.contains("replacement-started"), "{error}");
            assert!(current.is_none() || current.unwrap().instance != record.instance);
        }
        // A failed move keeps the earlier choice and tries to restart there.
        let starts = std::fs::read_to_string(root.path().join("replacement.starts"))
            .unwrap_or_default()
            .lines()
            .count();
        if moved {
            assert_eq!(state::chosen_listen(home).unwrap(), Some(record.listen()));
            assert_eq!(starts, 2);
        } else {
            assert_eq!(starts, usize::from(restarts && !busy));
        }
    }
}

#[tokio::test]
async fn mint_connections_are_local_and_typed() {
    let (_root, session, task) = transport_fixture().await;
    let client = client().unwrap();
    let url = session.record.url();
    for path in ["open", "close"] {
        let endpoint = format!("{url}/v1/gui/connections/{path}");
        assert_eq!(
            client
                .post(&endpoint)
                .json(&json!({}))
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            client
                .post(&endpoint)
                .header("origin", "http://evil.test")
                .header("authorization", format!("Bearer {}", session.record.token))
                .json(&json!({}))
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        assert_eq!(
            client
                .post(&endpoint)
                .header("authorization", format!("Bearer {}", session.record.token))
                .json(&json!({"arbitrary_port":22}))
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
    }
    let closed = client
        .post(format!("{url}/v1/gui/connections/close"))
        .header("authorization", format!("Bearer {}", session.record.token))
        .json(&json!({"id":"already-closed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(closed.status(), 200);
    let snapshot = client
        .get(format!("{url}/v1/gui/connections"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(snapshot, json!([]));
    task.abort();
}
