mod key_detail;
mod profiles;
mod redis_scan;
mod ui;

use std::{future::Future, io::IsTerminal};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use crossterm::{
    event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEvent,
        KeyEventKind, KeyModifiers,
    },
    execute,
};
use futures_util::StreamExt;
use ratatui::DefaultTerminal;
use tokio_util::sync::CancellationToken;

use crate::{
    key_detail::{Content, Detail, KeyType, Page, Position},
    profiles::{Login, Profile},
    redis_scan::{
        Baseline, BrowseReport, KeyChange, LocatedKey, Namespace, Report, Topology, display_bytes,
    },
};

#[derive(Parser)]
#[command(
    name = "redis-tui-rust",
    version,
    about = "Read-only Redis browser and big-key sampling"
)]
struct Options {
    /// Redis address. Defaults to redis://127.0.0.1:6379.
    #[arg(long, conflicts_with = "profile")]
    url: Option<String>,
    /// Open a saved named connection.
    #[arg(long)]
    profile: Option<String>,
    /// Show the connection form before connecting.
    #[arg(long, conflicts_with = "askpass")]
    connection_form: bool,
    /// Redis ACL username.
    #[arg(long)]
    user: Option<String>,
    /// Prompt for the Redis password without echoing it.
    #[arg(long)]
    askpass: bool,
    /// PEM CA file for rediss:// connections. Defaults to system trust.
    #[arg(long)]
    ca_cert: Option<String>,
    /// Certificate name for TLS when it differs from the endpoint host.
    #[arg(long)]
    tls_name: Option<String>,
    /// Literal key prefix. An empty prefix matches all keys.
    #[arg(long, default_value = "")]
    prefix: String,
    /// Number of ranked keys to show.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u16).range(1..=50))]
    top: u16,
    /// Maximum distinct matching keys sampled per node.
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u16).range(1..=500))]
    samples_per_node: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Login,
    Profiles,
    Ranking,
    Scope,
    Namespaces,
    Compare,
    Keys,
    Detail,
}

enum Edit {
    Prefix,
    ExactKey,
    Database,
    Hash,
    Save,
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
            Edit::Database => "切换 DB",
            Edit::Hash => "筛选 Hash 字段",
            Edit::Save => "保存连接名称",
            Edit::Replace(_) => "同名配置已存在，输入 YES 覆盖",
        }
    }
}

struct Connection {
    topology: Topology,
    login: Login,
    profile: Option<String>,
}

#[derive(Default)]
struct ConnectForm {
    login: Login,
    field: usize,
    profile: Option<String>,
}

impl ConnectForm {
    const FIELDS: usize = 5;

    fn edit(&mut self, input: Input<'_>) {
        let value = match self.field {
            0 => &mut self.login.url,
            1 => &mut self.login.user,
            2 => &mut self.login.password,
            3 => &mut self.login.ca,
            _ => &mut self.login.verify_name,
        };
        apply_input(value, input);
        if self.field != 2 {
            self.profile = None;
        }
        if self.field < 2 {
            self.login.password.clear();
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
}

enum PageMove {
    Next(Position),
    Prev,
    Filter(String),
}

enum Job {
    Connect,
    Database(u32),
    Sample,
    Compare,
    Search,
    Open { key: LocatedKey, back: Screen },
    Page(PageMove),
}

impl Job {
    fn label(&self) -> &'static str {
        match self {
            Self::Connect => "正在连接 Redis…",
            Self::Database(_) => "正在验证新 DB…",
            Self::Sample => "正在采样所选节点…",
            Self::Compare => "正在复测基线中的 Key…",
            Self::Search => "正在查找匹配的 Key…",
            Self::Open { .. } | Self::Page(_) => "正在读取 Key 详情…",
        }
    }

    fn partial(&self) -> bool {
        matches!(self, Self::Sample | Self::Search | Self::Compare)
    }
}

enum Completion {
    Connected(Topology),
    Database(Topology),
    Sample(Report),
    Compare(Vec<KeyChange>),
    Search(BrowseReport),
    Detail {
        detail: Detail,
        page: Result<Page>,
        back: Screen,
    },
    Page {
        movement: PageMove,
        page: Page,
    },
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

struct App {
    connection: Option<Connection>,
    form: ConnectForm,
    profiles: Vec<Profile>,
    profile_index: usize,
    screen: Screen,
    return_to: Screen,
    prompt: Option<Prompt>,
    notice: Option<Notice>,
    selected_node: Option<usize>,
    prefix: String,
    top: usize,
    limit: usize,
    report: Option<Report>,
    namespace_path: Vec<String>,
    baseline: Option<Baseline>,
    comparison: Option<Vec<KeyChange>>,
    browse: Option<BrowseReport>,
    detail: Option<DetailView>,
    key_type: Option<usize>,
    offset: usize,
    key_index: usize,
}

impl App {
    fn new(options: Options) -> (Self, bool) {
        let mut form = ConnectForm {
            login: Login {
                url: options
                    .url
                    .unwrap_or_else(|| "redis://127.0.0.1:6379".into()),
                ..Login::default()
            },
            ..ConnectForm::default()
        };
        let profile_error = options
            .profile
            .and_then(|name| match profiles::by_name(&name) {
                Ok(profile) => {
                    form.login = profile.login();
                    form.field = 2;
                    form.profile = Some(name);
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
        let connect_now = !options.connection_form && profile_error.is_none();
        let mut app = Self {
            connection: None,
            form,
            profiles: Vec::new(),
            profile_index: 0,
            screen: Screen::Login,
            return_to: Screen::Ranking,
            prompt: None,
            notice: None,
            selected_node: None,
            prefix: options.prefix,
            top: usize::from(options.top),
            limit: usize::from(options.samples_per_node),
            report: None,
            namespace_path: Vec::new(),
            baseline: None,
            comparison: None,
            browse: None,
            detail: None,
            key_type: None,
            offset: 0,
            key_index: 0,
        };
        if let Some(error) = profile_error {
            app.fail(error);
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
        self.screen = screen;
        self.offset = 0;
        self.notice = None;
        if screen != Screen::Detail {
            self.detail = None;
        }
    }

    fn clear_results(&mut self) {
        self.report = None;
        self.browse = None;
        self.detail = None;
        self.key_index = 0;
        self.offset = 0;
    }

    fn clear_session_results(&mut self) {
        self.clear_results();
        self.namespace_path.clear();
        self.baseline = None;
        self.comparison = None;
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
        if self.connection.is_some() && !matches!(self.screen, Screen::Login | Screen::Profiles) {
            self.return_to = if self.screen == Screen::Detail {
                Screen::Keys
            } else {
                self.screen
            };
        }
        self.change_screen(Screen::Profiles);
        self.profile_index = 0;
        match profiles::list() {
            Ok(entries) => self.profiles = entries,
            Err(error) => {
                self.profiles.clear();
                self.fail(error);
            }
        }
    }

    fn cancel_connection_screen(&mut self) -> bool {
        if self.connection.is_some() {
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
                    if self.screen == Screen::Namespaces {
                        return Ok(Some(Job::Sample));
                    }
                    self.change_screen(Screen::Ranking);
                }
            }
            Edit::ExactKey => {
                let key = text.into_bytes();
                let Some(topology) = self.topology() else {
                    return Ok(None);
                };
                let node = topology.owner(&key)?.clone();
                return Ok(Some(Job::Open {
                    key: LocatedKey { key, node },
                    back: self.screen,
                }));
            }
            Edit::Database => {
                let db = text.trim().parse().context("请输入有效的非负 DB 编号")?;
                return Ok(Some(Job::Database(db)));
            }
            Edit::Hash => return Ok(Some(Job::Page(PageMove::Filter(text)))),
            Edit::Save => self.save_profile(text.trim(), false)?,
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
            if self.screen == Screen::Profiles {
                self.open_profiles();
            }
            self.info(format!("已保存连接 {}", display_bytes(name.as_bytes())));
        } else {
            self.begin_edit(Edit::Replace(name.to_owned()), String::new());
        }
        Ok(())
    }

    fn key(&mut self, key: KeyEvent) -> Result<Outcome<Option<Job>>> {
        use KeyCode as K;
        if key.kind == KeyEventKind::Release {
            return Ok(Outcome::Done(None));
        }
        if is_interrupt(key) {
            return Ok(Outcome::Quit);
        }
        if let Some(prompt) = &mut self.prompt {
            return Ok(match key.code {
                K::Esc => {
                    self.prompt = None;
                    Outcome::Done(None)
                }
                K::Enter => Outcome::Done(self.submit()?),
                _ => {
                    if let Some(input) = edit_input(key) {
                        apply_input(&mut prompt.text, input);
                    }
                    Outcome::Done(None)
                }
            });
        }

        match self.screen {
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
                K::Up | K::BackTab => {
                    self.form.field =
                        (self.form.field + ConnectForm::FIELDS - 1) % ConnectForm::FIELDS
                }
                K::Down | K::Tab => self.form.field = (self.form.field + 1) % ConnectForm::FIELDS,
                K::Enter => return Ok(Outcome::Done(Some(Job::Connect))),
                _ => {
                    if let Some(input) = edit_input(key) {
                        self.notice = None;
                        self.form.edit(input);
                    }
                }
            },
            Screen::Profiles => match key.code {
                K::Esc => {
                    self.cancel_connection_screen();
                }
                K::Char('q') => return Ok(Outcome::Quit),
                K::Char('c') | K::Char('n') => {
                    self.form = ConnectForm {
                        login: Login {
                            url: "redis://127.0.0.1:6379".into(),
                            ..Login::default()
                        },
                        ..ConnectForm::default()
                    };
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
                        self.form = ConnectForm {
                            login: profile.login(),
                            field: 2,
                            profile: Some(profile.name.clone()),
                        };
                        self.change_screen(Screen::Login);
                    }
                }
                _ => {}
            },
            _ => return self.connected_key(key),
        };
        Ok(Outcome::Done(None))
    }

    fn connected_key(&mut self, key: KeyEvent) -> Result<Outcome<Option<Job>>> {
        use KeyCode as K;
        match key.code {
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
            K::Char('m') => self.change_screen(Screen::Namespaces),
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
                    if self.screen == Screen::Namespaces {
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
                    .and_then(|report| report.keys.get(self.key_index))
                {
                    return Ok(Outcome::Done(Some(Job::Open {
                        key: LocatedKey {
                            key: key.key.clone(),
                            node: key.node.clone(),
                        },
                        back: Screen::Keys,
                    })));
                }
            }
            K::Char('r') if self.screen == Screen::Keys => {
                return Ok(Outcome::Done(Some(Job::Search)));
            }
            K::Char('r') if self.screen == Screen::Compare => {
                return Ok(Outcome::Done(Some(Job::Compare)));
            }
            K::Char('r') if self.screen == Screen::Namespaces => {
                return Ok(Outcome::Done(Some(Job::Sample)));
            }
            K::Char('r') if self.screen == Screen::Detail => {
                if let Some(view) = &self.detail {
                    let key = &view.detail.key;
                    return Ok(Outcome::Done(Some(Job::Open {
                        key: LocatedKey {
                            key: key.key.clone(),
                            node: key.node.clone(),
                        },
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
                    let node = self
                        .topology()
                        .context("请先连接 Redis")?
                        .owner(&change.key)?
                        .clone();
                    let key = LocatedKey {
                        key: change.key.clone(),
                        node,
                    };
                    return Ok(Outcome::Done(Some(Job::Open {
                        key,
                        back: Screen::Compare,
                    })));
                }
                return Ok(Outcome::Done(Some(Job::Compare)));
            }
            K::Esc if matches!(self.screen, Screen::Compare | Screen::Namespaces) => {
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
            K::Up => self.offset = self.offset.saturating_sub(1),
            K::Down => self.offset = (self.offset + 1).min(self.scroll_count().saturating_sub(1)),
            _ => {}
        };
        Ok(Outcome::Done(None))
    }

    fn paste(&mut self, text: &str) {
        if let Some(prompt) = &mut self.prompt {
            apply_input(&mut prompt.text, Input::Paste(text));
        } else if self.screen == Screen::Login {
            self.notice = None;
            self.form.edit(Input::Paste(text));
        }
    }

    fn key_count(&self) -> usize {
        self.browse.as_ref().map_or(0, |report| report.keys.len())
    }

    fn scroll_count(&self) -> usize {
        match self.screen {
            Screen::Detail => self
                .detail
                .as_ref()
                .map_or(0, |view| match &view.page.content {
                    Content::Text { text, .. } => text
                        .lines()
                        .map(|line| line.chars().count().div_ceil(35).max(1))
                        .sum(),
                    Content::Rows(rows) => rows.len(),
                    Content::Metadata => 0,
                }),
            Screen::Scope => self.report.as_ref().map_or(0, |report| report.scope.len()),
            Screen::Namespaces => self
                .report
                .as_ref()
                .map_or(0, |report| report.namespaces.len()),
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
            Job::Database(db) => {
                let topology = self.topology().context("请先连接 Redis")?;
                Completion::Database(topology.change_db(db).await?)
            }
            Job::Sample => Completion::Sample(
                redis_scan::sample(nodes()?, self.prefix.clone(), self.top, self.limit, cancel)
                    .await,
            ),
            Job::Compare => {
                let baseline = self.baseline.as_ref().context("请先固定大 Key 采样基线")?;
                Completion::Compare(redis_scan::compare(baseline, cancel).await)
            }
            Job::Search => Completion::Search(
                redis_scan::browse(
                    nodes()?,
                    self.prefix.clone(),
                    self.key_type.map(|index| KeyType::ALL[index].name()),
                    cancel,
                )
                .await,
            ),
            Job::Open { key, back } => {
                let detail = Detail::open(key).await?;
                let filter = if self.screen == Screen::Detail {
                    self.detail.as_ref().map_or("", |view| view.filter.as_str())
                } else {
                    ""
                };
                let page = detail.page(&Position::First, filter).await;
                Completion::Detail { detail, page, back }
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
        })
    }

    fn complete(&mut self, result: Completion) {
        match result {
            Completion::Connected(topology) => {
                self.form.login.password.clear();
                self.connection = Some(Connection {
                    topology,
                    login: self.form.login.clone(),
                    profile: self.form.profile.clone(),
                });
                self.selected_node = None;
                self.clear_session_results();
                self.change_screen(Screen::Ranking);
            }
            Completion::Database(topology) => {
                let db = topology.db();
                if let Some(connection) = &mut self.connection {
                    connection.topology = topology;
                }
                let screen = if matches!(self.screen, Screen::Keys | Screen::Detail) {
                    Screen::Keys
                } else {
                    Screen::Ranking
                };
                self.clear_session_results();
                self.change_screen(screen);
                self.info(format!("已切换到 DB {db}。按 r 刷新"));
            }
            Completion::Sample(report) => {
                self.report = Some(report);
                self.offset = 0;
            }
            Completion::Compare(changes) => {
                self.comparison = Some(changes);
                self.offset = 0;
            }
            Completion::Search(report) => {
                self.browse = Some(report);
                self.key_index = self.key_index.min(self.key_count().saturating_sub(1));
            }
            Completion::Detail { detail, page, back } => {
                let filter = self
                    .detail
                    .as_ref()
                    .map_or_else(String::new, |view| view.filter.clone());
                self.change_screen(Screen::Detail);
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
        }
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

fn is_interrupt(key: KeyEvent) -> bool {
    key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let options = Options::parse();
    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "请在交互式终端中运行"
    );
    let askpass = options.askpass;
    let (mut app, connect_now) = App::new(options);
    if askpass && connect_now {
        app.form.login.password = rpassword::prompt_password("Redis 密码：")?;
    }
    let mut terminal = ratatui::try_init().context("无法初始化终端")?;
    let result = match execute!(std::io::stdout(), EnableBracketedPaste) {
        Ok(()) => run(&mut terminal, &mut app, connect_now.then_some(Job::Connect)).await,
        Err(error) => Err(error).context("无法启用终端输入"),
    };
    let paste = execute!(std::io::stdout(), DisableBracketedPaste);
    let restored = ratatui::try_restore().context("无法恢复终端");
    result.and(paste.context("无法恢复终端输入")).and(restored)
}

async fn run(terminal: &mut DefaultTerminal, app: &mut App, mut job: Option<Job>) -> Result<()> {
    let mut events = EventStream::new();
    loop {
        if let Some(task) = job.take() {
            app.notice = None;
            let label = task.label();
            let partial = task.partial();
            let cancel = CancellationToken::new();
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
                Outcome::Done(Ok(result)) => app.complete(result),
                Outcome::Done(Err(error)) => app.fail(error),
                Outcome::Cancelled => app.info("操作已取消"),
                Outcome::Quit => return Ok(()),
            }
        }
        terminal.draw(|frame| ui::draw(frame, app, None))?;
        let Some(event) = events.next().await.transpose()? else {
            return Ok(());
        };
        match event {
            Event::Key(key) => match app.key(key) {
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
