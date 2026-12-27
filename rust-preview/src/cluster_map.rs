use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    path::Path,
};

use anyhow::{Context, Result, ensure};

pub fn format_endpoint(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

pub struct ClusterMap {
    destinations: BTreeMap<String, Endpoint>,
}

pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

impl Endpoint {
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let (host, port) = text.rsplit_once(':').context("地址需要主机和端口")?;
        let port: u16 = port.parse().context("端口无效")?;
        ensure!(port != 0, "端口须为 1–65535");
        let host = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(host);
        let host = if let Ok(ip) = host.parse::<IpAddr>() {
            ip.to_string()
        } else {
            ensure!(
                !host.is_empty()
                    && host
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
                "主机名或 IP 地址无效"
            );
            host.to_ascii_lowercase()
        };
        Ok(Self { host, port })
    }

    pub(crate) fn label(&self) -> String {
        format_endpoint(&self.host, self.port)
    }
}

impl ClusterMap {
    pub fn read(path: &Path) -> Result<Self> {
        let input = std::fs::read_to_string(path).context("无法读取集群地址映射文件")?;
        Self::parse(&input)
    }

    fn parse(input: &str) -> Result<Self> {
        let mut destinations = BTreeMap::new();
        let mut used = BTreeSet::new();
        for (index, line) in input.trim_start_matches('\u{feff}').lines().enumerate() {
            let body = line.split_once('#').map_or(line, |(content, _)| content);
            if body.trim().is_empty() {
                continue;
            }
            let location = || format!("映射第 {} 行", index + 1);
            let mut fields = body.split_whitespace();
            let from = fields.next().expect("non-empty line");
            let to = fields.next().with_context(location)?;
            ensure!(fields.next().is_none(), "{}须包含两个地址", location());
            let from = Endpoint::parse(from).with_context(location)?.label();
            let to = Endpoint::parse(to).with_context(location)?;
            ensure!(
                !destinations.contains_key(&from),
                "{}的声明地址重复",
                location()
            );
            ensure!(
                used.insert(to.label()),
                "{}的转发地址已用于另一节点",
                location()
            );
            destinations.insert(from, to);
        }
        ensure!(!destinations.is_empty(), "集群地址映射为空");
        Ok(Self { destinations })
    }

    pub fn normalized_label(label: &str) -> Result<String> {
        Endpoint::parse(label).map(|endpoint| endpoint.label())
    }

    pub fn destination(&self, announced: &str) -> Option<&Endpoint> {
        self.destinations.get(announced)
    }

    pub fn announced_address(&self, destination: &str) -> Option<&str> {
        let destination = Endpoint::parse(destination).ok()?.label();
        self.destinations
            .iter()
            .find(|(_, endpoint)| endpoint.label() == destination)
            .map(|(label, _)| label.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_hostnames_and_ipv6_and_rejects_ambiguous_routes() {
        let map =
            ClusterMap::parse("\u{feff}# fixtures\r\nCACHE.internal:6379 [::1]:16379 # primary")
                .unwrap();
        assert_eq!(
            map.announced_address("[0:0:0:0:0:0:0:1]:16379"),
            Some("cache.internal:6379")
        );
        assert_eq!(map.destination("cache.internal:6379").unwrap().host, "::1");
        assert!(map.destination("missing.internal:6379").is_none());
        assert!(ClusterMap::parse("one:1 local:2\nONE:1 local:3").is_err());
        assert!(ClusterMap::parse("one:1 local:2\ntwo:1 LOCAL:2").is_err());
        assert!(ClusterMap::parse("one:1 redis://local:2").is_err());
    }
}
