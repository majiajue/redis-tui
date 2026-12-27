use std::collections::BTreeMap;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::key_detail::{KeyFields, KeyType};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expectations {
    exists: Option<bool>,
    #[serde(rename = "type")]
    kind: Option<String>,
    ttl: Option<ExpectedTtl>,
    max_estimated_bytes: Option<u64>,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum ExpectedTtl {
    Lifetime(Lifetime),
    Range(TtlRange),
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Lifetime {
    Persistent,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TtlRange {
    min_seconds: Option<u64>,
    max_seconds: Option<u64>,
}

// A confirmed mismatch takes precedence over incomplete evidence.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Passed,
    Indeterminate,
    Failed,
}

impl CheckStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Passed => "通过",
            Self::Failed => "不符合",
            Self::Indeterminate => "无法确认",
        }
    }
}

impl From<Option<bool>> for CheckStatus {
    fn from(value: Option<bool>) -> Self {
        match value {
            Some(true) => Self::Passed,
            Some(false) => Self::Failed,
            None => Self::Indeterminate,
        }
    }
}

#[derive(PartialEq, Eq, Serialize)]
pub struct Verification {
    pub status: CheckStatus,
    pub checks: BTreeMap<&'static str, CheckStatus>,
}

impl Expectations {
    pub fn validate(&self) -> Result<()> {
        let has_metadata =
            self.kind.is_some() || self.ttl.is_some() || self.max_estimated_bytes.is_some();
        ensure!(
            self.exists.is_some() || has_metadata,
            "expect 至少需要一个校验条件"
        );
        ensure!(
            self.exists != Some(false) || !has_metadata,
            "要求 Key 不存在时无法同时校验其元数据"
        );
        if let Some(kind) = &self.kind {
            ensure!(
                kind == "other" || KeyType::ALL.into_iter().any(|known| known.name() == kind),
                "expect.type 必须是 Redis 支持的标准类型名或 other"
            );
        }
        if let Some(ExpectedTtl::Range(range)) = &self.ttl {
            ensure!(
                range.min_seconds.is_some() || range.max_seconds.is_some(),
                "TTL 范围至少需要 min_seconds 或 max_seconds"
            );
            ensure!(
                range
                    .min_seconds
                    .zip(range.max_seconds)
                    .is_none_or(|(min, max)| min <= max),
                "TTL 范围的 min_seconds 不能大于 max_seconds"
            );
        }
        Ok(())
    }

    pub fn fields(&self) -> KeyFields {
        KeyFields {
            ttl: self.ttl.is_some(),
            memory: self.max_estimated_bytes.is_some(),
            ..KeyFields::ALL
        }
    }

    pub fn expected(&self, rule: &str) -> String {
        match rule {
            "exists" => if self.exists.unwrap_or(true) {
                "存在"
            } else {
                "不存在"
            }
            .into(),
            "type" => self.kind.clone().unwrap_or_default(),
            "ttl" => match &self.ttl {
                Some(ExpectedTtl::Lifetime(Lifetime::Persistent)) => "永久".into(),
                Some(ExpectedTtl::Range(range)) => match (range.min_seconds, range.max_seconds) {
                    (Some(min), Some(max)) => format!("{min}–{max} 秒"),
                    (Some(min), None) => format!("至少 {min} 秒"),
                    (None, Some(max)) => format!("至多 {max} 秒"),
                    (None, None) => String::new(),
                },
                None => String::new(),
            },
            "max_estimated_bytes" => self
                .max_estimated_bytes
                .map_or_else(String::new, |max| format!("≤ {max} B")),
            _ => String::new(),
        }
    }

    pub fn check(
        &self,
        present: Option<bool>,
        kind: Option<&str>,
        ttl: Option<i64>,
        bytes: Option<u64>,
    ) -> Verification {
        let inferred_existence = self.exists.unwrap_or(true);
        let mut checks = BTreeMap::from([(
            "exists",
            present.map(|found| found == inferred_existence).into(),
        )]);
        if let Some(expected) = &self.kind {
            checks.insert("type", kind.map(|observed| observed == expected).into());
        }
        if let Some(expected) = &self.ttl {
            checks.insert("ttl", ttl.map(|seconds| expected.matches(seconds)).into());
        }
        if let Some(maximum) = self.max_estimated_bytes {
            checks.insert(
                "max_estimated_bytes",
                bytes.map(|estimated| estimated <= maximum).into(),
            );
        }
        let status = checks
            .values()
            .copied()
            .max()
            .unwrap_or(CheckStatus::Indeterminate);
        Verification { status, checks }
    }
}

impl ExpectedTtl {
    fn matches(&self, seconds: i64) -> bool {
        match self {
            Self::Lifetime(Lifetime::Persistent) => seconds == -1,
            Self::Range(range) => u64::try_from(seconds).is_ok_and(|seconds| {
                range.min_seconds.is_none_or(|min| seconds >= min)
                    && range.max_seconds.is_none_or(|max| seconds <= max)
            }),
        }
    }
}
