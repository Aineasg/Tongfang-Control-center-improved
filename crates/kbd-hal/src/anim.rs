//! Host-rendered keyboard animations.
//!
//! ## Why these exist alongside the hardware effects
//!
//! The ITE 8291's built-in effects (`protocol::effect_def`) are firmware —
//! nine fixed patterns, and the only parameter you get is a speed byte. Most
//! of them ignore your chosen colour entirely and light up in the chip's own
//! random palette. Nothing in that list can be improved on from here.
//!
//! These animations instead render every frame on the host and push the whole
//! 6×21 matrix over USB, so they can use the actual key geometry and the
//! user's colour. That is also the only way to get fire: there is no fire
//! effect in the firmware, and probing undocumented effect IDs on this
//! hardware is explicitly out of scope (project policy: no probing of
//! undocumented hardware).
//!
//! ## Purity
//!
//! `tick()` takes the elapsed time and returns a frame. It performs no I/O and
//! opens nothing — the caller (the GUI's hardware worker) owns both the timing
//! and the USB handle. That keeps this unit-testable without a keyboard
//! attached, which matters because nobody can eyeball a regression in a
//! 21-column gradient.
//!
//! ## Geometry
//!
//! Row 0 is the **bottom** (space bar) and row 5 the function row — see
//! `app_config::keyboard::zone_to_rc`. Fire therefore rises from row 0 towards
//! row 5. Only cells that have a real LED behind them are emitted; the caller
//! must not invent entries for unmapped cells or it will light keys that
//! physically have no LED.

use std::collections::HashMap;

use app_config::rgb::MAX_BRIGHTNESS;

/// One rendered frame: ITE matrix cell → colour, in the internal 0-50 range.
pub type Frame = HashMap<(u8, u8), (u8, u8, u8)>;

pub const NUM_ROWS: usize = 6;
pub const NUM_COLS: usize = 21;

/// The animations offered in the UI, in display order.
///
/// Names are what the GUI shows and what `from_name` accepts; keep them in
/// sync with the `ANIMATIONS` array in the GUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Animation {
    /// Doom-style fire rising from the space bar to the function row.
    Fire,
    /// Hue sweep across the board — a true 21-column gradient, where the
    /// firmware's "wave" only manages a handful of coarse bands.
    RainbowFlow,
    /// Smooth sine fade on *your* colour. The firmware's "breathing" ignores
    /// the colour you picked and uses its own random palette.
    Breathe,
    /// Slow drifting cool-toned wash, like light through water.
    Aurora,
}

impl Animation {
    pub const ALL: [Animation; 4] =
        [Animation::Fire, Animation::RainbowFlow, Animation::Breathe, Animation::Aurora];

    pub fn name(self) -> &'static str {
        match self {
            Animation::Fire => "fire",
            Animation::RainbowFlow => "rainbow flow",
            Animation::Breathe => "breathe",
            Animation::Aurora => "aurora glow",
        }
    }

    pub fn from_name(name: &str) -> Option<Animation> {
        Animation::ALL.into_iter().find(|a| a.name() == name)
    }

    /// Seconds between frames at speed 5 (the middle of the GUI's 1-10
    /// slider). Fire is deliberately slower than the rest: at 30fps the
    /// cooling step eats the flame faster than it can climb six rows, and it
    /// reads as noise rather than fire.
    /// None of these may sit at the 25ms floor: `frame_interval` clamps there,
    /// so a base interval at the floor makes the top half of the speed slider
    /// do nothing at all. Breathe was 0.025 and had exactly that bug.
    fn base_interval(self) -> f64 {
        match self {
            Animation::Fire => 0.060,
            Animation::RainbowFlow => 0.033,
            Animation::Breathe => 0.040,
            Animation::Aurora => 0.040,
        }
    }

    /// Frame interval for a GUI speed of 1 (slowest) to 10 (fastest).
    ///
    /// Speed 5 is `base_interval`; the ends are 2.5× slower and ~2× faster.
    /// Clamped at 25ms because a frame costs real USB time — see
    /// `examples/frame_cost.rs`. Going below that starves command handling on
    /// the worker thread and makes the whole UI feel laggy while an animation
    /// runs.
    pub fn frame_interval(self, speed: u8) -> f64 {
        let speed = speed.clamp(1, 10) as f64;
        // Halve the interval every 3 steps, scaled so speed 5 lands on 1.0x:
        // speed 1 -> 2.5x, 5 -> ~1.0x, 10 -> ~0.31x.
        let factor = 2.5 * (0.5f64).powf((speed - 1.0) / 3.0);
        (self.base_interval() * factor).max(0.025)
    }
}

/// Live animation state. Created once when an animation starts, ticked by the
/// worker, dropped when it stops.
pub struct AnimationState {
    kind: Animation,
    /// The colour the user picked, 0-50 per channel. Used by the animations
    /// that are *about* a colour; Fire and RainbowFlow define their own.
    color: (u8, u8, u8),
    /// Frames rendered so far. Drives the periodic animations; `f64` because
    /// at 40fps a `u32` of frames is fine but the phase maths wants float
    /// anyway.
    t: f64,
    /// Fire's heat field, row-major, 0.0 (cold) to 1.0 (white hot).
    heat: Vec<f32>,
    /// Deterministic PRNG. A real RNG crate would be a new dependency for
    /// this one use, and reproducibility makes the tests meaningful.
    rng: u32,
}

impl AnimationState {
    pub fn new(kind: Animation, color: (u8, u8, u8)) -> Self {
        Self {
            kind,
            color,
            t: 0.0,
            heat: vec![0.0; NUM_ROWS * NUM_COLS],
            // Any odd constant works; this one is arbitrary.
            rng: 0x2545_F491,
        }
    }

    pub fn kind(&self) -> Animation {
        self.kind
    }

    /// Let a running animation follow the colour picker without restarting.
    pub fn set_color(&mut self, color: (u8, u8, u8)) {
        self.color = color;
    }

    /// xorshift32 — small, fast, no dependency, and seeded deterministically
    /// so `tick` is reproducible in tests.
    fn next_rand(&mut self) -> u32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        self.rng
    }

    fn rand_f32(&mut self) -> f32 {
        (self.next_rand() >> 8) as f32 / (1u32 << 24) as f32
    }

    /// Advance one frame and return the cells to light.
    ///
    /// Only cells present in `zone_to_rc` are emitted — writing to an unmapped
    /// cell would be a no-op at best, and the point of rendering per-key is to
    /// respect the real layout.
    pub fn tick(&mut self) -> Frame {
        self.t += 1.0;
        match self.kind {
            Animation::Fire => self.tick_fire(),
            Animation::RainbowFlow => self.tick_rainbow(),
            Animation::Breathe => self.tick_breathe(),
            Animation::Aurora => self.tick_aurora(),
        }
    }

    // ── Fire ─────────────────────────────────────────────────────────────
    //
    // The Doom fire algorithm, adapted to a 6-row grid. Classic Doom had 100+
    // rows to decay over; with six, a per-row decay tuned for a tall buffer
    // would burn out by row 2. The cooling below is scaled so the flame
    // reliably reaches the function row while still flickering.

    fn tick_fire(&mut self) -> Frame {
        // Bottom row is the fuel: kept hot, with enough jitter that the
        // flame above it never settles into a static shape.
        for col in 0..NUM_COLS {
            let jitter = self.rand_f32();
            self.heat[col] = 0.75 + jitter * 0.25;
        }

        // Propagate upward. Each cell takes heat from the row below with a
        // random horizontal shift, which is what produces the licking motion
        // — a straight vertical copy just looks like six static bars.
        for row in 1..NUM_ROWS {
            for col in 0..NUM_COLS {
                let drift = (self.next_rand() % 3) as i32 - 1; // -1, 0, or +1
                let src_col = (col as i32 + drift).clamp(0, NUM_COLS as i32 - 1) as usize;
                let below = self.heat[(row - 1) * NUM_COLS + src_col];
                let cooling = 0.08 + self.rand_f32() * 0.16;
                self.heat[row * NUM_COLS + col] = (below - cooling).max(0.0);
            }
        }

        let mut frame = Frame::new();
        for (&(row, col), _) in Self::mapped_cells() {
            let h = self.heat[row as usize * NUM_COLS + col as usize];
            frame.insert((row, col), fire_palette(h));
        }
        frame
    }

    // ── Rainbow flow ─────────────────────────────────────────────────────

    fn tick_rainbow(&mut self) -> Frame {
        let phase = self.t * 0.012;
        let mut frame = Frame::new();
        for (&(row, col), _) in Self::mapped_cells() {
            // Diagonal sweep: the row term tilts the bands so they travel
            // across the board rather than straight down it.
            let hue = (col as f64 / NUM_COLS as f64) * 0.85 + (row as f64 / NUM_ROWS as f64) * 0.15 + phase;
            frame.insert((row, col), hsv_to_hw(hue.rem_euclid(1.0), 1.0, 1.0));
        }
        frame
    }

    // ── Breathe ──────────────────────────────────────────────────────────

    fn tick_breathe(&mut self) -> Frame {
        // Sine, offset so it never reaches full black — a keyboard that goes
        // completely dark on every cycle reads as broken rather than breathing.
        //
        // 0.010 per frame = a 100-frame cycle, so ~4s per breath at the 40ms
        // base interval. This was 0.03 (a 33-frame cycle, under a second),
        // which is panting, not breathing.
        let phase = self.t * 0.010;
        let level = 0.12 + 0.88 * (0.5 - 0.5 * (phase * std::f64::consts::TAU).cos());
        let (r, g, b) = self.color;
        let scale = |v: u8| (v as f64 * level).round() as u8;
        let lit = (scale(r), scale(g), scale(b));

        let mut frame = Frame::new();
        for (&rc, _) in Self::mapped_cells() {
            frame.insert(rc, lit);
        }
        frame
    }

    // ── Aurora glow ──────────────────────────────────────────────────────

    fn tick_aurora(&mut self) -> Frame {
        let phase = self.t * 0.008;
        let mut frame = Frame::new();
        for (&(row, col), _) in Self::mapped_cells() {
            let x = col as f64 / NUM_COLS as f64;
            let y = row as f64 / NUM_ROWS as f64;
            // Two offset waves beating against each other — a single sine
            // reads as a metronome, two at different rates never quite repeat.
            let a = ((x * 2.4 + phase * 5.0) * std::f64::consts::TAU).sin();
            let b = ((y * 1.3 - phase * 3.0) * std::f64::consts::TAU).sin();
            let blend = (a * 0.6 + b * 0.4 + 1.0) / 2.0;
            // Teal → violet, the range that actually looks like an aurora.
            let hue = 0.45 + blend * 0.25;
            let value = 0.35 + blend * 0.65;
            frame.insert((row, col), hsv_to_hw(hue, 0.85, value));
        }
        frame
    }

    /// Every ITE cell that has a real LED behind it.
    fn mapped_cells() -> impl Iterator<Item = (&'static (u8, u8), &'static u32)> {
        // zone_to_rc is zone → (row, col); we want the cells, and the reverse
        // direction is only needed for debugging, so iterate and swap.
        static CELLS: std::sync::OnceLock<HashMap<(u8, u8), u32>> = std::sync::OnceLock::new();
        CELLS
            .get_or_init(|| app_config::keyboard::zone_to_rc().iter().map(|(&z, &rc)| (rc, z)).collect())
            .iter()
    }
}

/// Heat (0.0-1.0) → the internal 0-50 colour range, along a black → red →
/// orange → yellow → white ramp. Anything below the first stop stays off, so
/// the flame has a dark edge instead of a permanent dim glow across the board.
fn fire_palette(h: f32) -> (u8, u8, u8) {
    const M: f32 = MAX_BRIGHTNESS as f32;
    let h = h.clamp(0.0, 1.0);
    if h < 0.15 {
        return (0, 0, 0);
    }
    // Normalised position along the lit part of the ramp.
    let t = (h - 0.15) / 0.85;
    let (r, g, b) = if t < 0.4 {
        // Dark red → red.
        let k = t / 0.4;
        (0.35 + 0.65 * k, 0.0, 0.0)
    } else if t < 0.7 {
        // Red → orange.
        let k = (t - 0.4) / 0.3;
        (1.0, 0.45 * k, 0.0)
    } else if t < 0.9 {
        // Orange → yellow.
        let k = (t - 0.7) / 0.2;
        (1.0, 0.45 + 0.55 * k, 0.0)
    } else {
        // Yellow → white, only at the very hottest.
        let k = (t - 0.9) / 0.1;
        (1.0, 1.0, 0.85 * k)
    };
    ((r * M).round() as u8, (g * M).round() as u8, (b * M).round() as u8)
}

/// HSV (all 0.0-1.0) → the internal 0-50 range.
fn hsv_to_hw(h: f64, s: f64, v: f64) -> (u8, u8, u8) {
    const M: f64 = MAX_BRIGHTNESS as f64;
    let h = h.rem_euclid(1.0) * 6.0;
    let i = h.floor() as i32;
    let f = h - i as f64;
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    let (r, g, b) = match i.rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    ((r * M).round() as u8, (g * M).round() as u8, (b * M).round() as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapped_count() -> usize {
        app_config::keyboard::zone_to_rc().len()
    }

    #[test]
    fn every_animation_emits_only_mapped_cells_in_range() {
        let valid: Vec<(u8, u8)> = app_config::keyboard::zone_to_rc().values().copied().collect();
        for kind in Animation::ALL {
            let mut state = AnimationState::new(kind, (50, 20, 0));
            for _ in 0..50 {
                let frame = state.tick();
                assert_eq!(frame.len(), mapped_count(), "{kind:?} emitted the wrong cell count");
                for (rc, (r, g, b)) in &frame {
                    assert!(valid.contains(rc), "{kind:?} lit unmapped cell {rc:?}");
                    assert!(
                        *r <= MAX_BRIGHTNESS && *g <= MAX_BRIGHTNESS && *b <= MAX_BRIGHTNESS,
                        "{kind:?} produced out-of-range colour ({r},{g},{b})"
                    );
                }
            }
        }
    }

    #[test]
    fn fire_burns_hotter_at_the_bottom() {
        let mut state = AnimationState::new(Animation::Fire, (0, 0, 0));
        // Let the flame establish itself before sampling.
        for _ in 0..60 {
            state.tick();
        }
        let frame = state.tick();

        let row_brightness = |want: u8| -> u32 {
            frame
                .iter()
                .filter(|((row, _), _)| *row == want)
                .map(|(_, (r, g, b))| *r as u32 + *g as u32 + *b as u32)
                .sum()
        };
        // Row 0 is the space-bar row and the fuel source; row 5 is the
        // function row. Fire rises, so the bottom must stay hotter.
        assert!(
            row_brightness(0) > row_brightness(5),
            "fire is upside down: bottom={} top={}",
            row_brightness(0),
            row_brightness(5)
        );
    }

    #[test]
    fn fire_actually_reaches_the_top_row() {
        // The failure this guards: cooling tuned for Doom's 100+ row buffer
        // burns out after two rows on a 6-row grid, and the top half of the
        // keyboard just stays dark.
        let mut state = AnimationState::new(Animation::Fire, (0, 0, 0));
        let mut top_lit = 0;
        for _ in 0..200 {
            let frame = state.tick();
            top_lit += frame
                .iter()
                .filter(|((row, _), (r, g, b))| *row == 5 && (*r > 0 || *g > 0 || *b > 0))
                .count();
        }
        assert!(top_lit > 0, "flame never reached row 5 in 200 frames");
    }

    #[test]
    fn breathe_uses_the_chosen_colour_and_never_fully_blacks_out() {
        let mut state = AnimationState::new(Animation::Breathe, (50, 0, 50));
        let mut saw_lit = false;
        for _ in 0..400 {
            let frame = state.tick();
            let (r, g, b) = *frame.values().next().unwrap();
            // Purple in, purple out — green is never introduced.
            assert_eq!(g, 0, "breathe invented a green channel");
            assert_eq!(r, b, "breathe skewed the chosen hue");
            if r > 0 {
                saw_lit = true;
            }
        }
        assert!(saw_lit, "breathe never lit up");
    }

    #[test]
    fn speed_slider_maps_to_sane_intervals() {
        for kind in Animation::ALL {
            let slow = kind.frame_interval(1);
            let mid = kind.frame_interval(5);
            let fast = kind.frame_interval(10);
            assert!(slow > mid && mid > fast, "{kind:?} speed ordering is wrong");
            // Speed 5 is the documented base rate — the curve used to be
            // scaled so that the middle of the slider ran 1.35x slow.
            assert!(
                (mid - kind.base_interval()).abs() < 0.002,
                "{kind:?} speed 5 is {mid:.4}s, expected the base {:.4}s",
                kind.base_interval()
            );
            // Never faster than one frame per 25ms — see the doc comment on
            // frame_interval for why that floor exists.
            assert!(fast >= 0.025, "{kind:?} at speed 10 would starve the worker");
            // A base interval at the floor silently disables the top half of
            // the slider, which is how Breathe shipped broken the first time.
            assert!(
                kind.base_interval() > 0.025,
                "{kind:?} sits on the clamp — its speed slider would do nothing"
            );
            // Out-of-range input must clamp, not produce nonsense.
            assert_eq!(kind.frame_interval(0), slow);
            assert_eq!(kind.frame_interval(200), fast);
        }
    }

    #[test]
    fn a_thousand_ticks_never_panic() {
        for kind in Animation::ALL {
            let mut state = AnimationState::new(kind, (50, 50, 50));
            for _ in 0..1000 {
                state.tick();
            }
        }
    }
}
