//! A live spectrum of the audio ncspot plays.

pub mod feed;
pub mod tap;

pub use tap::{SpectrumTap, TapSink};
