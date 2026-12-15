use anyhow::{Context, Result, ensure};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::{
    fmt::Write as _,
    fs,
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) const RECORD: &str = "gui-process.json";
/// The address the user chose with `gui start --listen`, kept for later starts.
pub(super) const SETTINGS: &str = "gui-settings.json";
/// Where the GUI listens until the user chooses: this machine only, on a port
/// that stays the same across restarts unless another program holds it.
pub(super) const DEFAULT_LISTEN: SocketAddr =
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 7867);

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    pub format_version: u32,
    pub installation_id: String,
    pub instance: String,
    pub token: String,
    pub executable: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_sha256: Option<String>,
    pub pid: u32,
    /// Records from earlier releases lack it; those GUIs listened on 127.0.0.1.
    #[serde(default = "loopback")]
    pub address: IpAddr,
    pub port: u16,
}

fn loopback() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

impl Record {
    pub fn listen(&self) -> SocketAddr {
        SocketAddr::new(self.address, self.port)
    }
    /// The URL this machine reaches the GUI at. A GUI on every address
    /// (0.0.0.0 or ::) is reached through loopback, where its actions work.
    pub fn url(&self) -> String {
        let address = match self.address {
            IpAddr::V4(address) if address.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(address) if address.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            address => address,
        };
        format!("http://{}", SocketAddr::new(address, self.port))
    }
    pub fn health(&self) -> serde_json::Value {
        serde_json::json!({"installation_id":self.installation_id,"instance":self.instance,
            "pid":self.pid,"executable":self.executable,"format_version":self.format_version})
    }
}

pub(super) fn random<const N: usize>() -> Result<String> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|e| anyhow::anyhow!("GUI identity generation failed: {e}"))?;
    let mut value = String::with_capacity(N * 2);
    for byte in bytes {
        write!(&mut value, "{byte:02x}")?;
    }
    Ok(value)
}

#[allow(
    clippy::verbose_bit_mask,
    reason = "keep the private-file permission check expressed in octal mode bits"
)]
pub(super) fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.len() <= 65536
            && meta.permissions().mode() & 0o077 == 0,
        "refusing non-private or linked GUI state: {}",
        path.display()
    );
    Ok(Some(fs::read(path)?))
}

pub(super) fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    read(path)?;
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("GUI state parent missing")?)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub(super) fn record(home: &Path, installation: &str) -> Result<Option<Record>> {
    read(&home.join(RECORD))?
        .map(|bytes| {
            let record: Record = serde_json::from_slice(&bytes)
                .context("invalid GUI owner record; refusing adoption")?;
            ensure!(
                record.format_version == 1
                    && record.installation_id == installation
                    && record.instance.len() == 32
                    && record.token.len() == 64
                    && record
                        .instance
                        .bytes()
                        .chain(record.token.bytes())
                        .all(|b| b.is_ascii_hexdigit())
                    && record.executable.is_absolute(),
                "GUI owner record belongs to a different installation or format"
            );
            Ok(record)
        })
        .transpose()
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    listen: SocketAddr,
}

/// The address the user chose with `gui start --listen`, if any.
pub(super) fn chosen_listen(home: &Path) -> Result<Option<SocketAddr>> {
    read(&home.join(SETTINGS))?
        .map(|bytes| {
            serde_json::from_slice::<Settings>(&bytes)
                .map(|settings| settings.listen)
                .with_context(|| {
                    format!(
                        "{} is invalid; choose an address again with {} gui start --listen ADDRESS:PORT",
                        home.join(SETTINGS).display(),
                        crate::command_name()
                    )
                })
        })
        .transpose()
}

/// Keep `listen` for later starts, or forget the choice with `None`.
pub(super) fn choose_listen(home: &Path, listen: Option<SocketAddr>) -> Result<()> {
    let path = home.join(SETTINGS);
    match listen {
        Some(listen) => save(&path, &Settings { listen }),
        None => match fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        },
    }
}

pub(super) fn remove_owned(home: &Path, expected: &Record) -> Result<()> {
    if record(home, &expected.installation_id)?.as_ref() == Some(expected) {
        fs::remove_file(home.join(RECORD))?;
    }
    Ok(())
}

pub(super) struct Lease(Connection);
impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("ROLLBACK");
    }
}

pub(super) fn lease(home: &Path, name: &str) -> Result<Lease> {
    let path = home.join(name);
    if read(&path)?.is_none() {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                read(&path)?;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let connection = Connection::open(path)?;
    connection.busy_timeout(Duration::ZERO)?;
    connection
        .execute_batch("BEGIN IMMEDIATE")
        .context("another GUI process operation is running")?;
    Ok(Lease(connection))
}
