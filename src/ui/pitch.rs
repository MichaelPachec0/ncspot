use std::sync::Arc;

use cursive::event::{Event, EventResult};
use cursive::theme::ColorStyle;
use cursive::{Printer, Vec2, View};

use crate::config::Config;
use crate::jukebox::pitch::{PITCH_NAMES, PitchBars, bands, bar_cells, label_column};
use crate::jukebox::pitch_feed::{PitchFeed, PitchState, PitchStatus};
use crate::traits::ViewExt;
use crate::ui::jukebox::JukeboxView;

/// Smallest size of the Pitch view: the twelve labels need 35 columns, and the view needs a
/// line for the info, one for the bars and one for the labels.
const PITCH_MIN_W: usize = 35;
const PITCH_MIN_H: usize = 3;

/// The Pitch screen: the twelve pitch classes of the playing track as bars, with its tempo,
/// key and time signature.
pub struct PitchView {
    pitch: Arc<PitchFeed>,
    /// Bar layout; starts from config, `w` flips it for the session.
    bars: PitchBars,
}

impl PitchView {
    pub fn new(pitch: Arc<PitchFeed>, cfg: &Config) -> Self {
        let bars = PitchBars::from_config(&cfg.values().jukebox.clone().unwrap_or_default());
        Self { pitch, bars }
    }
}

impl View for PitchView {
    /// Draw the info line, the bars and the labels, or a message centred like the jukebox
    /// messages.
    fn draw(&self, printer: &Printer<'_, '_>) {
        let (w, h) = (printer.size.x, printer.size.y);
        self.pitch.note_drawn(w);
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
            _ => EventResult::Ignored,
        }
    }
}

impl ViewExt for PitchView {
    fn title(&self) -> String {
        "Pitch".to_string()
    }

    #[cfg(feature = "harness")]
    fn harness_state(&self) -> Option<crate::harness::HarnessState> {
        Some(crate::harness::HarnessState {
            view: "pitch".into(),
            state: Some(pitch_harness_state(&self.pitch.state()).to_string()),
            tab: None,
            tabs: Vec::new(),
        })
    }
}

/// The rows of the Pitch view for a `width` x `height` area. A single line is a message;
/// otherwise line 0 is the info, the last line holds the pitch labels and the lines between
/// hold the bars, laid out as `layout` says.
fn pitch_lines(state: &PitchState, layout: PitchBars, width: usize, height: usize) -> Vec<String> {
    if width < PITCH_MIN_W || height < PITCH_MIN_H {
        return vec!["Too small for the pitch view.".to_string()];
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
    let (n, offset, step) = match layout {
        PitchBars::Dense => (width, 0, 1),
        PitchBars::Gapped => {
            let n = (width + 1) / 3;
            (n, (width - (3 * n - 1)) / 2, 3)
        }
    };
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
}
