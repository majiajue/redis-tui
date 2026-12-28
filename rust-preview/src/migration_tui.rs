//! Full-screen migration workflow. The caller's Redis session stays untouched.
mod view;

use std::time::Duration;

use anyhow::{Result, ensure};
use crossterm::event::{Event, EventStream, KeyCode as Key, KeyEvent, KeyEventKind};
use futures_util::StreamExt;
use ratatui::DefaultTerminal;
use tokio::time::{Instant, sleep};

use crate::{
    App, Input, Outcome, Screen, apply_input,
    cluster_migration::{self, Control, Phase, Preview, Progress},
    edit_input, is_interrupt,
    profiles::{self, Login, Profile},
    redis_scan::display_bytes,
};

pub fn opens(app: &App, key: KeyEvent) -> bool {
    key.kind == KeyEventKind::Press && key.code == Key::F(10) && available(app)
}

pub fn available(app: &App) -> bool {
    app.prompt.is_none()
        && app.linked_export.is_none()
        && app.replay.is_none()
        && matches!(
            app.screen,
            Screen::Login | Screen::Profiles | Screen::Ranking | Screen::Health
        )
}

struct Endpoint {
    name: String,
    login: Login,
}

impl From<&Profile> for Endpoint {
    fn from(profile: &Profile) -> Self {
        Self {
            name: profile.name.clone(),
            login: profile.login(),
        }
    }
}

struct Settings {
    source: Endpoint,
    target: Endpoint,
    network: String,
    seconds: String,
    field: usize,
}

impl Settings {
    fn new(source: &Profile, target: &Profile) -> Self {
        Self {
            source: source.into(),
            target: target.into(),
            network: String::new(),
            seconds: "1800".into(),
            field: 0,
        }
    }

    fn edit(&mut self, input: Input<'_>) {
        let value = match self.field {
            0 => &mut self.network,
            1 => &mut self.source.login.password,
            2 => &mut self.target.login.password,
            3 => &mut self.source.login.cluster_map,
            4 => &mut self.target.login.cluster_map,
            _ => &mut self.seconds,
        };
        apply_input(value, input);
    }

    fn deadline(&self) -> Result<Duration> {
        cluster_migration::check_network(self.network.trim())?;
        let seconds = self.seconds.trim().parse::<u64>().unwrap_or(0);
        ensure!((10..=86400).contains(&seconds), "超时须为 10 到 86400 秒");
        Ok(Duration::from_secs(seconds))
    }

    fn error(&self, error: anyhow::Error) -> String {
        let mut message = format!("{error:#}");
        for endpoint in [&self.source, &self.target] {
            let secret = &endpoint.login.password;
            if !secret.is_empty() {
                message = message.replace(secret, "******");
            }
        }
        display_bytes(message.as_bytes())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Confirmation {
    Start,
    Fence,
    Stop,
}

impl Confirmation {
    fn word(self) -> &'static str {
        match self {
            Self::Start => "MIGRATE",
            Self::Fence => "WRITES FENCED",
            Self::Stop => "STOP",
        }
    }
}

#[derive(Default)]
struct Prompt {
    text: String,
    invalid: bool,
}

impl Prompt {
    // Confirmation requires an explicit Enter. A paste event cannot submit it.
    fn confirmed(&mut self, key: KeyEvent, action: Confirmation) -> bool {
        if key.code == Key::Enter {
            let ok = self.text == action.word();
            self.text.clear();
            self.invalid = !ok;
            return ok;
        }
        if let Some(input) = edit_input(key) {
            self.invalid = false;
            if self.text.len() < 32 || matches!(input, Input::Clear | Input::Backspace) {
                apply_input(&mut self.text, input);
            }
        }
        false
    }
}

async fn choose(
    terminal: &mut DefaultTerminal,
    events: &mut EventStream,
    profiles: &[Profile],
    source: Option<usize>,
    preferred: usize,
) -> Result<Outcome<usize>> {
    let mut filter = String::new();
    let mut selected = preferred;
    loop {
        let choices: Vec<_> = profiles
            .iter()
            .enumerate()
            .filter(|(i, item)| {
                Some(*i) != source
                    && (filter.is_empty()
                        || item.name.to_lowercase().contains(&filter)
                        || item.url.to_lowercase().contains(&filter))
            })
            .collect();
        selected = selected.min(choices.len().saturating_sub(1));
        let area = terminal
            .draw(|frame| {
                view::picker(
                    frame,
                    &choices,
                    selected,
                    source.map(|i| &profiles[i]),
                    &filter,
                    profiles.len(),
                )
            })?
            .area;
        let page = usize::from(area.height.saturating_sub(10)).max(1);
        let input = match events.next().await.transpose()? {
            None => return Ok(Outcome::Quit),
            Some(Event::Key(key)) if key.kind != KeyEventKind::Release => match key.code {
                _ if is_interrupt(key) => return Ok(Outcome::Quit),
                Key::Esc => return Ok(Outcome::Cancelled),
                Key::Enter if profiles.len() >= 2 && !choices.is_empty() => {
                    return Ok(Outcome::Done(choices[selected].0));
                }
                Key::Up | Key::Down | Key::Home | Key::End | Key::PageUp | Key::PageDown => {
                    selected = move_row(key.code, selected, page, choices.len());
                    continue;
                }
                _ => edit_input(key),
            },
            Some(Event::Paste(ref text)) => {
                apply_input(&mut filter, Input::Paste(text));
                filter = filter.to_lowercase();
                selected = 0;
                continue;
            }
            _ => continue,
        };
        if let Some(input) = input {
            apply_input(&mut filter, input);
            filter = filter.to_lowercase();
            selected = 0;
        }
    }
}

fn move_row(key: Key, current: usize, page: usize, count: usize) -> usize {
    let last = count.saturating_sub(1);
    match key {
        Key::Up => current.saturating_sub(1),
        Key::Down => current.saturating_add(1),
        Key::PageUp => current.saturating_sub(page),
        Key::PageDown => current.saturating_add(page),
        Key::Home => 0,
        Key::End => last,
        _ => current,
    }
    .min(last)
}

async fn check(
    terminal: &mut DefaultTerminal,
    events: &mut EventStream,
    settings: &Settings,
) -> Result<Outcome<Result<Preview>>> {
    let future = cluster_migration::preflight(&settings.source.login, &settings.target.login);
    tokio::pin!(future);
    loop {
        terminal.draw(|f| view::form(f, settings, None, true))?;
        tokio::select! {
            result = &mut future => return Ok(Outcome::Done(result)),
            event = events.next() => match event.transpose()? {
                None => return Ok(Outcome::Quit),
                Some(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                    if is_interrupt(key) { return Ok(Outcome::Quit); }
                    if key.code == Key::Esc { return Ok(Outcome::Cancelled); }
                }
                _ => {}
            }
        }
    }
}

async fn configure(
    terminal: &mut DefaultTerminal,
    events: &mut EventStream,
    settings: &mut Settings,
) -> Result<Outcome<(Preview, Duration)>> {
    let mut error = None;
    let mut review = None;
    let mut prompt = Prompt::default();
    loop {
        let area = terminal
            .draw(|f| match &review {
                Some((preview, _)) => view::review(f, settings, preview, &prompt),
                None => view::form(f, settings, error.as_deref(), false),
            })?
            .area;
        let event = events.next().await.transpose()?;
        let key = match event {
            None => return Ok(Outcome::Quit),
            Some(Event::Key(key)) if key.kind != KeyEventKind::Release => key,
            Some(Event::Paste(text)) if review.is_none() => {
                settings.edit(Input::Paste(&text));
                error = None;
                continue;
            }
            _ => continue,
        };
        if is_interrupt(key) {
            return Ok(Outcome::Quit);
        }
        if review.is_some() {
            if key.code == Key::Esc {
                review = None;
                prompt = Prompt::default();
            } else if view::fits(area)
                && prompt.confirmed(key, Confirmation::Start)
                && let Some(plan) = review.take()
            {
                return Ok(Outcome::Done(plan));
            }
            continue;
        }
        error = None;
        match key.code {
            Key::Esc => return Ok(Outcome::Cancelled),
            Key::Tab | Key::Down => settings.field = (settings.field + 1) % 6,
            Key::BackTab | Key::Up => settings.field = (settings.field + 5) % 6,
            Key::Enter if view::fits(area) => {
                let deadline = match settings.deadline() {
                    Ok(deadline) => deadline,
                    Err(err) => {
                        error = Some(err.to_string());
                        continue;
                    }
                };
                match check(terminal, events, settings).await? {
                    Outcome::Quit => return Ok(Outcome::Quit),
                    Outcome::Cancelled => {}
                    Outcome::Done(Err(err)) => error = Some(settings.error(err)),
                    Outcome::Done(Ok(preview)) => review = Some((preview, deadline)),
                }
            }
            _ => {
                if let Some(input) = edit_input(key) {
                    settings.edit(input);
                }
            }
        }
    }
}

pub async fn open(
    terminal: &mut DefaultTerminal,
    events: &mut EventStream,
    app: &mut App,
) -> Result<Outcome<()>> {
    let profiles = match profiles::list() {
        Ok(profiles) => profiles,
        Err(err) => {
            app.fail(err);
            return Ok(Outcome::Cancelled);
        }
    };
    let preferred = if app.screen == Screen::Profiles {
        app.profiles.get(app.profile_index).map(|item| &item.name)
    } else {
        app.connection
            .as_ref()
            .and_then(|conn| conn.profile.as_ref())
            .or(app.form.profile.as_ref())
    };
    let mut source = profiles
        .iter()
        .position(|item| Some(&item.name) == preferred)
        .unwrap_or(0);
    loop {
        source = match choose(terminal, events, &profiles, None, source).await? {
            Outcome::Done(index) => index,
            Outcome::Quit => return Ok(Outcome::Quit),
            Outcome::Cancelled => return Ok(Outcome::Cancelled),
        };
        let mut target_row = 0;
        loop {
            let target = match choose(terminal, events, &profiles, Some(source), target_row).await?
            {
                Outcome::Done(index) => index,
                Outcome::Quit => return Ok(Outcome::Quit),
                Outcome::Cancelled => break,
            };
            target_row = if target > source { target - 1 } else { target };
            let mut settings = Settings::new(&profiles[source], &profiles[target]);
            match configure(terminal, events, &mut settings).await? {
                Outcome::Quit => return Ok(Outcome::Quit),
                Outcome::Cancelled => continue,
                Outcome::Done((preview, deadline)) => {
                    return monitor(terminal, events, settings, preview, deadline).await;
                }
            }
        }
    }
}

#[derive(Default)]
enum Status {
    #[default]
    Running,
    Stopping,
    Stopped,
    Blocked(String),
    Passed,
}

#[derive(Default)]
struct Monitor {
    progress: Progress,
    status: Status,
    action: Option<Confirmation>,
    prompt: Prompt,
    fenced: bool,
    row: usize,
    elapsed: Duration,
    deadline: Duration,
}

impl Monitor {
    fn done(&self) -> bool {
        matches!(
            self.status,
            Status::Passed | Status::Stopped | Status::Blocked(_)
        )
    }

    fn can_fence(&self) -> bool {
        !self.fenced
            && matches!(
                self.progress.phase,
                Phase::Incremental | Phase::AwaitingFence
            )
            && matches!(self.status, Status::Running)
    }

    fn key(&mut self, key: KeyEvent, control: &Control, area: ratatui::layout::Rect) -> bool {
        if self.done() {
            if matches!(key.code, Key::Esc | Key::Char('q') | Key::Enter) {
                return true;
            }
        } else if matches!(self.status, Status::Stopping) {
            return false;
        } else if let Some(action) = self.action {
            if key.code == Key::Esc {
                self.action = None;
            } else if view::fits(area) && self.prompt.confirmed(key, action) {
                self.action = None;
                match action {
                    Confirmation::Fence if self.can_fence() => {
                        control.confirm_fence();
                        self.fenced = true;
                    }
                    Confirmation::Stop => {
                        control.cancel();
                        self.status = Status::Stopping;
                    }
                    _ => {}
                }
            }
            return false;
        } else {
            self.prompt = Prompt::default();
            match key.code {
                Key::Esc | Key::Char('q') => self.action = Some(Confirmation::Stop),
                Key::Char('v') if self.can_fence() => self.action = Some(Confirmation::Fence),
                _ => {}
            }
        }
        self.row = move_row(
            key.code,
            self.row,
            view::page_size(area),
            self.progress.shards.len(),
        );
        false
    }
}

async fn monitor(
    terminal: &mut DefaultTerminal,
    events: &mut EventStream,
    settings: Settings,
    preview: Preview,
    deadline: Duration,
) -> Result<Outcome<()>> {
    let (control, mut updates) = Control::new();
    let run = preview.start(
        &settings.source.login,
        &settings.target.login,
        settings.network.trim(),
        deadline,
        control.clone(),
    );
    tokio::pin!(run);
    let started = Instant::now();
    let mut screen = Monitor {
        deadline,
        ..Monitor::default()
    };
    loop {
        if !screen.done() {
            screen.elapsed = started.elapsed();
        }
        screen.progress = updates.borrow_and_update().clone();
        let area = terminal
            .draw(|f| view::monitor(f, &settings, &preview, &screen))?
            .area;
        // Never drop a running writer on Esc or Ctrl+C. The engine acknowledges
        // shutdown only after removing its own container.
        let event = tokio::select! {
            result = &mut run, if !screen.done() => {
                screen.status = match result {
                    Ok(()) => Status::Passed,
                    Err(err) if cluster_migration::interrupted(&err) => Status::Stopped,
                    Err(err) => Status::Blocked(settings.error(err)),
                };
                screen.action = None;
                screen.elapsed = started.elapsed();
                continue;
            }
            _ = updates.changed(), if !screen.done() => continue,
            () = sleep(Duration::from_secs(1)), if !screen.done() => continue,
            event = events.next() => event.transpose(),
        };
        match event {
            Ok(Some(Event::Key(key)))
                if key.kind != KeyEventKind::Release && !is_interrupt(key) =>
            {
                if screen.key(key, &control, area) {
                    return Ok(Outcome::Done(()));
                }
            }
            Ok(Some(Event::Key(key))) if key.kind == KeyEventKind::Release => {}
            Ok(Some(Event::Key(_))) | Ok(None) | Err(_) => {
                if !screen.done() {
                    control.cancel();
                    let _ = run.await;
                }
                event?;
                return Ok(Outcome::Quit);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster_migration::Shard;
    use ratatui::{Frame, Terminal, backend::TestBackend, style::Color};

    fn settings() -> Settings {
        let endpoint = |name: &str, host: &str| Endpoint {
            name: name.into(),
            login: Login {
                url: format!("redis://{host}:6379"),
                password: format!("secret-{host}"),
                ..Login::default()
            },
        };
        Settings {
            source: endpoint("订单库 A", "orders-a"),
            target: endpoint("订单库 B", "orders-b"),
            network: "redis-test".into(),
            seconds: "1800".into(),
            field: 2,
        }
    }

    fn rendered(width: u16, height: u16, draw: impl FnOnce(&mut Frame)) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(draw).unwrap();
        let buf = terminal.backend().buffer();
        if view::fits(buf.area) {
            assert_eq!(
                (buf[(1, 0)].fg, buf[(1, 0)].bg),
                (Color::Black, Color::Cyan)
            );
        }
        buf.content()
            .iter()
            .flat_map(|cell| cell.symbol().chars())
            .filter(|c| !c.is_whitespace())
            .collect()
    }

    #[test]
    fn console_keeps_confirmations_visible_and_secrets_hidden() {
        let settings = settings();
        let preview = Preview::sample(3, 3, 999);
        for (w, h) in [(64, 20), (80, 25), (110, 30)] {
            let form = rendered(w, h, |f| view::form(f, &settings, None, false));
            assert!(!form.contains("secret"));
            assert_eq!(form.matches("********").count(), 2);
            assert!(form.contains("Enter预检"));
            let review = rendered(w, h, |f| {
                view::review(f, &settings, &preview, &Prompt::default())
            });
            for expected in ["订单库A", "订单库B", "MIGRATE", "Esc取消", "预检通过"] {
                assert!(review.contains(expected), "{expected}: {review}");
            }
            assert!(!review.contains("secret"));
        }
        let message = settings.error(anyhow::anyhow!("invalid secret-orders-b"));
        assert!(!message.contains("secret"));
    }

    #[test]
    fn lag_and_shard_selection_are_independent_of_cutover_readiness() {
        let settings = settings();
        let preview = Preview::sample(12, 3, 999);
        let mut state = Monitor {
            progress: Progress {
                phase: Phase::Incremental,
                full_shards: 12,
                shards: vec![
                    Shard {
                        full: true,
                        required: 3096,
                        forwarded: Some(1048)
                    };
                    12
                ],
                lag_bytes: Some(24576),
                pending_entries: Some(6),
                ..Progress::default()
            },
            row: 11,
            ..Monitor::default()
        };
        for (w, h) in [(64, 20), (80, 25), (110, 30)] {
            let live = rendered(w, h, |f| view::monitor(f, &settings, &preview, &state));
            for expected in [
                "12/12主分片完成",
                "24.0KiB",
                "待确认命令6",
                ">012",
                "v确认停写",
            ] {
                assert!(live.contains(expected), "{expected}: {live}");
            }
            assert!(!live.contains("校验通过"));
        }
        state.progress.phase = Phase::Validating;
        state.progress.counts_match = true;
        state.status = Status::Blocked("源与目标存在值差异".into());
        let blocked = rendered(80, 25, |f| view::monitor(f, &settings, &preview, &state));
        assert!(
            blocked.contains("数量一致")
                && blocked.contains("禁止切流")
                && blocked.contains("值差异")
        );
        assert!(!blocked.contains("校验通过") && !blocked.contains("手动切流"));
    }

    #[test]
    fn resize_cannot_hide_a_confirmation_and_accept_it() {
        let (control, _events) = Control::new();
        let mut state = Monitor::default();
        let area = ratatui::layout::Rect::new(0, 0, 80, 25);
        state.key(Key::Char('v').into(), &control, area);
        assert!(state.action.is_none());
        state.key(Key::Esc.into(), &control, area);
        for ch in "STOP".chars() {
            state.key(Key::Char(ch).into(), &control, area);
        }
        let small = ratatui::layout::Rect::new(0, 0, 45, 10);
        state.key(Key::Enter.into(), &control, small);
        assert!(matches!(state.status, Status::Running));
        state.key(Key::Esc.into(), &control, area);
        assert!(state.action.is_none());
    }
}
