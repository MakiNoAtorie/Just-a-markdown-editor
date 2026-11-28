use cosmic_text::{Buffer, Color, FontSystem, SwashCache};
pub mod theme;

#[derive(Clone, Copy, Debug)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}
impl Rect {
    pub fn intersect(self, other: Rect) -> Rect {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = (self.x + self.width as i32).min(other.x + other.width as i32);
        let bottom = (self.y + self.height as i32).min(other.y + other.height as i32);
        Rect {
            x,
            y,
            width: right.saturating_sub(x).max(0) as u32,
            height: bottom.saturating_sub(y).max(0) as u32,
        }
    }
}
pub struct CpuRenderer {
    pub width: u32,
    pub height: u32,
    pixels: Vec<u32>,
    glyphs: SwashCache,
    dirty: Vec<Rect>,
    /// When set, drawing only changes pixels inside this rect.
    clip: Option<Rect>,
}
impl Default for CpuRenderer {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            pixels: Vec::new(),
            glyphs: SwashCache::new(),
            dirty: Vec::new(),
            clip: None,
        }
    }
}
impl CpuRenderer {
    /// Limits all later drawing to `clip`, or removes the limit with `None`.
    pub fn set_clip(&mut self, clip: Option<Rect>) {
        self.clip = clip;
    }
    /// The rect that limits drawing now, if any.
    pub fn clip(&self) -> Option<Rect> {
        self.clip
    }
    fn clipped(&self, rect: Rect) -> Rect {
        match self.clip {
            Some(clip) => rect.intersect(clip),
            None => rect,
        }
    }
    /// Blends one pixel; `coverage` is 0.0-1.0.
    fn blend(&mut self, x: i32, y: i32, color: u32, coverage: f32) {
        if coverage <= 0. || x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return;
        }
        if let Some(clip) = self.clip {
            if x < clip.x || y < clip.y || x >= clip.x + clip.width as i32 || y >= clip.y + clip.height as i32 {
                return;
            }
        }
        let pixel = &mut self.pixels[y as usize * self.width as usize + x as usize];
        *pixel = theme::mix(*pixel, color, coverage);
    }
    pub fn resize(&mut self, width: u32, height: u32) {
        if self.width != width || self.height != height {
            self.width = width;
            self.height = height;
            self.pixels
                .resize(width as usize * height as usize, theme::Palette::default().background);
            self.dirty.push(Rect {
                x: 0,
                y: 0,
                width,
                height,
            });
        }
    }
    pub fn fill(&mut self, rect: Rect, color: u32) {
        let rect = self.clipped(rect);
        if rect.width == 0 || rect.height == 0 {
            return;
        }
        let left = rect.x.max(0).min(self.width as i32) as usize;
        let right = (rect.x + rect.width as i32).max(0).min(self.width as i32) as usize;
        let top = rect.y.max(0).min(self.height as i32) as usize;
        let bottom = (rect.y + rect.height as i32).max(0).min(self.height as i32) as usize;
        for row in top..bottom {
            if left < right {
                self.pixels[row * self.width as usize + left..row * self.width as usize + right]
                    .fill(color);
            }
        }
        self.dirty.push(rect);
    }
    pub fn text(&mut self, fonts: &mut FontSystem, buffer: &mut Buffer, x: i32, y: i32, clip: Rect) {
        let clip = self.clipped(clip);
        if clip.width == 0 || clip.height == 0 {
            return;
        }
        self.dirty.push(clip);
        let width = self.width as i32;
        let height = self.height as i32;
        let pixels = &mut self.pixels;
        buffer.draw(
            fonts,
            &mut self.glyphs,
            Color::rgb(233, 226, 214),
            |gx, gy, gw, gh, color| {
                let alpha = color.a() as u32;
                if alpha == 0 {
                    return;
                }
                for row in y + gy..y + gy + gh as i32 {
                    if row < clip.y
                        || row >= clip.y + clip.height as i32
                        || row < 0
                        || row >= height
                    {
                        continue;
                    }
                    for column in x + gx..x + gx + gw as i32 {
                        if column < clip.x
                            || column >= clip.x + clip.width as i32
                            || column < 0
                            || column >= width
                        {
                            continue;
                        }
                        let pixel = &mut pixels[(row * width + column) as usize];
                        let red = ((color.r() as u32 * alpha)
                            + ((*pixel >> 16) & 255) * (255 - alpha))
                            / 255;
                        let green = ((color.g() as u32 * alpha)
                            + ((*pixel >> 8) & 255) * (255 - alpha))
                            / 255;
                        let blue =
                            ((color.b() as u32 * alpha) + (*pixel & 255) * (255 - alpha)) / 255;
                        *pixel = red << 16 | green << 8 | blue;
                    }
                }
            },
        );
        // ponytail: bounded glyph cache; add LRU eviction if cache clears cause measured stalls.
        if self.glyphs.image_cache.len() > 16384 {
            self.glyphs.image_cache.clear();
        }
    }
    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }
    pub fn fill_round(&mut self, rect: Rect, radius: u32, color: u32) {
        let radius = radius.min(rect.width / 2).min(rect.height / 2) as f32;
        let edge = radius.floor() as i32;
        if edge < 1 {
            return self.fill(rect, color);
        }
        let (w, h) = (rect.width as i32, rect.height as i32);
        self.fill(
            Rect {
                y: rect.y + edge,
                height: (h - 2 * edge).max(0) as u32,
                ..rect
            },
            color,
        );
        for y in [rect.y, rect.y + h - edge] {
            self.fill(
                Rect {
                    x: rect.x + edge,
                    y,
                    width: (w - 2 * edge).max(0) as u32,
                    height: edge as u32,
                },
                color,
            );
        }
        for dy in 0..edge {
            for dx in 0..edge {
                // Distance from this pixel's centre to the corner circle's centre.
                let (px, py) = (dx as f32 + 0.5 - radius, dy as f32 + 0.5 - radius);
                let coverage = (radius - (px * px + py * py).sqrt() + 0.5).clamp(0., 1.);
                for (x, y) in [
                    (rect.x + dx, rect.y + dy),
                    (rect.x + w - 1 - dx, rect.y + dy),
                    (rect.x + dx, rect.y + h - 1 - dy),
                    (rect.x + w - 1 - dx, rect.y + h - 1 - dy),
                ] {
                    self.blend(x, y, color, coverage);
                }
            }
        }
        self.dirty.push(rect);
    }
    /// Blends `color` over `rect` (alpha 0-255); used to dim the window behind dialogs.
    pub fn shade(&mut self, rect: Rect, color: u32, alpha: u32) {
        let clipped = self.clipped(rect).intersect(Rect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        });
        // A rect outside the window clips to an empty rect whose x or y can still be
        // out of range, so slicing with it would panic.
        if clipped.width == 0 || clipped.height == 0 {
            return;
        }
        for row in clipped.y.max(0)..clipped.y.max(0) + clipped.height as i32 {
            let start = row as usize * self.width as usize + clipped.x.max(0) as usize;
            for pixel in &mut self.pixels[start..start + clipped.width as usize] {
                let mix = |shift: u32| {
                    (((color >> shift) & 255) * alpha + ((*pixel >> shift) & 255) * (255 - alpha))
                        / 255
                };
                *pixel = mix(16) << 16 | mix(8) << 8 | mix(0);
            }
        }
        self.dirty.push(rect);
    }
    pub fn damage(&mut self) -> Vec<Rect> {
        let full = Rect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        };
        let mut dirty = std::mem::take(&mut self.dirty)
            .into_iter()
            .map(|r| r.intersect(full))
            .filter(|r| r.width > 0 && r.height > 0);
        let Some(mut bounds) = dirty.next() else {
            return Vec::new();
        };
        for rect in dirty {
            let right = (bounds.x + bounds.width as i32).max(rect.x + rect.width as i32);
            let bottom = (bounds.y + bounds.height as i32).max(rect.y + rect.height as i32);
            bounds.x = bounds.x.min(rect.x);
            bounds.y = bounds.y.min(rect.y);
            bounds.width = (right - bounds.x) as u32;
            bounds.height = (bottom - bounds.y) as u32;
        }
        vec![bounds]
    }
    /// A rounded box with a one-pixel border.
    pub fn framed(&mut self, rect: Rect, radius: u32, fill: u32, border: u32) {
        self.fill_round(rect, radius, border);
        self.fill_round(
            Rect {
                x: rect.x + 1,
                y: rect.y + 1,
                width: rect.width.saturating_sub(2),
                height: rect.height.saturating_sub(2),
            },
            radius.saturating_sub(1),
            fill,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn renderer() -> CpuRenderer {
        let mut renderer = CpuRenderer::default();
        renderer.resize(100, 50);
        renderer
    }

    #[test]
    fn shade_outside_window_does_nothing() {
        let outside = [
            (150, 40, 20, 20),
            (150, 49, 20, 1),
            (100, 49, 5, 5),
            (-50, 10, 20, 20),
            (10, 80, 20, 20),
            (10, -30, 20, 20),
        ];
        for (x, y, width, height) in outside {
            let mut renderer = renderer();
            renderer.shade(Rect { x, y, width, height }, 0, 128);
            assert!(renderer.pixels.iter().all(|&pixel| pixel == renderer.pixels[0]));
        }
    }

    #[test]
    fn shade_blends_the_visible_part() {
        let mut renderer = renderer();
        renderer.pixels.fill(0xff_ff_ff);
        renderer.shade(Rect { x: 90, y: 40, width: 30, height: 30 }, 0, 255);
        assert_eq!(renderer.pixels[45 * 100 + 95], 0);
        assert_eq!(renderer.pixels[45 * 100 + 89], 0xff_ff_ff);
    }

    #[test]
    fn clip_limits_fill_round_and_shade() {
        let mut renderer = renderer();
        renderer.pixels.fill(0xff_ff_ff);
        renderer.set_clip(Some(Rect { x: 10, y: 10, width: 20, height: 10 }));
        renderer.fill(Rect { x: 0, y: 0, width: 100, height: 50 }, 0x11_11_11);
        renderer.fill_round(Rect { x: 0, y: 0, width: 100, height: 50 }, 8, 0x22_22_22);
        renderer.shade(Rect { x: 0, y: 0, width: 100, height: 50 }, 0, 255);
        // A fill wholly outside the clip changes nothing.
        renderer.fill(Rect { x: 50, y: 30, width: 10, height: 10 }, 0x33_33_33);
        renderer.set_clip(None);
        for y in 0..50 {
            for x in 0..100 {
                let inside = (10..30).contains(&x) && (10..20).contains(&y);
                let pixel = renderer.pixels[y * 100 + x];
                assert_eq!(pixel == 0xff_ff_ff, !inside, "pixel {x},{y}");
            }
        }
        renderer.fill(Rect { x: 0, y: 0, width: 1, height: 1 }, 0);
        assert_eq!(renderer.pixels[0], 0);
    }
}
