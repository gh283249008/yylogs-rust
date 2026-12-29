//! The website and original uploader share the artwork in /logo.svg.
//! Windows selects the nearest frame in the seven-size embedded ICO.
use anyhow::Result;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Direct2D::ID2D1Bitmap;
use windows::Win32::Graphics::Gdi::HDC;
use windows::Win32::Graphics::Imaging::{GUID_WICPixelFormat32bppPBGRA, WICConvertBitmapSource};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, DrawIconEx, LoadIconW, LoadImageW, SendMessageW, DI_NORMAL, HICON, ICON_BIG, ICON_SMALL,
    IMAGE_ICON, LR_DEFAULTCOLOR, WM_SETICON,
};
use yysls_overlay::{scale_px, D2dContext, LayeredSurface};

// build.rs reserves group 1 for the collector and tray.
const SITE_ICON: PCWSTR = PCWSTR(2usize as *const u16);
pub const SIZE: i32 = 32;

pub struct SiteLogo(HICON);

impl SiteLogo {
    pub fn load(scale: f32) -> Result<Self> {
        let side = scale_px(SIZE, scale).max(1);
        let handle = unsafe {
            let instance = HINSTANCE(GetModuleHandleW(None)?.0);
            LoadImageW(instance, SITE_ICON, IMAGE_ICON, side, side, LR_DEFAULTCOLOR)?
        };
        Ok(Self(HICON(handle.0)))
    }

    // The bitmap is owned by the home page render target. Drop this temporary
    // HICON once the pixels have been transferred.
    pub fn bitmap(ctx: &D2dContext, surface: &LayeredSurface, scale: f32) -> Result<ID2D1Bitmap> {
        let icon = Self::load(scale)?;
        unsafe {
            let source = ctx.wic_factory.CreateBitmapFromHICON(icon.0)?;
            let pixels = WICConvertBitmapSource(&GUID_WICPixelFormat32bppPBGRA, &source)?;
            Ok(surface.rt.CreateBitmapFromWicBitmap(&pixels, None)?)
        }
    }

    pub fn paint(&self, dc: HDC, scale: f32) {
        let side = scale_px(SIZE, scale);
        unsafe {
            let _ = DrawIconEx(
                dc,
                scale_px(16, scale),
                scale_px(12, scale),
                self.0,
                side,
                side,
                0,
                None,
                DI_NORMAL,
            );
        }
    }

    pub fn set_uploader_icon(hwnd: HWND) {
        // LoadIconW provides a shared Windows handle, valid across DPI changes.
        unsafe {
            let Ok(module) = GetModuleHandleW(None) else {
                return;
            };
            if let Ok(icon) = LoadIconW(HINSTANCE(module.0), SITE_ICON) {
                for size in [ICON_SMALL, ICON_BIG] {
                    SendMessageW(hwnd, WM_SETICON, WPARAM(size as usize), LPARAM(icon.0 as isize));
                }
            }
        }
    }
}

impl Drop for SiteLogo {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyIcon(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn website_icon_is_available_at_each_window_scale() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let icon = SiteLogo::load(scale).expect("original website icon in group 2");
            assert!(!icon.0.is_invalid());
        }
    }
}
