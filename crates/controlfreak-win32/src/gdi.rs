//! Pixels: copies of the screen and of windows, and pictures for layered windows.

use std::{ffi::c_void, mem::size_of, ptr::NonNull};

use windows::Win32::{
    Foundation::{COLORREF, HWND, POINT, RECT, SIZE},
    Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BitBlt,
        CAPTUREBLT, CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, GetDC, GetDIBits, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY,
        SelectObject,
    },
    Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
    UI::WindowsAndMessaging::{ULW_ALPHA, UPDATELAYEREDWINDOWINFO, UpdateLayeredWindowIndirect},
};

use crate::error::{CallError, Named};

/// A picture of 32 bits a pixel, first row on top.
fn picture_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).unwrap_or(0),
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// The device context of the whole screen.
struct ScreenDc(HDC);

impl ScreenDc {
    fn new() -> Result<Self, CallError> {
        // SAFETY: No window stands for the whole screen.
        let dc = unsafe { GetDC(None) };
        if dc.is_invalid() {
            return Err(CallError::last("GetDC"));
        }
        Ok(Self(dc))
    }
}

impl Drop for ScreenDc {
    fn drop(&mut self) {
        // SAFETY: GetDC gave this context for no window, and it goes back once.
        unsafe { ReleaseDC(None, self.0) };
    }
}

/// A device context in memory.
struct MemoryDc(HDC);

impl MemoryDc {
    fn new(like: Option<HDC>) -> Result<Self, CallError> {
        // SAFETY: Makes a new context like a live one, or like the screen's.
        let dc = unsafe { CreateCompatibleDC(like) };
        if dc.is_invalid() {
            return Err(CallError::last("CreateCompatibleDC"));
        }
        Ok(Self(dc))
    }
}

impl Drop for MemoryDc {
    fn drop(&mut self) {
        // SAFETY: This context is ours alone and is deleted once.
        let _ = unsafe { DeleteDC(self.0) };
    }
}

struct Bitmap(HBITMAP);

impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: This bitmap is ours alone and is deleted once, when no context holds it.
        let _ = unsafe { DeleteObject(self.0.into()) };
    }
}

/// A bitmap in the context that draws into it, until this is dropped.
struct Selected<'a> {
    dc: &'a MemoryDc,
    previous: HGDIOBJ,
}

impl<'a> Selected<'a> {
    fn new(dc: &'a MemoryDc, bitmap: &'a Bitmap) -> Result<Self, CallError> {
        // SAFETY: Both are live, and the lifetime keeps them so for as long as this.
        let previous = unsafe { SelectObject(dc.0, bitmap.0.into()) };
        if previous.is_invalid() {
            return Err(CallError::last("SelectObject"));
        }
        Ok(Self { dc, previous })
    }
}

impl Drop for Selected<'_> {
    fn drop(&mut self) {
        // SAFETY: The context is live, and this is the object it held before.
        unsafe { SelectObject(self.dc.0, self.previous) };
    }
}

/// Copies one size of picture from the screen, as often as needed. Everything is made once, so each
/// further copy allocates nothing.
pub struct ScreenCopy {
    screen: ScreenDc,
    memory: MemoryDc,
    bitmap: Bitmap,
    width: i32,
    height: i32,
}

impl ScreenCopy {
    pub fn new(width: i32, height: i32) -> Result<Self, CallError> {
        const CALL: &str = "CreateCompatibleBitmap";
        if width <= 0 || height <= 0 {
            return Err(CallError::new(CALL, &"a picture needs a size"));
        }
        let screen = ScreenDc::new()?;
        let memory = MemoryDc::new(Some(screen.0))?;
        // SAFETY: The context is live and the size is positive.
        let bitmap = unsafe { CreateCompatibleBitmap(screen.0, width, height) };
        if bitmap.is_invalid() {
            return Err(CallError::last(CALL));
        }
        Ok(Self {
            screen,
            memory,
            bitmap: Bitmap(bitmap),
            width,
            height,
        })
    }

    /// Takes the picture from the screen, with this place at its top left corner.
    pub fn copy_screen(&mut self, left: i32, top: i32) -> Result<(), CallError> {
        let _selected = Selected::new(&self.memory, &self.bitmap)?;
        // SAFETY: Both contexts are live, and the bitmap in the one that is written has this size.
        unsafe {
            BitBlt(
                self.memory.0,
                0,
                0,
                self.width,
                self.height,
                Some(self.screen.0),
                left,
                top,
                SRCCOPY | CAPTUREBLT,
            )
        }
        .named("BitBlt")
    }

    /// Asks the window to draw all of its content into the picture, which works even when other
    /// windows cover it. Waits for as long as the window takes. `false` when it did not draw.
    pub fn print_window(&mut self, hwnd: HWND) -> Result<bool, CallError> {
        /// `PW_RENDERFULLCONTENT`: layered and hardware-accelerated content too.
        const FULL_CONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);
        let _selected = Selected::new(&self.memory, &self.bitmap)?;
        // SAFETY: The context is live. The window is looked up, and Windows carries its drawing
        // over from its own process.
        Ok(unsafe { PrintWindow(hwnd, self.memory.0, FULL_CONTENT) }.as_bool())
    }

    /// Reads the picture as rows of blue, green, red and one unspecified byte, first row on top.
    /// `buffer` must have exactly four bytes for each pixel.
    pub fn read_bgra(&mut self, buffer: &mut [u8]) -> Result<(), CallError> {
        const CALL: &str = "GetDIBits";
        let side = |length: i32| usize::try_from(length).unwrap_or(0);
        let bytes = side(self.width)
            .checked_mul(side(self.height))
            .and_then(|pixels| pixels.checked_mul(4));
        if bytes != Some(buffer.len()) {
            return Err(CallError::new(CALL, &"the buffer has another size"));
        }
        let mut info = picture_info(self.width, self.height);
        // SAFETY: Both objects are live, no context holds the bitmap, and the buffer has room for
        // the picture that `info` describes, as checked.
        let copied = unsafe {
            GetDIBits(
                self.memory.0,
                self.bitmap.0,
                0,
                self.height.unsigned_abs(),
                Some(buffer.as_mut_ptr().cast::<c_void>()),
                &raw mut info,
                DIB_RGB_COLORS,
            )
        };
        if copied == self.height {
            Ok(())
        } else {
            let reason = format!("copied {copied} of {} scan lines", self.height);
            Err(CallError::new(CALL, &reason))
        }
    }
}

/// A picture with transparency, for a layered window. Its pixels are premultiplied BGRA.
pub struct Surface {
    dc: MemoryDc,
    bitmap: Bitmap,
    previous: HGDIOBJ,
    pixels: NonNull<u32>,
    width: usize,
    height: usize,
}

impl Surface {
    pub fn new(width: i32, height: i32) -> Result<Self, CallError> {
        const CALL: &str = "CreateDIBSection";
        let (Ok(columns), Ok(rows)) = (usize::try_from(width), usize::try_from(height)) else {
            return Err(CallError::new(CALL, &"a picture needs a size"));
        };
        if columns == 0 || rows == 0 {
            return Err(CallError::new(CALL, &"a picture needs a size"));
        }
        let info = picture_info(width, height);
        let mut pixels = std::ptr::null_mut::<c_void>();
        // SAFETY: `info` lives through the call and `pixels` is a writable local.
        let bitmap = unsafe {
            CreateDIBSection(
                None,
                &raw const info,
                DIB_RGB_COLORS,
                &raw mut pixels,
                None,
                0,
            )
        }
        .map(Bitmap)
        .named(CALL)?;
        let pixels = NonNull::new(pixels.cast::<u32>())
            .ok_or_else(|| CallError::new(CALL, &"returned no pixel storage"))?;
        let dc = MemoryDc::new(None)?;
        // SAFETY: Both are live. The context gives the bitmap back before either is deleted.
        let previous = unsafe { SelectObject(dc.0, bitmap.0.into()) };
        if previous.is_invalid() {
            return Err(CallError::last("SelectObject"));
        }
        Ok(Self {
            dc,
            bitmap,
            previous,
            pixels,
            width: columns,
            height: rows,
        })
    }

    pub const fn width(&self) -> usize {
        self.width
    }

    pub const fn height(&self) -> usize {
        self.height
    }

    /// The pixels, row by row from the top, as `0xAARRGGBB`.
    pub fn pixels(&mut self) -> &mut [u32] {
        let length = self.width.saturating_mul(self.height);
        // SAFETY: The bitmap has exactly this many pixels, and they live as long as it. Nothing
        // else reaches them while this borrow lasts.
        unsafe { std::slice::from_raw_parts_mut(self.pixels.as_ptr(), length) }
    }

    /// The context to draw into with Direct2D.
    pub(crate) const fn dc(&self) -> HDC {
        self.dc.0
    }

    /// Shows the picture in a layered window at `origin`, with `alpha` over all of it. `dirty`
    /// names the only part that changed since the last time.
    pub fn present(
        &self,
        hwnd: HWND,
        origin: POINT,
        alpha: u8,
        dirty: Option<RECT>,
    ) -> Result<(), CallError> {
        let size = SIZE {
            cx: i32::try_from(self.width).unwrap_or(i32::MAX),
            cy: i32::try_from(self.height).unwrap_or(i32::MAX),
        };
        let source = POINT::default();
        let blend = BLENDFUNCTION {
            BlendOp: u8::try_from(AC_SRC_OVER).unwrap_or(0),
            BlendFlags: 0,
            SourceConstantAlpha: alpha,
            AlphaFormat: u8::try_from(AC_SRC_ALPHA).unwrap_or(1),
        };
        let update = UPDATELAYEREDWINDOWINFO {
            cbSize: u32::try_from(size_of::<UPDATELAYEREDWINDOWINFO>()).unwrap_or(0),
            pptDst: &raw const origin,
            psize: &raw const size,
            hdcSrc: self.dc.0,
            pptSrc: &raw const source,
            crKey: COLORREF(0),
            pblend: &raw const blend,
            dwFlags: ULW_ALPHA,
            prcDirty: dirty.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
            ..Default::default()
        };
        // SAFETY: The context is live, and everything the record points to is a local that lives
        // through the call.
        unsafe { UpdateLayeredWindowIndirect(hwnd, &raw const update) }
            .ok()
            .named("UpdateLayeredWindowIndirect")
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: The context is live, and this is the object it held before. The bitmap can be
        // deleted after this, as its own drop does.
        unsafe { SelectObject(self.dc.0, self.previous) };
        let _ = &self.bitmap;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_needs_a_size_and_a_buffer_that_fits() {
        for (width, height) in [(0, 4), (4, 0), (-4, 4), (4, -4)] {
            assert!(ScreenCopy::new(width, height).is_err());
            assert!(Surface::new(width, height).is_err());
        }
        let mut copy = ScreenCopy::new(3, 2).unwrap();
        for length in [0, 23, 25] {
            assert!(copy.read_bgra(&mut vec![0; length]).is_err(), "{length}");
        }
        copy.read_bgra(&mut [0; 24]).unwrap();
    }

    #[test]
    fn a_window_that_does_not_exist_prints_nothing() {
        let mut copy = ScreenCopy::new(3, 2).unwrap();
        assert!(!copy.print_window(HWND::default()).unwrap());
    }

    #[test]
    fn a_surface_has_one_word_for_each_pixel() {
        let mut surface = Surface::new(5, 3).unwrap();
        assert_eq!((surface.width(), surface.height()), (5, 3));
        assert_eq!(surface.pixels().len(), 15);
        surface.pixels().fill(0xff00_00ff);
        assert_eq!(surface.pixels()[14], 0xff00_00ff);
        let nowhere = surface.present(HWND::default(), POINT::default(), 255, None);
        assert!(nowhere.is_err());
    }
}
