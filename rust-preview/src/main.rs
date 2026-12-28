mod auto_capture;
mod client_pressure;
mod cluster_copy;
mod cluster_map;
mod cluster_migration;
mod connection_check;
mod diagnostics;
mod health_history;
mod incident;
mod key_audit;
mod key_detail;
mod key_expectations;
mod key_lookup;
mod latency;
mod migration_tui;
mod profiles;
mod redis_scan;
mod report_diff;
mod report_link;
mod sentinel;
mod ssh_transport;
mod stream_diagnostics;
mod text_preview;
mod ui;
#[cfg(windows)]
mod windows_console;

use std::{
    collections::VecDeque,
    future::Future,
    io::IsTerminal,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use crossterm::{
    event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEvent,
        KeyEventKind, KeyModifiers,
    },
    execute,
};
use futures_util::{StreamExt, future::LocalBoxFuture};
use ratatui::{DefaultTerminal, layout::Rect};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::{
    connection_check::Check,
    diagnostics::{CommandSort, CommandStats, HealthRow, Keyspace, Slowlog},
    health_history::{History, ReplayScope, Round, Source},
    incident::{Comparison, Incident},
    key_detail::{Content, Detail, KeyFields, KeyType, Page, Position},
    key_expectations::CheckStatus,
    key_lookup::open_key,
    profiles::{Login, Profile},
    redis_scan::{
        Baseline, BrowseReport, BrowseScan, ExpirationGroup, KeyChange, Namespace, Node, Report,
        ScanStatus, Topology, display_bytes,
    },
    report_link::ReportLink,
    text_preview::TextPreview,
};

#[derive(Parser)]
#[command(
    name = "redis-tui-rust",
    version,
    about = "Redis terminal diagnostics, key management, and cross-cluster migration",
    group(clap::ArgGroup::new("online_report").args(["report", "inspect_keys", "verify_keys", "check_connection", "copy_keys", "migrate_cluster"])),
    group(clap::ArgGroup::new("target_operation").args(["copy_keys", "migrate_cluster"]))
)]
struct Options {
    /// Redis address. Defaults to redis://127.0.0.1:6379.
    #[arg(long, conflicts_with = "profile")]
    url: Option<String>,
    /// Open a saved named connection.
    #[arg(long)]
    profile: Option<String>,
    /// Choose a saved connection or show the connection form before connecting.
    #[arg(long, conflicts_with = "askpass")]
    connection_form: bool,
    /// Redis ACL username.
    #[arg(long)]
    user: Option<String>,
    /// Prompt for the Redis password without echoing it.
    #[arg(long)]
    askpass: bool,
    /// Print a redacted diagnostic snapshot as JSON without opening the TUI.
    #[arg(long, conflicts_with = "connection_form")]
    report: bool,
    /// Check exact Keys from a local JSON array and print redacted metadata.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["connection_form", "prefix", "top", "samples_per_node", "with_ttl"])]
    inspect_keys: Option<PathBuf>,
    /// Verify expected Key metadata from a local JSON array.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["connection_form", "prefix", "top", "samples_per_node", "with_ttl"])]
    verify_keys: Option<PathBuf>,
    /// Preview a cross-cluster copy of the Keys in a JSON file.
    #[arg(long, value_name = "FILE", requires = "target_profile", conflicts_with_all = [
        "connection_form", "prefix", "top", "samples_per_node", "with_ttl", "sentinel_config",
        "sentinel_askpass", "sentinel_password_env", "compare_reports", "replay_report"
    ])]
    copy_keys: Option<PathBuf>,
    /// Run a read-only preflight for live migration between Redis clusters.
    #[arg(long, requires = "target_profile", conflicts_with_all = [
        "connection_form", "prefix", "top", "samples_per_node", "with_ttl", "sentinel_config",
        "sentinel_askpass", "sentinel_password_env", "compare_reports", "replay_report"
    ])]
    migrate_cluster: bool,
    /// Start full and incremental sync into an empty target cluster.
    #[arg(long, requires_all = ["migrate_cluster", "migration_network", "cutover_signal"])]
    apply_migration: bool,
    /// Private Docker network that reaches the advertised Redis Cluster endpoints.
    #[arg(long, requires = "apply_migration")]
    migration_network: Option<String>,
    /// Create this file with WRITES FENCED after fencing source application writes.
    #[arg(long, requires = "apply_migration", value_name = "FILE")]
    cutover_signal: Option<PathBuf>,
    /// Maximum time for synchronization and verification, in seconds.
    #[arg(long, requires = "apply_migration", value_parser = clap::value_parser!(u64).range(10..=86400))]
    migration_seconds: Option<u64>,
    /// Named target Redis Cluster connection for copying or live migration.
    #[arg(long, requires = "target_operation")]
    target_profile: Option<String>,
    /// Read the target Redis password from a named environment variable.
    #[arg(long, requires = "target_profile")]
    target_password_env: Option<String>,
    /// Map advertised target Redis Cluster endpoints for this client.
    #[arg(long, requires = "target_profile", value_name = "FILE")]
    target_cluster_map: Option<String>,
    /// Write to the target cluster, skipping existing Keys.
    #[arg(long, requires = "copy_keys")]
    apply_copy: bool,
    /// Check connection setup and reachability of the Redis primaries, and print redacted JSON.
    #[arg(long, conflicts_with_all = ["connection_form", "prefix", "top", "samples_per_node", "with_ttl"])]
    check_connection: bool,
    /// Add cross-report correlation tokens using this 32-byte binary key file.
    #[arg(long, requires_all = ["report", "report_series"], value_name = "FILE")]
    report_link_key: Option<PathBuf>,
    /// Identify one Redis deployment for report correlation.
    #[arg(long, requires = "report_link_key", value_name = "LABEL")]
    report_series: Option<String>,
    /// Compare two local incident reports without connecting to Redis.
    #[arg(long, num_args = 2, value_names = ["BEFORE", "AFTER"], conflicts_with_all = [
        "report", "inspect_keys", "verify_keys", "check_connection", "url", "profile", "connection_form", "user", "askpass", "ca_cert", "tls_name",
        "tls_client_cert", "tls_client_key", "cluster_map", "sentinel_config", "sentinel_askpass",
        "sentinel_password_env", "ssh_host", "ssh_config", "prefix", "top", "samples_per_node", "with_ttl",
    ])]
    compare_reports: Option<Vec<PathBuf>>,
    /// Open a saved incident timeline in the terminal without connecting to Redis.
    #[arg(long, value_name = "FILE", conflicts_with_all = [
        "compare_reports", "report", "inspect_keys", "verify_keys", "check_connection", "url", "profile",
        "connection_form", "user", "askpass", "ca_cert", "tls_name", "tls_client_cert", "tls_client_key",
        "cluster_map", "sentinel_config", "sentinel_askpass", "sentinel_password_env", "ssh_host", "ssh_config",
        "prefix", "top", "samples_per_node", "with_ttl",
    ])]
    replay_report: Option<PathBuf>,
    /// Write the offline report comparison as JSON.
    #[arg(long, requires = "compare_reports")]
    diff_json: bool,
    /// Read the Redis password for an online report from the named environment variable.
    #[arg(long, requires = "online_report", conflicts_with = "askpass")]
    password_env: Option<String>,
    /// PEM CA file for rediss:// connections. Defaults to system trust.
    #[arg(long)]
    ca_cert: Option<String>,
    /// Certificate name for TLS when it differs from the endpoint host.
    #[arg(long)]
    tls_name: Option<String>,
    /// Client certificate chain PEM for mutually authenticated Redis TLS.
    #[arg(long, value_name = "FILE")]
    tls_client_cert: Option<String>,
    /// Unencrypted private key PEM for the Redis client certificate.
    #[arg(long, value_name = "FILE")]
    tls_client_key: Option<String>,
    /// Map advertised cluster endpoints to reachable host:port endpoints from a file.
    #[arg(long, value_name = "FILE")]
    cluster_map: Option<String>,
    /// JSON configuration file for a Redis Sentinel service.
    #[arg(long, value_name = "FILE", conflicts_with = "cluster_map")]
    sentinel_config: Option<String>,
    /// Prompt for the Sentinel password separately from Redis.
    #[arg(long, conflicts_with = "connection_form")]
    sentinel_askpass: bool,
    /// Read the Sentinel password from the named environment variable.
    #[arg(long, conflicts_with = "sentinel_askpass", value_name = "VAR")]
    sentinel_password_env: Option<String>,
    /// Connect through this Host alias in the user's OpenSSH configuration.
    #[arg(long, value_name = "HOST")]
    ssh_host: Option<String>,
    /// Read OpenSSH settings from this file instead of the default configuration.
    #[arg(long, value_name = "FILE")]
    ssh_config: Option<String>,
    /// Literal key prefix. An empty prefix matches all keys.
    #[arg(long, default_value = "")]
    prefix: String,
    /// Number of ranked keys to show.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u16).range(1..=50))]
    top: u16,
    /// Maximum distinct matching keys sampled per node.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=500))]
    samples_per_node: u16,
    /// Include expiration groups in the big-key sample.
    #[arg(long)]
    with_ttl: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Login,
    ConnectionCheck,
    Profiles,
    Ranking,
    Scope,
    Topology,
    Health,
    HealthHistory,
    HealthHistoryNodes,
    ReportComparison,
    KeyAudit,
    KeyAuditDetail,
    KeyAuditPeer,
    Keyspace,
    Durability,
    Slowlog,
    Commands,
    ClientPressure,
    Latency,
    LatencyHistory,
    Namespaces,
    Expiration,
    ExpirationKeys,
    Compare,
    Keys,
    Detail,
}

impl Screen {
    fn shows_history(self) -> bool {
        matches!(self, Self::HealthHistory | Self::HealthHistoryNodes)
    }

    fn monitors_health(self) -> bool {
        matches!(self, Self::Health | Self::Durability) || self.shows_history()
    }

    fn shows_latency(self) -> bool {
        matches!(self, Self::Latency | Self::LatencyHistory)
    }
}

#[derive(Clone, Copy)]
enum HealthRefresh {
    Off,
    Waiting(Instant),
    Probing,
}

enum Edit {
    Prefix,
    ExactKey,
    DeleteKey,
    Database,
    Hash,
    PendingGroup,
    FindPreview,
    FindProfile,
    Save,
    Export,
    OpenReport,
    AuditManifest,
    AuditPeer,
    ExportAudit,
    CaptureFolder,
    CompareBefore,
    CompareAfter(Box<report_diff::Snapshot>),
    Replace(String),
}

struct Prompt {
    kind: Edit,
    text: String,
}

impl Prompt {
    fn title(&self) -> &str {
        match self.kind {
            Edit::Prefix => "编辑前缀",
            Edit::ExactKey => "输入完整 Key",
            Edit::DeleteKey => "永久删除整个 Key。输入 DELETE 确认",
            Edit::Database => "切换 DB",
            Edit::Hash => "筛选 Hash 字段",
            Edit::PendingGroup => "输入 Stream 消费组名称",
            Edit::FindPreview => "查找预览文字（留空清除）",
            Edit::FindProfile => "查找连接名称或地址（留空清除）",
            Edit::Save => "保存连接名称",
            Edit::Export => "保存脱敏排障报告（JSON）",
            Edit::OpenReport => "打开脱敏报告（粘贴 JSON 文件路径）",
            Edit::AuditManifest => "导入 Key 验收规则（JSON 路径）",
            Edit::AuditPeer => "对照连接名称（留空手动输入）",
            Edit::ExportAudit => "保存脱敏 Key 验收报告（JSON）",
            Edit::CaptureFolder => "启用自动留证（输入现有目录）",
            Edit::CompareBefore => "对比 1/2 · 粘贴处理前报告路径",
            Edit::CompareAfter(_) => "对比 2/2 · 粘贴处理后报告路径",
            Edit::Replace(_) => "同名配置已存在，输入 YES 覆盖",
        }
    }
}

struct Connection {
    topology: Topology,
    login: Login,
    profile: Option<String>,
    report_link: Option<(String, String)>,
}

#[derive(Clone)]
struct ConnectForm {
    login: Login,
    field: usize,
    profile: Option<String>,
}

impl Default for ConnectForm {
    fn default() -> Self {
        Self {
            login: Login {
                url: "redis://127.0.0.1:6379".into(),
                ..Login::default()
            },
            field: 0,
            profile: None,
        }
    }
}

impl From<&Profile> for ConnectForm {
    fn from(profile: &Profile) -> Self {
        Self {
            login: profile.login(),
            field: 2,
            profile: Some(profile.name.clone()),
        }
    }
}

impl ConnectForm {
    const FIELDS: usize = 12;

    fn edit(&mut self, input: Input<'_>) {
        let value = match self.field {
            0 => &mut self.login.url,
            1 => &mut self.login.user,
            2 => &mut self.login.password,
            3 => &mut self.login.ca,
            4 => &mut self.login.verify_name,
            5 => &mut self.login.cluster_map,
            6 => &mut self.login.sentinel_config,
            7 => &mut self.login.sentinel_password,
            8 => &mut self.login.ssh_host,
            9 => &mut self.login.ssh_config,
            10 => &mut self.login.client_cert,
            _ => &mut self.login.client_key,
        };
        apply_input(value, input);
        if !matches!(self.field, 2 | 7) {
            self.profile = None;
        }
        if self.field < 2 {
            self.login.password.clear();
        }
        if self.field == 6 {
            self.login.sentinel_password.clear();
        }
    }
}

struct DetailView {
    detail: Detail,
    page: Page,
    positions: Vec<Position>,
    page_index: usize,
    filter: String,
    back: Screen,
    stream: StreamInspection,
}

impl DetailView {
    fn text_preview(&mut self) -> Option<&mut TextPreview> {
        match (&mut self.page.content, self.stream.pane) {
            (Content::Text { preview, .. }, StreamPane::Values) => Some(preview),
            (_, StreamPane::Preview) => self.stream.preview.as_mut()?.content.as_mut(),
            _ => None,
        }
    }
}

#[derive(Default)]
struct StreamInspection {
    pane: StreamPane,
    groups: Option<stream_diagnostics::Groups>,
    group_index: usize,
    pending: Option<PendingInspection>,
    preview: Option<stream_diagnostics::Preview>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum StreamPane {
    #[default]
    Values,
    Groups,
    Pending,
    Preview,
}

struct PendingInspection {
    group: Vec<u8>,
    starts: Vec<Option<String>>,
    page_index: usize,
    selected: usize,
    page: stream_diagnostics::PendingPage,
}

enum StreamAction {
    Groups,
    OpenGroup(Vec<u8>),
    PendingPage { index: usize, start: Option<String> },
    Preview(String),
}

enum StreamUpdate {
    Groups(stream_diagnostics::Groups),
    OpenGroup(Vec<u8>, stream_diagnostics::PendingPage),
    PendingPage {
        index: usize,
        start: Option<String>,
        page: stream_diagnostics::PendingPage,
    },
    Preview(stream_diagnostics::Preview),
}

impl StreamInspection {
    fn group_rows(&self) -> &[stream_diagnostics::Group] {
        self.groups
            .as_ref()
            .map_or(&[], stream_diagnostics::Groups::rows)
    }

    async fn read(&self, detail: &Detail, action: StreamAction) -> Result<StreamUpdate> {
        Ok(match action {
            StreamAction::Groups => StreamUpdate::Groups(stream_diagnostics::groups(detail).await?),
            StreamAction::OpenGroup(group) => {
                let page = stream_diagnostics::pending(detail, &group, None).await?;
                StreamUpdate::OpenGroup(group, page)
            }
            StreamAction::PendingPage { index, start } => {
                let pending = self.pending.as_ref().context("请先打开 Stream 消费组")?;
                let page =
                    stream_diagnostics::pending(detail, &pending.group, start.as_deref()).await?;
                StreamUpdate::PendingPage { index, start, page }
            }
            StreamAction::Preview(id) => {
                StreamUpdate::Preview(stream_diagnostics::preview(detail, id).await?)
            }
        })
    }

    fn update(&mut self, update: StreamUpdate) {
        match update {
            StreamUpdate::Groups(groups) => {
                self.group_index = self
                    .group_rows()
                    .get(self.group_index)
                    .and_then(|selected| {
                        groups
                            .rows()
                            .iter()
                            .position(|group| group.name == selected.name)
                    })
                    .unwrap_or(0);
                self.groups = Some(groups);
                self.pane = StreamPane::Groups;
            }
            StreamUpdate::OpenGroup(group, page) => {
                self.pending = Some(PendingInspection {
                    group,
                    starts: vec![None],
                    page_index: 0,
                    selected: 0,
                    page,
                });
                self.pane = StreamPane::Pending;
            }
            StreamUpdate::PendingPage { index, start, page } => {
                if let Some(pending) = &mut self.pending {
                    pending.selected = if pending.page_index == index {
                        pending.selected.min(page.entries.len().saturating_sub(1))
                    } else {
                        0
                    };
                    pending.starts.truncate(index);
                    pending.starts.push(start);
                    pending.page_index = index;
                    pending.page = page;
                }
            }
            StreamUpdate::Preview(preview) => {
                self.preview = Some(preview);
                self.pane = StreamPane::Preview;
            }
        }
    }
}

enum PageMove {
    Next(Position),
    Prev,
    Filter(String),
}

enum Job {
    Connect,
    CheckConnect,
    RefreshTopology,
    Health,
    Slowlog(Node),
    Commands(Node),
    Clients(Node),
    Latency(Node),
    LatencyHistory(Vec<u8>),
    KeyAudit {
        path: PathBuf,
        targets: Vec<key_audit::AuditTarget>,
    },
    CompareAudit,
    Database(u32),
    Sample,
    Compare,
    Search,
    SearchMore,
    Open {
        key: Vec<u8>,
        back: Screen,
    },
    DeleteKey,
    Page(PageMove),
    Stream(StreamAction),
}

impl Job {
    fn label(&self) -> &'static str {
        match self {
            Self::Connect => "正在连接 Redis…",
            Self::CheckConnect => "正在检查 Redis 连接、拓扑和主节点…",
            Self::RefreshTopology => "正在刷新 Redis 主节点与拓扑…",
            Self::Health => "正在读取节点运行状态…",
            Self::Slowlog(_) => "正在读取慢日志…",
            Self::Commands(_) => "正在读取命令统计…",
            Self::Clients(_) => "正在读取连接压力…",
            Self::Latency(_) => "正在读取延迟事件…",
            Self::LatencyHistory(_) => "正在读取延迟事件历史…",
            Self::KeyAudit { .. } => "正在只读检查 Key 规则…",
            Self::CompareAudit => "正在对照两端 Key 规则…",
            Self::Database(_) => "正在验证新 DB…",
            Self::Sample => "正在采样所选节点…",
            Self::Compare => "正在复测基线中的 Key…",
            Self::Search => "正在查找匹配的 Key…",
            Self::SearchMore => "正在继续扫描 Key…",
            Self::Open { .. } | Self::Page(_) => "正在读取 Key 详情…",
            Self::DeleteKey => "正在删除当前 Key 并等待 Redis 确认…",
            Self::Stream(_) => "正在读取 Stream 消费状态…",
        }
    }

    fn partial(&self) -> bool {
        matches!(
            self,
            Self::Sample | Self::Search | Self::SearchMore | Self::Compare | Self::Health
        )
    }

    fn needs_sentinel_route(&self) -> bool {
        !matches!(
            self,
            Self::Connect
                | Self::CheckConnect
                | Self::RefreshTopology
                | Self::KeyAudit { .. }
                | Self::CompareAudit
        )
    }
}

enum Completion {
    Connected(Topology),
    ConnectionCheck(Check),
    Refreshed(Topology),
    Health(Vec<HealthRow>),
    Slowlog(Slowlog),
    Commands(CommandStats),
    Clients(client_pressure::Snapshot),
    Latency(latency::Latest),
    LatencyHistory(latency::History),
    KeyAudit(PathBuf, Box<key_audit::Audit>),
    CompareAudit(Box<key_audit::Audit>, Box<key_audit::Audit>),
    ReroutedKeyError {
        topology: Topology,
        error: anyhow::Error,
        back: Screen,
    },
    Database(Topology),
    Sample(Report),
    Compare(Vec<KeyChange>),
    Search {
        scan: BrowseScan,
        page: BrowseReport,
        append: bool,
    },
    Detail {
        detail: Detail,
        page: Result<Page>,
        refreshed: Option<Box<Topology>>,
        back: Screen,
    },
    Page {
        movement: PageMove,
        page: Page,
    },
    Deleted(bool),
    Stream(StreamUpdate),
}

enum Outcome<T> {
    Done(T),
    Cancelled,
    Quit,
}

struct Notice {
    text: String,
    error: bool,
}

struct ReplaySession {
    scope: ReplayScope,
    history: History,
    return_to: Option<Screen>,
    previous_anomalies_only: bool,
}

struct ReportComparison {
    preview: TextPreview,
    incomplete: bool,
    return_to: Screen,
}

struct AuditView {
    path: PathBuf,
    result: Box<key_audit::Audit>,
    filter: Option<CheckStatus>,
    differences_only: bool,
    peer: Option<AuditPeer>,
    return_to: (Screen, usize),
}

struct AuditPeer {
    result: Box<key_audit::Audit>,
    form: ConnectForm,
}

struct AuditConnection {
    form: ConnectForm,
    return_to: (Screen, usize),
}

impl AuditView {
    fn peer_row(&self, index: usize) -> Option<&key_audit::Row> {
        self.peer.as_ref()?.result.rows.get(index)
    }

    fn visible(&self) -> impl Iterator<Item = (usize, &key_audit::Row)> {
        self.result.rows.iter().enumerate().filter(|(index, row)| {
            let peer = self.peer_row(*index);
            (!self.differences_only || peer.is_some_and(|other| row.differs_from(other)))
                && self.filter.is_none_or(|filter| {
                    row.status().max(peer.and_then(key_audit::Row::status)) == Some(filter)
                })
        })
    }
}

struct LinkedExport {
    fields: [String; 3],
    field: usize,
}

impl LinkedExport {
    const LABELS: [&'static str; 3] = ["报告系列", "关联密钥路径", "JSON 保存路径"];
    const KEY_FIELD: usize = 1;

    fn new(previous: Option<&(String, String)>) -> Self {
        let (series, key) = previous.cloned().unwrap_or_default();
        let field = if previous.is_some() { 2 } else { 0 };
        Self {
            fields: [series, key, report_filename()],
            field,
        }
    }

    fn edit(&mut self, input: Input<'_>) {
        apply_input(&mut self.fields[self.field], input);
    }
}

struct App {
    connection: Option<Connection>,
    connection_check: Option<Check>,
    form: ConnectForm,
    profiles: Vec<Profile>,
    profile_index: usize,
    profile_filter: String,
    form_before_selection: Option<ConnectForm>,
    screen: Screen,
    return_to: Screen,
    prompt: Option<Prompt>,
    notice: Option<Notice>,
    selected_node: Option<usize>,
    prefix: String,
    top: usize,
    limit: usize,
    with_ttl: bool,
    report: Option<Report>,
    namespace_path: Vec<String>,
    expiration_group: ExpirationGroup,
    baseline: Option<Baseline>,
    comparison: Option<Vec<KeyChange>>,
    comparison_at: Option<tokio::time::Instant>,
    health: Vec<HealthRow>,
    health_history: History,
    replay: Option<ReplaySession>,
    report_comparison: Option<ReportComparison>,
    audit: Option<AuditView>,
    audit_connection: Option<AuditConnection>,
    linked_export: Option<LinkedExport>,
    history_anomalies_only: bool,
    history_return: Screen,
    history_sequence: Option<u64>,
    history_node: usize,
    health_refresh: HealthRefresh,
    health_refresh_seconds: u64,
    auto_capture: Option<auto_capture::Capture>,
    slowlog: Option<Slowlog>,
    commands: Option<CommandStats>,
    clients: Option<client_pressure::View>,
    latency: Option<latency::Latest>,
    latency_history: Option<latency::History>,
    latency_cursor: usize,
    command_interval: bool,
    command_sort: CommandSort,
    health_cursor: usize,
    browse: Option<BrowseHistory>,
    detail: Option<DetailView>,
    key_type: Option<usize>,
    offset: usize,
    key_index: usize,
}

const BROWSE_HISTORY: usize = 5;

struct BrowseHistory {
    scan: BrowseScan,
    pages: VecDeque<BrowseReport>,
    first: usize,
    selected: usize,
}

impl BrowseHistory {
    fn page(&self) -> &BrowseReport {
        &self.pages[self.selected]
    }

    fn page_number(&self) -> usize {
        self.first + self.selected
    }

    fn push(&mut self, scan: BrowseScan, page: BrowseReport) {
        self.scan = scan;
        if self.pages.len() == BROWSE_HISTORY {
            self.pages.pop_front();
            self.first += 1;
        }
        self.pages.push_back(page);
        self.selected = self.pages.len() - 1;
    }
}

impl App {
    fn new(options: Options) -> (Self, bool) {
        let explicit_fields = options.user.is_some()
            || options.ca_cert.is_some()
            || options.tls_name.is_some()
            || options.tls_client_cert.is_some()
            || options.tls_client_key.is_some()
            || options.cluster_map.is_some()
            || options.sentinel_config.is_some()
            || options.ssh_host.is_some()
            || options.ssh_config.is_some();
        let startup_picker = options.connection_form
            && options.url.is_none()
            && options.profile.is_none()
            && !explicit_fields;
        let mut form = ConnectForm::default();
        if let Some(url) = options.url {
            form.login.url = url;
        }
        let profile_error = options
            .profile
            .and_then(|name| match profiles::by_name(&name) {
                Ok(profile) => {
                    form = ConnectForm::from(&profile);
                    None
                }
                Err(error) => Some(error),
            });
        if let Some(user) = options.user {
            form.login.user = user;
        }
        if let Some(ca) = options.ca_cert {
            form.login.ca = ca;
        }
        if let Some(name) = options.tls_name {
            form.login.verify_name = name;
        }
        if let Some(path) = options.tls_client_cert {
            form.login.client_cert = path;
        }
        if let Some(path) = options.tls_client_key {
            form.login.client_key = path;
        }
        if let Some(path) = options.cluster_map {
            form.login.cluster_map = path;
        }
        if let Some(path) = options.sentinel_config {
            form.login.sentinel_config = path;
        }
        if let Some(host) = options.ssh_host {
            form.login.ssh_host = host;
        }
        if let Some(path) = options.ssh_config {
            form.login.ssh_config = path;
        }
        if explicit_fields {
            form.profile = None;
        }
        let connect_now = !options.connection_form && profile_error.is_none();
        let mut app = Self {
            connection: None,
            connection_check: None,
            form,
            profiles: Vec::new(),
            profile_index: 0,
            profile_filter: String::new(),
            form_before_selection: None,
            screen: Screen::Login,
            return_to: Screen::Ranking,
            prompt: None,
            notice: None,
            selected_node: None,
            prefix: options.prefix,
            top: usize::from(options.top),
            limit: usize::from(options.samples_per_node),
            with_ttl: options.with_ttl,
            report: None,
            namespace_path: Vec::new(),
            expiration_group: ExpirationGroup::default(),
            baseline: None,
            comparison: None,
            comparison_at: None,
            health: Vec::new(),
            health_history: History::default(),
            replay: None,
            report_comparison: None,
            audit: None,
            audit_connection: None,
            linked_export: None,
            history_anomalies_only: false,
            history_return: Screen::Health,
            history_sequence: None,
            history_node: 0,
            health_refresh: HealthRefresh::Off,
            health_refresh_seconds: 5,
            auto_capture: None,
            slowlog: None,
            commands: None,
            clients: None,
            latency: None,
            latency_history: None,
            latency_cursor: 0,
            command_interval: false,
            command_sort: CommandSort::default(),
            health_cursor: 0,
            browse: None,
            detail: None,
            key_type: None,
            offset: 0,
            key_index: 0,
        };
        if let Some(error) = profile_error {
            app.fail(error);
        } else if startup_picker {
            app.reload_profiles(profiles::last_used().as_deref());
            if !app.profiles.is_empty() {
                app.change_screen(Screen::Profiles);
            }
        }
        (app, connect_now)
    }

    fn fail(&mut self, error: anyhow::Error) {
        self.notice = Some(Notice {
            text: display_bytes(format!("{error:#}").as_bytes()),
            error: true,
        });
    }

    fn info(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            error: false,
        });
    }

    fn change_screen(&mut self, screen: Screen) {
        if matches!(self.screen, Screen::Health | Screen::Durability) {
            self.health_cursor = self.offset;
        }
        if !screen.shows_history() && screen != Screen::ReportComparison {
            self.history_sequence = None;
            self.history_node = 0;
        }
        if !screen.monitors_health() {
            self.health_refresh = HealthRefresh::Off;
            self.auto_capture = None;
        }
        self.screen = screen;
        self.offset = 0;
        self.notice = None;
        if screen != Screen::ConnectionCheck {
            self.connection_check = None;
        }
        if screen != Screen::Detail {
            self.detail = None;
        }
        if screen != Screen::Slowlog {
            self.slowlog = None;
        }
    }

    fn clear_results(&mut self) {
        self.report = None;
        self.browse = None;
        self.detail = None;
        self.key_index = 0;
        self.offset = 0;
    }

    fn schedule_health_refresh(&mut self) {
        if !matches!(self.health_refresh, HealthRefresh::Off) {
            self.health_refresh = HealthRefresh::Waiting(
                Instant::now() + Duration::from_secs(self.health_refresh_seconds),
            );
        }
    }

    fn clear_session_results(&mut self) {
        self.clear_results();
        self.audit = None;
        self.audit_connection = None;
        self.namespace_path.clear();
        self.baseline = None;
        self.comparison = None;
        self.comparison_at = None;
        self.health.clear();
        self.slowlog = None;
        self.commands = None;
        self.clients = None;
        self.latency = None;
        self.latency_history = None;
        self.latency_cursor = 0;
        self.command_interval = false;
        self.command_sort = CommandSort::default();
        self.health_cursor = 0;
    }

    fn pin_baseline(&mut self) {
        let candidate = self
            .report
            .as_ref()
            .zip(self.topology())
            .and_then(|(report, topology)| Baseline::capture(report, topology, &self.prefix));
        if let Some(baseline) = candidate {
            self.baseline = Some(baseline);
            self.comparison = None;
            self.comparison_at = None;
            self.change_screen(Screen::Compare);
        } else {
            self.info("请先完成一次有结果的大 Key 采样");
        }
    }

    fn topology(&self) -> Option<&Topology> {
        self.connection
            .as_ref()
            .map(|connection| &connection.topology)
    }

    fn open_form(&mut self) {
        if let Some(connection) = &self.connection {
            self.form = ConnectForm {
                login: connection.login.clone(),
                profile: connection.profile.clone(),
                field: 0,
            };
            self.return_to = if self.screen == Screen::Detail {
                Screen::Keys
            } else {
                self.screen
            };
        }
        self.change_screen(Screen::Login);
    }

    fn open_profiles(&mut self) {
        if let Some(form) = self.form_before_selection.take() {
            self.form = form;
            self.change_screen(Screen::Profiles);
            return;
        }
        if self.connection.is_some() && !matches!(self.screen, Screen::Login | Screen::Profiles) {
            self.return_to = if self.screen == Screen::Detail {
                Screen::Keys
            } else {
                self.screen
            };
        }
        self.change_screen(Screen::Profiles);
        self.profile_filter.clear();
        let preferred = self
            .connection
            .as_ref()
            .and_then(|connection| connection.profile.clone())
            .or_else(profiles::last_used);
        self.reload_profiles(preferred.as_deref());
    }

    fn reload_profiles(&mut self, preferred: Option<&str>) {
        self.profile_index = 0;
        match profiles::list() {
            Ok(mut entries) => {
                if !self.profile_filter.is_empty() {
                    let query = self.profile_filter.to_lowercase();
                    entries.retain(|profile| {
                        profile.name.to_lowercase().contains(&query)
                            || profile.url.to_lowercase().contains(&query)
                    });
                }
                if let Some(index) = entries
                    .iter()
                    .position(|item| Some(item.name.as_str()) == preferred)
                {
                    self.profile_index = index;
                }
                self.profiles = entries;
            }
            Err(error) => {
                self.profiles.clear();
                self.fail(error);
            }
        }
    }

    fn cancel_connection_screen(&mut self) -> bool {
        if self.form_before_selection.is_some() {
            self.open_profiles();
        } else if self.connection.is_some() {
            self.form.login.password.clear();
            self.change_screen(self.return_to);
        } else if self.screen == Screen::Profiles {
            self.change_screen(Screen::Login);
        } else {
            return false;
        }
        true
    }

    fn begin_edit(&mut self, kind: Edit, text: String) {
        self.notice = None;
        self.prompt = Some(Prompt { kind, text });
    }

    fn submit(&mut self) -> Result<Option<Job>> {
        let Some(Prompt { kind, text }) = self.prompt.take() else {
            return Ok(None);
        };
        match kind {
            Edit::Prefix => {
                if self.prefix != text {
                    self.prefix = text;
                    self.namespace_path.clear();
                    self.clear_results();
                    if self.screen == Screen::Keys {
                        return Ok(Some(Job::Search));
                    }
                    if matches!(
                        self.screen,
                        Screen::Namespaces | Screen::Expiration | Screen::ExpirationKeys
                    ) {
                        return Ok(Some(Job::Sample));
                    }
                    self.change_screen(Screen::Ranking);
                }
            }
            Edit::ExactKey => {
                return Ok(Some(Job::Open {
                    key: text.into_bytes(),
                    back: self.screen,
                }));
            }
            Edit::DeleteKey => {
                if text == "DELETE" {
                    return Ok(Some(Job::DeleteKey));
                }
                self.info("未删除 Key");
            }
            Edit::Database => {
                let db = text.trim().parse().context("请输入有效的非负 DB 编号")?;
                return Ok(Some(Job::Database(db)));
            }
            Edit::Hash => return Ok(Some(Job::Page(PageMove::Filter(text)))),
            Edit::PendingGroup => {
                return Ok(Some(Job::Stream(StreamAction::OpenGroup(
                    text.into_bytes(),
                ))));
            }
            Edit::FindPreview => {
                let preview = if let Some(comparison) = &mut self.report_comparison {
                    Some(&mut comparison.preview)
                } else {
                    self.detail.as_mut().and_then(DetailView::text_preview)
                };
                if let Some(preview) = preview {
                    preview.find(text);
                }
            }
            Edit::FindProfile => {
                self.profile_filter = text.trim().to_owned();
                self.reload_profiles(None);
            }
            Edit::Save => self.save_profile(text.trim(), false)?,
            Edit::Export => {
                ensure!(!text.trim().is_empty(), "请填写报告文件名");
                let path = self.incident()?.save(Path::new(&text), None)?;
                self.info(format!(
                    "已保存脱敏报告 {}",
                    display_bytes(path.to_string_lossy().as_bytes())
                ));
            }
            Edit::OpenReport => {
                let (scope, history) = health_history::replay(report_path(&text)?)?;
                self.open_replay(scope, history, Some(self.screen));
            }
            Edit::AuditManifest => match report_path(&text)
                .and_then(incident::local_path)
                .and_then(audit_job)
            {
                Ok(job) => return Ok(Some(job)),
                Err(error) => {
                    self.begin_edit(Edit::AuditManifest, text);
                    self.fail(error);
                }
            },
            Edit::AuditPeer => {
                let name = text.trim();
                let form = if name.is_empty() {
                    Ok(ConnectForm::default())
                } else {
                    profiles::by_name(name).map(|profile| ConnectForm::from(&profile))
                };
                match form {
                    Ok(form) => self.open_audit_connection(form),
                    Err(error) => {
                        self.begin_edit(Edit::AuditPeer, text);
                        self.fail(error);
                    }
                }
            }
            Edit::ExportAudit => {
                let view = self.audit.as_ref().context("请先运行 Key 验收")?;
                let result = report_path(&text).and_then(|path| match &view.peer {
                    Some(peer) => view.result.save_pair(&peer.result, path),
                    None => view.result.save(path),
                });
                match result {
                    Ok(path) => self.info(format!(
                        "已保存脱敏 Key 验收报告 {}",
                        display_bytes(path.to_string_lossy().as_bytes())
                    )),
                    Err(error) => {
                        self.begin_edit(Edit::ExportAudit, text);
                        self.fail(error);
                    }
                }
            }
            Edit::CaptureFolder => match report_path(&text).and_then(auto_capture::Capture::new) {
                Ok(capture) => {
                    self.auto_capture = Some(capture);
                    if matches!(self.health_refresh, HealthRefresh::Off) {
                        self.health_refresh = HealthRefresh::Waiting(Instant::now());
                    }
                    self.info("自动留证开启 · 同一异常连续两轮触发");
                }
                Err(error) => {
                    self.begin_edit(Edit::CaptureFolder, text);
                    self.fail(error);
                }
            },
            Edit::CompareBefore => match report_path(&text)
                .and_then(|path| report_diff::Snapshot::read(path, "处理前"))
            {
                Ok(before) => self.begin_edit(Edit::CompareAfter(Box::new(before)), String::new()),
                Err(error) => {
                    self.begin_edit(Edit::CompareBefore, text);
                    self.fail(error);
                }
            },
            Edit::CompareAfter(before) => match report_path(&text)
                .and_then(|path| report_diff::Snapshot::read(path, "处理后"))
                .and_then(|after| report_diff::summarize(&before, &after))
            {
                Ok(summary) => {
                    let return_to = self
                        .report_comparison
                        .as_ref()
                        .map_or(self.screen, |view| view.return_to);
                    self.report_comparison = Some(ReportComparison {
                        preview: TextPreview::new(summary.text),
                        incomplete: summary.incomplete,
                        return_to,
                    });
                    self.change_screen(Screen::ReportComparison);
                }
                Err(error) => {
                    self.begin_edit(Edit::CompareAfter(before), text);
                    self.fail(error);
                }
            },
            Edit::Replace(name) => {
                if text == "YES" {
                    self.save_profile(&name, true)?;
                }
            }
        }
        Ok(None)
    }

    fn save_profile(&mut self, name: &str, replace: bool) -> Result<()> {
        let connection = self.connection.as_mut().context("请先连接 Redis")?;
        if profiles::save(&connection.login, name, replace)? {
            connection.profile = Some(name.to_owned());
            let _ = profiles::remember(name);
            if self.screen == Screen::Profiles {
                self.profile_filter.clear();
                self.reload_profiles(Some(name));
            }
            self.info(format!("已保存连接 {}", display_bytes(name.as_bytes())));
        } else {
            self.begin_edit(Edit::Replace(name.to_owned()), String::new());
        }
        Ok(())
    }

    fn incident(&self) -> Result<Incident<'_>> {
        let topology = self.topology().context("请先连接 Redis")?;
        let comparison = self
            .baseline
            .as_ref()
            .zip(self.comparison.as_deref())
            .zip(self.comparison_at)
            .map(|((baseline, changes), checked_at)| Comparison {
                baseline,
                changes,
                checked_at,
            });
        Ok(Incident {
            topology,
            health: &self.health,
            health_history: Some(&self.health_history),
            sample: self.report.as_ref(),
            comparison,
            slowlog: self.slowlog.as_ref(),
            commands: self
                .commands
                .as_ref()
                .filter(|_| self.screen == Screen::Commands),
            latency: self
                .latency
                .as_ref()
                .filter(|_| self.screen.shows_latency())
                .map(|latest| {
                    let history = self
                        .latency_history
                        .as_ref()
                        .filter(|_| self.screen == Screen::LatencyHistory);
                    (latest, history)
                }),
        })
    }

    fn linked_export_key(&mut self, key: KeyEvent) -> Result<()> {
        let Some(form) = &mut self.linked_export else {
            return Ok(());
        };
        let count = form.fields.len();
        match key.code {
            KeyCode::Up | KeyCode::BackTab => form.field = (form.field + count - 1) % count,
            KeyCode::Down | KeyCode::Tab => form.field = (form.field + 1) % count,
            KeyCode::Esc => {
                self.linked_export = None;
                self.notice = None;
            }
            KeyCode::F(2) => {
                form.field = LinkedExport::KEY_FIELD;
                let path = report_path(&form.fields[LinkedExport::KEY_FIELD])?;
                ReportLink::create(path)?;
                self.info("已创建关联密钥 · 请保存在本地");
            }
            KeyCode::Enter => {
                let [series, key_path, output_path] = &form.fields;
                let series = series.trim().to_owned();
                let link = ReportLink::read(report_path(key_path)?, series.clone())?;
                let output_path = report_path(output_path)?.to_path_buf();
                let key_path = key_path.clone();
                let path = self.incident()?.save(&output_path, Some(&link))?;
                if let Some(connection) = &mut self.connection {
                    connection.report_link = Some((series, key_path));
                }
                self.linked_export = None;
                self.info(format!(
                    "已保存关联报告 {}",
                    display_bytes(path.to_string_lossy().as_bytes())
                ));
            }
            _ => {
                if let Some(input) = edit_input(key) {
                    self.notice = None;
                    form.edit(input);
                }
            }
        }
        Ok(())
    }

    fn open_replay(&mut self, scope: ReplayScope, history: History, return_to: Option<Screen>) {
        let (return_to, previous_anomalies_only) = self
            .replay
            .as_ref()
            .map_or((return_to, self.history_anomalies_only), |session| {
                (session.return_to, session.previous_anomalies_only)
            });
        self.replay = Some(ReplaySession {
            scope,
            history,
            return_to,
            previous_anomalies_only,
        });
        self.history_anomalies_only = false;
        self.history_sequence = None;
        self.history_node = 0;
        self.change_screen(Screen::HealthHistory);
    }

    fn shown_history(&self) -> &History {
        self.replay
            .as_ref()
            .map_or(&self.health_history, |session| &session.history)
    }

    fn history_index(&self) -> usize {
        self.shown_history()
            .index(self.history_sequence, self.history_anomalies_only)
    }

    fn selected_history_round(&self) -> Option<&Round> {
        self.shown_history()
            .visible(self.history_anomalies_only)
            .nth(self.history_index())
    }

    fn history_node_index(&self, round: &Round) -> usize {
        self.history_node.min(round.samples.len().saturating_sub(1))
    }

    fn history_key(&mut self, code: KeyCode) -> Option<Outcome<Option<Job>>> {
        use KeyCode as K;
        match (self.screen, code) {
            (_, K::F(3)) if self.replay.is_some() => {
                self.begin_edit(Edit::OpenReport, String::new());
            }
            (Screen::HealthHistory, K::Char('F')) => {
                self.history_anomalies_only = !self.history_anomalies_only;
                self.history_sequence = None;
            }
            (Screen::HealthHistory, K::Up | K::Down | K::Home | K::End) => {
                let index = self.history_index();
                let last = self
                    .shown_history()
                    .visible(self.history_anomalies_only)
                    .count()
                    .saturating_sub(1);
                let next = match code {
                    K::Up => index.saturating_sub(1),
                    K::Down => (index + 1).min(last),
                    K::End => last,
                    _ => 0,
                };
                let sequence = self
                    .shown_history()
                    .visible(self.history_anomalies_only)
                    .nth(next)
                    .filter(|_| next != 0)
                    .map(|round| round.sequence);
                self.history_sequence = sequence;
            }
            (Screen::HealthHistory, K::Enter) => {
                if let Some(round) = self.selected_history_round() {
                    self.history_sequence = Some(round.sequence);
                    self.history_node = 0;
                    self.change_screen(Screen::HealthHistoryNodes);
                }
            }
            (Screen::HealthHistoryNodes, K::Up | K::Down) => {
                if let Some(round) = self.selected_history_round() {
                    let index = self.history_node_index(round);
                    self.history_node = if code == K::Up {
                        index.saturating_sub(1)
                    } else {
                        (index + 1).min(round.samples.len().saturating_sub(1))
                    };
                }
            }
            (Screen::HealthHistoryNodes, K::Esc) => self.change_screen(Screen::HealthHistory),
            (Screen::HealthHistory, K::Esc) => {
                if let Some(replay) = self.replay.take() {
                    let Some(screen) = replay.return_to else {
                        return Some(Outcome::Quit);
                    };
                    self.history_anomalies_only = replay.previous_anomalies_only;
                    self.change_screen(screen);
                } else {
                    self.change_screen(self.history_return);
                    self.offset = self.health_cursor.min(self.health.len().saturating_sub(1));
                }
            }
            (_, K::Char('q')) => return Some(Outcome::Quit),
            _ if self.replay.is_some() => {}
            _ => return None,
        }
        Some(Outcome::Done(None))
    }

    fn key(&mut self, key: KeyEvent, area: Rect) -> Result<Outcome<Option<Job>>> {
        use KeyCode as K;
        if key.kind == KeyEventKind::Release {
            return Ok(Outcome::Done(None));
        }
        if is_interrupt(key) {
            return Ok(Outcome::Quit);
        }
        if self.linked_export.is_some() {
            self.linked_export_key(key)?;
            return Ok(Outcome::Done(None));
        }
        if let Some(prompt) = &mut self.prompt {
            return Ok(match key.code {
                K::Esc => {
                    self.prompt = None;
                    self.notice = None;
                    Outcome::Done(None)
                }
                K::Enter => Outcome::Done(self.submit()?),
                _ => {
                    if let Some(input) = edit_input(key) {
                        self.notice = None;
                        apply_input(&mut prompt.text, input);
                    }
                    Outcome::Done(None)
                }
            });
        }
        if key.code == K::F(6)
            && (matches!(
                self.screen,
                Screen::Login | Screen::Profiles | Screen::ReportComparison
            ) || (self.screen.shows_history() && self.replay.is_some()))
        {
            self.begin_edit(Edit::CompareBefore, String::new());
            return Ok(Outcome::Done(None));
        }
        if self.screen.shows_history()
            && let Some(result) = self.history_key(key.code)
        {
            return Ok(result);
        }

        match self.screen {
            Screen::KeyAudit | Screen::KeyAuditDetail => return self.audit_key(key.code),
            Screen::KeyAuditPeer => return Ok(self.audit_connection_key(key)),
            Screen::ReportComparison => match key.code {
                K::Esc => {
                    if let Some(view) = self.report_comparison.take() {
                        self.change_screen(view.return_to);
                    }
                }
                K::Char('q') => return Ok(Outcome::Quit),
                K::Char('/') => {
                    if let Some(view) = &self.report_comparison {
                        self.begin_edit(Edit::FindPreview, view.preview.query().to_owned());
                    }
                }
                _ => {
                    if let Some(view) = &mut self.report_comparison {
                        view.preview
                            .navigate(key.code, ui::report_comparison_area(area));
                    }
                }
            },
            Screen::Login => match key.code {
                K::Esc => {
                    if !self.cancel_connection_screen() {
                        return Ok(Outcome::Quit);
                    }
                }
                K::F(2) => {
                    self.form.login.password.clear();
                    self.open_profiles();
                }
                K::F(3) => self.begin_edit(Edit::OpenReport, String::new()),
                K::Up | K::BackTab => {
                    self.form.field =
                        (self.form.field + ConnectForm::FIELDS - 1) % ConnectForm::FIELDS
                }
                K::Down | K::Tab => self.form.field = (self.form.field + 1) % ConnectForm::FIELDS,
                K::F(4) => return Ok(Outcome::Done(Some(Job::CheckConnect))),
                K::Enter => return Ok(Outcome::Done(Some(Job::Connect))),
                _ => {
                    if let Some(input) = edit_input(key) {
                        self.notice = None;
                        self.form.edit(input);
                    }
                }
            },
            Screen::ConnectionCheck => match key.code {
                K::Esc => self.change_screen(Screen::Login),
                K::F(4) => return Ok(Outcome::Done(Some(Job::CheckConnect))),
                K::Enter => {
                    self.change_screen(Screen::Login);
                    return Ok(Outcome::Done(Some(Job::Connect)));
                }
                K::Up => self.offset = self.offset.saturating_sub(1),
                K::Down => {
                    self.offset = (self.offset + 1).min(self.scroll_count().saturating_sub(1))
                }
                K::Char('q') => return Ok(Outcome::Quit),
                _ => {}
            },
            Screen::Profiles => match key.code {
                K::Esc => {
                    self.cancel_connection_screen();
                }
                K::Char('q') => return Ok(Outcome::Quit),
                K::F(3) => self.begin_edit(Edit::OpenReport, String::new()),
                K::Char('/') => self.begin_edit(Edit::FindProfile, self.profile_filter.clone()),
                K::Char('c') | K::Char('n') => {
                    self.form_before_selection = Some(std::mem::take(&mut self.form));
                    self.change_screen(Screen::Login);
                }
                K::Up => self.profile_index = self.profile_index.saturating_sub(1),
                K::Down => {
                    self.profile_index =
                        (self.profile_index + 1).min(self.profiles.len().saturating_sub(1))
                }
                K::Char('S') if self.connection.is_some() => {
                    self.begin_edit(Edit::Save, String::new())
                }
                K::Enter => {
                    if let Some(profile) = self.profiles.get(self.profile_index) {
                        let form = ConnectForm::from(profile);
                        self.form_before_selection = Some(std::mem::replace(&mut self.form, form));
                        self.change_screen(Screen::Login);
                    }
                }
                _ => {}
            },
            _ => return self.connected_key(key, area),
        };
        Ok(Outcome::Done(None))
    }

    fn audit_key(&mut self, key: KeyCode) -> Result<Outcome<Option<Job>>> {
        use KeyCode as K;
        let Some(view) = &mut self.audit else {
            return Ok(Outcome::Done(None));
        };
        let detail = self.screen == Screen::KeyAuditDetail;
        match key {
            K::Char('q') => return Ok(Outcome::Quit),
            K::Esc if detail => {
                let offset = self.offset;
                self.change_screen(Screen::KeyAudit);
                self.offset = offset;
            }
            K::Esc => {
                let (screen, offset) = view.return_to;
                self.audit = None;
                self.change_screen(screen);
                self.offset = offset;
            }
            K::F(7) => {
                let path = view.path.to_string_lossy().into_owned();
                self.begin_edit(Edit::AuditManifest, path);
            }
            K::F(9) => self.begin_edit(Edit::AuditPeer, String::new()),
            K::Char('r') if view.peer.is_some() => {
                let form = view
                    .peer
                    .as_ref()
                    .map(|peer| peer.form.clone())
                    .unwrap_or_default();
                self.open_audit_connection(form);
            }
            K::Char('r') => return Ok(Outcome::Done(Some(audit_job(view.path.clone())?))),
            K::Char('e') => self.begin_edit(
                Edit::ExportAudit,
                format!("redis-tui-key-audit-{}.json", incident::now_millis()),
            ),
            K::Char('f') if !detail => {
                view.filter = match view.filter {
                    None => Some(CheckStatus::Failed),
                    Some(CheckStatus::Failed) => Some(CheckStatus::Indeterminate),
                    Some(CheckStatus::Indeterminate) => Some(CheckStatus::Passed),
                    Some(CheckStatus::Passed) => None,
                };
                self.offset = 0;
            }
            K::Char('x') if !detail && view.peer.is_some() => {
                view.differences_only = !view.differences_only;
                self.offset = 0;
            }
            K::Enter if !detail && view.visible().nth(self.offset).is_some() => {
                let offset = self.offset;
                self.change_screen(Screen::KeyAuditDetail);
                self.offset = offset;
            }
            K::Up | K::PageUp if !detail => {
                self.offset = self
                    .offset
                    .saturating_sub(if key == K::Up { 1 } else { 10 });
            }
            K::Down | K::PageDown if !detail => {
                let step = if key == K::Down { 1 } else { 10 };
                self.offset = (self.offset + step).min(view.visible().count().saturating_sub(1));
            }
            _ => {}
        }
        Ok(Outcome::Done(None))
    }

    fn open_audit_connection(&mut self, form: ConnectForm) {
        self.audit_connection = Some(AuditConnection {
            form,
            return_to: (self.screen, self.offset),
        });
        self.change_screen(Screen::KeyAuditPeer);
    }

    fn audit_connection_key(&mut self, key: KeyEvent) -> Outcome<Option<Job>> {
        use KeyCode as K;
        let Some(peer) = &mut self.audit_connection else {
            return Outcome::Done(None);
        };
        match key.code {
            K::Esc => {
                let (screen, offset) = peer.return_to;
                self.audit_connection = None;
                self.change_screen(screen);
                self.offset = offset;
            }
            K::Enter => return Outcome::Done(Some(Job::CompareAudit)),
            K::Up | K::BackTab => {
                peer.form.field = (peer.form.field + ConnectForm::FIELDS - 1) % ConnectForm::FIELDS;
            }
            K::Down | K::Tab => peer.form.field = (peer.form.field + 1) % ConnectForm::FIELDS,
            _ => {
                if let Some(input) = edit_input(key) {
                    self.notice = None;
                    peer.form.edit(input);
                }
            }
        }
        Outcome::Done(None)
    }

    fn connected_key(&mut self, key: KeyEvent, area: Rect) -> Result<Outcome<Option<Job>>> {
        use KeyCode as K;
        if self.screen == Screen::Detail
            && let Some(preview) = self.detail.as_mut().and_then(DetailView::text_preview)
        {
            if key.code == K::Char('/') {
                let query = preview.query().to_owned();
                self.begin_edit(Edit::FindPreview, query);
                return Ok(Outcome::Done(None));
            }
            if preview.navigate(key.code, ui::detail_preview_area(area)) {
                return Ok(Outcome::Done(None));
            }
        }
        if self.screen == Screen::Detail
            && let Some(action) = self.stream_key(key.code)
        {
            return Ok(Outcome::Done(action.map(Job::Stream)));
        }
        match key.code {
            K::Delete | K::Char('x') if self.screen == Screen::Detail => {
                self.begin_edit(Edit::DeleteKey, String::new());
            }
            K::F(7)
                if matches!(
                    self.screen,
                    Screen::Ranking | Screen::Scope | Screen::Keys | Screen::Health
                ) && self.connection.is_some() =>
            {
                self.begin_edit(Edit::AuditManifest, String::new());
            }
            K::Char('e' | 'E') => {
                if self.incident()?.has_readings() {
                    if key.code == K::Char('E') {
                        self.notice = None;
                        self.linked_export = Some(LinkedExport::new(
                            self.connection
                                .as_ref()
                                .and_then(|connection| connection.report_link.as_ref()),
                        ));
                    } else {
                        self.begin_edit(Edit::Export, report_filename());
                    }
                } else {
                    self.info("请先采样或读取节点状态，再导出报告");
                }
            }
            K::Char('h') => {
                if self.screen != Screen::Health {
                    self.change_screen(Screen::Health);
                    self.offset = self.health_cursor.min(self.health.len().saturating_sub(1));
                }
                if self.health.is_empty() {
                    return Ok(Outcome::Done(Some(Job::Health)));
                }
            }
            K::Char('T') if matches!(self.screen, Screen::Health | Screen::Durability) => {
                self.history_return = self.screen;
                self.change_screen(Screen::HealthHistory);
            }
            K::F(8) if self.screen.monitors_health() => {
                if self.auto_capture.take().is_some() {
                    self.info("自动留证已关闭");
                } else {
                    self.begin_edit(Edit::CaptureFolder, String::new());
                }
            }
            K::Char('L') if self.screen.monitors_health() => {
                self.health_refresh = if matches!(self.health_refresh, HealthRefresh::Off) {
                    HealthRefresh::Waiting(Instant::now())
                } else {
                    self.auto_capture = None;
                    HealthRefresh::Off
                };
            }
            K::Char('I') if self.screen.monitors_health() => {
                self.health_refresh_seconds = match self.health_refresh_seconds {
                    5 => 10,
                    10 => 30,
                    _ => 5,
                };
                if matches!(self.health_refresh, HealthRefresh::Waiting(_)) {
                    self.schedule_health_refresh();
                }
                self.info(format!("自动刷新间隔 {} 秒", self.health_refresh_seconds));
            }
            K::Char('D') => {
                if self.screen != Screen::Keyspace {
                    self.change_screen(Screen::Keyspace);
                }
                if self.health.is_empty() {
                    return Ok(Outcome::Done(Some(Job::Health)));
                }
            }
            K::Char('j') if self.screen == Screen::Health && !self.health.is_empty() => {
                self.change_screen(Screen::Durability);
                self.offset = self.health_cursor;
            }
            K::Char('r')
                if matches!(
                    self.screen,
                    Screen::Health | Screen::Keyspace | Screen::Durability
                ) =>
            {
                return Ok(Outcome::Done(Some(Job::Health)));
            }
            K::Enter if self.screen == Screen::Keyspace => {
                return Ok(Outcome::Done(self.browse_keyspace()));
            }
            K::Enter | K::Char('l') if self.screen == Screen::Health => {
                if let Some(row) = self.health.get(self.offset) {
                    return Ok(Outcome::Done(Some(Job::Slowlog(row.node.clone()))));
                }
            }
            K::Char('i') if self.screen == Screen::Health => {
                if let Some(row) = self.health.get(self.offset) {
                    return Ok(Outcome::Done(Some(Job::Commands(row.node.clone()))));
                }
            }
            K::Char('v') if self.screen == Screen::Health => {
                if let Some(row) = self.health.get(self.offset) {
                    return Ok(Outcome::Done(Some(Job::Latency(row.node.clone()))));
                }
            }
            K::Char('w') if self.screen == Screen::Health => {
                if let Some(row) = self.health.get(self.offset) {
                    return Ok(Outcome::Done(Some(Job::Clients(row.node.clone()))));
                }
            }
            K::Char('r') if self.screen == Screen::ClientPressure => {
                if let Some(view) = &self.clients {
                    return Ok(Outcome::Done(Some(Job::Clients(view.current.node.clone()))));
                }
            }
            K::Tab if self.screen == Screen::ClientPressure => {
                if let Some(view) = &mut self.clients {
                    view.pane = view.pane.next();
                    self.offset = 0;
                }
            }
            K::Char('s') if self.screen == Screen::ClientPressure => {
                if let Some(view) = &mut self.clients
                    && view.previous.is_some()
                    && matches!(
                        view.pane,
                        client_pressure::Pane::Name | client_pressure::Pane::Source
                    )
                {
                    view.by_change = !view.by_change;
                    self.offset = 0;
                }
            }
            K::Char('r') if self.screen == Screen::Latency => {
                if let Some(latest) = &self.latency {
                    return Ok(Outcome::Done(Some(Job::Latency(latest.node.clone()))));
                }
            }
            K::Enter if self.screen == Screen::Latency => {
                if let Some(event) = self
                    .latency
                    .as_ref()
                    .and_then(|latest| latest.events.get(self.offset))
                {
                    return Ok(Outcome::Done(Some(Job::LatencyHistory(event.name.clone()))));
                }
            }
            K::Char('r') if self.screen == Screen::LatencyHistory => {
                if let Some(history) = &self.latency_history {
                    return Ok(Outcome::Done(Some(Job::LatencyHistory(
                        history.name.clone(),
                    ))));
                }
            }
            K::Esc if self.screen == Screen::LatencyHistory => {
                self.change_screen(Screen::Latency);
                self.offset = self.latency_cursor;
            }
            K::Char('r') if self.screen == Screen::Commands => {
                if let Some(stats) = &self.commands {
                    return Ok(Outcome::Done(Some(Job::Commands(stats.node.clone()))));
                }
            }
            K::Char('s') if self.screen == Screen::Commands => {
                self.command_sort = self.command_sort.next();
                self.offset = 0;
            }
            K::Char('v') if self.screen == Screen::Commands => {
                if self
                    .commands
                    .as_ref()
                    .is_some_and(|stats| stats.window.is_some())
                {
                    self.command_interval = !self.command_interval;
                    self.offset = 0;
                } else {
                    self.info("区间统计需要同一节点的两次有效读数");
                }
            }
            K::Char('r') if self.screen == Screen::Slowlog => {
                if let Some(log) = &self.slowlog {
                    return Ok(Outcome::Done(Some(Job::Slowlog(log.node.clone()))));
                }
            }
            K::Esc
                if matches!(
                    self.screen,
                    Screen::Keyspace
                        | Screen::Durability
                        | Screen::Slowlog
                        | Screen::Commands
                        | Screen::ClientPressure
                        | Screen::Latency
                ) =>
            {
                self.change_screen(Screen::Health);
                self.offset = self.health_cursor.min(self.health.len().saturating_sub(1));
            }
            K::Esc if self.screen == Screen::Health => self.change_screen(Screen::Ranking),
            K::Char('q') => return Ok(Outcome::Quit),
            K::Char('c') => self.open_form(),
            K::F(2) | K::Char('p') => self.open_profiles(),
            K::Char('S') => self.begin_edit(Edit::Save, String::new()),
            K::Char('d') => {
                if let Some(topology) = self.topology() {
                    if topology.clustered {
                        self.info("Redis Cluster 使用 DB 0");
                    } else {
                        self.begin_edit(Edit::Database, topology.db().to_string());
                    }
                }
            }
            K::Char('b') | K::Char('k') => {
                self.change_screen(Screen::Keys);
                if self.browse.is_none() {
                    return Ok(Outcome::Done(Some(Job::Search)));
                }
            }
            K::Char('s') => self.change_screen(Screen::Scope),
            K::Char('o') if self.topology().is_some_and(|topology| topology.clustered) => {
                self.change_screen(Screen::Topology);
            }
            K::F(5) | K::Char('r') if self.screen == Screen::Topology || key.code == K::F(5) => {
                if self.topology().is_some_and(|topology| {
                    topology.clustered || topology.sentinel_service().is_some()
                }) {
                    return Ok(Outcome::Done(Some(Job::RefreshTopology)));
                }
                self.info("单机连接无需刷新集群拓扑");
            }

            K::Char('m') => self.change_screen(Screen::Namespaces),
            K::Char('u') => {
                self.change_screen(Screen::Expiration);
                if !self
                    .report
                    .as_ref()
                    .is_some_and(|report| report.expiration_sampled)
                {
                    return Ok(Outcome::Done(Some(Job::Sample)));
                }
            }
            K::Char('a') => {
                if self.baseline.is_some() {
                    self.change_screen(Screen::Compare);
                } else {
                    self.pin_baseline();
                }
            }
            K::Char('A') => self.pin_baseline(),
            K::Char('t') => self.change_screen(Screen::Ranking),
            K::Char('g') if self.screen != Screen::Detail => {
                self.begin_edit(Edit::ExactKey, String::new())
            }
            K::Char('f') if self.screen == Screen::Detail => {
                if let Some(detail) = &self.detail
                    && detail.detail.kind == Some(KeyType::Hash)
                {
                    self.begin_edit(Edit::Hash, detail.filter.clone());
                }
            }
            K::Char('f') if self.screen != Screen::Compare => {
                self.begin_edit(Edit::Prefix, self.prefix.clone())
            }
            K::Char('n') if !matches!(self.screen, Screen::Detail | Screen::Compare) => {
                if let Some(total) = self.topology().map(|topology| topology.nodes.len())
                    && total > 1
                {
                    self.selected_node = match self.selected_node {
                        Some(index) if index + 1 == total => None,
                        Some(index) => Some(index + 1),
                        None => Some(0),
                    };
                    self.clear_results();
                    if self.screen == Screen::Keys {
                        return Ok(Outcome::Done(Some(Job::Search)));
                    }
                    if matches!(
                        self.screen,
                        Screen::Namespaces | Screen::Expiration | Screen::ExpirationKeys
                    ) {
                        return Ok(Outcome::Done(Some(Job::Sample)));
                    }
                    self.change_screen(Screen::Ranking);
                }
            }
            K::Char('y') if self.screen == Screen::Keys => {
                self.key_type = match self.key_type {
                    Some(index) if index + 1 == KeyType::ALL.len() => None,
                    Some(index) => Some(index + 1),
                    None => Some(0),
                };
                self.browse = None;
                self.key_index = 0;
                return Ok(Outcome::Done(Some(Job::Search)));
            }
            K::Enter if self.screen == Screen::Keys => {
                if let Some(key) = self
                    .browse
                    .as_ref()
                    .and_then(|history| history.page().keys.get(self.key_index))
                {
                    return Ok(Outcome::Done(Some(Job::Open {
                        key: key.key.clone(),
                        back: Screen::Keys,
                    })));
                }
            }
            K::Char('r') if self.screen == Screen::Keys => {
                return Ok(Outcome::Done(Some(Job::Search)));
            }
            K::Char('[') if self.screen == Screen::Keys => {
                if let Some(history) = &mut self.browse
                    && history.selected > 0
                {
                    history.selected -= 1;
                    self.key_index = 0;
                }
            }
            K::Char(']') if self.screen == Screen::Keys => {
                if let Some(history) = &mut self.browse {
                    if history.selected + 1 < history.pages.len() {
                        history.selected += 1;
                        self.key_index = 0;
                    } else if history.page().more {
                        return Ok(Outcome::Done(Some(Job::SearchMore)));
                    }
                }
            }
            K::Char('r') if self.screen == Screen::Compare => {
                return Ok(Outcome::Done(Some(Job::Compare)));
            }
            K::Char('r')
                if matches!(
                    self.screen,
                    Screen::Namespaces | Screen::Expiration | Screen::ExpirationKeys
                ) =>
            {
                return Ok(Outcome::Done(Some(Job::Sample)));
            }
            K::Char('r') if self.screen == Screen::Detail => {
                if let Some(view) = &self.detail {
                    let key = &view.detail.key;
                    return Ok(Outcome::Done(Some(Job::Open {
                        key: key.key.clone(),
                        back: view.back,
                    })));
                }
            }
            K::Enter | K::Char('r') if matches!(self.screen, Screen::Ranking | Screen::Scope) => {
                self.change_screen(Screen::Ranking);
                return Ok(Outcome::Done(Some(Job::Sample)));
            }
            K::Enter if self.screen == Screen::Namespaces => {
                let Some(report) = &self.report else {
                    return Ok(Outcome::Done(Some(Job::Sample)));
                };
                let next =
                    report
                        .namespaces
                        .get(self.offset)
                        .and_then(|item| match &item.namespace {
                            Namespace::Prefix(prefix) => {
                                std::str::from_utf8(prefix).ok().map(str::to_owned)
                            }
                            _ => None,
                        });
                if let Some(next) = next {
                    self.namespace_path
                        .push(std::mem::replace(&mut self.prefix, next));
                    self.clear_results();
                    return Ok(Outcome::Done(Some(Job::Sample)));
                }
                self.info("此分组没有可继续展开的文本前缀");
            }
            K::Enter if self.screen == Screen::Expiration => {
                let Some(report) = self
                    .report
                    .as_ref()
                    .filter(|report| report.expiration_sampled)
                else {
                    return Ok(Outcome::Done(Some(Job::Sample)));
                };
                let group = ExpirationGroup::ALL[self.offset];
                if report.expiry_bucket(group).ranking.is_empty() {
                    self.info("这个分组没有已测量的 Key");
                } else {
                    self.expiration_group = group;
                    self.change_screen(Screen::ExpirationKeys);
                }
            }
            K::Enter if self.screen == Screen::ExpirationKeys => {
                if let Some(row) = self
                    .report
                    .as_ref()
                    .filter(|report| report.expiration_sampled)
                    .and_then(|report| {
                        report
                            .expiry_bucket(self.expiration_group)
                            .ranking
                            .get(self.offset)
                    })
                {
                    return Ok(Outcome::Done(Some(Job::Open {
                        key: row.key.to_vec(),
                        back: Screen::ExpirationKeys,
                    })));
                }
            }
            K::Esc if self.screen == Screen::ExpirationKeys => {
                self.change_screen(Screen::Expiration);
                self.offset = self.expiration_group as usize;
            }
            K::Backspace if self.screen == Screen::Namespaces => {
                if let Some(prefix) = self.namespace_path.pop() {
                    self.prefix = prefix;
                    self.clear_results();
                    return Ok(Outcome::Done(Some(Job::Sample)));
                }
            }
            K::Enter if self.screen == Screen::Compare => {
                if let Some(change) = self
                    .comparison
                    .as_ref()
                    .and_then(|changes| changes.get(self.offset))
                {
                    return Ok(Outcome::Done(Some(Job::Open {
                        key: change.key.clone(),
                        back: Screen::Compare,
                    })));
                }
                return Ok(Outcome::Done(Some(Job::Compare)));
            }
            K::Esc
                if matches!(
                    self.screen,
                    Screen::Compare | Screen::Namespaces | Screen::Topology | Screen::Expiration
                ) =>
            {
                self.change_screen(Screen::Ranking)
            }
            K::Esc if self.screen == Screen::Detail => {
                let back = self.detail.as_ref().map_or(Screen::Keys, |view| view.back);
                self.change_screen(back);
            }
            K::Left | K::PageUp | K::Char('<') if self.screen == Screen::Detail => {
                if self
                    .detail
                    .as_ref()
                    .is_some_and(|detail| detail.page_index > 0)
                {
                    return Ok(Outcome::Done(Some(Job::Page(PageMove::Prev))));
                }
            }
            K::Right | K::PageDown | K::Char('>') if self.screen == Screen::Detail => {
                if let Some(next) = self.detail.as_ref().and_then(|view| view.page.next.clone()) {
                    return Ok(Outcome::Done(Some(Job::Page(PageMove::Next(next)))));
                }
            }
            K::Up if self.screen == Screen::Keys => {
                self.key_index = self.key_index.saturating_sub(1)
            }
            K::Down if self.screen == Screen::Keys => {
                self.key_index = (self.key_index + 1).min(self.key_count().saturating_sub(1));
            }
            K::PageUp if self.screen == Screen::Keys => {
                self.key_index = self.key_index.saturating_sub(10)
            }
            K::PageDown if self.screen == Screen::Keys => {
                self.key_index = (self.key_index + 10).min(self.key_count().saturating_sub(1));
            }
            K::PageUp if self.screen.shows_latency() => {
                self.offset = self.offset.saturating_sub(10);
            }
            K::PageDown if self.screen.shows_latency() => {
                self.offset = (self.offset + 10).min(self.scroll_count().saturating_sub(1));
            }
            K::Up => self.offset = self.offset.saturating_sub(1),
            K::Down => self.offset = (self.offset + 1).min(self.scroll_count().saturating_sub(1)),
            _ => {}
        };
        Ok(Outcome::Done(None))
    }

    fn stream_key(&mut self, code: KeyCode) -> Option<Option<StreamAction>> {
        use KeyCode as K;
        let view = self
            .detail
            .as_mut()
            .filter(|view| view.detail.kind == Some(KeyType::Stream))?;
        let stream = &mut view.stream;
        let action = match (stream.pane, code) {
            (_, K::Char('g')) | (StreamPane::Groups, K::Char('r')) => Some(StreamAction::Groups),
            (_, K::Char('P')) => {
                self.begin_edit(Edit::PendingGroup, String::new());
                None
            }
            (StreamPane::Values, _) => return None,
            (_, K::Delete | K::Char('x')) => None,
            (StreamPane::Groups, K::Esc) => {
                stream.pane = StreamPane::Values;
                None
            }
            (StreamPane::Pending, K::Esc) => {
                stream.pane = if stream.groups.is_some() {
                    StreamPane::Groups
                } else {
                    StreamPane::Values
                };
                None
            }
            (StreamPane::Preview, K::Esc) => {
                stream.pane = StreamPane::Pending;
                None
            }
            (StreamPane::Groups, K::Up) => {
                stream.group_index = stream.group_index.saturating_sub(1);
                None
            }
            (StreamPane::Groups, K::Down) => {
                stream.group_index =
                    (stream.group_index + 1).min(stream.group_rows().len().saturating_sub(1));
                None
            }
            (StreamPane::Groups, K::Enter) => stream
                .group_rows()
                .get(stream.group_index)
                .map(|group| StreamAction::OpenGroup(group.name.clone())),
            (StreamPane::Pending, key) => {
                let pending = stream.pending.as_mut()?;
                match key {
                    K::Enter => pending
                        .page
                        .entries
                        .get(pending.selected)
                        .map(|entry| StreamAction::Preview(entry.id.clone())),
                    K::Up => {
                        pending.selected = pending.selected.saturating_sub(1);
                        None
                    }
                    K::Down => {
                        pending.selected = (pending.selected + 1)
                            .min(pending.page.entries.len().saturating_sub(1));
                        None
                    }
                    K::Left | K::PageUp | K::Char('<') => {
                        pending
                            .page_index
                            .checked_sub(1)
                            .map(|index| StreamAction::PendingPage {
                                index,
                                start: pending.starts[index].clone(),
                            })
                    }
                    K::Right | K::PageDown | K::Char('>') => {
                        pending
                            .page
                            .next
                            .as_ref()
                            .map(|start| StreamAction::PendingPage {
                                index: pending.page_index + 1,
                                start: Some(start.clone()),
                            })
                    }
                    K::Char('r') => Some(StreamAction::PendingPage {
                        index: pending.page_index,
                        start: pending.starts[pending.page_index].clone(),
                    }),
                    _ => return None,
                }
            }
            (StreamPane::Preview, K::Char('r')) => stream
                .preview
                .as_ref()
                .map(|entry| StreamAction::Preview(entry.id.clone())),
            (_, K::Left | K::Right | K::PageUp | K::PageDown | K::Char('<' | '>')) => None,
            _ => return None,
        };
        Some(action)
    }

    fn paste(&mut self, text: &str) {
        if let Some(form) = &mut self.linked_export {
            self.notice = None;
            form.edit(Input::Paste(text));
        } else if let Some(prompt) = &mut self.prompt {
            self.notice = None;
            apply_input(&mut prompt.text, Input::Paste(text));
        } else if self.screen == Screen::Login {
            self.notice = None;
            self.form.edit(Input::Paste(text));
        } else if let Some(peer) = &mut self.audit_connection {
            self.notice = None;
            peer.form.edit(Input::Paste(text));
        }
    }

    fn key_count(&self) -> usize {
        self.browse
            .as_ref()
            .map_or(0, |history| history.page().keys.len())
    }

    fn standalone_keyspace(&self) -> Option<&Keyspace> {
        let node = self.topology()?.nodes.first()?;
        self.health
            .iter()
            .find(|row| row.node.label == node.label)?
            .reading
            .as_ref()
            .ok()?
            .metrics
            .keyspace
            .as_ref()
    }

    fn browse_keyspace(&mut self) -> Option<Job> {
        let topology = self.topology()?;
        if topology.clustered {
            topology.nodes.get(self.offset)?;
            if self.selected_node != Some(self.offset) {
                self.selected_node = Some(self.offset);
                self.clear_results();
            }
        } else {
            let &db = self
                .standalone_keyspace()?
                .databases
                .keys()
                .nth(self.offset)?;
            if i64::from(db) != topology.db() {
                return Some(Job::Database(db));
            }
        }
        self.change_screen(Screen::Keys);
        Some(Job::Search)
    }

    fn scroll_count(&self) -> usize {
        match self.screen {
            Screen::ConnectionCheck => self
                .connection_check
                .as_ref()
                .and_then(|check| check.result.as_ref().ok())
                .map_or(0, |routes| routes.nodes.len()),
            Screen::Health | Screen::Durability => self.health.len(),
            Screen::Keyspace => match self.topology() {
                Some(topology) if topology.clustered => topology.nodes.len(),
                _ => self
                    .standalone_keyspace()
                    .map_or(0, |keyspace| keyspace.databases.len()),
            },
            Screen::Slowlog => self.slowlog.as_ref().map_or(0, |log| log.entries.len()),
            Screen::ClientPressure => self.clients.as_ref().map_or(0, |view| match view.pane {
                client_pressure::Pane::Name | client_pressure::Pane::Source => view.groups().len(),
                _ => view.clients().len(),
            }),
            Screen::Latency => self
                .latency
                .as_ref()
                .map_or(0, |latest| latest.events.len()),
            Screen::LatencyHistory => self
                .latency_history
                .as_ref()
                .map_or(0, |history| history.points.len()),
            Screen::Commands => self
                .commands
                .as_ref()
                .map_or(0, |stats| stats.visible_rows(self.command_interval).len()),
            Screen::Detail => self
                .detail
                .as_ref()
                .map_or(0, |view| match &view.page.content {
                    Content::Rows(rows) => rows.len(),
                    Content::Text { .. } | Content::Metadata => 0,
                }),
            Screen::Scope => self.report.as_ref().map_or(0, |report| report.scope.len()),
            Screen::Topology => self.topology().map_or(0, |topology| {
                topology.peers().len() + topology.unmapped().len()
            }),
            Screen::Namespaces => self
                .report
                .as_ref()
                .map_or(0, |report| report.namespaces.len()),
            Screen::Expiration => self.report.as_ref().map_or(0, |report| {
                if report.expiration_sampled {
                    ExpirationGroup::ALL.len()
                } else {
                    0
                }
            }),
            Screen::ExpirationKeys => self.report.as_ref().map_or(0, |report| {
                report.expiry_bucket(self.expiration_group).ranking.len()
            }),
            Screen::Compare => self.comparison.as_ref().map_or(0, Vec::len),
            _ => self
                .report
                .as_ref()
                .map_or(0, |report| report.ranking.len()),
        }
    }

    async fn execute_job(&self, job: Job, cancel: CancellationToken) -> Result<Completion> {
        let nodes = || {
            let topology = self.topology().context("请先连接 Redis")?;
            Ok::<_, anyhow::Error>(match self.selected_node {
                Some(node) => vec![topology.nodes[node].clone()],
                None => topology.nodes.clone(),
            })
        };
        Ok(match job {
            Job::Connect => Completion::Connected(self.form.login.connect().await?),
            Job::CheckConnect => Completion::ConnectionCheck(Check::run(&self.form.login).await),
            Job::Health => {
                let topology = self.topology().context("请先连接 Redis")?;
                Completion::Health(diagnostics::health(topology.health_targets(), cancel).await)
            }
            Job::Slowlog(node) => Completion::Slowlog(diagnostics::slowlog(node, cancel).await?),
            Job::Clients(node) => Completion::Clients(client_pressure::read(node, cancel).await?),
            Job::Latency(node) => Completion::Latency(latency::latest(node, cancel).await?),
            Job::LatencyHistory(event) => {
                let latest = self.latency.as_ref().context("请先读取延迟事件列表")?;
                Completion::LatencyHistory(latency::history(&latest.node, event, cancel).await?)
            }
            Job::KeyAudit { path, targets } => {
                let topology = self.topology().context("请先连接 Redis")?;
                let result = key_audit::run(topology.clone(), targets).await?;
                Completion::KeyAudit(path, Box::new(result))
            }
            Job::CompareAudit => {
                let current = self.topology().context("请先连接 Redis")?;
                let view = self.audit.as_ref().context("请先导入 Key 验收规则")?;
                let peer = self.audit_connection.as_ref().context("请先设置对照连接")?;
                let peer = peer.form.login.connect().await.context("对照连接失败")?;
                let (current, peer) = tokio::try_join!(
                    key_audit::run(current.clone(), view.result.targets()?),
                    key_audit::run(peer, view.result.targets()?),
                )?;
                Completion::CompareAudit(Box::new(current), Box::new(peer))
            }
            Job::Commands(node) => {
                let previous = self
                    .commands
                    .as_ref()
                    .filter(|stats| stats.node.label == node.label);
                Completion::Commands(diagnostics::command_stats(node, previous, cancel).await?)
            }
            Job::RefreshTopology => Completion::Refreshed(
                self.topology()
                    .context("请先连接 Redis")?
                    .refresh(None, None)
                    .await?,
            ),
            Job::Database(db) => {
                let topology = self.topology().context("请先连接 Redis")?;
                let changed = topology
                    .change_db(db)
                    .await
                    .with_context(|| format!("无法切换到 DB {db}"))?;
                Completion::Database(changed)
            }
            Job::Sample => Completion::Sample(
                redis_scan::sample(
                    nodes()?,
                    self.prefix.clone(),
                    self.top,
                    self.limit,
                    self.with_ttl
                        || matches!(self.screen, Screen::Expiration | Screen::ExpirationKeys),
                    cancel,
                )
                .await,
            ),
            Job::Compare => {
                let baseline = self.baseline.as_ref().context("请先固定大 Key 采样基线")?;
                Completion::Compare(redis_scan::compare(baseline, cancel).await)
            }
            Job::Search | Job::SearchMore => {
                let append = matches!(job, Job::SearchMore);
                let (scan, recent) = if append {
                    let history = self
                        .browse
                        .as_ref()
                        .context("搜索范围已变化，请按 r 重新搜索")?;
                    let recent = history
                        .pages
                        .iter()
                        .flat_map(|page| &page.keys)
                        .map(|key| key.key.as_slice())
                        .collect();
                    (history.scan.clone(), recent)
                } else {
                    let kind = self.key_type.map(|index| KeyType::ALL[index].name());
                    (
                        BrowseScan::new(nodes()?, &self.prefix, kind),
                        Default::default(),
                    )
                };
                let (scan, page) = scan.next(recent, cancel).await;
                Completion::Search { scan, page, append }
            }
            Job::Open { key, back } => {
                let topology = self.topology().context("请先连接 Redis")?;
                let (detail, refreshed) = open_key(topology, key, KeyFields::ALL).await?;
                let (detail, refreshed) = match (detail, refreshed) {
                    (Ok(detail), refreshed) => (detail, refreshed),
                    (Err(error), None) => return Err(error),
                    (Err(error), Some(topology)) => {
                        return Ok(Completion::ReroutedKeyError {
                            topology,
                            error,
                            back,
                        });
                    }
                };
                let filter = if self.screen == Screen::Detail {
                    self.detail.as_ref().map_or("", |view| view.filter.as_str())
                } else {
                    ""
                };
                let page = detail.page(&Position::First, filter).await;
                Completion::Detail {
                    detail,
                    page,
                    refreshed: refreshed.map(Box::new),
                    back,
                }
            }
            Job::Page(movement) => {
                let view = self.detail.as_ref().context("请先打开 Key 详情")?;
                let (position, filter) = match &movement {
                    PageMove::Next(next) => (next, view.filter.as_str()),
                    PageMove::Prev => (&view.positions[view.page_index - 1], view.filter.as_str()),
                    PageMove::Filter(filter) => (&Position::First, filter.as_str()),
                };
                let page = view.detail.page(position, filter).await?;
                Completion::Page { movement, page }
            }
            Job::Stream(action) => {
                let view = self.detail.as_ref().context("请先打开 Stream Key")?;
                Completion::Stream(view.stream.read(&view.detail, action).await?)
            }
            Job::DeleteKey => {
                let view = self.detail.as_ref().context("请重新打开要删除的 Key")?;
                let topology = self.topology().context("请先连接 Redis")?;
                Completion::Deleted(key_detail::delete(topology, &view.detail).await?)
            }
        })
    }

    fn apply_refreshed_topology(&mut self, topology: Topology) -> bool {
        let Some(connection) = self.connection.as_mut() else {
            return false;
        };
        let changed = !connection.topology.same_routing(&topology);
        self.selected_node = self.selected_node.and_then(|index| {
            let selected = &connection.topology.nodes[index].label;
            topology
                .nodes
                .iter()
                .position(|node| &node.label == selected)
        });
        connection.topology = topology;
        if changed {
            self.clear_session_results();
            self.health_history.mark_routing_change();
            if let Some(capture) = &mut self.auto_capture {
                capture.reset_streak();
            }
        }
        changed
    }

    fn capture_health(&mut self, mut rows: Vec<HealthRow>, source: Source) {
        diagnostics::compare_health(&mut rows, &self.health);
        self.health_history.capture(&rows, source);
        self.health = rows;
        if matches!(source, Source::Automatic) {
            self.maybe_auto_capture();
        }
        if !self.screen.shows_history() {
            self.offset = self.offset.min(self.scroll_count().saturating_sub(1));
        }
        self.schedule_health_refresh();
    }

    fn maybe_auto_capture(&mut self) {
        let Some(round) = self.health_history.rounds().front() else {
            return;
        };
        let Some(record) = self
            .auto_capture
            .as_mut()
            .and_then(|capture| capture.observe(&self.health, round.sequence))
        else {
            return;
        };
        let Some(topology) = self.topology() else {
            return;
        };
        let report = Incident {
            topology,
            health: &self.health,
            health_history: Some(&self.health_history),
            sample: None,
            comparison: None,
            slowlog: None,
            commands: None,
            latency: None,
        }
        .to_json(None);
        if let Some(capture) = &mut self.auto_capture {
            capture.save(report, record);
        }
    }

    fn complete(&mut self, result: Completion) -> Option<Job> {
        match result {
            Completion::ConnectionCheck(check) => {
                self.change_screen(Screen::ConnectionCheck);
                self.connection_check = Some(check);
            }
            Completion::Health(rows) => self.capture_health(rows, Source::Manual),
            Completion::Slowlog(log) => {
                self.change_screen(Screen::Slowlog);
                self.slowlog = Some(log);
            }
            Completion::Commands(stats) => {
                self.change_screen(Screen::Commands);
                self.command_interval = stats.window.is_some();
                self.commands = Some(stats);
            }
            Completion::Clients(snapshot) => {
                let view = client_pressure::View::new(snapshot, self.clients.take());
                self.change_screen(Screen::ClientPressure);
                self.clients = Some(view);
            }
            Completion::Latency(latest) => {
                self.change_screen(Screen::Latency);
                self.latency = Some(latest);
                self.latency_history = None;
            }
            Completion::LatencyHistory(history) => {
                if self.screen == Screen::Latency {
                    self.latency_cursor = self.offset;
                }
                self.change_screen(Screen::LatencyHistory);
                self.latency_history = Some(history);
            }
            Completion::KeyAudit(path, result) => {
                let return_to = self
                    .audit
                    .as_ref()
                    .map_or((self.screen, self.offset), |view| view.return_to);
                let filter = self
                    .audit
                    .as_ref()
                    .filter(|view| view.path == path)
                    .and_then(|view| view.filter);
                self.change_screen(Screen::KeyAudit);
                self.audit = Some(AuditView {
                    path,
                    result,
                    filter,
                    differences_only: false,
                    peer: None,
                    return_to,
                });
            }
            Completion::CompareAudit(current, peer) => {
                if let Some(view) = &mut self.audit
                    && let Some(mut connection) = self.audit_connection.take()
                {
                    connection.form.login.password.clear();
                    connection.form.login.sentinel_password.clear();
                    view.result = current;
                    view.peer = Some(AuditPeer {
                        result: peer,
                        form: connection.form,
                    });
                    view.filter = None;
                    view.differences_only = false;
                    self.change_screen(Screen::KeyAudit);
                }
            }
            Completion::Connected(topology) => {
                self.form.login.password.clear();
                self.form.login.sentinel_password.clear();
                self.form_before_selection = None;
                if let Some(name) = &self.form.profile {
                    let _ = profiles::remember(name);
                }
                self.connection = Some(Connection {
                    topology,
                    login: self.form.login.clone(),
                    profile: self.form.profile.clone(),
                    report_link: None,
                });
                self.selected_node = None;
                self.clear_session_results();
                self.health_history = History::default();
                self.history_anomalies_only = false;
                self.change_screen(Screen::Ranking);
            }
            Completion::Refreshed(topology) => {
                let sentinel = topology.sentinel_service().is_some();
                let changed = self.apply_refreshed_topology(topology);
                if sentinel {
                    if changed && matches!(self.screen, Screen::Detail | Screen::Compare) {
                        self.change_screen(Screen::Ranking);
                    }
                    self.info(if changed {
                        "Sentinel 主节点已切换。请重新采样"
                    } else {
                        "已确认 Sentinel 主节点"
                    });
                    return None;
                }
                self.change_screen(Screen::Topology);
                if changed {
                    self.info("拓扑已更新。请重新采样");
                } else {
                    self.info("已刷新集群拓扑");
                }
            }
            Completion::ReroutedKeyError {
                topology,
                error,
                back,
            } => {
                let changed = self.apply_refreshed_topology(topology);
                if changed && matches!(self.screen, Screen::Detail | Screen::Compare) {
                    let back = if back == Screen::Compare {
                        Screen::Ranking
                    } else {
                        back
                    };
                    self.change_screen(back);
                }
                self.fail(error.context("已刷新集群拓扑，重试 Key 失败"));
            }
            Completion::Database(topology) => {
                let db = topology.db();
                if let Some(connection) = &mut self.connection {
                    connection.topology = topology;
                }
                let browse = self.screen == Screen::Keyspace;
                let screen = if browse || matches!(self.screen, Screen::Keys | Screen::Detail) {
                    Screen::Keys
                } else {
                    Screen::Ranking
                };
                self.clear_session_results();
                self.health_history = History::default();
                self.history_anomalies_only = false;
                self.change_screen(screen);
                if browse {
                    return Some(Job::Search);
                }
                self.info(format!("已切换到 DB {db}。按 r 刷新"));
            }
            Completion::Sample(report) => {
                self.report = Some(report);
                self.offset = 0;
            }
            Completion::Compare(changes) => {
                self.comparison = Some(changes);
                self.comparison_at = Some(tokio::time::Instant::now());
                self.offset = 0;
            }
            Completion::Search { scan, page, append } => {
                if let Some(history) = self.browse.as_mut().filter(|_| append) {
                    history.push(scan, page);
                } else {
                    self.browse = Some(BrowseHistory {
                        scan,
                        pages: VecDeque::from([page]),
                        first: 1,
                        selected: 0,
                    });
                }
                self.key_index = 0;
            }
            Completion::Detail {
                detail,
                page,
                refreshed,
                back,
            } => {
                let filter = self
                    .detail
                    .as_ref()
                    .map_or_else(String::new, |view| view.filter.clone());
                let rerouted =
                    refreshed.is_some_and(|topology| self.apply_refreshed_topology(*topology));
                let back = if rerouted && back == Screen::Compare {
                    Screen::Ranking
                } else {
                    back
                };
                self.change_screen(Screen::Detail);
                if rerouted {
                    self.info("已刷新集群拓扑并重新定位 Key");
                }
                let page = match page {
                    Ok(page) => page,
                    Err(error) => {
                        self.fail(error);
                        Page {
                            content: Content::Metadata,
                            next: None,
                        }
                    }
                };
                self.detail = Some(DetailView {
                    detail,
                    page,
                    page_index: 0,
                    filter,
                    positions: vec![Position::First],
                    back,
                    stream: StreamInspection::default(),
                });
            }
            Completion::Page { movement, page } => {
                if let Some(detail) = &mut self.detail {
                    match movement {
                        PageMove::Next(position) => {
                            detail.positions.truncate(detail.page_index + 1);
                            detail.positions.push(position);
                            detail.page_index += 1;
                        }
                        PageMove::Prev => detail.page_index -= 1,
                        PageMove::Filter(filter) => {
                            detail.filter = filter;
                            detail.page_index = 0;
                            detail.positions.truncate(1);
                        }
                    }
                    detail.page = page;
                    self.offset = 0;
                }
            }
            Completion::Deleted(deleted) => {
                self.clear_results();
                self.comparison = None;
                self.comparison_at = None;
                self.change_screen(Screen::Ranking);
                self.info(if deleted {
                    "已删除 Key"
                } else {
                    "Key 已不存在"
                });
            }
            Completion::Stream(update) => {
                if let Some(view) = &mut self.detail {
                    view.stream.update(update);
                }
            }
        }
        None
    }
}

enum Input<'a> {
    Char(char),
    Paste(&'a str),
    Backspace,
    Clear,
}

fn edit_input(key: KeyEvent) -> Option<Input<'static>> {
    match key.code {
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => Some(Input::Clear),
        KeyCode::Char(character)
            if !key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                && !character.is_control() =>
        {
            Some(Input::Char(character))
        }
        KeyCode::Backspace => Some(Input::Backspace),
        _ => None,
    }
}

fn apply_input(text: &mut String, input: Input<'_>) {
    match input {
        Input::Char(character) => text.push(character),
        Input::Paste(value) => {
            text.extend(value.chars().filter(|character| !character.is_control()))
        }
        Input::Backspace => {
            text.pop();
        }
        Input::Clear => text.clear(),
    }
}

fn report_path(text: &str) -> Result<&Path> {
    let path = text.trim();
    let path = path
        .strip_prefix('"')
        .and_then(|quoted| quoted.strip_suffix('"'))
        .unwrap_or(path);
    ensure!(!path.is_empty(), "请填写报告文件路径");
    Ok(Path::new(path))
}

fn report_filename() -> String {
    format!("redis-tui-report-{}.json", incident::now_millis())
}

fn audit_job(path: PathBuf) -> Result<Job> {
    let targets = key_audit::read_keys(&path, key_audit::Mode::Verify)?;
    Ok(Job::KeyAudit { path, targets })
}

fn is_interrupt(key: KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('c' | 'C')) && key.modifiers.contains(KeyModifiers::CONTROL)
}

#[cfg(windows)]
fn main() -> Result<ExitCode> {
    windows_console::start(client())
}

#[cfg(not(windows))]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<ExitCode> {
    client().await
}

async fn client() -> Result<ExitCode> {
    let mut options = Options::parse();
    if let Some(paths) = &options.compare_reports {
        return report_diff::compare(&paths[0], &paths[1], options.diff_json);
    }
    let replay = options
        .replay_report
        .as_deref()
        .map(health_history::replay)
        .transpose()?;
    let report_link = options
        .report_link_key
        .as_deref()
        .zip(options.report_series.take())
        .map(|(key, series)| ReportLink::read(key, series))
        .transpose()?;
    if cfg!(windows) && std::env::args_os().nth(1).is_none() {
        options.connection_form = true;
    }
    let report = options.report;
    let check_connection = options.check_connection;
    let target = options
        .target_profile
        .as_deref()
        .map(|name| -> Result<_> {
            ensure!(
                options.url.is_some() || options.profile.is_some(),
                "请显式选择源集群地址或命名连接"
            );
            let mut target = profiles::by_name(name)?.login();
            if let Some(env) = &options.target_password_env {
                target.password = std::env::var(env).context("无法读取目标连接密码环境变量")?;
            }
            if let Some(path) = &options.target_cluster_map {
                target.cluster_map = path.clone();
            }
            Ok(target)
        })
        .transpose()?;
    let migration = options.migrate_cluster.then(|| cluster_migration::Options {
        apply: options.apply_migration,
        network: options.migration_network.take(),
        cutover_signal: options.cutover_signal.take(),
        deadline: Duration::from_secs(options.migration_seconds.unwrap_or(1800)),
    });
    let copy = options
        .copy_keys
        .as_deref()
        .map(|path| -> Result<_> {
            let keys = key_audit::read_keys(&incident::local_path(path)?, key_audit::Mode::Copy)?
                .into_iter()
                .map(key_audit::AuditTarget::into_key)
                .collect();
            Ok((keys, options.apply_copy))
        })
        .transpose()?;
    let audit_keys = match (
        options.inspect_keys.as_deref(),
        options.verify_keys.as_deref(),
    ) {
        (Some(path), _) => Some(key_audit::read_keys(path, key_audit::Mode::Inspect)?),
        (_, Some(path)) => Some(key_audit::read_keys(path, key_audit::Mode::Verify)?),
        (None, None) => None,
    };
    if !report && !check_connection && audit_keys.is_none() && copy.is_none() && migration.is_none()
    {
        ensure!(
            std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
            "请在交互式终端中运行，或使用 --report、--inspect-keys、--verify-keys 或 --check-connection 输出 JSON"
        );
    }
    let askpass = options.askpass;
    let sentinel_askpass = options.sentinel_askpass;
    let sentinel_password = options
        .sentinel_password_env
        .as_ref()
        .map(|name| {
            std::env::var(name)
                .with_context(|| format!("无法读取指定的 Sentinel 密码环境变量 {name}"))
        })
        .transpose()?;
    let password = options
        .password_env
        .as_ref()
        .map(|name| {
            std::env::var(name).with_context(|| format!("无法读取指定的密码环境变量 {name}"))
        })
        .transpose()?;
    let (mut app, connect_now) = App::new(options);
    let connect_now = if let Some((scope, history)) = replay {
        app.open_replay(scope, history, None);
        false
    } else {
        connect_now
    };
    if sentinel_askpass || sentinel_password.is_some() {
        ensure!(
            !app.form.login.sentinel_config.is_empty(),
            "请指定 --sentinel-config 或使用 Sentinel 命名连接"
        );
    }
    if let Some(password) = password {
        app.form.login.password = password;
    }
    if askpass && connect_now {
        app.form.login.password = rpassword::prompt_password("Redis 密码：")?;
    }
    if let Some(password) = sentinel_password {
        app.form.login.sentinel_password = password;
    }
    if sentinel_askpass && connect_now {
        app.form.login.sentinel_password = rpassword::prompt_password("Sentinel 密码：")?;
    }
    if report || check_connection || audit_keys.is_some() || copy.is_some() || migration.is_some() {
        ensure!(
            connect_now,
            "{}",
            app.notice
                .as_ref()
                .map_or("无法读取连接配置", |notice| &notice.text)
        );
        if let Some(keys) = audit_keys {
            return key_audit::write(&app.form.login, keys, std::io::stdout().lock()).await;
        }
        if let Some((keys, apply)) = copy {
            return cluster_copy::run(
                &app.form.login,
                target.as_ref().context("请设置 --target-profile")?,
                keys,
                apply,
                std::io::stdout().lock(),
            )
            .await;
        }
        if let Some(migration) = migration {
            return cluster_migration::run(
                &app.form.login,
                target.as_ref().context("请设置 --target-profile")?,
                migration,
                std::io::stdout().lock(),
            )
            .await;
        }
        if check_connection {
            return Check::run(&app.form.login)
                .await
                .write(std::io::stdout().lock());
        }
        return write_report(
            &app.form.login,
            app.prefix,
            app.top,
            app.limit,
            app.with_ttl,
            report_link,
        )
        .await;
    }
    #[cfg(windows)]
    let _console = windows_console::ConsoleModes::enter().context("无法设置 Windows 控制台")?;
    let mut terminal = ratatui::try_init()
        .inspect_err(|_| {
            // Initialization can fail after enabling raw input.
            let _ = ratatui::try_restore();
        })
        .context("无法初始化终端")?;
    let paste = match execute!(std::io::stdout(), EnableBracketedPaste) {
        Ok(()) => Ok(true),
        Err(error) if cfg!(windows) && error.kind() == std::io::ErrorKind::Unsupported => Ok(false),
        Err(error) => Err(error).context("无法启用终端输入"),
    };
    let bracketed_paste = matches!(paste, Ok(true));
    let result = match paste {
        Ok(_) => {
            let session = run(&mut terminal, &mut app, connect_now.then_some(Job::Connect));
            #[cfg(windows)]
            let session = windows_console::until_closed(session);
            session.await
        }
        Err(error) => Err(error),
    };
    let paste = if bracketed_paste {
        execute!(std::io::stdout(), DisableBracketedPaste)
    } else {
        Ok(())
    };
    let restored = ratatui::try_restore().context("无法恢复终端");
    result
        .and(paste.context("无法恢复终端输入"))
        .and(restored)?;
    Ok(ExitCode::SUCCESS)
}

async fn write_report(
    login: &Login,
    prefix: String,
    top: usize,
    limit: usize,
    with_ttl: bool,
    link: Option<ReportLink>,
) -> Result<ExitCode> {
    let topology = login.connect().await?;
    let cancel = CancellationToken::new();
    let (health, sample) = tokio::join!(
        diagnostics::health(topology.health_targets(), cancel.clone()),
        redis_scan::sample(topology.nodes.clone(), prefix, top, limit, with_ttl, cancel),
    );
    let incident = Incident {
        topology: &topology,
        health: &health,
        health_history: None,
        sample: Some(&sample),
        comparison: None,
        slowlog: None,
        commands: None,
        latency: None,
    };
    incident.write(std::io::stdout().lock(), link.as_ref())?;
    Ok(if incident.has_gaps() {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

async fn read_live_health(topology: Topology) -> (Option<Topology>, Vec<HealthRow>) {
    let refreshed = if topology.sentinel_service().is_some() {
        match topology.refresh(None, None).await {
            Ok(current) => Some(current),
            Err(_) => {
                let unavailable = topology
                    .health_targets()
                    .into_iter()
                    .map(|(node, primary)| {
                        HealthRow::new(
                            node,
                            primary,
                            Err(ScanStatus::Error("Sentinel 暂时无法确认主节点".into())),
                        )
                    })
                    .collect();
                return (None, unavailable);
            }
        }
    } else {
        None
    };
    let targets = refreshed.as_ref().unwrap_or(&topology).health_targets();
    let rows = diagnostics::health(targets, CancellationToken::new()).await;
    (refreshed, rows)
}

async fn run(terminal: &mut DefaultTerminal, app: &mut App, mut job: Option<Job>) -> Result<()> {
    let mut events = EventStream::new();
    let mut live_probe: Option<LocalBoxFuture<'static, _>> = None;
    loop {
        if let Some(mut task) = job.take() {
            if live_probe.take().is_some() || matches!(task, Job::Health) {
                app.schedule_health_refresh();
            }
            app.notice = None;
            if task.needs_sentinel_route()
                && let Some(topology) = app
                    .topology()
                    .filter(|topology| topology.sentinel_service().is_some())
            {
                let cancel = CancellationToken::new();
                let result = wait_for(
                    terminal,
                    &mut events,
                    app,
                    "正在确认 Sentinel 主节点…",
                    false,
                    &cancel,
                    topology.refresh(None, None),
                )
                .await?;
                match result {
                    Outcome::Done(Ok(topology)) => {
                        let primary = topology.nodes[0].clone();
                        if app.apply_refreshed_topology(topology) {
                            app.info("Sentinel 主节点已切换");
                            match &mut task {
                                Job::Page(_) | Job::Stream(_) | Job::Compare | Job::DeleteKey => {
                                    app.change_screen(Screen::Ranking);
                                    app.info("Sentinel 主节点已切换。请重新采样或打开 Key");
                                    continue;
                                }
                                Job::Slowlog(node)
                                | Job::Commands(node)
                                | Job::Latency(node)
                                | Job::Clients(node) => *node = primary,
                                Job::LatencyHistory(_) => task = Job::Latency(primary),
                                Job::SearchMore => task = Job::Search,
                                Job::Open { back, .. } if *back == Screen::Compare => {
                                    *back = Screen::Ranking
                                }
                                _ => {}
                            }
                        }
                    }
                    Outcome::Done(Err(error)) => {
                        app.fail(error);
                        continue;
                    }
                    Outcome::Cancelled => {
                        app.info("操作已取消");
                        continue;
                    }
                    Outcome::Quit => return Ok(()),
                }
            }
            let label = task.label();
            let partial = task.partial();
            let cancel = CancellationToken::new();
            if matches!(task, Job::DeleteKey) {
                terminal.draw(|frame| ui::draw(frame, app, Some(label)))?;
                match app.execute_job(task, cancel).await {
                    Ok(result) => job = app.complete(result),
                    Err(error) => app.fail(error),
                }
                continue;
            }
            let result = wait_for(
                terminal,
                &mut events,
                app,
                label,
                partial,
                &cancel,
                app.execute_job(task, cancel.clone()),
            )
            .await?;
            match result {
                Outcome::Done(Ok(result)) => job = app.complete(result),
                Outcome::Done(Err(error)) => app.fail(error),
                Outcome::Cancelled => app.info("操作已取消"),
                Outcome::Quit => return Ok(()),
            }
            if job.is_some() {
                continue;
            }
        }
        if let Some(capture) = &mut app.auto_capture
            && let Some(result) = capture.finish().await
        {
            match result {
                Ok(path) => app.info(format!(
                    "已自动保存脱敏报告 {}",
                    display_bytes(path.to_string_lossy().as_bytes())
                )),
                Err(error) => app.fail(error.context("自动留证失败")),
            }
        }
        let now = Instant::now();
        if matches!(app.health_refresh, HealthRefresh::Off) {
            live_probe = None;
        } else if matches!(app.health_refresh, HealthRefresh::Waiting(deadline) if deadline <= now)
            && let Some(topology) = app.topology().cloned()
        {
            live_probe = Some(Box::pin(read_live_health(topology)));
            app.health_refresh = HealthRefresh::Probing;
        }
        let area = terminal.draw(|frame| ui::draw(frame, app, None))?.area;
        let redraw = now + Duration::from_secs(1);
        let redraw = if let HealthRefresh::Waiting(deadline) = app.health_refresh {
            redraw.min(deadline)
        } else {
            redraw
        };
        let event = tokio::select! {
            event = events.next() => event,
            (refreshed, rows) = async { live_probe.as_mut().expect("active probe").await }, if live_probe.is_some() => {
                live_probe = None;
                if let Some(topology) = refreshed && app.apply_refreshed_topology(topology) {
                    app.info("Sentinel 主节点已切换");
                }
                app.capture_health(rows, Source::Automatic);
                continue;
            },
            () = sleep_until(redraw), if app.screen.monitors_health() && app.replay.is_none() => continue,
        };
        let Some(event) = event.transpose()? else {
            return Ok(());
        };
        match event {
            Event::Key(key) if migration_tui::opens(app, key) => {
                live_probe = None;
                let outcome = migration_tui::open(terminal, &mut events, app).await?;
                app.schedule_health_refresh();
                if matches!(outcome, Outcome::Quit) {
                    return Ok(());
                }
            }
            Event::Key(key) => match app.key(key, area) {
                Ok(Outcome::Done(next)) => job = next,
                Ok(Outcome::Quit) => return Ok(()),
                Ok(Outcome::Cancelled) => {}
                Err(error) => app.fail(error),
            },
            Event::Paste(text) => app.paste(&text),
            _ => {}
        }
    }
}

async fn wait_for<T>(
    terminal: &mut DefaultTerminal,
    events: &mut EventStream,
    app: &App,
    label: &str,
    partial: bool,
    cancel: &CancellationToken,
    future: impl Future<Output = T>,
) -> Result<Outcome<T>> {
    tokio::pin!(future);
    terminal.draw(|frame| ui::draw(frame, app, Some(label)))?;
    loop {
        tokio::select! {
            result = &mut future => return Ok(Outcome::Done(result)),
            event = events.next() => match event.transpose()? {
                Some(Event::Key(key)) if key.kind != KeyEventKind::Release => match key.code {
                    KeyCode::Esc if partial => cancel.cancel(),
                    KeyCode::Esc => return Ok(Outcome::Cancelled),
                    KeyCode::Char('q') => return Ok(Outcome::Quit),
                    _ if is_interrupt(key) => return Ok(Outcome::Quit),
                    _ => {}
                },
                Some(Event::Resize(_, _)) => { terminal.draw(|frame| ui::draw(frame, app, Some(label)))?; }
                None => return Ok(Outcome::Quit),
                _ => {}
            },
        }
    }
}
