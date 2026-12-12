use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table, Wrap},
};

use crate::{
    App, DetailView, KeyType, Screen,
    key_detail::Content,
    redis_scan::{
        BROWSE_KEY_LIMIT, Namespace, Remeasured, SCAN_ROUNDS, SCAN_SECONDS, ScanStatus,
        display_bytes,
    },
};

pub fn draw(frame: &mut Frame, app: &App, busy: Option<&str>) {
    let footer_height = if frame.area().width < 70 { 7 } else { 5 };
    let [summary, body, footer] = Layout::vertical([
        Constraint::Length(6),
        Constraint::Min(3),
        Constraint::Length(footer_height),
    ])
    .areas(frame.area());
    header(frame, summary, app);
    match app.screen {
        Screen::Login => login(frame, body, app),
        Screen::Profiles => profiles(frame, body, app),
        Screen::Ranking => ranking(frame, body, app),
        Screen::Scope => scope(frame, body, app),
        Screen::Namespaces => namespaces(frame, body, app),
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
    Block::default()
        .title(Line::from(format!(" {title} ")).cyan().bold())
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::DarkGray))
}

fn header(frame: &mut Frame, area: Rect, app: &App) {
    let mut lines = Vec::new();
    if let Some(connection) = &app.connection {
        let topology = &connection.topology;
        let mode = if topology.clustered {
            "集群"
        } else {
            "单机"
        };
        let selected = match app.selected_node {
            _ if app.screen == Screen::Compare => "基线节点".into(),
            Some(index) => display_bytes(topology.nodes[index].label.as_bytes()),
            None if topology.nodes.len() == 1 => display_bytes(topology.nodes[0].label.as_bytes()),
            None => format!("全部 {} 个主节点", topology.nodes.len()),
        };
        let mut connection_line = vec![
            format!("{mode}  ").green().bold(),
            Span::raw(selected),
            format!("  ·  DB {}", topology.db()).cyan(),
        ];
        if let Some(profile) = &connection.profile {
            connection_line.push(Span::raw(format!(
                "  ·  {}",
                display_bytes(profile.as_bytes())
            )));
        }
        lines.push(Line::from(connection_line));
        if matches!(
            app.screen,
            Screen::Ranking | Screen::Scope | Screen::Namespaces | Screen::Compare | Screen::Keys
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
                "类型 {}  ·  最多 {BROWSE_KEY_LIMIT} 个 Key  ·  总计 {SCAN_SECONDS} 秒",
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
        lines.push(Line::from("当前未连接 Redis").yellow());
    }
    frame.render_widget(Paragraph::new(lines).block(panel("REDIS TUI · 只读")), area);
}

fn login(frame: &mut Frame, area: Rect, app: &App) {
    let form = &app.form;
    let masked = if form.login.password.is_empty() {
        "留空可连接无密码实例"
    } else {
        "••••••••"
    };
    let ca = if form.login.ca.is_empty() {
        "TLS 使用系统信任"
    } else {
        &form.login.ca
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
    ];
    let mut rows: Vec<_> = fields
        .into_iter()
        .enumerate()
        .map(|(index, (label, value))| {
            if index == form.field {
                Line::from(vec![
                    format!(" › {label}  ").cyan().bold(),
                    value.yellow(),
                    "▏".yellow(),
                ])
            } else {
                Line::from(vec![format!("   {label}  ").gray(), Span::raw(value)])
            }
        })
        .collect();
    if let Some(name) = &form.profile {
        rows.push(Line::raw(format!(
            "   配置  {}",
            display_bytes(name.as_bytes())
        )));
    }
    rows.push(Line::raw("   redis://主机:端口/DB  ·  TLS 使用 rediss://").dark_gray());
    frame.render_widget(Paragraph::new(rows).block(panel("连接 Redis")), area);
}

fn display_url(address: &str) -> String {
    if let Some((scheme, rest)) = address.split_once("://")
        && let Some((auth, host)) = rest.rsplit_once('@')
        && let Some((user, _)) = auth.split_once(':')
    {
        return display_bytes(format!("{scheme}://{user}:••••••••@{host}").as_bytes());
    }
    display_bytes(address.as_bytes())
}

fn profiles(frame: &mut Frame, area: Rect, app: &App) {
    if app.profiles.is_empty() {
        message(frame, area, "命名连接", "还没有保存的连接。按 n 新建连接");
        return;
    }
    let visible = area.height.saturating_sub(3) as usize;
    let start = app.profile_index.saturating_sub(visible.saturating_sub(1));
    let rows = app
        .profiles
        .iter()
        .enumerate()
        .skip(start)
        .map(|(index, profile)| {
            let row = Row::new(vec![
                display_bytes(profile.name.as_bytes()),
                display_bytes(profile.url.as_bytes()),
            ]);
            selected_row(row, index == app.profile_index)
        });
    render_table(
        frame,
        area,
        "命名连接",
        ["名称", "地址"],
        [Constraint::Percentage(35), Constraint::Min(8)],
        rows,
    );
}

fn ranking(frame: &mut Frame, area: Rect, app: &App) {
    let Some(report) = &app.report else {
        message(frame, area, "大 Key 排行", "按 Enter 开始采样");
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
    let rows = report
        .ranking
        .iter()
        .enumerate()
        .skip(app.offset)
        .map(|(index, key)| {
            Row::new(vec![
                Cell::from((index + 1).to_string()).dark_gray(),
                Cell::from(memory_label(key.bytes)).yellow(),
                Cell::from(display_bytes(&key.key)),
                Cell::from(display_bytes(report.scope[key.node].node.as_bytes())).gray(),
            ])
        });
    let title = if app.offset == 0 {
        "大 Key 排行".into()
    } else {
        format!("大 Key 排行  ·  从第 {} 行显示", app.offset + 1)
    };
    render_table(
        frame,
        area,
        &title,
        ["#", "内存", "Key", "节点"],
        [
            Constraint::Length(3),
            Constraint::Length(12),
            Constraint::Min(8),
            Constraint::Length(endpoint_width(area)),
        ],
        rows,
    );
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
        message(
            frame,
            area,
            "大 Key 增长对比",
            "基线已固定。按 r 复测同一批 Key",
        );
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
    let Some(report) = &app.browse else {
        message(
            frame,
            area,
            "Key 浏览",
            "按 r 搜索当前前缀，或按 g 输入完整 Key",
        );
        return;
    };
    let reached = report
        .nodes
        .iter()
        .filter(|(_, status)| matches!(status, ScanStatus::Complete))
        .count();
    let title = format!(
        "Key 浏览  ·  {} 个结果  ·  {reached}/{} 节点游标已结束",
        report.keys.len(),
        report.nodes.len()
    );
    let stopped = report
        .nodes
        .iter()
        .filter(|(_, status)| !matches!(status, ScanStatus::Complete))
        .map(|(node, status)| {
            format!(
                "{}  {}",
                display_bytes(node.as_bytes()),
                display_bytes(status.label().as_bytes())
            )
        })
        .collect::<Vec<_>>();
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
        message(frame, table_area, &title, "没有匹配结果。按 f 修改前缀");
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
    let [metadata, content] =
        Layout::vertical([Constraint::Length(5), Constraint::Min(3)]).areas(area);
    let detail = &view.detail;
    let ttl = match detail.ttl {
        Some(-1) => "永久".into(),
        Some(-2) => "已过期".into(),
        Some(seconds) => format!("{seconds} 秒"),
        None => "—".into(),
    };
    let bytes = detail.bytes.map_or("—".into(), memory_label);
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
    frame.render_widget(Paragraph::new(lines).block(panel("Key 详情")), metadata);

    match &view.page.content {
        Content::Text {
            text,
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
            frame.render_widget(
                Paragraph::new(text.as_str())
                    .wrap(Wrap { trim: false })
                    .scroll((offset.min(usize::from(u16::MAX)) as u16, 0))
                    .block(panel(title)),
                content,
            );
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

fn controls(frame: &mut Frame, area: Rect, app: &App, busy: Option<&str>) {
    let lines = if let Some(label) = busy {
        let help = if matches!(
            app.screen,
            Screen::Ranking | Screen::Keys | Screen::Namespaces | Screen::Compare
        ) {
            "Esc 取消并保留已完成结果  ·  q 退出"
        } else {
            "Esc 取消  ·  q 退出"
        };
        vec![Line::from(label).yellow().bold(), Line::raw(help)]
    } else if let Some(prompt) = &app.prompt {
        vec![
            Line::from(vec![
                format!("{} › ", prompt.title()).yellow().bold(),
                Span::raw(display_bytes(prompt.text.as_bytes())),
                "▏".yellow(),
            ]),
            Line::raw("Enter 确认  ·  Ctrl+U 清空  ·  Esc 取消"),
        ]
    } else {
        let help = match app.screen {
            Screen::Login => [
                "Tab 切换字段  ·  Enter 连接  ·  F2 命名连接",
                "Ctrl+U 清空字段  ·  Esc 返回或退出",
            ],
            Screen::Profiles => {
                if app.connection.is_some() {
                    [
                        "↑ ↓ 选择  ·  Enter 打开  ·  n 新建连接",
                        "S 保存当前连接  ·  Esc 返回  ·  q 退出",
                    ]
                } else {
                    [
                        "↑ ↓ 选择  ·  Enter 打开  ·  n 新建连接",
                        "Esc 返回  ·  q 退出",
                    ]
                }
            }
            Screen::Keys => [
                "↑ ↓ 选择  ·  Enter 详情  ·  f 前缀  ·  y 类型  ·  r 刷新  ·  g 精确查找",
                "n 切换节点  ·  t 排行  ·  d DB  ·  c 连接  ·  p 命名连接  ·  q 退出",
            ],
            Screen::Detail => {
                let controls = if app
                    .detail
                    .as_ref()
                    .is_some_and(|view| view.detail.kind == Some(KeyType::Hash))
                {
                    "← → 翻页  ·  ↑ ↓ 滚动  ·  f 筛选字段  ·  r 刷新  ·  Esc 返回"
                } else {
                    "← → 翻页  ·  ↑ ↓ 滚动  ·  r 刷新  ·  Esc 返回"
                };
                [
                    controls,
                    "b 浏览  ·  t 排行  ·  d DB  ·  c 连接  ·  p 命名连接  ·  q 退出",
                ]
            }
            Screen::Ranking | Screen::Scope => [
                "Enter 采样  ·  f 前缀  ·  n 节点  ·  s 范围  ·  m 分组  ·  a 增长对比",
                "t 排行  ·  b 浏览  ·  g 精确查找  ·  d DB  ·  c 连接  ·  p 配置  ·  q 退出",
            ],
            Screen::Namespaces => [
                "↑ ↓ 选择  ·  Enter 展开  ·  Backspace 上一级  ·  r 刷新  ·  f 前缀",
                "n 节点  ·  s 范围  ·  a 增长对比  ·  Esc 排行  ·  q 退出",
            ],
            Screen::Compare => [
                "r 复测  ·  A 用最近排行重设基线  ·  ↑ ↓ 选择  ·  Enter 详情",
                "m 分组  ·  s 范围  ·  Esc 排行  ·  q 退出",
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
        lines.extend(help.into_iter().map(Line::raw));
        lines
    };
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: true })
            .block(panel("操作")),
        area,
    );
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
    let header = Row::new(headers).style(Style::default().fg(Color::Cyan).bold());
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
        row.style(
            Style::default()
                .fg(Color::White)
                .bg(Color::Rgb(32, 48, 57))
                .bold(),
        )
    } else {
        row
    }
}

fn memory_label(bytes: impl Into<u128>) -> String {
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
