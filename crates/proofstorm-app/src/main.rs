use anyhow::{Context, Result};
use proofstorm_app::{
    cell::Cells,
    config::{DEFAULT_NAMESPACE, DEFAULT_WORKSPACE},
};
use proofstorm_core::{
    Capability, CellSpec, InstancePhase, OperationPhase,
    native::{NativeCommand, NativeOutput, OutputMode},
};
use proofstorm_store::Store;
use std::{fmt::Write, path::PathBuf, time::Duration};
mod cli_output;

mod cli;
use cli::Action as Command;

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            cli_output::print_error(&error);
            std::process::ExitCode::FAILURE
        }
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "CLI command dispatch keeps argument-to-application mappings together"
)]
async fn run() -> Result<()> {
    let (args, command) = cli::parse();
    // A bad cell spec fails at once, before any spinner or runtime check.
    let spec = match &command {
        Command::Up { file, .. } => Some(read_spec(file)?),
        _ => None,
    };
    let (output_kind, label) = match &command {
        Command::Update { .. } => ("update", Some("Checking official release")),
        Command::Setup { .. } => ("setup", Some("Checking installation")),
        Command::RuntimeStop { .. } => ("runtime-stop", Some("Stopping Proofstorm")),
        Command::RuntimeStart { .. } => ("runtime-start", Some("Starting Proofstorm")),
        Command::Gui { .. } | Command::GuiStart { .. } => {
            ("gui", Some("Checking Proofstorm files"))
        }
        Command::GuiStatus => ("gui-status", None),
        Command::Stop => ("stop", Some("Stopping GUI")),
        Command::RuntimeDelete { .. } => ("runtime-delete", Some("Verifying runtime ownership")),
        Command::Attach { .. } => ("attach", Some("Checking project connection")),
        Command::Open { .. } => ("open", Some("Preparing coding agent")),
        Command::Doctor { .. } => ("doctor", Some("Checking Proofstorm health")),
        Command::ConfigShow | Command::ConfigSet { .. } | Command::ConfigUnset { .. } => {
            ("config", None)
        }
        Command::InstallBundle { .. } => ("install", Some("Installing Proofstorm")),
        Command::Init { .. } => ("init", Some("Configuring local permissions")),
        Command::DevReset { .. } => ("dev-reset", None),
        Command::Up { preview: true, .. } => ("up", Some("Reviewing cell changes")),
        Command::Up { .. } => ("up", Some("Starting cell; checking images and readiness")),
        Command::Down { .. } => ("down", Some("Removing cell")),
        Command::Status { .. } => ("status", Some("Reading cell status")),
        Command::Environment { .. } => ("environment", Some("Reading cells")),
        Command::OpsList { .. } => ("ops-list", None),
        // Exec starts its own progress after printing the request ID (PS-71).
        Command::Exec { .. } => ("exec", None),
        Command::Result { .. } => ("result", Some("Reading operation result")),
        Command::Sync { .. } => ("sync", Some("Syncing cell activity")),
        Command::Export { .. } => ("export", Some("Exporting cell activity")),
        Command::Connect { .. } => ("connect", Some("Opening cell connection")),
        Command::Version { .. } | Command::CheckoutRegister { .. } | Command::GuiServe { .. } => {
            ("internal", None)
        }
    };
    let mut output = cli_output::Output::new(args.json, output_kind, label);
    if let Command::RuntimeStop { timeout } | Command::RuntimeStart { timeout } = &command {
        let home = args
            .home
            .as_ref()
            .context("start/stop requires an installation home; installed launchers supply it")?;
        anyhow::ensure!(
            args.context.is_none()
                && args.kubeconfig.is_none()
                && args.database.is_none()
                && args.workspace == DEFAULT_WORKSPACE
                && args.principal == "developer"
                && args.namespace == DEFAULT_NAMESPACE,
            "start/stop uses only this installation's private runtime; remove runtime overrides"
        );
        let result = proofstorm_app::bootstrap::lifecycle::run(
            home,
            matches!(command, Command::RuntimeStart { .. }),
            *timeout,
            &|report| output.report(report),
        )
        .await?;
        output.end(!matches!(command, Command::RuntimeStart { .. }) || result["ready"] == true);
        output.show(&result)?;
        if matches!(command, Command::RuntimeStart { .. }) && result["ready"] != true {
            return Err(cli_output::Shown(
                "runtime started, but some services are not ready; inspect the reported workloads or retry start".into(),
            )
            .into());
        }
        return Ok(());
    }
    if let Command::Update { check } = command {
        let result = proofstorm_app::self_update::run(check, args.home.as_deref(), &|report| {
            output.report(report);
        })
        .await;
        output.end(result.success());
        output.show(&result)?;
        if !result.success() {
            return Err(cli_output::Shown(
                "Proofstorm update did not complete; see the update result above".into(),
            )
            .into());
        }
        return Ok(());
    }
    if let Command::DevReset { yes } = command {
        let home = args
            .home
            .as_ref()
            .context("dev reset requires a checkout; enter just dev first")?;
        anyhow::ensure!(
            args.context.is_none()
                && args.kubeconfig.is_none()
                && args.database.is_none()
                && args.workspace == DEFAULT_WORKSPACE
                && args.principal == "developer"
                && args.namespace == DEFAULT_NAMESPACE,
            "dev reset only uses the checkout's private installation; remove runtime overrides"
        );
        let target = proofstorm_app::dev_reset::describe(home)?;
        anyhow::ensure!(
            proofstorm_app::dev_reset::is_checkout(home),
            "dev reset requires a checkout; installed releases use storm setup --recreate"
        );
        if !confirm_reset(home, yes, args.json, "dev reset", "Build caches")? {
            return Ok(());
        }
        anyhow::ensure!(
            proofstorm_app::dev_reset::describe(home)? == target,
            "reset target changed during confirmation; retry"
        );
        output = cli_output::Output::new(
            args.json,
            "dev-reset",
            Some("Resetting development environment"),
        );
        return output.show(
            &proofstorm_app::dev_reset::run(
                home,
                target["installation_id"]
                    .as_str()
                    .context("reset identity missing")?,
                &|report| output.report(report),
            )
            .await?,
        );
    }
    // Metadata and registration must work before a coherent checkout is selected.
    if let Command::Version { verbose } = command {
        let info = proofstorm_app::release::describe();
        if args.json {
            return print(&info);
        }
        let version = info["version"].as_str().unwrap_or("unknown");
        // A terminal gets the logo, whose readout carries the build details.
        let revision = info["source_revision"]
            .as_str()
            .filter(|revision| *revision != "unknown")
            .map(|revision| revision.chars().take(7).collect::<String>());
        let build = [info["target"].as_str(), info["build_profile"].as_str()]
            .into_iter()
            .flatten()
            .map(str::to_owned)
            .chain(revision)
            .collect::<Vec<_>>()
            .join(" · ");
        if cli_output::version_panel(version, &build) {
            return Ok(());
        }
        println!("Proofstorm {version}");
        if verbose {
            for (label, key) in [
                ("Target", "target"),
                ("Build", "build_profile"),
                ("Revision", "source_revision"),
            ] {
                if let Some(value) = info[key].as_str() {
                    println!("{label}: {value}");
                }
            }
        }
        return Ok(());
    }
    if let Command::CheckoutRegister {
        source,
        resources,
        mcp,
        web_dist,
    } = &command
    {
        let home = args
            .home
            .as_ref()
            .context("checkout registration requires --home")?;
        return print(&proofstorm_app::artifacts::register(
            home, source, resources, mcp, web_dist,
        )?);
    }
    // Resource retirement must remain available even after a failed/stale build.
    if let Command::RuntimeDelete { installation_id } = &command {
        let home = args
            .home
            .as_ref()
            .context("runtime deletion requires an explicit --home")?;
        proofstorm_app::bootstrap::teardown::retire(home, installation_id, &|report| {
            output.report(report);
        })?;
        return output.show(&serde_json::json!({"deleted":true,"installation_id":installation_id,"diagnostics_retained":true}));
    }
    // Stopping an owned GUI remains possible even after a checkout was rebuilt.
    if matches!(command, Command::Stop) {
        return output.show(
            &proofstorm_app::gui::stop(args.home.as_ref().context("gui stop requires --home")?)
                .await?,
        );
    }
    if matches!(command, Command::GuiStatus) {
        return output.show(
            &proofstorm_app::gui::status(args.home.as_ref().context("gui status requires --home")?)
                .await?,
        );
    }
    // GUI startup owns one verified snapshot in each process. Do not repeat its
    // verification here and again while locating resources or checking runtime.
    if !matches!(
        command,
        Command::InstallBundle { .. }
            | Command::Gui { .. }
            | Command::GuiStart { .. }
            | Command::GuiServe { .. }
    ) && let Some(home) = &args.home
    {
        // setup --recreate is the documented way to resume an unfinished release reset.
        if matches!(command, Command::Setup { recreate: true, .. }) {
            proofstorm_app::artifacts::verify_checkout(home)?;
        } else {
            proofstorm_app::artifacts::check_checkout(home)?;
        }
    }
    if matches!(
        command,
        Command::Gui { .. } | Command::GuiStart { .. } | Command::GuiServe { .. } | Command::Stop
    ) {
        let home = args
            .home
            .as_ref()
            .context("GUI requires an installed --home; run setup first")?;
        anyhow::ensure!(
            args.context.is_none()
                && args.kubeconfig.is_none()
                && args.database.is_none()
                && args.workspace == DEFAULT_WORKSPACE
                && args.principal == "developer"
                && args.namespace == DEFAULT_NAMESPACE,
            "the managed GUI uses only the installation's private runtime; remove overrides"
        );
        return match &command {
            Command::GuiStart {
                allow_development,
                listen,
            } => output.show(
                &proofstorm_app::gui::start_service(home, *allow_development, *listen, &|report| {
                    output.report(report);
                })
                .await?,
            ),
            Command::Gui {
                project,
                allow_development,
                no_open,
            } => output.show(
                &proofstorm_app::gui::open(
                    home,
                    project,
                    *allow_development,
                    *no_open,
                    &|report| {
                        output.report(report);
                    },
                )
                .await?,
            ),
            Command::Stop => output.show(&proofstorm_app::gui::stop(home).await?),
            Command::GuiServe {
                instance,
                allow_development,
            } => proofstorm_app::gui::serve(home, instance, *allow_development).await,
            _ => unreachable!(),
        };
    }
    if let Command::Attach {
        harness,
        project,
        replace,
        dry_run,
        allow_development,
        ..
    }
    | Command::Open {
        harness,
        project,
        replace,
        dry_run,
        allow_development,
        ..
    } = &command
    {
        let home = args
            .home
            .as_ref()
            .context("attachment requires an installed --home; run setup first")?;
        anyhow::ensure!(
            args.context.is_none()
                && args.kubeconfig.is_none()
                && args.database.is_none()
                && args.workspace == DEFAULT_WORKSPACE
                && args.principal == "developer"
                && args.namespace == DEFAULT_NAMESPACE,
            "attachment uses only this installation's private runtime and default workspace; remove overrides"
        );
        let bundle = proofstorm_app::artifacts::root(home)?;
        let plan = proofstorm_app::harness::plan_for(
            *harness,
            home,
            project,
            &bundle,
            *allow_development,
            *replace,
        )?;
        let launch = if let Command::Open { gui, .. } = &command {
            let launch =
                proofstorm_app::harness::launch::detect_for(*harness, &plan.project, !*gui)?;
            if launch.interface == "cli" && !dry_run {
                proofstorm_app::harness::launch::require_terminal()?;
            }
            Some(launch)
        } else {
            None
        };
        if *dry_run {
            return output.show(
                &serde_json::json!({"attachment":plan,"launch":launch,"changes_applied":false}),
            );
        }
        let attached = proofstorm_app::harness::apply(plan).await?;
        output.show(&attached)?;
        if let Some(launch) = launch {
            proofstorm_app::harness::launch::run(&launch)?;
        }
        return Ok(());
    }
    if let Command::ConfigShow | Command::ConfigSet { .. } | Command::ConfigUnset { .. } = &command
    {
        let home = args
            .home
            .as_ref()
            .context("config requires an installation home; installed launchers supply it")?;
        let shown = match &command {
            Command::ConfigSet { pairs } => {
                serde_json::json!({"changes": proofstorm_app::runtime_settings::set(home, pairs)?})
            }
            Command::ConfigUnset { keys } => {
                serde_json::json!({"changes": proofstorm_app::runtime_settings::unset(home, keys)?})
            }
            _ => serde_json::json!({
                "file": proofstorm_app::runtime_settings::path(home),
                "settings": proofstorm_app::runtime_settings::show(
                    &proofstorm_app::runtime_settings::load(home)?
                ),
            }),
        };
        return output.show(&shown);
    }
    if matches!(command, Command::Setup { .. } | Command::Doctor { .. }) {
        let home = args.home.as_ref().context(
            "installed setup/doctor requires --home (installed launchers supply a private default)",
        )?;
        anyhow::ensure!(home.is_absolute(), "--home must be absolute");
        anyhow::ensure!(
            args.context.is_none() && args.kubeconfig.is_none() && args.database.is_none(),
            "setup/doctor refuses context, kubeconfig, and database overrides; use only the installation home"
        );
        anyhow::ensure!(
            args.workspace == DEFAULT_WORKSPACE
                && args.principal == "developer"
                && args.namespace == DEFAULT_NAMESPACE,
            "installed setup/doctor currently requires the default developer, workspace, and namespace"
        );
        if let Command::Doctor {} = command {
            let report = proofstorm_app::bootstrap::doctor(home);
            output.show(&report)?;
            if report["ok"] != true {
                return Err(cli_output::Shown(
                    "installation is not ready; see doctor checks".into(),
                )
                .into());
            }
            return Ok(());
        }
        if let Command::Setup {
            allow_development,
            prepare_only,
            prefetch_all,
            recreate,
            yes,
        } = command
        {
            // Before setup creates it: no installation yet means this is the first setup.
            if !recreate && !home.join("installation.json").exists() {
                output.welcome();
            }
            if recreate {
                let target = proofstorm_app::dev_reset::describe(home)?;
                output.stop();
                if !confirm_reset(
                    home,
                    yes,
                    args.json,
                    "setup --recreate",
                    "Installed release files",
                )? {
                    return Ok(());
                }
                anyhow::ensure!(
                    proofstorm_app::dev_reset::describe(home)? == target,
                    "reset target changed during confirmation; retry"
                );
                output =
                    cli_output::Output::new(args.json, "setup", Some("Recreating installation"));
                proofstorm_app::dev_reset::run(
                    home,
                    target["installation_id"]
                        .as_str()
                        .context("reset identity missing")?,
                    &|report| output.report(report),
                )
                .await?;
            }
            let bundle = proofstorm_app::artifacts::root(home)?;
            let result = proofstorm_app::bootstrap::setup_with_progress(
                home,
                &bundle,
                allow_development,
                prepare_only,
                prefetch_all,
                &|report| output.report(report),
            )?;
            return output.show(&result);
        }
    }
    if let Command::InstallBundle {
        expected_current,
        bundle,
        prefix,
        allow_development,
    } = &command
    {
        return output.show(&proofstorm_app::installer::install_checked(
            bundle,
            prefix,
            *allow_development,
            expected_current.as_deref(),
        )?);
    }
    if let (
        Some(home),
        Command::Init {
            api_port,
            registry_port,
        },
    ) = (&args.home, &command)
    {
        anyhow::ensure!(!home.as_os_str().is_empty(), "--home must not be empty");
        proofstorm_app::installation::Installation::initialize(home, *api_port, *registry_port)?;
    }
    let environment = proofstorm_app::config::Environment::resolve(
        |key| match key {
            "PROOFSTORM_HOME" => args
                .home
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            "PROOFSTORM_KUBECONFIG" => args
                .kubeconfig
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            "PROOFSTORM_DB" => args
                .database
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            "PROOFSTORM_WORKSPACE" => Some(args.workspace.clone()),
            "PROOFSTORM_PRINCIPAL" => Some(args.principal.clone()),
            "PROOFSTORM_CONTEXT" => args.context.clone(),
            "PROOFSTORM_CONTROL_NAMESPACE" => Some(args.namespace.clone()),
            _ => None,
        },
        &std::env::current_dir()?,
    )?;
    if args.json {
        environment.report();
    }
    if let Some(installation) = &environment.installation {
        proofstorm_app::bootstrap::check_deployed_release(installation)?;
    }
    let _runtime_access =
        proofstorm_app::bootstrap::lifecycle::access(environment.installation.as_ref())?;
    if let Some(parent) = environment
        .database
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    let store = Store::open(&environment.database)?;
    if matches!(command, Command::Init { .. }) {
        proofstorm_app::developer::configure(&store, &args.workspace, &args.principal)?;
        return output.show(
            &serde_json::json!({"database":environment.database,"workspace":args.workspace,"principal":args.principal,"context":environment.context,"installation":environment.installation,"kubeconfig":environment.kubeconfig,"capabilities":store.capabilities(&args.workspace,&args.principal)?}),
        );
    }
    if matches!(command, Command::Result { .. })
        && let Command::Result { id } = command
    {
        return output.show(&store.operation(&args.workspace, &args.principal, &id)?);
    }
    if let Command::OpsList {
        name,
        cursor,
        limit,
    } = &command
    {
        let cell = store.resolve_cell(&args.workspace, &args.principal, name)?;
        let (items, next_cursor) = store.instance_activity(
            &args.workspace,
            &args.principal,
            &cell.instance_id,
            cursor,
            *limit,
        )?;
        let items: Vec<proofstorm_view::Activity> = items.into_iter().map(Into::into).collect();
        return output.show(&serde_json::json!({"items":items,"next_cursor":next_cursor}));
    }
    store
        .authorize(&args.workspace, &args.principal, Capability::CellStatus)
        .with_context(|| {
            format!(
                "local permissions missing; run {} dev init",
                proofstorm_app::command_name()
            )
        })?;
    let runtime = environment.runtime().await?;
    let cells = Cells::new(store, runtime, args.workspace, args.principal)
        .with_installation(environment.installation.clone());
    match command {
        Command::Version { .. }
        | Command::Update { .. }
        | Command::DevReset { .. }
        | Command::RuntimeDelete { .. }
        | Command::RuntimeStart { .. }
        | Command::RuntimeStop { .. }
        | Command::CheckoutRegister { .. }
        | Command::Gui { .. }
        | Command::GuiStart { .. }
        | Command::GuiStatus
        | Command::OpsList { .. }
        | Command::GuiServe { .. }
        | Command::Stop
        | Command::Attach { .. }
        | Command::Open { .. }
        | Command::InstallBundle { .. }
        | Command::Setup { .. }
        | Command::Doctor { .. }
        | Command::ConfigShow
        | Command::ConfigSet { .. }
        | Command::ConfigUnset { .. } => {
            unreachable!("release metadata is handled before environment resolution")
        }
        Command::Up {
            name,
            wait,
            preview,
            delete_data,
            delete_retained,
            ..
        } => {
            let spec = spec.context("cell spec was read before startup")?;
            let name = name.as_deref().unwrap_or(&spec.name);
            if preview {
                output.show(&cells.plan_edit(name, &spec, delete_data, &delete_retained)?)?;
                return Ok(());
            }
            let mut view = if delete_data || !delete_retained.is_empty() {
                cells
                    .edit(name, &spec, delete_data, &delete_retained)
                    .await?
            } else {
                cells.up(name, &spec).await?
            };
            let recovery = proofstorm_app::updates::start_recovery(
                cells.runtime.clone(),
                cells.store.clone(),
                cells.workspace.clone(),
                cells.principal.clone(),
                environment.installation.clone(),
            );
            let waited = if wait == 0 {
                Ok(None)
            } else {
                let instance = view.runtime.as_ref().map(|status| &status.instance);
                cells
                    .wait(proofstorm_app::cell::WaitRequest {
                        reference: &view.cell.instance_id,
                        expected_instance_key: instance
                            .map(|instance| instance.instance_key.as_str()),
                        expected_generation: instance.map(|instance| instance.generation),
                        target_phase: InstancePhase::Ready,
                        timeout_seconds: wait,
                    })
                    .await
                    .map(Some)
            };
            recovery.abort();
            if let Some(waited) = waited? {
                view.runtime = Some(waited.status);
            }
            output.show(&view)?;
            if wait != 0
                && !view
                    .runtime
                    .as_ref()
                    .is_some_and(|r| r.phase == InstancePhase::Ready)
            {
                return Err(cli_output::Shown(
                    "cell has not reached Ready; inspect the reported phase and blockers before retrying".into(),
                )
                .into());
            }
        }
        Command::Environment {
            instance_id,
            cursor,
            limit,
            agent_cursor,
            activity_cursor,
            component_cursor,
            link_cursor,
        } => output.show(
            &cells
                .environment(&proofstorm_app::environment::EnvironmentQuery {
                    instance_id,
                    cursor,
                    limit,
                    agent_cursor,
                    activity_cursor,
                    component_cursor,
                    link_cursor,
                })
                .await?,
        )?,
        Command::Status { name, after } => output.show(&cells.inspect(&name, after).await?)?,
        Command::Sync { name, watch } => loop {
            if let Some(installation) = &environment.installation {
                proofstorm_app::bootstrap::lifecycle::ensure_available(&installation.home)?;
            }
            // Re-arm after each snapshot, but never animate during the watch interval.
            output.stop();
            output = cli_output::Output::new(args.json, "sync", Some("Syncing cell activity"));
            cells.sync(&name).await?;
            output.show(&cells.inspect(&name, 0).await?)?;
            if !watch {
                break;
            }
            tokio::select! {_=tokio::signal::ctrl_c()=>break,()=tokio::time::sleep(Duration::from_secs(2))=>{}}
        },
        Command::Export { name, out } => {
            let export = cells.export(&name).await?;
            let content = &export.bundle.content;
            let path = out.unwrap_or_else(|| {
                PathBuf::from(format!(
                    "{}-{}.json",
                    content.cell.name, content.cell.instance_id
                ))
            });
            proofstorm_app::cell::write_export(&path, &export.bundle)?;
            output.show(&serde_json::json!({
                "cell": content.cell.name,
                "instance_id": content.cell.instance_id,
                "file": path,
                "digest": export.bundle.digest,
                "byte_length": export.bundle.byte_length,
                "through_sequence": content.through_sequence,
                "action_count": content.activity.len(),
                "artifact_count": content.artifacts.len(),
                "still_running": export.still_running,
            }))?;
        }
        Command::Exec {
            name,
            component,
            request_id,
            timeout,
            public_output,
            argv,
        } => {
            let request_id = request_id.map_or_else(new_request_id, Ok)?;
            // Preserve retry identity before submission without interleaving with progress.
            output.stop();
            eprintln!("Request: {request_id}; reuse --request-id {request_id} if interrupted");
            output = cli_output::Output::new(args.json, "exec", Some("Running cell command"));
            let command = NativeCommand {
                script: String::new(),
                argv,
                timeout_seconds: timeout,
                output: NativeOutput {
                    mode: if public_output {
                        OutputMode::Public
                    } else {
                        OutputMode::Private
                    },
                    fields: Vec::new(),
                },
                ..Default::default()
            };
            let mut op = cells.exec(&name, &component, command, &request_id).await?;
            let deadline =
                tokio::time::Instant::now() + Duration::from_secs(u64::from(timeout) + 30);
            while matches!(op.phase, OperationPhase::Pending | OperationPhase::Running)
                && tokio::time::Instant::now() < deadline
            {
                cells.sync(&name).await?;
                op = cells
                    .store
                    .operation(&cells.workspace, &cells.principal, &request_id)?;
                if matches!(op.phase, OperationPhase::Pending | OperationPhase::Running) {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
            output.show(&op)?;
            if op.phase != OperationPhase::Succeeded
                || !op.artifact.as_ref().is_some_and(|artifact| {
                    artifact.content["exit_code"] == 0
                        && artifact.content["cleanup_verified"] == true
                        && artifact.content["timed_out"] != true
                        && artifact.content["exit_signal"].is_null()
                })
            {
                return Err(cli_output::Shown(
                    "operation did not report success; inspect its receipt before any retry".into(),
                )
                .into());
            }
        }
        Command::Down { name, wait } => output.show(
            &cells
                .down_with_progress(&name, wait, &|label| output.update(label))
                .await?,
        )?,
        Command::Connect {
            name,
            targets,
            with_links,
            port,
            dir,
        } => {
            let connections = cells.connect_set(&name, &targets, with_links, port).await?;
            // Deleted on every exit below, including SIGTERM and SIGHUP.
            let dir = proofstorm_app::connections::write_dir(&dir, &connections)?;
            output.show(&serde_json::json!({
                "cell": connections[0].descriptor.cell,
                "directory": dir.path(),
                "connections": connections.iter().map(|c| &c.descriptor).collect::<Vec<_>>(),
            }))?;
            // When one tunnel ends (cell closed, access revoked), stop them all.
            let serving =
                futures::future::select_all(connections.into_iter().map(|c| Box::pin(c.serve())));
            tokio::select! {(result, _, _) = serving => result?, result = shutdown_signal() => result?}
        }
        Command::Init { .. } | Command::Result { .. } => {
            unreachable!("handled before connecting to runtime")
        }
    }
    Ok(())
}

/// Ctrl-C, SIGTERM or SIGHUP: all end a foreground command cleanly, so its
/// guards (such as a connection folder) are dropped.
async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result?,
            _ = terminate.recv() => {},
            _ = hangup.recv() => {},
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}

fn read_spec(file: &std::path::Path) -> Result<CellSpec> {
    let bytes = std::fs::read(file).with_context(|| format!("can't read {}", file.display()))?;
    // The parse error names the field, line and column.
    serde_json::from_slice(&bytes)
        .with_context(|| format!("{} isn't a valid cell spec", file.display()))
}

fn new_request_id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|e| anyhow::anyhow!("request identity generation failed: {e}"))?;
    let mut id = String::from("exec-");
    for byte in bytes {
        write!(id, "{byte:02x}")?;
    }
    Ok(id)
}
/// Ask before deleting an installation's cells and runtime storage.
fn confirm_reset(
    home: &std::path::Path,
    yes: bool,
    json: bool,
    command: &str,
    preserved: &str,
) -> Result<bool> {
    use std::io::{IsTerminal, Write};
    if yes {
        return Ok(true);
    }
    anyhow::ensure!(
        !json && std::io::stdin().is_terminal(),
        "{command} deletes all cells and runtime storage; rerun with --yes to confirm"
    );
    eprintln!(
        "Delete all cells and runtime storage for {}?\n{preserved} and other installations are preserved. Close coding-agent sessions first.\nType reset to confirm:",
        home.display()
    );
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if answer.trim() != "reset" {
        eprintln!("Reset cancelled. Nothing changed.");
        return Ok(false);
    }
    Ok(true)
}

fn print(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
