// The pitch logic below is ported from spotatui
// (https://github.com/LargeModGames/spotatui, commit 0ae9d3df), MIT License:
//
// Copyright (c) 2021 Alexander Keliris
// Copyright (c) 2025 LargeModGames
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

//! Pure logic of the jukebox Pitch view: chroma bars from the audio analysis, the
//! tempo and key line, and the smoothing and drawing helpers.

use std::time::Duration;

use crate::config::JukeboxConfig;
use crate::jukebox::model::{AudioAnalysis, Section, Segment};
use crate::model::playable::Playable;

/// Loudness (dB) at and below which the bars are empty.
const QUIET_DB: f64 = -40.0;
/// Speed of the rise of a level toward a higher target (per second).
const RISE_RATE: f32 = 35.0;
/// Acceleration of the fall of a level toward a lower target.
const GRAVITY: f32 = 4.0;
/// Longest time step `PitchLevels::step` accepts.
const MAX_DT: Duration = Duration::from_millis(100);
/// A level this close to its target counts as settled.
const SETTLE_EPSILON: f32 = 1.0 / 1000.0;

pub const PITCH_NAMES: [&str; 12] = [
    "C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B",
];

/// The fraction of a glide of `span` seconds that `elapsed` seconds cover; a span of
/// zero or less is complete.
fn fraction(elapsed: f64, span: f64) -> f64 {
    if span <= 0.0 {
        1.0
    } else {
        (elapsed / span).clamp(0.0, 1.0)
    }
}

fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

fn pitch_at(seg: &Segment, i: usize) -> f64 {
    let p = seg.pitches.get(i).copied().unwrap_or(0.0);
    if p.is_finite() {
        p.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Loudness in dB at `position_s`, within segment `cur` (followed by `next`).
fn loudness_at(cur: &Segment, next: Option<&Segment>, position_s: f64) -> f64 {
    let t = position_s - cur.start;
    let peak_time = cur.loudness_max_time;
    if t < peak_time {
        return lerp(cur.loudness_start, cur.loudness_max, fraction(t, peak_time));
    }
    match next {
        Some(next) => {
            let from = cur.start + peak_time;
            lerp(
                cur.loudness_max,
                next.loudness_start,
                fraction(position_s - from, next.start - from),
            )
        }
        None => cur.loudness_max,
    }
}

/// The heights (0..=1) of the twelve pitch bars at `position_s`.
pub fn pitch_bars(a: &AudioAnalysis, position_s: f64) -> [f32; 12] {
    let mut bars = [0.0f32; 12];
    let idx = a.segments.partition_point(|s| s.start <= position_s);
    let Some(cur) = idx.checked_sub(1).and_then(|i| a.segments.get(i)) else {
        return bars;
    };
    let next = a.segments.get(idx);
    let loudness = loudness_at(cur, next, position_s);
    let scale = ((loudness - QUIET_DB) / -QUIET_DB).clamp(0.0, 1.0);
    for (i, bar) in bars.iter_mut().enumerate() {
        let p = match next {
            Some(n) => lerp(
                pitch_at(cur, i),
                pitch_at(n, i),
                fraction(position_s - cur.start, n.start - cur.start),
            ),
            None => pitch_at(cur, i),
        };
        let v = p * scale;
        *bar = if v.is_finite() {
            v.clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
    }
    bars
}

/// The section playing at `position_s`: the last one started, else the first.
pub fn section_at(a: &AudioAnalysis, position_s: f64) -> Option<&Section> {
    let idx = a.sections.partition_point(|s| s.start <= position_s);
    a.sections.get(idx.saturating_sub(1))
}

/// The key as text, such as `F# minor`; `?` when the key is missing or out of range.
pub fn key_label(key: Option<f64>, mode: Option<f64>) -> String {
    let name = key
        .filter(|k| k.is_finite())
        .map(f64::round)
        .filter(|k| (0.0..12.0).contains(k))
        .map(|k| PITCH_NAMES[k as usize]);
    let Some(name) = name else {
        return "?".into();
    };
    match mode.filter(|m| m.is_finite()).map(f64::round) {
        Some(0.0) => format!("{name} minor"),
        Some(1.0) => format!("{name} major"),
        _ => name.into(),
    }
}

fn percent(confidence: Option<f64>) -> String {
    match confidence.filter(|c| c.is_finite()) {
        Some(c) => format!("{:.0}%", c * 100.0),
        None => "?%".into(),
    }
}

/// The tempo, key and time signature of a section, in the long form with confidences,
/// or the short form when the long one is wider than `width`. `None` without a tempo.
pub fn info_line(s: &Section, width: usize) -> Option<String> {
    let tempo = s.tempo.filter(|t| t.is_finite())?;
    let key = key_label(s.key, s.mode);
    let signature = match s.time_signature.filter(|t| t.is_finite()) {
        Some(t) => format!("{t:.0}"),
        None => "?".into(),
    };
    let long = format!(
        "{:.0} BPM ({})  {} ({})  {}/4 ({})",
        tempo,
        percent(s.tempo_confidence),
        key,
        percent(s.key_confidence),
        signature,
        percent(s.time_signature_confidence),
    );
    if long.chars().count() <= width {
        Some(long)
    } else {
        Some(format!("{tempo:.0} BPM  {key}  {signature}/4"))
    }
}

/// Smoothed bar levels: they rise fast and fall with gravity.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct PitchLevels {
    pub levels: [f32; 12],
    fall: [f32; 12],
}

impl PitchLevels {
    pub fn step(&mut self, target: [f32; 12], dt: Duration) {
        let dt = dt.min(MAX_DT).as_secs_f32();
        for ((level, fall), &target) in self.levels.iter_mut().zip(&mut self.fall).zip(&target) {
            if target > *level {
                *level += (target - *level) * (1.0 - (-RISE_RATE * dt).exp());
                *fall = 0.0;
            } else if target < *level {
                *fall += GRAVITY * dt;
                *level = (*level - *fall * dt).max(target);
            } else {
                *fall = 0.0;
            }
        }
    }

    /// Whether every level is within 1/1000 of its target.
    pub fn settled(&self, target: &[f32; 12]) -> bool {
        self.levels
            .iter()
            .zip(target)
            .all(|(l, t)| (l - t).abs() <= SETTLE_EPSILON)
    }
}

/// How the Pitch view lays out its bars.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PitchBars {
    /// Bars two cells wide with a one-cell gap, centred.
    Gapped,
    /// One bar per column across the full width.
    Dense,
}

impl PitchBars {
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "gapped" => Self::Gapped,
            "dense" => Self::Dense,
            other => {
                log::warn!("unknown pitch_bars '{other}', using gapped");
                Self::Gapped
            }
        }
    }

    /// The layout set by `[jukebox] pitch_bars`; gapped when unset or unknown.
    pub fn from_config(c: &JukeboxConfig) -> Self {
        c.pitch_bars
            .as_deref()
            .map(Self::parse)
            .unwrap_or(Self::Gapped)
    }

    /// The other layout.
    pub fn toggled(self) -> Self {
        match self {
            Self::Gapped => Self::Dense,
            Self::Dense => Self::Gapped,
        }
    }
}

/// `n` bar heights interpolated from the twelve levels.
pub fn bands(levels: &[f32; 12], n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| {
            let x = if n > 1 {
                i as f32 * 11.0 / (n - 1) as f32
            } else {
                0.0
            };
            let lo = (x.floor() as usize).min(11);
            let hi = (lo + 1).min(11);
            levels[lo] + (levels[hi] - levels[lo]) * (x - lo as f32)
        })
        .collect()
}

/// The column of the label of `pitch` (0..12) among `n` columns.
pub fn label_column(pitch: usize, n: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    ((pitch as f32 * (n - 1) as f32 / 11.0).round() as usize).min(n - 1)
}

/// The cells of a bar of `rows` rows, bottom first, in eighths of a block.
pub fn bar_cells(value: f32, rows: usize) -> Vec<char> {
    let value = if value.is_finite() { value } else { 0.0 };
    let eighths = (value.clamp(0.0, 1.0) * rows as f32 * 8.0).round() as usize;
    (0..rows)
        .map(|r| {
            if eighths >= (r + 1) * 8 {
                '\u{2588}'
            } else if eighths > r * 8 {
                char::from_u32(0x2580 + (eighths - r * 8) as u32).unwrap_or(' ')
            } else {
                ' '
            }
        })
        .collect()
}

/// The Spotify id to fetch the pitch analysis of, for tracks only (not local files or
/// episodes).
pub fn pitch_track_id(p: &Playable) -> Option<String> {
    match p {
        Playable::Track(t) if !t.is_local => t.id.clone(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pitch_bars_from_config() {
        let cfg = |v: Option<&str>| crate::config::JukeboxConfig {
            pitch_bars: v.map(str::to_string),
            ..Default::default()
        };
        assert_eq!(
            PitchBars::from_config(&cfg(Some("dense"))),
            PitchBars::Dense
        );
        assert_eq!(
            PitchBars::from_config(&cfg(Some("gapped"))),
            PitchBars::Gapped
        );
        assert_eq!(PitchBars::from_config(&cfg(None)), PitchBars::Gapped);
        assert_eq!(
            PitchBars::from_config(&cfg(Some("bogus"))),
            PitchBars::Gapped
        );
    }

    #[test]
    fn pitch_bars_toggle() {
        assert_eq!(PitchBars::Gapped.toggled(), PitchBars::Dense);
        assert_eq!(PitchBars::Dense.toggled(), PitchBars::Gapped);
    }
    use crate::model::episode::Episode;
    use crate::model::track::Track;

    fn seg(
        start: f64,
        duration: f64,
        loud_start: f64,
        loud_max: f64,
        loud_max_time: f64,
        pitch0: f64,
    ) -> Segment {
        let mut pitches = vec![0.0; 12];
        pitches[0] = pitch0;
        Segment {
            start,
            duration,
            confidence: 1.0,
            loudness_start: loud_start,
            loudness_max: loud_max,
            loudness_max_time: loud_max_time,
            loudness_end: 0.0,
            pitches,
            timbre: Vec::new(),
        }
    }

    fn analysis(segments: Vec<Segment>) -> AudioAnalysis {
        AudioAnalysis {
            segments,
            ..Default::default()
        }
    }

    fn section(start: f64) -> Section {
        Section {
            start,
            ..Default::default()
        }
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn bars_before_first_segment_are_zero() {
        let a = analysis(vec![seg(1.0, 1.0, 0.0, 0.0, 0.0, 1.0)]);
        assert_eq!(pitch_bars(&a, 0.5), [0.0; 12]);
    }

    #[test]
    fn bars_scale_by_loudness() {
        let a = analysis(vec![seg(0.0, 1.0, -20.0, -20.0, 0.0, 1.0)]);
        assert!(close(pitch_bars(&a, 0.1)[0], 0.5));
    }

    #[test]
    fn bars_glide_to_next_segment() {
        let a = analysis(vec![
            seg(0.0, 1.0, 0.0, 0.0, 0.0, 0.0),
            seg(1.0, 1.0, 0.0, 0.0, 0.0, 1.0),
        ]);
        assert!(close(pitch_bars(&a, 0.5)[0], 0.5));
    }

    #[test]
    fn bars_clamp_pitches_and_pad_short_vectors() {
        let mut s = seg(0.0, 1.0, 0.0, 0.0, 0.0, 1.7);
        s.pitches.truncate(3);
        let bars = pitch_bars(&analysis(vec![s]), 0.1);
        assert_eq!(bars[0], 1.0);
        assert!(bars[3..].iter().all(|&b| b == 0.0));
    }

    #[test]
    fn bars_survive_degenerate_segments() {
        let a = analysis(vec![
            seg(0.0, 1.0, 0.0, 0.0, 0.0, 0.5),
            seg(0.0, 1.0, -10.0, -5.0, 0.2, 0.7),
            seg(1.0, 1.0, -10.0, -5.0, 5.0, 0.7),
            seg(2.0, 1.0, -10.0, -5.0, 0.2, 0.7),
        ]);
        let mut t = -0.5;
        while t < 4.0 {
            for b in pitch_bars(&a, t) {
                assert!(b.is_finite() && (0.0..=1.0).contains(&b), "{b} at {t}");
            }
            t += 0.05;
        }
    }

    #[test]
    fn quiet_is_zero() {
        let a = analysis(vec![seg(0.0, 1.0, -60.0, -60.0, 0.0, 1.0)]);
        assert_eq!(pitch_bars(&a, 0.1), [0.0; 12]);
    }

    #[test]
    fn section_at_picks_last_started_else_first() {
        let a = AudioAnalysis {
            sections: vec![section(0.0), section(10.0), section(20.0)],
            ..Default::default()
        };
        assert_eq!(section_at(&a, 15.0).unwrap().start, 10.0);
        let b = AudioAnalysis {
            sections: vec![section(5.0), section(10.0)],
            ..Default::default()
        };
        assert_eq!(section_at(&b, 1.0).unwrap().start, 5.0);
        assert!(section_at(&AudioAnalysis::default(), 1.0).is_none());
    }

    #[test]
    fn key_labels() {
        assert_eq!(key_label(Some(6.0), Some(0.0)), "F# minor");
        assert_eq!(key_label(Some(0.0), Some(1.0)), "C major");
        assert_eq!(key_label(Some(9.0), Some(-1.0)), "A");
        assert_eq!(key_label(Some(-1.0), Some(1.0)), "?");
        assert_eq!(key_label(Some(12.0), None), "?");
        assert_eq!(key_label(None, None), "?");
    }

    #[test]
    fn info_line_formats() {
        let mut s = Section {
            tempo: Some(120.4),
            tempo_confidence: Some(0.8),
            key: Some(6.0),
            key_confidence: Some(0.61),
            mode: Some(0.0),
            time_signature: Some(4.0),
            time_signature_confidence: Some(1.0),
            ..Default::default()
        };
        assert_eq!(
            info_line(&s, 80).unwrap(),
            "120 BPM (80%)  F# minor (61%)  4/4 (100%)"
        );
        assert_eq!(info_line(&s, 35).unwrap(), "120 BPM  F# minor  4/4");
        s.time_signature = None;
        s.time_signature_confidence = None;
        s.key_confidence = None;
        assert_eq!(
            info_line(&s, 80).unwrap(),
            "120 BPM (80%)  F# minor (?%)  ?/4 (?%)"
        );
        s.tempo = None;
        assert_eq!(info_line(&s, 80), None);
    }

    #[test]
    fn levels_rise_fast_and_fall_with_gravity() {
        let dt = Duration::from_millis(16);
        let mut l = PitchLevels::default();
        for _ in 0..20 {
            l.step([1.0; 12], dt);
        }
        assert!(l.levels[0] > 0.99);
        l.step([0.0; 12], dt);
        assert!(l.levels[0] > 0.99 && l.levels[0] < 1.0);
        for _ in 0..50 {
            l.step([0.0; 12], dt);
        }
        assert_eq!(l.levels[0], 0.0);
        assert!(l.settled(&[0.0; 12]));
        assert!(!l.settled(&[0.5; 12]));
    }

    #[test]
    fn step_caps_dt() {
        let mut a = PitchLevels::default();
        let mut b = PitchLevels::default();
        a.step([1.0; 12], Duration::from_secs(5));
        b.step([1.0; 12], Duration::from_millis(100));
        assert_eq!(a, b);
    }

    #[test]
    fn bands_interpolate() {
        let mut l = [0.0f32; 12];
        l[1] = 1.0;
        assert_eq!(bands(&l, 12), l.to_vec());
        let b = bands(&l, 23);
        assert_eq!(b.len(), 23);
        assert!(close(b[1], 0.5));
        assert_eq!(bands(&l, 0).len(), 0);
        assert_eq!(bands(&l, 1).len(), 1);
    }

    #[test]
    fn labels_spread() {
        assert_eq!(label_column(0, 12), 0);
        assert_eq!(label_column(11, 12), 11);
        assert_eq!(label_column(11, 23), 22);
        for n in 12..=40 {
            let mut cols: Vec<usize> = (0..12).map(|p| label_column(p, n)).collect();
            cols.dedup();
            assert_eq!(cols.len(), 12, "n = {n}");
        }
    }

    #[test]
    fn bar_cells_eighths() {
        assert_eq!(bar_cells(1.0, 2), vec!['\u{2588}', '\u{2588}']);
        assert_eq!(bar_cells(0.5, 2), vec!['\u{2588}', ' ']);
        assert_eq!(bar_cells(0.5625, 2), vec!['\u{2588}', '\u{2581}']);
        assert_eq!(bar_cells(0.0, 3), vec![' ', ' ', ' ']);
    }

    fn track(id: Option<&str>, is_local: bool) -> Track {
        Track {
            id: id.map(str::to_string),
            uri: "spotify:track:abc".to_string(),
            title: "title".to_string(),
            track_number: 1,
            disc_number: 1,
            duration: 1000,
            artists: vec!["artist".into()],
            artist_ids: Vec::new(),
            album: Some("album".into()),
            album_id: None,
            album_artists: Vec::new(),
            cover_url: None,
            url: String::new(),
            added_at: None,
            list_index: 0,
            is_local,
            is_playable: Some(true),
        }
    }

    #[test]
    fn pitch_track_id_only_for_spotify_tracks() {
        let t = |id, local| Playable::Track(track(id, local));
        assert_eq!(pitch_track_id(&t(Some("abc"), false)), Some("abc".into()));
        assert_eq!(pitch_track_id(&t(Some("abc"), true)), None);
        assert_eq!(pitch_track_id(&t(None, false)), None);
        let episode = Playable::Episode(Episode {
            id: "ep".into(),
            uri: "spotify:episode:ep".into(),
            duration: 1000,
            name: "name".into(),
            description: String::new(),
            release_date: String::new(),
            cover_url: None,
            added_at: None,
            list_index: 0,
        });
        assert_eq!(pitch_track_id(&episode), None);
    }
}
