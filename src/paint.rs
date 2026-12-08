//! A tiny anti-aliased painter for the overlay and the member-list badges:
//! rounded rectangles, circles and triangles with soft edges, plus text
//! (drawn by GDI as a grayscale mask, then tinted). Pixels are premultiplied
//! BGRA, so a canvas can go straight to a per-pixel-alpha layered window.
//! Canvases are small and only live while something is being redrawn.

use std::ptr::null_mut;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Rgb(pub u8, pub u8, pub u8);

pub struct Canvas {
    pub w: i32,
    pub h: i32,
    /// Premultiplied B, G, R, A.
    pub px: Vec<[u8; 4]>,
}

/// Font measurements used to centre text by its capital letters.
#[derive(Clone, Copy)]
pub struct Metrics {
    pub ascent: i32,
    pub height: i32,
    /// Height of capital letters above the baseline.
    pub cap: f32,
}

impl Canvas {
    pub fn new(w: i32, h: i32) -> Self {
        let (w, h) = (w.max(1), h.max(1));
        Self { w, h, px: vec![[0; 4]; (w * h) as usize] }
    }

    /// Fill everything with an opaque colour (for drawing on a known background).
    pub fn fill(&mut self, c: Rgb) {
        self.px.fill([c.2, c.1, c.0, 255]);
    }

    /// Paint `c` over pixel (x, y) with opacity `a` (0..1).
    fn blend(&mut self, x: i32, y: i32, c: Rgb, a: f32) {
        if a <= 0.0 || x < 0 || y < 0 || x >= self.w || y >= self.h {
            return;
        }
        let a = a.min(1.0);
        let d = &mut self.px[(y * self.w + x) as usize];
        let inv = 1.0 - a;
        let mix = |s: u8, d: u8| (s as f32 * a + d as f32 * inv + 0.5) as u8;
        *d = [mix(c.2, d[0]), mix(c.1, d[1]), mix(c.0, d[2]), mix(255, d[3])];
    }

    /// Run `cover(x, y)` (coverage 0..1 of the pixel centred at x, y) over a box.
    fn shade(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, c: Rgb, alpha: f32, cover: impl Fn(f32, f32) -> f32) {
        let (ya, yb) = ((y0.floor() as i32).max(0), (y1.ceil() as i32).min(self.h));
        let (xa, xb) = ((x0.floor() as i32).max(0), (x1.ceil() as i32).min(self.w));
        for y in ya..yb {
            for x in xa..xb {
                let k = cover(x as f32 + 0.5, y as f32 + 0.5);
                self.blend(x, y, c, k * alpha);
            }
        }
    }

    /// Rounded rectangle with radius `r`, soft (anti-aliased) edges.
    pub fn round_rect(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, r: f32, c: Rgb, alpha: f32) {
        let (cx, cy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let (hw, hh) = ((x1 - x0) / 2.0, (y1 - y0) / 2.0);
        let r = r.min(hw).min(hh).max(0.0);
        self.shade(x0, y0, x1, y1, c, alpha, |x, y| {
            let qx = (x - cx).abs() - (hw - r);
            let qy = (y - cy).abs() - (hh - r);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
            let d = outside + qx.max(qy).min(0.0) - r;
            (0.5 - d).clamp(0.0, 1.0)
        });
    }

    pub fn circle(&mut self, cx: f32, cy: f32, r: f32, c: Rgb, alpha: f32) {
        self.round_rect(cx - r, cy - r, cx + r, cy + r, r, c, alpha);
    }

    /// Filled triangle with soft edges.
    pub fn triangle(&mut self, p: [(f32, f32); 3], c: Rgb, alpha: f32) {
        // Outward unit normal for each edge (checked against the third corner).
        let mut edges = [(0f32, 0f32, 0f32, 0f32); 3];
        for i in 0..3 {
            let (a, b, o) = (p[i], p[(i + 1) % 3], p[(i + 2) % 3]);
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let len = (dx * dx + dy * dy).sqrt().max(1e-6);
            let (mut nx, mut ny) = (dy / len, -dx / len);
            if (o.0 - a.0) * nx + (o.1 - a.1) * ny > 0.0 {
                nx = -nx;
                ny = -ny;
            }
            edges[i] = (a.0, a.1, nx, ny);
        }
        let xs = p.iter().map(|q| q.0);
        let ys = p.iter().map(|q| q.1);
        let (x0, x1) = (xs.clone().fold(f32::MAX, f32::min) - 1.0, xs.fold(f32::MIN, f32::max) + 1.0);
        let (y0, y1) = (ys.clone().fold(f32::MAX, f32::min) - 1.0, ys.fold(f32::MIN, f32::max) + 1.0);
        self.shade(x0, y0, x1, y1, c, alpha, |x, y| {
            let d = edges.iter().map(|e| (x - e.0) * e.2 + (y - e.1) * e.3).fold(f32::MIN, f32::max);
            (0.5 - d).clamp(0.0, 1.0)
        });
    }

    /// Draw `s` in `font` with its baseline at `baseline`, starting at `x`,
    /// cut off with "..." past `max_w`. Returns the width drawn.
    pub unsafe fn text(&mut self, font: HFONT, s: &str, x: i32, baseline: i32, max_w: i32, c: Rgb, alpha: f32) -> i32 {
        let dc = CreateCompatibleDC(null_mut());
        let old_font = SelectObject(dc, font as _);
        let mut tm: TEXTMETRICW = std::mem::zeroed();
        GetTextMetricsW(dc, &mut tm);
        let w = width_in(dc, s).min(max_w.max(0));
        let h = tm.tmHeight;
        if w <= 0 || h <= 0 {
            SelectObject(dc, old_font);
            DeleteDC(dc);
            return 0;
        }
        let (bmp, bits) = dib(dc, w, h);
        if bmp.is_null() {
            SelectObject(dc, old_font);
            DeleteDC(dc);
            return 0;
        }
        let old_bmp = SelectObject(dc, bmp as _);
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, 0x00FF_FFFF);
        let mut r = RECT { left: 0, top: 0, right: w, bottom: h };
        let t: Vec<u16> = s.encode_utf16().chain(Some(0)).collect();
        DrawTextW(dc, t.as_ptr(), -1, &mut r, DT_SINGLELINE | DT_TOP | DT_LEFT | DT_NOPREFIX | DT_END_ELLIPSIS);
        GdiFlush();
        let mask = std::slice::from_raw_parts(bits as *const [u8; 4], (w * h) as usize);
        let top = baseline - tm.tmAscent;
        for yy in 0..h {
            for xx in 0..w {
                let p = mask[(yy * w + xx) as usize];
                let k = p[0].max(p[1]).max(p[2]);
                if k > 0 {
                    self.blend(x + xx, top + yy, c, k as f32 / 255.0 * alpha);
                }
            }
        }
        SelectObject(dc, old_bmp);
        DeleteObject(bmp as _);
        SelectObject(dc, old_font);
        DeleteDC(dc);
        w
    }

    /// Show the canvas as a per-pixel-alpha layered window at (x, y).
    pub unsafe fn show_layered(&self, hwnd: HWND, x: i32, y: i32) -> bool {
        let screen = GetDC(null_mut());
        let mem = CreateCompatibleDC(screen);
        let (bmp, bits) = dib(mem, self.w, self.h);
        let mut ok = false;
        if !bmp.is_null() {
            std::ptr::copy_nonoverlapping(self.px.as_ptr(), bits as *mut [u8; 4], self.px.len());
            let old = SelectObject(mem, bmp as _);
            let pos = POINT { x, y };
            let size = SIZE { cx: self.w, cy: self.h };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            ok = UpdateLayeredWindow(hwnd, screen, &pos, &size, mem, &src, 0, &blend, ULW_ALPHA) != 0;
            SelectObject(mem, old);
            DeleteObject(bmp as _);
        }
        DeleteDC(mem);
        ReleaseDC(null_mut(), screen);
        ok
    }

    /// Copy an opaque canvas onto `hdc` at (x, y).
    pub unsafe fn blit(&self, hdc: HDC, x: i32, y: i32) {
        let bmi = bitmap_info(self.w, self.h);
        SetDIBitsToDevice(
            hdc,
            x,
            y,
            self.w as u32,
            self.h as u32,
            0,
            0,
            0,
            self.h as u32,
            self.px.as_ptr() as *const _,
            &bmi,
            DIB_RGB_COLORS,
        );
    }
}

fn bitmap_info(w: i32, h: i32) -> BITMAPINFO {
    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = w;
    bmi.bmiHeader.biHeight = -h; // top-down
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;
    bmi
}

/// A zeroed 32-bit top-down DIB section.
unsafe fn dib(dc: HDC, w: i32, h: i32) -> (HBITMAP, *mut u8) {
    let bmi = bitmap_info(w, h);
    let mut bits: *mut core::ffi::c_void = null_mut();
    let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
    if bits.is_null() {
        return (null_mut(), null_mut());
    }
    (bmp, bits as *mut u8)
}

unsafe fn width_in(dc: HDC, s: &str) -> i32 {
    let t: Vec<u16> = s.encode_utf16().collect();
    let mut sz = SIZE { cx: 0, cy: 0 };
    GetTextExtentPoint32W(dc, t.as_ptr(), t.len() as i32, &mut sz);
    sz.cx
}

/// Width of `s` in `font`.
pub unsafe fn text_width(font: HFONT, s: &str) -> i32 {
    let dc = CreateCompatibleDC(null_mut());
    let old = SelectObject(dc, font as _);
    let w = width_in(dc, s);
    SelectObject(dc, old);
    DeleteDC(dc);
    w
}

pub unsafe fn metrics(font: HFONT) -> Metrics {
    let dc = CreateCompatibleDC(null_mut());
    let old = SelectObject(dc, font as _);
    let mut tm: TEXTMETRICW = std::mem::zeroed();
    GetTextMetricsW(dc, &mut tm);
    SelectObject(dc, old);
    DeleteDC(dc);
    // Segoe UI: capitals are ~93% of (ascent - internal leading).
    Metrics {
        ascent: tm.tmAscent,
        height: tm.tmHeight,
        cap: (tm.tmAscent - tm.tmInternalLeading) as f32 * 0.93,
    }
}

/// Baseline that puts the capital letters of a font with these metrics
/// exactly on the middle line `cy`.
pub fn baseline_for(m: Metrics, cy: f32) -> i32 {
    (cy + m.cap / 2.0).round() as i32
}
