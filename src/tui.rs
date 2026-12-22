use crate::db::{Current, Db, Point};
use crate::format;
use crate::model::{DAY, Pace, Provider, Window};
use crate::{history, process, service};
use anyhow::Result;
use jiff::tz::TimeZone;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Axis, Block, Chart, Dataset, GraphType, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use std::fs::File;
use std::io::IsTerminal;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::JoinHandle;
use std::time::Duration;

/// How often an open TUI fetches by itself.
const AUTO_REFRESH: i64 = 5 * 60;
/// How often it rereads the database, which the timer also writes to.
const RELOAD: i64 = 10;
/// A chart line breaks where samples are further apart than this.
const GAP: i64 = 45 * 60;
const RANGES: [(&str, i64); 3] = [("24 hours", DAY), ("7 days", 7 * DAY), ("30 days", 30 * DAY)];
/// Terminals narrower than this get a short bar, to keep the pace in view.
const WIDE: u16 = 110;
/// The trend gets the space the other columns leave, within these bounds.
const MAX_TREND: usize = 24;
const MIN_TREND: usize = 6;

struct Row {
    provider: Provider,
    window: Window,
    sampled_at: i64,
    trend: Vec<Point>,
}

struct App {
    tz: TimeZone,
    now: i64,
    providers: Vec<Current>,
    rows: Vec<Row>,
    selected: usize,
    /// The open chart's range, as an index into `RANGES`.
    chart: Option<usize>,
    points: Vec<Point>,
    fetching: usize,
    message: Option<String>,
    workers: Vec<JoinHandle<()>>,
}

impl App {
    fn new(tz: TimeZone, now: i64) -> App {
        App {
            tz,
            now,
            providers: Vec::new(),
            rows: Vec::new(),
            selected: 0,
            chart: None,
            points: Vec::new(),
            fetching: 0,
            message: None,
            workers: Vec::new(),
        }
    }

    fn load(&mut self, db: &Db) -> Result<()> {
        // The selection follows its window when rows come or go
        let selected = self.rows.get(self.selected).map(|r| (r.provider, r.window.id.clone()));
        self.providers = service::current(db)?;
        self.rows.clear();
        for c in &self.providers {
            for w in &c.windows {
                let from = self.now - w.trend_span();
                self.rows.push(Row {
                    provider: c.provider,
                    window: w.clone(),
                    sampled_at: c.succeeded_at.unwrap_or(self.now),
                    trend: db.points(c.provider, &w.id, from)?,
                });
            }
        }
        let same = |r: &Row| selected.as_ref().is_some_and(|(p, id)| r.provider == *p && r.window.id == *id);
        self.selected = self.rows.iter().position(same).unwrap_or(self.selected).min(self.rows.len().saturating_sub(1));
        self.load_points(db)
    }

    fn load_points(&mut self, db: &Db) -> Result<()> {
        self.points = match (self.chart, self.rows.get(self.selected)) {
            (Some(range), Some(row)) => {
                // The samples before the range tell of a reset at its start
                db.points(row.provider, &row.window.id, self.now - RANGES[range].1 - history::LEAD)?
            }
            _ => Vec::new(),
        };
        Ok(())
    }

    /// Returns false to quit.
    fn key(&mut self, key: KeyCode) -> bool {
        let last = self.rows.len().saturating_sub(1);
        match key {
            KeyCode::Char('q') => return false,
            KeyCode::Esc if self.chart.is_none() => return false,
            KeyCode::Esc | KeyCode::Backspace => self.chart = None,
            KeyCode::Enter if self.chart.is_some() => self.chart = None,
            KeyCode::Enter => {
                if let Some(row) = self.rows.get(self.selected) {
                    self.chart = Some(if row.window.trend_span() == DAY { 0 } else { 1 });
                }
            }
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::Right | KeyCode::Char('l') => self.chart = self.chart.map(|r| (r + 1).min(RANGES.len() - 1)),
            KeyCode::Left | KeyCode::Char('h') => self.chart = self.chart.map(|r| r.saturating_sub(1)),
            _ => {}
        }
        true
    }

    /// Whether every provider was asked so recently that a refresh would do nothing.
    fn is_fresh(&self) -> bool {
        self.providers.iter().all(|c| c.attempted_at.is_some_and(|at| self.now - at < service::MIN_INTERVAL))
    }

    fn draw(&self, frame: &mut Frame) {
        let [header, body, footer] =
            Layout::vertical([Constraint::Length(2), Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());
        let updated = match self.providers.iter().filter_map(|c| c.succeeded_at).max() {
            _ if self.fetching > 0 => "refreshing…".into(),
            Some(at) => format!("updated {} ago", format::span(self.now - at)),
            None => String::new(),
        };
        let title = Line::from(vec!["quota".bold(), "  ".into(), updated.dark_gray()]);
        frame.render_widget(title, header);
        match (self.chart, self.rows.get(self.selected)) {
            (Some(range), Some(row)) => self.draw_chart(frame, body, row, range),
            _ => self.draw_table(frame, body),
        }
        let keys = if self.chart.is_some() {
            "←/→ range  ↑/↓ window  esc back  r refresh  q quit"
        } else {
            "↑/↓ select  enter history  r refresh  q quit"
        };
        let footer_line = match &self.message {
            Some(m) => Line::from(m.as_str().yellow()),
            None => Line::from(keys.dark_gray()),
        };
        frame.render_widget(footer_line, footer);
    }

    fn draw_table(&self, frame: &mut Frame, area: Rect) {
        let label_width = self.rows.iter().map(|r| r.window.label.chars().count()).max().unwrap_or(0);
        let bar_width = if area.width < WIDE { 10 } else { 20 };
        let mut lines: Vec<Line> = Vec::new();
        let mut selected_line = 0;
        let mut index = 0;
        for c in &self.providers {
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            lines.push(Line::from(c.provider.name().bold()));
            let loading = self.fetching > 0 && c.succeeded_at.is_none() && c.error.is_none();
            if loading {
                lines.push(Line::from("  loading…".dark_gray()));
            } else if let Some(problem) = format::problem(c, self.now) {
                lines.push(Line::from(format!("  ! {problem}").red()));
            }
            for row in self.rows.iter().filter(|r| r.provider == c.provider) {
                if index == self.selected {
                    selected_line = lines.len();
                }
                lines.push(self.row_line(row, index == self.selected, label_width, bar_width, area.width as usize));
                index += 1;
            }
        }
        // A short terminal needs the line for the rows
        let mut area = area;
        if !self.rows.is_empty() && lines.len() < area.height as usize {
            let [heading, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
            frame.render_widget(heading_line(label_width, bar_width, area.width as usize), heading);
            area = rest;
        }
        // Keep the selected row in view on a short terminal. The last one also brings up what
        // is below it: the errors of providers without rows
        let height = area.height as usize;
        let mut scroll = (selected_line + 2).saturating_sub(height);
        if self.selected + 1 == self.rows.len() {
            scroll = scroll.max(lines.len().saturating_sub(height).min(selected_line));
        }
        frame.render_widget(Paragraph::new(lines).scroll((scroll as u16, 0)), area);
    }

    fn row_line(&self, row: &Row, selected: bool, label_width: usize, bar_width: usize, width: usize) -> Line<'static> {
        let w = &row.window;
        let pace = w.pace(row.sampled_at, self.now);
        let color = level(w.used, pace);
        let span_label = if w.trend_span() == DAY { "24h" } else { " 7d" };
        let mut line = Line::from(vec![
            if selected { "› ".cyan().bold() } else { "  ".into() },
            Span::from(format!("{:<label_width$}  ", w.label)),
            Span::styled(format::bar(w.used, bar_width), color),
            Span::styled(format!(" {}  ", format::percent(w.used)), Style::from(color).bold()),
            Span::from(format!("{:<20}  ", format::reset(w.resets_at, self.now, &self.tz))),
            Span::styled(format!("{:<20}  ", format::pace(pace, self.now, &self.tz)), color),
        ]);
        if let Some(room) = trend_room(width, line.width()) {
            let trend = format::sparkline(&row.trend, self.now - w.trend_span(), self.now, room);
            line.push_span(format!("{span_label} ").dark_gray());
            line.push_span(trend.cyan());
        }
        if pace == Pace::ResetPassed { line.dim() } else { line }
    }

    fn draw_chart(&self, frame: &mut Frame, area: Rect, row: &Row, range: usize) {
        let (range_name, length) = RANGES[range];
        let from = self.now - length;
        let w = &row.window;
        // As of the sample, so that a run-out time that has passed stays where it was
        let pace = match w.pace(row.sampled_at, self.now) {
            Pace::ResetPassed => Pace::ResetPassed,
            _ => w.pace(row.sampled_at, row.sampled_at),
        };
        let color = level(w.used, pace);
        let resets = history::resets(&self.points, w);
        let next_reset = w.resets_at.filter(|r| *r > self.now && !w.is_idle(row.sampled_at));

        let block = Block::bordered().title(format!(" {} {} · {range_name} ", row.provider.name(), w.label).bold());
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let legend_height = if inner.height >= 10 { 1 } else { 0 };
        let [facts, legend, plot] =
            Layout::vertical([Constraint::Length(1), Constraint::Length(legend_height), Constraint::Min(0)])
                .areas(inner);

        let mut line = Line::from(Span::styled(format!("{} used", format::percent(w.used).trim()), color).bold());
        line.push_span(match w.resets_at {
            _ if w.is_idle(row.sampled_at) => " · not started".into(),
            None => " · no reset time".into(),
            Some(at) if at <= self.now => " · reset passed".into(),
            at => format!(" · resets in {}", format::reset(at, self.now, &self.tz)),
        });
        let pace_text = match pace {
            Pace::Unknown => String::new(),
            Pace::RunsOut { at } if at <= self.now => {
                format!(" · projected to run out {}", format::clock(at, self.now, &self.tz))
            }
            _ => format!(" · {}", format::pace(pace, self.now, &self.tz)),
        };
        line.push_span(Span::styled(pace_text, color));
        if let Some(at) = resets.last() {
            line.push_span(format!(" · last reset {}", format::clock(*at, self.now, &self.tz)).dark_gray());
        }
        frame.render_widget(line, facts);

        let shown: Vec<Point> = self.points.iter().filter(|p| p.at >= from).copied().collect();
        // The future gets at most as much room as the past
        let to = next_reset.map_or(self.now, |r| r.min(self.now + length));
        let projection = projection(w, row.sampled_at, pace, from, to, plot.width as usize);
        let empty = "No samples in this range yet.";
        if shown.is_empty() && projection.is_empty() && next_reset.is_none_or(|r| r > to) {
            frame.render_widget(empty, plot);
            return;
        }

        let past: Vec<i64> = resets.into_iter().filter(|r| *r >= from).collect();
        // Resets close together would hide the rest, so they become ticks
        let top = if past.len() * 4 > plot.width as usize { 10.0 } else { 100.0 };
        let mut reset_lines: Vec<_> = past.iter().map(|r| [(*r as f64, 0.0), (*r as f64, top)]).collect();
        reset_lines.extend(next_reset.filter(|r| *r <= to).map(|r| [(r as f64, 0.0), (r as f64, 100.0)]));
        let now_line: Vec<_> = (0..=20).map(|i| (self.now as f64, f64::from(i) * 5.0)).collect();
        let used: Vec<Vec<(f64, f64)>> = shown
            .chunk_by(|a, b| b.at - a.at <= GAP && !history::was_reset(a, b))
            .map(|part| part.iter().map(|p| (p.at as f64, p.used)).collect())
            .collect();

        let mut key = vec![if shown.is_empty() { empty.into() } else { "━ used".cyan() }];
        if !projection.is_empty() {
            key.push(Span::styled("  ┄ projected", color));
        }
        if !reset_lines.is_empty() {
            key.push("  ┃ reset".magenta());
        }
        if to > self.now {
            key.push("  ┊ now".dark_gray());
        }
        frame.render_widget(Line::from(key), legend);

        let dataset = |graph, color, data| {
            Dataset::default().marker(Marker::Braille).graph_type(graph).style(Style::from(color)).data(data)
        };
        // Later ones are drawn over earlier ones
        let mut datasets: Vec<Dataset> = Vec::new();
        if to > self.now {
            datasets.push(dataset(GraphType::Scatter, Color::DarkGray, &now_line));
        }
        datasets.extend(reset_lines.iter().map(|l| dataset(GraphType::Line, Color::Magenta, l)));
        datasets.push(dataset(GraphType::Scatter, color, &projection));
        datasets.extend(used.iter().map(|part| dataset(GraphType::Line, Color::Cyan, part)));

        let label = |at| if at == self.now { "now".into() } else { format::clock(at, self.now, &self.tz) };
        let chart = Chart::new(datasets)
            .x_axis(
                Axis::default()
                    .bounds([from as f64, to as f64])
                    .labels([label(from), label(from + (to - from) / 2), label(to)])
                    .style(Color::DarkGray),
            )
            .y_axis(Axis::default().bounds([0.0, 100.0]).labels(["0%", "50%", "100%"]).style(Color::DarkGray));
        frame.render_widget(chart, plot);
    }
}

/// `count` points along the line from the last sample to where its pace leads, between `from`
/// and `to`.
fn projection(window: &Window, sampled_at: i64, pace: Pace, from: i64, to: i64, count: usize) -> Vec<(f64, f64)> {
    let (end, level) = match (pace, window.resets_at) {
        (Pace::Ok { projected_percent }, Some(reset)) => (reset, projected_percent),
        (Pace::RunsOut { at }, _) => (at, 100.0),
        _ => return Vec::new(),
    };
    let (start, end) = (sampled_at as f64, (end as f64).max(sampled_at as f64 + 1.0));
    let (first, last) = (start.max(from as f64), end.min(to as f64));
    if first > last {
        return Vec::new();
    }
    (0..=count)
        .map(|i| {
            let at = first + (last - first) * i as f64 / count.max(1) as f64;
            (at, window.used + (level - window.used) * (at - start) / (end - start))
        })
        .collect()
}

/// The width left for a trend after the other columns and its label, if it is enough.
fn trend_room(width: usize, taken: usize) -> Option<usize> {
    let room = width.saturating_sub(taken + "24h ".len()).min(MAX_TREND);
    (room >= MIN_TREND).then_some(room)
}

/// Column names, in the widths of `row_line`.
fn heading_line(label_width: usize, bar_width: usize, width: usize) -> Line<'static> {
    let used_width = bar_width + 6;
    let mut text = format!("  {:<label_width$}  {:<used_width$}  {:<20}  {:<20}  ", "", "Used", "Resets in", "Pace");
    if trend_room(width, text.chars().count()).is_some() {
        text.push_str("Trend");
    }
    Line::from(text.dark_gray())
}

fn level(used: f64, pace: Pace) -> Color {
    match pace {
        Pace::ResetPassed => Color::DarkGray,
        Pace::Exhausted => Color::Red,
        _ if used >= 90.0 => Color::Red,
        Pace::RunsOut { .. } => Color::Yellow,
        _ if used >= 75.0 => Color::Yellow,
        _ => Color::Green,
    }
}

fn start_refresh(app: &mut App, path: &Path, done: &Sender<Result<()>>) {
    app.fetching = Provider::ALL.len();
    app.workers.retain(|w| !w.is_finished());
    for provider in Provider::ALL {
        let (path, done) = (path.to_owned(), done.clone());
        app.workers.push(std::thread::spawn(move || {
            let result = std::panic::catch_unwind(|| service::refresh(&path, provider))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("the {} fetch crashed", provider.id())));
            let _ = done.send(result);
        }));
    }
}

/// Ends the program when its terminal is gone. The event loop cannot: crossterm then reads
/// forever, at full speed.
fn exit_without_terminal() {
    // The same choice as crossterm's
    let tty = if std::io::stdin().is_terminal() { None } else { File::open("/dev/tty").ok() };
    let gone = move || !tty.as_ref().map_or_else(|| std::io::stdin().is_terminal(), |t| t.is_terminal());
    if gone() {
        return;
    }
    std::thread::spawn(move || {
        while !gone() {
            std::thread::sleep(Duration::from_millis(500));
        }
        process::cancel_all();
        // For the fetches to save that they were interrupted
        std::thread::sleep(Duration::from_secs(1));
        std::process::exit(130);
    });
}

pub fn run(path: &Path, tz: TimeZone) -> Result<()> {
    // Database trouble shows as a normal error, before the terminal changes
    let db = Db::open(path)?;
    let mut app = App::new(tz, service::now());
    app.load(&db)?;
    let mut terminal = ratatui::try_init()?;
    exit_without_terminal();
    let (tx, rx) = mpsc::channel();
    let result = event_loop(&mut terminal, &mut app, &db, path, &tx, &rx);
    let restored = ratatui::try_restore();
    // Provider CLIs would outlive the TUI otherwise
    process::cancel_all();
    for worker in app.workers {
        let _ = worker.join();
    }
    restored?;
    result
}

fn event_loop(
    terminal: &mut DefaultTerminal,
    app: &mut App,
    db: &Db,
    path: &Path,
    tx: &Sender<Result<()>>,
    rx: &Receiver<Result<()>>,
) -> Result<()> {
    start_refresh(app, path, tx);
    let mut refreshed_at = app.now;
    let mut loaded_at = app.now;
    loop {
        if process::cancelled() {
            return Ok(());
        }
        app.now = service::now();
        while let Ok(result) = rx.try_recv() {
            app.fetching -= 1;
            if let Err(e) = result {
                app.message = Some(format!("{e:#}"));
            }
            app.load(db)?;
            loaded_at = app.now;
        }
        if app.fetching == 0 && app.now - refreshed_at >= AUTO_REFRESH {
            start_refresh(app, path, tx);
            refreshed_at = app.now;
        }
        if app.now - loaded_at >= RELOAD {
            app.load(db)?;
            loaded_at = app.now;
        }
        terminal.draw(|f| app.draw(f))?;

        if !event::poll(Duration::from_millis(250))? {
            continue;
        }
        let Event::Key(key) = event::read()? else { continue };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        app.message = None;
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Ok(());
        }
        if key.code == KeyCode::Char('r') {
            if app.fetching > 0 {
                continue;
            }
            if app.is_fresh() {
                app.message =
                    Some(format!("Already fresh; providers are asked at most every {}s", service::MIN_INTERVAL));
            } else {
                start_refresh(app, path, tx);
                refreshed_at = app.now;
            }
            continue;
        }
        if !app.key(key.code) {
            return Ok(());
        }
        app.load_points(db)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::{memory, record, week};
    use crate::providers::FetchError;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn screen(app: &App) -> String {
        screen_of(app, 110, 20)
    }

    fn screen_of(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn the_projection_follows_the_pace_and_ends_at_the_edge() {
        let line = |used, sampled_at, to| {
            let w = week(used);
            projection(&w, sampled_at, w.pace(sampled_at, sampled_at), 0, to, 10)
        };
        let reset = week(0.0).resets_at.unwrap();
        let half = reset - 7 * DAY / 2;
        assert_eq!(line(30.0, half, reset).last(), Some(&(reset as f64, 60.0)));
        assert_eq!(line(30.0, half, half + 7 * DAY / 4).last(), Some(&((half + 7 * DAY / 4) as f64, 45.0)));
        let (at, level) = *line(80.0, half, reset).last().unwrap();
        assert!(at < reset as f64 && level == 100.0, "stops where the quota runs out");
        let w = week(30.0);
        let late = projection(&w, half, w.pace(half, half), half + 7 * DAY / 4, reset, 10);
        assert_eq!(late.first(), Some(&((half + 7 * DAY / 4) as f64, 45.0)), "starts with the range");
        assert!(line(100.0, half, reset).is_empty() && line(5.0, reset - 7 * DAY + 60, reset).is_empty());
    }

    #[test]
    fn shows_rows_and_failures_and_opens_the_chart() {
        let mut db = memory();
        let now = 800_000;
        record(&mut db, Provider::Claude, now - 600, Ok(vec![week(20.0)]));
        record(&mut db, Provider::Claude, now, Ok(vec![week(40.0)]));
        record(&mut db, Provider::Codex, now, Err(FetchError { message: "login required".into(), raw: None }));

        let mut app = App::new(TimeZone::UTC, now);
        app.load(&db).unwrap();
        let table = screen(&app);
        assert!(table.contains("› Week") && table.contains(" 40%"), "{table}");
        assert!(table.contains("! login required") && table.contains("! no data yet"), "{table}");

        for width in [85, 95, 110, 130] {
            let row = screen_of(&app, width, 20).lines().find(|l| l.contains('›')).unwrap().to_owned();
            assert!(row.contains('▄') || !row.contains("7d"), "the newest sample is cut off at {width}: {row}");
        }

        // Each name starts where its column does
        let column = |text: &str, part: &str| {
            let line = table.lines().find(|l| l.contains(text)).unwrap();
            line[..line.find(part).unwrap()].chars().count()
        };
        assert_eq!(column("Resets in", "Used"), column("› Week", "█"), "{table}");
        assert_eq!(column("Resets in", "Resets in"), column("› Week", "1d 3h"), "{table}");
        assert_eq!(column("Resets in", "Trend"), column("› Week", " 7d "), "{table}");

        let short = screen_of(&app, 110, 10);
        assert!(short.contains("› Week") && short.contains("! no data yet"), "{short}");

        assert!(app.key(KeyCode::Enter));
        app.load_points(&db).unwrap();
        let chart = screen(&app);
        assert!(chart.contains("Claude Week · 7 days") && chart.contains("100%"), "{chart}");
        let facts = chart.lines().find(|l| l.contains("40% used")).unwrap();
        assert!(facts.contains("resets in 1d 3h") && facts.contains("48% at reset"), "{chart}");
        assert!(chart.contains("projected") && chart.contains("┃ reset"), "{chart}");
        for (width, height) in [(20, 5), (3, 3), (110, 9)] {
            screen_of(&app, width, height);
        }

        // The time stays where the last sample put it when no newer one comes
        record(&mut db, Provider::Claude, now + 60, Ok(vec![week(90.0)]));
        app.now = now + 80_000;
        app.load(&db).unwrap();
        let chart = screen(&app);
        assert!(chart.contains("projected to run out Sat 21:49"), "{chart}");

        // Without a sample in the last 24 hours, what is ahead still shows
        record(&mut db, Provider::Claude, now + 120, Ok(vec![week(45.0)]));
        app.now = now + 95_000;
        app.load(&db).unwrap();
        app.key(KeyCode::Left);
        app.load_points(&db).unwrap();
        let chart = screen(&app);
        assert!(chart.contains("24 hours") && chart.contains("No samples in this range yet."), "{chart}");
        assert!(chart.contains("projected") && chart.contains("┃ reset"), "{chart}");
        assert!(app.key(KeyCode::Esc), "esc closes the chart first");
        assert!(!app.key(KeyCode::Esc));
    }
}
