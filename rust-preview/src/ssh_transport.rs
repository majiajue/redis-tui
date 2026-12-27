use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
};

use anyhow::{Result, ensure};
use redis::{
    AsyncConnectionConfig, ClientTlsConfig, Cmd, ConnectionAddr, ConnectionInfo, Pipeline,
    RedisError, RedisFuture, RedisResult, Value,
    aio::{AsyncStream, ConnectionLike, MultiplexedConnection},
};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject},
};
use tokio::{
    io::join,
    process::{Child, Command},
    task::JoinHandle,
};
use tokio_rustls::TlsConnector;

use crate::cluster_map::format_endpoint;

pub struct SshTransport {
    destination: String,
    config: Option<PathBuf>,
}

impl SshTransport {
    pub fn configured(
        destination: Option<&str>,
        config: Option<&str>,
    ) -> Result<Option<Arc<Self>>> {
        let Some(destination) = destination else {
            ensure!(config.is_none(), "SSH 配置文件需要指定 SSH Host");
            return Ok(None);
        };
        ensure!(
            !destination.is_empty()
                && !destination.starts_with('-')
                && destination
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
            "SSH Host 须使用 OpenSSH 配置中的主机别名或普通主机名"
        );
        Ok(Some(Arc::new(Self {
            destination: destination.to_owned(),
            config: config.map(PathBuf::from),
        })))
    }

    fn open_channel(&self, target: &str) -> io::Result<(Child, File)> {
        let errors = tempfile::tempfile()?;
        let mut command = Command::new("ssh");
        if let Some(config) = &self.config {
            command.arg("-F").arg(config);
        }
        let child = command
            .args([
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "StrictHostKeyChecking=yes",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ForwardX11=no",
                "-o",
                "PermitLocalCommand=no",
                "-o",
                "ControlPath=none",
                "-o",
                "ConnectTimeout=3",
                "-W",
            ])
            .arg(target)
            .arg("--")
            .arg(&self.destination)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(errors.try_clone()?))
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                io::Error::new(error.kind(), format!("无法启动系统 OpenSSH: {error}"))
            })?;
        Ok((child, errors))
    }

    pub async fn connect(
        &self,
        info: &ConnectionInfo,
        ca: Option<&[u8]>,
        verify_name: Option<&str>,
        client_tls: Option<&ClientTlsConfig>,
    ) -> RedisResult<RedisConnection> {
        let (host, port, tls) = match info.addr() {
            ConnectionAddr::Tcp(host, port) => (host, *port, None),
            ConnectionAddr::TcpTls { host, port, .. } => {
                let name = verify_name.unwrap_or(host).trim_matches(['[', ']']);
                let name = ServerName::try_from(name.to_owned()).map_err(io::Error::other)?;
                (host, *port, Some((tls_config(ca, client_tls)?, name)))
            }
            _ => return Err(io::Error::other("SSH 仅支持 Redis TCP 和 TLS").into()),
        };
        let (mut child, mut errors) = self.open_channel(&format_endpoint(host, port))?;
        let reader = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("SSH 标准输出不可用"))?;
        let writer = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("SSH 标准输入不可用"))?;
        let channel = join(reader, writer);
        let result = async {
            let stream: Box<dyn AsyncStream + Unpin + Send> = if let Some((config, name)) = tls {
                Box::new(TlsConnector::from(config).connect(name, channel).await?)
            } else {
                Box::new(channel)
            };
            MultiplexedConnection::new_with_config(
                info.redis_settings(),
                stream,
                AsyncConnectionConfig::new(),
            )
            .await
        }
        .await;
        let (connection, driver) = result.map_err(|error| ssh_diagnostic(error, &mut errors))?;
        let task = tokio::spawn(async move {
            driver.await;
            drop(child);
        });
        Ok(RedisConnection {
            connection,
            driver: Some(Arc::new(Driver {
                task,
                errors: Mutex::new(errors),
            })),
        })
    }
}

fn tls_config(
    ca: Option<&[u8]>,
    client_tls: Option<&ClientTlsConfig>,
) -> io::Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    if let Some(pem) = ca {
        for certificate in CertificateDer::pem_slice_iter(pem) {
            roots
                .add(certificate.map_err(io::Error::other)?)
                .map_err(io::Error::other)?;
        }
    } else {
        let native = rustls_native_certs::load_native_certs();
        roots.add_parsable_certificates(native.certs);
    }
    if roots.is_empty() {
        return Err(io::Error::other("没有可供 Redis TLS 验证的 CA 证书"));
    }
    let config = ClientConfig::builder().with_root_certificates(roots);
    let config = if let Some(identity) = client_tls {
        let chain = CertificateDer::pem_slice_iter(&identity.client_cert)
            .collect::<Result<Vec<_>, _>>()
            .map_err(io::Error::other)?;
        let key = PrivateKeyDer::from_pem_slice(&identity.client_key).map_err(io::Error::other)?;
        config
            .with_client_auth_cert(chain, key)
            .map_err(io::Error::other)?
    } else {
        config.with_no_client_auth()
    };
    Ok(Arc::new(config))
}

fn ssh_diagnostic(error: RedisError, stderr: &mut File) -> RedisError {
    let mut output = Vec::new();
    if error.is_io_error()
        && stderr.seek(SeekFrom::Start(0)).is_ok()
        && stderr.take(4096).read_to_end(&mut output).is_ok()
    {
        let display = String::from_utf8_lossy(&output);
        if let Some(line) = display.lines().rev().find(|line| !line.trim().is_empty()) {
            return io::Error::other(format!("SSH 转发连接失败: {line}")).into();
        }
    }
    error
}

struct Driver {
    task: JoinHandle<()>,
    errors: Mutex<File>,
}

impl Driver {
    fn diagnostic(&self, error: RedisError) -> RedisError {
        match self.errors.lock() {
            Ok(mut output) => ssh_diagnostic(error, &mut output),
            Err(_) => error,
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone)]
pub struct RedisConnection {
    connection: MultiplexedConnection,
    driver: Option<Arc<Driver>>,
}

impl From<MultiplexedConnection> for RedisConnection {
    fn from(connection: MultiplexedConnection) -> Self {
        Self {
            connection,
            driver: None,
        }
    }
}

impl ConnectionLike for RedisConnection {
    fn req_packed_command<'a>(&'a mut self, command: &'a Cmd) -> RedisFuture<'a, Value> {
        with_ssh_diagnostic(
            self.connection.req_packed_command(command),
            self.driver.as_deref(),
        )
    }

    fn req_packed_commands<'a>(
        &'a mut self,
        pipeline: &'a Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        with_ssh_diagnostic(
            self.connection.req_packed_commands(pipeline, offset, count),
            self.driver.as_deref(),
        )
    }

    fn get_db(&self) -> i64 {
        self.connection.get_db()
    }
}

fn with_ssh_diagnostic<'a, T: 'a>(
    reply: RedisFuture<'a, T>,
    driver: Option<&'a Driver>,
) -> RedisFuture<'a, T> {
    match driver {
        Some(driver) => {
            Box::pin(async move { reply.await.map_err(|error| driver.diagnostic(error)) })
        }
        None => reply,
    }
}
