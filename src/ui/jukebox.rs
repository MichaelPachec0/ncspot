use parking_lot::RwLock;
use std::sync::Arc;

use cursive::Cursive;
use cursive::event::{Event, EventResult, Key};
use cursive::theme::{ColorStyle, ColorType, PaletteColor};
use cursive::{Printer, Vec2, View};

use crate::command::Command;
use crate::commands::CommandResult;
use crate::config::Config;
use crate::jukebox::graph::Edge;
use crate::jukebox::pitch::{PITCH_NAMES, PitchBars, bands, bar_cells, label_column};
use crate::jukebox::pitch_feed::{PitchFeed, PitchState, PitchStatus};
use crate::jukebox::{Jukebox, SongState, ViewMode};
use crate::queue::Queue;
use crate::traits::{ListItem, ViewExt};

/// Default cap on the blitted image's longest edge, in pixels. Larger = sharper but heavier
/// to transmit each frame. Overridable via `[jukebox] graphics_max_px`.
#[cfg(feature = "jukebox-graphics")]
const DEFAULT_MAX_PX: usize = 1280;

/// Minimum interval between image blits. Each blit writes the whole image to the terminal
/// synchronously in the UI loop, so an uncapped rate (e.g. during rapid branching) starves
/// keyboard input. The pending frame is kept and blitted on a later tick.
#[cfg(feature = "jukebox-graphics")]
const MIN_BLIT_INTERVAL_MS: u128 = 200;

/// Fixed kitty image/placement id for the jukebox (distinct value to avoid colliding with
/// auto-assigned ids). Reusing it makes each frame replace the previous in place.
#[cfg(feature = "jukebox-graphics")]
const JUKEBOX_KITTY_ID: u32 = 0x6E63_7370; // "ncsp"

/// Width (columns) of the Split-view side panel that holds the dial read-out.
const SPLIT_PANEL_W: usize = 32;

/// Smallest size of the Pitch view: the twelve labels need 35 columns, and the view needs a
/// line for the info, one for the bars and one for the labels.
const PITCH_MIN_W: usize = 35;
const PITCH_MIN_H: usize = 3;

#[cfg(feature = "jukebox-graphics")]
#[derive(Clone, PartialEq)]
struct ImageRequest {
    offset: Vec2,
    size: Vec2, // cells
    key: crate::jukebox::render::RenderKey,
    bg: [u8; 4], // opaque image background, from the theme
}

/// Convert a cursive theme colour to opaque RGBA for the image background. Concrete colours
/// map directly; terminal-palette colours use standard ANSI approximations; `TerminalDefault`
/// (whose real RGB is unknown to us) falls back to black, a safe dark backdrop.
#[cfg(feature = "jukebox-graphics")]
fn theme_bg_rgba(color: cursive::theme::Color) -> [u8; 4] {
    use cursive::theme::{BaseColor, Color};
    let base = |b: BaseColor, light: bool| -> [u8; 3] {
        match (b, light) {
            (BaseColor::Black, false) => [0, 0, 0],
            (BaseColor::Red, false) => [205, 0, 0],
            (BaseColor::Green, false) => [0, 205, 0],
            (BaseColor::Yellow, false) => [205, 205, 0],
            (BaseColor::Blue, false) => [0, 0, 238],
            (BaseColor::Magenta, false) => [205, 0, 205],
            (BaseColor::Cyan, false) => [0, 205, 205],
            (BaseColor::White, false) => [229, 229, 229],
            (BaseColor::Black, true) => [127, 127, 127],
            (BaseColor::Red, true) => [255, 0, 0],
            (BaseColor::Green, true) => [0, 255, 0],
            (BaseColor::Yellow, true) => [255, 255, 0],
            (BaseColor::Blue, true) => [92, 92, 255],
            (BaseColor::Magenta, true) => [255, 0, 255],
            (BaseColor::Cyan, true) => [0, 255, 255],
            (BaseColor::White, true) => [255, 255, 255],
        }
    };
    let low = |v: u8| ((v as u16 * 51).min(255)) as u8;
    let [r, g, b] = match color {
        Color::Rgb(r, g, b) => [r, g, b],
        Color::RgbLowRes(r, g, b) => [low(r), low(g), low(b)],
        Color::Dark(c) => base(c, false),
        Color::Light(c) => base(c, true),
        Color::TerminalDefault => [0, 0, 0],
    };
    [r, g, b, 255]
}

pub struct JukeboxView {
    jukebox: Arc<Jukebox>,
    queue: Arc<Queue>,
    cfg: Arc<Config>,
    selected_beat: RwLock<Option<usize>>,
    pitch: Arc<PitchFeed>,
    /// Bar layout of the Pitch view; starts from config, `w` flips it for the session.
    pitch_bars: RwLock<PitchBars>,
    #[cfg(feature = "jukebox-graphics")]
    font_size: Vec2,
    #[cfg(feature = "jukebox-graphics")]
    desired: RwLock<Option<ImageRequest>>,
    #[cfg(feature = "jukebox-graphics")]
    rendered: RwLock<Option<ImageRequest>>,
    #[cfg(feature = "jukebox-graphics")]
    blit_count: std::sync::atomic::AtomicU32,
    #[cfg(feature = "jukebox-graphics")]
    last_blit: parking_lot::Mutex<std::time::Instant>,
}

impl JukeboxView {
    pub fn new(
        jukebox: Arc<Jukebox>,
        queue: Arc<Queue>,
        cfg: Arc<Config>,
        pitch: Arc<PitchFeed>,
    ) -> Self {
        let pitch_bars = PitchBars::from_config(&cfg.values().jukebox.clone().unwrap_or_default());
        Self {
            jukebox,
            queue,
            cfg,
            selected_beat: RwLock::new(None),
            pitch_bars: RwLock::new(pitch_bars),
            pitch,
            #[cfg(feature = "jukebox-graphics")]
            font_size: crate::ui::image_render::font_size(),
            #[cfg(feature = "jukebox-graphics")]
            desired: RwLock::new(None),
            #[cfg(feature = "jukebox-graphics")]
            rendered: RwLock::new(None),
            #[cfg(feature = "jukebox-graphics")]
            blit_count: std::sync::atomic::AtomicU32::new(0),
            #[cfg(feature = "jukebox-graphics")]
            last_blit: parking_lot::Mutex::new(std::time::Instant::now()),
        }
    }

    /// Whether to draw the full branch web for `layout`, and the cap on branches drawn
    /// (0 = unlimited). Read live from `[jukebox]` config each draw.
    fn branch_render(&self, layout: &str) -> (bool, usize) {
        let jb = self.cfg.values().jukebox.clone().unwrap_or_default();
        let show_all = jb.show_all_branches.unwrap_or(true);
        let layouts = jb.branch_layouts.unwrap_or_else(|| {
            vec![
                "linear".to_string(),
                "radial".to_string(),
                "split".to_string(),
            ]
        });
        let show_web = show_all && layouts.iter().any(|l| l == layout);
        (show_web, jb.max_branches_drawn.unwrap_or(0))
    }

    /// The non-active branch edges to draw (respecting the layout toggle and cap), each
    /// paired with a palette index. Empty when the web is disabled for this layout.
    fn web_edges(state: &SongState, show_web: bool, max: usize) -> Vec<(usize, Edge)> {
        if !show_web {
            return Vec::new();
        }
        let mut out: Vec<(usize, Edge)> = Vec::new();
        for b in &state.graph.beats {
            for e in &b.neighbours {
                if max != 0 && out.len() >= max {
                    return out;
                }
                let i = out.len();
                out.push((i, *e));
            }
        }
        out
    }

    fn x_of(beat: usize, total: usize, width: usize) -> usize {
        if total <= 1 {
            0
        } else {
            beat * width.saturating_sub(1) / (total - 1)
        }
    }

    fn move_selection(&self, delta: i64) {
        let Some(state) = self.jukebox.state() else {
            return;
        };
        let total = state.graph.beats.len();
        if total == 0 {
            return;
        }
        let mut sel = self.selected_beat.write();
        let cur = sel.unwrap_or(state.current_beat);
        *sel = Some((cur as i64 + delta).clamp(0, total as i64 - 1) as usize);
    }

    fn seek_to_selection(&self) {
        if let Some(sel) = *self.selected_beat.read() {
            self.jukebox.request_seek_to_beat(sel);
        }
    }

    fn stats_line(state: &SongState) -> String {
        let mins = state.listen_time_ms / 60000;
        let secs = (state.listen_time_ms / 1000) % 60;
        format!(
            "beat {}/{}   branch {:.0}%   jumps {}   listened {}:{:02}{}",
            state.current_beat + 1,
            state.graph.beats.len(),
            state.branch_chance * 100.0,
            state.jumps,
            mins,
            secs,
            if state.bouncing { "   [bounce]" } else { "" },
        )
    }

    fn draw_status(printer: &Printer, msg: &str) {
        let y = printer.size.y / 2;
        let x = printer.size.x.saturating_sub(msg.len()) / 2;
        printer.print((x, y), msg);
    }

    /// Distinct, intentionally dim colours for non-active branches (the active branch is
    /// drawn brightly in `jukebox_branch`, i.e. red). Cycled by edge index to give the
    /// "web" look without competing with the active branch. Truecolor terminals (kitty,
    /// etc.) render these exactly; 256-colour terminals map to the nearest shade.
    fn edge_colors() -> Vec<ColorStyle> {
        use cursive::theme::Color;
        [
            Color::Rgb(0, 80, 80),   // dim cyan
            Color::Rgb(0, 80, 0),    // dim green
            Color::Rgb(90, 70, 0),   // dim amber
            Color::Rgb(80, 0, 80),   // dim magenta
            Color::Rgb(40, 40, 100), // dim blue
        ]
        .into_iter()
        .map(|c| {
            ColorStyle::new(
                ColorType::Color(c),
                ColorType::Palette(PaletteColor::Background),
            )
        })
        .collect()
    }

    /// Row at which a branch's bracket apex sits: longer branches arc higher, so the
    /// stacked brackets spread out instead of overlapping on one row.
    fn apex_row(track_row: usize, span: usize, width: usize) -> usize {
        if track_row < 2 {
            return 0;
        }
        let max_lift = track_row - 1;
        let lift = 1 + span * max_lift.saturating_sub(1) / width.max(1);
        track_row.saturating_sub(lift).max(1)
    }

    /// A single branch bracket: a `╭──╮` top at `apex` with vertical sides reaching down to
    /// the track row, so each branch visibly connects to the timeline.
    fn draw_bracket(
        printer: &Printer,
        color: ColorStyle,
        lo: usize,
        hi: usize,
        apex: usize,
        track_row: usize,
    ) {
        printer.with_color(color, |p| {
            if lo == hi {
                for y in apex..track_row {
                    p.print((lo, y), "│");
                }
                return;
            }
            p.print((lo, apex), "╭");
            p.print((hi, apex), "╮");
            for x in (lo + 1)..hi {
                p.print((x, apex), "─");
            }
            for y in (apex + 1)..track_row {
                p.print((lo, y), "│");
                p.print((hi, y), "│");
            }
        });
    }

    /// Draw every branch as a colour-cycled bracket over a horizontal track, with the
    /// active branch overlaid in `branch` (red) and a ▼ at its destination.
    fn draw_branches_linear(
        printer: &Printer,
        state: &SongState,
        branch: ColorStyle,
        total: usize,
        width: usize,
        track_row: usize,
        edges: &[(usize, Edge)],
    ) {
        let palette = Self::edge_colors();
        for &(i, e) in edges {
            let x1 = Self::x_of(e.source, total, width);
            let x2 = Self::x_of(e.destination, total, width);
            let (lo, hi) = (x1.min(x2), x1.max(x2));
            let apex = Self::apex_row(track_row, hi - lo, width);
            Self::draw_bracket(printer, palette[i % palette.len()], lo, hi, apex, track_row);
        }
        if let Some(edge) = state.last_branch {
            let x1 = Self::x_of(edge.source, total, width);
            let x2 = Self::x_of(edge.destination, total, width);
            let (lo, hi) = (x1.min(x2), x1.max(x2));
            let apex = Self::apex_row(track_row, hi - lo, width);
            Self::draw_bracket(printer, branch, lo, hi, apex, track_row);
            if track_row >= 1 {
                printer.with_color(branch, |p| p.print((x2, track_row - 1), "▼"));
            }
        }
    }

    fn draw_line(printer: &Printer, color: ColorStyle, a: (usize, usize), b: (usize, usize)) {
        let (mut x0, mut y0) = (a.0 as i64, a.1 as i64);
        let (x1, y1) = (b.0 as i64, b.1 as i64);
        let dx = (x1 - x0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let dy = -(y1 - y0).abs();
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        loop {
            printer.with_color(color, |p| p.print((x0 as usize, y0 as usize), "·"));
            if x0 == x1 && y0 == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x0 += sx;
            }
            if e2 <= dx {
                err += dx;
                y0 += sy;
            }
        }
    }

    fn draw_linear(&self, printer: &Printer, state: &SongState) {
        let w = printer.size.x;
        let h = printer.size.y;
        if w == 0 || h < 4 {
            return;
        }
        let total = state.graph.beats.len();
        if total == 0 {
            Self::draw_status(printer, "No analysis available for this track.");
            return;
        }

        let branch = ColorStyle::new(
            ColorType::Color(*printer.theme.palette.custom("jukebox_branch").unwrap()),
            ColorType::Palette(PaletteColor::Background),
        );
        let cursor = ColorStyle::new(
            ColorType::Color(*printer.theme.palette.custom("jukebox_cursor").unwrap()),
            ColorType::Palette(PaletteColor::Background),
        );
        let normal = ColorStyle::primary();

        let status = if self.jukebox.is_enabled() {
            "▶"
        } else {
            "⏸"
        };
        printer.print(
            (0, 0),
            &format!("Eternal Jukebox {status}  {}", state.track_title),
        );

        let track_row = h / 2;

        for i in 0..total {
            let x = Self::x_of(i, total, w);
            printer.with_color(normal, |p| p.print((x, track_row), "─"));
        }

        let (show_web, max) = self.branch_render("linear");
        let edges = Self::web_edges(state, show_web, max);
        Self::draw_branches_linear(printer, state, branch, total, w, track_row, &edges);

        let cx = Self::x_of(state.current_beat, total, w);
        printer.with_color(cursor, |p| {
            p.print((cx, track_row), "▮");
            p.print((cx, track_row + 1), "▲");
        });
        if let Some(sel) = *self.selected_beat.read() {
            let sx = Self::x_of(sel, total, w);
            printer.with_color(cursor, |p| p.print((sx, track_row + 2), "┃"));
        }

        let stats = Self::stats_line(state);
        printer.print((0, h.saturating_sub(1)), &stats);
    }

    fn draw_radial(&self, printer: &Printer, state: &SongState) {
        let w = printer.size.x;
        let h = printer.size.y;
        if w < 8 || h < 8 {
            self.draw_linear(printer, state);
            return;
        }
        let total = state.graph.beats.len();
        if total == 0 {
            Self::draw_status(printer, "No analysis available for this track.");
            return;
        }
        let cx = w as f64 / 2.0;
        let cy = h as f64 / 2.0;
        // Terminal cells are ~twice as tall as wide, so a round circle needs the column
        // radius to be ~2x the row radius. Pick the largest round radius that fits both.
        const CELL_ASPECT: f64 = 2.0;
        let r_rows = (h as f64 / 2.0 - 1.0).max(1.0);
        let r_cols = (w as f64 / 2.0 - 1.0).max(1.0);
        let ry = r_rows.min(r_cols / CELL_ASPECT);
        let rx = ry * CELL_ASPECT;
        let pos = |i: usize| -> (usize, usize) {
            let ang = std::f64::consts::TAU * i as f64 / total as f64 - std::f64::consts::FRAC_PI_2;
            let x = (cx + rx * ang.cos()).round().clamp(0.0, (w - 1) as f64) as usize;
            let y = (cy + ry * ang.sin()).round().clamp(0.0, (h - 1) as f64) as usize;
            (x, y)
        };

        let branch = ColorStyle::new(
            ColorType::Color(*printer.theme.palette.custom("jukebox_branch").unwrap()),
            ColorType::Palette(PaletteColor::Background),
        );
        let cursor = ColorStyle::new(
            ColorType::Color(*printer.theme.palette.custom("jukebox_cursor").unwrap()),
            ColorType::Palette(PaletteColor::Background),
        );
        let normal = ColorStyle::primary();

        printer.print((0, 0), &format!("Eternal Jukebox  {}", state.track_title));
        for i in 0..total {
            let (x, y) = pos(i);
            let ch = if state.graph.beats[i].neighbours.is_empty() {
                "·"
            } else {
                "◦"
            };
            printer.with_color(normal, |p| p.print((x, y), ch));
        }
        // All branches as colour-cycled chords; active branch overlaid in red.
        let (show_web, max) = self.branch_render("radial");
        let palette = Self::edge_colors();
        for (i, e) in Self::web_edges(state, show_web, max) {
            Self::draw_line(
                printer,
                palette[i % palette.len()],
                pos(e.source),
                pos(e.destination),
            );
        }
        if let Some(edge) = state.last_branch {
            Self::draw_line(printer, branch, pos(edge.source), pos(edge.destination));
        }
        let (ccx, ccy) = pos(state.current_beat);
        printer.with_color(cursor, |p| p.print((ccx, ccy), "●"));
        if let Some(sel) = *self.selected_beat.read() {
            let (sx, sy) = pos(sel);
            printer.with_color(cursor, |p| p.print((sx, sy), "◉"));
        }
        let stats = Self::stats_line(state);
        printer.print((0, h.saturating_sub(1)), &stats);
    }

    fn draw_split(&self, printer: &Printer, state: &SongState) {
        let w = printer.size.x;
        let h = printer.size.y;
        if w < 30 || h < 8 {
            self.draw_linear(printer, state);
            return;
        }
        let total = state.graph.beats.len();
        if total == 0 {
            Self::draw_status(printer, "No analysis available for this track.");
            return;
        }
        let panel_w = SPLIT_PANEL_W;
        let left_w = w.saturating_sub(panel_w + 1);

        let branch = ColorStyle::new(
            ColorType::Color(*printer.theme.palette.custom("jukebox_branch").unwrap()),
            ColorType::Palette(PaletteColor::Background),
        );
        let cursor = ColorStyle::new(
            ColorType::Color(*printer.theme.palette.custom("jukebox_cursor").unwrap()),
            ColorType::Palette(PaletteColor::Background),
        );
        let normal = ColorStyle::primary();

        for y in 0..h {
            printer.print((left_w, y), "│");
        }
        let x_of = |i: usize| -> usize {
            if total <= 1 {
                0
            } else {
                i * left_w.saturating_sub(1) / (total - 1)
            }
        };
        let track_row = h / 2;
        for i in 0..total {
            printer.with_color(normal, |p| p.print((x_of(i), track_row), "─"));
        }
        // All branches as colour-cycled brackets; active branch overlaid in red.
        let (show_web, max) = self.branch_render("split");
        let palette = Self::edge_colors();
        for (i, e) in Self::web_edges(state, show_web, max) {
            let (lo, hi) = (
                x_of(e.source).min(x_of(e.destination)),
                x_of(e.source).max(x_of(e.destination)),
            );
            let apex = Self::apex_row(track_row, hi - lo, left_w);
            Self::draw_bracket(printer, palette[i % palette.len()], lo, hi, apex, track_row);
        }
        if let Some(edge) = state.last_branch {
            let (lo, hi) = (
                x_of(edge.source).min(x_of(edge.destination)),
                x_of(edge.source).max(x_of(edge.destination)),
            );
            let apex = Self::apex_row(track_row, hi - lo, left_w);
            Self::draw_bracket(printer, branch, lo, hi, apex, track_row);
        }
        let cx = x_of(state.current_beat);
        printer.with_color(cursor, |p| {
            p.print((cx, track_row), "▮");
            p.print((cx, track_row + 1), "▲");
        });

        self.draw_split_panel(printer, state, left_w, total);
    }

    fn draw_split_panel(&self, printer: &Printer, state: &SongState, left_w: usize, _total: usize) {
        let px = left_w + 2;
        for (row, (marker, text)) in dial_lines(state).into_iter().enumerate() {
            let line = if marker == ' ' {
                text
            } else {
                format!("{marker}{text}")
            };
            printer.print((px, row), &line);
        }
    }

    /// Draw the Pitch view: the info line, the bars and the labels, or a message centred
    /// like the other jukebox messages.
    fn draw_pitch(&self, printer: &Printer) {
        let (w, h) = (printer.size.x, printer.size.y);
        self.pitch.note_drawn(w);
        let lines = pitch_lines(&self.pitch.state(), *self.pitch_bars.read(), w, h);
        if lines.len() == 1 {
            Self::draw_status(printer, &lines[0]);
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

    #[cfg(feature = "jukebox-graphics")]
    fn want_graphics(&self) -> bool {
        self.jukebox.graphics_enabled() && crate::ui::image_render::terminal_supports_graphics()
    }

    #[cfg(feature = "jukebox-graphics")]
    fn draw_graphics(&self, printer: &Printer, state: &SongState) {
        let w = printer.size.x;
        let h = printer.size.y;
        if w == 0 || h < 2 || state.graph.beats.is_empty() {
            *self.desired.write() = None;
            self.draw_linear(printer, state);
            return;
        }
        let mode = self.jukebox.view_mode();
        let total = state.graph.beats.len();

        let (region, layout_name) = match mode {
            ViewMode::Split => {
                let left_w = w.saturating_sub(SPLIT_PANEL_W + 1);
                for y in 0..h {
                    printer.print((left_w, y), "│");
                }
                self.draw_split_panel(printer, state, left_w, total);
                (Vec2::new(left_w, h), "split")
            }
            ViewMode::Radial => {
                printer.print((0, h - 1), &Self::stats_line(state));
                (Vec2::new(w, h - 1), "radial")
            }
            // `draw` handles the Pitch view before it gets here; mapped like Linear to keep
            // the match total.
            ViewMode::Linear | ViewMode::Pitch => {
                printer.print((0, h - 1), &Self::stats_line(state));
                (Vec2::new(w, h - 1), "linear")
            }
        };

        for y in 0..region.y {
            printer.print_hline((0, y), region.x, " ");
        }

        let (show_web, max) = self.branch_render(layout_name);
        let key = crate::jukebox::render::render_key(
            state,
            mode,
            true,
            (region.x, region.y),
            self.jukebox.is_enabled(),
            show_web,
            max,
        );
        let bg = theme_bg_rgba(printer.theme.palette[PaletteColor::Background]);
        *self.desired.write() = Some(ImageRequest {
            offset: printer.offset,
            size: region,
            key,
            bg,
        });
    }

    /// Bring the image on the terminal up to date with the last draw. True when it cleared
    /// the cells of an old image (sixel or iTerm) that is no longer wanted: the caller then
    /// redraws the screen, since those cells are blank until cursive draws them again.
    #[cfg(feature = "jukebox-graphics")]
    pub fn render_to_terminal(&self) -> bool {
        use std::sync::atomic::Ordering;

        let desired = self.desired.read().clone();
        let mut rendered = self.rendered.write();
        if *rendered == desired {
            return false;
        }
        let mut cleared = false;

        let kitty = crate::ui::image_render::can_use_kitty_graphics();
        // viuer (sixel/iTerm) draws an opaque image over the previous one, so it only needs a
        // clear on rect change / periodically to flush accumulated kitty-less images.
        let rect_changed = match (rendered.as_ref(), desired.as_ref()) {
            (Some(o), Some(n)) => o.offset != n.offset || o.size != n.size,
            _ => true,
        };

        match desired.as_ref() {
            Some(req) => {
                // Rate-limit: keep `desired` and blit it on a later tick if we blitted too
                // recently. Avoids starving keyboard input on fast-changing songs.
                {
                    let mut last = self.last_blit.lock();
                    if last.elapsed().as_millis() < MIN_BLIT_INTERVAL_MS {
                        return false;
                    }
                    *last = std::time::Instant::now();
                }

                if let Some(state) = self.jukebox.state() {
                    let px_w = (req.size.x * self.font_size.x).max(1);
                    let px_h = (req.size.y * self.font_size.y).max(1);
                    // kitty transmits a cheap PNG, so render at native cell-box resolution
                    // (uncapped) for full fidelity; viuer sends raw RGBA, so keep it capped.
                    // `graphics_max_px`, if set, caps either. Aspect is preserved (independent
                    // capping would distort the circle).
                    let cfg_max = self
                        .cfg
                        .values()
                        .jukebox
                        .as_ref()
                        .and_then(|j| j.graphics_max_px);
                    let max_px = if kitty {
                        cfg_max.unwrap_or(usize::MAX)
                    } else {
                        cfg_max.unwrap_or(DEFAULT_MAX_PX)
                    }
                    .max(1);
                    let scale = (max_px as f64 / px_w.max(px_h) as f64).min(1.0);
                    let size_px = (
                        ((px_w as f64 * scale) as u32).max(1),
                        ((px_h as f64 * scale) as u32).max(1),
                    );
                    // kitty replaces the image in place, so a transparent background lets the
                    // graph blend with the terminal; viuer needs an opaque cover.
                    let bg = if kitty { [0, 0, 0, 0] } else { req.bg };
                    let img = crate::jukebox::render::render(
                        &state,
                        req.key.mode,
                        size_px,
                        req.key.show_web,
                        req.key.max,
                        bg,
                    );

                    if kitty {
                        // KNOWN LIMITATION: at native (uncapped) resolution this still lags on
                        // large terminals. The transmit is now cheap (small PNG), so the cost
                        // is CPU-bound: rasterizing the 2x-supersampled buffer + downscale +
                        // PNG encode scales with pixel count and runs in the UI loop each beat.
                        // Mitigations if needed: set `[jukebox] graphics_max_px`, lower the
                        // supersample factor, or move rasterization off-thread.
                        //
                        // PNG + a fixed image/placement id: each frame replaces the previous
                        // in place — flicker-free, no accumulation, tiny payload. On a
                        // rect change, drop the old placement first so nothing lingers.
                        if rect_changed {
                            crate::ui::image_render::delete_kitty_image(JUKEBOX_KITTY_ID);
                        }
                        let mut png = Vec::new();
                        let encoder = image::codecs::png::PngEncoder::new_with_quality(
                            &mut png,
                            image::codecs::png::CompressionType::Fast,
                            image::codecs::png::FilterType::NoFilter,
                        );
                        use image::ImageEncoder;
                        if encoder
                            .write_image(
                                img.as_raw(),
                                img.width(),
                                img.height(),
                                image::ExtendedColorType::Rgba8,
                            )
                            .is_ok()
                            && let Err(e) = crate::ui::image_render::blit_kitty_png(
                                &png,
                                req.offset,
                                req.size.x,
                                req.size.y,
                                JUKEBOX_KITTY_ID,
                            )
                        {
                            log::warn!("jukebox kitty blit failed: {e}");
                        }
                    } else {
                        let n = self.blit_count.fetch_add(1, Ordering::Relaxed);
                        if rect_changed || n.is_multiple_of(48) {
                            let clear = rendered.as_ref().unwrap_or(req);
                            crate::ui::image_render::clear_terminal_area(clear.offset, clear.size);
                        }
                        if let Err(e) = blit_image(&img, req.offset, req.size) {
                            log::warn!("jukebox graphics blit failed: {e}");
                        }
                    }
                }
            }
            None => {
                if kitty {
                    crate::ui::image_render::delete_kitty_image(JUKEBOX_KITTY_ID);
                } else if let Some(old) = rendered.as_ref() {
                    crate::ui::image_render::clear_terminal_area(old.offset, old.size);
                    cleared = true;
                }
            }
        }
        *rendered = desired;
        cleared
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

/// One read-out row per dial plus the live values, each with a marker:
/// `▸` = supplied by the per-song override, `·` = changed from default but inherited,
/// space = default + inherited.
pub fn dial_lines(state: &SongState) -> Vec<(char, String)> {
    use crate::jukebox::settings::{Dial, JukeboxSettings, SettingsSource};

    let d = JukeboxSettings::default();
    let e = &state.effective;
    let ps = state.per_song.as_ref();
    // Marker for a dial: per-song override > changed-from-default > none.
    let mark = |dial: Dial, changed: bool| -> char {
        if ps.map(|p| p.is_overridden(dial)).unwrap_or(false) {
            '▸'
        } else if changed {
            '·'
        } else {
            ' '
        }
    };
    let onoff = |b: bool| if b { "on" } else { "off" };

    let source = match state.source {
        SettingsSource::Global => "global",
        SettingsSource::PerSong => "per-song",
    };

    let mut out: Vec<(char, String)> = Vec::new();
    out.push((' ', format!("Now Playing · {source}")));
    let title: String = state.track_title.chars().take(SPLIT_PANEL_W - 2).collect();
    out.push((' ', title));
    out.push((' ', "── dials (▸song ·chg) ──".into()));
    out.push((
        mark(
            Dial::MaxBranchDistance,
            e.max_branch_distance != d.max_branch_distance,
        ),
        format!("similarity     {}", e.max_branch_distance),
    ));
    out.push((
        mark(
            Dial::MinBranchProbability,
            e.min_branch_probability != d.min_branch_probability
                || e.max_branch_probability != d.max_branch_probability,
        ),
        format!(
            "min/max  {:.2}/{:.2}",
            e.min_branch_probability, e.max_branch_probability
        ),
    ));
    out.push((
        mark(
            Dial::BranchProbabilityRamp,
            e.branch_probability_ramp != d.branch_probability_ramp,
        ),
        format!("ramp         {:.3}", e.branch_probability_ramp),
    ));
    out.push((
        mark(
            Dial::DynamicThreshold,
            e.dynamic_threshold != d.dynamic_threshold,
        ),
        format!("dynamic      {}", onoff(e.dynamic_threshold)),
    ));
    out.push((
        mark(
            Dial::OnlyBackwardBranches,
            e.only_backward_branches != d.only_backward_branches
                || e.only_long_branches != d.only_long_branches,
        ),
        format!(
            "back/long  {}/{}",
            onoff(e.only_backward_branches),
            onoff(e.only_long_branches)
        ),
    ));
    out.push((
        mark(Dial::AntiLoop, e.anti_loop != d.anti_loop),
        format!(
            "anti-loop  {} ({})",
            onoff(e.anti_loop.enabled),
            e.anti_loop.threshold
        ),
    ));
    out.push((' ', "── live ──".into()));
    out.push((
        ' ',
        format!(
            "branch {:.0}%  jumps {}{}",
            state.branch_chance * 100.0,
            state.jumps,
            if state.bouncing { "  [bounce]" } else { "" }
        ),
    ));
    let mins = state.listen_time_ms / 60000;
    let secs = (state.listen_time_ms / 1000) % 60;
    out.push((
        ' ',
        format!("played {}  listen {}:{:02}", state.beats_played, mins, secs),
    ));
    out
}

impl View for JukeboxView {
    fn draw(&self, printer: &Printer<'_, '_>) {
        if self.jukebox.view_mode() == ViewMode::Pitch {
            #[cfg(feature = "jukebox-graphics")]
            {
                *self.desired.write() = None;
            }
            self.draw_pitch(printer);
            return;
        }
        self.jukebox.mark_view_drawn();
        let Some(state) = self.jukebox.state() else {
            #[cfg(feature = "jukebox-graphics")]
            {
                *self.desired.write() = None;
            }
            Self::draw_status(printer, "Jukebox is off. Run :jukeboxtoggle to start.");
            return;
        };
        if state.no_analysis {
            #[cfg(feature = "jukebox-graphics")]
            {
                *self.desired.write() = None;
            }
            Self::draw_status(printer, "No analysis available for this track.");
            return;
        }

        #[cfg(feature = "jukebox-graphics")]
        if self.want_graphics() {
            self.draw_graphics(printer, &state);
            return;
        }
        #[cfg(feature = "jukebox-graphics")]
        {
            *self.desired.write() = None;
        }

        match self.jukebox.view_mode() {
            ViewMode::Linear => self.draw_linear(printer, &state),
            ViewMode::Radial => self.draw_radial(printer, &state),
            ViewMode::Split => self.draw_split(printer, &state),
            ViewMode::Pitch => self.draw_pitch(printer),
        }
    }

    fn required_size(&mut self, constraint: Vec2) -> Vec2 {
        constraint
    }

    fn layout(&mut self, _: Vec2) {}

    fn on_event(&mut self, event: Event) -> EventResult {
        let pitch = self.jukebox.view_mode() == ViewMode::Pitch;
        match event {
            Event::Char('w') if pitch => {
                let mut bars = self.pitch_bars.write();
                *bars = bars.toggled();
                EventResult::Consumed(None)
            }
            // The Pitch view has no beats to select or seek to.
            Event::Char('l' | 'h') | Event::Key(Key::Right | Key::Left | Key::Enter) if pitch => {
                EventResult::Consumed(None)
            }
            Event::Char('l') | Event::Key(Key::Right) => {
                self.move_selection(1);
                EventResult::Consumed(None)
            }
            Event::Char('h') | Event::Key(Key::Left) => {
                self.move_selection(-1);
                EventResult::Consumed(None)
            }
            Event::Key(Key::Enter) => {
                self.seek_to_selection();
                EventResult::Consumed(None)
            }
            Event::Char('v') => {
                self.jukebox.cycle_view_mode();
                EventResult::Consumed(None)
            }
            Event::Char('g') => {
                self.jukebox.toggle_graphics();
                EventResult::Consumed(None)
            }
            Event::Char('b') => {
                self.jukebox.toggle_bounce();
                EventResult::Consumed(None)
            }
            Event::Char('i') => {
                self.jukebox.toggle();
                EventResult::Consumed(None)
            }
            Event::Char('s') => {
                let jukebox = self.jukebox.clone();
                let cfg = self.cfg.clone();
                let queue = self.queue.clone();
                EventResult::with_cb(move |s| {
                    let (id, title) = current_track(&queue);
                    crate::ui::jukebox_song_settings::open(
                        s,
                        jukebox.clone(),
                        cfg.clone(),
                        id,
                        title,
                    );
                })
            }
            _ => EventResult::Ignored,
        }
    }
}

impl ViewExt for JukeboxView {
    fn title(&self) -> String {
        "Jukebox".to_string()
    }

    fn on_leave(&self) {
        #[cfg(feature = "jukebox-graphics")]
        {
            if let Some(old) = self.rendered.write().take() {
                if crate::ui::image_render::can_use_kitty_graphics() {
                    crate::ui::image_render::delete_kitty_image(JUKEBOX_KITTY_ID);
                } else {
                    crate::ui::image_render::clear_terminal_area(old.offset, old.size);
                }
            }
            *self.desired.write() = None;
        }
    }

    #[cfg(feature = "harness")]
    fn harness_state(&self) -> Option<crate::harness::HarnessState> {
        let state = (self.jukebox.view_mode() == ViewMode::Pitch)
            .then(|| pitch_harness_state(&self.pitch.state()).to_string());
        Some(crate::harness::HarnessState {
            view: "jukebox".into(),
            state,
            tab: None,
            tabs: Vec::new(),
        })
    }

    fn on_command(&mut self, s: &mut Cursive, cmd: &Command) -> Result<CommandResult, String> {
        match cmd {
            Command::JukeboxView(mode) => {
                match mode {
                    Some(mode) => self.jukebox.set_view_mode(*mode),
                    None => {
                        self.jukebox.cycle_view_mode();
                    }
                }
                Ok(CommandResult::Consumed(None))
            }
            Command::JukeboxBounce => {
                self.jukebox.toggle_bounce();
                Ok(CommandResult::Consumed(None))
            }
            Command::JukeboxSeekToBeat => {
                // The Pitch view has no beat selection.
                if self.jukebox.view_mode() != ViewMode::Pitch {
                    self.seek_to_selection();
                }
                Ok(CommandResult::Consumed(None))
            }
            Command::JukeboxToggle => {
                self.jukebox.toggle();
                Ok(CommandResult::Consumed(None))
            }
            Command::JukeboxSettings => {
                crate::ui::jukebox_settings::open_settings_modal(
                    s,
                    self.jukebox.clone(),
                    self.cfg.clone(),
                );
                Ok(CommandResult::Consumed(None))
            }
            Command::JukeboxGraphics => {
                self.jukebox.toggle_graphics();
                Ok(CommandResult::Consumed(None))
            }
            Command::JukeboxSongSettings => {
                let (id, title) = current_track(&self.queue);
                crate::ui::jukebox_song_settings::open(
                    s,
                    self.jukebox.clone(),
                    self.cfg.clone(),
                    id,
                    title,
                );
                Ok(CommandResult::Consumed(None))
            }
            _ => Ok(CommandResult::Ignored),
        }
    }
}

/// The current track's Spotify id (if any) and title, for opening the per-song menu.
fn current_track(queue: &Queue) -> (Option<String>, String) {
    match queue.get_current() {
        Some(p) => (p.id(), p.track().map(|t| t.title).unwrap_or_default()),
        None => (None, String::new()),
    }
}

#[cfg(feature = "jukebox-graphics")]
fn blit_image(img: &image::RgbaImage, offset: Vec2, size: Vec2) -> Result<(), viuer::ViuError> {
    let config = viuer::Config {
        x: u16::try_from(offset.x)
            .map_err(|_| viuer::ViuError::InvalidConfiguration("x too large".into()))?,
        y: i16::try_from(offset.y)
            .map_err(|_| viuer::ViuError::InvalidConfiguration("y too large".into()))?,
        width: Some(size.x as u32),
        height: Some(size.y as u32),
        absolute_offset: true,
        restore_cursor: true,
        use_kitty: crate::ui::image_render::can_use_kitty_graphics(),
        use_sixel: !crate::ui::image_render::is_iterm_terminal(),
        ..Default::default()
    };
    let dynimg = image::DynamicImage::ImageRgba8(img.clone());
    viuer::print(&dynimg, &config).map(|_| ())
}

#[cfg(test)]
mod panel_tests {
    use super::*;
    use crate::jukebox::graph::SongGraph;
    use crate::jukebox::settings::{JukeboxSettings, PartialJukeboxSettings, SettingsSource};
    use std::sync::Arc;

    fn base_state() -> SongState {
        SongState {
            track_title: "t".into(),
            graph: Arc::new(SongGraph::default()),
            current_beat: 0,
            beats_played: 0,
            jumps: 0,
            branch_chance: 0.2,
            listen_time_ms: 0,
            last_branch: None,
            bouncing: false,
            no_analysis: false,
            effective: JukeboxSettings::default(),
            source: SettingsSource::Global,
            per_song: None,
        }
    }

    #[test]
    fn dial_lines_marks_per_song_overrides() {
        let mut st = base_state();
        st.source = SettingsSource::PerSong;
        st.effective.max_branch_distance = 70;
        st.per_song = Some(PartialJukeboxSettings {
            max_branch_distance: Some(70),
            ..PartialJukeboxSettings::default()
        });
        let lines = dial_lines(&st);
        let joined: String = lines.iter().map(|(m, t)| format!("{m}{t}\n")).collect();
        // Source tag present.
        assert!(joined.contains("per-song"));
        // The overridden dial is flagged with the per-song marker.
        let sim = lines
            .iter()
            .find(|(_, t)| t.contains("similarity"))
            .unwrap();
        assert_eq!(sim.0, '▸');
    }

    #[test]
    fn dial_lines_plain_when_global_defaults() {
        let lines = dial_lines(&base_state());
        let sim = lines
            .iter()
            .find(|(_, t)| t.contains("similarity"))
            .unwrap();
        assert_eq!(sim.0, ' '); // default value, inherited -> no marker
    }

    #[test]
    fn dial_lines_bounce_shown_in_live_section() {
        let mut st = base_state();
        st.bouncing = true;
        let lines = dial_lines(&st);
        let branch_line = lines
            .iter()
            .find(|(_, t)| t.contains("branch") && t.contains("jumps"))
            .unwrap();
        assert!(
            branch_line.1.contains("[bounce]"),
            "expected [bounce] in live branch line when bouncing"
        );

        // Non-bouncing state must not show it.
        let lines2 = dial_lines(&base_state());
        let branch_line2 = lines2
            .iter()
            .find(|(_, t)| t.contains("branch") && t.contains("jumps"))
            .unwrap();
        assert!(!branch_line2.1.contains("[bounce]"));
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
