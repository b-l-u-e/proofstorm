//! Public command grammar and application dispatch.
mod action;
mod help;
pub use action::Action;

use clap::{Args as ClapArgs, CommandFactory, FromArgMatches, Parser, Subcommand};
use proofstorm_app::{
    config::{DEFAULT_NAMESPACE, DEFAULT_WORKSPACE},
    harness::Harness,
};
use std::{ffi::OsString, path::PathBuf};

#[derive(ClapArgs)]
pub struct Options {
    /// Print JSON.
    #[arg(long, global = true)]
    pub json: bool,
    /// Installation directory.
    #[arg(long, global = true, env = "PROOFSTORM_HOME", hide_env_values = true)]
    pub home: Option<PathBuf>,
    /// Kubeconfig for an external runtime.
    #[arg(long, global = true, env = "PROOFSTORM_KUBECONFIG", hide = true)]
    pub kubeconfig: Option<PathBuf>,
    /// Cell state database.
    #[arg(long, global = true, env = "PROOFSTORM_DB", hide = true)]
    pub database: Option<PathBuf>,
    /// Authorization workspace.
    #[arg(long, global = true, env = "PROOFSTORM_WORKSPACE", default_value = DEFAULT_WORKSPACE, hide = true)]
    pub workspace: String,
    /// Configured local identity.
    #[arg(
        long,
        global = true,
        env = "PROOFSTORM_PRINCIPAL",
        default_value = "developer",
        hide = true
    )]
    pub principal: String,
    /// External Kubernetes context.
    #[arg(long, global = true, env = "PROOFSTORM_CONTEXT", hide = true)]
    pub context: Option<String>,
    /// Controller namespace.
    #[arg(long, global = true, env = "PROOFSTORM_CONTROL_NAMESPACE", default_value = DEFAULT_NAMESPACE, hide = true)]
    pub namespace: String,
}

#[derive(Parser)]
#[command(
    name = "proofstorm",
    version,
    disable_help_subcommand = true,
    about = "Proofstorm — local cells for Bitcoin, Lightning, and Cashu"
)]
struct Cli {
    #[command(flatten)]
    options: Options,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Set settings, for example controller.cpu.limit=none.
    Set {
        #[arg(required = true, value_name = "KEY=VALUE")]
        pairs: Vec<String>,
    },
    /// Return settings to their defaults.
    Unset {
        #[arg(required = true, value_name = "KEY")]
        keys: Vec<String>,
    },
}

#[derive(Subcommand)]
enum Command {
    /// Install the latest release.
    #[command(
        visible_alias = "upgrade",
        long_about = "Update the files in this managed installation from proofstorm.com. Running cells and services keep their current versions until you follow the reported runtime refresh steps."
    )]
    Update {
        /// Only check availability; do not download or install release files.
        #[arg(long)]
        check: bool,
    },
    /// Prepare and start the local runtime.
    Setup(SetupArgs),
    /// Stop the runtime and GUI; data is kept.
    #[command(
        long_about = "Stop this installation's runtime and GUI. Cells and their persistent storage are kept; start resumes them."
    )]
    Stop(RuntimeLifecycleArgs),
    /// Resume the stopped runtime and its cells.
    #[command(
        long_about = "Resume this installation's saved runtime and wait until its services are ready."
    )]
    Start(RuntimeLifecycleArgs),
    /// Find installation and runtime problems.
    Doctor,
    /// Show or change runtime settings.
    #[command(
        long_about = "Show or change this installation's runtime settings in runtime.toml: the controller's CPU and memory, how much work it runs at once, how long an action may wait to start, and how many whispers each cell may hold. Run setup afterwards to apply them."
    )]
    Config {
        #[command(subcommand)]
        command: Option<ConfigCommand>,
    },
    /// Open or manage the GUI.
    Gui(GuiArgs),
    /// Configure and launch coding agents.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Create or update a cell from a JSON spec.
    Up(UpArgs),
    /// List cells.
    #[command(name = "ls")]
    List(ListArgs),
    /// Show a cell and what needs attention.
    Status {
        /// Cell name or ID.
        #[arg(value_name = "CELL")]
        name: String,
        /// Read recorded activity after this sequence number.
        #[arg(long, default_value_t = 0)]
        after: u64,
    },
    /// Open components to outside tools.
    ///
    /// Each component brings all of its connectable endpoints; COMPONENT:ENDPOINT
    /// narrows to one. Endpoints keep the same local port between sessions.
    Connect {
        /// Cell name or ID.
        #[arg(value_name = "CELL")]
        name: String,
        /// Components, as COMPONENT or COMPONENT:ENDPOINT.
        #[arg(value_name = "COMPONENT", required = true)]
        targets: Vec<String>,
        /// Also connect everything these components depend on (chain,
        /// Lightning, database), following their links.
        #[arg(long)]
        with_links: bool,
        /// Local port for a single endpoint; it is remembered for next time.
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        port: Option<u16>,
        /// New private folder for connection.json and credential files;
        /// deleted on disconnect.
        #[arg(long, value_name = "PATH")]
        dir: PathBuf,
    },
    /// Run and record a command in a component.
    Exec {
        /// Cell name or ID.
        #[arg(value_name = "CELL")]
        name: String,
        /// Component ID.
        component: String,
        /// Operation ID to reuse after interruption.
        #[arg(long)]
        request_id: Option<String>,
        /// Execution deadline in seconds (1–300).
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=300))]
        timeout: u32,
        /// Include stdout/stderr in the recorded result.
        #[arg(long)]
        public_output: bool,
        /// Command and arguments.
        #[arg(last = true, required = true, value_name = "COMMAND")]
        argv: Vec<String>,
    },
    /// Delete a cell and all its data.
    #[command(
        name = "rm",
        long_about = "Delete a cell and its storage. Its whole activity is first saved to ~/.proofstorm/history/<cell>-<instance>.json, the same file storm export writes; if that save fails, nothing is deleted. The cell itself can't be brought back."
    )]
    Remove(RemoveArgs),
    /// Save a cell's recorded activity to a file.
    #[command(
        long_about = "Save a cell's recorded activity to a file: every finished action, its result, the configurations used and workspace captures, with a SHA-256 fingerprint. Exporting again with nothing newly finished gives the same bytes. An export stops before the first action that is still running and names it."
    )]
    Export(ExportArgs),
    /// Inspect recorded operations.
    Ops {
        #[command(subcommand)]
        command: OpsCommand,
    },
    /// Show version and build details.
    Version {
        /// Include embedded build and release details.
        #[arg(long)]
        verbose: bool,
    },
    /// Show command help.
    Help {
        /// Command path, for example: gui start.
        #[arg(value_name = "COMMAND")]
        path: Vec<String>,
    },
    /// Contributor initialization tools.
    #[command(hide = true)]
    Dev {
        #[command(subcommand)]
        command: DevCommand,
    },
    #[command(hide = true)]
    Internal {
        #[command(subcommand)]
        command: InternalCommand,
    },
}

#[derive(ClapArgs)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each field is an independent command-line flag"
)]
struct SetupArgs {
    /// Permit a verified local development bundle.
    #[arg(long, hide = true)]
    allow_development: bool,
    /// Prepare tools without starting the runtime.
    #[arg(long)]
    prepare_only: bool,
    /// Download all cell images now.
    #[arg(long, conflicts_with = "prepare_only")]
    prefetch_all: bool,
    /// Replace the runtime and its state with a fresh installation first; deletes all cells.
    #[arg(long, conflicts_with = "prepare_only")]
    recreate: bool,
    /// Confirm --recreate without prompting.
    #[arg(long, requires = "recreate")]
    yes: bool,
}

#[derive(ClapArgs)]
struct RuntimeLifecycleArgs {
    /// Seconds with no progress before giving up on active work, shutdown or
    /// readiness. A slow start or stop that keeps moving never times out.
    #[arg(long, default_value_t = 300, value_parser = clap::value_parser!(u32).range(1..=3600))]
    timeout: u32,
}

#[derive(ClapArgs)]
#[command(subcommand_precedence_over_arg = true)]
struct GuiArgs {
    #[command(subcommand)]
    command: Option<GuiCommand>,
    /// Project folder; defaults to the current directory.
    #[arg(long, value_name = "PATH")]
    project: Option<PathBuf>,
    /// Permit a verified local development bundle.
    #[arg(long, global = true, hide = true)]
    allow_development: bool,
}

#[derive(Subcommand)]
enum GuiCommand {
    /// Open the GUI in your browser.
    Open {
        /// Project folder.
        #[arg(long, value_name = "PATH")]
        project: Option<PathBuf>,
    },
    /// Print the GUI's link for any browser on this machine, without opening one.
    Link {
        /// Project folder; defaults to the current directory.
        #[arg(long, value_name = "PATH")]
        project: Option<PathBuf>,
    },
    /// Start the GUI service without a browser.
    Start {
        /// Address to listen on, such as 0.0.0.0:7867 to let other machines
        /// view the GUI; kept for later starts. Default 127.0.0.1:7867.
        #[arg(long, value_name = "ADDRESS:PORT")]
        listen: Option<std::net::SocketAddr>,
    },
    /// Stop the GUI service; cells keep running.
    Stop,
    /// Show GUI service status.
    Status,
}

#[derive(ClapArgs)]
struct AgentArgs {
    /// Coding agent.
    #[arg(value_enum, value_name = "AGENT")]
    harness: Harness,
    /// Project folder.
    #[arg(long, default_value = ".", value_name = "PATH")]
    project: PathBuf,
    /// Back up and replace an existing MCP connection.
    #[arg(long)]
    replace: bool,
    /// Preview configuration and access changes.
    #[arg(long)]
    dry_run: bool,
    /// Permit a verified local development bundle.
    #[arg(long, hide = true)]
    allow_development: bool,
}

#[derive(Subcommand)]
enum AgentCommand {
    /// Launch a coding agent with Proofstorm.
    Open {
        #[command(flatten)]
        agent: AgentArgs,
        /// Launch the desktop app (macOS).
        #[arg(long)]
        desktop: bool,
    },
    /// Configure tools for the agent.
    Configure(AgentArgs),
}

#[derive(ClapArgs)]
struct UpArgs {
    /// JSON cell specification.
    file: PathBuf,
    /// Override the cell name.
    #[arg(long)]
    name: Option<String>,
    /// Preview an edit; saves the plan locally.
    #[arg(long)]
    preview: bool,
    /// Delete data for components removed by this edit.
    #[arg(long = "delete-removed-data")]
    delete_data: bool,
    /// Delete retained data for these component IDs.
    #[arg(
        long = "delete-retained-data",
        value_delimiter = ',',
        value_name = "COMPONENTS"
    )]
    delete_retained: Vec<String>,
    /// Seconds to wait for readiness (0–120); 0 returns after acceptance.
    #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u32).range(0..=120))]
    wait: u32,
}

#[derive(ClapArgs)]
struct RemoveArgs {
    /// Cell to delete, including its data.
    #[arg(value_name = "CELL")]
    name: String,
    /// Seconds to wait for verified removal.
    #[arg(long, default_value_t = 120)]
    wait: u32,
}

#[derive(ClapArgs)]
struct ListArgs {
    /// Filter by runtime instance ID.
    #[arg(long)]
    instance_id: Option<String>,
    /// Next-page cursor.
    #[arg(long, default_value = "")]
    cursor: String,
    /// Maximum cells per page (1–50).
    #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=50))]
    limit: u32,
    /// Continue the agents page in detailed JSON output.
    #[arg(long, default_value = "", hide = true)]
    agent_cursor: String,
    /// Continue the activity page in detailed JSON output.
    #[arg(long, default_value = "", hide = true)]
    activity_cursor: String,
    /// Continue the components page in detailed JSON output.
    #[arg(long, default_value = "", hide = true)]
    component_cursor: String,
    /// Continue the links page in detailed JSON output.
    #[arg(long, default_value = "", hide = true)]
    link_cursor: String,
}

#[derive(Subcommand)]
enum OpsCommand {
    /// List recorded operations.
    Ls {
        /// Cell name or ID.
        #[arg(value_name = "CELL")]
        name: String,
        /// Next-page cursor.
        #[arg(long, default_value = "")]
        cursor: String,
        /// Maximum operations per page (1–50).
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=50))]
        limit: u32,
    },
    /// Show a recorded operation.
    Show {
        /// Operation identifier printed by exec.
        id: String,
    },
    /// Collect operation results into history.
    Sync(SyncArgs),
}

#[derive(ClapArgs)]
struct ExportArgs {
    /// Cell name or ID.
    #[arg(value_name = "CELL")]
    name: String,
    /// File to write; defaults to <cell>-<instance>.json in this folder.
    #[arg(long, value_name = "FILE")]
    out: Option<PathBuf>,
}

#[derive(ClapArgs)]
struct SyncArgs {
    /// Cell name or ID.
    #[arg(value_name = "CELL")]
    name: String,
    /// Keep collecting every two seconds until Ctrl-C.
    #[arg(long)]
    watch: bool,
}

#[derive(Subcommand)]
enum DevCommand {
    /// Initialize local state and permissions.
    Init(InitArgs),
    /// Delete this checkout's runtime and cell storage; preserve build caches.
    Reset {
        /// Confirm deletion without prompting (required for scripts and --json).
        #[arg(long)]
        yes: bool,
    },
}

#[derive(ClapArgs)]
struct InitArgs {
    /// Reserve this API port when creating an installation (requires --home).
    #[arg(long, requires = "home", value_parser = clap::value_parser!(u16).range(1..))]
    api_port: Option<u16>,
    /// Reserve this registry port when creating an installation (requires --home).
    #[arg(long, requires = "home", value_parser = clap::value_parser!(u16).range(1..))]
    registry_port: Option<u16>,
}

#[derive(Subcommand)]
enum InternalCommand {
    /// Permanently retire one explicitly identified runtime; retain diagnostic state.
    RuntimeDelete {
        /// Full installation ID, not a cluster name or short prefix.
        #[arg(long)]
        installation_id: String,
    },
    /// Register verified checkout artifacts with a development installation.
    CheckoutRegister(RegisterArgs),
    /// Install a verified local bundle into a user-owned prefix.
    InstallBundle(InstallArgs),
    /// Run the private worker for this installation's managed GUI.
    GuiServe(WorkerArgs),
}

#[derive(ClapArgs)]
struct RegisterArgs {
    #[arg(long)]
    source: PathBuf,
    #[arg(long)]
    resources: PathBuf,
    #[arg(long)]
    web_dist: PathBuf,
    #[arg(long)]
    mcp: PathBuf,
}

#[derive(ClapArgs)]
struct InstallArgs {
    /// Require this active bundle ID under the installation lock.
    #[arg(long)]
    expected_current: Option<String>,
    /// Unpacked, verified bundle directory.
    #[arg(long)]
    bundle: PathBuf,
    /// Absolute destination prefix for binaries and managed installation files.
    #[arg(long)]
    prefix: PathBuf,
    /// Permit a verified local development bundle.
    #[arg(long)]
    allow_development: bool,
}

#[derive(ClapArgs)]
struct WorkerArgs {
    #[arg(long)]
    instance: String,
    #[arg(long)]
    allow_development: bool,
}

impl AgentArgs {
    fn action(self, desktop: Option<bool>) -> Action {
        let Self {
            harness,
            project,
            replace,
            dry_run,
            allow_development,
        } = self;
        match desktop {
            Some(gui) => Action::Open {
                harness,
                project,
                replace,
                dry_run,
                allow_development,
                gui,
            },
            None => Action::Attach {
                harness,
                project,
                replace,
                dry_run,
                allow_development,
            },
        }
    }
}

impl Command {
    #[allow(
        clippy::too_many_lines,
        reason = "command normalization maps each public command to its application action"
    )]
    fn action(self) -> Result<Action, clap::Error> {
        Ok(match self {
            Self::Update { check } => Action::Update { check },
            Self::Stop(args) => Action::RuntimeStop {
                timeout: args.timeout,
            },
            Self::Start(args) => Action::RuntimeStart {
                timeout: args.timeout,
            },
            Self::Setup(SetupArgs {
                allow_development,
                prepare_only,
                prefetch_all,
                recreate,
                yes,
            }) => Action::Setup {
                allow_development,
                prepare_only,
                prefetch_all,
                recreate,
                yes,
            },
            Self::Doctor => Action::Doctor {},
            Self::Config { command } => match command {
                None => Action::ConfigShow,
                Some(ConfigCommand::Set { pairs }) => Action::ConfigSet { pairs },
                Some(ConfigCommand::Unset { keys }) => Action::ConfigUnset { keys },
            },
            Self::Gui(GuiArgs {
                command,
                project,
                allow_development,
            }) => {
                if matches!(
                    command,
                    Some(GuiCommand::Start { .. } | GuiCommand::Stop | GuiCommand::Status)
                ) && project.is_some()
                {
                    return Err(clap::Error::raw(
                        clap::error::ErrorKind::ArgumentConflict,
                        "--project applies to gui open or gui link",
                    ));
                }
                let no_open = matches!(command, Some(GuiCommand::Link { .. }));
                match command {
                    Some(GuiCommand::Stop) => Action::Stop,
                    Some(GuiCommand::Status) => Action::GuiStatus,
                    Some(GuiCommand::Start { listen }) => Action::GuiStart {
                        allow_development,
                        listen,
                    },
                    Some(
                        GuiCommand::Open { project: selected }
                        | GuiCommand::Link { project: selected },
                    ) => {
                        if project.is_some() && selected.is_some() {
                            return Err(clap::Error::raw(
                                clap::error::ErrorKind::ArgumentConflict,
                                "pass --project once",
                            ));
                        }
                        Action::Gui {
                            project: selected.or(project).unwrap_or_else(|| PathBuf::from(".")),
                            allow_development,
                            no_open,
                        }
                    }
                    None => Action::Gui {
                        project: project.unwrap_or_else(|| PathBuf::from(".")),
                        allow_development,
                        no_open: false,
                    },
                }
            }
            Self::Agent {
                command: AgentCommand::Open { agent, desktop },
            } => agent.action(Some(desktop)),
            Self::Agent {
                command: AgentCommand::Configure(agent),
            } => agent.action(None),
            Self::Up(UpArgs {
                file,
                name,
                preview,
                delete_data,
                delete_retained,
                wait,
            }) => Action::Up {
                file,
                name,
                preview,
                delete_data,
                delete_retained,
                wait,
            },
            Self::Remove(RemoveArgs { name, wait }) => Action::Down { name, wait },
            Self::Status { name, after } => Action::Status { name, after },
            Self::List(ListArgs {
                instance_id,
                cursor,
                limit,
                agent_cursor,
                activity_cursor,
                component_cursor,
                link_cursor,
            }) => Action::Environment {
                instance_id,
                cursor,
                limit,
                agent_cursor,
                activity_cursor,
                component_cursor,
                link_cursor,
            },
            Self::Connect {
                name,
                targets,
                with_links,
                port,
                dir,
            } => Action::Connect {
                name,
                targets,
                with_links,
                port,
                dir,
            },
            Self::Exec {
                name,
                component,
                request_id,
                timeout,
                public_output,
                argv,
            } => Action::Exec {
                name,
                component,
                request_id,
                timeout,
                public_output,
                argv,
            },
            Self::Ops {
                command:
                    OpsCommand::Ls {
                        name,
                        cursor,
                        limit,
                    },
            } => Action::OpsList {
                name,
                cursor,
                limit,
            },
            Self::Ops {
                command: OpsCommand::Show { id },
            } => Action::Result { id },
            Self::Export(ExportArgs { name, out }) => Action::Export { name, out },
            Self::Ops {
                command: OpsCommand::Sync(SyncArgs { name, watch }),
            } => Action::Sync { name, watch },
            Self::Dev {
                command:
                    DevCommand::Init(InitArgs {
                        api_port,
                        registry_port,
                    }),
            } => Action::Init {
                api_port,
                registry_port,
            },
            Self::Version { verbose } => Action::Version { verbose },
            Self::Dev {
                command: DevCommand::Reset { yes },
            } => Action::DevReset { yes },
            Self::Internal {
                command: InternalCommand::RuntimeDelete { installation_id },
            } => Action::RuntimeDelete { installation_id },
            Self::Internal {
                command:
                    InternalCommand::CheckoutRegister(RegisterArgs {
                        source,
                        resources,
                        web_dist,
                        mcp,
                    }),
            } => Action::CheckoutRegister {
                source,
                resources,
                web_dist,
                mcp,
            },
            Self::Internal {
                command:
                    InternalCommand::InstallBundle(InstallArgs {
                        expected_current,
                        bundle,
                        prefix,
                        allow_development,
                    }),
            } => Action::InstallBundle {
                expected_current,
                bundle,
                prefix,
                allow_development,
            },
            Self::Internal {
                command:
                    InternalCommand::GuiServe(WorkerArgs {
                        instance,
                        allow_development,
                    }),
            } => Action::GuiServe {
                instance,
                allow_development,
            },
            Self::Help { .. } => unreachable!("help is handled before action normalization"),
        })
    }
}

fn help_tree(program: &'static str) -> clap::Command {
    let mut tree = Cli::command().bin_name(program);
    tree.build();
    let page = help::main_page(&tree, program);
    tree.override_help(page)
}

fn help(mut command: clap::Command, path: &[String], program: &str) -> clap::Error {
    let advanced = path.first().is_some_and(|part| part == "advanced");
    let path = if advanced { &path[1..] } else { path };
    // Build first so inherited globals are available when rendering a nested command.
    command.build();
    for name in path {
        let Some(child) = command
            .get_subcommands()
            .find(|child| {
                child.get_name() == name || child.get_all_aliases().any(|alias| alias == name)
            })
            .cloned()
        else {
            return clap::Error::raw(
                clap::error::ErrorKind::InvalidSubcommand,
                format!("unknown command {name:?}; run {program} help"),
            );
        };
        command = child;
    }
    if advanced {
        let ids: Vec<_> = command
            .get_arguments()
            .filter(|arg| arg.is_hide_set())
            .map(|arg| arg.get_id().clone())
            .collect();
        for id in ids {
            command = command.mut_arg(id, |arg| arg.hide(false).hide_env_values(true));
        }
        if path.is_empty() {
            // The full generated page, not the grouped one.
            command = command
                .override_help(clap::builder::Resettable::<clap::builder::StyledStr>::Reset)
                .mut_subcommand("dev", |c| c.hide(false))
                .after_help(format!("External overrides require an external runtime.\n\nContributor tools: {program} dev --help\nAll command flags: {program} help advanced <command>\n\nManual install (use the bundle’s executable):\n  {program} internal install-bundle --bundle PATH --prefix PATH"));
        }
    }
    // Let clap render a successful help response without reparsing the selected command.
    clap::Command::new(program.to_owned())
        .override_help(command.render_help())
        .try_get_matches_from([program, "--help"])
        .expect_err("the help flag returns a display error")
}

pub(crate) fn try_parse_from(
    input: impl IntoIterator<Item = OsString>,
    program: &'static str,
) -> Result<(Options, Action), clap::Error> {
    let mut tree = help_tree(program);
    let matches = tree.try_get_matches_from_mut(input)?;
    let cli = Cli::from_arg_matches(&matches)?;
    match cli.command {
        None => Err(help(tree, &[], program)),
        Some(Command::Help { path }) => Err(help(tree, &path, program)),
        Some(command) => Ok((cli.options, command.action()?)),
    }
}

pub fn parse() -> (Options, Action) {
    try_parse_from(std::env::args_os(), proofstorm_app::command_name()).unwrap_or_else(|error| {
        let args: Vec<String> = std::env::args().skip(1).collect();
        crate::cli_output::exit_usage_error(&error, &args)
    })
}

/// Every command and flag, for recognizing commands named in messages.
pub fn command_tree() -> clap::Command {
    Cli::command()
}

#[cfg(test)]
mod tests;
