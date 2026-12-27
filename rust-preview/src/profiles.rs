use std::{
    env,
    fmt::Write as _,
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use redis::ConnectionAddr;

use crate::{
    cluster_map::format_endpoint,
    redis_scan::{Node, TlsFiles, Topology, connection_info, discover},
    sentinel::Sentinel,
    ssh_transport::SshTransport,
};

const PROFILE_VERSION: &str = "redis-tui-connection-v1";
const SENTINEL_PROFILE_VERSION: &str = "redis-tui-connection-v2";
const SSH_PROFILE_VERSION: &str = "redis-tui-connection-v3";
const MTLS_PROFILE_VERSION: &str = "redis-tui-connection-v4";
const LAST_USED: &str = ".last-used";

#[derive(Clone, Default)]
pub struct Login {
    pub url: String,
    pub user: String,
    pub password: String,
    pub ca: String,
    pub verify_name: String,
    pub client_cert: String,
    pub client_key: String,
    pub cluster_map: String,
    pub sentinel_config: String,
    pub sentinel_password: String,
    pub ssh_host: String,
    pub ssh_config: String,
}

impl Login {
    pub async fn connect(&self) -> Result<Topology> {
        let ssh = SshTransport::configured(optional(&self.ssh_host), optional(&self.ssh_config))?;
        let tls_files = TlsFiles {
            ca: optional(&self.ca).map(Path::new),
            verify_name: optional(&self.verify_name),
            client_cert: optional(&self.client_cert).map(Path::new),
            client_key: optional(&self.client_key).map(Path::new),
        };
        if let Some(path) = optional(&self.sentinel_config) {
            ensure!(
                self.cluster_map.is_empty(),
                "Sentinel 连接不能同时使用集群映射文件"
            );
            let sentinel = Sentinel::read(
                Path::new(path),
                optional(&self.sentinel_password),
                ssh.clone(),
            )?;
            let redis = Node::configured(
                &self.url,
                optional(&self.user),
                optional(&self.password),
                tls_files,
                None,
                ssh,
            )?;
            return Topology::from_sentinel(&redis, &sentinel).await;
        }
        ensure!(
            self.sentinel_password.is_empty(),
            "请输入 Sentinel 配置文件路径"
        );
        discover(
            &self.url,
            optional(&self.user),
            optional(&self.password),
            tls_files,
            optional(&self.cluster_map).map(Path::new),
            ssh,
        )
        .await
    }
}

fn optional(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

pub struct Profile {
    pub name: String,
    pub url: String,
    username: String,
    ca: String,
    verify_name: String,
    client_cert: String,
    client_key: String,
    sentinel_config: String,
    cluster_map: String,
    ssh_host: String,
    ssh_config: String,
}

impl Profile {
    pub fn login(&self) -> Login {
        Login {
            url: self.url.clone(),
            user: self.username.clone(),
            ca: self.ca.clone(),
            verify_name: self.verify_name.clone(),
            client_cert: self.client_cert.clone(),
            client_key: self.client_key.clone(),
            sentinel_config: self.sentinel_config.clone(),
            cluster_map: self.cluster_map.clone(),
            ssh_host: self.ssh_host.clone(),
            ssh_config: self.ssh_config.clone(),
            ..Login::default()
        }
    }
}

pub fn list() -> Result<Vec<Profile>> {
    let directory = directory()?;
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).context("无法打开连接配置目录"),
    };
    let mut profiles = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("p-")
            && name.ends_with(".connection")
            && entry.file_type()?.is_file()
            && let Ok(profile) = read(&entry.path())
        {
            profiles.push(profile);
        }
    }
    profiles.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.name.cmp(&b.name))
    });
    Ok(profiles)
}

pub fn by_name(name: &str) -> Result<Profile> {
    read(&directory()?.join(filename(name)?))
}

pub fn last_used() -> Option<String> {
    let name = fs::read_to_string(directory().ok()?.join(LAST_USED)).ok()?;
    filename(&name).ok()?;
    Some(name)
}

pub fn remember(name: &str) -> Result<()> {
    filename(name)?;
    let directory = directory()?;
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    file.write_all(name.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(directory.join(LAST_USED))?;
    Ok(())
}

fn read(path: &Path) -> Result<Profile> {
    let text = fs::read_to_string(path).context("无法读取连接配置")?;
    let fields: Vec<_> = text.trim_start_matches('\u{feff}').lines().collect();
    let [
        version,
        name,
        host,
        port,
        user,
        tls,
        ca,
        verify_name,
        extra @ ..,
    ] = fields.as_slice()
    else {
        bail!("连接配置格式无效");
    };
    ensure!(
        path.file_name()
            .is_some_and(|actual| filename(name).is_ok_and(|expected| actual == expected.as_str())),
        "连接配置名称无效"
    );
    let port: u16 = port.parse().context("连接配置端口无效")?;
    ensure!(
        port > 0 && !host.is_empty() && !host.contains(char::is_whitespace),
        "连接配置地址无效"
    );
    fields.iter().try_for_each(|value| validate_field(value))?;
    let (db, sentinel_config, ssh_host, ssh_config, cluster_map, client_cert, client_key) =
        match (*version, extra) {
            (PROFILE_VERSION, []) => ("0", "", "", "", "", "", ""),
            (SENTINEL_PROFILE_VERSION, [db, path]) if !path.is_empty() => {
                (*db, *path, "", "", "", "", "")
            }
            (SSH_PROFILE_VERSION, [db, sentinel, ssh, config, map]) if !ssh.is_empty() => {
                (*db, *sentinel, *ssh, *config, *map, "", "")
            }
            (MTLS_PROFILE_VERSION, [db, sentinel, ssh, config, map, cert, key])
                if !cert.is_empty() && !key.is_empty() =>
            {
                (*db, *sentinel, *ssh, *config, *map, *cert, *key)
            }
            _ => bail!("连接配置格式无效"),
        };
    let db: u32 = db.parse().context("连接配置 DB 无效")?;
    SshTransport::configured(optional(ssh_host), optional(ssh_config))?;
    let scheme = match *tls {
        "0" if ca.is_empty() && verify_name.is_empty() && client_cert.is_empty() => "redis",
        "1" => "rediss",
        _ => bail!("连接配置的 TLS 设置无效"),
    };
    let mut url = format!("{scheme}://{}", format_endpoint(host, port));
    if db != 0 {
        write!(url, "/{db}")?;
    }
    let info = connection_info(&url, optional(user), None)?;
    // Raw address fields cannot inject a URI username, path, query or fragment.
    ensure!(
        info.redis_settings().db() == i64::from(db)
            && !host.contains(['@', '/', '?', '#'])
            && !verify_name.contains(char::is_whitespace),
        "连接配置地址或验证名无效"
    );
    Ok(Profile {
        name: (*name).to_owned(),
        url,
        username: (*user).to_owned(),
        ca: (*ca).to_owned(),
        verify_name: (*verify_name).to_owned(),
        client_cert: client_cert.to_owned(),
        client_key: client_key.to_owned(),
        sentinel_config: sentinel_config.to_owned(),
        cluster_map: cluster_map.to_owned(),
        ssh_host: ssh_host.to_owned(),
        ssh_config: ssh_config.to_owned(),
    })
}

pub fn save(login: &Login, name: &str, replace: bool) -> Result<bool> {
    let directory = directory()?;
    let path = directory.join(filename(name)?);
    let info = connection_info(&login.url, optional(&login.user), None)?;
    let (host, port, tls) = match info.addr() {
        ConnectionAddr::Tcp(host, port) => (host, *port, "0"),
        ConnectionAddr::TcpTls { host, port, .. } => (host, *port, "1"),
        _ => bail!("连接配置仅支持 TCP 和 TLS"),
    };
    let user = info.redis_settings().username().unwrap_or_default();
    let ca = if login.ca.is_empty() {
        String::new()
    } else {
        std::path::absolute(&login.ca)?
            .to_string_lossy()
            .into_owned()
    };
    ensure!(
        login.client_cert.is_empty() == login.client_key.is_empty(),
        "请同时指定客户端证书 PEM 和私钥 PEM"
    );
    ensure!(
        tls == "1"
            || (ca.is_empty() && login.verify_name.is_empty() && login.client_cert.is_empty()),
        "TLS 选项需要使用 rediss:// 地址"
    );
    for field in [host.as_str(), user, &ca, &login.verify_name] {
        validate_field(field)?;
    }
    let sentinel = profile_path(&login.sentinel_config)?;
    let ssh_config = profile_path(&login.ssh_config)?;
    let client_cert = profile_path(&login.client_cert)?;
    let client_key = profile_path(&login.client_key)?;
    SshTransport::configured(optional(&login.ssh_host), optional(&login.ssh_config))?;
    let version = if !client_cert.is_empty() {
        MTLS_PROFILE_VERSION
    } else if !login.ssh_host.is_empty() {
        SSH_PROFILE_VERSION
    } else if !sentinel.is_empty() {
        SENTINEL_PROFILE_VERSION
    } else {
        PROFILE_VERSION
    };
    fs::create_dir_all(&directory).context("无法创建连接配置目录")?;
    let mut temp = tempfile::NamedTempFile::new_in(&directory).context("无法创建临时连接配置")?;
    write!(
        temp,
        "{version}\n{name}\n{host}\n{port}\n{user}\n{tls}\n{ca}\n{}\n",
        login.verify_name
    )?;
    if version != PROFILE_VERSION {
        let db = u32::try_from(info.redis_settings().db()).context("连接配置 DB 无效")?;
        write!(temp, "{db}\n{sentinel}\n")?;
    }
    if matches!(version, SSH_PROFILE_VERSION | MTLS_PROFILE_VERSION) {
        let cluster_map = profile_path(&login.cluster_map)?;
        write!(temp, "{}\n{ssh_config}\n{cluster_map}\n", login.ssh_host)?;
    }
    if version == MTLS_PROFILE_VERSION {
        write!(temp, "{client_cert}\n{client_key}\n")?;
    }
    temp.as_file().sync_all()?;
    let result = if replace {
        temp.persist(path)
    } else {
        temp.persist_noclobber(path)
    };
    match result {
        Ok(_) => Ok(true),
        Err(error) if !replace && error.error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error.error).context("无法保存连接配置"),
    }
}

fn profile_path(path: &str) -> Result<String> {
    if path.is_empty() {
        return Ok(String::new());
    }
    let path = std::path::absolute(path)?.to_string_lossy().into_owned();
    validate_field(&path)?;
    Ok(path)
}

fn directory() -> Result<PathBuf> {
    if let Some(path) = nonempty_env("REDIS_TUI_CONFIG_DIR") {
        return Ok(path);
    }
    if cfg!(windows) {
        return Ok(nonempty_env("LOCALAPPDATA")
            .context("请设置 REDIS_TUI_CONFIG_DIR 指向连接配置目录")?
            .join("RedisTui")
            .join("Connections"));
    }
    let root = nonempty_env("XDG_CONFIG_HOME")
        .or_else(|| nonempty_env("HOME").map(|home| home.join(".config")))
        .context("请设置 REDIS_TUI_CONFIG_DIR 指向连接配置目录")?;
    Ok(root.join("redis-tui").join("connections"))
}

fn nonempty_env(name: &str) -> Option<PathBuf> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn filename(name: &str) -> Result<String> {
    ensure!(
        !name.is_empty() && name.len() <= 60,
        "连接名称须为 1–60 个 UTF-8 字节"
    );
    validate_field(name)?;
    let mut file = String::from("p-");
    for byte in name.as_bytes() {
        write!(file, "{byte:02x}")?;
    }
    file.push_str(".connection");
    Ok(file)
}

fn validate_field(value: &str) -> Result<()> {
    ensure!(
        !value.contains(char::is_control),
        "连接配置字段不能包含控制字符"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_legacy_crlf_profile_with_alternate_certificate_name() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(filename("测试").unwrap());
        fs::write(
            &path,
            "redis-tui-connection-v1\r\n测试\r\n127.0.0.1\r\n6380\r\noperator\r\n1\r\n/tmp/root.pem\r\nredis.internal\r\n",
        )
        .unwrap();
        let profile = read(&path).unwrap();
        assert_eq!(profile.url, "rediss://127.0.0.1:6380");
        assert_eq!(profile.login().verify_name, "redis.internal");
    }
}
