use rustix::fs::{AtFlags, Mode, OFlags, open, openat, renameat, unlinkat};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{DirBuilder, File, Permissions};
use std::io::{self, Write};
use std::net::{IpAddr, Ipv6Addr};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

const VERSION: u64 = 1;
const DIRECTORY_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;
pub const DEFAULT_TIMEOUT_MINUTES: u32 = 15;
pub const MAX_TIMEOUT_MINUTES: u32 = 1440;

fn default_timeout() -> u32 {
    DEFAULT_TIMEOUT_MINUTES
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub database: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

impl fmt::Debug for Profile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Profile").finish_non_exhaustive()
    }
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            host: "localhost".to_owned(),
            port: 5432,
            database: String::new(),
            username: None,
            password: None,
        }
    }
}

impl Profile {
    pub fn validate_connection(&mut self) -> Result<(), String> {
        let host = self.host.trim();
        if !valid_host(host) {
            return Err("Enter a hostname, IP address, or absolute Unix socket directory.".into());
        }
        if self.port == 0 {
            return Err("Enter a port between 1 and 65535.".into());
        }
        if self.database.trim().is_empty() {
            return Err("Enter a database name.".into());
        }
        if self.database.contains('\0') {
            return Err("The database name cannot contain a NUL character.".into());
        }
        let username = self.username.as_deref().filter(|s| !s.trim().is_empty());
        if username.is_some_and(|s| s.contains('\0')) {
            return Err("The username cannot contain a NUL character.".into());
        }
        let password = self.password.as_deref().filter(|s| !s.is_empty());
        if password.is_some_and(|s| s.contains('\0')) {
            return Err("The password cannot contain a NUL character.".into());
        }

        self.host = host.to_owned();
        self.username = username.map(str::to_owned);
        self.password = password.map(str::to_owned);
        Ok(())
    }
}

fn valid_host(host: &str) -> bool {
    if host.contains([',', '\0']) {
        return false;
    }
    if Path::new(host).is_absolute() || host.parse::<IpAddr>().is_ok() {
        return true;
    }
    if let Some((address, zone)) = host.split_once('%') {
        return address.parse::<Ipv6Addr>().is_ok()
            && !zone.is_empty()
            && zone
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    }
    host.strip_suffix('.')
        .unwrap_or(host)
        .split('.')
        .all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.chars().all(|c| c.is_alphanumeric() || c == '-')
        })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    pub last_selected_id: Option<String>,
    pub connections: Vec<Profile>,
    pub query_timeout_minutes: u32,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            last_selected_id: None,
            connections: Vec::new(),
            query_timeout_minutes: default_timeout(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct StoredProfiles<C, I> {
    version: u64,
    last_selected_id: Option<I>,
    connections: C,
    #[serde(default = "default_timeout")]
    query_timeout_minutes: u32,
}

#[derive(Deserialize)]
struct Version {
    version: u64,
}

impl Store {
    pub fn load() -> Result<Self, String> {
        Self::load_from(&store_path()?)
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&store_path()?)
    }

    pub fn validate(&self, profile: &mut Profile) -> Result<(), String> {
        let name = profile.name.trim();
        if name.is_empty() {
            return Err("Enter a connection name.".into());
        }
        let folded = name.to_lowercase();
        if self.connections.iter().any(|saved| {
            (profile.id.trim().is_empty() || saved.id != profile.id)
                && saved.name.trim().to_lowercase() == folded
        }) {
            return Err("A connection with that name already exists.".into());
        }
        let name = name.to_owned();
        profile.validate_connection()?;
        profile.name = name;
        if profile.id.trim().is_empty() {
            profile.id = loop {
                let id = uuid::Uuid::new_v4().to_string();
                if self.connections.iter().all(|saved| saved.id != id) {
                    break id;
                }
            };
        }
        Ok(())
    }

    fn load_from(path: &Path) -> Result<Self, String> {
        let Some(directory) = private_directory(storage_directory(path)?, false)? else {
            return Ok(Self::default());
        };
        Ok(read_store(&directory, file_name(path)?, path)?.unwrap_or_default())
    }

    fn save_to(&self, path: &Path) -> Result<(), String> {
        let directory = private_directory(storage_directory(path)?, true)?
            .ok_or("Connection storage directory is unavailable.")?;
        let filename = file_name(path)?;
        // Check the existing format before replacing a file the app cannot read.
        read_store(&directory, filename, path)?;
        write_private_json(
            &directory,
            filename,
            path,
            &StoredProfiles {
                version: VERSION,
                last_selected_id: self.last_selected_id.as_deref(),
                connections: &self.connections,
                query_timeout_minutes: self.query_timeout_minutes,
            },
        )
    }
}

fn write_private_json(
    directory: &File,
    filename: &OsStr,
    path: &Path,
    value: &impl Serialize,
) -> Result<(), String> {
    let temporary = format!(".pgui-{}.tmp", uuid::Uuid::new_v4());
    let temp = openat(
        directory,
        temporary.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::from_bits_truncate(FILE_MODE as _),
    )
    .map(File::from)
    .map_err(|error| io_error("create a temporary file for", path, &error.into()))?;
    let result = (|| {
        temp.set_permissions(Permissions::from_mode(FILE_MODE))
            .map_err(|error| io_error("set private permissions for", path, &error))?;
        {
            let mut writer = io::BufWriter::new(&temp);
            serde_json::to_writer_pretty(&mut writer, value)
                .map_err(|error| json_error(path, &error))?;
            writer
                .flush()
                .map_err(|error| io_error("finish writing", path, &error))?;
        }
        temp.sync_all()
            .map_err(|error| io_error("finish writing", path, &error))?;
        renameat(directory, temporary.as_str(), directory, filename)
            .map_err(|error| io_error("replace", path, &error.into()))
    })();
    if result.is_err() {
        let _ = unlinkat(directory, temporary.as_str(), AtFlags::empty());
    }
    result
}

pub(crate) fn load_workspace<T: serde::de::DeserializeOwned>(
    path: &Path,
) -> Result<Option<T>, String> {
    let Some(directory) = private_directory(storage_directory(path)?, false)? else {
        return Ok(None);
    };
    read_private_file(&directory, file_name(path)?, path)?
        .map(|file| {
            serde_json::from_reader(io::BufReader::new(file))
                .map_err(|error| json_error(path, &error))
        })
        .transpose()
}

pub(crate) fn save_workspace(path: &Path, value: &impl Serialize) -> Result<(), String> {
    let directory = private_directory(storage_directory(path)?, true)?
        .ok_or("Workspace storage directory is unavailable.")?;
    let filename = file_name(path)?;
    read_private_file(&directory, filename, path)?;
    write_private_json(&directory, filename, path, value)
}

pub(crate) fn workspace_path() -> Result<PathBuf, String> {
    Ok(store_path()?.with_file_name("workspace.json"))
}

fn store_path() -> Result<PathBuf, String> {
    dirs::home_dir()
        .map(|home| home.join(".pgui").join("connections.json"))
        .ok_or_else(|| "Could not locate your home directory for the connection file.".into())
}

fn storage_directory(path: &Path) -> Result<&Path, String> {
    path.parent()
        .ok_or_else(|| "Could not locate the connection storage directory.".into())
}

fn file_name(path: &Path) -> Result<&OsStr, String> {
    path.file_name()
        .ok_or_else(|| "Could not locate the connection storage file.".into())
}

fn private_directory(path: &Path, create: bool) -> Result<Option<File>, String> {
    if create {
        match DirBuilder::new().mode(DIRECTORY_MODE).create(path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error("create directory", path, &error)),
        }
    }
    let file = match open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) if !create => return Ok(None),
        Err(error) => return Err(io_error("open directory", path, &error.into())),
    };
    let metadata = file
        .metadata()
        .map_err(|error| io_error("inspect directory", path, &error))?;
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(format!(
            "Connection storage directory is not owned by the current user: {}.",
            path.display()
        ));
    }
    if metadata.permissions().mode() & 0o7777 != DIRECTORY_MODE {
        file.set_permissions(Permissions::from_mode(DIRECTORY_MODE))
            .map_err(|error| io_error("set private permissions for", path, &error))?;
    }
    Ok(Some(file))
}

fn read_private_file(
    directory: &File,
    filename: &OsStr,
    path: &Path,
) -> Result<Option<File>, String> {
    let file = match openat(
        directory,
        filename,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(io_error("open", path, &error.into())),
    };
    let metadata = file
        .metadata()
        .map_err(|error| io_error("inspect", path, &error))?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(format!(
            "Storage must be a regular file owned by the current user without hard links: {}.",
            path.display()
        ));
    }
    if metadata.permissions().mode() & 0o7777 != FILE_MODE {
        file.set_permissions(Permissions::from_mode(FILE_MODE))
            .map_err(|error| io_error("set private permissions for", path, &error))?;
    }
    Ok(Some(file))
}

fn read_store(directory: &File, filename: &OsStr, path: &Path) -> Result<Option<Store>, String> {
    let Some(file) = read_private_file(directory, filename, path)? else {
        return Ok(None);
    };
    let bytes = io::read_to_string(file).map_err(|error| io_error("read", path, &error))?;
    let Version { version } =
        serde_json::from_str(&bytes).map_err(|error| json_error(path, &error))?;
    if version != VERSION {
        return Err(format!(
            "Unsupported connection file version in {}. This app supports version {VERSION}.",
            path.display()
        ));
    }
    let mut stored: StoredProfiles<Vec<Profile>, String> =
        serde_json::from_str(&bytes).map_err(|error| json_error(path, &error))?;
    if !(1..=MAX_TIMEOUT_MINUTES).contains(&stored.query_timeout_minutes) {
        return Err(format!(
            "Invalid query timeout in {}. Enter 1–{MAX_TIMEOUT_MINUTES} minutes.",
            path.display()
        ));
    }
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for (index, profile) in stored.connections.iter_mut().enumerate() {
        let invalid = |reason: &str| {
            format!(
                "Invalid connection profile {} in {}: {reason}",
                index + 1,
                path.display(),
            )
        };
        if profile.id.trim().is_empty() || !ids.insert(profile.id.clone()) {
            return Err(invalid("Expected a nonempty, unique profile ID."));
        }
        let name = profile.name.trim();
        if name.is_empty() || !names.insert(name.to_lowercase()) {
            return Err(invalid("Expected a nonempty, unique connection name."));
        }
        profile.name = name.to_owned();
        profile
            .validate_connection()
            .map_err(|error| invalid(&error))?;
    }
    Ok(Some(Store {
        last_selected_id: stored.last_selected_id.filter(|id| ids.contains(id)),
        connections: stored.connections,
        query_timeout_minutes: stored.query_timeout_minutes,
    }))
}

fn io_error(action: &str, path: &Path, error: &io::Error) -> String {
    format!("Could not {action} {}: {error}.", path.display())
}

fn json_error(path: &Path, error: &serde_json::Error) -> String {
    // Error details from Serde can include an invalid field's original value.
    let problem = match error.classify() {
        serde_json::error::Category::Io => "could not read or write JSON",
        serde_json::error::Category::Syntax => "invalid JSON syntax",
        serde_json::error::Category::Data => "invalid file fields",
        serde_json::error::Category::Eof => "incomplete JSON",
    };
    format!(
        "File {}: {problem} (line {}, column {}).",
        path.display(),
        error.line(),
        error.column()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn profile() -> Profile {
        Profile {
            name: "  Demo  ".into(),
            database: "db_demo".into(),
            username: Some(" \t".into()),
            password: Some(" \tfixture-only\n ".into()),
            ..Profile::default()
        }
    }

    #[test]
    fn validates_unsaved_connections_independently_of_profile_name() -> Result<(), String> {
        let mut connection = profile();
        connection.name.clear();
        connection.host = " /tmp/demo socket ".into();
        connection.validate_connection()?;
        assert_eq!(connection.host, "/tmp/demo socket");
        assert_eq!(connection.username, None);
        assert_eq!(connection.password.as_deref(), Some(" \tfixture-only\n "));
        assert_eq!(connection.port, 5432);
        assert!(Store::default().validate(&mut connection).is_err());
        connection.password = Some(String::new());
        connection.validate_connection()?;
        assert_eq!(connection.password, None);
        Ok(())
    }

    #[test]
    fn validates_host_and_required_fields() {
        for host in [
            "db.example.test",
            "localhost.",
            "127.0.0.1",
            "::1",
            "fe80::1%en0",
            "/tmp",
        ] {
            assert!(valid_host(host), "{host}");
        }
        for host in [
            "",
            "relative/path",
            "other host",
            "postgres://db",
            "one,two",
            "foo\0bar",
        ] {
            assert!(!valid_host(host), "{host}");
        }
        let mut connection = Profile::default();
        assert!(connection.validate_connection().is_err());
        connection.database = "demo".into();
        connection.port = 0;
        assert!(connection.validate_connection().is_err());
        connection.port = 65535;
        connection.password = Some("fixture\0only".into());
        let error = connection.validate_connection().unwrap_err();
        assert!(!error.contains("fixture"));
        assert!(!format!("{connection:?}").contains("fixture"));
    }

    #[test]
    fn name_uniqueness_and_id_stability() -> Result<(), String> {
        let mut saved = profile();
        let mut store = Store::default();
        store.validate(&mut saved)?;
        assert_eq!(saved.name, "Demo");
        assert!(uuid::Uuid::parse_str(&saved.id).is_ok());
        store.connections.push(saved.clone());
        let mut duplicate = Profile {
            name: "dEMO".into(),
            ..profile()
        };
        assert!(store.validate(&mut duplicate).is_err());
        let mut renamed = Profile {
            name: " New name ".into(),
            ..saved.clone()
        };
        store.validate(&mut renamed)?;
        assert_eq!(renamed.name, "New name");
        assert_eq!(renamed.id, saved.id);
        Ok(())
    }

    #[test]
    fn round_trip_repairs_old_modes_and_omits_blank_credentials()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let directory = root.path().join(".pgui");
        let file = directory.join("connections.json");
        let mut store = Store::load_from(&file)?;
        assert_eq!(store, Store::default());
        assert!(!directory.exists());
        let mut saved = profile();
        store.validate(&mut saved)?;
        store.last_selected_id = Some(saved.id.clone());
        store.connections.push(saved);
        store.save_to(&file)?;
        assert_eq!(
            fs::metadata(&directory)?.permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
        let serialized: serde_json::Value = serde_json::from_slice(&fs::read(&file)?)?;
        assert_eq!(serialized["version"], 1);
        assert!(serialized["connections"][0].get("username").is_none());
        fs::set_permissions(&directory, Permissions::from_mode(0o755))?;
        fs::set_permissions(&file, Permissions::from_mode(0o644))?;
        assert_eq!(Store::load_from(&file)?, store);
        assert_eq!(
            fs::metadata(&directory)?.permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn never_replaces_invalid_or_unsupported_files() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("connections.json");
        for value in [
            r#"{"version":1,"password":"fixture-secret","#,
            r#"{"version":"fixture-secret","connections":[]}"#,
            r#"{"version":1,"connections":"fixture-secret"}"#,
            r#"{"version":2,"other":"fixture-secret"}"#,
        ] {
            fs::write(&path, value)?;
            let error = Store::load_from(&path).unwrap_err();
            assert!(error.contains(&*path.to_string_lossy()));
            assert!(!error.contains("fixture-secret"));
            if value.contains(r#""version":2"#) {
                assert!(error.contains("Unsupported"));
            }
            assert!(Store::default().save_to(&path).is_err());
            assert_eq!(fs::read_to_string(&path)?, value);
        }
        Ok(())
    }

    #[test]
    fn rejects_symlink_storage() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let directory = root.path().join("other");
        fs::create_dir(&directory)?;
        let external = directory.join("connections.json");
        fs::write(&external, b"untouched")?;
        let linked_directory = root.path().join(".pgui");
        symlink(&directory, &linked_directory)?;
        let linked_path = linked_directory.join("connections.json");
        assert!(Store::load_from(&linked_path).is_err());
        assert!(Store::default().save_to(&linked_path).is_err());
        let linked_file = root.path().join("connections.json");
        symlink(&external, &linked_file)?;
        assert!(Store::load_from(&linked_file).is_err());
        assert!(Store::default().save_to(&linked_file).is_err());
        assert_eq!(fs::read(&external)?, b"untouched");
        Ok(())
    }

    #[test]
    fn legacy_store_defaults_timeout_and_preserves_non_uuid_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("connections.json");
        fs::write(
            &path,
            r#"{"version":1,"last_selected_id":"missing","connections":[
            {"id":"local","name":"Local","host":"localhost","port":5432,"database":"demo"}
        ]}"#,
        )?;
        let mut store = Store::load_from(&path)?;
        assert_eq!(store.query_timeout_minutes, 15);
        assert_eq!(store.last_selected_id, None);
        assert_eq!(store.connections[0].id, "local");
        store.query_timeout_minutes = 20;
        store.save_to(&path)?;
        assert_eq!(Store::load_from(&path)?, store);
        Ok(())
    }

    #[test]
    fn rejects_invalid_profiles_without_replacing_the_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("connections.json");
        let good = serde_json::json!({"id":"local","name":"Local","host":"localhost","port":5432,"database":"demo"});
        for invalid in [
            serde_json::json!({"id":"local","name":"Other","host":"localhost","port":5432,"database":"demo"}),
            serde_json::json!({"id":"other","name":" local ","host":"localhost","port":5432,"database":"demo"}),
            serde_json::json!({"id":"","name":"Other","host":"localhost","port":5432,"database":"demo"}),
            serde_json::json!({"id":"other","name":"Other","host":"a,b","port":5432,"database":"demo"}),
            serde_json::json!({"id":"other","name":"Other","host":"localhost","port":0,"database":"demo"}),
        ] {
            let file = serde_json::json!({"version":1,"connections":[good, invalid]}).to_string();
            fs::write(&path, &file)?;
            assert!(Store::load_from(&path).unwrap_err().contains("profile 2"));
            assert!(Store::default().save_to(&path).is_err());
            assert_eq!(fs::read_to_string(&path)?, file);
        }
        Ok(())
    }

    #[test]
    fn open_directory_anchors_file_reads() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let directory = root.path().join("profiles");
        fs::create_dir(&directory)?;
        let path = directory.join("connections.json");
        Store::default().save_to(&path)?;
        let handle = private_directory(&directory, false)?.ok_or("missing fixture directory")?;
        fs::rename(&directory, root.path().join("original"))?;
        fs::create_dir(&directory)?;
        fs::write(&path, "replacement")?;
        assert_eq!(
            read_store(&handle, file_name(&path)?, &path)?,
            Some(Store::default())
        );
        assert_eq!(fs::read_to_string(path)?, "replacement");
        Ok(())
    }
}
