use std::{
    env,
    fmt::Write as _,
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use redis::ConnectionAddr;

use crate::redis_scan::{Topology, connection_info, discover, format_endpoint};

const PROFILE_VERSION: &str = "redis-tui-connection-v1";

#[derive(Clone, Default)]
pub struct Login {
    pub url: String,
    pub user: String,
    pub password: String,
    pub ca: String,
    pub verify_name: String,
}

impl Login {
    pub async fn connect(&self) -> Result<Topology> {
        discover(
            &self.url,
            optional(&self.user),
            optional(&self.password),
            optional(&self.ca),
            optional(&self.verify_name),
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
}

impl Profile {
    pub fn login(&self) -> Login {
        Login {
            url: self.url.clone(),
            user: self.username.clone(),
            ca: self.ca.clone(),
            verify_name: self.verify_name.clone(),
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

fn read(path: &Path) -> Result<Profile> {
    let text = fs::read_to_string(path).context("无法读取连接配置")?;
    let fields: Vec<_> = text.trim_start_matches('\u{feff}').lines().collect();
    let [
        PROFILE_VERSION,
        name,
        host,
        port,
        user,
        tls,
        ca,
        verify_name,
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
    let scheme = match *tls {
        "0" if ca.is_empty() && verify_name.is_empty() => "redis",
        "1" => "rediss",
        _ => bail!("连接配置的 TLS 设置无效"),
    };
    let url = format!("{scheme}://{}", format_endpoint(host, port));
    let info = connection_info(&url, optional(user), None)?;
    // Raw address fields cannot inject a URI username, path, query or fragment.
    ensure!(
        info.redis_settings().db() == 0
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
        tls == "1" || (ca.is_empty() && login.verify_name.is_empty()),
        "TLS 选项需要使用 rediss:// 地址"
    );
    for field in [host.as_str(), user, &ca, &login.verify_name] {
        validate_field(field)?;
    }
    fs::create_dir_all(&directory).context("无法创建连接配置目录")?;
    let mut temp = tempfile::NamedTempFile::new_in(&directory).context("无法创建临时连接配置")?;
    write!(
        temp,
        "{PROFILE_VERSION}\n{name}\n{host}\n{port}\n{user}\n{tls}\n{ca}\n{}\n",
        login.verify_name
    )?;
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
