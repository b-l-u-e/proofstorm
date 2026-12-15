//! Normalized application actions.
use proofstorm_app::harness::Harness;
use std::path::PathBuf;

#[derive(Debug)]
pub enum Action {
    RuntimeStop {
        timeout: u32,
    },
    RuntimeStart {
        timeout: u32,
    },
    Update {
        check: bool,
    },
    DevReset {
        yes: bool,
    },
    RuntimeDelete {
        installation_id: String,
    },
    CheckoutRegister {
        source: PathBuf,
        resources: PathBuf,
        web_dist: PathBuf,
        mcp: PathBuf,
    },
    Gui {
        project: PathBuf,
        allow_development: bool,
        no_open: bool,
    },
    Stop,
    GuiServe {
        instance: String,
        allow_development: bool,
    },
    Attach {
        harness: Harness,
        project: PathBuf,
        replace: bool,
        dry_run: bool,
        allow_development: bool,
    },
    Open {
        harness: Harness,
        project: PathBuf,
        gui: bool,
        replace: bool,
        dry_run: bool,
        allow_development: bool,
    },
    Setup {
        allow_development: bool,
        prepare_only: bool,
        prefetch_all: bool,
        recreate: bool,
        yes: bool,
    },
    Doctor {},
    ConfigShow,
    ConfigSet {
        pairs: Vec<String>,
    },
    ConfigUnset {
        keys: Vec<String>,
    },
    InstallBundle {
        expected_current: Option<String>,
        bundle: PathBuf,
        prefix: PathBuf,
        allow_development: bool,
    },
    Init {
        api_port: Option<u16>,
        registry_port: Option<u16>,
    },
    Up {
        preview: bool,
        delete_data: bool,
        delete_retained: Vec<String>,
        file: PathBuf,
        name: Option<String>,
        wait: u32,
    },
    Status {
        name: String,
        after: u64,
    },
    Environment {
        instance_id: Option<String>,
        cursor: String,
        limit: u32,
        agent_cursor: String,
        activity_cursor: String,
        component_cursor: String,
        link_cursor: String,
    },
    Sync {
        name: String,
        watch: bool,
    },
    Export {
        name: String,
        out: Option<PathBuf>,
    },
    Exec {
        name: String,
        component: String,
        request_id: Option<String>,
        timeout: u32,
        public_output: bool,
        argv: Vec<String>,
    },
    Result {
        id: String,
    },
    Down {
        name: String,
        wait: u32,
    },
    Connect {
        name: String,
        targets: Vec<String>,
        with_links: bool,
        port: Option<u16>,
        dir: PathBuf,
    },
    GuiStart {
        allow_development: bool,
        listen: Option<std::net::SocketAddr>,
    },
    GuiStatus,
    Version {
        verbose: bool,
    },
    OpsList {
        name: String,
        cursor: String,
        limit: u32,
    },
}
