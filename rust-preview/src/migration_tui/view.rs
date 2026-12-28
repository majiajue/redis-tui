//! Keep the status and action rows pinned, even in an 80 x 25 console.
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Cell, Paragraph, Row, Table, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::{Confirmation, Monitor, Phase, Preview, Profile, Prompt, Settings, Status};

const MIN_WIDTH: u16 = 64;
const MIN_HEIGHT: u16 = 20;
const SELECTED: Style = Style::new().fg(Color::White).bg(Color::Blue);

pub(super) fn fits(area: Rect) -> bool {
    area.width >= MIN_WIDTH && area.height >= MIN_HEIGHT
}

fn clip(value: &str, width: u16, tail: bool) -> String {
    let width = usize::from(width);
    if value.width() <= width {
        return value.into();
    }
    let mut left = width.saturating_sub(3);
    let mut take = |ch: &&str| match left.checked_sub(ch.width()) {
        Some(rest) => {
            left = rest;
            true
        }
        None => false,
    };
    if tail {
        let mut parts = value
            .graphemes(true)
            .rev()
            .take_while(&mut take)
            .collect::<Vec<_>>();
        parts.reverse();
        format!("...{}", parts.concat())
    } else {
        format!(
            "{}...",
            value
                .graphemes(true)
                .take_while(&mut take)
                .collect::<String>()
        )
    }
}

fn line<'a>(frame: &mut Frame, area: Rect, y: u16, content: impl Into<Line<'a>>) {
    if y < area.height {
        frame.render_widget(content.into(), Rect::new(area.x, area.y + y, area.width, 1));
    }
}

fn section(area: Rect, y: u16, height: u16) -> Rect {
    Rect::new(
        area.x,
        area.y + y,
        area.width,
        height.min(area.height.saturating_sub(y)),
    )
}

fn base(frame: &mut Frame, label: &str) -> Option<(Rect, Rect)> {
    let area = frame.area();
    if !fits(area) {
        frame.render_widget(
            Paragraph::new(
                "Redis TUI  /  跨集群在线迁移\n请放大窗口至 64 x 20 以上\n窗口缩小时任务仍会运行",
            )
            .yellow()
            .wrap(Wrap { trim: true }),
            area,
        );
        return None;
    }
    let [bar, mut body, mut footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(4),
    ])
    .areas(area);
    crate::ui::title_bar(
        frame,
        bar,
        Line::from("跨集群在线迁移").bold(),
        &format!(" {label} "),
    );
    for region in [&mut body, &mut footer] {
        region.x += 2;
        region.width -= 4;
    }
    Some((body, footer))
}

fn steps(frame: &mut Frame, area: Rect, index: usize) {
    let mut spans = Vec::new();
    for (i, text) in [" 1 源集群 ", " 2 目标集群 ", " 3 连接参数 ", " 4 确认迁移 "]
        .into_iter()
        .enumerate()
    {
        if i > 0 {
            spans.push("  ".into());
        }
        spans.push(if i == index {
            text.black().on_cyan().bold()
        } else if i < index {
            text.green()
        } else {
            text.gray()
        });
    }
    line(frame, area, 1, Line::from(spans));
}

fn keys(frame: &mut Frame, footer: Rect, items: &[(&str, &str)]) {
    let hints = items
        .iter()
        .flat_map(|(key, action)| {
            [
                Span::styled(*key, Style::new().cyan().bold()),
                Span::raw(format!(" {action}   ")),
            ]
        })
        .collect::<Vec<_>>();
    line(frame, footer, 3, Line::from(hints));
}

fn row_style(active: bool) -> Style {
    if active {
        SELECTED.bold()
    } else {
        Style::default()
    }
}

pub(super) fn picker(
    frame: &mut Frame,
    choices: &[(usize, &Profile)],
    selected: usize,
    source: Option<&Profile>,
    filter: &str,
    total: usize,
) {
    let Some((body, footer)) = base(frame, "选择连接") else {
        return;
    };
    steps(frame, body, usize::from(source.is_some()));
    if total < 2 {
        line(frame, body, 4, "需要两个不同的命名连接".yellow().bold());
        line(
            frame,
            body,
            6,
            "按 Esc 返回。连接 Redis 后按 Shift+S 保存连接。",
        );
        line(
            frame,
            body,
            7,
            "分别保存源集群和目标集群，再按 F10 打开迁移。",
        );
        keys(frame, footer, &[("Esc", "返回")]);
        return;
    }
    let prompt = if let Some(source) = source {
        format!("选择目标集群   源: {}", source.name)
    } else {
        "选择源集群   保留源库数据".into()
    };
    line(
        frame,
        body,
        3,
        Line::from(clip(&prompt, body.width, false)).bold(),
    );
    line(
        frame,
        body,
        4,
        Line::from(vec![
            "筛选  ".cyan(),
            Span::raw(if filter.is_empty() {
                "直接输入名称或地址".into()
            } else {
                clip(filter, body.width - 8, true)
            }),
        ]),
    );
    let list = section(body, 6, body.height - 6);
    let start = selected.saturating_sub(usize::from(list.height.saturating_sub(3)));
    let rows = choices
        .iter()
        .enumerate()
        .skip(start)
        .take(usize::from(list.height.saturating_sub(1)))
        .map(|(i, (_, item))| {
            let active = i == selected;
            let user = item.login().user;
            Row::new([
                Cell::from(if active { " >" } else { "" }),
                Cell::from(item.name.as_str()),
                Cell::from(item.url.as_str()),
                Cell::from(if user.is_empty() {
                    "default".into()
                } else {
                    user
                }),
            ])
            .style(row_style(active))
        });
    let table = Table::new(
        rows,
        [
            Constraint::Length(2),
            Constraint::Length((body.width / 4).min(32)),
            Constraint::Fill(1),
            Constraint::Length((body.width / 5).min(20)),
        ],
    )
    .header(
        Row::new(["", "命名连接", "Redis 地址", "ACL 用户"])
            .cyan()
            .bold(),
    );
    frame.render_widget(table, list);
    if let Some((_, item)) = choices.get(selected) {
        line(
            frame,
            footer,
            0,
            Line::from(clip(
                &format!(
                    "{}/{}   {}   {}",
                    selected + 1,
                    choices.len(),
                    item.name,
                    item.url
                ),
                footer.width,
                false,
            )),
        );
    } else {
        line(frame, body, 8, "没有匹配项，按 Ctrl+U 清空筛选".yellow());
    }
    line(
        frame,
        footer,
        1,
        if source.is_some() {
            "目标须为空且专用。仅在最终确认后写入。"
        } else {
            "Redis 7+  /  Cluster DB 0  /  私有网络直连"
        }
        .yellow(),
    );
    keys(
        frame,
        footer,
        &[
            ("Up/Down", "选择"),
            ("Enter", "下一步"),
            ("Ctrl+U", "清空"),
            ("Esc", "返回"),
        ],
    );
}

fn endpoints(frame: &mut Frame, body: Rect, settings: &Settings, y: u16) {
    for (i, (title, endpoint)) in [("源集群", &settings.source), ("目标集群", &settings.target)]
        .into_iter()
        .enumerate()
    {
        let width = (body.width / 3).min(32);
        let [label, name, url] = Layout::horizontal([
            Constraint::Length(11),
            Constraint::Length(width),
            Constraint::Fill(1),
        ])
        .areas(section(body, y + i as u16, 1));
        line(
            frame,
            label,
            0,
            if i == 0 { title.cyan() } else { title.yellow() },
        );
        line(
            frame,
            name,
            0,
            Line::from(clip(&endpoint.name, name.width - 1, false)).bold(),
        );
        line(frame, url, 0, clip(&endpoint.login.url, url.width, true));
    }
}

fn masked(value: &str) -> &'static str {
    if value.is_empty() { "" } else { "********" }
}

pub(super) fn form(frame: &mut Frame, s: &Settings, error: Option<&str>, busy: bool) {
    let Some((body, footer)) = base(frame, "只读预检") else {
        return;
    };
    steps(frame, body, 2);
    endpoints(frame, body, s, 3);
    let fields = [
        ("Docker 网络", s.network.as_str(), "必填，输入自定义网络名"),
        ("源密码", masked(&s.source.login.password), "无密码可留空"),
        ("目标密码", masked(&s.target.login.password), "无密码可留空"),
        (
            "源映射文件",
            s.source.login.cluster_map.as_str(),
            "可选，集群地址映射路径",
        ),
        (
            "目标映射文件",
            s.target.login.cluster_map.as_str(),
            "可选，集群地址映射路径",
        ),
        ("超时秒数", s.seconds.as_str(), "10 - 86400"),
    ];
    for (i, (label, value, hint)) in fields.into_iter().enumerate() {
        let focus = i == s.field && !busy;
        let y = 6 + i as u16;
        let [mark, field, text] = Layout::horizontal([
            Constraint::Length(3),
            Constraint::Length(16),
            Constraint::Fill(1),
        ])
        .areas(section(body, y, 1));
        if focus {
            frame.render_widget(Block::default().style(SELECTED), section(body, y, 1));
            line(frame, mark, 0, " >".bold());
        }
        line(frame, field, 0, Line::from(label).style(row_style(focus)));
        let mut input = clip(value, text.width - 2, true);
        if focus {
            input.push('_');
        }
        if value.is_empty() {
            input.push(' ');
            input.push_str(hint);
        }
        line(frame, text, 0, Line::from(input).style(row_style(focus)));
    }
    let user = |login: &super::Login| {
        if login.user.is_empty() {
            "default".to_owned()
        } else {
            login.user.clone()
        }
    };
    line(
        frame,
        body,
        13,
        Line::from(format!(
            "ACL 用户   源 {}     目标 {}",
            user(&s.source.login),
            user(&s.target.login)
        ))
        .cyan(),
    );
    if busy {
        line(
            frame,
            footer,
            0,
            "正在检查集群身份、槽位和目标空库...".cyan(),
        );
        keys(frame, footer, &[("Esc", "取消预检")]);
    } else {
        if let Some(error) = error {
            frame.render_widget(
                Paragraph::new(error).light_red().wrap(Wrap { trim: true }),
                section(footer, 0, 3),
            );
        } else {
            line(
                frame,
                footer,
                0,
                "请先准备 Docker 和固定版本的 RedisShake 镜像。".yellow(),
            );
            line(frame, footer, 1, "映射仅用于本机连接。密码仅本次使用。");
        }
        keys(
            frame,
            footer,
            &[
                ("Tab", "下一项"),
                ("Ctrl+U", "清空"),
                ("Enter", "预检"),
                ("Esc", "返回"),
            ],
        );
    }
}

fn confirm(frame: &mut Frame, footer: Rect, action: Confirmation, prompt: &Prompt) {
    let warning = match action {
        Confirmation::Start => "将写入目标库，源库保留。请核对方向。",
        Confirmation::Fence => "请先暂停源库写入，等在途写入完成。工具不会代为停写。",
        Confirmation::Stop => "终止后目标可能已有部分数据。请继续使用源库。",
    };
    line(frame, footer, 0, warning.yellow().bold());
    line(
        frame,
        footer,
        1,
        Line::from(vec![
            if prompt.invalid {
                "不匹配，重输 ".light_red()
            } else {
                "输入 ".into()
            },
            action.word().cyan().bold(),
            "  > ".into(),
            format!("{}_", prompt.text).white(),
        ]),
    );
    keys(
        frame,
        footer,
        &[("Enter", "确认"), ("Esc", "取消"), ("Ctrl+U", "清空")],
    );
}

pub(super) fn review(frame: &mut Frame, s: &Settings, preview: &Preview, prompt: &Prompt) {
    let Some((body, footer)) = base(frame, "尚未写入") else {
        return;
    };
    steps(frame, body, 3);
    endpoints(frame, body, s, 3);
    line(
        frame,
        body,
        6,
        "预检通过   集群独立 / 槽位完整 / 目标为空".green().bold(),
    );
    line(
        frame,
        body,
        8,
        format!(
            "源集群     {} 个主节点    {} Key",
            preview.source_primaries, preview.source_keys
        ),
    );
    line(
        frame,
        body,
        9,
        format!(
            "目标集群   {} 个主节点    {} Key",
            preview.target_primaries, preview.target_keys
        ),
    );
    line(frame, body, 10, format!("Docker     {}", s.network.trim()));
    line(
        frame,
        body,
        11,
        format!(
            "时限       {} 秒    包括等待停写和最终校验",
            s.seconds.trim()
        ),
    );
    line(
        frame,
        body,
        13,
        "同步期间源库可写。切流前需在应用侧停写。".yellow(),
    );
    confirm(frame, footer, Confirmation::Start, prompt);
}

fn duration(t: u64) -> String {
    format!("{:02}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
}

fn bytes(n: Option<u64>) -> String {
    n.map_or_else(|| "--".to_owned(), crate::ui::memory_label)
}

pub(super) fn page_size(area: Rect) -> usize {
    usize::from(area.height.saturating_sub(17)).max(1)
}

fn shards(frame: &mut Frame, body: Rect, screen: &Monitor) {
    let list = section(body, 11, body.height - 11);
    let values = &screen.progress.shards;
    if values.is_empty() {
        line(frame, list, 0, "正在等待分片数据...".gray());
        return;
    }
    let head = screen.row.saturating_sub(page_size(frame.area()) - 1);
    let rows = values.iter().enumerate().skip(head).map(|(i, s)| {
        let selected = i == screen.row;
        let behind = s
            .forwarded
            .map(|f| s.required.saturating_sub(f).max(0) as u64);
        Row::new([
            format!("{} {:03}", if selected { ">" } else { " " }, i + 1),
            if s.full {
                "完成".to_string()
            } else {
                "同步中".to_string()
            },
            s.required.to_string(),
            s.forwarded.map_or_else(|| "--".into(), |v| v.to_string()),
            bytes(behind),
        ])
        .style(row_style(selected))
    });
    frame.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(7),
                Constraint::Length(8),
                Constraint::Fill(1),
                Constraint::Fill(1),
                Constraint::Length(12),
            ],
        )
        .header(
            Row::new(["源分片", "全量", "源偏移", "已转发", "积压"])
                .cyan()
                .bold(),
        ),
        list,
    );
}

fn validation(frame: &mut Frame, body: Rect, screen: &Monitor) {
    let p = &screen.progress;
    line(frame, body, 11, "切流前校验".cyan().bold());
    let count = if p.counts_match {
        "数量一致".green()
    } else if matches!(screen.status, Status::Blocked(_)) && p.source_keys != p.target_keys {
        "数量不一致".light_red()
    } else {
        "未确认".yellow()
    };
    line(
        frame,
        body,
        12,
        Line::from(vec!["Key 总数       ".into(), count]),
    );
    let result = if matches!(screen.status, Status::Passed) {
        "校验通过".green()
    } else if screen.done() {
        "未通过".light_red()
    } else {
        "核对中".yellow()
    };
    line(
        frame,
        body,
        13,
        Line::from(vec![
            "值和过期时间   ".into(),
            result,
            format!("    已核对 {} 条", p.checked).into(),
        ]),
    );
    line(
        frame,
        body,
        14,
        "按序列化值比对，过期时间容差 1 秒。".gray(),
    );
    if matches!(screen.status, Status::Running) {
        line(
            frame,
            body,
            16,
            "同步已结束，切流完成前请保持停写。".yellow(),
        );
    }
}

pub(super) fn monitor(frame: &mut Frame, s: &Settings, preview: &Preview, screen: &Monitor) {
    let label = format!(
        "{} / {}",
        duration(screen.elapsed.as_secs()),
        duration(screen.deadline.as_secs())
    );
    let Some((body, footer)) = base(frame, &label) else {
        return;
    };
    let p = &screen.progress;
    let starting = p.phase == Phase::Starting;
    let validating = matches!(p.phase, Phase::Validating | Phase::Validated);
    endpoints(frame, body, s, 1);
    let (source, target) = if starting {
        (preview.source_keys, preview.target_keys)
    } else {
        (p.source_keys, p.target_keys)
    };
    line(
        frame,
        body,
        3,
        Line::from(vec![
            "源 ".cyan(),
            format!("{source} Key     ").into(),
            "目标 ".yellow(),
            format!("{target} Key").into(),
        ]),
    );
    let (step, status) = match p.phase {
        Phase::Starting => (0, "启动检查"),
        Phase::FullSync => (0, "全量同步"),
        Phase::Incremental => (1, "增量追平"),
        Phase::AwaitingFence => (1, "等待停写"),
        Phase::Draining => (1, "最终追平"),
        Phase::Validating => (2, "正在校验"),
        Phase::Validated => (2, "校验完成"),
    };
    let steps = [" 1 全量同步 ", " 2 增量追平 ", " 3 切流校验 "];
    let mut spans = Vec::new();
    for (i, text) in steps.into_iter().enumerate() {
        if i > 0 {
            spans.push("   ".into());
        }
        spans.push(if step == i {
            text.black().on_cyan().bold()
        } else if step > i {
            text.green()
        } else {
            text.gray()
        });
    }
    line(frame, body, 5, Line::from(spans));
    let total = preview.source_primaries;
    let width = usize::from(body.width.saturating_sub(35)).min(42);
    let filled = width * p.full_shards.min(total) / total.max(1);
    line(
        frame,
        body,
        7,
        Line::from(vec![
            "全量进度   ".into(),
            "[".gray(),
            "#".repeat(filled).green().bold(),
            "-".repeat(width - filled).gray(),
            "]".gray(),
            format!("  {}/{} 主分片完成", p.full_shards, total).into(),
        ]),
    );
    line(
        frame,
        body,
        8,
        Line::from(vec![
            "增量积压   ".into(),
            bytes(p.lag_bytes).cyan().bold(),
            "       待确认命令  ".into(),
            p.pending_entries
                .map_or_else(|| "--".to_owned(), |n| n.to_string())
                .cyan()
                .bold(),
        ]),
    );
    let flag = match &screen.status {
        Status::Running if screen.fenced && !validating => "已确认停写".yellow(),
        Status::Running => status.cyan(),
        Status::Stopping => "正在停止".yellow(),
        Status::Stopped => "已停止".yellow(),
        Status::Blocked(_) => "禁止切流".light_red(),
        Status::Passed => "校验通过".green(),
    };
    line(
        frame,
        body,
        9,
        Line::from(vec!["当前状态   ".into(), flag.bold()]),
    );
    if validating {
        validation(frame, body, screen);
    } else {
        shards(frame, body, screen);
    }
    if let Some(action) = screen.action {
        confirm(frame, footer, action, &screen.prompt);
        return;
    }
    let note = match &screen.status {
        Status::Passed => "校验通过。保持停写，手动切流后再恢复写入。".green(),
        Status::Stopped => "已停止。请继续使用源库，目标库可能已有部分数据。".yellow(),
        Status::Blocked(reason) => {
            frame.render_widget(
                Paragraph::new(format!("禁止切流  {reason}"))
                    .light_red()
                    .wrap(Wrap { trim: true }),
                section(footer, 0, 3),
            );
            keys(frame, footer, &[("Esc", "返回")]);
            return;
        }
        Status::Stopping => "正在等待复制进程退出，请勿切流。".yellow(),
        Status::Running if screen.fenced => "请保持停写，校验完成前不要切流。".yellow(),
        Status::Running if p.phase == Phase::Incremental => {
            "源库仍可写。建议等待积压降低后再暂停应用写入。".yellow()
        }
        Status::Running if screen.can_fence() => {
            "先在应用侧停写，等在途写入完成后按 v 确认。".yellow()
        }
        Status::Running if starting => "正在复核集群身份、空库和 Docker 网络。".cyan(),
        Status::Running => "源库仍可写。全量阶段完成后将自动追平增量。".cyan(),
    };
    line(frame, footer, 0, note.bold());
    if screen.done() {
        keys(frame, footer, &[("Esc", "返回")]);
    } else if screen.can_fence() {
        keys(
            frame,
            footer,
            &[
                ("v", "确认停写"),
                ("Up/Down", "查看分片"),
                ("Esc", "停止迁移"),
            ],
        );
    } else if validating && matches!(screen.status, Status::Running) {
        keys(frame, footer, &[("Esc", "停止校验")]);
    } else if !matches!(screen.status, Status::Stopping) {
        keys(
            frame,
            footer,
            &[("Up/Down", "查看分片"), ("Esc", "停止迁移")],
        );
    }
}
