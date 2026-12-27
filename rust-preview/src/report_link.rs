use std::{
    fs::File,
    io::{ErrorKind, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, anyhow, ensure};
use ring::{
    hmac,
    rand::{SecureRandom, SystemRandom},
};

use crate::incident::local_path;

const KEY_BYTES: usize = 32;

pub struct ReportLink {
    key: hmac::Key,
    series: String,
}

impl ReportLink {
    pub fn create(path: &Path) -> Result<()> {
        let path = std::path::absolute(local_path(path)?).context("关联密钥路径无效")?;
        let parent = path.parent().context("关联密钥路径需要包含文件名")?;
        let mut bytes = [0; KEY_BYTES];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| anyhow!("无法生成报告关联密钥"))?;
        let mut file =
            tempfile::NamedTempFile::new_in(parent).context("无法在目标目录创建关联密钥")?;
        file.write_all(&bytes).context("无法写入关联密钥")?;
        file.as_file().sync_all().context("无法保存关联密钥")?;
        match file.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                Err(anyhow!("关联密钥文件已存在，请直接复用或更换路径"))
            }
            Err(error) => Err(error.error).context("无法保存关联密钥"),
        }
    }

    pub fn read(path: &Path, series: String) -> Result<Self> {
        ensure!(!series.trim().is_empty(), "报告系列名称不能为空");
        let path = local_path(path)?;
        let metadata = path.metadata().context("无法访问报告关联密钥文件")?;
        ensure!(metadata.is_file(), "报告关联密钥必须是本地文件");
        let mut bytes = Vec::with_capacity(KEY_BYTES + 1);
        File::open(path)
            .context("无法打开报告关联密钥文件")?
            .take(KEY_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .context("无法读取报告关联密钥文件")?;
        ensure!(
            bytes.len() == KEY_BYTES,
            "报告关联密钥必须为 32 字节的二进制文件"
        );
        Ok(Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, &bytes),
            series,
        })
    }

    pub fn scope(&self, mode: &str, db: i64) -> LinkScope<'_> {
        let tag = sign(
            &self.key,
            &[
                b"redis-tui-incident-link-v1",
                self.series.as_bytes(),
                mode.as_bytes(),
                &db.to_be_bytes(),
            ],
        );
        LinkScope {
            key: &self.key,
            tag,
        }
    }
}

pub struct LinkScope<'a> {
    key: &'a hmac::Key,
    tag: hmac::Tag,
}

impl LinkScope<'_> {
    pub fn id(&self) -> String {
        hex(&self.tag)
    }

    pub fn identifier(&self, purpose: &[u8], value: &[u8]) -> String {
        hex(&sign(self.key, &[self.tag.as_ref(), purpose, value]))
    }

    pub fn process(&self, node: &str, id: &str) -> String {
        hex(&sign(
            self.key,
            &[
                self.tag.as_ref(),
                b"process",
                node.as_bytes(),
                id.as_bytes(),
            ],
        ))
    }
}

fn sign(key: &hmac::Key, fields: &[&[u8]]) -> hmac::Tag {
    let mut context = hmac::Context::with_key(key);
    for field in fields {
        context.update(&(field.len() as u64).to_be_bytes());
        context.update(field);
    }
    context.sign()
}

fn hex(tag: &hmac::Tag) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(tag.as_ref().len() * 2);
    for byte in tag.as_ref() {
        text.push(char::from(HEX[usize::from(byte >> 4)]));
        text.push(char::from(HEX[usize::from(byte & 0xf)]));
    }
    text
}
