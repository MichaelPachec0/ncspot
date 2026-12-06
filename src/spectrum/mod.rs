//! A live spectrum of the audio ncspot plays.

pub mod feed;
pub mod tap;

pub use tap::{SpectrumTap, TapSink};

use std::time::Duration;

use crate::config::{ExperimentalConfig, JukeboxConfig};

/// Longest accepted `[jukebox] spectrum_delay_ms`.
const MAX_DELAY_MS: u64 = 2000;
/// Delay between the audio entering the tap and the bars that show it.
const DEFAULT_DELAY_MS: u64 = 100;
/// Accepted `[experimental] spectrum_tick_ms`.
const MIN_TICK_MS: u64 = 16;
const MAX_TICK_MS: u64 = 100;
const DEFAULT_TICK_MS: u64 = 33;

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
pub fn spectrum_delay(c: &JukeboxConfig) -> Duration {
    let ms = match c.spectrum_delay_ms {
        None => DEFAULT_DELAY_MS,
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
    fn spectrum_delay_defaults_and_clamps() {
        let c = |v| JukeboxConfig {
            spectrum_delay_ms: v,
            ..Default::default()
        };
        assert_eq!(spectrum_delay(&c(None)), Duration::from_millis(100));
        assert_eq!(spectrum_delay(&c(Some(0))), Duration::ZERO);
        assert_eq!(spectrum_delay(&c(Some(2000))), Duration::from_millis(2000));
        assert_eq!(spectrum_delay(&c(Some(9000))), Duration::from_millis(2000));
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
