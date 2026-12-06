//! A live spectrum of the audio ncspot plays.

pub mod feed;
pub mod tap;

pub use tap::{SpectrumTap, TapSink};

use std::time::Duration;

use crate::config::JukeboxConfig;

/// Longest accepted `[jukebox] spectrum_delay_ms`.
const MAX_DELAY_MS: u64 = 2000;
/// Delay between the audio entering the tap and the bars that show it.
const DEFAULT_DELAY_MS: u64 = 100;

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
}
