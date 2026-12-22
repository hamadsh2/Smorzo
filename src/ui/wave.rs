// SPDX-License-Identifier: GPL-3.0-only
//! The live wave at the top of the window: the last few seconds of what your mic hears
//! (grey) with what others hear drawn over it (accent). The grey that sticks out is the
//! noise Smorzo removed. Silence is a flat line, like the end of the Smorzo mark.
//!
//! It only moves with the audio: when both sides are quiet it stops asking for frames.
//!
//! Python analogy: a `collections.deque(maxlen=N)` of (mic, out) pairs and a paint
//! function that draws one thin rounded bar per pair.

use std::collections::VecDeque;

use gpui::{
    Bounds, Hsla, IntoElement, ParentElement, Pixels, Styled, Window, canvas, div, fill, point, px,
    size,
};

use super::meter;
use super::theme::*;

/// Bars kept; enough for the widest content column.
const BARS: usize = 110;
/// Refreshes (~33 ms each) gathered into one bar.
const TICKS: u32 = 2;
/// Bar width, and the distance from one bar to the next.
const BAR_W: f32 = 3.0;
const PITCH: f32 = 5.0;
/// Above this the bar is `meter_peak`: close to the loudest possible.
const HOT: f32 = 0.9;

#[derive(Clone, Copy, Default)]
struct Bar {
    mic: f32,
    out: f32,
}

#[derive(Default)]
pub struct Wave {
    /// Oldest first.
    bars: VecDeque<Bar>,
    /// The bar being gathered, and how many refreshes are in it.
    now: Bar,
    ticks: u32,
}

impl Wave {
    /// Feed the loudest samples (linear) since the last update.
    pub fn update(&mut self, mic: f32, out: f32) {
        self.now.mic = self.now.mic.max(meter::position(mic));
        self.now.out = self.now.out.max(meter::position(out));
        self.ticks += 1;
        if self.ticks >= TICKS {
            if self.bars.len() == BARS {
                self.bars.pop_front();
            }
            self.bars.push_back(std::mem::take(&mut self.now));
            self.ticks = 0;
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// False once everything still on screen is a flat line.
    pub fn is_moving(&self) -> bool {
        let shown = self.bars.iter().chain(std::iter::once(&self.now));
        shown.into_iter().any(|b| b.mic > 0.0 || b.out > 0.0)
    }

    /// The wave, filling its parent. `live` false draws a flat line.
    pub fn view(&self, live: bool) -> impl IntoElement + use<> {
        let bars: Vec<Bar> = if live {
            self.bars.iter().copied().collect()
        } else {
            Vec::new()
        };
        // Between two bars the row slides on, so it scrolls evenly.
        let slide = self.ticks as f32 / TICKS as f32 * PITCH;
        div().size_full().overflow_hidden().child(
            canvas(
                |_, _, _| (),
                move |b, _, window, _| paint(b, &bars, slide, window),
            )
            .size_full(),
        )
    }
}

fn paint(b: Bounds<Pixels>, bars: &[Bar], slide: f32, window: &mut Window) {
    let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
    let quiet = c(TEXT_SECONDARY).opacity(0.4);
    let mut bar = |x: f32, level: f32, color: Hsla| {
        // Never thinner than the line itself: silence is a dotted flat line.
        let tall = (level * h).max(BAR_W);
        let at = b.origin + point(px(x), px((h - tall) / 2.0));
        let shape = Bounds::new(at, size(px(BAR_W), px(tall)));
        window.paint_quad(fill(shape, color).corner_radii(px(BAR_W / 2.0)));
    };
    // Newest on the right edge, going left until the panel is full.
    let mut newest_first = bars.iter().rev();
    let mut x = w - BAR_W - slide;
    while x > -PITCH {
        let v = newest_first.next().copied().unwrap_or_default();
        if v.mic > v.out {
            bar(x, v.mic, quiet);
        }
        let color = match v.out {
            o if o >= HOT => c(METER_PEAK),
            o if o > 0.0 => c(ACCENT),
            _ => quiet,
        };
        bar(x, v.out, color);
        x -= PITCH;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_loudest_of_each_bar_and_a_fixed_length() {
        let mut w = Wave::default();
        w.update(1.0, 0.1);
        assert!(w.bars.is_empty());
        w.update(0.0, 1.0);
        assert_eq!((w.bars[0].mic, w.bars[0].out), (1.0, 1.0));
        for _ in 0..BARS * 4 {
            w.update(0.5, 0.0);
        }
        assert_eq!(w.bars.len(), BARS);
    }

    #[test]
    fn rests_once_the_sound_has_scrolled_away() {
        let mut w = Wave::default();
        assert!(!w.is_moving());
        w.update(0.5, 0.5);
        assert!(w.is_moving());
        for _ in 0..(BARS + 1) * TICKS as usize {
            w.update(0.0, 0.0);
        }
        assert!(!w.is_moving());
    }
}
