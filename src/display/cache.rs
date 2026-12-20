//! Band comparisons suppress unchanged SPI writes without a full framebuffer.
use super::{
    Data, Navigation, State, WidgetData,
    controls::{self, Action},
};
use crate::config::{Config, Palette, WidgetKind};
use core::convert::Infallible;
use embedded_graphics::{pixelcolor::Rgb565, prelude::*, primitives::Rectangle};
#[cfg(feature = "firmware")]
use static_cell::StaticCell;
// One full-width band: rendering the screen once per band instead of once per
// 32-pixel tile, then flushing the band in a single address-window setup.
const BW: u32 = 320;
const BH: u32 = 16;
const COUNT: usize = 15;
fn hash(mut h: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}
fn word(h: u64, v: u64) -> u64 {
    hash(h, &v.to_le_bytes())
}
const SEED: u64 = 0xcbf29ce484222325;
fn signature(view: WidgetData<'_>, graph: bool, now: u64) -> u64 {
    let mut h = word(
        SEED,
        match view.state {
            State::Loading => 0,
            State::Ready => 1,
            State::NoData => 2,
            State::Error => 3,
            State::Stale { age_secs } => 4 + u64::from(age_secs),
        },
    );
    if let Some((a, b)) = view.observed_range {
        h = word(word(h, a.to_bits()), b.to_bits());
    }
    h = word(h, view.series.len() as u64);
    for s in view.series {
        h = hash(word(h, s.color_slot as u64), s.label.as_bytes());
        h = hash(h, s.identity.as_bytes());
        if graph {
            for p in s.samples {
                h = word(word(h, p.timestamp_ms), p.value.to_bits());
            }
        } else if let Some(p) = s.samples.last() {
            h = word(h, p.value.to_bits());
        }
    }
    if graph {
        h = word(h, now / 1000);
    }
    h
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DrawStats {
    pub bands_written: usize,
}
/// About 10 KiB: one 320×16 RGB565 band plus hashes, never a full frame.
/// Call invalidate after direct drawing or configuration changes.
pub struct Renderer {
    pixels: [Rgb565; BW as usize * BH as usize],
    hashes: [u64; COUNT],
    valid: [bool; COUNT],
    screen: Option<usize>,
    widgets: [u64; 16],
    footer: u64,
    menu_signature: Option<u64>,
}
impl Renderer {
    pub const fn new() -> Self {
        Self {
            pixels: [Rgb565::BLACK; BW as usize * BH as usize],
            hashes: [0; COUNT],
            valid: [false; COUNT],
            screen: None,
            widgets: [0; 16],
            footer: 0,
            menu_signature: None,
        }
    }
    /// Initialize a static cell in place. `Renderer::new()` returns a
    /// 10 KiB value, which would overflow the 8 KiB main-task stack when
    /// built by value in `app::run` (observed as an immediate software reset
    /// after the bootloader loaded the app). Writes each field once through
    /// the cell's uninitialized memory instead.
    // `StaticCell::uninit` itself returns `&'static mut` from a shared
    // reference; the cell's `used` flag makes that sound.
    #[cfg(feature = "firmware")]
    #[allow(clippy::mut_from_ref)]
    pub fn init_in_place(cell: &'static StaticCell<Self>) -> &'static mut Self {
        let uninit = cell.uninit();
        let ptr = uninit.as_mut_ptr();
        // Safety: `uninit()` yields uninitialized memory owned by the cell;
        // this is the single initialization, before any use of the value.
        // Every field is written exactly once through a disjoint field
        // pointer, then `assume_init` publishes the fully written value.
        unsafe {
            // `write_bytes` fills raw bytes; Rgb565::BLACK is the all-zero
            // bit pattern, so zeroing the whole array is equivalent.
            core::ptr::write_bytes(
                core::ptr::addr_of_mut!((*ptr).pixels) as *mut u8,
                0,
                BW as usize * BH as usize * core::mem::size_of::<Rgb565>(),
            );
            core::ptr::write(core::ptr::addr_of_mut!((*ptr).hashes), [0; COUNT]);
            core::ptr::write(core::ptr::addr_of_mut!((*ptr).valid), [false; COUNT]);
            core::ptr::write(core::ptr::addr_of_mut!((*ptr).screen), None);
            core::ptr::write(core::ptr::addr_of_mut!((*ptr).widgets), [0; 16]);
            core::ptr::write(core::ptr::addr_of_mut!((*ptr).footer), 0);
            core::ptr::write(core::ptr::addr_of_mut!((*ptr).menu_signature), None);
            uninit.assume_init_mut()
        }
    }
    pub fn invalidate(&mut self) {
        self.valid.fill(false);
        self.screen = None;
        self.menu_signature = None;
    }
    pub fn draw<D: DrawTarget<Color = Rgb565>>(
        &mut self,
        target: &mut D,
        config: &Config,
        nav: &Navigation,
        data: &impl Data,
        now: u64,
    ) -> Result<DrawStats, D::Error> {
        let (regions, signatures, footer, full) = self.prepare(config, nav, data, now);
        let stats = self.paint(
            target,
            |r| {
                full || regions.iter().any(|dirty| {
                    let s = r.intersection(dirty).size;
                    s.width > 0 && s.height > 0
                })
            },
            |band| super::render(band, config, nav, data, now),
        )?;
        self.finish(nav, signatures, footer);
        Ok(stats)
    }
    /// Yield between bands so graph rasterization cannot starve the network executor.
    pub async fn draw_cooperative<D, F>(
        &mut self,
        target: &mut D,
        config: &Config,
        nav: &Navigation,
        data: &impl Data,
        now: u64,
        mut yield_band: impl FnMut() -> F,
    ) -> Result<DrawStats, D::Error>
    where
        D: DrawTarget<Color = Rgb565>,
        F: core::future::Future<Output = ()>,
    {
        let (regions, signatures, footer, full) = self.prepare(config, nav, data, now);
        let mut stats = DrawStats::default();
        for index in 0..COUNT {
            let r = band_rect(index);
            if !self.valid[index]
                || full
                || regions.iter().any(|dirty| {
                    let s = r.intersection(dirty).size;
                    s.width > 0 && s.height > 0
                })
            {
                stats.bands_written += self.paint_band(target, index, &mut |band| {
                    super::render(band, config, nav, data, now)
                })?;
                yield_band().await;
            }
        }
        self.finish(nav, signatures, footer);
        Ok(stats)
    }
    fn prepare(
        &self,
        config: &Config,
        nav: &Navigation,
        data: &impl Data,
        now: u64,
    ) -> (heapless::Vec<Rectangle, 17>, [u64; 16], u64, bool) {
        let full = self.screen != Some(nav.index()) || self.menu_signature.is_some();
        let mut regions = heapless::Vec::<Rectangle, 17>::new();
        let mut signatures = self.widgets;
        if let Some(screen) = config.screens().get(nav.index()) {
            for (i, w) in screen.widgets.iter().enumerate() {
                let sig = data.with_widget(w.reservation, |view| {
                    signature(view, w.kind == WidgetKind::Graph, now)
                });
                if full || sig != self.widgets[i] {
                    let r = w.rect;
                    let _ = regions.push(Rectangle::new(
                        Point::new(i32::from(r.x), i32::from(r.y)),
                        Size::new(u32::from(r.width), u32::from(r.height)),
                    ));
                }
                signatures[i] = sig;
            }
        }
        let footer = word(
            word(SEED, nav.index() as u64),
            match nav.pressed() {
                None => 0,
                Some(super::Button::Previous) => 1,
                Some(super::Button::Next) => 2,
            },
        );
        if full || footer != self.footer {
            let _ = regions.push(Rectangle::new(Point::new(0, 200), Size::new(320, 40)));
        }
        (regions, signatures, footer, full)
    }
    fn finish(&mut self, nav: &Navigation, signatures: [u64; 16], footer: u64) {
        self.screen = Some(nav.index());
        self.widgets = signatures;
        self.footer = footer;
        self.menu_signature = None;
    }
    pub fn menu<D: DrawTarget<Color = Rgb565>>(
        &mut self,
        target: &mut D,
        p: &Palette,
        pressed: Option<Action>,
        status: &str,
    ) -> Result<DrawStats, D::Error> {
        let sig = word(
            hash(SEED, status.as_bytes()),
            match pressed {
                None => 0,
                Some(Action::Retry) => 1,
                Some(Action::Reload) => 2,
                Some(Action::Calibrate) => 3,
                Some(Action::Back) => 4,
            },
        );
        if self.menu_signature == Some(sig) {
            return Ok(DrawStats::default());
        }
        let stats = self.paint(
            target,
            |_| true,
            |band| controls::menu(band, p, pressed, status),
        )?;
        self.menu_signature = Some(sig);
        self.screen = None;
        Ok(stats)
    }
    fn paint<D: DrawTarget<Color = Rgb565>>(
        &mut self,
        target: &mut D,
        mut selected: impl FnMut(Rectangle) -> bool,
        mut draw: impl FnMut(&mut Band<'_>) -> Result<(), Infallible>,
    ) -> Result<DrawStats, D::Error> {
        let mut stats = DrawStats::default();
        for index in 0..COUNT {
            let r = band_rect(index);
            if self.valid[index] && !selected(r) {
                continue;
            }
            stats.bands_written += self.paint_band(target, index, &mut draw)?;
        }
        Ok(stats)
    }
    fn paint_band<D: DrawTarget<Color = Rgb565>>(
        &mut self,
        target: &mut D,
        index: usize,
        draw: &mut impl FnMut(&mut Band<'_>) -> Result<(), Infallible>,
    ) -> Result<usize, D::Error> {
        let r = band_rect(index);
        self.pixels.fill(Rgb565::BLACK);
        match draw(&mut Band {
            rect: r,
            pixels: &mut self.pixels,
        }) {
            Ok(()) => {}
            Err(never) => match never {},
        }
        let mut h = SEED;
        for p in &self.pixels {
            h = hash(h, &p.into_storage().to_le_bytes());
        }
        if !self.valid[index] || self.hashes[index] != h {
            target.fill_contiguous(&r, self.pixels.iter().copied())?;
            self.hashes[index] = h;
            self.valid[index] = true;
            return Ok(1);
        }
        Ok(0)
    }
}
impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}
fn band_rect(index: usize) -> Rectangle {
    Rectangle::new(Point::new(0, index as i32 * BH as i32), Size::new(BW, BH))
}
struct Band<'a> {
    rect: Rectangle,
    pixels: &'a mut [Rgb565; BW as usize * BH as usize],
}
impl Dimensions for Band<'_> {
    fn bounding_box(&self) -> Rectangle {
        self.rect
    }
}
impl DrawTarget for Band<'_> {
    type Color = Rgb565;
    type Error = Infallible;
    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(
        &mut self,
        pixels: I,
    ) -> Result<(), Infallible> {
        for Pixel(p, c) in pixels {
            if self.rect.contains(p) {
                let q = p - self.rect.top_left;
                self.pixels[q.y as usize * BW as usize + q.x as usize] = c;
            }
        }
        Ok(())
    }
    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Infallible> {
        let r = area.intersection(&self.rect);
        for p in r.points() {
            let q = p - self.rect.top_left;
            self.pixels[q.y as usize * BW as usize + q.x as usize] = color;
        }
        Ok(())
    }
}
