# cavacore, vendored for ncspot

Source: the crates.io package cavacore 2.0.2 (MIT, see LICENSE), upstream
https://github.com/TornaxO7/cavacore-rs (archived). LICENSE and README.md are copied
unchanged from the published package, src/ is the published source with the local changes
listed below, and Cargo.toml is the package's original manifest (Cargo.toml.orig).

The crate is excluded from the ncspot workspace, so the workspace lints do not apply to
it. A top-level `cargo fmt` still formats it, as it follows path dependencies.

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
- src/lib.rs, `Cava::execute`, automatic sensitivity: the crate did not damp the smoothing
  memory. As in C cavacore 0.9.1, with autosens on each bar's memory is now
  `out * (1 - div / 20)` with `div = 1 / (max(1 - out, 0) + 1)`, so it decays faster the
  nearer the bar is to the top; the output itself is left undamped.
- src/lib.rs, tests: four tests cover the damping. `autosens_damps_the_memory_like_c`
  checks the memory against that formula with autosens on;
  `damping_above_the_top_counts_the_distance_as_zero` checks a bar above the top;
  `overshoot_is_decided_on_the_undamped_output` checks the overshoot test uses the output
  before damping; `without_autosens_the_memory_is_the_output` checks that the memory equals
  the output with autosens off.

## Running the vendored tests

The crate is outside the workspace, so `cargo test` at the top does not run its tests.
Run them from the top of the ncspot tree:

    CARGO_TARGET_DIR=target cargo test --offline --manifest-path vendor/cavacore/Cargo.toml

`CARGO_TARGET_DIR=target` keeps the build in ncspot's ignored `target/` directory. A
`Cargo.lock` that cargo may write next to the crate's manifest is ignored by
vendor/cavacore/.gitignore; it is not part of the vendored crate and can be deleted.

## Known differences from C cavacore 0.9.1

- The cut-off frequencies are computed in f64; C uses f32, so a bar edge that falls
  right on an FFT bin boundary can land one bin apart.
- The frame rate estimate divides in floating point; C divides the integers
  `rate * channels * frame_skip / new_samples` before converting, so the estimate and the
  fall speed derived from it differ slightly.
