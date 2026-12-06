# cavacore, vendored for ncspot

Source: the crates.io package cavacore 2.0.2 (MIT, see LICENSE), upstream
https://github.com/TornaxO7/cavacore-rs (archived). LICENSE, README.md and src/ are
copied unchanged from the published package; Cargo.toml is the package's original
manifest (Cargo.toml.orig).

The crate is excluded from the ncspot workspace, so `cargo fmt` and the workspace lints
leave it alone.

## Local changes

- src/lib.rs, `CavaBuilder::build`: the five FFT cut-off computations
  (`buffer_lower_cut_off` for bass, mid and treble, and the two `buffer_upper_cut_off`
  at a band change) cast the fraction `relative_cut_off[n]` to `u32` before multiplying
  by the half buffer size, which made it 0. Every bar then covered about one FFT bin from
  the bottom of its band. They now multiply in f64 and cast after, as cava's C
  cavacore does.
- src/lib.rs, `Cava::execute`, automatic sensitivity: the crate raised `sens` (by 1.002,
  and by 1.1 more while still calibrating) only when the input was all zeros. The C
  cavacore 0.9.1 raises it only when the input is not silent, so quiet input fills the
  height and silence leaves the sensitivity alone. The test is now `!is_silent`.
- src/lib.rs, `Cava::execute`: new samples were copied to the front of the input buffer
  in order, so each chunk ran forward while the chunks ran newest first, and every chunk
  edge broke the waveform (a tone grew a skirt of several percent on the bars below it).
  They are now copied in reversed, newest sample first, as the C cavacore does. That also
  puts the left channel of interleaved L,R audio in the first output half, as in C.
