//! The whole-upload progress view: one total, one row per planned file, and
//! the per-connection rows that the segmented file expands into.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use serde::Serialize;

use super::report::UploadUnit;
use crate::error::UksftaError;
use crate::util::human_size;

/// How often the plain writer prints one line.
const PLAIN_INTERVAL: Duration = Duration::from_secs(5);
/// How often one `progress` event reaches standard error.
const JSON_INTERVAL: Duration = Duration::from_secs(1);
/// How old the oldest sample the total rate may use.
const RATE_WINDOW: Duration = Duration::from_secs(10);
/// The shortest window worth a rate of its own. Below it, the whole-run
/// average is the better sample.
const RATE_MIN_SPAN: Duration = Duration::from_secs(2);
/// The newest samples kept, so a long run cannot grow the history.
const RATE_SAMPLES: usize = 256;
/// A row that has not started yet.
const NOT_STARTED: u64 = u64::MAX;
/// What the total row spends outside its bar and its rate text.
const TOTAL_FIXED: usize = 51;
/// The room the total row gives its rate and ETA text.
const TOTAL_MESSAGE: usize = 21;
/// The widest bar the total row asks for.
const TOTAL_BAR_MAX: usize = 32;
/// The narrowest bar the total row keeps.
const TOTAL_BAR_MIN: usize = 8;

/// The total row's template for a terminal of `terminal` columns. The bar
/// and the rate text share what the fixed columns leave.
fn total_template(terminal: usize) -> String {
    let (bar, _) = total_columns(terminal);
    format!(
        "{{spinner}} total {{bar:{bar}}} {{percent:>3}}% {{bytes:>9}}/{{total_bytes:<9}} \
         {{msg}} elapsed {{elapsed_precise}}"
    )
}

/// The total row's bar and rate-text widths for a terminal.
fn total_columns(terminal: usize) -> (usize, usize) {
    let message = TOTAL_MESSAGE
        .min(terminal.saturating_sub(TOTAL_FIXED + TOTAL_BAR_MIN))
        .max(MIN_MESSAGE);
    let bar = terminal
        .saturating_sub(TOTAL_FIXED + message)
        .clamp(TOTAL_BAR_MIN, TOTAL_BAR_MAX);
    (bar, message)
}

/// The total row's rate and ETA text. Nothing is measured until a sample
/// exists, so the row says so rather than printing a zero as a measurement.
fn total_message(rate: f64, eta: Option<Duration>, width: usize) -> String {
    if rate <= 0.0 {
        return format!("{:<width$}", "--  ETA --:--");
    }
    let rate = if rate >= 10_000_000.0 {
        format!("{:.1} MB/s", rate / 1_000_000.0)
    } else {
        format!("{:.2} MB/s", rate / 1_000_000.0)
    };
    let eta = eta.map_or_else(
        || "--:--".to_string(),
        |eta| crate::investigate::format_elapsed(eta.as_secs()),
    );
    format!(
        "{:<width$}",
        format!("{rate}  ETA {eta}"),
        width = TOTAL_MESSAGE
    )
}

/// Where the progress output goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// No progress output.
    Off,
    /// The whole-upload view on the terminal.
    Terminal,
    /// One plain line every five seconds.
    Plain,
    /// One JSON object per line on standard error.
    Json,
}

impl Mode {
    pub fn is_on(self) -> bool {
        !matches!(self, Mode::Off)
    }
}

/// Pick the mode from the flags and the terminal.
pub fn resolve(requested: bool, progress_json: bool, stderr_is_terminal: bool) -> Mode {
    if progress_json {
        Mode::Json
    } else if !requested {
        Mode::Off
    } else if stderr_is_terminal {
        Mode::Terminal
    } else {
        Mode::Plain
    }
}

/// The fallback line for a segmented failure that the whole-file path takes.
pub fn fallback_line(error: &UksftaError) -> String {
    let kind = match error {
        UksftaError::Input(_) => "Input",
        UksftaError::Parse(_) => "Parse",
        UksftaError::Check(_) => "Check",
        UksftaError::Auth(_) => "Auth",
        UksftaError::Locked(_) => "Locked",
        UksftaError::Io(_) => "Io",
    };
    format!("segment: not used: {kind}: {error}; using the whole-file path")
}

/// The whole percentage, rounded to the nearest point.
fn percent_of(done: u64, total: u64) -> u64 {
    (done.saturating_mul(100).saturating_add(total / 2))
        .checked_div(total)
        .map_or(100, |value| value.min(100))
}

/// One plain line for a non-terminal stream.
pub fn plain_line(done: u64, total: u64, elapsed: Duration, eta: Option<Duration>) -> String {
    let percent = percent_of(done, total);
    let seconds = elapsed.as_secs_f64().max(f64::EPSILON);
    let rate = done as f64 / seconds / 1_000_000.0;
    let eta = eta.map_or_else(|| "--:--".to_string(), clock);
    format!(
        "progress {percent}% {:.1}/{:.1} MB {rate:.1} MB/s elapsed {} ETA {eta}",
        done as f64 / 1_000_000.0,
        total as f64 / 1_000_000.0,
        clock(elapsed)
    )
}

fn clock(duration: Duration) -> String {
    let seconds = duration.as_secs();
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

/// The word one row starts with. A row that is in flight without byte
/// feedback is sending, not uploading: the view has no percentage to show.
fn row_label(state: State, feedback: bool) -> &'static str {
    match (state, feedback) {
        (State::Waiting, _) => "waiting",
        (State::Uploading, true) => "uploading",
        (State::Uploading, false) => "sending",
        (State::Done, _) => "done",
    }
}

/// How wide one row may be, and how that width is shared. The message
/// column is sized from the longest row in the plan and the terminal, so a
/// name is only shortened when the terminal is genuinely too narrow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowLayout {
    message: usize,
    bar: usize,
}

impl RowLayout {
    /// Build from the plan's names and sizes for a terminal of `terminal`
    /// columns. The message keeps its full width first, then the bar gives
    /// way, so the numbers never run into the name.
    fn new(rows: &[(String, u64)], terminal: usize) -> Self {
        let longest = rows
            .iter()
            .map(|(name, size)| {
                name.chars().count() + 2 + human_size(*size).len() + 2 + SECONDS_COL
            })
            .max()
            .unwrap_or(MIN_MESSAGE)
            .max(MIN_MESSAGE);
        let mut bar = BAR_WANTED;
        let mut message = longest;
        if message + bar + ROW_FIXED > terminal {
            message = terminal.saturating_sub(bar + ROW_FIXED).max(MIN_MESSAGE);
        }
        if message + bar + ROW_FIXED > terminal {
            bar = terminal.saturating_sub(message + ROW_FIXED).max(BAR_MIN);
        }
        Self { message, bar }
    }

    /// The template one row uses. Only a row with byte feedback can show a
    /// percentage and a clock, so only that template names them.
    fn template(&self, feedback: bool) -> String {
        if feedback {
            format!(
                "{{prefix:>9}} {{msg}} {{bar:{}}} {{percent:>3}}% {{eta_precise}}",
                self.bar
            )
        } else {
            "{prefix:>9} {msg}".to_string()
        }
    }

    /// The text one row shows, cut to the column with an ellipsis when the
    /// terminal cannot hold it.
    fn message(&self, name: &str, size: u64, seconds: Option<f64>) -> String {
        let text = fit_message(name, size, seconds, self.message);
        format!("{text:<width$}", width = self.message)
    }
}

/// The columns a row spends on its margins, its prefix, its percentage and
/// its clock, so the rest is message and bar.
const ROW_FIXED: usize = 9 + 1 + 1 + 1 + 4 + 1 + 8;
/// The widest bar a row asks for.
const BAR_WANTED: usize = 20;
/// The narrowest bar a row keeps, before the message gives way instead.
const BAR_MIN: usize = 6;
/// The narrowest message column worth showing.
const MIN_MESSAGE: usize = 8;
/// The room a measured duration may take in the message column.
const SECONDS_COL: usize = 8;
/// The columns assumed when the terminal cannot be asked.
const FALLBACK_WIDTH: usize = 80;
/// The narrowest terminal the layout trusts. Below it the numbers cannot
/// all fit, so the width is treated as this.
const MIN_WIDTH: usize = 70;

/// The terminal width, or a safe default when there is no terminal.
fn terminal_width() -> usize {
    console::Term::stderr()
        .size_checked()
        // `size_checked` answers rows then columns.
        .map_or(FALLBACK_WIDTH, |(_, width)| {
            usize::from(width).max(MIN_WIDTH)
        })
}

/// The text one row shows at a fixed column width. A measured duration
/// appears only when the view saw the file start; a file the sender only
/// reported as finished shows its size alone, never a clock it did not
/// measure. A name longer than the column is shortened with an ellipsis.
fn fit_message(name: &str, size: u64, seconds: Option<f64>, width: usize) -> String {
    let detail = match seconds {
        Some(seconds) => format!("  {}  {}", human_size(size), file_seconds(seconds)),
        None => format!("  {}", human_size(size)),
    };
    let detail = if detail.chars().count() + 4 > width {
        String::new()
    } else {
        detail
    };
    let room = width.saturating_sub(detail.chars().count());
    if room == 0 {
        return detail;
    }
    let name = shorten(name, room);
    format!("{name}{detail}")
}

/// A name cut to `room` columns, ending in an ellipsis when it has to be.
fn shorten(name: &str, room: usize) -> String {
    if name.chars().count() <= room {
        return name.to_string();
    }
    if room <= 3 {
        return name.chars().take(room).collect();
    }
    let mut cut: String = name.chars().take(room - 3).collect();
    cut.push_str("...");
    cut
}

/// One file's measured duration: seconds with a decimal below a minute,
/// minutes and seconds above it.
fn file_seconds(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "unknown".to_string();
    }
    if seconds < 60.0 {
        format!("{seconds:.1} s")
    } else {
        let whole = seconds.round() as u64;
        format!("{}:{:02}", whole / 60, whole % 60)
    }
}

/// The rate the total shows: the bytes the transfer moved in the recent
/// window when that window has a sample worth using, else the whole-run
/// average. It is never zero once any bytes are counted, because a total
/// that reads below its own average flatters nobody.
fn window_rate(samples: &[(u64, u64)], done: u64, elapsed_secs: f64, now_ns: u64) -> f64 {
    let average = if elapsed_secs > f64::EPSILON {
        done as f64 / elapsed_secs
    } else {
        0.0
    };
    if samples.is_empty() {
        return average;
    }
    let cutoff = now_ns.saturating_sub(RATE_WINDOW.as_nanos() as u64);
    // Keep one sample at or before the cutoff, so the window has a start.
    let start = samples
        .iter()
        .position(|(at, _)| *at > cutoff)
        .map_or(samples.len() - 1, |index| index.saturating_sub(1));
    let (start_ns, start_bytes) = samples[start];
    let (end_ns, end_bytes) = samples[samples.len() - 1];
    let span = end_ns.saturating_sub(start_ns) as f64 / 1e9;
    if span < RATE_MIN_SPAN.as_secs_f64() || end_bytes <= start_bytes {
        return average;
    }
    (end_bytes - start_bytes) as f64 / span
}

/// The resume marker printed before a resumed segmented transfer.
pub fn resume_line(from: u64, total: u64) -> String {
    format!(
        "segment: resuming at {}% ({from} of {total} bytes)",
        percent_of(from, total)
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    Waiting,
    Uploading,
    Done,
}

impl State {
    const fn code(self) -> u8 {
        match self {
            State::Waiting => 0,
            State::Uploading => 1,
            State::Done => 2,
        }
    }

    const fn from_code(code: u8) -> Self {
        match code {
            1 => State::Uploading,
            2 => State::Done,
            _ => State::Waiting,
        }
    }
}

/// One planned file. Every field a sender writes is atomic, so a range ack
/// costs no lock and every mode sees the same counters.
struct RowData {
    name: String,
    size: u64,
    done: AtomicU64,
    state: AtomicU8,
    /// Nanoseconds since the view started when this row began.
    started_ns: AtomicU64,
    /// A sender has acknowledged bytes for this row, so a percentage and a
    /// clock mean something. The system batch never sets it.
    feedback: AtomicBool,
}

impl RowData {
    fn state(&self) -> State {
        State::from_code(self.state.load(Ordering::Relaxed))
    }

    fn set_state(&self, state: State) {
        self.state.store(state.code(), Ordering::Relaxed);
    }

    fn has_feedback(&self) -> bool {
        self.feedback.load(Ordering::Relaxed)
    }
}

#[derive(Serialize)]
struct StartEvent {
    schema_version: u8,
    event: &'static str,
    files: usize,
    bytes: u64,
}

#[derive(Serialize)]
struct ProgressEvent {
    schema_version: u8,
    event: &'static str,
    file: String,
    bytes: u64,
    total: u64,
    rate: f64,
    eta_seconds: u64,
    active: usize,
}

#[derive(Serialize)]
struct FileDoneEvent {
    schema_version: u8,
    event: &'static str,
    file: String,
    bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
}

#[derive(Serialize)]
struct ResumeEvent {
    schema_version: u8,
    event: &'static str,
    file: String,
    bytes: u64,
    total: u64,
}

#[derive(Serialize)]
struct ConnectionsEvent {
    schema_version: u8,
    event: &'static str,
    from: u8,
    to: u8,
}

#[derive(Serialize)]
struct DoneEvent {
    schema_version: u8,
    event: &'static str,
    bytes: u64,
    seconds: f64,
    rate: f64,
}

/// The segmented file's link to the view.
#[derive(Clone)]
pub struct SegmentedTrace {
    pub progress: Arc<UploadProgress>,
    pub remote: String,
}

/// Start one range on a connection bar.
pub fn range_started(bars: &[ProgressBar], worker: usize, index: u32, len: u32) {
    if let Some(bar) = bars.get(worker) {
        bar.set_length(u64::from(len));
        bar.set_position(0);
        bar.set_message(format!("range {}", index + 1));
    }
}

/// Count bytes on a connection bar.
pub fn range_advanced(bars: &[ProgressBar], worker: usize, bytes: u64) {
    if let Some(bar) = bars.get(worker) {
        bar.inc(bytes);
    }
}

/// A range finished; leave its bar at 100% until the next range.
pub fn range_finished(bars: &[ProgressBar], worker: usize) {
    if let Some(bar) = bars.get(worker) {
        bar.set_position(bar.length().unwrap_or(0));
        bar.set_message("done");
    }
}

/// A range failed and goes back to the queue.
pub fn range_retried(bars: &[ProgressBar], worker: usize) {
    if let Some(bar) = bars.get(worker) {
        bar.set_position(0);
        bar.set_message("retry");
    }
}

/// The template of a working connection row.
const CONNECTION_STYLE: &str = "  {spinner} conn {prefix:>2} {bar:24} {bytes:>9}/{total_bytes:<9} \
                               {bytes_per_sec:>9} ETA {eta_precise} {msg}";
/// The template of a connection row above the active limit.
const IDLE_STYLE: &str = "  conn {prefix:>2} {wide_msg}";

fn connection_style(template: &str) -> ProgressStyle {
    ProgressStyle::with_template(template)
        .expect("the connection progress template is valid")
        .progress_chars("=>-")
}

fn row_style(template: &str) -> ProgressStyle {
    ProgressStyle::with_template(template)
        .expect("the file progress template is valid")
        .progress_chars("=>-")
}

/// Show or hide one connection row. A hidden row keeps its bar, so a worker
/// that still holds it cannot panic.
pub fn connection_active(bars: &[ProgressBar], worker: usize, active: bool) {
    let Some(bar) = bars.get(worker) else {
        return;
    };
    if active {
        bar.set_style(connection_style(CONNECTION_STYLE));
        bar.set_position(0);
        bar.set_message("waiting");
    } else {
        bar.set_style(connection_style(IDLE_STYLE));
        bar.set_position(0);
        bar.set_message("idle");
    }
}

/// Remove the connection bars once the segmented file is finished.
pub fn clear_bars(bars: &[ProgressBar]) {
    for bar in bars {
        bar.finish_and_clear();
    }
}

/// The whole-upload view shared by every sender in one run.
///
/// One row per planned file, in the plan's own order (smallest first, as
/// [`upload_units`] sorts it). A row is created once and only changes its
/// state, so it never moves or repeats during the run.
pub struct UploadProgress {
    mode: Mode,
    data: Vec<RowData>,
    index: HashMap<String, usize>,
    total: u64,
    done: AtomicU64,
    started: Instant,
    layout: RowLayout,
    /// The width of the total row's rate text.
    total_message: usize,
    samples: Mutex<VecDeque<(u64, u64)>>,
    multi: Option<MultiProgress>,
    total_bar: Option<ProgressBar>,
    bars: Vec<ProgressBar>,
    last_json: AtomicI64,
    stop: AtomicBool,
    finished: AtomicBool,
    ticker: Mutex<Option<JoinHandle<()>>>,
}

impl UploadProgress {
    /// Build the view. Nothing is drawn for [`Mode::Off`].
    pub fn new(units: &[UploadUnit], mode: Mode) -> Arc<Self> {
        let data: Vec<RowData> = units
            .iter()
            .map(|unit| RowData {
                name: name_of(&unit.remote),
                size: unit.size,
                done: AtomicU64::new(0),
                state: AtomicU8::new(State::Waiting.code()),
                started_ns: AtomicU64::new(NOT_STARTED),
                feedback: AtomicBool::new(false),
            })
            .collect();
        // The remote name maps to its row once, so a byte ack is one lookup
        // rather than a scan. The map is insertion-ordered with the plan, so
        // a row never moves.
        let index: HashMap<String, usize> = units
            .iter()
            .enumerate()
            .map(|(position, unit)| (unit.remote.clone(), position))
            .collect();
        let total = data.iter().map(|row| row.size).sum();
        let terminal = terminal_width();
        let total_message_width = total_columns(terminal).1;
        let layout = RowLayout::new(
            &data
                .iter()
                .map(|row| (row.name.clone(), row.size))
                .collect::<Vec<_>>(),
            terminal,
        );

        let (multi, total_bar, bars) = if mode == Mode::Terminal {
            let multi = MultiProgress::with_draw_target(ProgressDrawTarget::stderr());
            let total_bar = multi.add(ProgressBar::new(total));
            total_bar.set_style(
                ProgressStyle::with_template(&total_template(terminal))
                    .expect("the total progress template is valid")
                    .progress_chars("=>-"),
            );
            total_bar.set_message(total_message(0.0, None, total_message_width));
            total_bar.enable_steady_tick(Duration::from_millis(250));
            let bars = data
                .iter()
                .map(|row| {
                    let bar = multi.add(ProgressBar::new(row.size));
                    bar.set_style(row_style(&layout.template(false)));
                    bar.set_prefix(row_label(row.state(), false));
                    bar.set_message(layout.message(&row.name, row.size, None));
                    // A ticker starts only when the row begins to upload, so
                    // a 114-file pack does not run 114 of them at once.
                    bar
                })
                .collect();
            (Some(multi), Some(total_bar), bars)
        } else {
            (None, None, Vec::new())
        };

        let view = Arc::new(Self {
            mode,
            data,
            index,
            total,
            done: AtomicU64::new(0),
            started: Instant::now(),
            layout,
            total_message: total_message_width,
            samples: Mutex::new(VecDeque::new()),
            multi,
            total_bar,
            bars,
            last_json: AtomicI64::new(-(JSON_INTERVAL.as_millis() as i64)),
            stop: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            ticker: Mutex::new(None),
        });

        match mode {
            Mode::Json => view.emit_start(),
            Mode::Plain => view.start_plain_ticker(),
            Mode::Terminal => view.start_total_ticker(),
            Mode::Off => {}
        }
        view
    }

    /// Nanoseconds since the view started.
    fn now_ns(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    fn start_total_ticker(self: &Arc<Self>) {
        let view = Arc::clone(self);
        let handle = std::thread::spawn(move || {
            while !view.stop.load(Ordering::Relaxed) {
                view.draw_total();
                std::thread::sleep(Duration::from_millis(250));
            }
        });
        *self
            .ticker
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(handle);
    }

    /// One draw of the total row's rate and ETA.
    fn draw_total(&self) {
        let Some(bar) = &self.total_bar else {
            return;
        };
        let rate = self.rate();
        bar.set_message(total_message(rate, self.eta_at(rate), self.total_message));
    }

    /// The rate the total shows: the recent window when it has a sample
    /// worth using, else the whole-run average.
    fn rate(&self) -> f64 {
        let done = self.done.load(Ordering::Relaxed);
        let elapsed = self.started.elapsed().as_secs_f64();
        let samples = self
            .samples
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let flat: Vec<(u64, u64)> = samples.iter().copied().collect();
        window_rate(&flat, done, elapsed, self.now_ns())
    }

    /// The time left at `rate`, or nothing when the rate is not known yet.
    fn eta_at(&self, rate: f64) -> Option<Duration> {
        if rate <= 0.0 {
            return None;
        }
        let done = self.done.load(Ordering::Relaxed);
        let left = self.total.saturating_sub(done) as f64;
        Some(Duration::from_secs_f64(left / rate))
    }

    /// Keep one sample per acknowledged slab, so the total's rate follows
    /// the transfer rather than the last completion.
    fn record_sample(&self, done: u64) {
        let now = self.now_ns();
        let mut samples = self
            .samples
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        samples.push_back((now, done));
        while samples.len() > RATE_SAMPLES {
            samples.pop_front();
        }
    }

    fn emit_start(&self) {
        let event = StartEvent {
            schema_version: 1,
            event: "start",
            files: self.data.len(),
            bytes: self.total,
        };
        emit(&event);
    }

    fn start_plain_ticker(self: &Arc<Self>) {
        let view = Arc::clone(self);
        let handle = std::thread::spawn(move || {
            let mut printed = Instant::now();
            while !view.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(250));
                if printed.elapsed() >= PLAIN_INTERVAL {
                    printed = Instant::now();
                    let (done, total) = view.totals();
                    eprintln!(
                        "{}",
                        plain_line(done, total, view.started.elapsed(), view.eta())
                    );
                }
            }
        });
        *self
            .ticker
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(handle);
    }

    /// The whole-upload bytes counted and expected.
    fn totals(&self) -> (u64, u64) {
        (self.done.load(Ordering::Relaxed), self.total)
    }

    /// The rows currently sending bytes.
    fn active(&self) -> usize {
        self.data
            .iter()
            .filter(|row| row.state() == State::Uploading)
            .count()
    }

    fn eta(&self) -> Option<Duration> {
        let done = self.done.load(Ordering::Relaxed);
        let elapsed = self.started.elapsed().as_secs_f64();
        if done == 0 || elapsed <= f64::EPSILON {
            return None;
        }
        let rate = done as f64 / elapsed;
        let left = self.total.saturating_sub(done) as f64 / rate;
        Some(Duration::from_secs_f64(left.max(0.0)))
    }

    fn index(&self, remote: &str) -> Option<usize> {
        self.index.get(remote).copied()
    }

    /// Hide the view while a password prompt owns the terminal.
    pub fn hide(&self) {
        if let Some(multi) = &self.multi {
            multi.set_draw_target(ProgressDrawTarget::hidden());
        }
    }

    /// Show the view again after the prompt.
    pub fn show(&self) {
        if let Some(multi) = &self.multi {
            multi.set_draw_target(ProgressDrawTarget::stderr());
        }
    }

    /// Mark one file as sending. No byte has been acknowledged yet, so the
    /// row carries no percentage and no clock.
    pub fn file_started(&self, remote: &str) {
        let Some(index) = self.index(remote) else {
            return;
        };
        let row = &self.data[index];
        row.set_state(State::Uploading);
        row.feedback.store(false, Ordering::Relaxed);
        row.started_ns.store(self.now_ns(), Ordering::Relaxed);
        if let Some(bar) = self.bars.get(index) {
            bar.set_style(row_style(&self.layout.template(false)));
            bar.set_prefix(row_label(State::Uploading, false));
            bar.set_message(self.layout.message(&row.name, row.size, None));
            bar.enable_steady_tick(Duration::from_millis(250));
        }
    }

    /// Count acknowledged bytes for one file. The first acknowledgement is
    /// what earns the row its percentage and its clock.
    pub fn advance(&self, remote: &str, bytes: u64) {
        let Some(index) = self.index(remote) else {
            return;
        };
        let row = &self.data[index];
        // A zero-byte file has no progress to show, so its acknowledgement
        // must not earn it a bar, a percentage or a clock.
        let first = row.size > 0 && !row.feedback.swap(true, Ordering::Relaxed);
        let done = add(&row.done, bytes);
        row.set_state(State::Uploading);
        let total = add(&self.done, bytes);
        if let Some(bar) = self.bars.get(index) {
            if first {
                bar.set_style(row_style(&self.layout.template(true)));
            }
            bar.set_prefix(row_label(State::Uploading, row.has_feedback()));
            bar.inc(bytes);
        }
        if let Some(bar) = &self.total_bar {
            bar.inc(bytes);
        }
        self.record_sample(total);
        if self.mode != Mode::Json || !self.json_due() {
            return;
        }
        let seconds = self.started.elapsed().as_secs_f64().max(f64::EPSILON);
        let event = ProgressEvent {
            schema_version: 1,
            event: "progress",
            file: row.name.clone(),
            bytes: done,
            total,
            rate: total as f64 / seconds,
            eta_seconds: self.eta().map_or(0, |eta| eta.as_secs()),
            active: self.active(),
        };
        emit(&event);
    }

    /// True once per [`JSON_INTERVAL`], for one caller only.
    fn json_due(&self) -> bool {
        let now = self.started.elapsed().as_millis() as i64;
        let interval = JSON_INTERVAL.as_millis() as i64;
        let previous = self.last_json.load(Ordering::Relaxed);
        if now - previous < interval {
            return false;
        }
        self.last_json
            .compare_exchange(previous, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    /// Mark one file as complete. The row shows the duration it measured,
    /// or its size alone when no start was seen.
    pub fn file_done(&self, remote: &str, sha256: Option<&str>) {
        let Some(index) = self.index(remote) else {
            return;
        };
        let row = &self.data[index];
        row.set_state(State::Done);
        let started = row.started_ns.swap(NOT_STARTED, Ordering::Relaxed);
        let seconds =
            (started != NOT_STARTED).then(|| self.now_ns().saturating_sub(started) as f64 / 1e9);
        if let Some(bar) = self.bars.get(index) {
            bar.set_style(row_style(&self.layout.template(false)));
            bar.set_prefix(row_label(State::Done, row.has_feedback()));
            bar.disable_steady_tick();
            bar.set_position(bar.length().unwrap_or(row.size));
            bar.set_message(self.layout.message(&row.name, row.size, seconds));
        }
        if self.mode == Mode::Json {
            let event = FileDoneEvent {
                schema_version: 1,
                event: "file_done",
                file: row.name.clone(),
                bytes: row.size,
                sha256: sha256.map(ToString::to_string),
            };
            emit(&event);
        }
    }

    /// Mark one file as waiting again, after a failure.
    pub fn file_failed(&self, remote: &str) {
        let Some(index) = self.index(remote) else {
            return;
        };
        let row = &self.data[index];
        row.set_state(State::Waiting);
        row.feedback.store(false, Ordering::Relaxed);
        row.started_ns.store(NOT_STARTED, Ordering::Relaxed);
        if let Some(bar) = self.bars.get(index) {
            bar.set_style(row_style(&self.layout.template(false)));
            bar.set_prefix(row_label(State::Waiting, false));
            bar.set_message(self.layout.message(&row.name, row.size, None));
            bar.disable_steady_tick();
        }
    }

    /// The per-connection rows for the segmented file, inserted below its row.
    pub fn connection_bars(&self, remote: &str, connections: usize) -> Vec<ProgressBar> {
        let Some(multi) = &self.multi else {
            return Vec::new();
        };
        let Some(index) = self.index(remote) else {
            return Vec::new();
        };
        let Some(row) = self.bars.get(index) else {
            return Vec::new();
        };
        (0..connections.max(1))
            .map(|worker| {
                let bar = ProgressBar::new(0);
                bar.set_style(
                    ProgressStyle::with_template(
                        "  {spinner} conn {prefix:>2} {bar:24} {bytes:>9}/{total_bytes:<9} \
                         {bytes_per_sec:>9} ETA {eta_precise} {msg}",
                    )
                    .expect("the connection progress template is valid")
                    .progress_chars("=>-"),
                );
                bar.set_prefix((worker + 1).to_string());
                bar.enable_steady_tick(Duration::from_millis(250));
                multi.insert_after(row, bar)
            })
            .collect()
    }

    /// Print the resume marker and count the bytes already on the server
    /// toward the total and the file row.
    pub fn resume(&self, remote: &str, from: u64, total: u64) {
        match self.mode {
            Mode::Off => {}
            Mode::Json => emit(&ResumeEvent {
                schema_version: 1,
                event: "resume",
                file: name_of(remote),
                bytes: from,
                total,
            }),
            Mode::Plain | Mode::Terminal => eprintln!("{}", resume_line(from, total)),
        }
        self.resume_from(remote, from);
    }

    fn resume_from(&self, remote: &str, from: u64) {
        let Some(index) = self.index(remote) else {
            return;
        };
        let row = &self.data[index];
        let done = from.min(row.size);
        row.done.store(done, Ordering::Relaxed);
        let total = add(&self.done, done);
        if let Some(total_bar) = &self.total_bar {
            total_bar.set_position(total);
        }
        self.record_sample(total);
        if let Some(bar) = self.bars.get(index) {
            bar.set_position(from);
        }
    }

    /// Report one adaptive change of the active connection count.
    pub fn connections(&self, from: u8, to: u8) {
        match self.mode {
            Mode::Off => {}
            Mode::Json => emit(&ConnectionsEvent {
                schema_version: 1,
                event: "connections",
                from,
                to,
            }),
            Mode::Plain | Mode::Terminal => {
                eprintln!("segment: connections {from} -> {to}");
            }
        }
    }

    /// Finish the view. Safe to call more than once.
    pub fn finish(&self) {
        if self.finished.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self
            .ticker
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        let (done, total) = self.totals();
        let elapsed = self.started.elapsed();
        if self.mode == Mode::Plain {
            eprintln!("{}", plain_line(done, total, elapsed, Some(Duration::ZERO)));
        }
        if self.mode == Mode::Json {
            let seconds = elapsed.as_secs_f64();
            let event = DoneEvent {
                schema_version: 1,
                event: "done",
                bytes: done,
                seconds,
                rate: done as f64 / seconds.max(f64::EPSILON) / 1_000_000.0,
            };
            emit(&event);
        }
        if let Some(multi) = &self.multi {
            multi.clear().ok();
        }
    }
}

impl Drop for UploadProgress {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self
            .ticker
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

fn emit(event: &impl Serialize) {
    if let Ok(text) = serde_json::to_string(event) {
        eprintln!("{text}");
    }
}

/// Add bytes to a counter and stop at the maximum. A compare-exchange loop
/// keeps the MSRV, because `fetch_update` is deprecated in newer compilers.
fn add(counter: &AtomicU64, bytes: u64) -> u64 {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_add(bytes);
        match counter.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(previous) => return previous.saturating_add(bytes),
            Err(actual) => current = actual,
        }
    }
}

fn name_of(remote: &str) -> String {
    remote.rsplit('/').next().unwrap_or(remote).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(name: &str, size: u64) -> UploadUnit {
        UploadUnit {
            local: std::path::PathBuf::from(format!("/local/{name}")),
            remote: format!("/srv/@1/addons/{name}"),
            size,
        }
    }

    #[test]
    fn the_mode_follows_the_flags_and_the_terminal() {
        assert_eq!(resolve(true, false, true), Mode::Terminal);
        assert_eq!(resolve(true, false, false), Mode::Plain);
        assert_eq!(resolve(false, false, true), Mode::Off);
        assert_eq!(resolve(false, true, false), Mode::Json);
        assert_eq!(resolve(true, true, true), Mode::Json);
    }

    #[test]
    fn the_resume_marker_names_the_percent_and_the_bytes() {
        assert_eq!(
            resume_line(32 * 1024 * 1024, 64 * 1024 * 1024),
            "segment: resuming at 50% (33554432 of 67108864 bytes)"
        );
        assert_eq!(resume_line(1, 3), "segment: resuming at 33% (1 of 3 bytes)");
    }

    #[test]
    fn the_plain_line_has_the_documented_shape() {
        let line = plain_line(
            14_100_000,
            33_600_000,
            Duration::from_millis(7_833),
            Some(Duration::from_secs(11)),
        );
        assert_eq!(
            line,
            "progress 42% 14.1/33.6 MB 1.8 MB/s elapsed 00:07 ETA 00:11"
        );
        let done = plain_line(
            33_600_000,
            33_600_000,
            Duration::from_secs(12),
            Some(Duration::ZERO),
        );
        assert!(done.contains("100%"), "{done}");
        assert!(done.contains("00:12"), "{done}");
    }

    #[test]
    fn the_fallback_line_names_the_kind_and_the_message() {
        let error = UksftaError::Input("the server said no".to_string());
        assert_eq!(
            fallback_line(&error),
            "segment: not used: Input: the server said no; using the whole-file path"
        );
        let error = UksftaError::Locked("another upload".to_string());
        assert!(fallback_line(&error).starts_with("segment: not used: Locked:"));
    }

    #[test]
    fn every_event_is_one_json_object_with_the_documented_keys() {
        let start = serde_json::to_value(StartEvent {
            schema_version: 1,
            event: "start",
            files: 2,
            bytes: 100,
        })
        .expect("start");
        assert_eq!(start["event"], "start");
        assert_eq!(start["files"], 2);
        assert_eq!(start["bytes"], 100);
        assert_eq!(start["schema_version"], 1);

        let progress = serde_json::to_value(ProgressEvent {
            schema_version: 1,
            event: "progress",
            file: "a.pbo".to_string(),
            bytes: 40,
            total: 60,
            rate: 1.5,
            eta_seconds: 3,
            active: 1,
        })
        .expect("progress");
        for key in [
            "file",
            "bytes",
            "total",
            "rate",
            "eta_seconds",
            "active",
            "schema_version",
            "event",
        ] {
            assert!(progress.get(key).is_some(), "missing {key}");
        }

        let done = serde_json::to_value(FileDoneEvent {
            schema_version: 1,
            event: "file_done",
            file: "a.pbo".to_string(),
            bytes: 100,
            sha256: Some("ab".to_string()),
        })
        .expect("file_done");
        assert_eq!(done["sha256"], "ab");

        let without = serde_json::to_value(FileDoneEvent {
            schema_version: 1,
            event: "file_done",
            file: "a.pbo".to_string(),
            bytes: 100,
            sha256: None,
        })
        .expect("file_done");
        assert!(without.get("sha256").is_none(), "sha256 is omitted");

        let finish = serde_json::to_value(DoneEvent {
            schema_version: 1,
            event: "done",
            bytes: 100,
            seconds: 2.0,
            rate: 0.05,
        })
        .expect("done");
        assert_eq!(finish["event"], "done");
        assert_eq!(finish["bytes"], 100);
        assert_eq!(finish["seconds"], 2.0);
        assert_eq!(finish["rate"], 0.05);
    }

    #[test]
    fn an_off_view_draws_nothing_and_finishes() {
        let view = UploadProgress::new(&[unit("a.pbo", 100), unit("b.pbo", 50)], Mode::Off);
        assert_eq!(view.connection_bars("/srv/@1/addons/a.pbo", 4).len(), 0);
        view.file_started("/srv/@1/addons/a.pbo");
        view.advance("/srv/@1/addons/a.pbo", 40);
        view.file_done("/srv/@1/addons/a.pbo", Some("ab"));
        view.file_failed("/srv/@1/addons/b.pbo");
        view.finish();
    }

    /// Every mode counts the same bytes and the same states; only the output
    /// differs.
    #[test]
    fn every_mode_keeps_the_same_view() {
        let mut views = Vec::new();
        for mode in [Mode::Off, Mode::Plain, Mode::Json] {
            let view = UploadProgress::new(&[unit("a.pbo", 100), unit("b.pbo", 50)], mode);
            view.file_started("/srv/@1/addons/a.pbo");
            view.advance("/srv/@1/addons/a.pbo", 40);
            view.advance("/srv/@1/addons/a.pbo", 60);
            view.file_done("/srv/@1/addons/a.pbo", Some("ab"));
            view.advance("/srv/@1/addons/b.pbo", 25);
            views.push((view.totals(), row_state(&view, 0), row_state(&view, 1)));
        }
        assert_eq!(
            views[0],
            ((125, 150), (100, State::Done), (25, State::Uploading))
        );
        assert_eq!(views[0], views[1]);
        assert_eq!(views[1], views[2]);
    }

    fn row_state(view: &UploadProgress, index: usize) -> (u64, State) {
        let row = &view.data[index];
        (row.done.load(Ordering::Relaxed), row.state())
    }

    #[test]
    fn the_active_count_follows_the_row_states() {
        let view = UploadProgress::new(
            &[unit("a.pbo", 10), unit("b.pbo", 10), unit("c.pbo", 10)],
            Mode::Off,
        );
        assert_eq!(view.active(), 0);
        view.file_started("/srv/@1/addons/a.pbo");
        view.file_started("/srv/@1/addons/b.pbo");
        assert_eq!(view.active(), 2);
        view.advance("/srv/@1/addons/a.pbo", 5);
        assert_eq!(view.active(), 2, "an ack keeps the row active");
        view.file_done("/srv/@1/addons/a.pbo", None);
        assert_eq!(view.active(), 1);
        view.file_failed("/srv/@1/addons/b.pbo");
        assert_eq!(view.active(), 0);
    }

    #[test]
    fn an_unknown_remote_changes_nothing() {
        let view = UploadProgress::new(&[unit("a.pbo", 10)], Mode::Off);
        view.advance("/srv/@1/addons/other.pbo", 5);
        view.file_started("/srv/@1/addons/other.pbo");
        view.file_done("/srv/@1/addons/other.pbo", None);
        assert_eq!(view.totals(), (0, 10));
        assert_eq!(row_state(&view, 0), (0, State::Waiting));
    }

    #[test]
    fn one_json_event_per_interval() {
        let view = UploadProgress::new(&[unit("a.pbo", 10)], Mode::Off);
        assert!(view.json_due(), "the first ack is always due");
        assert!(!view.json_due(), "the next ack is inside the interval");
    }

    fn rows() -> Vec<(String, u64)> {
        vec![
            (
                "uksfta_ammo_compat_long_name_01_3cb_compat.pbo".to_string(),
                3_000_000,
            ),
            ("short.pbo".to_string(), 1_000),
        ]
    }

    #[test]
    fn a_row_without_feedback_shows_no_percentage_and_no_clock() {
        let layout = RowLayout::new(&rows(), 120);

        let plain = layout.template(false);
        assert!(!plain.contains("{percent"), "{plain}");
        assert!(!plain.contains("{eta"), "{plain}");
        assert!(plain.contains("{msg}"), "{plain}");

        let bytes = layout.template(true);
        assert!(bytes.contains("{percent:>3}%"), "{bytes}");
        assert!(bytes.contains("{eta_precise}"), "{bytes}");
        assert!(bytes.contains("{bar:"), "{bytes}");
    }

    #[test]
    fn a_completed_row_shows_its_measured_duration_or_its_size_alone() {
        let layout = RowLayout::new(&rows(), 120);

        let measured = layout.message("a.pbo", 2_000_000, Some(12.34));
        assert!(measured.trim_end().ends_with("12.3 s"), "{measured}");
        let minutes = layout.message("a.pbo", 2_000_000, Some(75.0));
        assert!(minutes.trim_end().ends_with("1:15"), "{minutes}");

        let unknown = layout.message("a.pbo", 2_000_000, None);
        assert!(!unknown.contains("00:00"), "{unknown}");
        assert!(unknown.trim_end().ends_with("2.0 MB"), "{unknown}");
    }

    #[test]
    fn the_name_column_holds_the_longest_name_when_the_terminal_allows_it() {
        let rows = rows();
        let longest = rows
            .iter()
            .map(|(name, _)| name.chars().count())
            .max()
            .unwrap();
        let layout = RowLayout::new(&rows, 200);

        assert!(layout.message >= longest, "{} < {longest}", layout.message);
        let text = layout.message(&rows[0].0, rows[0].1, None);
        assert!(text.starts_with(&rows[0].0), "{text}");
        assert!(text.trim_end().ends_with("3.0 MB"), "{text}");
        assert!(!text.contains("..."), "{text}");
    }

    #[test]
    fn a_narrow_terminal_shortens_a_name_with_an_ellipsis() {
        let rows = rows();
        let layout = RowLayout::new(&rows, 80);
        let text = layout.message(&rows[0].0, rows[0].1, None);
        let name = text.trim_end().split("  ").next().unwrap_or_default();

        assert!(name.ends_with("..."), "{text}");
        assert!(text.chars().count() <= layout.message, "{text}");
        for (name, size) in &rows {
            let fitted = layout.message(name, *size, None);
            assert!(fitted.chars().count() <= layout.message, "{fitted}");
        }
        // Prefix, gaps, message, bar, percent and clock all fit the terminal.
        let line = 9 + 1 + layout.message + 1 + layout.bar + 1 + 4 + 1 + 8;
        assert!(line <= 80, "{line}");
    }

    #[test]
    fn the_total_sizes_itself_to_the_terminal() {
        for terminal in [70, 80, 120, 200] {
            let template = total_template(terminal);
            let (bar, message) = total_columns(terminal);
            assert!(TOTAL_FIXED + bar + message <= terminal, "{terminal}");
            assert!(template.contains("{percent:>3}%"), "{terminal}");
            assert!(template.contains("{bytes:>9}"), "{terminal}");
            assert!(template.contains("{elapsed_precise}"), "{terminal}");
        }
    }

    #[test]
    fn an_unknown_rate_and_eta_read_as_unknown() {
        let text = total_message(0.0, None, TOTAL_MESSAGE);

        assert_eq!(text.trim_end(), "--  ETA --:--");
        assert!(!text.contains("0.00 MB/s"), "{text}");
        assert!(!text.contains("0 B/s"), "{text}");
        assert!(
            !text.contains("00:00"),
            "no zero ETA before a sample: {text}"
        );
    }

    #[test]
    fn a_measured_rate_and_eta_are_shown() {
        let text = total_message(1_700_000.0, Some(Duration::from_secs(900)), TOTAL_MESSAGE);

        assert_eq!(text.trim_end(), "1.70 MB/s  ETA 15:00");
    }

    #[test]
    fn a_waiting_row_shows_its_name_and_size_only() {
        let view = UploadProgress::new(&[unit("README.md", 4_096)], Mode::Off);
        let layout = RowLayout::new(&[("README.md".to_string(), 4_096)], 120);

        assert_eq!(view.data[0].state(), State::Waiting);
        assert!(!view.data[0].has_feedback());

        let template = layout.template(false);
        assert!(!template.contains("{percent"), "{template}");
        assert!(!template.contains("{eta"), "{template}");
        assert_eq!(
            layout.message("README.md", 4_096, None).trim_end(),
            "README.md  4.1 KB"
        );
    }

    #[test]
    fn the_total_rate_uses_the_recent_window_when_it_has_one() {
        // Two samples 5 s apart moved 10 MB: 2 MB/s in the window.
        let samples = [(0, 0), (5_000_000_000, 10_000_000)];
        let rate = window_rate(&samples, 10_000_000, 10.0, 5_000_000_000);

        assert!((rate - 2_000_000.0).abs() < 1.0, "{rate}");
    }

    #[test]
    fn the_total_rate_never_reads_below_the_average_without_a_better_sample() {
        // One completion in two minutes: a single sample is all the window
        // has, so the whole-run average is the only honest figure.
        let samples = [(119_000_000_000, 24_000_000)];
        let rate = window_rate(&samples, 24_000_000, 120.0, 120_000_000_000);
        let average = 24_000_000.0 / 120.0;
        assert!(rate >= average, "{rate} < {average}");

        // A window shorter than the minimum span falls back the same way.
        let short = [(0, 0), (500_000_000, 2_000_000)];
        let rate = window_rate(&short, 2_000_000, 4.0, 500_000_000);
        assert!((rate - 500_000.0).abs() < 0.001, "{rate}");
    }

    #[test]
    fn the_rows_keep_the_plan_order_whatever_order_completions_arrive() {
        let plan = vec![
            unit("c.pbo", 10),
            unit("a.pbo", 20),
            unit("d.pbo", 5),
            unit("b.pbo", 15),
        ];
        let view = UploadProgress::new(&plan, Mode::Off);
        let order = |view: &UploadProgress| {
            view.data
                .iter()
                .map(|row| row.name.clone())
                .collect::<Vec<_>>()
        };
        let first = order(&view);
        assert_eq!(first, vec!["c.pbo", "a.pbo", "d.pbo", "b.pbo"]);

        for remote in [
            "/srv/@1/addons/b.pbo",
            "/srv/@1/addons/d.pbo",
            "/srv/@1/addons/b.pbo",
            "/srv/@1/addons/a.pbo",
            "/srv/@1/addons/c.pbo",
        ] {
            view.advance(remote, 1);
            view.file_done(remote, None);
            assert_eq!(order(&view), first, "the order changed after {remote}");
        }

        let mut distinct = first.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), 4, "a row is listed once: {first:?}");
    }

    #[test]
    fn a_zero_byte_row_never_shows_a_bar_a_percentage_or_a_clock() {
        let units = [unit("LICENSE", 0), unit("a.pbo", 100)];
        let rows = [("LICENSE".to_string(), 0), ("a.pbo".to_string(), 100)];
        let view = UploadProgress::new(&units, Mode::Off);
        let layout = RowLayout::new(&rows, 120);
        let zero = "/srv/@1/addons/LICENSE";

        // In flight, before any acknowledgement.
        view.file_started(zero);
        assert_eq!(view.data[0].state(), State::Uploading);
        assert!(!view.data[0].has_feedback());
        assert!(!layout.template(false).contains("{bar"), "no bar");
        assert!(
            !layout.template(false).contains("{percent"),
            "no percentage"
        );
        assert!(!layout.template(false).contains("{eta"), "no clock");
        assert_eq!(
            layout.message("LICENSE", 0, None).trim_end(),
            "LICENSE  0 B"
        );

        // Its zero-byte acknowledgement must not switch it to the bar.
        view.advance(zero, 0);
        assert!(!view.data[0].has_feedback(), "a zero-byte ack earns no bar");
        assert!(view.layout.template(false).contains("{msg}"));

        // And it stays that way when it completes.
        view.file_done(zero, None);
        let done = layout.message("LICENSE", 0, Some(0.1));
        assert!(!done.contains("00:00"), "{done}");
        assert!(!done.contains('%'), "{done}");
        assert!(done.trim_end().ends_with("0.1 s"), "{done}");
        assert_eq!(view.data[0].state(), State::Done);

        // Every other row keeps its bar and its moving percentage.
        let other = "/srv/@1/addons/a.pbo";
        view.file_started(other);
        view.advance(other, 40);
        assert!(view.data[1].has_feedback());
        let feedback = layout.template(view.data[1].has_feedback());
        assert!(feedback.contains("{bar"), "{feedback}");
        assert!(feedback.contains("{percent:>3}%"), "{feedback}");
        assert_eq!(
            percent_of(view.data[1].done.load(Ordering::Relaxed), 100),
            40
        );
    }

    #[test]
    fn a_row_with_byte_feedback_keeps_a_moving_percentage() {
        let view = UploadProgress::new(&[unit("a.pbo", 100)], Mode::Off);
        let remote = "/srv/@1/addons/a.pbo";

        view.file_started(remote);
        assert!(!view.data[0].has_feedback(), "no bytes acknowledged yet");

        view.advance(remote, 40);
        assert!(view.data[0].has_feedback());
        let first = percent_of(view.data[0].done.load(Ordering::Relaxed), 100);
        view.advance(remote, 30);
        let second = percent_of(view.data[0].done.load(Ordering::Relaxed), 100);

        assert_eq!(
            (first, second),
            (40, 70),
            "the percentage moves with the acks"
        );
        assert!(view.layout.template(true).contains("{percent:>3}%"));
    }
}
