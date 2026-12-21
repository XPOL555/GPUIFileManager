//! Win32 side of icons and thumbnails: system image list icons and shell thumbnails
//! as straight-alpha `0xAARRGGBB` pixels. Everything here blocks, so it only runs on
//! the worker threads of `icons`.

use std::path::Path;
use std::sync::Arc;

/// Straight-alpha `0xAARRGGBB` pixels, rows top to bottom.
/// On little-endian targets this is byte-identical to `[B, G, R, A]` (32 bpp `BI_RGB`).
#[derive(Clone)]
pub struct Bitmap {
    pub width: u32,
    pub height: u32,
    pub pixels: Arc<[u32]>,
}

impl Bitmap {
    /// Builds a bitmap directly from a shared straight-alpha `0xAARRGGBB` pixel buffer.
    pub fn from_shared(width: u32, height: u32, pixels: Arc<[u32]>) -> Self {
        Self { width, height, pixels }
    }

    /// Builds a bitmap directly from straight-alpha `0xAARRGGBB` pixels.
    #[cfg(test)]
    pub fn from_pixels(width: u32, height: u32, pixels: Vec<u32>) -> Self {
        Self::from_shared(width, height, Arc::from(pixels))
    }

    /// Builds a bitmap from straight-alpha `[B, G, R, A]` bytes.
    #[cfg(test)]
    pub fn from_bgra(width: u32, height: u32, bgra: &[u8]) -> Self {
        let len = bgra.len() / 4;
        #[cfg(target_endian = "little")]
        let pixels = {
            let mut out = Vec::<u32>::with_capacity(len);
            // SAFETY: On little-endian, `[b, g, r, a]` has the exact bit layout of
            // `u32::from_le_bytes([b, g, r, a])` (`0xAARRGGBB`). Copying `len * 4` bytes
            // initializes all `len` `u32` elements of `out`.
            unsafe {
                std::ptr::copy_nonoverlapping(bgra.as_ptr(), out.as_mut_ptr() as *mut u8, len * 4);
                out.set_len(len);
            }
            out
        };
        #[cfg(not(target_endian = "little"))]
        let pixels: Vec<u32> =
            bgra.chunks_exact(4).map(|px| u32::from_le_bytes([px[0], px[1], px[2], px[3]])).collect();
        Self::from_pixels(width, height, pixels)
    }

    /// Size of the pixel buffer in bytes.
    pub fn byte_len(&self) -> usize {
        self.pixels.len() * 4
    }

    /// Zero-copy shared handle to the `0xAARRGGBB` pixel buffer.
    pub fn shared_pixels(&self) -> Arc<[u32]> {
        Arc::clone(&self.pixels)
    }
}

/// System image list sizes. The first three follow the system DPI, jumbo is 256 px.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconSize {
    /// Rows, sidebar, tabs (16 px at 100%).
    Small,
    /// Medium icon view (48 px).
    ExtraLarge,
    /// Large icon views (256 px).
    Jumbo,
}

#[cfg(windows)]
pub use win::*;

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Foundation::{RECT, SIZE};
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
        DeleteObject, GetDIBits, GetObjectW, HBITMAP, HDC,
    };
    use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
    use windows::Win32::System::Ole::OleInitialize;
    use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
    use windows::Win32::UI::Shell::{
        ILFree, IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_FLAGS, SHGFI_ICON,
        SHGFI_OVERLAYINDEX, SHGFI_PIDL, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHGSI_SYSICONINDEX, SHGetFileInfoW,
        SHGetImageList, SHGetStockIconInfo, SHIL_EXTRALARGE, SHIL_JUMBO, SHIL_SMALL, SHParseDisplayName, SHSTOCKICONID,
        SHSTOCKICONINFO, SIIGBF_THUMBNAILONLY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
    use windows::core::{Interface, PCWSTR};

    /// Worker threads call this once: shell icon and thumbnail handlers require STA OLE/COM,
    /// and the system image list must be initialized serially before concurrent shell icon queries.
    pub fn init_worker_thread() {
        unsafe {
            let _ = OleInitialize(None);
        }
        static SHELL_ICONS_INIT: std::sync::OnceLock<()> = std::sync::OnceLock::new();
        SHELL_ICONS_INIT.get_or_init(|| {
            let _ = icon_index(Path::new("folder"), 0x10, true, false);
        });
    }

    fn wide(p: &Path) -> Vec<u16> {
        p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Index into the system image list, with the overlay (shortcut arrow) in the high
    /// byte when `overlay` is set. `from_attributes` skips the disk and answers from
    /// the name and `attrs` alone (same icon for every file of a type).
    pub fn icon_index(path: &Path, attrs: u32, from_attributes: bool, overlay: bool) -> Option<i32> {
        let w = wide(path);
        let mut info = SHFILEINFOW::default();
        let mut flags = SHGFI_SYSICONINDEX;
        if from_attributes {
            flags |= SHGFI_USEFILEATTRIBUTES;
        }
        if overlay {
            // The overlay index only comes with an icon handle.
            flags |= SHGFI_OVERLAYINDEX | SHGFI_ICON;
        }
        let ok = unsafe {
            SHGetFileInfoW(
                PCWSTR(w.as_ptr()),
                FILE_FLAGS_AND_ATTRIBUTES(attrs),
                Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_FLAGS(flags.0),
            )
        };
        if !info.hIcon.is_invalid() {
            unsafe {
                let _ = DestroyIcon(info.hIcon);
            }
        }
        (ok != 0).then_some(info.iIcon)
    }

    /// Index of a shell item that is not a file (`shell:` or `::{CLSID}` names), from
    /// the first of `names` the shell knows.
    pub fn shell_icon_index(names: &[&str]) -> Option<i32> {
        names.iter().find_map(|name| unsafe {
            let w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let mut pidl = std::ptr::null_mut();
            SHParseDisplayName(PCWSTR(w.as_ptr()), None, &mut pidl, 0, None).ok()?;
            let mut info = SHFILEINFOW::default();
            let ok = SHGetFileInfoW(
                PCWSTR(pidl as *const u16),
                FILE_FLAGS_AND_ATTRIBUTES(0),
                Some(&mut info),
                std::mem::size_of::<SHFILEINFOW>() as u32,
                SHGFI_PIDL | SHGFI_SYSICONINDEX,
            );
            ILFree(Some(pidl));
            (ok != 0).then_some(info.iIcon)
        })
    }

    /// Index of one of the shell's stock icons (`SIID_*`).
    pub fn stock_icon_index(id: i32) -> Option<i32> {
        let mut info = SHSTOCKICONINFO { cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32, ..Default::default() };
        unsafe { SHGetStockIconInfo(SHSTOCKICONID(id), SHGSI_SYSICONINDEX, &mut info) }.ok()?;
        Some(info.iSysImageIndex)
    }

    pub fn icon_bitmap(index: i32, size: IconSize) -> Option<Bitmap> {
        let list = match size {
            IconSize::Small => SHIL_SMALL,
            IconSize::ExtraLarge => SHIL_EXTRALARGE,
            IconSize::Jumbo => SHIL_JUMBO,
        };
        let bitmap = list_icon(index, list as i32)?;
        // Icons that only ship small images come out of the jumbo list as a 32 px
        // picture in the corner of a 256 px canvas: use the 48 px one instead.
        if size == IconSize::Jumbo && !has_opaque_beyond(&bitmap, 64) {
            return list_icon(index, SHIL_EXTRALARGE as i32);
        }
        Some(bitmap)
    }

    fn list_icon(index: i32, list: i32) -> Option<Bitmap> {
        unsafe {
            let images: IImageList = SHGetImageList(list).ok()?;
            let overlay = ((index as u32) >> 24) & 0xF;
            let flags = ILD_TRANSPARENT.0 | (overlay << 8);
            let icon = images.GetIcon(index & 0x00FF_FFFF, flags).ok()?;
            let bitmap = icon_pixels(icon);
            let _ = DestroyIcon(icon);
            bitmap
        }
    }

    /// Whether any visible pixel lies outside the top-left `limit × limit` square.
    pub(super) fn has_opaque_beyond(b: &Bitmap, limit: u32) -> bool {
        let (w, h, lim) = (b.width as usize, b.height as usize, limit as usize);
        if b.pixels.len() < w * h {
            return false;
        }
        for y in lim..h {
            let row = &b.pixels[y * w..(y + 1) * w];
            if row.iter().any(|&px| (px >> 24) != 0) {
                return true;
            }
        }
        if w > lim {
            for y in 0..h.min(lim) {
                let row = &b.pixels[y * w + lim..(y + 1) * w];
                if row.iter().any(|&px| (px >> 24) != 0) {
                    return true;
                }
            }
        }
        false
    }

    /// Thread-local reusable memory DC for `GetDIBits`, freed when the thread exits.
    struct ThreadDc(HDC);

    impl Drop for ThreadDc {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DeleteDC(self.0);
                }
            }
        }
    }

    thread_local! {
        static THREAD_DC: ThreadDc = ThreadDc(unsafe { CreateCompatibleDC(None) });
    }

    /// Runs `f` with this thread's cached memory DC, falling back to a temporary DC if
    /// TLS is tearing down or the cached DC failed to create.
    fn with_thread_dc<R>(f: impl FnOnce(HDC) -> R) -> Option<R> {
        if let Ok(Some(dc)) = THREAD_DC.try_with(|tdc| (!tdc.0.is_invalid()).then_some(tdc.0)) {
            return Some(f(dc));
        }
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.is_invalid() {
            return None;
        }
        let result = f(dc);
        unsafe {
            let _ = DeleteDC(dc);
        }
        Some(result)
    }

    /// Allocates a zero-initialized `Arc<[u32]>` pixel buffer in a single allocation.
    fn alloc_pixel_buffer(len: usize) -> Arc<[u32]> {
        // SAFETY: All-zero bytes are a valid `u32` value.
        unsafe { Arc::<[u32]>::new_zeroed_slice(len).assume_init() }
    }

    unsafe fn icon_pixels(icon: HICON) -> Option<Bitmap> {
        unsafe {
            let mut info = ICONINFO::default();
            GetIconInfo(icon, &mut info).ok()?;
            let (color, mask) = (info.hbmColor, info.hbmMask);
            let result = if color.is_invalid() {
                None
            } else {
                // Icon color bitmaps carry straight alpha already.
                read_bitmap(color).map(|(width, height, mut pixels)| {
                    if let Some(buf) = Arc::get_mut(&mut pixels)
                        && buf.iter().all(|&px| (px >> 24) == 0)
                        && let Some((_, _, mask_pixels)) = read_bitmap(mask)
                    {
                        // Old icon without alpha: the mask says what is transparent.
                        for (px, m) in buf.iter_mut().zip(mask_pixels.iter()) {
                            if (*m & 0xFF) == 0 {
                                *px = (*px & 0x00FF_FFFF) | 0xFF00_0000;
                            } else {
                                *px &= 0x00FF_FFFF;
                            }
                        }
                    }
                    Bitmap::from_shared(width, height, pixels)
                })
            };
            if !color.is_invalid() {
                let _ = DeleteObject(color.into());
            }
            if !mask.is_invalid() {
                let _ = DeleteObject(mask.into());
            }
            result
        }
    }

    /// Any bitmap as 32 bpp top-down `0xAARRGGBB` pixels (alpha as stored), read
    /// directly into a single `Arc<[u32]>` allocation with zero intermediate copy.
    pub(super) unsafe fn read_bitmap(bitmap: HBITMAP) -> Option<(u32, u32, Arc<[u32]>)> {
        unsafe {
            let mut bm = BITMAP::default();
            if GetObjectW(bitmap.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as _)) == 0 {
                return None;
            }
            let (width, height) = (bm.bmWidth, bm.bmHeight.abs());
            if width <= 0 || height <= 0 {
                return None;
            }
            let len = (width as usize).checked_mul(height as usize)?;
            let mut info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut pixels = alloc_pixel_buffer(len);
            let buf = Arc::get_mut(&mut pixels)?;
            let lines = with_thread_dc(|dc| {
                GetDIBits(dc, bitmap, 0, height as u32, Some(buf.as_mut_ptr() as _), &mut info, DIB_RGB_COLORS)
            })?;
            (lines == height).then_some((width as u32, height as u32, pixels))
        }
    }

    /// A menu item's bitmap (32 bpp premultiplied, or without alpha) as straight `0xAARRGGBB`.
    /// `None` for the special values menus use in place of a bitmap.
    pub fn menu_bitmap(bitmap: HBITMAP) -> Option<Bitmap> {
        // HBMMENU_CALLBACK (-1) and the HBMMENU_* system glyphs (1 to 11). Real handles
        // are 32-bit values sign-extended: they may look negative.
        let value = bitmap.0 as isize;
        if value == -1 || (0..=11).contains(&value) {
            return None;
        }
        let (width, height, mut pixels) = unsafe { read_bitmap(bitmap)? };
        if let Some(buf) = Arc::get_mut(&mut pixels) {
            normalize_premultiplied(buf);
        }
        Some(Bitmap::from_shared(width, height, pixels))
    }

    /// Pixels something draws into a transparent `width` × `height` canvas (owner-drawn
    /// menu icons). Drawing without alpha leaves it at 0: those pixels count as opaque
    /// unless black.
    pub fn draw_to_bitmap(width: u32, height: u32, draw: impl FnOnce(HDC, RECT)) -> Option<Bitmap> {
        use windows::Win32::Graphics::Gdi::{CreateDIBSection, GdiFlush, SelectObject};
        if width == 0 || height == 0 || width > 256 || height > 256 {
            return None;
        }
        unsafe {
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
            let dc = CreateCompatibleDC(None);
            let mut bits = std::ptr::null_mut();
            let Ok(dib) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            let old = SelectObject(dc, dib.into());
            draw(dc, RECT { left: 0, top: 0, right: width as i32, bottom: height as i32 });
            let _ = GdiFlush();
            let len = (width * height) as usize;
            let mut pixels: Arc<[u32]> = Arc::from(std::slice::from_raw_parts(bits as *const u32, len));
            SelectObject(dc, old);
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(dc);
            let buf = Arc::get_mut(&mut pixels)?;
            if buf.iter().all(|&px| (px >> 24) == 0) {
                for px in buf.iter_mut() {
                    if (*px & 0x00FF_FFFF) != 0 {
                        *px |= 0xFF00_0000;
                    }
                }
            } else {
                unpremultiply(buf);
            }
            // Nothing drawn at all.
            if buf.iter().all(|&px| (px >> 24) == 0) {
                return None;
            }
            Some(Bitmap::from_shared(width, height, pixels))
        }
    }

    fn normalize_premultiplied(pixels: &mut [u32]) {
        if pixels.iter().all(|&px| (px >> 24) == 0) {
            for px in pixels.iter_mut() {
                *px |= 0xFF00_0000;
            }
        } else {
            unpremultiply(pixels);
        }
    }

    pub(super) fn unpremultiply(pixels: &mut [u32]) {
        for px in pixels.iter_mut() {
            let p = *px;
            let a = p >> 24;
            if a > 0 && a < 255 {
                let half = a / 2;
                let r = ((((p >> 16) & 0xFF) * 255 + half) / a).min(255);
                let g = ((((p >> 8) & 0xFF) * 255 + half) / a).min(255);
                let b = (((p & 0xFF) * 255 + half) / a).min(255);
                *px = (a << 24) | (r << 16) | (g << 8) | b;
            }
        }
    }

    /// The shell's thumbnail (images, videos, documents with a preview handler) no
    /// larger than `px`, or `None` when the item has no thumbnail, only an icon.
    pub fn thumbnail(path: &Path, px: u32) -> Option<Bitmap> {
        unsafe {
            let w = wide(path);
            let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
            let factory: IShellItemImageFactory = item.cast().ok()?;
            let bitmap = factory.GetImage(SIZE { cx: px as i32, cy: px as i32 }, SIIGBF_THUMBNAILONLY).ok()?;
            let result = read_bitmap(bitmap).map(|(width, height, mut pixels)| {
                // The factory hands out premultiplied pixels; opaque formats come with alpha 0.
                if let Some(buf) = Arc::get_mut(&mut pixels) {
                    normalize_premultiplied(buf);
                }
                Bitmap::from_shared(width, height, pixels)
            });
            let _ = DeleteObject(bitmap.into());
            result
        }
    }
}

#[cfg(not(windows))]
mod fallback {
    use super::*;
    pub fn init_worker_thread() {}
    pub fn icon_index(_path: &Path, _attrs: u32, _from_attributes: bool, _overlay: bool) -> Option<i32> {
        None
    }
    pub fn shell_icon_index(_names: &[&str]) -> Option<i32> {
        None
    }
    pub fn stock_icon_index(_id: i32) -> Option<i32> {
        None
    }
    pub fn icon_bitmap(_index: i32, _size: IconSize) -> Option<Bitmap> {
        None
    }
    pub fn thumbnail(_path: &Path, _px: u32) -> Option<Bitmap> {
        None
    }
}
#[cfg(not(windows))]
pub use fallback::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmap_u32_pixel_conversion() {
        // [B, G, R, A] -> 0xAARRGGBB
        let b = Bitmap::from_bgra(2, 1, &[0x11, 0x22, 0x33, 0x44, 0xAA, 0xBB, 0xCC, 0xFF]);
        let expected = vec![0x4433_2211u32, 0xFFCC_BBAAu32];
        assert_eq!(&*b.pixels, expected.as_slice());
        assert_eq!(b.byte_len(), 8);
        assert!(Arc::ptr_eq(&b.pixels, &b.shared_pixels()));

        let from_px = Bitmap::from_pixels(2, 1, expected.clone());
        assert_eq!(&*from_px.pixels, expected.as_slice());

        let shared: Arc<[u32]> = Arc::from(expected.as_slice());
        let from_sh = Bitmap::from_shared(2, 1, Arc::clone(&shared));
        assert!(Arc::ptr_eq(&from_sh.pixels, &shared));

        let empty = Bitmap::from_bgra(0, 0, &[]);
        assert!(empty.pixels.is_empty());
        assert_eq!(empty.byte_len(), 0);
    }

    #[cfg(windows)]
    #[test]
    fn read_bitmap_zero_copy_and_thread_dc_reuse() {
        use windows::Win32::Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
        };

        let expected = [0xFF11_2233u32, 0x8044_5566, 0x4077_8899, 0x00AA_BBCC];
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 2,
                biHeight: -2,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let dib = unsafe { CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0) }
            .expect("create test DIB");
        unsafe {
            std::ptr::copy_nonoverlapping(expected.as_ptr(), bits as *mut u32, expected.len());
        }

        // Two reads on the same thread exercise lazy ThreadDc init then reuse, and write
        // directly into unique `Arc<[u32]>` buffers.
        let (w1, h1, p1) = unsafe { win::read_bitmap(dib) }.expect("first read_bitmap");
        let (w2, h2, p2) = unsafe { win::read_bitmap(dib) }.expect("second read_bitmap");
        unsafe {
            let _ = DeleteObject(dib.into());
        }

        assert_eq!((w1, h1), (2, 2));
        assert_eq!((w2, h2), (2, 2));
        assert_eq!(Arc::strong_count(&p1), 1);
        assert_eq!(Arc::strong_count(&p2), 1);
        assert_eq!(&*p1, &expected);
        assert_eq!(&*p2, &expected);
    }

    #[cfg(windows)]
    #[test]
    fn u32_unpremultiply_and_opaque_bounds() {
        let mut pixels = vec![
            0x0000_0000, // transparent
            0x8040_2010, // half-alpha premultiplied (a=128, r=64, g=32, b=16)
            0xFF12_3456, // opaque
        ];
        win::unpremultiply(&mut pixels);
        assert_eq!(pixels[0], 0x0000_0000);
        // r=(64*255+64)/128=128=0x80, g=(32*255+64)/128=64=0x40, b=(16*255+64)/128=32=0x20
        assert_eq!(pixels[1], 0x8080_4020);
        assert_eq!(pixels[2], 0xFF12_3456);

        let mut small = vec![0u32; 4 * 4];
        small[0] = 0xFF00_00FF;
        assert!(!win::has_opaque_beyond(&Bitmap::from_pixels(4, 4, small.clone()), 2));
        small[3] = 0x0100_0000;
        assert!(win::has_opaque_beyond(&Bitmap::from_pixels(4, 4, small), 2));
    }
}
