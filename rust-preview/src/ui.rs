use std::collections::HashMap;

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Cell, Padding, Paragraph, Row, Table, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    App, AuditView, ConnectForm, DetailView, HealthRefresh, KeyType, LinkedExport, Screen,
    StreamInspection, StreamPane,
    client_pressure::{Pane as ClientPane, View as ClientView},
    connection_check::NodeStatus,
    diagnostics::{CommandSort, DatabaseStats, HealthRow, Role, WriteStatus},
    health_history::{ROUND_LIMIT, Round, Status as HistoryStatus},
    key_detail::Content,
    key_expectations::CheckStatus,
    redis_scan::{
        BROWSE_KEY_LIMIT, Expiration, ExpirationGroup, Namespace, RankedKey, Remeasured, Report,
        SCAN_ROUNDS, SCAN_SECONDS, ScanStatus, display_bytes,
    },
    stream_diagnostics::{GROUP_LIMIT, Groups},
    text_preview::TextPreview,
};

fn screen_areas(area: Rect, screen: Screen) -> [Rect; 3] {
    let header_height = match screen {
        Screen::Login | Screen::Profiles | Screen::ConnectionCheck => 2,
        Screen::KeyAudit | Screen::KeyAuditDetail | Screen::KeyAuditPeer => 5,
        _ => 4,
    };
    let footer_height = if area.width < 70 { 5 } else { 3 };
    Layout::vertical([
        Constraint::Length(header_height),
        Constraint::Min(3),
        Constraint::Length(footer_height),
    ])
    .areas(area)
}

fn detail_areas(area: Rect) -> [Rect; 2] {
    Layout::vertical([Constraint::Length(5), Constraint::Min(3)]).areas(area)
}

pub fn detail_preview_area(area: Rect) -> Rect {
    panel("").inner(detail_areas(screen_areas(area, Screen::Detail)[1])[1])
}

pub fn report_comparison_area(area: Rect) -> Rect {
    panel("").inner(screen_areas(area, Screen::ReportComparison)[1])
}

pub fn draw(frame: &mut Frame, app: &App, busy: Option<&str>) {
    let [summary, body, footer] = screen_areas(frame.area(), app.screen);
    header(frame, summary, app, busy.is_none());
    if let Some(form) = &app.linked_export {
        linked_export(frame, body, form);
        controls(frame, footer, app, busy);
        return;
    }
    match app.screen {
        Screen::Login => login(frame, body, &app.form, false),
        Screen::ConnectionCheck => connection_check(frame, body, app),
        Screen::Profiles => profiles(frame, body, app),
        Screen::Ranking => ranking(frame, body, app),
        Screen::Scope => scope(frame, body, app),
        Screen::Topology => topology_view(frame, body, app),
        Screen::Health => health_view(frame, body, app),
        Screen::HealthHistory => health_history_view(frame, body, app),
        Screen::HealthHistoryNodes => history_nodes_view(frame, body, app),
        Screen::KeyAudit | Screen::KeyAuditDetail => {
            if let Some(view) = &app.audit {
                audit_view(
                    frame,
                    body,
                    view,
                    app.offset,
                    app.screen == Screen::KeyAuditDetail,
                );
            }
        }
        Screen::KeyAuditPeer => {
            if let Some(peer) = &app.audit_connection {
                login(frame, body, &peer.form, true);
            }
        }
        Screen::ReportComparison => {
            if let Some(view) = &app.report_comparison {
                text_preview(frame, body, "对比结果", &view.preview);
            }
        }
        Screen::Keyspace => keyspace_view(frame, body, app),
        Screen::Durability => durability_view(frame, body, app),
        Screen::Slowlog => slowlog_view(frame, body, app),
        Screen::Commands => command_view(frame, body, app),
        Screen::ClientPressure => client_pressure_view(frame, body, app),
        Screen::Latency | Screen::LatencyHistory => latency_view(frame, body, app),
        Screen::Namespaces => namespaces(frame, body, app),
        Screen::Expiration => expiration_view(frame, body, app),
        Screen::ExpirationKeys => expiration_keys(frame, body, app),
        Screen::Compare => comparison(frame, body, app),
        Screen::Keys => keys(frame, body, app),
        Screen::Detail => {
            if let Some(view) = &app.detail {
                detail(frame, body, view, app.offset);
            }
        }
    }
    controls(frame, footer, app, busy);
}

fn panel(title: &str) -> Block<'_> {
    // Keep the same inner rectangle as a framed panel without depending on
    // box-drawing glyphs, which vary in width in classic Windows consoles.
    Block::default()
        .title(Line::from(format!(" {title} ")).light_cyan().bold())
        .padding(Padding::new(1, 1, 0, 1))
}

fn header(frame: &mut Frame, area: Rect, app: &App, idle: bool) {
    let mut lines = Vec::new();
    if let Some(view) = &app.report_comparison {
        lines.push(Line::from(vec![
            "离线报告对比  ".cyan().bold(),
            if view.incomplete {
                "存在对比限制".yellow()
            } else {
                "报告范围匹配".green()
            },
        ]));
    } else if let Some(session) = &app.replay {
        let scope = &session.scope;
        lines.push(Line::from(vec![
            "离线回放  ".cyan().bold(),
            Span::raw(format!("{}  ·  DB {}", scope.mode.label(), scope.db)),
        ]));
        if let Some(record) = &scope.automatic_capture {
            let kinds = record
                .triggers
                .iter()
                .map(|(kind, count)| format!("{} {count}", kind.label()))
                .collect::<Vec<_>>()
                .join(" · ");
            lines.push(
                Line::raw(format!("自动留证 · 第 {} 轮 · {kinds}", record.sequence)).yellow(),
            );
        }
    } else if let Some(view) = &app.audit {
        let result = &view.result;
        let mode = if view.peer.is_some() {
            "跨环境 Key 验收"
        } else {
            "Key 发布验收"
        };
        lines.push(Line::from(vec![
            format!("{mode}  ").cyan().bold(),
            Span::raw(format!("{} · DB {}  ·  ", result.mode, result.db)),
            result.overall().map_or("—".into(), audit_status),
        ]));
        let count = |status| result.check_counts.get(&status).copied().unwrap_or(0);
        lines.push(Line::from(vec![
            format!("通过 {}  ", count(CheckStatus::Passed)).green(),
            format!("不符合 {}  ", count(CheckStatus::Failed)).light_red(),
            format!("无法确认 {}", count(CheckStatus::Indeterminate)).yellow(),
        ]));
        if let Some(peer) = &view.peer {
            let differences = result
                .rows
                .iter()
                .zip(&peer.result.rows)
                .filter(|(left, right)| left.differs_from(right))
                .count();
            lines.push(Line::from(vec![
                format!("对照 {} · DB {}  ·  ", peer.result.mode, peer.result.db).into(),
                peer.result.overall().map_or("—".into(), audit_status),
                format!("  ·  规则结果不同 {differences}").yellow(),
            ]));
        }
        if let Some(name) = view.path.file_name() {
            let name = display_bytes(name.to_string_lossy().as_bytes());
            let width = usize::from(area.width.saturating_sub(9));
            lines.push(Line::raw(format!("规则  {}", prompt_tail(name, width))));
        }
        if result.primary_confirmed == Some(false)
            || view
                .peer
                .as_ref()
                .is_some_and(|peer| peer.result.primary_confirmed == Some(false))
        {
            lines.push(Line::from("Sentinel 主节点未确认").yellow());
        }
    } else if let Some(connection) = &app.connection {
        let topology = &connection.topology;
        let mode = if topology.clustered {
            "集群"
        } else if topology.sentinel_service().is_some() {
            "Sentinel"
        } else {
            "单机"
        };
        let selected = match app.selected_node {
            _ if matches!(
                app.screen,
                Screen::Health
                    | Screen::HealthHistory
                    | Screen::HealthHistoryNodes
                    | Screen::Keyspace
                    | Screen::Durability
                    | Screen::Slowlog
                    | Screen::Commands
                    | Screen::ClientPressure
                    | Screen::Latency
                    | Screen::LatencyHistory
            ) =>
            {
                "运行诊断".into()
            }
            _ if app.screen == Screen::Compare => "基线节点".into(),
            Some(index) => display_bytes(topology.nodes[index].label.as_bytes()),
            None if topology.nodes.len() == 1 => display_bytes(topology.nodes[0].label.as_bytes()),
            None => format!("全部 {} 个主节点", topology.nodes.len()),
        };
        let mut connection_line = vec![
            format!("{mode}  ").white().bold(),
            format!("DB {}   ", topology.db()).light_cyan(),
            Span::raw(selected),
        ];
        if let Some(profile) = &connection.profile {
            connection_line.push(Span::raw(format!(
                "  ·  {}",
                display_bytes(profile.as_bytes())
            )));
        }
        if let Some(service) = topology.sentinel_service() {
            connection_line.push(Span::raw(format!(
                "  ·  {}",
                display_bytes(service.as_bytes())
            )));
        }
        if topology.uses_address_map() {
            if topology.unmapped().is_empty() {
                connection_line.push("  ·  地址映射".cyan());
            } else {
                connection_line
                    .push(format!("  ·  未映射 {} 节点", topology.unmapped().len()).yellow());
            }
        }
        if topology.uses_ssh() {
            connection_line.push("  ·  SSH".cyan());
        }
        if topology.uses_client_certificate() {
            connection_line.push("  ·  mTLS".cyan());
        }
        lines.push(Line::from(connection_line));
        if matches!(
            app.screen,
            Screen::Ranking
                | Screen::Scope
                | Screen::Namespaces
                | Screen::Compare
                | Screen::Keys
                | Screen::Expiration
                | Screen::ExpirationKeys
        ) {
            let filter = if app.screen == Screen::Compare {
                app.baseline
                    .as_ref()
                    .map_or("", |baseline| baseline.prefix.as_str())
            } else {
                &app.prefix
            };
            let prefix = if filter.is_empty() {
                "全部 Key".into()
            } else {
                display_bytes(filter.as_bytes())
            };
            lines.push(Line::from(vec!["前缀  ".cyan(), Span::raw(prefix)]));
        }
        match app.screen {
            Screen::Ranking | Screen::Scope => lines.push(Line::raw(format!(
                "Top {}  ·  每节点最多 {} 个匹配 Key / {SCAN_ROUNDS} 轮  ·  总计 {SCAN_SECONDS} 秒",
                app.top, app.limit
            ))),
            Screen::Keys => lines.push(Line::raw(format!(
                "类型 {}  ·  每批 {BROWSE_KEY_LIMIT} 个 Key / {SCAN_SECONDS} 秒",
                app.key_type
                    .map_or("全部", |index| KeyType::ALL[index].name())
            ))),
            Screen::Namespaces => {
                if let Some(report) = &app.report {
                    let sampled: usize = report.scope.iter().map(|node| node.sampled).sum();
                    let measured: usize = report.scope.iter().map(|node| node.measured).sum();
                    lines.push(Line::raw(format!(
                        "已测量 {measured} / 已采样 {sampled}  ·  按下一段冒号分组"
                    )));
                }
            }
            Screen::Compare => {
                if let Some(baseline) = &app.baseline {
                    lines.push(Line::raw(format!(
                        "基线 {} 个 Key  ·  采样于 {} 秒前  ·  复测使用同一批 Key",
                        baseline.len(),
                        baseline.sampled_at.elapsed().as_secs()
                    )));
                }
            }
            _ => {}
        }
    } else {
        lines.push(Line::from("当前未连接 Redis"));
    }
    if let Some(capture) = &app.auto_capture {
        let saving = if capture.writing() {
            "  ·  保存中"
        } else {
            ""
        };
        lines.push(Line::raw(format!("自动留证 · 已保存 {} 份{saving}", capture.saved)).cyan());
    }
    let migration = idle && crate::migration_tui::available(app);
    let [bar, summary] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    let action = if migration { " F10 迁移 " } else { "" };
    title_bar(frame, bar, lines.remove(0), action);
    frame.render_widget(
        Paragraph::new(lines).block(Block::default().padding(Padding::horizontal(1))),
        summary,
    );
}

pub(super) fn title_bar(frame: &mut Frame, bar: Rect, title: Line<'_>, action: &str) {
    let brand = " REDIS TUI ";
    // Reserve the action before laying out long addresses and profile names.
    let [name, status, shortcut] = Layout::horizontal([
        Constraint::Length(brand.width() as u16),
        Constraint::Min(0),
        Constraint::Length(action.width() as u16),
    ])
    .areas(bar);
    frame.render_widget(Paragraph::new(brand).black().on_cyan().bold(), name);
    frame.render_widget(
        Paragraph::new(title)
            .block(Block::default().padding(Padding::horizontal(2)))
            .white()
            .on_blue(),
        status,
    );
    frame.render_widget(Paragraph::new(action).black().on_cyan().bold(), shortcut);
}

fn linked_export(frame: &mut Frame, area: Rect, form: &LinkedExport) {
    let mut lines: Vec<_> = LinkedExport::LABELS
        .into_iter()
        .zip(&form.fields)
        .enumerate()
        .map(|(index, (label, value))| {
            let selected = form.field == index;
            let marker = if selected { " > " } else { "   " };
            let label = format!("{marker}{label}  ");
            let width = usize::from(area.width).saturating_sub(3 + label.width());
            let value = prompt_tail(display_bytes(value.as_bytes()), width);
            if selected {
                Line::from(vec![label.bold(), Span::raw(value), "_".yellow()])
                    .white()
                    .on_blue()
            } else {
                Line::from(vec![label.gray(), Span::raw(value)])
            }
        })
        .collect();
    lines.extend([
        Line::raw(""),
        Line::raw("   同一部署的两份报告复用系列和密钥。对外分享 JSON，密钥留在本地。").dark_gray(),
    ]);
    let visible = usize::from(area.height.saturating_sub(2));
    let offset = form.field.saturating_sub(visible.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((offset as u16, 0))
            .block(panel("导出关联报告")),
        area,
    );
}

fn login(frame: &mut Frame, area: Rect, form: &ConnectForm, audit_peer: bool) {
    let caption = if audit_peer {
        "对照 Redis"
    } else {
        "连接 Redis"
    };
    let masked = if form.login.password.is_empty() {
        "留空可连接无密码实例"
    } else {
        "********"
    };
    let ca = if form.login.ca.is_empty() {
        "TLS 使用系统信任"
    } else {
        &form.login.ca
    };
    let sentinel_password = if form.login.sentinel_password.is_empty() {
        ""
    } else {
        "********"
    };
    let fields = [
        ("地址", display_url(&form.login.url)),
        ("ACL 用户", display_bytes(form.login.user.as_bytes())),
        ("密码", masked.into()),
        ("CA PEM", display_bytes(ca.as_bytes())),
        (
            "TLS 验证名",
            display_bytes(form.login.verify_name.as_bytes()),
        ),
        (
            "集群映射文件",
            display_bytes(form.login.cluster_map.as_bytes()),
        ),
        (
            "Sentinel 配置文件",
            display_bytes(form.login.sentinel_config.as_bytes()),
        ),
        ("Sentinel 密码", sentinel_password.into()),
        ("SSH Host", display_bytes(form.login.ssh_host.as_bytes())),
        (
            "SSH 配置文件",
            display_bytes(form.login.ssh_config.as_bytes()),
        ),
        (
            "客户端证书 PEM",
            display_bytes(form.login.client_cert.as_bytes()),
        ),
        (
            "客户端私钥 PEM",
            display_bytes(form.login.client_key.as_bytes()),
        ),
    ];
    let split = area.width >= 104 && area.height >= 16;
    let [form_area, guide] = Layout::horizontal([
        Constraint::Min(0),
        Constraint::Length(if split { 36 } else { 0 }),
    ])
    .areas(area);
    let columns = fields
        .iter()
        .map(|(label, _)| label.width())
        .max()
        .unwrap_or(0);
    let value_width = usize::from(form_area.width).saturating_sub(columns + 7);
    let visible = usize::from(form_area.height.saturating_sub(2));
    let grouped = visible >= fields.len() + 4;
    let mut rows = Vec::new();
    let mut focus = 0;
    for (index, (label, value)) in fields.into_iter().enumerate() {
        if grouped && matches!(index, 3 | 8) {
            rows.push(Line::default());
            let section = if index == 3 {
                "集群与安全选项"
            } else {
                "SSH 与客户端证书"
            };
            rows.push(Line::from(section).light_cyan().bold());
        }
        let active = index == form.field;
        let marker = if active { "> " } else { "  " };
        let padding = " ".repeat(columns - label.width() + 2);
        let label = format!("{marker}{label}{padding}");
        let value = prompt_tail(value, value_width);
        rows.push(if active {
            focus = rows.len();
            Line::from(vec![label.bold(), Span::raw(value), "_".yellow().bold()])
                .white()
                .on_blue()
        } else {
            Line::from(vec![label.gray(), Span::raw(value)])
        });
    }
    let title = form.profile.as_ref().map_or_else(
        || caption.to_owned(),
        |name| format!("{caption}   {}", display_bytes(name.as_bytes())),
    );
    let hint = match form.field {
        0 => "redis://主机:端口/DB   TLS 使用 rediss://",
        1 => "默认用户可留空，密码在下方单独输入。",
        2 => "密码仅用于当前连接，不写入命名连接。",
        3 => "使用自签名证书时，填入 CA 证书文件路径。",
        4 => "证书中的主机名与连接地址不同，可单独指定。",
        5 => "将集群公布的节点地址映射到本机可访问的地址。",
        6 => "Sentinel 提供主节点地址，Redis 地址决定 TLS 和 DB。",
        7 => "只用于登录 Sentinel，与 Redis 密码分开。",
        8 => "填入 SSH 配置中的主机别名。",
        9 => "可选，指定 OpenSSH 配置文件路径。",
        _ => "双向 TLS 需要同时填入客户端证书和配套的私钥路径。",
    };
    if split {
        let mut tips = vec![Line::from("当前字段").light_cyan().bold()];
        if form.field == 0 {
            tips.extend([
                Line::raw("redis://主机:端口/DB"),
                Line::raw("TLS 使用 rediss://"),
            ]);
        } else {
            tips.push(Line::raw(hint));
        }
        if !audit_peer {
            tips.extend([
                Line::default(),
                Line::from("连接前").light_cyan().bold(),
                Line::raw("F4 测试连接和节点路由"),
                Line::default(),
                Line::from("连接后").light_cyan().bold(),
                Line::raw("S 保存命名连接"),
                Line::raw("b 浏览 Key    h 节点状态"),
            ]);
        }
        frame.render_widget(
            Paragraph::new(tips)
                .wrap(Wrap { trim: true })
                .block(Block::default().padding(Padding::horizontal(2))),
            guide,
        );
    } else if visible > rows.len() {
        if visible > rows.len() + 1 {
            rows.push(Line::default());
        }
        rows.push(Line::from(hint).gray());
    }
    let offset = focus.saturating_sub(visible.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(rows)
            .scroll((offset as u16, 0))
            .block(panel(&title)),
        form_area,
    );
}

fn connection_check(frame: &mut Frame, area: Rect, app: &App) {
    let Some(check) = &app.connection_check else {
        return;
    };
    let result = match &check.result {
        Ok(result) => result,
        Err(failure) => {
            let lines = vec![
                Line::from(format!("{} · {}", failure.stage, failure.reason.label()))
                    .red()
                    .bold(),
                Line::raw(failure.reason.hint(failure.stage)),
                Line::raw(format!("耗时 {} ms", check.elapsed_ms)).gray(),
            ];
            frame.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: true })
                    .block(panel("连接检查")),
                area,
            );
            return;
        }
    };
    let [summary, nodes] =
        Layout::vertical([Constraint::Length(5), Constraint::Min(3)]).areas(area);
    let responded = result
        .nodes
        .iter()
        .filter(|row| row.status.responded())
        .count();
    let total = result.nodes.len() + result.omitted_nodes;
    let text = if result.complete() {
        "连接检查通过"
    } else {
        "连接检查有缺口"
    };
    let color = if result.complete() {
        Color::Green
    } else {
        Color::Yellow
    };
    let mode = match result.mode {
        "standalone" => "单机",
        "cluster" => "集群",
        _ => "Sentinel",
    };
    let mut lines = vec![
        Line::from(vec![
            text.fg(color).bold(),
            Span::raw(format!("  ·  {mode}  ·  DB {}", result.db)),
        ]),
        Line::raw(format!(
            "{responded}/{total} 节点已响应  ·  {} ms",
            check.elapsed_ms
        )),
    ];
    if let Some(slots) = result.covered_slots {
        lines.push(Line::raw(format!(
            "槽位 {slots}/16384  ·  {} 个地址无映射",
            result.unmapped_endpoints
        )));
    }
    frame.render_widget(Paragraph::new(lines).block(panel("当前表单")), summary);
    let rows = result
        .nodes
        .iter()
        .enumerate()
        .skip(selected_start(nodes, app.offset))
        .map(|(index, node)| {
            let address = display_bytes(node.address.as_bytes());
            let target = if node.target == node.address {
                "—".into()
            } else {
                display_bytes(node.target.as_bytes())
            };
            let color = match node.status {
                NodeStatus::Ready => Color::Green,
                NodeStatus::PingDenied | NodeStatus::NotChecked => Color::Yellow,
                NodeStatus::Failed(_) => Color::LightRed,
            };
            selected_row(
                Row::new([
                    Cell::from(address),
                    Cell::from(target),
                    Cell::from(node.status.label()).fg(color),
                    Cell::from(
                        node.elapsed_ms
                            .map_or_else(|| "—".into(), |ms| ms.to_string()),
                    ),
                ]),
                index == app.offset,
            )
        });
    render_table(
        frame,
        nodes,
        "连接检查",
        ["节点地址", "映射地址", "结果", "ms"],
        [
            Constraint::Percentage(26),
            Constraint::Percentage(26),
            Constraint::Min(8),
            Constraint::Length(6),
        ],
        rows,
    );
}

fn display_url(address: &str) -> String {
    if let Some((scheme, rest)) = address.split_once("://")
        && let Some((auth, host)) = rest.rsplit_once('@')
        && let Some((user, _)) = auth.split_once(':')
    {
        return display_bytes(format!("{scheme}://{user}:********@{host}").as_bytes());
    }
    display_bytes(address.as_bytes())
}

fn profiles(frame: &mut Frame, area: Rect, app: &App) {
    let title = if app.profile_filter.is_empty() {
        format!("命名连接   共 {} 个", app.profiles.len())
    } else {
        format!(
            "命名连接 · 查找 {}",
            display_bytes(app.profile_filter.as_bytes())
        )
    };
    if app.profiles.is_empty() {
        let empty = if app.profile_filter.is_empty() {
            "还没有保存的连接。按 n 新建连接"
        } else {
            "没有匹配的连接。按 / 修改或清除查找"
        };
        message(frame, area, &title, empty);
        return;
    }
    let visible = area.height.saturating_sub(3) as usize;
    let start = app.profile_index.saturating_sub(visible.saturating_sub(1));
    let rows = app
        .profiles
        .iter()
        .enumerate()
        .skip(start)
        .take(visible)
        .map(|(index, profile)| {
            let selected = index == app.profile_index;
            let row = Row::new(vec![
                if selected {
                    ">".to_owned()
                } else {
                    String::new()
                },
                display_bytes(profile.name.as_bytes()),
                display_url(&profile.url),
            ]);
            selected_row(row, selected)
        });
    render_table(
        frame,
        area,
        &title,
        ["", "名称", "地址"],
        [
            Constraint::Length(1),
            Constraint::Percentage(32),
            Constraint::Min(8),
        ],
        rows,
    );
}

fn ranking(frame: &mut Frame, area: Rect, app: &App) {
    let Some(report) = &app.report else {
        let [title, _, actions] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Max(2),
            Constraint::Min(5),
        ])
        .areas(area);
        frame.render_widget(panel("大 Key 排行"), title);
        let lines = vec![
            Line::from(vec![
                "  按 ".into(),
                "Enter".light_cyan().bold(),
                " 开始采样".into(),
            ])
            .white()
            .on_blue(),
            Line::default(),
            Line::from(vec![
                "  f   ".light_cyan().bold(),
                "按前缀缩小采样范围".into(),
            ]),
            Line::from(vec!["  b   ".light_cyan().bold(), "分页浏览 Key".into()]),
            Line::from(vec![
                "  h   ".light_cyan().bold(),
                "查看节点内存、连接与复制状态".into(),
            ]),
        ];
        frame.render_widget(
            Paragraph::new(lines).block(Block::default().padding(Padding::horizontal(1))),
            actions,
        );
        return;
    };
    if report.ranking.is_empty() {
        message(
            frame,
            area,
            "大 Key 排行",
            "没有测量到匹配的 Key。按 s 查看采样范围",
        );
        return;
    }
    let sampled: usize = report.scope.iter().map(|node| node.sampled).sum();
    let measured: usize = report.scope.iter().map(|node| node.measured).sum();
    let mut title = format!("大 Key 排行   已测量 {measured} / 已采样 {sampled}");
    if app.offset > 0 {
        title.push_str(&format!("   从第 {} 行显示", app.offset + 1));
    }
    rank_table(frame, area, app, report, &title, &report.ranking);
}

fn rank_table(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    report: &Report,
    title: &str,
    entries: &[RankedKey],
) {
    let selectable = app.screen == Screen::ExpirationKeys;
    let start = if selectable {
        selected_start(area, app.offset)
    } else {
        app.offset
    };
    let wide = report.expiration_sampled && area.width >= 78;
    let compact_ttl = selectable && !wide;
    let bars = area.width >= 100 && !selectable;
    let largest = entries.first().map_or(0, |entry| entry.bytes);
    let rows = entries
        .iter()
        .enumerate()
        .skip(start)
        .take(area.height as usize)
        .map(|(index, key)| {
            let memory = if bars {
                let filled = if largest > 0 {
                    (u128::from(key.bytes) * 8 / u128::from(largest)).min(8) as usize
                } else {
                    0
                };
                Cell::from(Line::from(vec![
                    format!("{:>10}  ", memory_label(key.bytes)).yellow(),
                    "=".repeat(filled).light_cyan(),
                    "-".repeat(8 - filled).dark_gray(),
                ]))
            } else {
                Cell::from(memory_label(key.bytes)).yellow()
            };
            let name = Cell::from(display_bytes(&key.key));
            let ttl = Cell::from(ttl_label(key.expiration));
            let row = if compact_ttl {
                Row::new(vec![name, memory, ttl])
            } else {
                let mut cells = vec![
                    Cell::from((index + 1).to_string()).gray(),
                    memory,
                    name,
                    Cell::from(display_bytes(report.scope[key.node].node.as_bytes())).gray(),
                ];
                if wide {
                    cells.push(ttl);
                }
                Row::new(cells)
            };
            selected_row(row, selectable && index == app.offset)
        });
    let index = Constraint::Length(3);
    let memory = Constraint::Length(if bars { 20 } else { 11 });
    let memory_title = if bars {
        "内存    相对最大值"
    } else {
        "内存"
    };
    let key = Constraint::Min(8);
    let longest = report
        .scope
        .iter()
        .map(|s| s.node.width())
        .max()
        .unwrap_or(0);
    let node = Constraint::Length(longest.clamp(15, usize::from(endpoint_width(area))) as u16);
    let ttl = Constraint::Length(12);
    if wide {
        render_table(
            frame,
            area,
            title,
            ["#", memory_title, "Key", "节点", "采样 TTL"],
            [index, memory, key, node, ttl],
            rows,
        );
    } else if compact_ttl {
        render_table(
            frame,
            area,
            title,
            ["Key", "内存", "采样 TTL"],
            [key, memory, ttl],
            rows,
        );
    } else {
        render_table(
            frame,
            area,
            title,
            ["#", memory_title, "Key", "节点"],
            [index, memory, key, node],
            rows,
        );
    }
}

fn ttl_label(ttl: Expiration) -> String {
    match ttl {
        Expiration::NotRequested => "—".into(),
        Expiration::Persistent => "永久".into(),
        Expiration::Remaining(ms) if ms < 1000 => format!("{ms}ms"),
        Expiration::Remaining(ms) => {
            let seconds = ms / 1000;
            if seconds >= 86_400 {
                format!("{}d {}h", seconds / 86_400, seconds % 86_400 / 3600)
            } else if seconds >= 3600 {
                format!("{}h {}m", seconds / 3600, seconds % 3600 / 60)
            } else if seconds >= 60 {
                format!("{}m {}s", seconds / 60, seconds % 60)
            } else {
                format!("{seconds}s")
            }
        }
        Expiration::Missing => "已消失".into(),
        Expiration::Denied => "权限不足".into(),
        Expiration::Unavailable => "未知".into(),
    }
}

fn expiration_view(frame: &mut Frame, area: Rect, app: &App) {
    let Some(report) = app
        .report
        .as_ref()
        .filter(|report| report.expiration_sampled)
    else {
        message(frame, area, "过期分布", "按 Enter 或 r 开始采样");
        return;
    };
    let [summary, table] =
        Layout::vertical([Constraint::Length(2), Constraint::Min(3)]).areas(area);
    let measured: usize = report.scope.iter().map(|node| node.measured).sum();
    let total: u128 = ExpirationGroup::ALL
        .iter()
        .map(|group| report.expiry_bucket(*group).bytes)
        .sum();
    let unknown = report.expiry_bucket(ExpirationGroup::Unknown);
    let hint = if unknown.denied > 0 {
        format!("{} 个 TTL 被 ACL 拒绝", unknown.denied)
    } else {
        format!("采样于 {} 秒前", report.age().as_secs())
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(format!("已测 {measured} 个 Key · {}", memory_label(total))),
            Line::raw(format!("按读取时的 TTL 归类 · {hint}")),
        ]),
        summary,
    );
    let rows = ExpirationGroup::ALL
        .into_iter()
        .enumerate()
        .skip(selected_start(table, app.offset))
        .map(|(index, group)| {
            let bucket = report.expiry_bucket(group);
            let share = if total == 0 {
                "—".into()
            } else {
                format!("{:.1}%", 100.0 * bucket.bytes as f64 / total as f64)
            };
            let row = Row::new([
                group.label().into(),
                bucket.count.to_string(),
                memory_label(bucket.bytes),
                share,
            ]);
            selected_row(row, index == app.offset)
        });
    render_table(
        frame,
        table,
        "过期分布",
        ["采样 TTL", "Key 数", "估算内存", "内存占比"],
        [
            Constraint::Min(10),
            Constraint::Length(6),
            Constraint::Length(11),
            Constraint::Length(8),
        ],
        rows,
    );
}

fn expiration_keys(frame: &mut Frame, area: Rect, app: &App) {
    let Some(report) = app
        .report
        .as_ref()
        .filter(|report| report.expiration_sampled)
    else {
        message(frame, area, "过期分组排行", "按 r 开始采样");
        return;
    };
    let bucket = report.expiry_bucket(app.expiration_group);
    let title = format!(
        "{} · Top {}",
        app.expiration_group.label(),
        report.top_limit
    );
    if bucket.ranking.is_empty() {
        message(frame, area, &title, "本次采样在此分组没有匹配的 Key");
        return;
    }
    rank_table(frame, area, app, report, &title, &bucket.ranking);
}

fn scope(frame: &mut Frame, area: Rect, app: &App) {
    let Some(report) = &app.report else {
        message(frame, area, "各节点采样范围", "按 Enter 开始采样");
        return;
    };
    let rows = report.scope.iter().skip(app.offset).map(|scope| {
        let mut status = display_bytes(scope.status.label().as_bytes());
        if scope.measurement_errors != 0 {
            status.push_str(&format!(" · 测量失败 {}", scope.measurement_errors));
        }
        if scope.ttl_unknown != 0 {
            status.push_str(&format!(" · TTL 未知 {}", scope.ttl_unknown));
        }
        Row::new(vec![
            display_bytes(scope.node.as_bytes()),
            scope.sampled.to_string(),
            scope.measured.to_string(),
            scope.rounds.to_string(),
            status,
        ])
    });
    render_table(
        frame,
        area,
        "各节点采样范围",
        ["节点", "已采样", "已测量", "轮次", "状态"],
        [
            Constraint::Length(endpoint_width(area)),
            Constraint::Length(6),
            Constraint::Length(6),
            Constraint::Length(4),
            Constraint::Min(8),
        ],
        rows,
    );
}

fn topology_view(frame: &mut Frame, area: Rect, app: &App) {
    let Some(topology) = app.topology() else {
        return;
    };
    let [summary, table] =
        Layout::vertical([Constraint::Length(2), Constraint::Min(3)]).areas(area);
    let slots = topology.covered_slots();
    let coverage = format!(
        "可路由槽位 {slots}/16384  ·  {} 主节点  ·  {} 副本",
        topology.nodes.len(),
        topology.peers().len() - topology.nodes.len()
    );
    let coverage = if slots == 16384 {
        coverage.green()
    } else {
        coverage.yellow()
    };
    let detail = if topology.uses_address_map() {
        format!(
            "使用集群地址映射  ·  未映射 {} 节点",
            topology.unmapped().len()
        )
    } else {
        "节点角色来自最近一次 CLUSTER SLOTS 响应".into()
    };
    frame.render_widget(
        Paragraph::new(vec![Line::from(coverage), Line::raw(detail).gray()]),
        summary,
    );
    if topology.uses_address_map() {
        let peers = topology.peers().iter().map(|peer| {
            Row::new([
                Cell::from(display_bytes(peer.address().as_bytes())),
                Cell::from(display_bytes(peer.dial_address().as_bytes())),
                Cell::from(if peer.primary { "主节点" } else { "副本" }),
                Cell::from(peer.slots.to_string()),
            ])
        });
        let missing = topology.unmapped().iter().map(|address| {
            Row::new([
                Cell::from(display_bytes(address.as_bytes())),
                Cell::from("未映射").yellow(),
                Cell::from("—"),
                Cell::from("—"),
            ])
        });
        render_table(
            frame,
            table,
            "集群拓扑",
            ["声明地址", "转发到", "角色", "槽位"],
            [
                Constraint::Ratio(1, 2),
                Constraint::Min(10),
                Constraint::Length(6),
                Constraint::Length(6),
            ],
            peers.chain(missing).skip(app.offset),
        );
        return;
    }
    let rows = topology.peers().iter().skip(app.offset).map(|peer| {
        let role = if peer.primary {
            Cell::from("主节点").cyan()
        } else {
            Cell::from("副本").gray()
        };
        Row::new(vec![
            Cell::from(display_bytes(peer.address().as_bytes())),
            role,
            Cell::from(peer.slots.to_string()),
            Cell::from(
                peer.id()
                    .map_or_else(|| "—".into(), |id| display_bytes(id.as_bytes())),
            ),
        ])
    });
    render_table(
        frame,
        table,
        "集群拓扑",
        ["地址", "声明角色", "槽位", "节点 ID"],
        [
            Constraint::Length(endpoint_width(area)),
            Constraint::Length(9),
            Constraint::Length(7),
            Constraint::Min(4),
        ],
        rows,
    );
}

fn namespaces(frame: &mut Frame, area: Rect, app: &App) {
    let Some(report) = &app.report else {
        message(frame, area, "命名空间用量", "按 Enter 开始采样");
        return;
    };
    if report.namespaces.is_empty() {
        message(
            frame,
            area,
            "命名空间用量",
            "没有可用的测量值。按 s 查看采样范围",
        );
        return;
    }
    let total: u128 = report.namespaces.iter().map(|item| item.totals.bytes).sum();
    let start = selected_start(area, app.offset);
    let rows = report
        .namespaces
        .iter()
        .enumerate()
        .skip(start)
        .map(|(index, item)| {
            let label = match &item.namespace {
                Namespace::Prefix(prefix) => display_bytes(prefix),
                Namespace::Direct => "直属 Key".into(),
                Namespace::Other => "其余前缀（合并）".into(),
            };
            let share = if total == 0 {
                0.0
            } else {
                100.0 * item.totals.bytes as f64 / total as f64
            };
            let row = Row::new(vec![
                label,
                item.totals.measured.to_string(),
                memory_label(item.totals.bytes),
                format!("{share:.1}%"),
            ]);
            selected_row(row, index == app.offset)
        });
    render_table(
        frame,
        area,
        &format!("命名空间用量  ·  样本合计 {}", memory_label(total)),
        ["前缀", "已测量", "样本内存", "样本占比"],
        [
            Constraint::Min(8),
            Constraint::Length(8),
            Constraint::Length(13),
            Constraint::Length(10),
        ],
        rows,
    );
}

fn comparison(frame: &mut Frame, area: Rect, app: &App) {
    let Some(changes) = &app.comparison else {
        let hint = if app.baseline.is_some() {
            "基线已固定。按 r 复测同一批 Key"
        } else {
            "请先采样，再按 a 固定基线"
        };
        message(frame, area, "大 Key 增长对比", hint);
        return;
    };
    let mut measured = 0;
    let mut missing = 0;
    let mut net = 0;
    for change in changes {
        if let Some(delta) = change.delta() {
            measured += 1;
            net += delta;
        } else if matches!(change.after, Remeasured::Missing) {
            missing += 1;
        }
    }
    let failed = changes.len() - measured - missing;
    let [table, summary] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(2)]).areas(area);
    let start = selected_start(table, app.offset);
    let rows = changes
        .iter()
        .enumerate()
        .skip(start)
        .map(|(index, change)| {
            let after = match &change.after {
                Remeasured::Bytes(bytes) => memory_label(*bytes),
                Remeasured::Missing => "未找到".into(),
                Remeasured::Failed(ScanStatus::Cancelled) => "已取消".into(),
                Remeasured::Failed(ScanStatus::Deadline | ScanStatus::RequestTimeout) => {
                    "超时".into()
                }
                Remeasured::Failed(_) => "测量失败".into(),
            };
            let delta_cell = match change.delta() {
                Some(delta) if delta > 0 => Cell::from(delta_label(delta)).yellow(),
                Some(delta) if delta < 0 => Cell::from(delta_label(delta)).green(),
                Some(delta) => Cell::from(delta_label(delta)),
                None => Cell::from("—").gray(),
            };
            let row = Row::new(vec![
                Cell::from(display_bytes(&change.key)),
                Cell::from(memory_label(change.before)),
                Cell::from(after),
                delta_cell,
                Cell::from(display_bytes(change.node.as_bytes())).gray(),
            ]);
            selected_row(row, index == app.offset)
        });
    render_table(
        frame,
        table,
        "大 Key 增长对比",
        ["Key", "基线", "复测", "增减", "节点"],
        [
            Constraint::Min(8),
            Constraint::Length(11),
            Constraint::Length(11),
            Constraint::Length(12),
            Constraint::Length((area.width / 4).clamp(12, 24)),
        ],
        rows,
    );
    let net_label = if measured > 0 {
        delta_label(net)
    } else {
        "—".into()
    };
    let mut lines = vec![Line::raw(format!(
        "可比 {measured}/{}  ·  净变化 {net_label}  ·  未找到 {missing}  ·  未完成 {failed}",
        changes.len()
    ))];
    if let Some(Remeasured::Failed(status)) = changes.get(app.offset).map(|change| &change.after) {
        lines.push(Line::from(display_bytes(status.label().as_bytes())).yellow());
    } else {
        lines.push(Line::from("净变化仅统计两次都测到的 Key").gray());
    }
    frame.render_widget(Paragraph::new(lines), summary);
}

fn selected_start(area: Rect, selected: usize) -> usize {
    selected.saturating_sub(area.height.saturating_sub(4) as usize)
}

fn delta_label(delta: i128) -> String {
    let size = memory_label(delta.unsigned_abs());
    match delta.cmp(&0) {
        std::cmp::Ordering::Greater => format!("+{size}"),
        std::cmp::Ordering::Less => format!("-{size}"),
        std::cmp::Ordering::Equal => size,
    }
}

fn keys(frame: &mut Frame, area: Rect, app: &App) {
    let Some(history) = &app.browse else {
        message(
            frame,
            area,
            "Key 浏览",
            "按 r 搜索当前前缀，或按 g 输入完整 Key",
        );
        return;
    };
    let report = history.page();
    let reached = report
        .nodes
        .iter()
        .filter(|(_, status)| matches!(status, Some(ScanStatus::Complete)))
        .count();
    let title = format!(
        "Key 浏览  ·  {} 个结果  ·  {reached}/{} 节点游标已结束  ·  第 {} 批",
        report.keys.len(),
        report.nodes.len(),
        history.page_number(),
    );
    let mut stopped = report
        .nodes
        .iter()
        .filter_map(|(node, status)| status.as_ref().map(|status| (node, status)))
        .filter(|(_, status)| !matches!(status, ScanStatus::Complete))
        .map(|(node, status)| {
            format!(
                "{}  {}",
                display_bytes(node.as_bytes()),
                display_bytes(status.label().as_bytes())
            )
        })
        .collect::<Vec<_>>();
    let waiting = report
        .nodes
        .iter()
        .filter(|(_, status)| status.is_none())
        .count();
    if waiting > 0 {
        stopped.push(format!("另有 {waiting} 个节点尚未扫描"));
    }
    let table_area = if stopped.is_empty() {
        area
    } else {
        let [list, status] =
            Layout::vertical([Constraint::Min(3), Constraint::Length(2)]).areas(area);
        frame.render_widget(
            Paragraph::new(stopped.join("  ·  "))
                .wrap(Wrap { trim: true })
                .yellow(),
            status,
        );
        list
    };
    if report.keys.is_empty() {
        let prompt = if report.more {
            "这一批没有匹配结果。按 ] 继续扫描"
        } else {
            "这一批没有匹配结果。按 [ 回看，或按 f 修改前缀"
        };
        message(frame, table_area, &title, prompt);
        return;
    }
    let visible = table_area.height.saturating_sub(3) as usize;
    let start = app.key_index.saturating_sub(visible.saturating_sub(1));
    let rows = report
        .keys
        .iter()
        .enumerate()
        .skip(start)
        .map(|(index, key)| {
            let row = Row::new(vec![
                Cell::from((index + 1).to_string()).dark_gray(),
                Cell::from(display_bytes(&key.key)),
                Cell::from(display_bytes(key.node.label.as_bytes())).gray(),
            ]);
            selected_row(row, index == app.key_index)
        });
    render_table(
        frame,
        table_area,
        &title,
        ["#", "Key", "节点"],
        [
            Constraint::Length(4),
            Constraint::Min(8),
            Constraint::Length(endpoint_width(area)),
        ],
        rows,
    );
}

fn detail(frame: &mut Frame, area: Rect, view: &DetailView, offset: usize) {
    let [metadata, content] = detail_areas(area);
    let detail = &view.detail;
    let ttl = match detail.ttl.value() {
        Some(-1) => "永久".into(),
        Some(-2) => "已过期".into(),
        Some(seconds) => format!("{seconds} 秒"),
        None => "—".into(),
    };
    let bytes = detail.bytes.value().map_or("—".into(), memory_label);
    let mut lines = vec![
        Line::from(display_bytes(&detail.key.key)).bold(),
        Line::raw(format!(
            "{}  ·  TTL {ttl}  ·  内存 {bytes}  ·  {}",
            display_bytes(detail.type_name.as_bytes()),
            display_bytes(detail.key.node.label.as_bytes()),
        )),
    ];
    if detail.kind == Some(KeyType::Hash) && !view.filter.is_empty() {
        lines.push(Line::from(vec![
            "字段筛选  ".cyan(),
            Span::raw(display_bytes(view.filter.as_bytes())),
        ]));
    }
    frame.render_widget(
        Paragraph::new(lines).block(panel(if view.stream.pane == StreamPane::Values {
            "Key 详情 · x 删除"
        } else {
            "Key 详情"
        })),
        metadata,
    );

    if view.stream.pane != StreamPane::Values {
        stream_inspection(frame, content, &view.stream);
        return;
    }

    match &view.page.content {
        Content::Text {
            preview,
            json,
            truncated,
        } => {
            let title = if *truncated {
                "String 预览 · 前 64 KiB"
            } else if *json {
                "JSON 预览"
            } else {
                "String 预览"
            };
            text_preview(frame, content, title, preview);
        }
        Content::Rows(rows) => {
            let title = format!("{} · 第 {} 页", detail.type_name, view.page_index + 1);
            if rows.is_empty() {
                let caption = if view.page.next.is_some() {
                    "此段没有匹配项。按 → 继续扫描"
                } else {
                    "没有匹配项"
                };
                message(frame, content, &title, caption);
                return;
            }
            let columns = match detail.kind {
                Some(KeyType::Hash) => ["字段", "值"],
                Some(KeyType::List) => ["索引", "值"],
                Some(KeyType::ZSet) => ["成员", "分数"],
                Some(KeyType::Stream) => ["消息 ID", "字段和值"],
                _ => ["成员", ""],
            };
            let widths = match detail.kind {
                Some(KeyType::List) => [Constraint::Length(8), Constraint::Min(1)],
                Some(KeyType::Set) => [Constraint::Min(1), Constraint::Length(0)],
                Some(KeyType::Stream) => [Constraint::Length(23), Constraint::Min(1)],
                _ => [Constraint::Percentage(40), Constraint::Min(1)],
            };
            render_table(
                frame,
                content,
                &title,
                columns,
                widths,
                rows.iter()
                    .skip(offset)
                    .map(|(name, value)| Row::new(vec![name.as_str(), value.as_str()])),
            );
        }
        Content::Metadata => message(frame, content, "值预览", "此 Key 当前只有元数据可显示"),
    }
}

fn stream_inspection(frame: &mut Frame, area: Rect, stream: &StreamInspection) {
    match stream.pane {
        StreamPane::Values => {}
        StreamPane::Groups => match &stream.groups {
            Some(Groups::OverLimit(count)) => message(
                frame,
                area,
                "Stream 消费组",
                &format!(
                    "共有 {count} 个消费组，超过列表上限 {GROUP_LIMIT}。按 P 输入组名读取待确认消息。"
                ),
            ),
            Some(Groups::Rows(rows)) if !rows.is_empty() => {
                let title = format!("Stream 消费组 · {}", rows.len());
                let rows = rows
                    .iter()
                    .enumerate()
                    .skip(selected_start(area, stream.group_index))
                    .map(|(index, group)| {
                        selected_row(
                            Row::new([
                                display_bytes(&group.name),
                                number(group.lag),
                                group.pending.to_string(),
                                group.consumers.to_string(),
                            ]),
                            index == stream.group_index,
                        )
                    });
                render_table(
                    frame,
                    area,
                    &title,
                    ["消费组", "尚未投递", "待确认", "消费者"],
                    [
                        Constraint::Min(7),
                        Constraint::Length(8),
                        Constraint::Length(7),
                        Constraint::Length(7),
                    ],
                    rows,
                );
            }
            _ => message(frame, area, "Stream 消费组", "此 Stream 暂无消费组"),
        },
        StreamPane::Pending => {
            let Some(pending) = &stream.pending else {
                return;
            };
            let title = format!(
                "待确认 · 第 {} 页 · {}",
                pending.page_index + 1,
                display_bytes(&pending.group)
            );
            if pending.page.entries.is_empty() {
                message(
                    frame,
                    area,
                    &title,
                    if pending.page_index == 0 {
                        "当前没有待确认消息"
                    } else {
                        "此页已无待确认消息。按 ← 返回上一页"
                    },
                );
                return;
            }
            let rows = pending
                .page
                .entries
                .iter()
                .enumerate()
                .skip(selected_start(area, pending.selected))
                .map(|(index, entry)| {
                    selected_row(
                        Row::new([
                            display_bytes(entry.id.as_bytes()),
                            display_bytes(&entry.consumer),
                            entry.idle_ms.to_string(),
                            entry.deliveries.to_string(),
                        ]),
                        index == pending.selected,
                    )
                });
            render_table(
                frame,
                area,
                &title,
                ["消息 ID", "消费者", "空闲 ms", "投递次数"],
                [
                    Constraint::Length(if area.width >= 82 { 23 } else { 16 }),
                    Constraint::Min(6),
                    Constraint::Length(if area.width >= 56 { 10 } else { 7 }),
                    Constraint::Length(8),
                ],
                rows,
            );
        }
        StreamPane::Preview => {
            let Some(preview) = &stream.preview else {
                return;
            };
            let title = format!("消息预览 · {}", display_bytes(preview.id.as_bytes()));
            if let Some(content) = &preview.content {
                text_preview(frame, area, &title, content);
            } else {
                message(
                    frame,
                    area,
                    &title,
                    "当前 Stream 已无此消息内容。待确认记录仍可在列表中查看。",
                );
            }
        }
    }
}

fn text_preview(frame: &mut Frame, area: Rect, title: &str, preview: &TextPreview) {
    let title = preview
        .status()
        .map_or_else(|| title.to_owned(), |status| format!("{status} · {title}"));
    let panel = panel(&title);
    let lines = preview.visible(panel.inner(area));
    frame.render_widget(Paragraph::new(lines).block(panel), area);
}

fn keyspace_view(frame: &mut Frame, area: Rect, app: &App) {
    let Some(topology) = app.topology() else {
        return;
    };
    let title = "DB 与分片盘点";
    if app.health.is_empty() {
        message(frame, area, title, "按 r 读取节点状态");
        return;
    }
    let rows: Vec<(String, Option<DatabaseStats>)>;
    let title: String;
    let scope: String;
    let first_column;
    if topology.clustered {
        first_column = "主节点";
        let readings: HashMap<_, _> = app
            .health
            .iter()
            .map(|row| (row.node.label.as_str(), row))
            .collect();
        rows = topology
            .nodes
            .iter()
            .map(|node| {
                let database = readings
                    .get(node.label.as_str())
                    .and_then(|row| row.reading.as_ref().ok())
                    .filter(|reading| reading.metrics.role == Some(Role::Primary))
                    .and_then(|reading| reading.metrics.keyspace.as_ref())
                    .filter(|keyspace| keyspace.complete)
                    .and_then(|keyspace| keyspace.database(0));
                (display_bytes(node.label.as_bytes()), database)
            })
            .collect();
        let counts = rows.iter().filter_map(|(_, row)| row.as_ref());
        let observed = counts.clone().count();
        let total = counts.map(|row| u128::from(row.keys)).sum::<u128>();
        title = format!("分片 Key 盘点 · 已读 {observed}/{}", rows.len());
        let total = if observed > 0 {
            total.to_string()
        } else {
            "—".into()
        };
        scope = format!(
            "DB 0 · 已读节点 {total} Key · 槽位 {}/16384",
            topology.covered_slots()
        );
    } else {
        first_column = "数据库";
        let Some(keyspace) = app.standalone_keyspace() else {
            let unavailable = app
                .health
                .first()
                .and_then(|row| row.reading.as_ref().err())
                .map_or_else(
                    || "节点未返回 Keyspace 统计".into(),
                    |error| display_bytes(error.label().as_bytes()),
                );
            message(frame, area, "DB 与分片盘点", &unavailable);
            return;
        };
        if keyspace.databases.is_empty() {
            let empty = if keyspace.complete {
                "暂无含 Key 的 DB"
            } else {
                "没有可用的 DB 读数"
            };
            message(frame, area, "DB 与分片盘点", empty);
            return;
        }
        let selected = topology.db();
        title = format!("DB 与分片盘点 · {} 个 DB", keyspace.databases.len());
        scope = if keyspace.complete {
            format!("当前 DB {selected} · * 当前连接")
        } else {
            format!("当前 DB {selected} · 部分 DB 读数不可用")
        };
        rows = keyspace
            .databases
            .iter()
            .map(|(&db, &stats)| {
                (
                    format!(
                        "DB {db}{}",
                        if selected == i64::from(db) { " *" } else { "" }
                    ),
                    Some(stats),
                )
            })
            .collect();
    }
    let [table, summary] =
        Layout::vertical([Constraint::Min(4), Constraint::Length(4)]).areas(area);
    let body = rows
        .iter()
        .enumerate()
        .skip(selected_start(table, app.offset))
        .map(|(index, (label, stats))| {
            let row = Row::new([
                label.clone(),
                number(stats.map(|row| row.keys)),
                number(stats.map(|row| row.expiring_keys)),
                number(stats.map(|row| row.keys - row.expiring_keys)),
            ]);
            selected_row(row, index == app.offset)
        });
    let value_width = if area.width < 62 { 8 } else { 13 };
    render_table(
        frame,
        table,
        &title,
        [first_column, "Key 总数", "带过期", "无过期"],
        [
            Constraint::Min(10),
            Constraint::Length(value_width),
            Constraint::Length(value_width),
            Constraint::Length(value_width),
        ],
        body,
    );
    let detail = rows
        .get(app.offset)
        .map(|(label, stats)| {
            let ttl = stats
                .and_then(|row| row.average_ttl_ms)
                .map_or_else(|| "—".into(), |ms| format!("{ms} ms"));
            format!("{label} · 平均 TTL {ttl}")
        })
        .unwrap_or_default();
    frame.render_widget(
        Paragraph::new(vec![Line::raw(scope), Line::raw(detail)]).block(panel("统计范围")),
        summary,
    );
}

fn health_title(title: &str, app: &App) -> String {
    match app.health_refresh {
        HealthRefresh::Off => title.into(),
        HealthRefresh::Probing => format!("{title}  ·  自动刷新中"),
        HealthRefresh::Waiting(_) => {
            format!("{title}  ·  自动刷新 {} 秒", app.health_refresh_seconds)
        }
    }
}

fn history_events(round: &Round) -> String {
    let mut events = Vec::new();
    if round.target_nodes != round.read_nodes {
        events.push(format!("失败 {}", round.target_nodes - round.read_nodes));
    }
    if round.routing_changed {
        events.push("路由变化".into());
    }
    if round.changed_roles != 0 {
        events.push(format!("角色变化 {}", round.changed_roles));
    }
    if round.changed_processes != 0 {
        events.push(format!("实例变更 {}", round.changed_processes));
    }
    let replication = round.replication_count();
    if replication != 0 {
        let prefix = if round.replication_failures.is_none() && round.omitted_nodes != 0 {
            "≥"
        } else {
            ""
        };
        events.push(format!("复制断开 {prefix}{replication}"));
    }
    let persistence = round.persistence_count();
    if persistence != 0 {
        let prefix = if round.persistence_failures.is_none() && round.omitted_nodes != 0 {
            "≥"
        } else {
            ""
        };
        events.push(format!("落盘失败 {prefix}{persistence}"));
    }
    for (label, count, retained) in [
        ("探测慢", round.slow_probe_count(), round.slow_probes),
        ("发生驱逐", round.eviction_count(), round.evicting_nodes),
    ] {
        if count != 0 {
            let prefix = if retained.is_none() && round.omitted_nodes != 0 {
                "≥"
            } else {
                ""
            };
            events.push(format!("{label} {prefix}{count}"));
        }
    }
    if round.omitted_nodes != 0 {
        events.push(format!("省略 {}", round.omitted_nodes));
    }
    if events.is_empty() {
        "—".into()
    } else {
        events.join(" · ")
    }
}

fn health_history_view(frame: &mut Frame, area: Rect, app: &App) {
    let history = app.shown_history();
    let total = history.rounds().len();
    let title = if app.history_anomalies_only {
        format!(
            "监控时间线 · 仅异常 {}/{total} 轮",
            history.visible(true).count()
        )
    } else {
        format!("监控时间线 · {total}/{ROUND_LIMIT} 轮")
    };
    let title = health_title(&title, app);
    let Some(round) = app.selected_history_round() else {
        let caption = if app.history_anomalies_only && total != 0 {
            "当前时间线没有已记录的异常。按 F 查看全部轮次。"
        } else {
            "暂无监控记录。按 L 自动刷新，或返回节点状态手动刷新。"
        };
        message(frame, area, &title, caption);
        return;
    };
    let [table, summary] =
        Layout::vertical([Constraint::Min(4), Constraint::Length(4)]).areas(area);
    let selected = app.history_index();
    let first = history
        .rounds()
        .back()
        .map_or(0, |round| round.completed_at_unix_ms);
    let rows = history
        .visible(app.history_anomalies_only)
        .enumerate()
        .skip(selected_start(table, selected))
        .map(|(index, round)| {
            selected_row(
                Row::new([
                    Cell::from(round.sequence.to_string()),
                    Cell::from(round.completed_at.map_or_else(
                        || {
                            format!(
                                "{:+}s",
                                (i128::from(round.completed_at_unix_ms) - i128::from(first)) / 1000
                            )
                        },
                        |when| format!("{} 秒前", when.elapsed().as_secs()),
                    )),
                    Cell::from(round.source.label()),
                    Cell::from(format!("{}/{}", round.read_nodes, round.target_nodes)),
                    Cell::from(history_events(round)).fg(if round.anomalous() {
                        Color::Yellow
                    } else {
                        Color::Reset
                    }),
                ]),
                index == selected,
            )
        });
    render_table(
        frame,
        table,
        &title,
        [
            "轮次",
            if app.replay.is_some() {
                "距首轮"
            } else {
                "时间"
            },
            "来源",
            "已读取",
            "事件",
        ],
        [
            Constraint::Length(5),
            Constraint::Length(8),
            Constraint::Length(4),
            Constraint::Length(7),
            Constraint::Min(6),
        ],
        rows,
    );
    let mut lines = vec![Line::raw(format!(
        "第 {} 轮 · {} · {}",
        round.sequence,
        round.source.label(),
        history_events(round)
    ))];
    if history.discarded != 0 {
        lines.push(Line::raw(format!("已移除最早 {} 轮", history.discarded)));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: true })
            .block(panel("所选轮次")),
        summary,
    );
}

fn history_nodes_view(frame: &mut Frame, area: Rect, app: &App) {
    let Some(round) = app.selected_history_round() else {
        return;
    };
    let title = health_title(&format!("第 {} 轮 · 节点读数", round.sequence), app);
    let [table, summary] =
        Layout::vertical([Constraint::Min(4), Constraint::Length(6)]).areas(area);
    let selected = app.history_node_index(round);
    let compact = table.width < 66;
    let memory = |bytes: Option<u64>| bytes.map_or_else(|| "—".into(), memory_label);
    let rows = round
        .samples
        .iter()
        .enumerate()
        .skip(selected_start(table, selected))
        .map(|(index, sample)| {
            let address = Cell::from(display_bytes(sample.label.as_bytes()));
            let state =
                Cell::from(sample.state_label()).fg(if sample.status != HistoryStatus::Read {
                    Color::LightRed
                } else if sample.state_label() != "已读取" {
                    Color::Yellow
                } else {
                    Color::Green
                });
            let cells = if compact {
                vec![address, state]
            } else {
                vec![
                    address,
                    Cell::from(memory(
                        sample
                            .metrics
                            .as_ref()
                            .and_then(|data| data.used_memory_bytes),
                    )),
                    Cell::from(number(
                        sample
                            .metrics
                            .as_ref()
                            .and_then(|data| data.operations_per_second),
                    )),
                    Cell::from(number(
                        sample
                            .metrics
                            .as_ref()
                            .and_then(|data| data.connected_clients),
                    )),
                    state,
                ]
            };
            selected_row(Row::new(cells), index == selected)
        });
    if compact {
        render_table(
            frame,
            table,
            &title,
            ["节点", "状态"],
            [Constraint::Min(10), Constraint::Length(10)],
            rows,
        );
    } else {
        render_table(
            frame,
            table,
            &title,
            ["节点", "内存", "命令/s", "客户端", "状态"],
            [
                Constraint::Min(12),
                Constraint::Length(11),
                Constraint::Length(7),
                Constraint::Length(7),
                Constraint::Length(10),
            ],
            rows,
        );
    }
    if let Some(sample) = round.samples.get(selected) {
        let address = display_bytes(sample.label.as_bytes());
        let mut lines = vec![Line::raw(format!("{address} · {}", sample.state_label()))];
        if let Some(data) = &sample.metrics {
            lines.push(Line::raw(format!(
                "内存 {} · 命令/s {} · 客户端 {} · 阻塞 {}",
                memory(data.used_memory_bytes),
                number(data.operations_per_second),
                number(data.connected_clients),
                number(data.blocked_clients)
            )));
            lines.push(Line::raw(format!(
                "探测 {} ms · 区间 {} ms · 驱逐 {} · 拒连 {}",
                data.probe_elapsed_ms,
                number(data.interval_ms),
                number(data.interval_evicted_keys),
                number(data.interval_rejected_connections)
            )));
        }
        frame.render_widget(
            Paragraph::new(lines)
                .wrap(Wrap { trim: true })
                .block(panel("历史记录")),
            summary,
        );
    }
}

fn health_view(frame: &mut Frame, area: Rect, app: &App) {
    let Some(selected) = app.health.get(app.offset) else {
        message(
            frame,
            area,
            &health_title("节点运行状态", app),
            "按 r 读取节点状态",
        );
        return;
    };
    let [table, details] =
        Layout::vertical([Constraint::Min(4), Constraint::Length(6)]).areas(area);
    let compact = table.width < 66;
    let ready = app.health.iter().filter(|row| row.reading.is_ok()).count();
    let rows = app
        .health
        .iter()
        .enumerate()
        .skip(selected_start(table, app.offset))
        .map(|(index, row)| {
            let address = display_bytes(row.node.label.as_bytes());
            let (role, used, ops, clients) = row.reading.as_ref().ok().map_or_else(
                || ("—", "—".into(), "—".into(), "—".into()),
                |reading| {
                    let data = &reading.metrics;
                    (
                        role_label(data.role),
                        data.memory.map_or_else(|| "—".into(), memory_label),
                        number(data.ops),
                        number(data.clients),
                    )
                },
            );
            let state = match &row.reading {
                Err(ScanStatus::Denied) => Cell::from("权限不足").yellow(),
                Err(ScanStatus::Deadline | ScanStatus::RequestTimeout) => {
                    Cell::from("超时").yellow()
                }
                Err(ScanStatus::Cancelled) => Cell::from("已取消").gray(),
                Err(_) => Cell::from("读取失败").light_red(),
                Ok(_) if row.role_changed() => Cell::from("角色变化").yellow(),
                Ok(reading) if reading.metrics.replica_link_up == Some(false) => {
                    Cell::from("复制断开").light_red()
                }
                Ok(reading) if reading.metrics.persistence.write_failed() => {
                    Cell::from("落盘失败").light_red()
                }
                Ok(reading) if reading.metrics.replication.sync_in_progress == Some(true) => {
                    Cell::from("正在同步").yellow()
                }
                Ok(_) if row.process_changed => Cell::from("实例变更").yellow(),
                Ok(_) => Cell::from("已读取").green(),
            };
            let row = if compact {
                Row::new(vec![Cell::from(address), Cell::from(used), state])
            } else {
                Row::new(vec![
                    Cell::from(address),
                    Cell::from(role),
                    Cell::from(used),
                    Cell::from(ops),
                    Cell::from(clients),
                    state,
                ])
            };
            selected_row(row, index == app.offset)
        });
    let title = health_title(
        &format!("节点运行状态  ·  已读取 {ready}/{}", app.health.len()),
        app,
    );
    if compact {
        render_table(
            frame,
            table,
            &title,
            ["节点", "内存", "状态"],
            [
                Constraint::Min(10),
                Constraint::Length(10),
                Constraint::Length(9),
            ],
            rows,
        );
    } else {
        render_table(
            frame,
            table,
            &title,
            ["节点", "角色", "内存", "命令/s", "客户端", "状态"],
            [
                Constraint::Min(12),
                Constraint::Length(6),
                Constraint::Length(11),
                Constraint::Length(7),
                Constraint::Length(7),
                Constraint::Length(9),
            ],
            rows,
        );
    }
    health_detail(frame, details, selected);
}

fn health_detail(frame: &mut Frame, area: Rect, row: &HealthRow) {
    let panel_name = display_bytes(row.node.label.as_bytes());
    let reading = match &row.reading {
        Ok(reading) => reading,
        Err(status) => {
            let detail = if matches!(status, ScanStatus::Denied) {
                "当前 ACL 用户无权执行 INFO".into()
            } else {
                display_bytes(status.label().as_bytes())
            };
            message(frame, area, &panel_name, &detail);
            return;
        }
    };
    let data = &reading.metrics;
    let memory_limit = match data.maxmemory {
        Some(0) => "不限".into(),
        Some(bytes) => memory_label(bytes),
        None => "—".into(),
    };
    let memory_usage = data
        .memory
        .zip(data.maxmemory.filter(|limit| *limit > 0))
        .map_or(memory_limit.clone(), |(memory, limit)| {
            format!(
                "{memory_limit}（{:.1}%）",
                100.0 * memory as f64 / limit as f64
            )
        });
    let link = match data.replica_link_up {
        Some(true) => "已连接",
        Some(false) => "已断开",
        None => "—",
    };
    let version = data
        .version
        .as_ref()
        .map_or_else(|| "—".into(), |version| display_bytes(version.as_bytes()));
    let counters = if let Some(elapsed) = row.interval.elapsed {
        format!(
            "最近 {:.1}s  ·  命中 {}  ·  驱逐 {}  ·  拒连 {}",
            elapsed.as_secs_f64(),
            percent(row.interval.hit_rate),
            number(row.interval.evictions),
            number(row.interval.rejected)
        )
    } else {
        format!(
            "累计  ·  命中 {}  ·  驱逐 {}  ·  拒连 {}",
            percent(data.lifetime_hit_rate()),
            number(data.evictions),
            number(data.rejected)
        )
    };
    let mut lines = vec![
        Line::raw(format!(
            "Redis {version}  ·  探测 {:.1} ms  ·  运行 {} 秒  ·  采于 {} 秒前",
            reading.latency.as_secs_f64() * 1000.0,
            number(data.uptime),
            reading.age().as_secs()
        )),
        Line::raw(format!(
            "内存上限 {memory_usage}  ·  阻塞客户端 {}  ·  复制链路 {link}",
            number(data.blocked)
        )),
        Line::raw(counters),
    ];
    if row.role_changed() {
        lines.push(Line::from("实测角色与拓扑不同。按 F5 更新集群拓扑").yellow());
    } else if row.process_changed {
        lines.push(Line::from("检测到实例重启或更换，已重置区间统计").yellow());
    } else if area.width < 66 {
        lines.push(Line::raw(format!(
            "{}  ·  {} 命令/s  ·  {} 客户端",
            role_label(data.role),
            number(data.ops),
            number(data.clients)
        )));
    }
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: true })
            .block(panel(&panel_name)),
        area,
    );
}

fn durability_view(frame: &mut Frame, area: Rect, app: &App) {
    let title = health_title("复制与持久化", app);
    let Some(row) = app.health.get(app.offset) else {
        message(frame, area, &title, "按 r 读取节点状态");
        return;
    };
    let address = display_bytes(row.node.label.as_bytes());
    let reading = match &row.reading {
        Ok(reading) => reading,
        Err(status) => {
            let error = display_bytes(status.label().as_bytes());
            message(frame, area, &title, &format!("{address}  ·  {error}"));
            return;
        }
    };
    let data = &reading.metrics;
    let replication = &data.replication;
    let persistence = &data.persistence;
    let size = |bytes: Option<u64>| bytes.map_or_else(|| "—".into(), memory_label);
    let yes_no = |flag| match flag {
        Some(true) => "是",
        Some(false) => "否",
        None => "—",
    };
    let write_status = |status| match status {
        Some(WriteStatus::Ok) => Span::from("正常").green(),
        Some(WriteStatus::Error) => Span::from("失败").light_red(),
        None => Span::from("—").gray(),
    };
    let mut lines = vec![
        Line::from(format!(
            "{address}  ·  {}  ·  {}/{}",
            role_label(data.role),
            app.offset + 1,
            app.health.len()
        ))
        .cyan(),
    ];
    match data.role {
        Some(Role::Primary) => {
            lines.extend([
                Line::raw(format!(
                    "副本在线 {}  /  已连接 {}",
                    number(replication.online_replicas),
                    number(replication.connected_replicas)
                )),
                Line::raw(format!(
                    "最大未确认 {}  ·  样本 {}",
                    size(replication.max_unacked_bytes),
                    replication.offset_samples
                )),
                Line::raw(format!(
                    "最久未收到 ACK {} 秒",
                    number(replication.max_ack_age_seconds)
                )),
                Line::raw(format!(
                    "复制积压缓冲 {} / {}",
                    size(replication.backlog_history_bytes),
                    size(replication.backlog_capacity_bytes)
                )),
            ]);
        }
        Some(Role::Replica) => {
            let link = match data.replica_link_up {
                Some(true) => Span::from("已连接").green(),
                Some(false) => Span::from("已断开").light_red(),
                None => Span::from("—"),
            };
            lines.push(Line::from(vec![Span::from("上游链路 "), link]));
            let (label, seconds) = if data.replica_link_up == Some(false)
                && replication.sync_in_progress != Some(true)
            {
                ("断开时长", replication.upstream_down_seconds)
            } else {
                ("上次上游通信", replication.upstream_idle_seconds)
            };
            lines.push(Line::raw(format!("{label} {} 秒", number(seconds))));
            let sync = if replication.sync_in_progress == Some(true) {
                format!(
                    "进行中  ·  已传输 {} / {}",
                    size(replication.sync_read_bytes),
                    size(replication.sync_total_bytes)
                )
            } else if replication.sync_in_progress == Some(false) {
                "未进行".into()
            } else {
                "—".into()
            };
            lines.push(Line::raw(format!("全量同步 {sync}")));
        }
        None => lines.push(Line::raw("Redis 未报告节点角色")),
    }
    lines.push(Line::from(vec![
        Span::from("RDB 后台保存 "),
        write_status(persistence.rdb_background_status),
        Span::from(format!(
            "  ·  进行中 {}",
            yes_no(persistence.rdb_save_in_progress)
        )),
    ]));
    lines.push(Line::raw(format!(
        "RDB 本进程快照 {}  ·  保存后变更 {}",
        number(persistence.rdb_saves),
        number(persistence.rdb_changes_since_save)
    )));
    match persistence.aof_enabled {
        Some(true) => {
            lines.push(Line::from(vec![
                Span::from("AOF 写入 "),
                write_status(persistence.aof_write_status),
                Span::from(format!(
                    "  ·  重写中 {}",
                    yes_no(persistence.aof_rewrite_in_progress)
                )),
            ]));
            lines.push(Line::raw(format!(
                "AOF fsync 待执行 {}  ·  累计延迟 {}",
                number(persistence.aof_pending_fsync),
                number(persistence.aof_delayed_fsync)
            )));
        }
        Some(false) => lines.push(Line::raw("AOF 已关闭")),
        None => lines.push(Line::raw("AOF 状态 —")),
    }
    let title = format!("{title}  ·  采于 {} 秒前", reading.age().as_secs());
    frame.render_widget(Paragraph::new(lines).block(panel(&title)), area);
}

fn slowlog_view(frame: &mut Frame, area: Rect, app: &App) {
    let Some(log) = &app.slowlog else { return };
    let address = display_bytes(log.node.label.as_bytes());
    let title = format!("慢日志  ·  {address}  ·  最近 {} 条", log.entries.len());
    if log.entries.is_empty() {
        message(frame, area, &title, "此节点暂无慢日志条目");
        return;
    }
    let rows = log.entries.iter().skip(app.offset).map(|entry| {
        Row::new([
            entry.id.to_string(),
            entry.command.clone(),
            format!("{} µs", entry.micros),
            entry.epoch.to_string(),
        ])
    });
    render_table(
        frame,
        area,
        &title,
        ["ID", "命令", "耗时", "Unix 秒"],
        [
            Constraint::Length(9),
            Constraint::Min(8),
            Constraint::Length(15),
            Constraint::Length(13),
        ],
        rows,
    );
}

fn audit_status(status: CheckStatus) -> Span<'static> {
    let color = match status {
        CheckStatus::Passed => Color::Green,
        CheckStatus::Failed => Color::LightRed,
        CheckStatus::Indeterminate => Color::Yellow,
    };
    status.label().fg(color)
}

fn audit_view(frame: &mut Frame, area: Rect, view: &AuditView, offset: usize, detail: bool) {
    if detail {
        let Some((index, row)) = view.visible().nth(offset) else {
            return;
        };
        let (Some(expect), Some(verification)) = (&row.expect, &row.verification) else {
            return;
        };
        let [summary, table] =
            Layout::vertical([Constraint::Length(4), Constraint::Min(3)]).areas(area);
        let key = prompt_tail(
            display_bytes(&row.key),
            usize::from(summary.width.saturating_sub(2)),
        );
        frame.render_widget(
            Paragraph::new(vec![
                Line::raw(key),
                Line::from(vec![
                    format!("规则第 {} 项  ·  {}  ·  ", index + 1, row.reading.label()).into(),
                    audit_status(verification.status),
                ]),
            ])
            .block(panel("规则详情")),
            summary,
        );
        let peer = view.peer_row(index);
        let rows = verification.checks.iter().map(|(rule, status)| {
            let label = match *rule {
                "exists" => "是否存在",
                "type" => "类型",
                "ttl" => "TTL",
                "max_estimated_bytes" => "内存估算",
                _ => rule,
            };
            let observed = row.reading.observed(rule);
            let (current, final_cell) = if let Some(peer) = peer {
                let peer_status = peer
                    .verification
                    .as_ref()
                    .and_then(|checks| checks.checks.get(rule))
                    .copied()
                    .unwrap_or(CheckStatus::Indeterminate);
                (
                    Cell::from(audit_value(observed, *status)),
                    Cell::from(audit_value(peer.reading.observed(rule), peer_status)),
                )
            } else {
                (Cell::from(observed), Cell::from(audit_status(*status)))
            };
            Row::new([
                Cell::from(label),
                Cell::from(expect.expected(rule)),
                current,
                final_cell,
            ])
        });
        render_table(
            frame,
            table,
            "检查条件",
            if peer.is_some() {
                ["条件", "预期", "当前", "对照"]
            } else {
                ["条件", "预期", "实际", "结果"]
            },
            [
                Constraint::Length(9),
                Constraint::Fill(1),
                Constraint::Fill(1),
                if peer.is_some() {
                    Constraint::Fill(1)
                } else {
                    Constraint::Length(8)
                },
            ],
            rows,
        );
        return;
    }

    let shown = view.visible().count();
    let filter = view.filter.map_or("全部", CheckStatus::label);
    let difference = if view.differences_only {
        "结果不同 · "
    } else {
        ""
    };
    let title = format!(
        "验收结果 · {difference}{filter} {shown}/{}",
        view.result.rows.len()
    );
    if shown == 0 {
        let help = if view.peer.is_some() {
            "该筛选下没有结果。按 x 或 f 切换。"
        } else {
            "该筛选下没有结果。按 f 切换。"
        };
        message(frame, area, &title, help);
        return;
    }
    let rows = view
        .visible()
        .enumerate()
        .skip(selected_start(area, offset))
        .map(|(position, (index, row))| {
            let peer = view.peer_row(index);
            let number = if peer.is_some_and(|other| row.differs_from(other)) {
                format!("{}*", index + 1)
            } else {
                (index + 1).to_string()
            };
            let last = peer.map_or_else(
                || Cell::from(row.reading.label()),
                |other| Cell::from(other.status().map_or("—".into(), audit_status)),
            );
            selected_row(
                Row::new([
                    Cell::from(number),
                    Cell::from(display_bytes(&row.key)),
                    Cell::from(row.status().map_or("—".into(), audit_status)),
                    last,
                ]),
                position == offset,
            )
        });
    render_table(
        frame,
        area,
        &title,
        if view.peer.is_some() {
            ["#", "Key", "当前", "对照"]
        } else {
            ["#", "Key", "验收", "读数"]
        },
        [
            Constraint::Length(4),
            Constraint::Min(8),
            Constraint::Length(8),
            Constraint::Length(12),
        ],
        rows,
    );
}

fn audit_value(value: String, status: CheckStatus) -> Line<'static> {
    Line::from(vec![
        Span::raw(value),
        Span::raw(" · "),
        audit_status(status),
    ])
}

fn latency_view(frame: &mut Frame, area: Rect, app: &App) {
    let Some(latest) = &app.latency else { return };
    let [summary, table] =
        Layout::vertical([Constraint::Length(5), Constraint::Min(3)]).areas(area);
    let address = display_bytes(latest.node.label.as_bytes());
    if let Some(history) = app
        .latency_history
        .as_ref()
        .filter(|_| app.screen == Screen::LatencyHistory)
    {
        let peak = history
            .points
            .iter()
            .map(|point| point.latency_ms)
            .max()
            .unwrap_or(0);
        let heading = vec![
            Line::raw(address),
            Line::raw(display_bytes(&history.name)).cyan().bold(),
            Line::raw(format!(
                "{} 个记录点 · 样本峰值 {peak} ms",
                history.points.len()
            )),
        ];
        frame.render_widget(
            Paragraph::new(heading).block(panel("延迟事件历史")),
            summary,
        );
        if history.points.is_empty() {
            message(frame, table, "历史记录", "Redis 当前没有此事件的历史记录");
            return;
        }
        let bar_width = usize::from(table.width.saturating_sub(29)).min(28);
        let rows = history.points.iter().skip(app.offset).map(|point| {
            let width = (u128::from(point.latency_ms) * bar_width as u128)
                .div_ceil(u128::from(peak.max(1))) as usize;
            Row::new([
                Cell::from(point.unix_seconds.to_string()),
                Cell::from(point.latency_ms.to_string()),
                Cell::from("▰".repeat(width)).yellow(),
            ])
        });
        render_table(
            frame,
            table,
            "历史记录 · 最新在前",
            ["Unix 秒", "耗时 ms", "相对峰值"],
            [
                Constraint::Length(11),
                Constraint::Length(10),
                Constraint::Min(4),
            ],
            rows,
        );
        return;
    }

    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(address),
            Line::raw(format!(
                "事件 {}/{} · 最近读数优先",
                latest.events.len(),
                latest.total_events
            )),
            Line::raw("记录来自 Redis 延迟监控").dark_gray(),
        ])
        .block(panel("延迟事件")),
        summary,
    );
    if latest.events.is_empty() {
        let detail = match latest.threshold_ms {
            Some(0) => "此节点未启用延迟监控（阈值 0 ms）".to_owned(),
            Some(ms) => format!("当前没有记录 · 监控阈值 {ms} ms"),
            None => "当前没有记录 · 无法读取监控阈值".to_owned(),
        };
        message(frame, table, "事件列表", &detail);
        return;
    }
    let rows = latest
        .events
        .iter()
        .enumerate()
        .skip(selected_start(table, app.offset))
        .map(|(index, event)| {
            selected_row(
                Row::new([
                    display_bytes(&event.name),
                    event.latest.latency_ms.to_string(),
                    event.peak_ms.to_string(),
                    event.latest.unix_seconds.to_string(),
                ]),
                index == app.offset,
            )
        });
    render_table(
        frame,
        table,
        "事件列表",
        ["事件", "最近 ms", "峰值 ms", "Unix 秒"],
        [
            Constraint::Min(9),
            Constraint::Length(8),
            Constraint::Length(8),
            Constraint::Length(11),
        ],
        rows,
    );
}

fn client_pressure_view(frame: &mut Frame, area: Rect, app: &App) {
    let Some(view) = &app.clients else { return };
    let [summary, table] =
        Layout::vertical([Constraint::Length(5), Constraint::Min(3)]).areas(area);
    let now = ClientView::totals(&view.current);
    let baseline = view.previous.as_ref().map(ClientView::totals);
    let interval = if let Some(previous) = &view.previous {
        format!(
            "间隔 {:.1} 秒",
            (view.current.checked_at - previous.checked_at).as_secs_f64()
        )
    } else if view.reset {
        "实例身份变化或未知 · 基线已重建".into()
    } else {
        "当前读数 · 按 r 获取变化".into()
    };
    let delta = baseline.map_or_else(String::new, |before| {
        format!(
            "  ·  连接 {:+} / 阻塞 {:+} / 缓冲 {:+} B",
            now.connections as i128 - before.connections as i128,
            now.blocked as i128 - before.blocked as i128,
            now.buffer as i128 - before.buffer as i128
        )
    });
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(display_bytes(view.current.node.label.as_bytes())),
            Line::raw(format!(
                "连接 {}  ·  阻塞 {}  ·  输出缓冲 {} B",
                now.connections, now.blocked, now.buffer
            )),
            Line::raw(format!("{interval}{delta}")),
        ])
        .block(panel("连接压力 · 整个节点")),
        summary,
    );
    if matches!(view.pane, ClientPane::Name | ClientPane::Source) {
        let label = if view.pane == ClientPane::Name {
            "客户端名称"
        } else {
            "来源"
        };
        let sort = if view.by_change {
            "按连接变化排序"
        } else {
            "按连接数排序"
        };
        let rows = view.groups().into_iter().skip(app.offset).map(|group| {
            let change = if view.previous.is_some() {
                format!("{:+}", group.connection_delta())
            } else {
                "—".into()
            };
            Row::new([
                display_bytes(group.label.as_bytes()),
                group.current.connections.to_string(),
                change,
                group.current.blocked.to_string(),
                group.current.buffer.to_string(),
            ])
        });
        render_table(
            frame,
            table,
            &format!("{label}排行 · {sort}"),
            [label, "连接", "变化", "阻塞", "缓冲 B"],
            [
                Constraint::Min(10),
                Constraint::Length(6),
                Constraint::Length(7),
                Constraint::Length(6),
                Constraint::Length(10),
            ],
            rows,
        );
    } else {
        let title = if view.pane == ClientPane::Blocked {
            "阻塞连接 · 按空闲时间排序"
        } else {
            "输出缓冲排行 · 非零缓冲"
        };
        let rows = view.clients();
        if rows.is_empty() {
            message(frame, table, title, "当前没有匹配连接");
            return;
        }
        let rows = rows.into_iter().skip(app.offset).map(|client| {
            let prior = view
                .previous
                .as_ref()
                .and_then(|snapshot| snapshot.clients.get(&client.id));
            let state = if view.previous.is_none() {
                "—".into()
            } else if view.pane == ClientPane::Blocked {
                if prior.is_some_and(|prior| prior.blocked) {
                    "持续".into()
                } else {
                    "新增阻塞".into()
                }
            } else {
                prior.map_or("新连接".into(), |prior| {
                    format!(
                        "{:+} B",
                        i128::from(client.buffer) - i128::from(prior.buffer)
                    )
                })
            };
            Row::new([
                display_bytes(client.name.as_bytes()),
                display_bytes(client.source.as_bytes()),
                client.idle.to_string(),
                client.buffer.to_string(),
                state,
            ])
        });
        render_table(
            frame,
            table,
            title,
            ["客户端", "来源", "空闲 s", "缓冲 B", "变化"],
            [
                Constraint::Fill(1),
                Constraint::Fill(1),
                Constraint::Length(7),
                Constraint::Length(10),
                Constraint::Length(12),
            ],
            rows,
        );
    }
}

fn command_view(frame: &mut Frame, area: Rect, app: &App) {
    let Some(stats) = &app.commands else { return };
    let [details, table] =
        Layout::vertical([Constraint::Length(5), Constraint::Min(3)]).areas(area);
    let address = display_bytes(stats.node.label.as_bytes());
    let mode = match &stats.window {
        Some(window) if app.command_interval => {
            format!("最近 {:.1}s", window.elapsed.as_secs_f64())
        }
        None if stats.had_previous => "累计 · 区间不可比".into(),
        _ => "累计".into(),
    };
    let order = match app.command_sort {
        CommandSort::Time => "总耗时",
        CommandSort::Calls => "调用次数",
        CommandSort::P99 => "累计 P99",
    };
    let p99_status = if stats.rows.iter().any(|row| row.p99_us.is_some()) {
        "微秒 · P99 为累计值"
    } else {
        "微秒 · P99 不可用"
    };
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw(address),
            Line::raw(format!("{mode} · 按{order}降序")),
            Line::raw(p99_status),
        ])
        .block(panel("命令统计")),
        details,
    );

    let input = stats.visible_rows(app.command_interval);
    if input.is_empty() {
        message(frame, table, "命令排行", "此范围暂无命令统计");
        return;
    }
    let title = format!("命令排行 · {} 项", input.len());
    let compact = area.width < 76;
    let ordered = app.command_sort.rows(input);
    let rows = ordered.iter().skip(app.offset).map(|row| {
        let mut cells = vec![
            row.name.clone(),
            row.counts.calls.to_string(),
            row.counts.time_us.to_string(),
            row.p99_us
                .map_or_else(|| "—".into(), |p99| format!("{p99:.2}")),
        ];
        if !compact {
            cells.extend([number(row.counts.failed), number(row.counts.rejected)]);
        }
        Row::new(cells)
    });
    if compact {
        render_table(
            frame,
            table,
            &title,
            ["命令", "调用", "耗时 µs", "P99 µs"],
            [
                Constraint::Min(8),
                Constraint::Length(7),
                Constraint::Length(10),
                Constraint::Length(9),
            ],
            rows,
        );
    } else {
        render_table(
            frame,
            table,
            &title,
            ["命令", "调用", "耗时 µs", "P99 µs", "失败", "拒绝"],
            [
                Constraint::Min(12),
                Constraint::Length(12),
                Constraint::Length(14),
                Constraint::Length(12),
                Constraint::Length(8),
                Constraint::Length(8),
            ],
            rows,
        );
    }
}

fn role_label(role: Option<Role>) -> &'static str {
    match role {
        Some(Role::Primary) => "主节点",
        Some(Role::Replica) => "副本",
        None => "—",
    }
}

fn number(value: Option<u64>) -> String {
    value.map_or_else(|| "—".into(), |value| value.to_string())
}

fn percent(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |value| format!("{value:.1}%"))
}

fn shortcuts(text: &str) -> Line<'_> {
    let mut spans = Vec::new();
    for command in text.split("  ·  ") {
        if !spans.is_empty() {
            spans.push(Span::raw("   "));
        }
        let (key, action) = if let Some(action) = command.strip_prefix("↑ ↓ ") {
            ("上下", action)
        } else if let Some(action) = command.strip_prefix("← → ") {
            ("左右", action)
        } else if let Some((key, action)) = command.split_once(' ') {
            (key, action)
        } else {
            spans.push(Span::raw(command));
            continue;
        };
        spans.push(key.light_cyan().bold());
        spans.push(" ".into());
        spans.push(action.gray());
    }
    Line::from(spans)
}

fn controls(frame: &mut Frame, area: Rect, app: &App, busy: Option<&str>) {
    let lines = if busy == Some(crate::Job::DeleteKey.label()) {
        vec![Line::from(crate::Job::DeleteKey.label()).yellow().bold()]
    } else if let Some(label) = busy {
        let help = if matches!(
            app.screen,
            Screen::Ranking
                | Screen::Keys
                | Screen::Namespaces
                | Screen::Compare
                | Screen::Health
                | Screen::Keyspace
        ) {
            "Esc 取消并保留已完成结果  ·  q 退出"
        } else {
            "Esc 取消  ·  q 退出"
        };
        vec![Line::from(label).yellow().bold(), shortcuts(help)]
    } else if app.linked_export.is_some() {
        let mut lines = vec![
            shortcuts("Tab 切换字段  ·  Ctrl+U 清空  ·  Esc 取消"),
            shortcuts("F2 按路径创建密钥  ·  Enter 保存报告"),
        ];
        if let Some(notice) = &app.notice {
            lines.insert(
                0,
                Line::raw(&notice.text).fg(if notice.error {
                    Color::LightRed
                } else {
                    Color::Green
                }),
            );
        }
        lines
    } else if let Some(prompt) = &app.prompt {
        let label = format!("{} > ", prompt.title());
        let text = display_bytes(prompt.text.as_bytes());
        let input_width = usize::from(area.width).saturating_sub(3 + label.width());
        let mut lines = vec![
            Line::from(vec![
                label.yellow().bold(),
                Span::raw(prompt_tail(text, input_width)),
                "_".yellow(),
            ]),
            shortcuts("Enter 确认  ·  Ctrl+U 清空  ·  Esc 取消"),
        ];
        if let Some(notice) = &app.notice {
            lines.insert(0, Line::from(notice.text.as_str()).fg(Color::LightRed));
        }
        lines
    } else {
        let help = match app.screen {
            Screen::Login => [
                "Tab 切换字段  ·  Enter 连接  ·  F2 命名连接  ·  Esc 返回",
                "F3 打开报告  ·  F4 测试连接  ·  F6 对比报告  ·  Ctrl+U 清空",
            ],
            Screen::ConnectionCheck => [
                "F4 重新检查  ·  Enter 连接  ·  ↑ ↓ 查看节点",
                "Esc 返回表单  ·  q 退出",
            ],
            Screen::Profiles => {
                if app.connection.is_some() {
                    [
                        "↑ ↓ 选择  ·  Enter 打开  ·  / 查找  ·  n 新建",
                        "F3 打开报告  ·  F6 对比报告  ·  S 保存连接  ·  Esc 返回",
                    ]
                } else {
                    [
                        "↑ ↓ 选择  ·  Enter 打开  ·  / 查找  ·  n 新建",
                        "F3 打开报告  ·  F6 对比报告  ·  Esc 返回  ·  q 退出",
                    ]
                }
            }
            Screen::Keys => [
                "↑ ↓ 选择  ·  Enter 详情  ·  [ 上一批  ·  ] 下一批  ·  r 重搜",
                "f 前缀  ·  y 类型  ·  n 节点  ·  d DB  ·  D 盘点  ·  g 查找  ·  t 排行  ·  q 退出",
            ],
            Screen::Detail => {
                match app
                    .detail
                    .as_ref()
                    .map(|view| (view.detail.kind, view.stream.pane))
                {
                    Some((Some(KeyType::Stream), StreamPane::Groups)) => [
                        "↑ ↓ 选消费组  ·  Enter 待确认  ·  r 刷新",
                        "P 输入消费组  ·  Esc Stream 消息  ·  q 退出",
                    ],
                    Some((Some(KeyType::Stream), StreamPane::Pending)) => [
                        "← → 翻页  ·  ↑ ↓ 选消息  ·  Enter 预览  ·  r 刷新",
                        "P 更换消费组  ·  Esc 返回  ·  q 退出",
                    ],
                    Some((Some(KeyType::Stream), StreamPane::Preview)) => [
                        "↑ ↓ PgUp PgDn 滚动  ·  Home/End 首尾  ·  / 查找",
                        "n/N 切换匹配  ·  r 刷新  ·  Esc 待确认列表  ·  q 退出",
                    ],
                    Some((Some(KeyType::Stream), StreamPane::Values)) => [
                        "← → 翻页  ·  ↑ ↓ 滚动  ·  g 消费组  ·  P 输入消费组",
                        "r 刷新  ·  Esc 返回  ·  b 浏览  ·  t 排行  ·  q 退出",
                    ],
                    Some((Some(KeyType::Hash), _)) => [
                        "← → 翻页  ·  ↑ ↓ 滚动  ·  f 筛选字段  ·  r 刷新  ·  Esc 返回",
                        "b 浏览  ·  t 排行  ·  d DB  ·  c 连接  ·  p 命名连接  ·  q 退出",
                    ],
                    Some((Some(KeyType::String), _)) => [
                        "↑ ↓ PgUp PgDn 滚动  ·  Home/End 首尾  ·  / 查找",
                        "n/N 切换匹配  ·  r 刷新  ·  Esc 返回  ·  q 退出",
                    ],
                    _ => [
                        "← → 翻页  ·  ↑ ↓ 滚动  ·  r 刷新  ·  Esc 返回",
                        "b 浏览  ·  t 排行  ·  d DB  ·  c 连接  ·  p 命名连接  ·  q 退出",
                    ],
                }
            }
            Screen::Ranking | Screen::Scope => [
                "Enter 采样  ·  f 前缀  ·  n 节点  ·  s 范围  ·  m 分组  ·  u 过期分布",
                "b 浏览  ·  g 精确查找  ·  d DB  ·  D 盘点  ·  c 连接  ·  p 配置  ·  q 退出",
            ],
            Screen::Health => [
                "↑ ↓ 选节点  ·  L 自动  ·  I 周期  ·  F8 留证  ·  r 刷新  ·  j 复制持久化  ·  Enter 慢日志",
                "T 时间线  ·  i 命令  ·  v 延迟  ·  w 连接压力  ·  D DB  ·  F5 拓扑  ·  F7 验收  ·  e/E 导出",
            ],
            Screen::ClientPressure => [
                "Tab 名称 / 来源 / 阻塞 / 缓冲  ·  ↑ ↓ 滚动",
                "r 刷新  ·  s 切换分组排序  ·  Esc 节点状态  ·  q 退出",
            ],
            Screen::KeyAudit => [
                if app.audit.as_ref().is_some_and(|view| view.peer.is_some()) {
                    "↑ ↓ 选择  ·  Enter 详情  ·  f 筛选  ·  x 仅差异  ·  * 表示规则结果不同"
                } else {
                    "↑ ↓ PgUp PgDn 选择  ·  Enter 详情  ·  f 筛选"
                },
                "r 重测  ·  F7 换规则  ·  F9 对照环境  ·  e 导出  ·  Esc 返回",
            ],
            Screen::KeyAuditDetail => [
                "r 重测  ·  F7 换规则  ·  F9 对照环境  ·  e 导出",
                "Esc 返回结果  ·  q 退出",
            ],
            Screen::KeyAuditPeer => [
                "Tab 切换字段  ·  Ctrl+U 清空  ·  Enter 验收两端",
                "Esc 返回验收结果",
            ],
            Screen::HealthHistory => [
                "↑ ↓ 选轮次  ·  Enter 节点详情  ·  Home 最新  ·  End 最早",
                match &app.replay {
                    Some(session) if session.return_to.is_some() => {
                        "F 筛选异常  ·  F3 换报告  ·  F6 对比  ·  Esc 返回"
                    }
                    Some(_) => "F 筛选异常  ·  F3 换报告  ·  F6 对比  ·  Esc 退出",
                    None => {
                        "F 筛选异常  ·  L 自动  ·  I 周期  ·  F8 留证  ·  e / E 导出  ·  Esc 返回"
                    }
                },
            ],
            Screen::HealthHistoryNodes => [
                if app.replay.is_some() {
                    "↑ ↓ 选节点  ·  F3 换报告  ·  F6 对比报告"
                } else {
                    "↑ ↓ 选节点  ·  L 自动  ·  F8 留证  ·  e 导出  ·  E 关联导出"
                },
                "Esc 返回时间线  ·  q 退出",
            ],
            Screen::ReportComparison => [
                "↑ ↓ PgUp PgDn 滚动  ·  Home/End 首尾  ·  / 查找",
                "n/N 切换匹配  ·  F6 重新对比  ·  Esc 返回  ·  q 退出",
            ],
            Screen::Keyspace => [
                "↑ ↓ 选择  ·  Enter 浏览  ·  r 刷新  ·  d 输入 DB",
                "e 导出  ·  E 关联导出  ·  F5 刷新拓扑  ·  Esc 节点状态  ·  q 退出",
            ],
            Screen::Durability => [
                "↑ ↓ 选节点  ·  L 自动  ·  I 周期  ·  F8 留证  ·  r 刷新  ·  e 导出  ·  E 关联导出",
                "T 时间线  ·  Esc 节点状态  ·  F5 刷新拓扑  ·  q 退出",
            ],
            Screen::Slowlog => [
                "r 刷新  ·  e 导出  ·  E 关联导出  ·  ↑ ↓ 滚动  ·  Esc 返回  ·  q 退出",
                "只显示命令名、耗时、ID 和时间",
            ],
            Screen::Commands => [
                "r 刷新  ·  s 排序  ·  v 累计/区间  ·  ↑ ↓ 滚动",
                "e 导出  ·  E 关联导出  ·  Esc 节点状态  ·  q 退出",
            ],
            Screen::Latency => [
                "↑ ↓ 选事件  ·  Enter 历史  ·  r 刷新  ·  PgUp PgDn 翻页",
                "e 导出  ·  E 关联导出  ·  Esc 节点状态  ·  q 退出",
            ],
            Screen::LatencyHistory => [
                "↑ ↓ PgUp PgDn 滚动  ·  r 刷新",
                "e 导出  ·  E 关联导出  ·  Esc 事件列表  ·  q 退出",
            ],
            Screen::Topology => [
                "F5 / r 刷新拓扑  ·  ↑ ↓ 滚动  ·  g 精确查找",
                "t 排行  ·  b 浏览  ·  Esc 返回  ·  q 退出",
            ],
            Screen::Namespaces => [
                "↑ ↓ 选择  ·  Enter 展开  ·  Backspace 上一级  ·  r 刷新  ·  f 前缀",
                "n 节点  ·  s 范围  ·  a 增长对比  ·  Esc 排行  ·  q 退出",
            ],
            Screen::Expiration => [
                "↑ ↓ 选择  ·  Enter 分组排行  ·  r 重采样  ·  f 前缀  ·  n 节点",
                "e 导出  ·  E 关联导出  ·  Esc 返回排行  ·  q 退出",
            ],
            Screen::ExpirationKeys => [
                "↑ ↓ 选择  ·  Enter Key 详情  ·  r 重采样  ·  e 导出  ·  E 关联导出",
                "Esc 过期分布  ·  t 排行  ·  q 退出",
            ],
            Screen::Compare => [
                "r 复测  ·  A 用最近排行重设基线  ·  ↑ ↓ 选择  ·  Enter 详情",
                "e 导出  ·  E 关联导出  ·  m 分组  ·  s 范围  ·  Esc 排行  ·  q 退出",
            ],
        };
        let mut lines = Vec::new();
        if let Some(notice) = &app.notice {
            lines.push(Line::from(notice.text.as_str()).fg(if notice.error {
                Color::LightRed
            } else {
                Color::Green
            }));
        }
        lines.extend(help.into_iter().map(shortcuts));
        if matches!(app.screen, Screen::Ranking | Screen::Scope | Screen::Keys)
            && app.notice.is_none()
        {
            let extra = if app.topology().is_some_and(|topology| topology.clustered) {
                "F7 验收  ·  h 节点  ·  o 拓扑  ·  F5 刷新  ·  a 增长对比  ·  e / E 导出"
            } else if app
                .topology()
                .is_some_and(|topology| topology.sentinel_service().is_some())
            {
                "F7 验收  ·  h 节点  ·  F5 确认主节点  ·  a 增长对比  ·  e / E 导出"
            } else {
                "F7 验收  ·  h 节点状态  ·  a 增长对比  ·  e 导出  ·  E 关联导出"
            };
            lines.push(shortcuts(extra));
        }
        lines
    };
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: true })
            .block(Block::default().padding(Padding::horizontal(1))),
        area,
    );
}

fn prompt_tail(text: String, width: usize) -> String {
    if text.width() <= width {
        return text;
    }
    if width == 0 {
        return String::new();
    }
    let mut available = width - 1;
    let start = text
        .grapheme_indices(true)
        .rev()
        .take_while(|(_, grapheme)| {
            let cells = grapheme.width();
            if cells > available {
                return false;
            }
            available -= cells;
            true
        })
        .last()
        .map_or(text.len(), |(start, _)| start);
    format!("…{}", &text[start..])
}

fn endpoint_width(area: Rect) -> u16 {
    (area.width / 3).clamp(15, 40)
}

fn render_table<'a, const N: usize>(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    headers: [&'a str; N],
    widths: [Constraint; N],
    rows: impl IntoIterator<Item = Row<'a>>,
) {
    let header = Row::new(headers).style(Style::default().fg(Color::White).bold());
    frame.render_widget(
        Table::new(rows, widths)
            .header(header)
            .column_spacing(2)
            .block(panel(title)),
        area,
    );
}

fn message(frame: &mut Frame, area: Rect, title: &str, text: &str) {
    frame.render_widget(
        Paragraph::new(text)
            .wrap(Wrap { trim: true })
            .block(panel(title)),
        area,
    );
}

fn selected_row(row: Row<'_>, selected: bool) -> Row<'_> {
    if selected {
        row.style(Style::default().fg(Color::White).bg(Color::Blue).bold())
    } else {
        row
    }
}

pub(super) fn memory_label(bytes: impl Into<u128>) -> String {
    const KIB: u128 = 1024;
    const MIB: u128 = KIB * KIB;
    const GIB: u128 = MIB * KIB;
    match bytes.into() {
        bytes @ GIB.. => format!("{:.1} GiB", bytes as f64 / GIB as f64),
        bytes @ MIB.. => format!("{:.1} MiB", bytes as f64 / MIB as f64),
        bytes @ KIB.. => format!("{:.1} KiB", bytes as f64 / KIB as f64),
        bytes => format!("{bytes} B"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use ratatui::{Terminal, backend::TestBackend, buffer::Buffer};

    fn app() -> App {
        App::new(crate::Options::parse_from([
            "redis-tui",
            "--connection-form",
            "--url",
            "redis://127.0.0.1:6379",
        ]))
        .0
    }

    fn render(app: &App, width: u16, height: u16) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app, None)).unwrap();
        terminal.backend().buffer().clone()
    }

    // A double-width glyph occupies a symbol and a spacer in a terminal buffer.
    fn text(buffer: &Buffer) -> String {
        buffer
            .content()
            .iter()
            .map(|cell| cell.symbol().trim())
            .collect()
    }

    #[test]
    fn migration_shortcut_is_reserved_even_with_a_notice() {
        let mut app = app();
        app.info("已保存连接".repeat(30));
        for screen in [
            Screen::Login,
            Screen::Profiles,
            Screen::Ranking,
            Screen::Health,
        ] {
            app.screen = screen;
            for (width, height) in [(52, 16), (80, 25), (110, 30)] {
                let output = render(&app, width, height);
                assert!(text(&output).contains("F10迁移"));
                assert_eq!(output[(width - 1, 0)].bg, Color::Cyan);
            }
        }
    }

    #[test]
    fn connection_fields_stay_aligned_and_mask_both_passwords() {
        let mut app = app();
        app.form.login.password = "redis-secret".into();
        app.form.login.sentinel_password = "sentinel-secret".into();
        app.form.login.url = "redis://name:url-secret@127.0.0.1:6379".into();
        app.form.field = 7;
        for (width, height) in [(80, 25), (110, 30)] {
            let output = render(&app, width, height);
            let visible = text(&output);
            assert!(!visible.contains("secret"));
            assert!(visible.contains("客户端私钥PEM"));
            assert!(visible.contains("F3打开报告"));
            let mut columns = output
                .content()
                .chunks(width as usize)
                .filter_map(|row| row.iter().position(|cell| cell.symbol() == "*"));
            let _url = columns.next().unwrap();
            assert_eq!(columns.next().unwrap(), columns.next().unwrap());
            let selected = output
                .content()
                .iter()
                .find(|cell| cell.symbol() == ">")
                .unwrap();
            assert_eq!(selected.bg, Color::Blue);
            assert_eq!(selected.fg, Color::White);
        }
        app.form.field = 11;
        app.form.login.client_key = format!("{}文件.pem", "目录/".repeat(30));
        assert!(text(&render(&app, 52, 16)).contains("文件.pem_"));
    }
}
