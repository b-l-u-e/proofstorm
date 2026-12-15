//! Durable identity and pure runtime configuration for an isolated installation.
//! Creating an installation does not contact Docker or Kubernetes.
use anyhow::{Context, Result, bail, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fmt::Write as _,
    fs,
    io::Write as _,
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    time::Duration,
};

pub const CATALOG_REGISTRY: &str = "proofstorm-registry.localhost:5000";
pub const OWNER_LABEL: &str = "proofstorm.dev/installation";
pub const MANIFEST: &str = "installation.json";
/// The saved cells, in the installation home.
pub const DATABASE: &str = "proofstorm.sqlite3";
/// Kubelet deletes unused images only at 85% of the node filesystem, which under
/// Docker Desktop is the whole VM disk. Delete images unused for a day instead;
/// nodes pull them again from the installation registry or upstream. The age
/// must exceed k3s's two-minute minimum or kubelet refuses to start.
const NODE_IMAGE_CLEANUP: &str = "apiVersion: kubelet.config.k8s.io/v1beta1\nkind: KubeletConfiguration\nimageMaximumGCAge: 24h\n";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Installation {
    /// Pins the naming scheme: v1 uses `pst-<28 hex>`, v2 `proofstorm-<8 hex>`.
    pub format_version: u32,
    pub id: String,
    pub home: PathBuf,
    pub api_port: u16,
    pub registry_port: u16,
}

/// An OS-process-lifetime `SQLite` lock. A crash releases the transaction.
pub struct InstallationGuard(Connection, Option<Connection>);

impl Drop for InstallationGuard {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("ROLLBACK");
        if let Some(checkout) = &self.1 {
            let _ = checkout.execute_batch("ROLLBACK");
        }
    }
}

impl Installation {
    /// Serialize all future setup/reset mutations using this same guard.
    pub fn lock(home: &Path) -> Result<InstallationGuard> {
        Self::lock_within(home, Duration::ZERO)
    }

    /// As [`Self::lock`], waiting up to `wait` for another operation to finish.
    pub fn lock_within(home: &Path, wait: Duration) -> Result<InstallationGuard> {
        let checkout = crate::dev_reset::checkout_guard(home, wait)?;
        crate::dev_reset::check_pending(home)?;
        Self::lock_state(home, checkout, wait)
    }

    pub(crate) fn lock_state(
        home: &Path,
        checkout: Option<Connection>,
        wait: Duration,
    ) -> Result<InstallationGuard> {
        private_directory(home)?;
        let path = home.join("installation-lock.sqlite3");
        create_private_file(&path)?;
        let db = Connection::open(&path)?;
        db.busy_timeout(wait)?;
        db.execute_batch("BEGIN IMMEDIATE")
            .context("another installation operation is running; retry when it finishes")?;
        Ok(InstallationGuard(db, checkout))
    }

    /// Initialize once. Explicit ports on retries must match the saved ports.
    /// Port discovery is provisional; setup must check availability again.
    pub fn initialize(
        home: &Path,
        api_port: Option<u16>,
        registry_port: Option<u16>,
    ) -> Result<Self> {
        let _guard = Self::lock(home)?;
        let home = home.canonicalize()?;
        if home.join(MANIFEST).try_exists()? {
            let installation = Self::load(&home)?;
            ensure!(
                api_port.is_none_or(|port| port == installation.api_port)
                    && registry_port.is_none_or(|port| port == installation.registry_port),
                "requested ports differ from this installation's saved ports"
            );
            installation.write_runtime_config()?;
            return Ok(installation);
        }
        let installation = Self::fresh(&home, api_port, registry_port)?;
        installation.activate_fresh()?;
        Ok(installation)
    }

    pub(crate) fn fresh(
        home: &Path,
        api_port: Option<u16>,
        registry_port: Option<u16>,
    ) -> Result<Self> {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random)
            .map_err(|error| anyhow::anyhow!("installation ID: {error}"))?;
        let mut id = String::with_capacity(32);
        for byte in random {
            write!(id, "{byte:02x}")?;
        }
        // Keep both sockets alive until distinct choices have been recorded.
        let api = available_port(api_port)?;
        let registry = available_port(registry_port)?;
        let installation = Self {
            format_version: 2,
            id,
            home: home.to_path_buf(),
            api_port: api.local_addr()?.port(),
            registry_port: registry.local_addr()?.port(),
        };
        Ok(installation)
    }

    pub(crate) fn activate_fresh(&self) -> Result<()> {
        private_directory(&self.home)?;
        let manifest = self.home.join(MANIFEST);
        if manifest.try_exists()? {
            ensure!(
                Self::load(&self.home)? == *self,
                "replacement installation changed during reset"
            );
        } else {
            write_new_private(&manifest, &serde_json::to_vec_pretty(self)?)?;
        }
        self.write_runtime_config()
    }

    /// Reading configuration never initializes an environment or adopts a cluster.
    pub fn load(home: &Path) -> Result<Self> {
        let home = home.canonicalize().with_context(|| {
            format!(
                "installation home {} is missing; run setup first",
                home.display()
            )
        })?;
        let path = home.join(MANIFEST);
        let bytes = fs::read(&path).with_context(|| {
            format!(
                "Proofstorm isn't set up in {}; run {} setup",
                home.display(),
                crate::command_name()
            )
        })?;
        let installation: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid installation manifest {}", path.display()))?;
        ensure!(
            matches!(installation.format_version, 1 | 2),
            "unsupported installation format"
        );
        ensure!(
            installation.id.len() == 32
                && installation
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "invalid installation ID"
        );
        ensure!(
            installation.home == home,
            "installation belongs to a different home; copied installation state cannot adopt its runtime"
        );
        ensure!(
            installation.api_port != 0
                && installation.registry_port != 0
                && installation.api_port != installation.registry_port,
            "invalid installation ports"
        );
        Ok(installation)
    }

    #[must_use]
    pub fn cluster_name(&self) -> String {
        // Never rename a saved runtime on upgrade. Both schemes fit k3d's
        // 32-character limit; the full ID remains the ownership identity.
        // Setup rejects occupied names before creating any Docker resources.
        if self.format_version == 1 {
            format!("pst-{}", self.id.chars().take(28).collect::<String>())
        } else {
            format!("proofstorm-{}", self.id.chars().take(8).collect::<String>())
        }
    }

    #[must_use]
    pub fn context(&self) -> String {
        format!("k3d-{}", self.cluster_name())
    }

    #[must_use]
    pub fn network_name(&self) -> String {
        self.context()
    }

    #[must_use]
    pub fn registry_name(&self) -> String {
        format!("k3d-{}-registry", self.cluster_name())
    }

    #[must_use]
    pub fn registry_endpoint(&self) -> String {
        format!("http://{}:5000", self.registry_name())
    }

    #[must_use]
    pub fn host_registry(&self) -> String {
        format!("127.0.0.1:{}", self.registry_port)
    }

    #[must_use]
    pub fn database(&self) -> PathBuf {
        self.home.join(DATABASE)
    }

    #[must_use]
    pub fn kubeconfig(&self) -> PathBuf {
        self.home.join("kubeconfig")
    }

    #[must_use]
    pub fn cluster_config_path(&self) -> PathBuf {
        self.home.join("k3d.yaml")
    }

    /// Whether setup has tried to create this installation's cluster: the
    /// receipt is written right after any create attempt, even a failed one.
    fn cluster_attempted(&self) -> Result<bool> {
        Ok(self.home.join("runtime-resources.json").try_exists()?
            || self.home.join("runtime-owner.json").try_exists()?)
    }

    /// The cluster's agent nodes: the count its saved k3d configuration
    /// created, else the count `runtime.toml` would create.
    ///
    /// # Errors
    ///
    /// An unreadable saved configuration or `runtime.toml`.
    pub fn cluster_agents(&self) -> Result<u16> {
        let path = self.cluster_config_path();
        if path.try_exists()? {
            let saved: Value = serde_json::from_slice(&fs::read(&path)?)
                .context("saved k3d configuration is not valid JSON")?;
            return saved["agents"]
                .as_u64()
                .and_then(|agents| u16::try_from(agents).ok())
                .context("saved k3d configuration has no agent count");
        }
        Ok(crate::runtime_settings::load(&self.home)?
            .cluster
            .agents
            .unwrap_or(1))
    }

    /// JSON is also valid YAML. Keep catalog digests unchanged and route pulls
    /// through the private Docker network's registry endpoint.
    /// The cluster this release creates with default settings.
    #[must_use]
    pub fn cluster_config(&self) -> Value {
        self.cluster_config_for(&proofstorm_core::ClusterSettings::default())
    }

    /// The cluster to create for the user's `cluster.*` runtime settings.
    #[must_use]
    pub fn cluster_config_for(&self, cluster: &proofstorm_core::ClusterSettings) -> Value {
        let mut extra_args = vec![
            json!({"arg": "--disable=traefik", "nodeFilters": ["server:*"]}),
            json!({"arg": "--disable=servicelb", "nodeFilters": ["server:*"]}),
            json!({"arg": "--disable-default-registry-endpoint", "nodeFilters": ["server:*", "agent:*"]}),
        ];
        extra_args.extend(max_pods_args(cluster.max_pods_per_node));
        let mirrors =
            json!({"mirrors": {CATALOG_REGISTRY: {"endpoint": [self.registry_endpoint()]}}});
        json!({
            "apiVersion": "k3d.io/v1alpha5", "kind": "Simple",
            "metadata": {"name": self.cluster_name()},
            "image": k3s_image(pinned_k3s()),
            "servers": 1, "agents": cluster.agents.unwrap_or(1),
            // k3d asks Docker for a free subnet and creates the network with it
            // set explicitly. Docker before 29.0.4 accepts the fixed addresses
            // `storm stop` pins only on such a network.
            "subnet": "auto",
            "kubeAPI": {"host": "127.0.0.1", "hostIP": "127.0.0.1", "hostPort": self.api_port.to_string()},
            "registries": {
                "create": {"name": self.registry_name(), "host": "127.0.0.1", "hostPort": self.registry_port.to_string()},
                // k3d interprets a single-line string as a file path, not inline config.
                "config": format!("{mirrors:#}")
            },
            // k3s reads kubelet drop-ins only when a node is created.
            "files": [{
                "description": "Delete node images unused for a day",
                "source": NODE_IMAGE_CLEANUP,
                "destination": "/var/lib/rancher/k3s/agent/etc/kubelet.conf.d/50-proofstorm-image-gc.conf",
                "nodeFilters": ["server:*", "agent:*"]
            }],
            "options": {
                "kubeconfig": {"updateDefaultKubeconfig": false, "switchCurrentContext": false},
                "k3d": {"wait": true, "timeout": "120s"},
                "k3s": {"extraArgs": extra_args},
                "runtime": {"labels": [{"label": format!("{OWNER_LABEL}={}", self.id), "nodeFilters": ["server:*", "agent:*", "loadbalancer"]}]}
            }
        })
    }

    /// A typed command description for setup. Export kubeconfig through stdout
    /// (`k3d kubeconfig get NAME`), never by merging the user's config.
    #[must_use]
    pub fn creation_command(&self, k3d: &Path) -> std::process::Command {
        let mut command = std::process::Command::new(k3d);
        // Viper gives K3D_* variables precedence over the generated config.
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("K3D_") {
                command.env_remove(key);
            }
        }
        command
            .args(["cluster", "create", "--config"])
            .arg(self.cluster_config_path())
            .args([
                "--kubeconfig-update-default=false",
                "--kubeconfig-switch-context=false",
            ])
            .env("KUBECONFIG", self.kubeconfig());
        command
    }

    fn write_runtime_config(&self) -> Result<()> {
        let cluster = crate::runtime_settings::load(&self.home)?.cluster;
        let config = self.cluster_config_for(&cluster);
        let bytes = serde_json::to_vec_pretty(&config)?;
        let path = self.cluster_config_path();
        if path.try_exists()? {
            let saved = fs::read(&path)?;
            if saved == bytes || comparable(&saved, &config).is_some_and(|saved| saved == config) {
                return Ok(());
            }
            if let Some(image) = superseded_k3s(&saved, &config) {
                bail!(
                    "this installation's cluster runs {image}, but this release requires {}; Kubernetes cannot be upgraded in place. Run storm setup --recreate to replace the runtime, which deletes all cells",
                    config["image"].as_str().unwrap_or_default()
                );
            }
            if comparable(&saved, &config).map(|saved| without_sizing(&saved))
                == Some(without_sizing(&config))
            {
                // Sizing applies when the cluster is created, so until a create
                // has been attempted it may still change.
                if !self.cluster_attempted()? {
                    fs::remove_file(&path)?;
                    return write_new_private(&path, &bytes);
                }
                bail!(
                    "cluster.agents and cluster.max_pods_per_node apply when the cluster is created. Run storm setup --recreate to replace the runtime, which deletes all cells, or storm config unset them"
                );
            }
            bail!(
                "generated k3d configuration differs from saved installation; refusing to overwrite it"
            );
        }
        write_new_private(&path, &bytes)
    }
}

/// Kubelet and controller-manager arguments for a pod limit other than k3s's.
/// Each node's pod range must hold that many addresses plus two, so a limit
/// above what a /24 holds also narrows the per-node range's mask.
fn max_pods_args(max_pods: Option<u32>) -> Vec<Value> {
    let Some(max_pods) =
        max_pods.filter(|pods| *pods != proofstorm_core::DEFAULT_MAX_PODS_PER_NODE)
    else {
        return Vec::new();
    };
    let mut args = vec![json!({"arg": format!("--kubelet-arg=max-pods={max_pods}"),
        "nodeFilters": ["server:*", "agent:*"]})];
    let host_bits = (max_pods + 2).next_power_of_two().trailing_zeros().max(8);
    if host_bits > 8 {
        args.push(json!({"arg": format!("--kube-controller-manager-arg=node-cidr-mask-size={}", 32 - host_bits),
            "nodeFilters": ["server:*"]}));
    }
    args
}

/// A cluster configuration with its sizing settings removed, so a sizing-only
/// change can be told apart from any other difference.
fn without_sizing(config: &Value) -> Value {
    let mut config = config.clone();
    config["agents"] = Value::Null;
    if let Some(args) = config["options"]["k3s"]["extraArgs"].as_array_mut() {
        args.retain(|arg| {
            let arg = arg["arg"].as_str().unwrap_or_default();
            !arg.starts_with("--kubelet-arg=max-pods=")
                && !arg.starts_with("--kube-controller-manager-arg=node-cidr-mask-size=")
        });
    }
    config
}

pub(crate) fn k3s_image(version: &str) -> String {
    format!("docker.io/rancher/k3s:{version}")
}

/// The k3s image recorded when this installation's cluster was configured.
pub(crate) fn saved_k3s_image(home: &Path) -> Option<String> {
    let saved: Value = serde_json::from_slice(&fs::read(home.join("k3d.yaml")).ok()?).ok()?;
    saved.get("image")?.as_str().map(str::to_owned)
}

/// A saved configuration as compared with this release's. Clusters created
/// before node image cleanup or the fixed subnet keep running without them
/// until recreated.
fn comparable(saved: &[u8], generated: &Value) -> Option<Value> {
    let mut saved: Value = serde_json::from_slice(saved).ok()?;
    let fields = saved.as_object_mut()?;
    for added in ["files", "subnet"] {
        fields
            .entry(added)
            .or_insert_with(|| generated[added].clone());
    }
    Some(saved)
}

/// The saved k3s image, when a release pin change is the only difference.
fn superseded_k3s(saved: &[u8], generated: &Value) -> Option<String> {
    let mut saved = comparable(saved, generated)?;
    let image = saved.get("image")?.as_str()?.to_owned();
    saved["image"] = generated["image"].clone();
    (saved == *generated).then_some(image)
}

fn available_port(requested: Option<u16>) -> Result<TcpListener> {
    ensure!(
        requested != Some(0),
        "explicit ports must be nonzero; omit the port for automatic selection"
    );
    TcpListener::bind((Ipv4Addr::LOCALHOST, requested.unwrap_or(0)))
        .context("installation port is unavailable; choose another port")
}

fn pinned_k3s() -> &'static str {
    include_str!("../../../tools/versions.env")
        .lines()
        .find_map(|line| line.strip_prefix("K3S_VERSION="))
        .expect("checked-in tools/versions.env must pin K3S_VERSION")
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}

fn create_private_file(path: &Path) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn write_new_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(path.parent().context("missing parent")?)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests;
