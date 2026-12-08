//! A live spectrum of the audio ncspot plays.

pub mod feed;
pub mod tap;

pub use tap::{SpectrumTap, TapSink};

use std::time::Duration;

use crate::config::{ExperimentalConfig, JukeboxConfig};

/// Longest accepted `[jukebox] spectrum_delay_ms`.
const MAX_DELAY_MS: u64 = 2000;
/// Default delay for an audio backend without a measurement.
const DEFAULT_DELAY_MS: u64 = 100;

/// Accepted `[experimental] spectrum_tick_ms`.
const MIN_TICK_MS: u64 = 16;
const MAX_TICK_MS: u64 = 100;
const DEFAULT_TICK_MS: u64 = 33;

/// Default delay between the audio entering the tap and the bars that show it, by the audio
/// backend in use. Measured on PipeWire 1.6.11 as the time from the tap's paced stamp until
/// the audio leaves the graph: alsa 507-515 ms, rodio 567-576 ms, pulseaudio 38 ms. A
/// low-latency client playing at the same time makes alsa and pulseaudio about 35 ms shorter.
/// With about 21 ms of speaker buffer on top (inferred, not measured), these defaults show the
/// bars up to about 35 ms early, or up to about 10 ms late on alsa beside such a client; early
/// was preferred over late. The fallback for other backends was not measured. Other setups
/// differ; users tune `spectrum_delay_ms`.
fn default_delay_ms(backend: &str) -> u64 {
    match backend {
        "alsa" => 500,
        "rodio" => 575,
        "pulseaudio" => 25,
        _ => DEFAULT_DELAY_MS,
    }
}

/// What the Pitch screen shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PitchMode {
    /// The twelve pitch classes of the track.
    Pitch,
    /// A live spectrum of the played audio.
    Spectrum,
}

impl PitchMode {
    pub const ALL: [Self; 2] = [Self::Pitch, Self::Spectrum];

    /// The name `:pitchview <name>` takes.
    pub fn name(self) -> &'static str {
        match self {
            Self::Pitch => "pitch",
            Self::Spectrum => "spectrum",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.name() == s)
    }

    pub fn toggled(self) -> Self {
        match self {
            Self::Pitch => Self::Spectrum,
            Self::Spectrum => Self::Pitch,
        }
    }
}

/// How long the feed holds tapped audio back, so the bars line up with what is heard.
/// `backend` is the name of the audio backend in use; it picks the default when
/// `spectrum_delay_ms` is not set.
pub fn spectrum_delay(c: &JukeboxConfig, backend: &str) -> Duration {
    let ms = match c.spectrum_delay_ms {
        None => default_delay_ms(backend),
        Some(v) if v > MAX_DELAY_MS => {
            log::warn!("spectrum_delay_ms {v} is over {MAX_DELAY_MS}, using {MAX_DELAY_MS}");
            MAX_DELAY_MS
        }
        Some(v) => v,
    };
    Duration::from_millis(ms)
}

/// Time between two updates of the spectrum, from `[experimental] spectrum_tick_ms`.
pub fn spectrum_tick(c: &ExperimentalConfig) -> Duration {
    let ms = match c.spectrum_tick_ms {
        None => DEFAULT_TICK_MS,
        Some(v) if !(MIN_TICK_MS..=MAX_TICK_MS).contains(&v) => {
            let clamped = v.clamp(MIN_TICK_MS, MAX_TICK_MS);
            log::warn!(
                "spectrum_tick_ms {v} is outside {MIN_TICK_MS} to {MAX_TICK_MS}, using {clamped}"
            );
            clamped
        }
        Some(v) => v,
    };
    Duration::from_millis(ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spectrum_delay_defaults_per_backend() {
        let c = JukeboxConfig::default();
        let ms = |b| spectrum_delay(&c, b);
        assert_eq!(ms("alsa"), Duration::from_millis(500));
        assert_eq!(ms("rodio"), Duration::from_millis(575));
        assert_eq!(ms("pulseaudio"), Duration::from_millis(25));
        assert_eq!(ms("portaudio"), Duration::from_millis(100));
        assert_eq!(ms(""), Duration::from_millis(100));
    }

    #[test]
    fn spectrum_delay_explicit_value_wins_and_clamps() {
        let c = |v| JukeboxConfig {
            spectrum_delay_ms: v,
            ..Default::default()
        };
        for b in ["alsa", "rodio", "pulseaudio", "portaudio"] {
            assert_eq!(spectrum_delay(&c(Some(0)), b), Duration::ZERO);
            assert_eq!(spectrum_delay(&c(Some(40)), b), Duration::from_millis(40));
            assert_eq!(
                spectrum_delay(&c(Some(2000)), b),
                Duration::from_millis(2000)
            );
            assert_eq!(
                spectrum_delay(&c(Some(9000)), b),
                Duration::from_millis(2000)
            );
        }
    }

    #[test]
    fn spectrum_tick_defaults_and_clamps() {
        let c = |v| ExperimentalConfig {
            spectrum_tick_ms: v,
        };
        assert_eq!(spectrum_tick(&c(None)), Duration::from_millis(33));
        assert_eq!(spectrum_tick(&c(Some(16))), Duration::from_millis(16));
        assert_eq!(spectrum_tick(&c(Some(100))), Duration::from_millis(100));
        assert_eq!(spectrum_tick(&c(Some(0))), Duration::from_millis(16));
        assert_eq!(spectrum_tick(&c(Some(15))), Duration::from_millis(16));
        assert_eq!(spectrum_tick(&c(Some(101))), Duration::from_millis(100));
    }
}
