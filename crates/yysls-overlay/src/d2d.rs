use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;

use anyhow::{anyhow, Result};
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, POINT, SIZE};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED,
    D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D1_GRADIENT_STOP,
    D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F, D2D_SIZE_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1LinearGradientBrush, ID2D1RenderTarget,
    ID2D1SolidColorBrush, ID2D1StrokeStyle, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE,
    D2D1_ARC_SIZE_SMALL, D2D1_CAP_STYLE_ROUND, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE,
    D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_GAMMA_2_2, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES, D2D1_LINE_JOIN_ROUND,
    D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
    D2D1_STROKE_STYLE_PROPERTIES, D2D1_SWEEP_DIRECTION_CLOCKWISE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_EXTRA_BOLD,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DIB_RGB_COLORS, GdiFlush, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppPBGRA,
    IWICBitmap, IWICImagingFactory, WICBitmapCacheOnDemand, WICBitmapEncoderNoCache,
    WICRect,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::{UpdateLayeredWindow, ULW_ALPHA};

use crate::window_util::to_wide;

pub fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: a.clamp(0.0, 1.0),
    }
}

pub fn parse_hex_color(hex: &str, alpha: f32) -> D2D1_COLOR_F {
    let s = hex.trim().trim_start_matches('#');
    if let Some(s) = s.get(..6).filter(|v| v.bytes().all(|b| b.is_ascii_hexdigit())) {
        let r = u8::from_str_radix(&s[0..2], 16).unwrap_or(112);
        let g = u8::from_str_radix(&s[2..4], 16).unwrap_or(160);
        let b = u8::from_str_radix(&s[4..6], 16).unwrap_or(200);
        return rgba(r, g, b, alpha);
    }
    rgba(112, 160, 200, alpha)
}

// The three overlay layouts use a small, fixed set of immutable formats.
// Keep the cache local to the UI thread and never cache player text.
const MAX_TEXT_FORMATS: usize = 32;
const MAX_BRUSHES: usize = 64;

fn with_wide_text<T>(text: &str, draw: impl FnOnce(&[u16]) -> T) -> T {
    // UTF-8 byte length bounds the UTF-16 unit count. Most labels fit on the stack.
    let mut units = [0u16; 96];
    if text.len() > units.len() {
        return draw(&text.encode_utf16().collect::<Vec<_>>());
    }
    let mut len = 0;
    for unit in text.encode_utf16() {
        units[len] = unit;
        len += 1;
    }
    draw(&units[..len])
}

struct TextFormat {
    family: Box<str>,
    size: f32,
    weight: DWRITE_FONT_WEIGHT,
    align: DWRITE_TEXT_ALIGNMENT,
    centered: bool,
    handle: IDWriteTextFormat,
}

pub struct D2dContext {
    pub d2d_factory: ID2D1Factory,
    pub dwrite_factory: IDWriteFactory,
    pub wic_factory: IWICImagingFactory,
    formats: RefCell<Vec<TextFormat>>,
}

impl D2dContext {
    pub fn new() -> Result<Self> {
        crate::window_util::init_dpi_and_com();
        let d2d_factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)? };
        let dwrite_factory: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? };
        let wic_factory: IWICImagingFactory =
            unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)? };
        Ok(Self {
            d2d_factory,
            dwrite_factory,
            wic_factory,
            formats: RefCell::new(Vec::new()),
        })
    }

    pub fn text_format(
        &self,
        family: &str,
        size: f32,
        weight: DWRITE_FONT_WEIGHT,
        align: DWRITE_TEXT_ALIGNMENT,
        valign_center: bool,
    ) -> Result<IDWriteTextFormat> {
        if let Some(hit) = self.formats.borrow().iter().find(|f| {
            f.size.to_bits() == size.to_bits() && f.weight == weight && f.align == align
                && f.centered == valign_center && f.family.as_ref() == family
        }) {
            return Ok(hit.handle.clone());
        }
        let fam = to_wide(family);
        let loc = to_wide("zh-CN");
        unsafe {
            let fmt = self.dwrite_factory.CreateTextFormat(
                PCWSTR(fam.as_ptr()),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                PCWSTR(loc.as_ptr()),
            )?;
            fmt.SetTextAlignment(align)?;
            fmt.SetParagraphAlignment(if valign_center {
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER
            } else {
                DWRITE_PARAGRAPH_ALIGNMENT_NEAR
            })?;
            fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            let mut formats = self.formats.borrow_mut();
            if formats.len() < MAX_TEXT_FORMATS {
                formats.push(TextFormat {
                    family: family.into(), size, weight, align, centered: valign_center, handle: fmt.clone(),
                });
            }
            Ok(fmt)
        }
    }

    pub fn measure_text_width(&self, text: &str, fmt: &IDWriteTextFormat) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        with_wide_text(text, |wide| unsafe {
            let Ok(layout): Result<IDWriteTextLayout, _> = self
                .dwrite_factory
                .CreateTextLayout(wide, fmt, 4096.0, 256.0)
            else {
                return (text.chars().count() as f32) * 8.0;
            };
            let mut metrics = Default::default();
            if layout.GetMetrics(&mut metrics).is_ok() {
                metrics.widthIncludingTrailingWhitespace
            } else {
                0.0
            }
        })
    }

    /// Writes a top-down 32-bit BGRA pixel buffer directly to a PNG file via WIC.
    pub fn save_bgra_png(&self, width: u32, height: u32, bgra: &[u8], path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let path_w = to_wide(&path.to_string_lossy());
        unsafe {
            let stream = self.wic_factory.CreateStream()?;
            stream.InitializeFromFilename(PCWSTR(path_w.as_ptr()), 0x40000000)?;
            let encoder = self
                .wic_factory
                .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
            let frame = frame.ok_or_else(|| anyhow!("CreateNewFrame returned None"))?;
            frame.Initialize(None)?;
            frame.SetSize(width, height)?;
            let mut fmt = GUID_WICPixelFormat32bppPBGRA;
            frame.SetPixelFormat(&mut fmt)?;
            frame.WritePixels(height, width * 4, bgra)?;
            frame.Commit()?;
            encoder.Commit()?;
        }
        Ok(())
    }

    pub fn create_surface(&self, width: u32, height: u32) -> Result<LayeredSurface> {
        LayeredSurface::new(self, width.max(1), height.max(1))
    }
}

// One top-down BGRA DIB per surface. Direct copies from WIC avoid allocating
// a DC, GDI bitmap and a second frame-sized buffer on every timer tick.
struct PresentationBuffer {
    dc: HDC,
    bitmap: HBITMAP,
    previous: HGDIOBJ,
    bits: std::ptr::NonNull<u8>,
    len: usize,
}

impl PresentationBuffer {
    fn new(width: u32, height: u32) -> Result<Self> {
        let len = width.checked_mul(4).and_then(|stride| stride.checked_mul(height))
            .filter(|n| *n > 0 && (*n as usize) <= isize::MAX as usize)
            .ok_or_else(|| anyhow!("invalid overlay size"))? as usize;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let mut raw: *mut c_void = std::ptr::null_mut();
            let bitmap = CreateDIBSection(HDC::default(), &info, DIB_RGB_COLORS, &mut raw, None, 0)?;
            let Some(bits) = std::ptr::NonNull::new(raw.cast::<u8>()) else {
                let _ = DeleteObject(bitmap);
                return Err(anyhow!("DIB has no pixel buffer"));
            };
            let dc = CreateCompatibleDC(HDC::default());
            if dc.is_invalid() {
                let _ = DeleteObject(bitmap);
                return Err(anyhow!("cannot create overlay DC"));
            }
            let previous = SelectObject(dc, bitmap);
            if previous.is_invalid() {
                let _ = DeleteDC(dc);
                let _ = DeleteObject(bitmap);
                return Err(anyhow!("cannot select overlay bitmap"));
            }
            std::ptr::write_bytes(bits.as_ptr(), 0, len);
            Ok(Self { dc, bitmap, previous, bits, len })
        }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: 32bpp DIB rows have stride width * 4. The pointer and length
        // originate from the same allocation. Only this owner can delete the
        // bitmap, and this exclusive borrow ends before presentation.
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.bits.as_ptr(), self.len)
        }
    }
}

impl Drop for PresentationBuffer {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.previous);
            let _ = DeleteObject(self.bitmap);
            let _ = DeleteDC(self.dc);
        }
    }
}

pub struct LayeredSurface {
    pub width: u32,
    pub height: u32,
    bitmap: IWICBitmap,
    pub rt: ID2D1RenderTarget,
    d2d_factory: ID2D1Factory,
    round_stroke: Option<ID2D1StrokeStyle>,
    wic_factory: IWICImagingFactory,
    buffer: PresentationBuffer,
    // Direct2D brushes belong to one render target. A resize drops this map.
    brushes: RefCell<HashMap<[u32; 4], ID2D1SolidColorBrush>>,
}

impl LayeredSurface {
    pub fn new(ctx: &D2dContext, width: u32, height: u32) -> Result<Self> {
        let buffer = PresentationBuffer::new(width, height)?;
        let bitmap = unsafe {
            ctx.wic_factory.CreateBitmap(
                width,
                height,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnDemand,
            )?
        };
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let rt = unsafe { ctx.d2d_factory.CreateWicBitmapRenderTarget(&bitmap, &props)? };
        unsafe {
            rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        }
        let stroke_props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            ..Default::default()
        };
        let round_stroke = unsafe {
            ctx.d2d_factory
                .CreateStrokeStyle(&stroke_props, None)
                .ok()
        };
        Ok(Self {
            width,
            height,
            bitmap,
            rt,
            d2d_factory: ctx.d2d_factory.clone(),
            round_stroke,
            wic_factory: ctx.wic_factory.clone(),
            buffer,
            brushes: RefCell::new(HashMap::new()),
        })
    }

    pub fn ensure_size(&mut self, ctx: &D2dContext, width: u32, height: u32) -> Result<()> {
        let w = width.max(1);
        let h = height.max(1);
        if self.width != w || self.height != h {
            *self = Self::new(ctx, w, h)?;
        }
        Ok(())
    }

    pub fn begin(&self) {
        unsafe {
            self.rt.BeginDraw();
            self.rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
        }
    }

    pub fn end(&self) -> Result<()> {
        unsafe { self.rt.EndDraw(None, None)? };
        Ok(())
    }

    pub fn solid_brush(&self, color: D2D1_COLOR_F) -> Result<ID2D1SolidColorBrush> {
        let key = [color.r.to_bits(), color.g.to_bits(), color.b.to_bits(), color.a.to_bits()];
        if let Some(brush) = self.brushes.borrow().get(&key) {
            return Ok(brush.clone());
        }
        let brush = unsafe { self.rt.CreateSolidColorBrush(&color, None)? };
        let mut brushes = self.brushes.borrow_mut();
        if brushes.len() < MAX_BRUSHES {
            brushes.insert(key, brush.clone());
        }
        Ok(brush)
    }

    pub fn linear_gradient_v(
        &self,
        y0: f32,
        y1: f32,
        stops: &[(f32, D2D1_COLOR_F)],
    ) -> Result<ID2D1LinearGradientBrush> {
        self.linear_gradient(
            D2D_POINT_2F { x: 0.0, y: y0 },
            D2D_POINT_2F { x: 0.0, y: y1 },
            stops,
        )
    }

    pub fn linear_gradient_h(
        &self,
        x0: f32,
        x1: f32,
        stops: &[(f32, D2D1_COLOR_F)],
    ) -> Result<ID2D1LinearGradientBrush> {
        self.linear_gradient(
            D2D_POINT_2F { x: x0, y: 0.0 },
            D2D_POINT_2F { x: x1, y: 0.0 },
            stops,
        )
    }

    pub fn linear_gradient(
        &self,
        start: D2D_POINT_2F,
        end: D2D_POINT_2F,
        stops: &[(f32, D2D1_COLOR_F)],
    ) -> Result<ID2D1LinearGradientBrush> {
        let d2d_stops: Vec<D2D1_GRADIENT_STOP> = stops
            .iter()
            .map(|&(position, color)| D2D1_GRADIENT_STOP { position, color })
            .collect();
        unsafe {
            let collection = self.rt.CreateGradientStopCollection(
                &d2d_stops,
                D2D1_GAMMA_2_2,
                D2D1_EXTEND_MODE_CLAMP,
            )?;
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: start,
                endPoint: end,
            };
            Ok(self.rt.CreateLinearGradientBrush(&props, None, &collection)?)
        }
    }

    pub fn fill_rect(&self, rect: D2D_RECT_F, color: D2D1_COLOR_F) {
        if let Ok(b) = self.solid_brush(color) {
            unsafe {
                self.rt.FillRectangle(&rect, &b);
            }
        }
    }

    pub fn fill_rounded(&self, rect: D2D_RECT_F, radius: f32, color: D2D1_COLOR_F) {
        if let Ok(b) = self.solid_brush(color) {
            let rr = D2D1_ROUNDED_RECT {
                rect,
                radiusX: radius,
                radiusY: radius,
            };
            unsafe {
                self.rt.FillRoundedRectangle(&rr, &b);
            }
        }
    }

    pub fn stroke_rounded(&self, rect: D2D_RECT_F, radius: f32, color: D2D1_COLOR_F, width: f32) {
        if let Ok(b) = self.solid_brush(color) {
            let rr = D2D1_ROUNDED_RECT {
                rect,
                radiusX: radius,
                radiusY: radius,
            };
            unsafe {
                self.rt.DrawRoundedRectangle(&rr, &b, width, None);
            }
        }
    }

    pub fn draw_line(&self, x0: f32, y0: f32, x1: f32, y1: f32, color: D2D1_COLOR_F, width: f32) {
        if let Ok(b) = self.solid_brush(color) {
            unsafe {
                self.rt.DrawLine(
                    D2D_POINT_2F { x: x0, y: y0 },
                    D2D_POINT_2F { x: x1, y: y1 },
                    &b,
                    width,
                    None,
                );
            }
        }
    }

    pub fn fill_ellipse(&self, cx: f32, cy: f32, rx: f32, ry: f32, color: D2D1_COLOR_F) {
        if let Ok(b) = self.solid_brush(color) {
            let e = D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: cx, y: cy },
                radiusX: rx,
                radiusY: ry,
            };
            unsafe {
                self.rt.FillEllipse(&e, &b);
            }
        }
    }

    pub fn stroke_ellipse(
        &self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        color: D2D1_COLOR_F,
        width: f32,
    ) {
        if let Ok(b) = self.solid_brush(color) {
            let e = D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: cx, y: cy },
                radiusX: rx,
                radiusY: ry,
            };
            unsafe {
                self.rt.DrawEllipse(&e, &b, width, None);
            }
        }
    }

    pub fn fill_radial_circle(
        &self,
        cx: f32,
        cy: f32,
        r: f32,
        stops: &[(f32, D2D1_COLOR_F)],
    ) {
        let d2d_stops: Vec<D2D1_GRADIENT_STOP> = stops
            .iter()
            .map(|&(position, color)| D2D1_GRADIENT_STOP { position, color })
            .collect();
        unsafe {
            let Ok(collection) = self.rt.CreateGradientStopCollection(
                &d2d_stops,
                D2D1_GAMMA_2_2,
                D2D1_EXTEND_MODE_CLAMP,
            ) else {
                return;
            };
            let props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
                center: D2D_POINT_2F { x: cx, y: cy },
                gradientOriginOffset: D2D_POINT_2F { x: 0.0, y: -r * 0.25 },
                radiusX: r,
                radiusY: r,
            };
            let Ok(brush) = self
                .rt
                .CreateRadialGradientBrush(&props, None, &collection)
            else {
                return;
            };
            let e = D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: cx, y: cy },
                radiusX: r,
                radiusY: r,
            };
            self.rt.FillEllipse(&e, &brush);
        }
    }

    pub fn fill_polygon(&self, points: &[(f32, f32)], color: D2D1_COLOR_F) -> Result<()> {
        if points.len() < 3 { return Ok(()); }
        let brush = self.solid_brush(color)?;
        unsafe {
            let path = self.d2d_factory.CreatePathGeometry()?;
            let sink = path.Open()?;
            sink.BeginFigure(D2D_POINT_2F { x: points[0].0, y: points[0].1 }, D2D1_FIGURE_BEGIN_FILLED);
            for &(x, y) in &points[1..] {
                sink.AddLine(D2D_POINT_2F { x, y });
            }
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
            self.rt.FillGeometry(&path, &brush, None);
        }
        Ok(())
    }

    /// Fills a clockwise pie wedge starting from 12 o'clock (`fraction` in `0.0..=1.0`).
    pub fn fill_pie_clockwise(&self, cx: f32, cy: f32, r: f32, fraction: f32, color: D2D1_COLOR_F) {
        let f = fraction.clamp(0.0, 1.0);
        if f <= 0.002 {
            return;
        }
        if f >= 0.998 {
            self.fill_ellipse(cx, cy, r, r, color);
            return;
        }
        let Ok(brush) = self.solid_brush(color) else {
            return;
        };
        let start_rad = -std::f32::consts::FRAC_PI_2;
        let end_rad = start_rad + f * std::f32::consts::TAU;
        let p_start = D2D_POINT_2F {
            x: cx + r * start_rad.cos(),
            y: cy + r * start_rad.sin(),
        };
        let p_end = D2D_POINT_2F {
            x: cx + r * end_rad.cos(),
            y: cy + r * end_rad.sin(),
        };
        unsafe {
            let Ok(geo) = self.d2d_factory.CreatePathGeometry() else {
                return;
            };
            let Ok(sink) = geo.Open() else {
                return;
            };
            sink.BeginFigure(D2D_POINT_2F { x: cx, y: cy }, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(p_start);
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: p_end,
                size: D2D_SIZE_F {
                    width: r,
                    height: r,
                },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                arcSize: if f > 0.5 {
                    D2D1_ARC_SIZE_LARGE
                } else {
                    D2D1_ARC_SIZE_SMALL
                },
            });
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            if sink.Close().is_ok() {
                self.rt.FillGeometry(&geo, &brush, None);
            }
        }
    }

    /// Strokes a clockwise circular arc starting from 12 o'clock with rounded caps (`fraction` in `0.0..=1.0`).
    pub fn draw_arc_clockwise(
        &self,
        cx: f32,
        cy: f32,
        r: f32,
        fraction: f32,
        color: D2D1_COLOR_F,
        stroke_width: f32,
    ) {
        let f = fraction.clamp(0.0, 1.0);
        if f <= 0.002 {
            return;
        }
        if f >= 0.998 {
            self.stroke_ellipse(cx, cy, r, r, color, stroke_width);
            return;
        }
        let Ok(brush) = self.solid_brush(color) else {
            return;
        };
        let start_rad = -std::f32::consts::FRAC_PI_2;
        let end_rad = start_rad + f * std::f32::consts::TAU;
        let p_start = D2D_POINT_2F {
            x: cx + r * start_rad.cos(),
            y: cy + r * start_rad.sin(),
        };
        let p_end = D2D_POINT_2F {
            x: cx + r * end_rad.cos(),
            y: cy + r * end_rad.sin(),
        };
        unsafe {
            let Ok(geo) = self.d2d_factory.CreatePathGeometry() else {
                return;
            };
            let Ok(sink) = geo.Open() else {
                return;
            };
            sink.BeginFigure(p_start, D2D1_FIGURE_BEGIN_HOLLOW);
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: p_end,
                size: D2D_SIZE_F {
                    width: r,
                    height: r,
                },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
                arcSize: if f > 0.5 {
                    D2D1_ARC_SIZE_LARGE
                } else {
                    D2D1_ARC_SIZE_SMALL
                },
            });
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            if sink.Close().is_ok() {
                self.rt
                    .DrawGeometry(&geo, &brush, stroke_width, self.round_stroke.as_ref());
            }
        }
    }

    pub fn draw_text(
        &self,
        text: &str,
        fmt: &IDWriteTextFormat,
        rect: D2D_RECT_F,
        color: D2D1_COLOR_F,
    ) {
        if text.is_empty() {
            return;
        }
        with_wide_text(text, |wide| self.draw_wide(wide, fmt, rect, color));
    }

    fn draw_wide(
        &self,
        wide: &[u16],
        fmt: &IDWriteTextFormat,
        rect: D2D_RECT_F,
        color: D2D1_COLOR_F,
    ) {
        if let Ok(b) = self.solid_brush(color) {
            unsafe {
                self.rt.DrawText(
                    wide,
                    fmt,
                    &rect,
                    &b,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    Default::default(),
                );
            }
        }
    }

    pub fn draw_text_shadowed(
        &self,
        text: &str,
        fmt: &IDWriteTextFormat,
        rect: D2D_RECT_F,
        color: D2D1_COLOR_F,
    ) {
        if text.is_empty() {
            return;
        }
        let shadow_rect = D2D_RECT_F {
            left: rect.left,
            top: rect.top + 1.0,
            right: rect.right,
            bottom: rect.bottom + 1.0,
        };
        with_wide_text(text, |wide| {
            self.draw_wide(wide, fmt, shadow_rect, rgba(0, 0, 0, 0.85 * color.a));
            self.draw_wide(wide, fmt, rect, color);
        });
    }

    pub fn copy_pixels(&mut self) -> Result<&[u8]> {
        let stride = self.width.checked_mul(4).ok_or_else(|| anyhow!("invalid overlay stride"))?;
        let pixels = self.buffer.bytes_mut();
        let rc = WICRect {
            X: 0,
            Y: 0,
            Width: self.width as i32,
            Height: self.height as i32,
        };
        unsafe {
            self.bitmap.CopyPixels(&rc, stride, pixels)?;
        }
        Ok(pixels)
    }

    /// Blit a previously prepared opaque frame, including clipped button regions.
    /// The UI thread refreshes it via copy_pixels only after a state change.
    pub fn paint_cached(&self, dc: HDC, x: i32, y: i32, w: i32, h: i32) -> Result<()> {
        use windows::Win32::Graphics::Gdi::{BitBlt, SRCCOPY};
        unsafe { BitBlt(dc, 0, 0, w, h, self.buffer.dc, x, y, SRCCOPY)?; }
        Ok(())
    }

    /// Presents premultiplied BGRA pixels to a Win32 layered HWND (`UpdateLayeredWindow`).
    pub fn present_to_hwnd(&mut self, hwnd: HWND, x: i32, y: i32) -> Result<()> {
        let w = self.width as i32;
        let h = self.height as i32;
        self.copy_pixels()?;
        unsafe {
            let screen_dc = GetDC(HWND::default());
            let pt_dst = POINT { x, y };
            let sz = SIZE { cx: w, cy: h };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let res = UpdateLayeredWindow(
                hwnd,
                screen_dc,
                Some(&pt_dst),
                Some(&sz),
                self.buffer.dc,
                Some(&pt_src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            ReleaseDC(HWND::default(), screen_dc);
            res.map_err(|e| anyhow!("UpdateLayeredWindow failed: {e}"))?;
        }
        Ok(())
    }

    /// Exports the rendered Direct2D surface directly to a PNG file via WIC (for headless UI verification).
    pub fn save_png(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let path_w = to_wide(&path.to_string_lossy());
        unsafe {
            let stream = self.wic_factory.CreateStream()?;
            stream.InitializeFromFilename(PCWSTR(path_w.as_ptr()), 0x40000000)?; // GENERIC_WRITE
            let encoder = self
                .wic_factory
                .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
            let frame = frame.ok_or_else(|| anyhow!("CreateNewFrame returned None"))?;
            frame.Initialize(None)?;
            frame.SetSize(self.width, self.height)?;
            let mut fmt = GUID_WICPixelFormat32bppPBGRA;
            frame.SetPixelFormat(&mut fmt)?;
            let src: windows::Win32::Graphics::Imaging::IWICBitmapSource = self.bitmap.cast()?;
            frame.WriteSource(&src, std::ptr::null())?;
            frame.Commit()?;
            encoder.Commit()?;
        }
        Ok(())
    }
}

pub fn weight_normal() -> DWRITE_FONT_WEIGHT {
    DWRITE_FONT_WEIGHT_NORMAL
}
pub fn weight_semibold() -> DWRITE_FONT_WEIGHT {
    DWRITE_FONT_WEIGHT_SEMI_BOLD
}
pub fn weight_bold() -> DWRITE_FONT_WEIGHT {
    DWRITE_FONT_WEIGHT_BOLD
}
pub fn weight_extrabold() -> DWRITE_FONT_WEIGHT {
    DWRITE_FONT_WEIGHT_EXTRA_BOLD
}
pub fn align_left() -> DWRITE_TEXT_ALIGNMENT {
    DWRITE_TEXT_ALIGNMENT_LEADING
}
pub fn align_center() -> DWRITE_TEXT_ALIGNMENT {
    DWRITE_TEXT_ALIGNMENT_CENTER
}
pub fn align_right() -> DWRITE_TEXT_ALIGNMENT {
    DWRITE_TEXT_ALIGNMENT_TRAILING
}

#[cfg(test)]
mod presentation_tests {
    use super::*;

    #[test]
    fn overlay_labels_preserve_unicode_on_both_sides_of_the_stack_limit() {
        for text in [String::new(), "伤害 123".to_string(), "🗡".repeat(24), "首领🗡".repeat(25)] {
            with_wide_text(&text, |wide| assert_eq!(String::from_utf16(wide).unwrap(), text));
        }
    }

    #[test]
    fn repeated_overlay_frames_reuse_formats_and_target_local_brushes() {
        let ctx = D2dContext::new().unwrap();
        let mut surface = ctx.create_surface(16, 16).unwrap();
        let format = |size, align, centered| {
            ctx.text_format("Segoe UI", size, weight_bold(), align, centered).unwrap()
        };
        let white = rgba(255, 255, 255, 1.0);
        let label = format(12.0, align_left(), true);
        let paint = surface.solid_brush(white).unwrap();
        for _ in 0..100 {
            assert_eq!(format(12.0, align_left(), true).as_raw(), label.as_raw());
            assert_eq!(surface.solid_brush(white).unwrap().as_raw(), paint.as_raw());
        }
        assert_eq!(ctx.formats.borrow().len(), 1);
        assert_eq!(surface.brushes.borrow().len(), 1);
        assert_ne!(format(12.0, align_right(), true).as_raw(), label.as_raw());
        assert_ne!(format(12.0, align_left(), false).as_raw(), label.as_raw());
        for n in 0..100u8 {
            let _ = format(9.0 + f32::from(n), align_center(), true);
            let _ = surface.solid_brush(rgba(n, 0, 0, 1.0)).unwrap();
        }
        assert_eq!(ctx.formats.borrow().len(), MAX_TEXT_FORMATS);
        assert_eq!(surface.brushes.borrow().len(), MAX_BRUSHES);
        surface.ensure_size(&ctx, 24, 24).unwrap();
        assert!(surface.brushes.borrow().is_empty());
        assert_ne!(surface.solid_brush(white).unwrap().as_raw(), paint.as_raw());
    }

    #[test]
    fn invalid_color_text_cannot_split_utf8_in_the_renderer() {
        for text in ["#灰色", "#红色00", "未设置", "#00？00", "#GG0011", "#12"] {
            let c = parse_hex_color(text, 0.5);
            let fallback = rgba(112, 160, 200, 0.5);
            assert_eq!((c.r, c.g, c.b, c.a), (fallback.r, fallback.g, fallback.b, fallback.a));
        }
        let c = parse_hex_color("#FF00aa", 1.0);
        assert_eq!((c.r, c.g, c.b, c.a), (1.0, 0.0, 170.0 / 255.0, 1.0));
    }

    #[test]
    fn hidden_layered_window_reuses_pixels_across_frames_and_resizes() {
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, IsWindowVisible, WINDOW_EX_STYLE, WS_POPUP,
        };
        let ctx = D2dContext::new().unwrap();
        let mut surface = ctx.create_surface(127, 39).unwrap();
        let h = unsafe {
            CreateWindowExW(WINDOW_EX_STYLE(crate::window_util::overlay_ex_style(true, true)),
                w!("STATIC"), w!(""), WS_POPUP, 0, 0, 127, 39, HWND::default(),
                None, windows::Win32::Foundation::HINSTANCE::default(), None).unwrap()
        };
        let rect = D2D_RECT_F { left: 0.0, top: 0.0, right: 127.0, bottom: 39.0 };
        let original_dc = surface.buffer.dc;
        let original_bitmap = surface.buffer.bitmap;
        for frame in 0..100 {
            surface.begin();
            if frame % 2 == 0 { surface.fill_rect(rect, rgba(255, 0, 0, 1.0)); }
            surface.end().unwrap();
            surface.present_to_hwnd(h, 0, 0).unwrap();
            assert_eq!(surface.buffer.dc, original_dc);
            assert_eq!(surface.buffer.bitmap, original_bitmap);
            let data = surface.copy_pixels().unwrap();
            assert_eq!(data.len(), 127 * 39 * 4);
            let expected = if frame % 2 == 0 { [0, 0, 255, 255] } else { [0; 4] };
            assert_eq!(data[..4], expected);
            assert_eq!(data[data.len() - 4..], expected);
        }
        surface.ensure_size(&ctx, 79, 53).unwrap();
        surface.begin();
        surface.end().unwrap();
        surface.present_to_hwnd(h, 0, 0).unwrap();
        assert_eq!(surface.copy_pixels().unwrap().len(), 79 * 53 * 4);
        assert!(PresentationBuffer::new(u32::MAX, 1).is_err());
        unsafe {
            assert!(!IsWindowVisible(h).as_bool());
            DestroyWindow(h).unwrap();
        }
    }
}
