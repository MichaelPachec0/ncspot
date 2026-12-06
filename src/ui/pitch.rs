use std::sync::Arc;

use cursive::Cursive;
use cursive::event::{Event, EventResult};
use cursive::theme::ColorStyle;
use cursive::{Printer, Vec2, View};

use crate::command::Command;
use crate::commands::CommandResult;
use crate::config::Config;
use crate::jukebox::pitch::{PITCH_NAMES, PitchBars, bands, bar_cells, label_column};
use crate::jukebox::pitch_feed::{PitchFeed, PitchState, PitchStatus};
use crate::spectrum::PitchMode;
use crate::spectrum::feed::SpectrumFeed;
use crate::traits::ViewExt;
use crate::ui::jukebox::JukeboxView;

/// Smallest size of the Pitch view: the twelve labels need 35 columns, and the view needs a
/// line for the info, one for the bars and one for the labels.
const PITCH_MIN_W: usize = 35;
const PITCH_MIN_H: usize = 3;
/// The message both modes show when the area is under the minimum size.
const TOO_SMALL: &str = "Too small for the pitch view.";
/// Most spectrum bars drawn (two halves of at most 513 bars).
const SPECTRUM_MAX_BARS: usize = 1026;

/// The Pitch screen: the twelve pitch classes of the playing track as bars, with its tempo,
/// key and time signature.
pub struct PitchView {
    pitch: Arc<PitchFeed>,
    spectrum: Arc<SpectrumFeed>,
    /// What the screen shows; starts as the pitch analysis, `v` toggles it for the session.
    mode: PitchMode,
    /// Bar layout; starts from config, `w` flips it for the session.
    bars: PitchBars,
}

impl PitchView {
    pub fn new(pitch: Arc<PitchFeed>, spectrum: Arc<SpectrumFeed>, cfg: &Config) -> Self {
        let bars = PitchBars::from_config(&cfg.values().jukebox.clone().unwrap_or_default());
        Self {
            pitch,
            spectrum,
            mode: PitchMode::Pitch,
            bars,
        }
    }
}

impl View for PitchView {
    /// Draw the info line, the bars and the labels, or a message centred like the jukebox
    /// messages.
    fn draw(&self, printer: &Printer<'_, '_>) {
        let (w, h) = (printer.size.x, printer.size.y);
        // Too small shows only a message, so the feeds have nothing to update.
        if self.mode == PitchMode::Spectrum {
            if let Some(n) = spectrum_drawn_bars(self.bars, w, h) {
                self.spectrum.note_drawn(n);
            }
            let lines = spectrum_lines(&self.spectrum.bars(), self.bars, w, h);
            if lines.len() == 1 && lines[0] == TOO_SMALL {
                JukeboxView::draw_status(printer, &lines[0]);
                return;
            }
            printer.with_color(ColorStyle::primary(), |p| {
                for (y, line) in lines.iter().enumerate() {
                    p.print((0, y), line);
                }
            });
            return;
        }
        if fits(w, h) {
            self.pitch.note_drawn(w);
        }
        let lines = pitch_lines(&self.pitch.state(), self.bars, w, h);
        if lines.len() == 1 {
            JukeboxView::draw_status(printer, &lines[0]);
            return;
        }
        let last = lines.len() - 1;
        for (y, line) in lines.iter().enumerate() {
            if y == 0 || y == last {
                printer.print((0, y), line);
            } else {
                printer.with_color(ColorStyle::primary(), |p| p.print((0, y), line));
            }
        }
    }

    fn required_size(&mut self, constraint: Vec2) -> Vec2 {
        constraint
    }

    fn on_event(&mut self, event: Event) -> EventResult {
        match event {
            Event::Char('w') => {
                self.bars = self.bars.toggled();
                EventResult::Consumed(None)
            }
            Event::Char('v') => {
                self.mode = self.mode.toggled();
                EventResult::Consumed(None)
            }
            _ => EventResult::Ignored,
        }
    }
}

impl ViewExt for PitchView {
    fn title(&self) -> String {
        "Pitch".to_string()
    }

    fn on_command(&mut self, _s: &mut Cursive, cmd: &Command) -> Result<CommandResult, String> {
        match cmd {
            Command::PitchView(mode) => {
                self.mode = mode.unwrap_or_else(|| self.mode.toggled());
                Ok(CommandResult::Consumed(None))
            }
            _ => Ok(CommandResult::Ignored),
        }
    }

    #[cfg(feature = "harness")]
    fn harness_state(&self) -> Option<crate::harness::HarnessState> {
        let state = match self.mode {
            PitchMode::Pitch => pitch_harness_state(&self.pitch.state()),
            PitchMode::Spectrum => spectrum_harness_state(&self.spectrum.bars()),
        };
        Some(crate::harness::HarnessState {
            view: "pitch".into(),
            state: Some(state.to_string()),
            tab: None,
            tabs: Vec::new(),
        })
    }
}

/// The rows of the Pitch view for a `width` x `height` area. A single line is a message;
/// otherwise line 0 is the info, the last line holds the pitch labels and the lines between
/// hold the bars, laid out as `layout` says.
fn pitch_lines(state: &PitchState, layout: PitchBars, width: usize, height: usize) -> Vec<String> {
    if !fits(width, height) {
        return vec![TOO_SMALL.to_string()];
    }
    let message = match state.status {
        PitchStatus::NotPlaying => Some("Nothing is playing."),
        PitchStatus::NoAnalysis => Some("No pitch analysis for this track."),
        PitchStatus::Loading => Some("Loading the pitch analysis..."),
        PitchStatus::Failed => Some("Pitch analysis failed; retrying."),
        PitchStatus::Ready(_) => None,
    };
    if let Some(message) = message {
        return vec![message.to_string()];
    }

    let info = match &state.info {
        Some(info) => info.chars().take(width).collect(),
        None if state.refreshing => "Loading tempo and key...".to_string(),
        None => "No tempo or key in the analysis.".to_string(),
    };
    let rows = height - 2;
    // The band drawn in each column (`None` for a gap or margin), the number of bands, and
    // the column of the first cell of band `i`.
    let n = bar_count(layout, width);
    let (offset, step) = bar_origin(layout, width, n);
    let band_at = |x: usize| -> Option<usize> {
        let x = x.checked_sub(offset)?;
        let (band, cell) = (x / step, x % step);
        (band < n && cell < 2.min(step)).then_some(band)
    };
    let cells: Vec<Vec<char>> = bands(&state.levels, n)
        .into_iter()
        .map(|v| bar_cells(v, rows))
        .collect();

    let mut lines = Vec::with_capacity(height);
    lines.push(info);
    for r in (0..rows).rev() {
        let line: String = (0..width)
            .map(|x| band_at(x).map_or(' ', |band| cells[band][r]))
            .collect();
        lines.push(line.trim_end().to_string());
    }
    let mut labels = vec![' '; width];
    for (pitch, name) in PITCH_NAMES.iter().enumerate() {
        let x = offset + step * label_column(pitch, n);
        for (i, c) in name.chars().enumerate() {
            if let Some(cell) = labels.get_mut(x + i) {
                *cell = c;
            }
        }
    }
    lines.push(
        labels
            .into_iter()
            .collect::<String>()
            .trim_end()
            .to_string(),
    );
    lines
}

/// Whether a `width` x `height` area is big enough for either mode.
fn fits(width: usize, height: usize) -> bool {
    width >= PITCH_MIN_W && height >= PITCH_MIN_H
}

/// How many bars fit in `width` columns.
fn bar_count(layout: PitchBars, width: usize) -> usize {
    match layout {
        PitchBars::Dense => width,
        PitchBars::Gapped => (width + 1) / 3,
    }
}

/// The first column and the column step of `n` bars centred in `width` columns.
fn bar_origin(layout: PitchBars, width: usize, n: usize) -> (usize, usize) {
    match layout {
        PitchBars::Dense => ((width - n) / 2, 1),
        PitchBars::Gapped => ((width - (3 * n - 1)) / 2, 3),
    }
}

/// How many spectrum bars to draw: an even count, so both halves match.
fn spectrum_bar_count(layout: PitchBars, width: usize) -> usize {
    (bar_count(layout, width) & !1).min(SPECTRUM_MAX_BARS)
}

/// The bar count a spectrum draw of a `width` x `height` area reports to the feed; `None`
/// when the area is too small, so a hidden or tiny view lets the feed park.
fn spectrum_drawn_bars(layout: PitchBars, width: usize, height: usize) -> Option<usize> {
    fits(width, height).then(|| spectrum_bar_count(layout, width))
}

/// The rows of the spectrum for a `width` x `height` area: every row holds bars, top row
/// first. Bars made for another bar count draw flat (the feed catches up on its next tick)
/// and a non-finite bar counts as 0.
fn spectrum_lines(bars: &[f32], layout: PitchBars, width: usize, height: usize) -> Vec<String> {
    if !fits(width, height) {
        return vec![TOO_SMALL.to_string()];
    }
    let n = spectrum_bar_count(layout, width);
    let (offset, step) = bar_origin(layout, width, n);
    let bars = if bars.len() == n { bars } else { &[] };
    let cells: Vec<Vec<char>> = (0..n)
        .map(|i| {
            let v = bars
                .get(i)
                .copied()
                .filter(|v| v.is_finite())
                .unwrap_or(0.0);
            bar_cells(v.clamp(0.0, 1.0), height)
        })
        .collect();
    (0..height)
        .rev()
        .map(|r| {
            let line: String = (0..width)
                .map(|x| {
                    let band = x.checked_sub(offset).and_then(|x| {
                        let (band, cell) = (x / step, x % step);
                        (band < n && cell < 2.min(step)).then_some(band)
                    });
                    band.map_or(' ', |band| cells[band][r])
                })
                .collect();
            line.trim_end().to_string()
        })
        .collect()
}

/// The state the harness reports for the Pitch view in spectrum mode.
#[cfg(any(test, feature = "harness"))]
fn spectrum_harness_state(bars: &[f32]) -> &'static str {
    if bars.iter().any(|&b| b > 0.0) {
        "spectrum_live"
    } else {
        "spectrum_silent"
    }
}

/// The state the harness reports for the Pitch view.
#[cfg(any(test, feature = "harness"))]
fn pitch_harness_state(state: &PitchState) -> &'static str {
    match state.status {
        PitchStatus::Ready(_) if state.info.is_some() => "ready",
        PitchStatus::Ready(_) if state.refreshing => "refreshing",
        PitchStatus::Ready(_) => "ready_no_info",
        PitchStatus::Loading => "loading",
        PitchStatus::Failed => "failed",
        PitchStatus::NoAnalysis => "none",
        PitchStatus::NotPlaying => "nothing",
    }
}

#[cfg(test)]
mod pitch_tests {
    use super::*;
    use crate::jukebox::model::AudioAnalysis;
    use crate::jukebox::pitch_feed::{PitchState, PitchStatus};
    use std::sync::Arc;

    fn state(status: PitchStatus, info: Option<&str>, refreshing: bool) -> PitchState {
        PitchState {
            status,
            levels: [1.0; 12],
            info: info.map(str::to_string),
            refreshing,
        }
    }

    fn ready(info: Option<&str>, refreshing: bool) -> PitchState {
        state(
            PitchStatus::Ready(Arc::new(AudioAnalysis::default())),
            info,
            refreshing,
        )
    }

    #[test]
    fn pitch_lines_too_small() {
        let st = ready(Some("120 BPM"), false);
        let small = vec!["Too small for the pitch view.".to_string()];
        assert_eq!(pitch_lines(&st, PitchBars::Dense, 34, 5), small);
        assert_eq!(pitch_lines(&st, PitchBars::Gapped, 35, 2), small);
        assert_eq!(small.len(), 1);
    }

    #[test]
    fn pitch_lines_messages() {
        for (status, msg) in [
            (PitchStatus::NotPlaying, "Nothing is playing."),
            (PitchStatus::NoAnalysis, "No pitch analysis for this track."),
            (PitchStatus::Loading, "Loading the pitch analysis..."),
            (PitchStatus::Failed, "Pitch analysis failed; retrying."),
        ] {
            let lines = pitch_lines(&state(status, None, false), PitchBars::Gapped, 40, 10);
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0], msg);
        }
    }

    #[test]
    fn pitch_lines_ready() {
        let lines = pitch_lines(&ready(Some("120 BPM"), false), PitchBars::Dense, 35, 5);
        assert_eq!(lines.len(), 5);
        assert!(lines[0].starts_with("120 BPM"));
        for line in &lines[1..4] {
            assert!(line.contains('\u{2588}'), "{line:?}");
        }
        assert!(lines[4].contains('C'));
        assert!(lines[4].contains("F#"));
        assert!(lines[4].contains('B'));
        for line in &lines {
            assert!(line.chars().count() <= 35, "{line:?}");
        }
    }

    #[test]
    fn pitch_lines_gapped() {
        let lines = pitch_lines(&ready(Some("120 BPM"), false), PitchBars::Gapped, 35, 5);
        assert_eq!(lines.len(), 5);
        let full = '\u{2588}';
        let mut first = None;
        let mut last = None;
        for line in &lines[1..4] {
            let chars: Vec<char> = line.chars().collect();
            let mut runs = Vec::new();
            let mut x = 0;
            while x < chars.len() {
                if chars[x] == full {
                    let start = x;
                    while x < chars.len() && chars[x] == full {
                        x += 1;
                    }
                    runs.push((start, x - start));
                } else {
                    assert_eq!(chars[x], ' ', "{line:?}");
                    x += 1;
                }
            }
            assert_eq!(runs.len(), 12, "{line:?}");
            assert!(runs.iter().all(|&(_, len)| len == 2), "{line:?}");
            for pair in runs.windows(2) {
                assert_eq!(pair[1].0, pair[0].0 + 3, "{line:?}");
            }
            first = Some(runs[0].0);
            last = Some(runs[11].0);
        }
        let labels: Vec<char> = lines[4].chars().collect();
        assert_eq!(labels[first.unwrap()], 'C');
        assert_eq!(labels[last.unwrap()], 'B');
        for line in &lines {
            assert!(line.chars().count() <= 35, "{line:?}");
        }
    }

    #[test]
    fn pitch_lines_ready_without_tempo() {
        let lines = pitch_lines(&ready(None, false), PitchBars::Dense, 35, 5);
        assert_eq!(lines[0], "No tempo or key in the analysis.");
        let lines = pitch_lines(&ready(None, true), PitchBars::Dense, 35, 5);
        assert_eq!(lines[0], "Loading tempo and key...");
    }

    #[test]
    fn pitch_harness_state_names() {
        assert_eq!(pitch_harness_state(&ready(Some("120 BPM"), false)), "ready");
        assert_eq!(pitch_harness_state(&ready(None, true)), "refreshing");
        assert_eq!(pitch_harness_state(&ready(None, false)), "ready_no_info");
        for (status, name) in [
            (PitchStatus::Loading, "loading"),
            (PitchStatus::Failed, "failed"),
            (PitchStatus::NoAnalysis, "none"),
            (PitchStatus::NotPlaying, "nothing"),
        ] {
            assert_eq!(pitch_harness_state(&state(status, None, false)), name);
        }
    }

    #[test]
    fn spectrum_lines_fill_every_row() {
        let lines = spectrum_lines(&[1.0; 12], PitchBars::Gapped, 35, 4);
        assert_eq!(lines.len(), 4);
        assert!(lines.iter().all(|l| l.contains('\u{2588}')));
    }

    fn margins(line: &str, width: usize) -> (usize, usize) {
        let chars: Vec<char> = line.chars().collect();
        let first = chars.iter().position(|&c| c == '\u{2588}').unwrap();
        let last = chars.iter().rposition(|&c| c == '\u{2588}').unwrap();
        (first, width - 1 - last)
    }

    #[test]
    fn spectrum_lines_odd_width_stays_centred() {
        for width in [36usize, 38] {
            let n = spectrum_bar_count(PitchBars::Gapped, width);
            assert_eq!(n, 12);
            let lines = spectrum_lines(&vec![1.0; n], PitchBars::Gapped, width, 4);
            let (l, r) = margins(&lines[0], width);
            assert!(l.abs_diff(r) <= 1, "{width}: {l} {r}");
        }
    }

    #[test]
    fn spectrum_lines_dense_uses_every_column_pair() {
        let lines = spectrum_lines(&[1.0; 40], PitchBars::Dense, 40, 4);
        assert_eq!(lines[0].chars().filter(|&c| c == '\u{2588}').count(), 40);
    }

    #[test]
    fn spectrum_lines_too_small() {
        let small = vec!["Too small for the pitch view.".to_string()];
        assert_eq!(spectrum_lines(&[], PitchBars::Gapped, 34, 3), small);
        assert_eq!(spectrum_lines(&[], PitchBars::Gapped, 35, 2), small);
    }

    #[test]
    fn spectrum_lines_with_another_bar_count_draw_flat() {
        // Bars made for another width would put the halves off centre: flat for a frame.
        for bars in [
            vec![1.0; 2],
            vec![1.0; 38],
            vec![1.0; 42],
            vec![f32::NAN; 40],
        ] {
            let lines = spectrum_lines(&bars, PitchBars::Dense, 40, 3);
            assert_eq!(lines.len(), 3);
            assert!(
                lines.iter().all(|l| l.is_empty()),
                "{}: {lines:?}",
                bars.len()
            );
        }
    }

    #[test]
    fn only_a_big_enough_area_fits() {
        assert!(fits(35, 3));
        assert!(!fits(34, 3));
        assert!(!fits(35, 2));
    }

    #[test]
    fn spectrum_bar_counts() {
        assert_eq!(spectrum_bar_count(PitchBars::Dense, 41), 40);
        assert_eq!(spectrum_bar_count(PitchBars::Dense, 5000), 1026);
        assert_eq!(spectrum_bar_count(PitchBars::Gapped, 35), 12);
    }

    /// A Pitch view in spectrum mode over a real spectrum feed, and the tap that feed drives.
    fn spectrum_view() -> (PitchView, Arc<crate::spectrum::SpectrumTap>) {
        use crate::events::EventManager;
        use crate::jukebox::analysis::test_support::manager_over;
        use crate::library::Library;
        use crate::queue::Queue;
        use crate::spotify::Spotify;

        let cfg = Config::new_for_test();
        let ev = EventManager::new_for_test();
        let spotify = Spotify::new_for_test(cfg.clone(), ev.clone());
        let library = Library::new_for_test(ev.clone(), spotify.clone(), cfg.clone());
        let queue = Arc::new(Queue::new(spotify.clone(), cfg.clone(), library));
        let analysis = Arc::new(manager_over("pitch-view-draw", Vec::new()));
        let pitch = PitchFeed::new(analysis, queue, ev.clone(), cfg.clone());
        let tap = crate::spectrum::SpectrumTap::new();
        let delay = std::time::Duration::from_millis(100);
        let tick = std::time::Duration::from_millis(33);
        let spectrum = SpectrumFeed::new(tap.clone(), spotify, ev, delay, tick);
        let mut view = PitchView::new(pitch, spectrum, &cfg);
        assert!(matches!(
            view.on_event(Event::Char('v')),
            EventResult::Consumed(_)
        ));
        (view, tap)
    }

    fn draw_at(view: &PitchView, size: Vec2) {
        use cursive::buffer::PrintBuffer;
        let theme = crate::theme::load(&None);
        let mut buffer = PrintBuffer::new();
        buffer.resize(size);
        let buffer = parking_lot::RwLock::new(buffer);
        view.draw(&Printer::new(size, &theme, &buffer));
    }

    #[test]
    fn drawing_a_too_small_spectrum_does_not_wake_the_feed() {
        let (view, tap) = spectrum_view();
        let wait = |limit_ms: u64, cond: &dyn Fn() -> bool| {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(limit_ms);
            while std::time::Instant::now() < end && !cond() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            cond()
        };
        // Too small, in both directions: the feed must stay parked with the tap off.
        for _ in 0..10 {
            draw_at(&view, Vec2::new(34, 5));
            draw_at(&view, Vec2::new(80, 2));
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        // The feed wakes only through note_drawn, so no report of a draw means it cannot have
        // been woken, however late its thread runs: this holds on any machine load. The
        // tap check is the end effect and is weaker on its own (a slow feed would pass it).
        assert_eq!(view.spectrum.draws_noted(), 0);
        assert!(!tap.is_active());
        // A draw that fits does report, and wakes the feed. Redraw while waiting: a single
        // draw can go stale if the feed thread is late.
        assert!(wait(3000, &|| {
            draw_at(&view, Vec2::new(80, 5));
            tap.is_active()
        }));
        assert!(view.spectrum.draws_noted() > 0);
    }

    #[test]
    fn a_too_small_spectrum_reports_no_draw() {
        assert_eq!(spectrum_drawn_bars(PitchBars::Gapped, 35, 3), Some(12));
        assert_eq!(spectrum_drawn_bars(PitchBars::Dense, 41, 3), Some(40));
        assert_eq!(spectrum_drawn_bars(PitchBars::Gapped, 34, 3), None);
        assert_eq!(spectrum_drawn_bars(PitchBars::Dense, 41, 2), None);
    }

    #[test]
    fn spectrum_harness_state_names() {
        assert_eq!(spectrum_harness_state(&[0.0, 0.0]), "spectrum_silent");
        assert_eq!(spectrum_harness_state(&[0.0, 0.2]), "spectrum_live");
    }
}
