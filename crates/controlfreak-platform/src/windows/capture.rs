#![allow(unsafe_code)]

pub(super) use controlfreak_core::scaled_dimensions;
use controlfreak_core::{DisplayLayout, ForegroundWindow, MutationControl, SettleOutcome, timing};
use windows::System::UserProfile::GlobalizationPreferences;
use windows::Win32::{
    Foundation::{HWND, RECT},
    Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
    UI::WindowsAndMessaging::{GetWindowRect, IsHungAppWindow},
};

use super::desktop::{
    describe_foreground, foreground_window, foreground_window_handle, window_display_id,
};
use super::settle::{SettlePolicy, Settler};
use super::visual_change::{ComparisonFrames, SystemPollClock, poll_for_change};
use super::{
    ActionObservation, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, BitmapPixelFormat, CAPTUREBLT,
    CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS, DataWriter, DeleteDC, DeleteObject,
    DisplayBounds, DisplayInfo, DisplayScreenshot, Duration, GetDC, GetDIBits, HBITMAP, HDC,
    HGDIOBJ, HSTRING, Instant, Language, MAX_ACTION_IMAGE_WIDTH, MAX_CAPTURE_BYTES,
    MAX_CAPTURE_WIDTH, MAX_WAIT_MS, ObservationMode, ObservationOptions, OcrEngine, OcrLine,
    OcrRegionRequest, OcrResult, OcrWord, OnceLock, PlatformError, ReleaseDC, SRCCOPY,
    SelectObject, SoftwareBitmap, SystemTime, UNIX_EPOCH, VISUAL_COMPARE_WIDTH, VisualChangeResult,
    WaitForVisualChangeRequest, WindowBounds, c_void, current_cursor_position,
    ensure_dpi_awareness, enumerate_displays, find_display, initialize_com, last_win32_error,
    size_of, win32_error,
};

struct ScreenDc(HDC);

impl ScreenDc {
    fn acquire() -> Result<Self, PlatformError> {
        // SAFETY: A null HWND requests the desktop DC; the returned handle is released by Drop.
        let dc = unsafe { GetDC(None) };
        if dc.is_invalid() {
            Err(last_win32_error("GetDC"))
        } else {
            Ok(Self(dc))
        }
    }
}

impl Drop for ScreenDc {
    fn drop(&mut self) {
        // SAFETY: This DC was acquired by GetDC(None) and is released exactly once here.
        unsafe {
            ReleaseDC(None, self.0);
        }
    }
}

struct MemoryDc(HDC);

impl MemoryDc {
    fn create(compatible_with: HDC) -> Result<Self, PlatformError> {
        // SAFETY: `compatible_with` is a live screen DC held by ScreenDc for this call.
        let dc = unsafe { CreateCompatibleDC(Some(compatible_with)) };
        if dc.is_invalid() {
            Err(last_win32_error("CreateCompatibleDC"))
        } else {
            Ok(Self(dc))
        }
    }
}

impl Drop for MemoryDc {
    fn drop(&mut self) {
        // SAFETY: This memory DC was created by CreateCompatibleDC and is deleted exactly once.
        unsafe {
            let _ = DeleteDC(self.0);
        }
    }
}

struct Bitmap(HBITMAP);

impl Bitmap {
    fn create(compatible_with: HDC, width: i32, height: i32) -> Result<Self, PlatformError> {
        // SAFETY: The DC is live and the caller validated positive, bounded dimensions.
        let bitmap = unsafe { CreateCompatibleBitmap(compatible_with, width, height) };
        if bitmap.is_invalid() {
            Err(last_win32_error("CreateCompatibleBitmap"))
        } else {
            Ok(Self(bitmap))
        }
    }
}

impl Drop for Bitmap {
    fn drop(&mut self) {
        // SAFETY: This bitmap was created by CreateCompatibleBitmap and is deleted exactly once
        // after SelectedObject has restored the previous object.
        unsafe {
            let _ = DeleteObject(self.0.into());
        }
    }
}

struct SelectedObject {
    dc: HDC,
    previous: HGDIOBJ,
}

impl SelectedObject {
    fn select(dc: HDC, object: HGDIOBJ) -> Result<Self, PlatformError> {
        // SAFETY: Both handles are live and compatible; Drop restores the returned prior object.
        let previous = unsafe { SelectObject(dc, object) };
        if previous.is_invalid() {
            Err(last_win32_error("SelectObject"))
        } else {
            Ok(Self { dc, previous })
        }
    }
}

impl Drop for SelectedObject {
    fn drop(&mut self) {
        // SAFETY: `previous` came from SelectObject on this same live memory DC.
        unsafe {
            SelectObject(self.dc, self.previous);
        }
    }
}

pub(super) fn capture_display_image(
    display: DisplayInfo,
    max_width: Option<u32>,
    include_cursor_marker: bool,
) -> Result<DisplayScreenshot, PlatformError> {
    let bounds = display.bounds;
    capture_display_bounds(display, bounds, max_width, include_cursor_marker)
}

pub(super) fn capture_display_bounds(
    display: DisplayInfo,
    source_bounds: DisplayBounds,
    max_width: Option<u32>,
    include_cursor_marker: bool,
) -> Result<DisplayScreenshot, PlatformError> {
    let target_before = super::target::observe();
    let ((png, image_width, image_height, cursor_marker), display_layout) =
        on_one_layout(Some(&display), || {
            capture_bounds(source_bounds, max_width, include_cursor_marker)
        })?;
    Ok(DisplayScreenshot {
        target_ref: super::target::finish_observation(target_before),
        display,
        source_bounds,
        display_layout,
        png,
        image_width,
        image_height,
        cursor_marker,
    })
}

/// Runs `capture` and returns the display layout it ran on, which an image's points map onto. The
/// layout is read before and after, and a capture during which any display was added, removed or
/// moved is refused rather than recorded against either layout. `display`, when given, is the
/// display the source bounds came from, so it must still be in the layout as it was found.
pub(super) fn on_one_layout<T>(
    display: Option<&DisplayInfo>,
    capture: impl FnOnce() -> Result<T, PlatformError>,
) -> Result<(T, DisplayLayout), PlatformError> {
    let changed = || PlatformError::InvalidArgument {
        argument: "display_id".to_owned(),
        reason:
            "the display layout changed during the capture; call list_displays and capture again"
                .to_owned(),
    };
    let before = enumerate_displays()?;
    if display.is_some_and(|display| {
        !before
            .iter()
            .any(|current| current.id == display.id && current.bounds == display.bounds)
    }) {
        return Err(changed());
    }
    let captured = capture()?;
    let layout = DisplayLayout::from_displays(&before);
    if DisplayLayout::from_displays(&enumerate_displays()?) != layout {
        return Err(changed());
    }
    Ok((captured, layout))
}

pub(super) fn display_region_bounds(
    display: &DisplayInfo,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
) -> Result<DisplayBounds, PlatformError> {
    if width == 0 || height == 0 {
        return Err(PlatformError::InvalidArgument {
            argument: "width/height".to_owned(),
            reason: "region dimensions must be greater than zero".to_owned(),
        });
    }
    let right = x
        .checked_add(width)
        .ok_or_else(|| PlatformError::InvalidArgument {
            argument: "x/width".to_owned(),
            reason: "region coordinate overflow".to_owned(),
        })?;
    let bottom = y
        .checked_add(height)
        .ok_or_else(|| PlatformError::InvalidArgument {
            argument: "y/height".to_owned(),
            reason: "region coordinate overflow".to_owned(),
        })?;
    if right > display.bounds.width || bottom > display.bounds.height {
        return Err(PlatformError::InvalidArgument {
            argument: "region".to_owned(),
            reason: format!(
                "local region ({x}, {y}, {width}, {height}) is outside {}x{} display bounds",
                display.bounds.width, display.bounds.height
            ),
        });
    }
    let (left, top) = display.bounds.to_virtual(x, y)?;
    Ok(DisplayBounds {
        left,
        top,
        width,
        height,
    })
}

pub(super) const fn display_bounds_from_window(bounds: WindowBounds) -> DisplayBounds {
    DisplayBounds {
        left: bounds.left,
        top: bounds.top,
        width: bounds.width,
        height: bounds.height,
    }
}

pub(super) fn validate_max_width(max_width: Option<u32>) -> Result<(), PlatformError> {
    if max_width.is_some_and(|width| width == 0 || width > MAX_CAPTURE_WIDTH) {
        return Err(PlatformError::InvalidArgument {
            argument: "max_width".to_owned(),
            reason: format!("must be between 1 and {MAX_CAPTURE_WIDTH}"),
        });
    }
    Ok(())
}

/// Evidence after an action on `display_id`. The foreground window is read in every mode, also
/// `none`, because it costs a few window queries and no capture.
pub(super) fn observe_display(
    display_id: &str,
    options: &ObservationOptions,
    control: &MutationControl,
) -> Result<ActionObservation, PlatformError> {
    control.check("post_action_observation")?;
    validate_max_width(options.max_width)?;
    let target_process = super::target::approved_process_id(control);
    if options.mode == ObservationMode::None {
        return Ok(ActionObservation {
            foreground_window: foreground_window(target_process),
            screenshot: None,
            settle: None,
        });
    }
    let _timer = timing::start("observe");
    let display = find_display(display_id)?;
    let foreground_window = foreground_window(target_process);
    let screenshot = if options.mode == ObservationMode::Screenshot {
        Some(capture_observation_screenshot(display, options, control)?)
    } else {
        None
    };
    Ok(ActionObservation {
        foreground_window,
        screenshot,
        settle: None,
    })
}

/// Evidence after a keyboard action, on the display of the foreground window, else of the
/// session's target, else on the primary display. The foreground window is read in every mode.
pub(super) fn observe_foreground(
    options: &ObservationOptions,
    control: &MutationControl,
) -> Result<ActionObservation, PlatformError> {
    control.check("post_action_observation")?;
    validate_max_width(options.max_width)?;
    let target_process = super::target::approved_process_id(control);
    if options.mode == ObservationMode::None {
        return Ok(ActionObservation {
            foreground_window: foreground_window(target_process),
            screenshot: None,
            settle: None,
        });
    }
    let _timer = timing::start("observe");
    let hwnd = foreground_window_handle();
    let foreground_window = describe_foreground(hwnd, target_process);
    let display = keyboard_observation_display(
        enumerate_displays()?,
        foreground_window.as_ref(),
        || window_display_id(hwnd),
        || super::target::approved_window_handle(control).and_then(window_display_id),
    )
    .ok_or_else(|| PlatformError::OperationFailed {
        operation: "post_action_observation".to_owned(),
        reason: "Windows reported no foreground window or primary display".to_owned(),
    })?;
    let screenshot = if options.mode == ObservationMode::Screenshot {
        Some(capture_observation_screenshot(display, options, control)?)
    } else {
        None
    };
    Ok(ActionObservation {
        foreground_window,
        screenshot,
        settle: None,
    })
}

/// The display a keyboard action's screenshot shows. A listed foreground window names its
/// display; an unlisted one (a popup menu, a drop-down) is located from its handle by
/// `foreground_display`. Without a foreground window on an active display, the session target's
/// display from `target_display` is used, and the primary display only when neither is known.
fn keyboard_observation_display(
    displays: Vec<DisplayInfo>,
    foreground: Option<&ForegroundWindow>,
    foreground_display: impl FnOnce() -> Option<String>,
    target_display: impl FnOnce() -> Option<String>,
) -> Option<DisplayInfo> {
    let find = |id: &str| {
        displays
            .iter()
            .position(|display| display.id.eq_ignore_ascii_case(id))
    };
    let foreground_index = match foreground {
        Some(ForegroundWindow::Listed(window)) => find(&window.display_id),
        Some(ForegroundWindow::Unlisted(_)) => foreground_display().as_deref().and_then(find),
        None => None,
    };
    let index = foreground_index
        .or_else(|| target_display().as_deref().and_then(find))
        .or_else(|| displays.iter().position(|display| display.is_primary))?;
    displays.into_iter().nth(index)
}

fn capture_observation_screenshot(
    default_display: DisplayInfo,
    options: &ObservationOptions,
    control: &MutationControl,
) -> Result<DisplayScreenshot, PlatformError> {
    control.check("post_action_observation")?;
    let max_width = Some(options.max_width.unwrap_or(MAX_ACTION_IMAGE_WIDTH));
    let captured = if let Some(region) = &options.region
        && options.region_use != controlfreak_core::RegionUse::Settle
    {
        let display = find_display(&region.display_id)?;
        let bounds =
            display_region_bounds(&display, region.x, region.y, region.width, region.height)?;
        capture_display_bounds(display, bounds, max_width, options.include_cursor)
    } else {
        capture_display_image(default_display, max_width, options.include_cursor)
    };
    // A stop during the native read or PNG encoding takes precedence over its result.
    control.check("post_action_observation").and(captured)
}

/// Bitmap dimensions and byte count of a 32-bit capture, refused beyond Win32 and safety limits.
fn capture_geometry(width: u32, height: u32) -> Result<(i32, i32, usize), PlatformError> {
    let signed_width = i32::try_from(width).map_err(|_| PlatformError::OperationFailed {
        operation: "capture_display".to_owned(),
        reason: "display width exceeds the Win32 bitmap limit".to_owned(),
    })?;
    let signed_height = i32::try_from(height).map_err(|_| PlatformError::OperationFailed {
        operation: "capture_display".to_owned(),
        reason: "display height exceeds the Win32 bitmap limit".to_owned(),
    })?;
    let byte_count = usize::try_from(width)
        .ok()
        .and_then(|width| {
            usize::try_from(height)
                .ok()
                .and_then(|height| width.checked_mul(height))
        })
        .and_then(|pixels| pixels.checked_mul(4))
        .filter(|bytes| *bytes <= MAX_CAPTURE_BYTES)
        .ok_or_else(|| PlatformError::OperationFailed {
            operation: "capture_display".to_owned(),
            reason: format!("capture buffer exceeds the {MAX_CAPTURE_BYTES}-byte safety limit"),
        })?;
    Ok((signed_width, signed_height, byte_count))
}

/// Reads a bitmap that is not selected into any DC as top-down 32-bit BGRA into `buffer`.
fn read_bitmap_bgra(
    memory_dc: &MemoryDc,
    bitmap: &Bitmap,
    width: i32,
    height: i32,
    buffer: &mut [u8],
) -> Result<(), PlatformError> {
    let mut bitmap_info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: u32::try_from(size_of::<BITMAPINFOHEADER>()).map_err(|_| {
                PlatformError::OperationFailed {
                    operation: "GetDIBits".to_owned(),
                    reason: "BITMAPINFOHEADER size exceeds the Win32 field width".to_owned(),
                }
            })?,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    debug_assert_eq!(
        buffer.len(),
        usize::try_from(width).unwrap_or(0) * usize::try_from(height).unwrap_or(0) * 4
    );
    // SAFETY: `buffer` has exactly the size of the requested 32-bit image (checked by
    // `capture_geometry` for the callers), BITMAPINFO is initialized for that layout, the bitmap
    // is not selected into a DC, and all GDI handles remain live through the call.
    let copied_lines = unsafe {
        GetDIBits(
            memory_dc.0,
            bitmap.0,
            0,
            u32::try_from(height).unwrap_or(0),
            Some(buffer.as_mut_ptr().cast::<c_void>()),
            &raw mut bitmap_info,
            DIB_RGB_COLORS,
        )
    };
    if copied_lines == height {
        Ok(())
    } else {
        Err(PlatformError::OperationFailed {
            operation: "GetDIBits".to_owned(),
            reason: format!("copied {copied_lines} of {height} scan lines"),
        })
    }
}

/// Reads one screen rectangle repeatedly. The device contexts, the bitmap and the pixel buffer
/// are created once, so each further read is one `BitBlt` and one `GetDIBits` with no allocation.
struct FrameGrabber {
    screen_dc: ScreenDc,
    memory_dc: MemoryDc,
    bitmap: Bitmap,
    bounds: DisplayBounds,
    width: i32,
    height: i32,
    /// The latest read: top-down BGRA, the byte after each pixel's red byte unspecified.
    buffer: Vec<u8>,
}

impl FrameGrabber {
    fn new(bounds: DisplayBounds) -> Result<Self, PlatformError> {
        let (width, height, byte_count) = capture_geometry(bounds.width, bounds.height)?;
        let screen_dc = ScreenDc::acquire()?;
        let memory_dc = MemoryDc::create(screen_dc.0)?;
        let bitmap = Bitmap::create(screen_dc.0, width, height)?;
        Ok(Self {
            screen_dc,
            memory_dc,
            bitmap,
            bounds,
            width,
            height,
            buffer: vec![0_u8; byte_count],
        })
    }

    /// Replaces `self.buffer` with the rectangle's current pixels.
    fn grab(&mut self) -> Result<(), PlatformError> {
        {
            // GetDIBits needs the bitmap unselected, so it is selected only around the copy.
            let _selection = SelectedObject::select(self.memory_dc.0, self.bitmap.0.into())?;
            // SAFETY: Both DCs and the selected bitmap are live, coordinates and dimensions were
            // validated when the grabber was created, and BitBlt retains no Rust references.
            unsafe {
                BitBlt(
                    self.memory_dc.0,
                    0,
                    0,
                    self.width,
                    self.height,
                    Some(self.screen_dc.0),
                    self.bounds.left,
                    self.bounds.top,
                    SRCCOPY | CAPTUREBLT,
                )
            }
            .map_err(|error| win32_error("BitBlt", &error))?;
        }
        read_bitmap_bgra(
            &self.memory_dc,
            &self.bitmap,
            self.width,
            self.height,
            &mut self.buffer,
        )
    }
}

/// Converts a BGRA frame to opaque RGBA in place.
fn bgra_to_rgba(frame: &mut [u8]) {
    for pixel in frame.chunks_exact_mut(4) {
        pixel.swap(0, 2);
        pixel[3] = u8::MAX;
    }
}

fn capture_rgba(bounds: DisplayBounds) -> Result<Vec<u8>, PlatformError> {
    let mut grabber = FrameGrabber::new(bounds)?;
    grabber.grab()?;
    let mut frame = std::mem::take(&mut grabber.buffer);
    bgra_to_rgba(&mut frame);
    Ok(frame)
}

/// How a window screenshot was produced; reported to clients as `capture_method`.
const CAPTURE_METHOD_PRINT_WINDOW: &str = "windows_print_window";
const CAPTURE_METHOD_SCREEN: &str = "windows_gdi";

/// `PW_RENDERFULLCONTENT`: ask the window (and DWM) to render all of its content, including
/// layered and hardware-accelerated child content, even when it is covered by other windows.
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

/// Copies the part of a window-sized BGRA frame that starts at (`left`, `top`) and is
/// `width` x `height` as opaque RGBA. `None` if that part is not inside the frame.
fn crop_bgra_to_rgba(
    frame: &[u8],
    frame_width: u32,
    frame_height: u32,
    left: i64,
    top: i64,
    width: u32,
    height: u32,
) -> Option<Vec<u8>> {
    let right = left.checked_add(i64::from(width))?;
    let bottom = top.checked_add(i64::from(height))?;
    if left < 0
        || top < 0
        || right > i64::from(frame_width)
        || bottom > i64::from(frame_height)
        || frame.len()
            != usize::try_from(u64::from(frame_width) * u64::from(frame_height) * 4).ok()?
    {
        return None;
    }
    let stride = usize::try_from(frame_width).ok()? * 4;
    let row_bytes = usize::try_from(width).ok()? * 4;
    let mut rgba = Vec::with_capacity(row_bytes * usize::try_from(height).ok()?);
    for row in 0..usize::try_from(height).ok()? {
        let start = (usize::try_from(top).ok()? + row) * stride + usize::try_from(left).ok()? * 4;
        rgba.extend_from_slice(&frame[start..start + row_bytes]);
    }
    bgra_to_rgba(&mut rgba);
    Some(rgba)
}

/// A window that failed to render itself comes back fully black; real windows are not.
fn is_blank_frame(rgba: &[u8]) -> bool {
    rgba.chunks_exact(4)
        .all(|pixel| pixel[0] == 0 && pixel[1] == 0 && pixel[2] == 0)
}

/// Renders the window itself into a bitmap, so what covers it on screen is irrelevant, and
/// returns the part inside `visible` (the frame bounds that coordinates are reported in) as
/// RGBA. `None` when the window cannot render itself, returns nothing, or its pixels do not line
/// up with `visible`; the caller then copies the screen instead.
fn print_window_rgba(hwnd: HWND, visible: DisplayBounds) -> Option<Vec<u8>> {
    let mut rect = RECT::default();
    // SAFETY: rect is writable for the synchronous call, which retains no references.
    unsafe { GetWindowRect(hwnd, &raw mut rect) }.ok()?;
    let full_width = u32::try_from(rect.right.checked_sub(rect.left)?).ok()?;
    let full_height = u32::try_from(rect.bottom.checked_sub(rect.top)?).ok()?;
    if full_width == 0 || full_height == 0 {
        return None;
    }
    let (width, height, byte_count) = capture_geometry(full_width, full_height).ok()?;
    let screen_dc = ScreenDc::acquire().ok()?;
    let memory_dc = MemoryDc::create(screen_dc.0).ok()?;
    let bitmap = Bitmap::create(screen_dc.0, width, height).ok()?;
    {
        let _selection = SelectedObject::select(memory_dc.0, bitmap.0.into()).ok()?;
        // SAFETY: hwnd is a window handle checked by the caller, the memory DC has the bitmap
        // selected, and PrintWindow retains no references after returning.
        if !unsafe { PrintWindow(hwnd, memory_dc.0, PW_RENDERFULLCONTENT) }.as_bool() {
            return None;
        }
    }
    let mut frame = vec![0_u8; byte_count];
    read_bitmap_bgra(&memory_dc, &bitmap, width, height, &mut frame).ok()?;
    let rgba = crop_bgra_to_rgba(
        &frame,
        full_width,
        full_height,
        i64::from(visible.left) - i64::from(rect.left),
        i64::from(visible.top) - i64::from(rect.top),
        visible.width,
        visible.height,
    )?;
    (!is_blank_frame(&rgba)).then_some(rgba)
}

/// How long a window may take to render itself. `PrintWindow` waits for the target application
/// to handle `WM_PRINT`, and an application that stops pumping messages would hold the call
/// forever. A window that is flagged as hung is not asked at all; for any other, the render runs
/// on its own thread and the caller waits at most this long before copying the screen instead.
const PRINT_WINDOW_DEADLINE: Duration = Duration::from_secs(2);

/// How often a capture that is waiting for the render slot looks again.
const RENDER_SLOT_POLL: Duration = Duration::from_millis(5);

/// The single render slot. At most one render thread exists at a time: another window capture
/// waits for the slot, within the same deadline as its own render, while that render is still
/// in flight, and copies the screen at once if the render was already abandoned. A window that
/// never answers therefore costs one parked thread and its GDI objects rather than one per call,
/// two captures in parallel both get their window's own rendering, and a hung window does not
/// make every later capture wait out the deadline.
struct RenderSlot {
    state: std::sync::Mutex<SlotState>,
}

#[derive(Clone, Copy)]
struct SlotState {
    busy: bool,
    /// The waiter gave up on the render in the slot; it is parked until the application answers.
    abandoned: bool,
    /// Identifies the render that holds the slot, so a late timeout or finish never touches a
    /// later render.
    generation: u64,
}

impl RenderSlot {
    const fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(SlotState {
                busy: false,
                abandoned: false,
                generation: 0,
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, SlotState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Takes the slot. `Ok(None)` means wait and try again, `Err(())` means the render in the
    /// slot was abandoned and will not finish soon.
    fn try_take(&self) -> Result<Option<u64>, ()> {
        let mut state = self.state();
        if !state.busy {
            state.busy = true;
            state.abandoned = false;
            state.generation += 1;
            return Ok(Some(state.generation));
        }
        if state.abandoned { Err(()) } else { Ok(None) }
    }

    fn abandon(&self, generation: u64) {
        let mut state = self.state();
        if state.busy && state.generation == generation {
            state.abandoned = true;
        }
    }

    fn release(&self, generation: u64) {
        let mut state = self.state();
        if state.busy && state.generation == generation {
            state.busy = false;
            state.abandoned = false;
        }
    }

    #[cfg(test)]
    fn is_busy(&self) -> bool {
        self.state().busy
    }
}

static RENDER_SLOT: RenderSlot = RenderSlot::new();

/// Frees the render slot when dropped, on success, failure or unwinding.
struct HeldRender(&'static RenderSlot, u64);

impl Drop for HeldRender {
    fn drop(&mut self) {
        self.0.release(self.1);
    }
}

/// Runs `render` on a worker thread and waits at most `deadline` for its answer. `None` means
/// the render failed, the slot and the render together took too long, or an earlier render was
/// already abandoned and still has not returned. The worker owns everything it creates and
/// frees the slot only when it really finishes, so an abandoned render cleans up after itself
/// whenever the application finally answers.
fn render_within<T: Send + 'static>(
    deadline: Duration,
    slot: &'static RenderSlot,
    render: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let started = Instant::now();
    let generation = loop {
        match slot.try_take() {
            Ok(Some(generation)) => break generation,
            Ok(None) if started.elapsed() < deadline => std::thread::sleep(RENDER_SLOT_POLL),
            Ok(None) | Err(()) => return None,
        }
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("controlfreak-print-window".to_owned())
        .spawn(move || {
            // Frees the slot even if `render` panics, so one failed render never turns every
            // later window capture into a screen copy.
            let held = HeldRender(slot, generation);
            let rendered = render();
            drop(held);
            // The receiver is gone after a timeout; the result is then dropped here.
            let _ = sender.send(rendered);
        });
    if spawned.is_err() {
        slot.release(generation);
        return None;
    }
    let answer = receiver.recv_timeout(deadline.saturating_sub(started.elapsed()));
    if answer.is_err() {
        slot.abandon(generation);
    }
    answer.ok().flatten()
}

/// `print_window_rgba` with the bounds described on [`PRINT_WINDOW_DEADLINE`].
fn print_window_bounded(hwnd: HWND, visible: DisplayBounds) -> Option<Vec<u8>> {
    print_window_within(hwnd, visible, PRINT_WINDOW_DEADLINE)
}

/// `print_window_rgba` for a window that is not flagged as hung, waiting at most `deadline`.
fn print_window_within(hwnd: HWND, visible: DisplayBounds, deadline: Duration) -> Option<Vec<u8>> {
    // SAFETY: IsHungAppWindow only reads the window's responsiveness state for a handle value.
    if deadline.is_zero() || unsafe { IsHungAppWindow(hwnd) }.as_bool() {
        return None;
    }
    // A raw handle value crosses the thread boundary; the worker re-validates it through the
    // window APIs, which fail for a handle that no longer exists.
    let raw = hwnd.0 as isize;
    render_within(deadline, &RENDER_SLOT, move || {
        print_window_rgba(HWND(raw as *mut c_void), visible)
    })
}

/// Picks the pixels for a window screenshot: the window's own rendering if there is one, else a
/// copy of its screen rectangle.
fn window_pixels(
    printed: Option<Vec<u8>>,
    copy_screen: impl FnOnce() -> Result<Vec<u8>, PlatformError>,
) -> Result<(Vec<u8>, &'static str), PlatformError> {
    match printed {
        Some(rgba) => Ok((rgba, CAPTURE_METHOD_PRINT_WINDOW)),
        None => copy_screen().map(|rgba| (rgba, CAPTURE_METHOD_SCREEN)),
    }
}

/// A window screenshot ready to return.
pub(super) struct WindowCapture {
    pub(super) png: Vec<u8>,
    pub(super) image_width: u32,
    pub(super) image_height: u32,
    pub(super) cursor_marker: bool,
    pub(super) capture_method: &'static str,
}

/// Captures `hwnd` by rendering the window, so an occluded window shows its own content rather
/// than whatever covers it, and falls back to a screen copy of `bounds` if it cannot. Either way
/// the image covers exactly `bounds`, so mapping image points to screen points is unchanged.
pub(super) fn capture_window_bounds(
    hwnd: HWND,
    bounds: DisplayBounds,
    max_width: Option<u32>,
    include_cursor_marker: bool,
) -> Result<WindowCapture, PlatformError> {
    let printed = timing::time("capture_print_window", || {
        print_window_bounded(hwnd, bounds)
    });
    let (rgba, capture_method) = window_pixels(printed, || {
        timing::time("capture_gdi", || capture_rgba(bounds))
    })?;
    let (png, image_width, image_height, cursor_marker) =
        finish_image(rgba, bounds, max_width, include_cursor_marker)?;
    Ok(WindowCapture {
        png,
        image_width,
        image_height,
        cursor_marker,
        capture_method,
    })
}

/// The part of `bounds` on `display`, or `None` when none of it is.
pub(super) fn clip_to_display(
    bounds: DisplayBounds,
    display: DisplayBounds,
) -> Option<DisplayBounds> {
    let edges = |bounds: DisplayBounds| {
        let (left, top) = (i64::from(bounds.left), i64::from(bounds.top));
        (
            left,
            top,
            left + i64::from(bounds.width),
            top + i64::from(bounds.height),
        )
    };
    let (left, top, right, bottom) = edges(bounds);
    let (display_left, display_top, display_right, display_bottom) = edges(display);
    let (left, top) = (left.max(display_left), top.max(display_top));
    let (right, bottom) = (right.min(display_right), bottom.min(display_bottom));
    (left < right && top < bottom).then(|| DisplayBounds {
        left: i32::try_from(left).unwrap_or(i32::MAX),
        top: i32::try_from(top).unwrap_or(i32::MAX),
        width: u32::try_from(right - left).unwrap_or(u32::MAX),
        height: u32::try_from(bottom - top).unwrap_or(u32::MAX),
    })
}

/// The smallest rectangle that contains `window` and every one of `parts`.
pub(super) fn union_bounds(window: DisplayBounds, parts: &[DisplayBounds]) -> DisplayBounds {
    let edges = |bounds: &DisplayBounds| {
        let (left, top) = (i64::from(bounds.left), i64::from(bounds.top));
        (
            left,
            top,
            left + i64::from(bounds.width),
            top + i64::from(bounds.height),
        )
    };
    let (left, top, right, bottom) = parts.iter().map(edges).fold(
        edges(&window),
        |(left, top, right, bottom), (part_left, part_top, part_right, part_bottom)| {
            (
                left.min(part_left),
                top.min(part_top),
                right.max(part_right),
                bottom.max(part_bottom),
            )
        },
    );
    DisplayBounds {
        left: i32::try_from(left).unwrap_or(i32::MIN),
        top: i32::try_from(top).unwrap_or(i32::MIN),
        width: u32::try_from(right - left).unwrap_or(u32::MAX),
        height: u32::try_from(bottom - top).unwrap_or(u32::MAX),
    }
}

/// Byte offset of the RGBA row start of `part` inside `area`, its row length and row count, or
/// `None` when `part` is not inside `area`.
fn part_layout(area: DisplayBounds, part: DisplayBounds) -> Option<(usize, usize, usize, usize)> {
    let x = i64::from(part.left) - i64::from(area.left);
    let y = i64::from(part.top) - i64::from(area.top);
    if x < 0
        || y < 0
        || x + i64::from(part.width) > i64::from(area.width)
        || y + i64::from(part.height) > i64::from(area.height)
    {
        return None;
    }
    let stride = usize::try_from(area.width).ok()? * 4;
    let start = usize::try_from(y).ok()? * stride + usize::try_from(x).ok()? * 4;
    let row = usize::try_from(part.width).ok()? * 4;
    Some((start, stride, row, usize::try_from(part.height).ok()?))
}

/// Writes the RGBA pixels of `part` over the same place in an RGBA frame of `area`. Nothing is
/// written, and `false` returned, when `part` is not inside `area` or the sizes do not match.
fn paste_rgba(frame: &mut [u8], area: DisplayBounds, pixels: &[u8], part: DisplayBounds) -> bool {
    let Some((start, stride, row, rows)) = part_layout(area, part) else {
        return false;
    };
    if pixels.len() != row * rows
        || frame.len() != stride * usize::try_from(area.height).unwrap_or(0)
    {
        return false;
    }
    for (index, line) in pixels.chunks_exact(row).enumerate() {
        let offset = start + index * stride;
        frame[offset..offset + row].copy_from_slice(line);
    }
    true
}

/// The RGBA pixels of `part` cut from an RGBA frame of `area`.
fn cut_rgba(frame: &[u8], area: DisplayBounds, part: DisplayBounds) -> Option<Vec<u8>> {
    let (start, stride, row, rows) = part_layout(area, part)?;
    if frame.len() != stride * usize::try_from(area.height).ok()? {
        return None;
    }
    let mut pixels = Vec::with_capacity(row * rows);
    for index in 0..rows {
        let offset = start + index * stride;
        pixels.extend_from_slice(&frame[offset..offset + row]);
    }
    Some(pixels)
}

/// Builds the image of a window with its popups from a screen copy of `area`: the window's own
/// rendering over its rectangle, then each popup's own rendering over its part, bottom first.
/// A window or popup that did not render keeps the screen pixels of its rectangle, and its
/// capture method says `windows_gdi`. Parts of `area` outside them are the screen copy. Popups
/// are rendered and pasted one at a time, so only one popup render is held at once.
fn compose_with_popups(
    screen: &[u8],
    area: DisplayBounds,
    window: (Option<Vec<u8>>, DisplayBounds),
    popups: impl IntoIterator<Item = (Option<Vec<u8>>, DisplayBounds)>,
) -> (Vec<u8>, &'static str, Vec<&'static str>) {
    let mut frame = screen.to_vec();
    let paste = |frame: &mut Vec<u8>, rendered: Option<Vec<u8>>, part: DisplayBounds| {
        match rendered {
            Some(pixels) if paste_rgba(frame, area, &pixels, part) => CAPTURE_METHOD_PRINT_WINDOW,
            // The window may have been drawn over this part; put the screen back.
            _ => {
                if let Some(pixels) = cut_rgba(screen, area, part) {
                    paste_rgba(frame, area, &pixels, part);
                }
                CAPTURE_METHOD_SCREEN
            }
        }
    };
    let window_method = paste(&mut frame, window.0, window.1);
    let popup_methods = popups
        .into_iter()
        .map(|(rendered, part)| paste(&mut frame, rendered, part))
        .collect();
    (frame, window_method, popup_methods)
}

/// Captures `hwnd` with its popups over `area`, the union of `window` and the popups' parts
/// on the window's display. Every window renders itself as `capture_window_bounds` does, within
/// one shared render deadline; see [`compose_with_popups`] for the rest of the image. Returns
/// the capture method of each popup in the order given.
pub(super) fn capture_window_with_popups(
    hwnd: HWND,
    window: DisplayBounds,
    popups: &[(HWND, DisplayBounds)],
    area: DisplayBounds,
    max_width: Option<u32>,
    include_cursor_marker: bool,
) -> Result<(WindowCapture, Vec<&'static str>), PlatformError> {
    let screen = timing::time("capture_gdi", || capture_rgba(area))?;
    let started = Instant::now();
    let remaining = || PRINT_WINDOW_DEADLINE.saturating_sub(started.elapsed());
    let printed = timing::time("capture_print_window", || {
        print_window_within(hwnd, window, remaining())
    });
    // Lazy, so each popup is rendered just before it is pasted and freed right after.
    let rendered = popups.iter().map(|&(popup, part)| {
        let pixels = timing::time("capture_print_popup", || {
            print_window_within(popup, part, remaining())
        });
        (pixels, part)
    });
    let (rgba, capture_method, popup_methods) =
        compose_with_popups(&screen, area, (printed, window), rendered);
    let (png, image_width, image_height, cursor_marker) =
        finish_image(rgba, area, max_width, include_cursor_marker)?;
    Ok((
        WindowCapture {
            png,
            image_width,
            image_height,
            cursor_marker,
            capture_method,
        },
        popup_methods,
    ))
}

fn capture_bounds(
    bounds: DisplayBounds,
    max_width: Option<u32>,
    include_cursor_marker: bool,
) -> Result<(Vec<u8>, u32, u32, bool), PlatformError> {
    let rgba = timing::time("capture_gdi", || capture_rgba(bounds))?;
    finish_image(rgba, bounds, max_width, include_cursor_marker)
}

/// Resizes, marks the cursor on and PNG-encodes a captured frame of `bounds`.
fn finish_image(
    bgra: Vec<u8>,
    bounds: DisplayBounds,
    max_width: Option<u32>,
    include_cursor_marker: bool,
) -> Result<(Vec<u8>, u32, u32, bool), PlatformError> {
    let (image_width, image_height) = scaled_dimensions(bounds.width, bounds.height, max_width);
    let mut rgba = if image_width == bounds.width && image_height == bounds.height {
        bgra
    } else {
        timing::time("resize", || {
            resize_rgba_area(
                &bgra,
                bounds.width,
                bounds.height,
                image_width,
                image_height,
            )
        })
    };
    let cursor_marker = include_cursor_marker
        && cursor_position_in_bounds(bounds).is_some_and(|(local_x, local_y)| {
            draw_cursor_marker(
                &mut rgba,
                image_width,
                image_height,
                u32::try_from(
                    u64::from(local_x) * u64::from(image_width) / u64::from(bounds.width),
                )
                .unwrap_or(0),
                u32::try_from(
                    u64::from(local_y) * u64::from(image_height) / u64::from(bounds.height),
                )
                .unwrap_or(0),
            );
            true
        });

    let png = timing::time("encode_png", || {
        encode_png(image_width, image_height, &rgba)
    })?;
    Ok((png, image_width, image_height, cursor_marker))
}

/// Changed pixels needed before a repaint counts as the application's response. A blinking
/// caret changes fewer pixels than this; one typed glyph or a pressed button changes more.
const SETTLE_MIN_CHANGED_PIXELS: usize = 48;
/// Largest window area watched for settling; bigger windows fall back to the fixed wait because
/// each read of them costs about as much as the wait itself.
const SETTLE_MAX_PIXELS: u64 = 2_560 * 1_600;

/// Region watches never extend the approved window or the full-window pixel budget.
pub(super) fn check_watch_bounds(
    window: Option<DisplayBounds>,
    region: DisplayBounds,
) -> Result<(), PlatformError> {
    if window.and_then(|area| part_layout(area, region)).is_none()
        || u64::from(region.width) * u64::from(region.height) > SETTLE_MAX_PIXELS
    {
        return Err(PlatformError::InvalidArgument {
            argument: "observation.region".into(),
            reason: format!("watch inside the approved window, at most {SETTLE_MAX_PIXELS} pixels"),
        });
    }
    Ok(())
}

/// Watches the approved window across an input action, so the action's evidence is read once the
/// window has visibly responded and stopped changing, instead of after a fixed pause.
pub(super) struct SettleWatch {
    /// Reads the window with reused GDI objects and one pixel buffer.
    grabber: FrameGrabber,
    /// The window before input, as BGRA.
    before: Vec<u8>,
}

impl SettleWatch {
    /// Reads the window before input. Returns `None` when it is unknown, too large, or unreadable,
    /// in which case the caller keeps the fixed wait.
    pub(super) fn begin(bounds: Option<DisplayBounds>) -> Option<Self> {
        let bounds = bounds?;
        if bounds.width == 0
            || bounds.height == 0
            || u64::from(bounds.width) * u64::from(bounds.height) > SETTLE_MAX_PIXELS
        {
            return None;
        }
        let mut grabber = FrameGrabber::new(bounds).ok()?;
        timing::time("settle_capture", || grabber.grab()).ok()?;
        // Move the baseline into the comparison slot. The next grab overwrites every byte.
        let bytes = grabber.buffer.len();
        let before = std::mem::replace(&mut grabber.buffer, vec![0; bytes]);
        Some(Self { grabber, before })
    }

    /// Waits until the window changed and then stayed identical, or until the policy's limits,
    /// pausing through `control` so a stop ends the wait promptly. Frames are compared as the
    /// BGRA the screen read produces, with no conversion or allocation per read. A failed read
    /// ends watching: the wait runs on to the response limit and reports the window unwatched.
    pub(super) fn wait(
        mut self,
        operation: &str,
        policy: SettlePolicy,
        control: &MutationControl,
    ) -> Result<SettleOutcome, PlatformError> {
        let started = Instant::now();
        let mut settler = Settler::new(policy);
        // The latest frame that differed from its predecessor. Swapping it with the grabber's
        // buffer keeps both buffers at full size without copying.
        // Before the first response the reference frame is the baseline. After it, the
        // previous baseline is scratch space for the next grab, so two buffers suffice.
        let mut held = self.before;
        let threshold = SETTLE_MIN_CHANGED_PIXELS.min(held.len() / 4);
        loop {
            control.wait(operation, policy.poll_interval(started.elapsed()))?;
            let elapsed = started.elapsed();
            if timing::time("settle_capture", || self.grabber.grab()).is_err() {
                control.wait(operation, policy.response.saturating_sub(elapsed))?;
                return Ok(SettleOutcome::NotWatched);
            }
            let frame = &self.grabber.buffer;
            let changed = if settler.responded() {
                changed_pixels(&held, frame, 1) > 0
            } else {
                changed_pixels(&held, frame, threshold) >= threshold
            };
            if changed {
                std::mem::swap(&mut held, &mut self.grabber.buffer);
            }
            if let Some(outcome) = settler.read(elapsed, changed) {
                return Ok(outcome);
            }
        }
    }
}

/// Counts pixels whose three colour bytes differ between two equally sized 4-byte-per-pixel
/// frames, stopping at `limit`. The fourth byte is ignored: a screen read leaves it unspecified,
/// so BGRA frames and RGBA frames with a constant alpha both compare correctly.
fn changed_pixels(left: &[u8], right: &[u8], limit: usize) -> usize {
    if left.len() != right.len() {
        return limit;
    }
    // Unchanged grabs are common while waiting. Let the optimized byte comparison accept
    // exact equality, but still ignore alpha when the raw buffers differ.
    if left == right {
        return 0;
    }
    left.chunks_exact(4)
        .zip(right.chunks_exact(4))
        .filter(|(left, right)| left[..3] != right[..3])
        .take(limit)
        .count()
}

/// Reads a screen region and fingerprints its pixels, reusing the GDI objects and pixel buffer
/// for every read. `wait_for_text` compares this with the fingerprint of the exact frame that
/// recognition read (`recognize_text_fingerprinted`), so a result is reused only for pixels it was
/// really computed from.
pub(super) struct RegionChange {
    grabber: FrameGrabber,
}

impl RegionChange {
    pub(super) fn new(bounds: DisplayBounds) -> Result<Self, PlatformError> {
        Ok(Self {
            grabber: FrameGrabber::new(bounds)?,
        })
    }

    pub(super) fn fingerprint(&mut self) -> Result<u64, PlatformError> {
        self.grabber.grab()?;
        Ok(pixel_fingerprint(&self.grabber.buffer, false))
    }
}

/// Hashes the three colour bytes of every pixel and ignores the fourth, which a screen read
/// leaves unspecified. `red_first` selects RGBA input; otherwise the frame is BGRA, so both
/// layouts of the same pixels give the same value.
fn pixel_fingerprint(frame: &[u8], red_first: bool) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for pixel in frame.chunks_exact(4) {
        let (blue, red) = if red_first {
            (pixel[2], pixel[0])
        } else {
            (pixel[0], pixel[2])
        };
        let colour = u64::from(blue) | u64::from(pixel[1]) << 8 | u64::from(red) << 16;
        hash = (hash ^ colour).wrapping_mul(PRIME);
    }
    hash ^ (frame.len() as u64)
}

/// Reads one screen region repeatedly as visual-change comparison frames. The grabber is created
/// once, so after the first read a poll is one screen copy and one downscale into the caller's
/// comparison buffer, with no full-resolution allocation or RGBA copy. Baselines and wait polls
/// both read through `read`, so their frames stay comparable.
pub(super) struct ComparisonCapture {
    grabber: FrameGrabber,
}

impl ComparisonCapture {
    pub(super) fn new(bounds: DisplayBounds) -> Result<Self, PlatformError> {
        Ok(Self {
            grabber: FrameGrabber::new(bounds)?,
        })
    }

    const fn bounds(&self) -> DisplayBounds {
        self.grabber.bounds
    }

    /// Replaces `frame` with the region's current comparison frame, reusing its allocation.
    pub(super) fn read(&mut self, frame: &mut Vec<u8>) -> Result<(), PlatformError> {
        if timing::time("capture_gdi", || self.grabber.grab()).is_err() {
            // A held screen DC or bitmap can stop working where a fresh one would read, for
            // example after a display change. Rebuild once; a second failure is reported.
            self.grabber = FrameGrabber::new(self.grabber.bounds)?;
            timing::time("capture_gdi", || self.grabber.grab())?;
        }
        let bounds = self.grabber.bounds;
        downscale_comparison_frame(&self.grabber.buffer, bounds.width, bounds.height, frame);
        Ok(())
    }
}

impl ComparisonFrames for ComparisonCapture {
    fn frame_len(&self) -> usize {
        let bounds = self.grabber.bounds;
        let (_, width, height) = comparison_frame_size(bounds.width, bounds.height);
        width * height * 4
    }

    fn read(&mut self, frame: &mut Vec<u8>) -> Result<(), PlatformError> {
        Self::read(self, frame)
    }
}

pub(super) fn capture_comparison_frame(bounds: DisplayBounds) -> Result<Vec<u8>, PlatformError> {
    let mut frame = Vec::new();
    ComparisonCapture::new(bounds)?.read(&mut frame)?;
    Ok(frame)
}

/// The downscale factor, width and height of the comparison frame of a `width` x `height` region.
fn comparison_frame_size(width: u32, height: u32) -> (usize, usize, usize) {
    let factor = width.div_ceil(VISUAL_COMPARE_WIDTH).max(1) as usize;
    (
        factor,
        (width as usize).div_ceil(factor),
        (height as usize).div_ceil(factor),
    )
}

/// Box-averages a top-down BGRA frame into the opaque RGBA comparison frame, at most
/// `VISUAL_COMPARE_WIDTH` pixels wide, replacing `target` and reusing its allocation. Each output
/// pixel is the truncated integer mean of the `factor` x `factor` block under it (clipped at the
/// right and bottom edges). The fourth source byte is ignored, as a screen read leaves it
/// unspecified. These are the bytes that `fnv1a64-rgba320` fingerprints: keep them unchanged.
fn downscale_comparison_frame(source: &[u8], width: u32, height: u32, target: &mut Vec<u8>) {
    let (factor, target_width, target_height) = comparison_frame_size(width, height);
    let (width, height) = (width as usize, height as usize);
    let stride = width * 4;
    target.clear();
    target.resize(target_width * target_height * 4, 0);
    if stride == 0 || source.len() != stride * height {
        return;
    }
    for (target_row, band) in target
        .chunks_exact_mut(target_width * 4)
        .zip(source.chunks(stride * factor))
    {
        let rows = band.len() / stride;
        for (column, pixel) in target_row.chunks_exact_mut(4).enumerate() {
            let left = column * factor * 4;
            let right = (left + factor * 4).min(stride);
            let mut totals = [0_u64; 3];
            for row in band.chunks_exact(stride) {
                for source_pixel in row[left..right].chunks_exact(4) {
                    totals[0] += u64::from(source_pixel[0]);
                    totals[1] += u64::from(source_pixel[1]);
                    totals[2] += u64::from(source_pixel[2]);
                }
            }
            let count = (rows * (right - left) / 4) as u64;
            let mean = |total: u64| u8::try_from(total / count).unwrap_or(u8::MAX);
            pixel.copy_from_slice(&[mean(totals[2]), mean(totals[1]), mean(totals[0]), u8::MAX]);
        }
    }
}

pub(super) fn frame_fingerprint(frame: &[u8]) -> String {
    let hash = frame.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    });
    format!("fnv1a64-rgba320:{hash:016x}")
}

pub(super) fn baseline_process_nonce() -> u128 {
    static NONCE: OnceLock<u128> = OnceLock::new();
    *NONCE.get_or_init(|| {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        timestamp ^ u128::from(std::process::id())
    })
}

/// Polls `capture` until its region changed from `baseline` and then held still (see
/// `poll_for_change`), then returns a screenshot of the region. The capture is reused for every
/// poll, so after the first one a poll allocates nothing.
pub(super) fn wait_for_change(
    display: DisplayInfo,
    mut capture: ComparisonCapture,
    baseline: &[u8],
    timeout_ms: u32,
    stable_ms: u32,
    difference_threshold: f64,
    control: &controlfreak_core::MutationControl,
) -> Result<VisualChangeResult, PlatformError> {
    let bounds = capture.bounds();
    let started = Instant::now();
    let outcome = poll_for_change(
        &mut capture,
        baseline,
        timeout_ms,
        stable_ms,
        difference_threshold,
        control,
        &SystemPollClock,
    )?;
    // Free the screen DC, bitmap and full-size buffer before the final screenshot allocates its own.
    drop(capture);
    control.check("wait_for_change")?;
    let screenshot = capture_display_bounds(display, bounds, Some(MAX_ACTION_IMAGE_WIDTH), true)?;
    Ok(VisualChangeResult {
        changed_once: outcome.changed_once,
        currently_changed: outcome.currently_changed,
        settled: outcome.settled,
        difference: outcome.difference,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        screenshot,
    })
}

/// Recognizes text and also returns the fingerprint of the exact frame that was recognized.
pub(super) fn recognize_text_fingerprinted(
    request: &OcrRegionRequest,
    control: &controlfreak_core::MutationControl,
) -> Result<(OcrResult, u64), PlatformError> {
    recognize_text_with_engine(request, control, timed_ocr_engine)
}

/// Like `recognize_text_fingerprinted`, but takes the engine for the requested language from
/// `engine`, so the OCR helper can reuse engines between requests.
pub(super) fn recognize_text_with_engine(
    request: &OcrRegionRequest,
    control: &controlfreak_core::MutationControl,
    engine: impl FnOnce(Option<&str>) -> Result<OcrEngine, PlatformError>,
) -> Result<(OcrResult, u64), PlatformError> {
    control.check("windows_ocr")?;
    let _timer = timing::start("ocr_recognize");
    ensure_dpi_awareness()?;
    let _apartment = initialize_com()?;
    let display = find_display(&request.display_id)?;
    let source_bounds = display_region_bounds(
        &display,
        request.x,
        request.y,
        request.width,
        request.height,
    )?;
    let max_dimension = OcrEngine::MaxImageDimension().map_err(ocr_error)?;
    if request.width > max_dimension || request.height > max_dimension {
        return Err(PlatformError::InvalidArgument {
            argument: "region".to_owned(),
            reason: format!(
                "Windows OCR supports at most {max_dimension} pixels per dimension; use a smaller region"
            ),
        });
    }
    let rgba = timing::time("capture_gdi", || capture_rgba(source_bounds))?;
    let fingerprint = pixel_fingerprint(&rgba, true);
    let bitmap = ocr_bitmap(&rgba, request.width, request.height)?;
    let engine = engine(request.language.as_deref())?;
    let language = engine
        .RecognizerLanguage()
        .and_then(|language| language.LanguageTag())
        .map(|tag| tag.to_string_lossy())
        .map_err(ocr_error)?;
    let recognized = recognize_bitmap(&engine, &bitmap, control)?;
    let recognized_lines = recognized.Lines().map_err(ocr_error)?;
    let mut lines = Vec::with_capacity(recognized_lines.Size().map_err(ocr_error)? as usize);
    for index in 0..recognized_lines.Size().map_err(ocr_error)? {
        let line = recognized_lines.GetAt(index).map_err(ocr_error)?;
        let recognized_words = line.Words().map_err(ocr_error)?;
        let mut words = Vec::with_capacity(recognized_words.Size().map_err(ocr_error)? as usize);
        for word_index in 0..recognized_words.Size().map_err(ocr_error)? {
            let word = recognized_words.GetAt(word_index).map_err(ocr_error)?;
            let bounds = word.BoundingRect().map_err(ocr_error)?;
            let (x, y, width, height) = ocr_rect(bounds, request.x, request.y);
            words.push(OcrWord {
                text: word.Text().map_err(ocr_error)?.to_string_lossy(),
                x,
                y,
                width,
                height,
            });
        }
        let (x, y, width, height) = word_union(&words).unwrap_or((request.x, request.y, 0, 0));
        lines.push(OcrLine {
            text: line.Text().map_err(ocr_error)?.to_string_lossy(),
            x,
            y,
            width,
            height,
            words,
        });
    }
    Ok((
        OcrResult {
            target_ref: None,
            display,
            source_bounds,
            language,
            text: recognized.Text().map_err(ocr_error)?.to_string_lossy(),
            lines,
        },
        fingerprint,
    ))
}

/// Copies RGBA pixels into the bitmap type Windows OCR reads.
pub(super) fn ocr_bitmap(
    rgba: &[u8],
    width: u32,
    height: u32,
) -> Result<SoftwareBitmap, PlatformError> {
    let writer = DataWriter::new().map_err(ocr_error)?;
    writer.WriteBytes(rgba).map_err(ocr_error)?;
    let buffer = writer.DetachBuffer().map_err(ocr_error)?;
    let width = i32::try_from(width).map_err(|_| PlatformError::InvalidArgument {
        argument: "width".to_owned(),
        reason: "exceeds the Windows OCR bitmap limit".to_owned(),
    })?;
    let height = i32::try_from(height).map_err(|_| PlatformError::InvalidArgument {
        argument: "height".to_owned(),
        reason: "exceeds the Windows OCR bitmap limit".to_owned(),
    })?;
    SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Rgba8, width, height)
        .map_err(ocr_error)
}

/// Runs one recognition, cancelling it promptly when `control` is cancelled.
pub(super) fn recognize_bitmap(
    engine: &OcrEngine,
    bitmap: &SoftwareBitmap,
    control: &controlfreak_core::MutationControl,
) -> Result<windows::Media::Ocr::OcrResult, PlatformError> {
    control.check("windows_ocr")?;
    let operation = engine.RecognizeAsync(bitmap).map_err(ocr_error)?;
    // WinRT AsyncStatus::Started is zero. Request cancellation once, then drain
    // the operation; a provider that ignores cancellation remains visibly draining.
    while operation.Status().map_err(ocr_error)?.0 == 0 {
        if control.is_cancelled() {
            let _ = operation.Cancel();
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let recognized = operation.join().map_err(ocr_error)?;
    control.check("windows_ocr")?;
    Ok(recognized)
}

/// Creates an engine and records the time as the `ocr_engine_create` stage.
pub(super) fn timed_ocr_engine(language: Option<&str>) -> Result<OcrEngine, PlatformError> {
    timing::time("ocr_engine_create", || ocr_engine(language))
}

/// The user-profile language list that `TryCreateFromUserProfileLanguages` chooses from, joined
/// into one key. The default-language engine is valid only while this key is unchanged.
pub(super) fn user_profile_language_key() -> Result<String, PlatformError> {
    let languages = GlobalizationPreferences::Languages().map_err(ocr_error)?;
    let tags = languages
        .into_iter()
        .map(|tag| tag.to_string_lossy())
        .collect::<Vec<_>>();
    Ok(tags.join(","))
}

/// The installed OCR language tags and the tag of the engine OCR uses without `language`, or
/// `None` when no language in the Windows language list has an OCR pack. Reads no pixels.
pub(super) fn ocr_languages() -> Result<(Vec<String>, Option<String>), PlatformError> {
    let available = OcrEngine::AvailableRecognizerLanguages().map_err(ocr_error)?;
    let mut languages = Vec::new();
    for index in 0..available.Size().map_err(ocr_error)? {
        let language = available.GetAt(index).map_err(ocr_error)?;
        languages.push(language.LanguageTag().map_err(ocr_error)?.to_string_lossy());
    }
    let default_language = ocr_engine(None)
        .and_then(|engine| {
            engine
                .RecognizerLanguage()
                .and_then(|language| language.LanguageTag())
                .map_err(ocr_error)
        })
        .ok()
        .map(|tag| tag.to_string_lossy());
    Ok((languages, default_language))
}

fn ocr_engine(language: Option<&str>) -> Result<OcrEngine, PlatformError> {
    let Some(tag) = language else {
        return OcrEngine::TryCreateFromUserProfileLanguages().map_err(ocr_error);
    };
    let language = Language::CreateLanguage(&HSTRING::from(tag)).map_err(ocr_error)?;
    if !OcrEngine::IsLanguageSupported(&language).map_err(ocr_error)? {
        return Err(PlatformError::Unavailable {
            reason: format!("OCR language '{tag}' is not installed"),
        });
    }
    OcrEngine::TryCreateFromLanguage(&language).map_err(ocr_error)
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn ocr_rect(rect: windows::Foundation::Rect, offset_x: u32, offset_y: u32) -> (u32, u32, u32, u32) {
    let x = rect.X.max(0.0).floor() as u32;
    let y = rect.Y.max(0.0).floor() as u32;
    let right = (rect.X + rect.Width).max(rect.X).ceil() as u32;
    let bottom = (rect.Y + rect.Height).max(rect.Y).ceil() as u32;
    (
        offset_x.saturating_add(x),
        offset_y.saturating_add(y),
        right.saturating_sub(x),
        bottom.saturating_sub(y),
    )
}

pub(super) fn word_union(words: &[OcrWord]) -> Option<(u32, u32, u32, u32)> {
    let left = words.iter().map(|word| word.x).min()?;
    let top = words.iter().map(|word| word.y).min()?;
    let right = words
        .iter()
        .map(|word| word.x.saturating_add(word.width))
        .max()?;
    let bottom = words
        .iter()
        .map(|word| word.y.saturating_add(word.height))
        .max()?;
    Some((
        left,
        top,
        right.saturating_sub(left),
        bottom.saturating_sub(top),
    ))
}

fn ocr_error(error: impl std::fmt::Display) -> PlatformError {
    PlatformError::Unavailable {
        reason: format!(
            "{error}; install a Windows OCR language pack if no recognizer is available"
        ),
    }
}

pub(super) fn incompatible_frames() -> PlatformError {
    PlatformError::OperationFailed {
        operation: "wait_for_visual_change".to_owned(),
        reason: "comparison frames had incompatible dimensions".to_owned(),
    }
}

pub(super) fn image_difference(left: &[u8], right: &[u8]) -> Result<f64, PlatformError> {
    if left.len() != right.len() || left.is_empty() {
        return Err(incompatible_frames());
    }
    let (total, channels) = left.chunks_exact(4).zip(right.chunks_exact(4)).fold(
        (0.0_f64, 0.0_f64),
        |(total, channels), (left, right)| {
            (
                total
                    + f64::from(left[0].abs_diff(right[0]))
                    + f64::from(left[1].abs_diff(right[1]))
                    + f64::from(left[2].abs_diff(right[2])),
                channels + 3.0,
            )
        },
    );
    Ok(total / (channels * 255.0))
}

pub(super) fn validate_visual_wait(
    request: &WaitForVisualChangeRequest,
) -> Result<(), PlatformError> {
    validate_wait_values(
        request.timeout_ms,
        request.stable_ms,
        request.difference_threshold,
    )
}

pub(super) fn validate_wait_values(
    timeout_ms: u32,
    stable_ms: u32,
    difference_threshold: f64,
) -> Result<(), PlatformError> {
    if timeout_ms == 0 || timeout_ms > MAX_WAIT_MS {
        return Err(PlatformError::InvalidArgument {
            argument: "timeout_ms".to_owned(),
            reason: format!("must be between 1 and {MAX_WAIT_MS}"),
        });
    }
    if stable_ms > timeout_ms {
        return Err(PlatformError::InvalidArgument {
            argument: "stable_ms".to_owned(),
            reason: "must not exceed timeout_ms".to_owned(),
        });
    }
    if !difference_threshold.is_finite()
        || difference_threshold <= 0.0
        || difference_threshold > 1.0
    {
        return Err(PlatformError::InvalidArgument {
            argument: "difference_threshold".to_owned(),
            reason: "must be greater than 0 and at most 1".to_owned(),
        });
    }
    Ok(())
}

/// Fixed-point scale for resampling weights; one source pixel's full coverage.
const AREA_WEIGHT_BITS: u32 = 14;
const AREA_WEIGHT_ONE: u32 = 1 << AREA_WEIGHT_BITS;

/// Coverage of each output pixel along one axis: `spans[i]` is the first source pixel and the
/// range of `weights` for output pixel `i`. Each output pixel's weights sum to `AREA_WEIGHT_ONE`.
struct AreaWeights {
    spans: Vec<(usize, std::ops::Range<usize>)>,
    weights: Vec<u32>,
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn area_weights(source: u32, target: u32) -> AreaWeights {
    let scale = f64::from(source) / f64::from(target);
    let mut spans = Vec::with_capacity(target as usize);
    let mut weights = Vec::with_capacity(target as usize * (scale.ceil() as usize + 1));
    for index in 0..target {
        let start = f64::from(index) * scale;
        let end = (f64::from(index + 1) * scale).min(f64::from(source));
        let first = (start.floor() as u32).min(source - 1);
        let last = (end.ceil() as u32).max(first + 1).min(source);
        let span = (end - start).max(f64::MIN_POSITIVE);
        let begin = weights.len();
        weights.extend((first..last).map(|pixel| {
            let overlap = (f64::from(pixel + 1).min(end) - f64::from(pixel).max(start)).max(0.0);
            (overlap / span * f64::from(AREA_WEIGHT_ONE)).round() as u32
        }));
        // Rounding can leave the total slightly off; correct it on the largest weight.
        let output = &mut weights[begin..];
        let total: u32 = output.iter().sum();
        if let Some(largest) = output.iter_mut().max() {
            *largest = (*largest + AREA_WEIGHT_ONE).saturating_sub(total);
        }
        spans.push((first as usize, begin..weights.len()));
    }
    AreaWeights { spans, weights }
}

/// Downscales RGBA by averaging the exact source area under each output pixel. Thin strokes such
/// as text survive large reductions, unlike point or bilinear sampling of a few source pixels.
fn resize_rgba_area(
    source: &[u8],
    source_width: u32,
    source_height: u32,
    target_width: u32,
    target_height: u32,
) -> Vec<u8> {
    for factor in [2, 3] {
        if target_width.checked_mul(factor) == Some(source_width)
            && target_height.checked_mul(factor) == Some(source_height)
        {
            return if factor == 2 {
                resize_integer::<2>(source, target_width, target_height)
            } else {
                resize_integer::<3>(source, target_width, target_height)
            };
        }
    }
    resize_weighted(
        source,
        source_width,
        source_height,
        target_width,
        target_height,
    )
}

// The common 1440p and 2160p to 720p paths have the same taps at every pixel. Fuse the
// two passes without a row buffer. Preserve the general filter's rounding, including its
// final tap correction for thirds and the six discarded bits between passes.
fn resize_integer<const N: usize>(source: &[u8], width: u32, height: u32) -> Vec<u8> {
    let width = width as usize;
    let stride = width * N * 4;
    let weights = if N == 2 {
        [8192, 8192, 0]
    } else {
        [5461, 5461, 5462]
    };
    let mut output = vec![0; width * height as usize * 4];
    for (rows, row) in source
        .chunks_exact(stride * N)
        .zip(output.chunks_exact_mut(width * 4))
    {
        for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
            let mut sums = [1_u32 << 21; 4];
            for dx in 0..N {
                let mut vertical = [0_u32; 4];
                for (dy, weight) in weights.iter().take(N).enumerate() {
                    let start = dy * stride + (x * N + dx) * 4;
                    for (value, byte) in vertical.iter_mut().zip(&rows[start..start + 4]) {
                        *value += u32::from(*byte) * weight;
                    }
                }
                for (sum, value) in sums.iter_mut().zip(vertical) {
                    *sum += (value >> 6) * weights[dx];
                }
            }
            for (byte, sum) in pixel.iter_mut().zip(sums) {
                *byte = u8::try_from(sum >> 22).unwrap_or(u8::MAX);
            }
        }
    }
    output
}

fn resize_weighted(
    source: &[u8],
    source_width: u32,
    source_height: u32,
    target_width: u32,
    target_height: u32,
) -> Vec<u8> {
    // After the vertical pass a value is at most 255 << 14; dropping 6 bits keeps the horizontal
    // products below 2^32 while retaining 8 fractional bits.
    const VERTICAL_SHIFT: u32 = 6;
    let columns = area_weights(source_width, target_width);
    let rows = area_weights(source_height, target_height);
    let source_stride = source_width as usize * 4;
    let mut target = vec![0_u8; target_width as usize * target_height as usize * 4];
    let mut vertical = vec![0_u32; source_stride];
    let horizontal_bits = AREA_WEIGHT_BITS * 2 - VERTICAL_SHIFT;
    let rounding = 1_u32 << (horizontal_bits - 1);
    for (target_row, (first_row, row_range)) in target
        .chunks_exact_mut(target_width as usize * 4)
        .zip(&rows.spans)
    {
        vertical.fill(0);
        for (offset, weight) in rows.weights[row_range.clone()].iter().enumerate() {
            let start = (first_row + offset) * source_stride;
            for (sum, value) in vertical
                .iter_mut()
                .zip(&source[start..start + source_stride])
            {
                *sum += u32::from(*value) * weight;
            }
        }
        for sum in &mut vertical {
            *sum >>= VERTICAL_SHIFT;
        }
        for (pixel, (first_column, column_range)) in
            target_row.chunks_exact_mut(4).zip(&columns.spans)
        {
            let mut sums = [rounding; 4];
            let taps = &vertical[first_column * 4..];
            for (tap, weight) in taps
                .chunks_exact(4)
                .zip(&columns.weights[column_range.clone()])
            {
                for channel in 0..4 {
                    sums[channel] += tap[channel] * weight;
                }
            }
            for channel in 0..4 {
                pixel[channel] = u8::try_from(sums[channel] >> horizontal_bits).unwrap_or(u8::MAX);
            }
        }
    }
    target
}

fn cursor_position_in_bounds(bounds: DisplayBounds) -> Option<(u32, u32)> {
    let cursor = current_cursor_position().ok()?;
    let local_x = cursor.x.checked_sub(bounds.left).and_then(|value| {
        u32::try_from(value)
            .ok()
            .filter(|coordinate| *coordinate < bounds.width)
    })?;
    let local_y = cursor.y.checked_sub(bounds.top).and_then(|value| {
        u32::try_from(value)
            .ok()
            .filter(|coordinate| *coordinate < bounds.height)
    })?;
    Some((local_x, local_y))
}

fn draw_cursor_marker(rgba: &mut [u8], width: u32, height: u32, x: u32, y: u32) {
    const RADIUS: i32 = 10;
    for offset in -RADIUS..=RADIUS {
        set_marker_pixel(
            rgba,
            width,
            height,
            i64::from(x) + i64::from(offset),
            i64::from(y),
        );
        set_marker_pixel(
            rgba,
            width,
            height,
            i64::from(x),
            i64::from(y) + i64::from(offset),
        );
    }
}

fn set_marker_pixel(rgba: &mut [u8], width: u32, height: u32, x: i64, y: i64) {
    if x < 0 || y < 0 || x >= i64::from(width) || y >= i64::from(height) {
        return;
    }
    let index = usize::try_from((y * i64::from(width) + x) * 4).unwrap_or(0);
    rgba[index..index + 4].copy_from_slice(&[255, 0, 255, 255]);
}

/// Encodes opaque RGBA pixels as an RGB PNG; dropping the constant alpha channel makes the image
/// smaller and faster to encode without changing what the client sees. Rows are converted one at
/// a time as they are written, so no second full-frame buffer is built.
pub(super) fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, PlatformError> {
    use std::io::Write as _;
    let failed = |reason: String| PlatformError::OperationFailed {
        operation: "encode_png".to_owned(),
        reason,
    };
    let row_pixels = usize::try_from(width).map_err(|error| failed(error.to_string()))?;
    if rgba.len()
        != row_pixels
            .saturating_mul(4)
            .saturating_mul(usize::try_from(height).map_err(|error| failed(error.to_string()))?)
    {
        return Err(failed(
            "pixel data does not match the image dimensions".to_owned(),
        ));
    }
    let mut output = Vec::new();
    let mut encoder = png::Encoder::new(&mut output, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    // On real 1280-pixel screenshots, zlib level 2 encodes about four times faster than the
    // default level for roughly 8% more bytes. Images do not cost more model tokens by size.
    encoder.set_deflate_compression(png::DeflateCompression::Level(2));
    let mut writer = encoder
        .write_header()
        .map_err(|error| failed(error.to_string()))?;
    {
        let mut stream = writer
            .stream_writer()
            .map_err(|error| failed(error.to_string()))?;
        let mut row = Vec::with_capacity(row_pixels * 3);
        if row_pixels > 0 {
            for source in rgba.chunks_exact(row_pixels * 4) {
                row.clear();
                row.extend(
                    source
                        .chunks_exact(4)
                        .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]]),
                );
                stream
                    .write_all(&row)
                    .map_err(|error| failed(error.to_string()))?;
            }
        }
        stream.finish().map_err(|error| failed(error.to_string()))?;
    }
    writer.finish().map_err(|error| failed(error.to_string()))?;
    Ok(output)
}

#[cfg(test)]
mod benchmarks {
    use super::*;

    /// A desktop-like synthetic frame: flat panels, borders, and dense text-like strokes.
    fn synthetic_frame(width: u32, height: u32) -> Vec<u8> {
        let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                let panel: u8 = if x < width / 5 { 32 } else { 245 };
                let text = (y % 24 < 12) && (x % 9 < 5) && ((x / 9 + y / 24) % 7 != 0);
                let value = if x % 400 == 0 || y % 300 == 0 {
                    128
                } else if text && panel > 128 {
                    24
                } else {
                    panel
                };
                rgba.extend_from_slice(&[value, value, value.saturating_add(8), 255]);
            }
        }
        rgba
    }

    /// The pre-RGB encoder, kept only so the benchmark can show what dropping alpha saves.
    fn encode_png_rgba_reference(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
        let mut output = Vec::new();
        let mut encoder = png::Encoder::new(&mut output, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_deflate_compression(png::DeflateCompression::Level(2));
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(rgba).unwrap();
        writer.finish().unwrap();
        output
    }

    fn median_ms(mut samples: Vec<f64>) -> f64 {
        samples.sort_by(f64::total_cmp);
        samples[samples.len() / 2]
    }

    fn measure(runs: usize, mut operation: impl FnMut()) -> f64 {
        median_ms(
            (0..runs)
                .map(|_| {
                    let started = Instant::now();
                    operation();
                    started.elapsed().as_secs_f64() * 1_000.0
                })
                .collect(),
        )
    }

    /// The 50th and 95th percentile of `samples`, by the nearest-rank method.
    fn p50_p95(mut samples: Vec<f64>) -> (f64, f64) {
        samples.sort_by(f64::total_cmp);
        let rank = |percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1];
        (rank(50), rank(95))
    }

    /// The 50th and 95th percentile of `runs` timings of `operation`, in milliseconds.
    fn percentiles(runs: usize, mut operation: impl FnMut()) -> (f64, f64) {
        p50_p95(
            (0..runs)
                .map(|_| {
                    let started = Instant::now();
                    operation();
                    started.elapsed().as_secs_f64() * 1_000.0
                })
                .collect(),
        )
    }

    /// p50 and p95 of each stage of a screenshot result on fixed synthetic frames: capture, PNG
    /// encoding, base64 and the OCR helper's start. Nothing is read from the screen, so capture
    /// is the work after the screen read (copying the frame, BGRA to RGBA, resizing to the default
    /// 1280 budget). The helper is this test binary's echo helper, so OCR itself is not timed;
    /// `synthetic_ocr_stage_latency` times it.
    ///
    /// Run with `cargo test -p controlfreak-platform --release --lib benchmarks -- --ignored --nocapture`.
    #[test]
    #[ignore = "synthetic latency benchmark; run explicitly"]
    fn synthetic_integer_resize_latency() {
        for (width, height) in [(2560, 1440), (3840, 2160)] {
            let frame = synthetic_frame(width, height);
            let general = || resize_weighted(&frame, width, height, 1280, 720);
            let fast = || resize_rgba_area(&frame, width, height, 1280, 720);
            assert_eq!(general(), fast());
            let mut samples = [Vec::new(), Vec::new()];
            for run in 0..30 {
                for index in [run % 2, 1 - run % 2] {
                    let start = Instant::now();
                    std::hint::black_box(if index == 0 { general() } else { fast() });
                    samples[index].push(start.elapsed().as_secs_f64() * 1000.0);
                }
            }
            let [general, fast] = samples.map(p50_p95);
            eprintln!(
                "{width}x{height} to 1280x720, resize only, 30 pairs, p50/p95 ms: general {general:.2?}, integer {fast:.2?}"
            );
        }
    }

    #[test]
    #[ignore = "synthetic latency benchmark; run explicitly"]
    fn synthetic_capture_pipeline_latency() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        use controlfreak_core::limits::DEFAULT_CAPTURE_WIDTH;
        const RUNS: usize = 20;
        for (width, height) in [(1920_u32, 1080_u32), (2560, 1440), (3840, 2160)] {
            let grabbed = synthetic_frame(width, height);
            let (image_width, image_height) =
                scaled_dimensions(width, height, Some(DEFAULT_CAPTURE_WIDTH));
            let mut resized = Vec::new();
            let capture = percentiles(RUNS, || {
                let mut frame = grabbed.clone();
                bgra_to_rgba(&mut frame);
                resized = resize_rgba_area(&frame, width, height, image_width, image_height);
            });
            let encode = percentiles(RUNS, || {
                std::hint::black_box(encode_png(image_width, image_height, &resized).unwrap());
            });
            let png = encode_png(image_width, image_height, &resized).unwrap();
            let base64 = percentiles(RUNS, || {
                std::hint::black_box(STANDARD.encode(std::hint::black_box(&png)));
            });
            let encoded_bytes = STANDARD.encode(&png).len();
            let encode_full = percentiles(5, || {
                std::hint::black_box(encode_png(width, height, &grabbed).unwrap());
            });
            let full_png = encode_png(width, height, &grabbed).unwrap();
            let base64_full = percentiles(5, || {
                std::hint::black_box(STANDARD.encode(std::hint::black_box(&full_png)));
            });
            let encode_full_rgba = measure(5, || {
                encode_png_rgba_reference(width, height, &grabbed);
            });
            let png_bytes_rgba = encode_png_rgba_reference(width, height, &grabbed).len();
            let mut compare = Vec::new();
            let downscale_compare = measure(9, || {
                downscale_comparison_frame(&grabbed, width, height, &mut compare);
            });
            let difference = measure(9, || {
                image_difference(&compare, &compare).unwrap();
            });
            eprintln!(
                "{width}x{height} -> {image_width}x{image_height} (p50/p95 ms): \
                 capture={:.1}/{:.1} encode_png={:.1}/{:.1} ({} bytes) \
                 base64={:.2}/{:.2} ({encoded_bytes} bytes); \
                 native: encode_png={:.1}/{:.1} ({} bytes, RGB) base64={:.2}/{:.2}; \
                 median ms: encode_png_rgba_reference={encode_full_rgba:.1} ({png_bytes_rgba} bytes) \
                 compare_downscale={downscale_compare:.1} compare_difference={difference:.2}",
                capture.0,
                capture.1,
                encode.0,
                encode.1,
                png.len(),
                base64.0,
                base64.1,
                encode_full.0,
                encode_full.1,
                full_png.len(),
                base64_full.0,
                base64_full.1,
            );
        }
        let spawn = p50_p95(
            super::super::ocr::synthetic_benchmarks::helper_spawn_samples(
                u64::try_from(RUNS).unwrap(),
            )
            .into_iter()
            .map(|elapsed| elapsed.as_secs_f64() * 1_000.0)
            .collect(),
        );
        eprintln!(
            "OCR helper spawn to first reply (echo helper, no OCR) (p50/p95 ms): {:.1}/{:.1}",
            spawn.0, spawn.1
        );
    }

    /// The CPU cost of one visual-wait poll after the screen read, on a synthetic frame standing
    /// in for the grabber's BGRA buffer. The previous path received a new full-size buffer per
    /// poll (simulated by a copy), swapped it to RGBA and box-averaged it into a new comparison
    /// frame; the current one downscales the grabber's buffer into a reused frame. Real screen
    /// copies, and the GDI objects the previous path also recreated per poll, are not measured.
    /// Run with `cargo test -p controlfreak-platform --release --lib visual_poll -- --ignored --nocapture`.
    #[test]
    #[ignore = "synthetic latency benchmark; run explicitly"]
    fn synthetic_visual_poll_latency() {
        for (width, height) in [(1_920_u32, 1_080_u32), (3_840, 2_160)] {
            let grabbed = synthetic_frame(width, height);
            let mut reused = Vec::new();
            downscale_comparison_frame(&grabbed, width, height, &mut reused);
            let previous = measure(21, || {
                std::hint::black_box(super::comparison_tests::reference_comparison_frame(
                    std::hint::black_box(&grabbed),
                    width,
                    height,
                ));
            });
            let current = measure(21, || {
                downscale_comparison_frame(
                    std::hint::black_box(&grabbed),
                    width,
                    height,
                    &mut reused,
                );
                std::hint::black_box(&reused);
            });
            eprintln!(
                "{width}x{height}: previous_poll={previous:.2}ms current_poll={current:.2}ms speedup={:.1}x full_size_bytes_per_previous_poll={}",
                previous / current,
                grabbed.len()
            );
        }
    }
}

#[cfg(test)]
mod png_tests {
    use super::*;

    #[test]
    fn encoded_png_is_eight_bit_rgb_and_round_trips_every_pixel() {
        let (width, height) = (37_u32, 23_u32);
        let rgba: Vec<u8> = (0..width * height)
            .flat_map(|index| {
                let value = u8::try_from(index % 251).unwrap();
                [
                    value,
                    value.wrapping_mul(3),
                    255 - value,
                    255, // captures are opaque
                ]
            })
            .collect();
        let encoded = encode_png(width, height, &rgba).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(encoded))
            .read_info()
            .unwrap();
        let info = reader.info();
        assert_eq!((info.width, info.height), (width, height));
        assert_eq!(info.color_type, png::ColorType::Rgb);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
        let mut decoded = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut decoded).unwrap();
        let expected: Vec<u8> = rgba
            .chunks_exact(4)
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
            .collect();
        assert_eq!(&decoded[..frame.buffer_size()], expected.as_slice());
    }
}

#[cfg(test)]
mod resize_tests {
    use super::*;

    fn gray(width: u32, height: u32, value: impl Fn(u32, u32) -> u8) -> Vec<u8> {
        (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let level = value(x, y);
                [level, level, level, 255]
            })
            .collect()
    }

    #[test]
    fn area_weights_cover_every_output_pixel_exactly_once() {
        for (source, target) in [(1920, 1280), (3840, 1280), (7, 3), (5, 5), (1, 1), (3, 5)] {
            let weights = area_weights(source, target);
            assert_eq!(weights.spans.len(), target as usize);
            for (first, range) in &weights.spans {
                assert!(*first + range.len() <= source as usize);
                assert_eq!(
                    weights.weights[range.clone()].iter().sum::<u32>(),
                    AREA_WEIGHT_ONE
                );
            }
        }
    }

    #[test]
    fn area_resize_keeps_flat_color_and_averages_integer_blocks() {
        let flat = gray(1920, 1080, |_, _| 77);
        let resized = resize_rgba_area(&flat, 1920, 1080, 1280, 720);
        assert_eq!(resized.len(), 1280 * 720 * 4);
        assert!(
            resized
                .chunks_exact(4)
                .all(|pixel| pixel == [77, 77, 77, 255])
        );
        let source = [
            0, 0, 0, 255, 100, 0, 0, 255, 0, 100, 0, 255, 100, 100, 0, 255,
        ];
        assert_eq!(resize_rgba_area(&source, 2, 2, 1, 1), [50, 50, 0, 255]);
    }

    #[test]
    fn integer_resize_matches_both_passes_byte_for_byte() {
        for (width, height) in [(1, 1), (19, 7), (101, 83)] {
            for factor in [2_u32, 3] {
                let w = width * factor;
                let h = height * factor;
                let source: Vec<u8> = (0..w * h * 4)
                    .map(|n| {
                        n.wrapping_mul(2_654_435_761)
                            .rotate_left(n % 31)
                            .to_le_bytes()[0]
                    })
                    .collect();
                assert_eq!(
                    resize_rgba_area(&source, w, h, width, height),
                    resize_weighted(&source, w, h, width, height),
                );
            }
        }
    }

    #[test]
    fn one_pixel_strokes_survive_a_three_to_one_reduction() {
        // A dark one-pixel vertical stroke every 9 columns, like thin text on a light page.
        let source = gray(90, 30, |x, _| if x % 9 == 4 { 0 } else { 255 });
        let resized = resize_rgba_area(&source, 90, 30, 30, 10);
        let darkest = resized.chunks_exact(4).map(|pixel| pixel[0]).min().unwrap();
        // Area averaging keeps a third of the stroke's contrast instead of skipping it.
        assert!((165..=175).contains(&darkest), "{darkest}");
    }
}

#[cfg(test)]
mod live_capture_benchmarks {
    use super::*;

    /// Times screen reads only; no pixels are stored or written anywhere.
    #[test]
    #[ignore = "reads the live desktop; run only on an approved disposable desktop"]
    fn live_gdi_capture_latency() {
        ensure_dpi_awareness().unwrap();
        for (width, height) in [(64_u32, 64_u32), (400, 300), (760, 560), (1920, 1080)] {
            let bounds = DisplayBounds {
                left: 0,
                top: 0,
                width,
                height,
            };
            let mut samples: Vec<f64> = (0..15)
                .map(|_| {
                    let started = Instant::now();
                    capture_rgba(bounds).unwrap();
                    started.elapsed().as_secs_f64() * 1_000.0
                })
                .collect();
            samples.sort_by(f64::total_cmp);
            eprintln!(
                "{width}x{height}: median={:.1}ms min={:.1}ms",
                samples[samples.len() / 2],
                samples[0]
            );
        }
    }
}

#[cfg(test)]
mod comparison_tests {
    use super::*;

    /// The comparison path before #66: a fresh full-size buffer per poll, swapped to RGBA and
    /// then box-averaged. Kept to prove the in-place downscale produces the same bytes.
    pub(super) fn reference_comparison_frame(bgra: &[u8], width: u32, height: u32) -> Vec<u8> {
        let mut rgba = bgra.to_vec();
        bgra_to_rgba(&mut rgba);
        let factor = width.div_ceil(VISUAL_COMPARE_WIDTH).max(1);
        if factor == 1 {
            rgba
        } else {
            resize_rgba_box(&rgba, width, height, factor)
        }
    }

    fn resize_rgba_box(
        source: &[u8],
        source_width: u32,
        source_height: u32,
        factor: u32,
    ) -> Vec<u8> {
        let target_width = source_width.div_ceil(factor);
        let target_height = source_height.div_ceil(factor);
        let mut target = vec![0_u8; target_width as usize * target_height as usize * 4];
        for target_y in 0..target_height {
            for target_x in 0..target_width {
                let source_right = (target_x * factor + factor).min(source_width);
                let source_bottom = (target_y * factor + factor).min(source_height);
                let mut totals = [0_u64; 4];
                let mut count = 0_u64;
                for source_y in target_y * factor..source_bottom {
                    for source_x in target_x * factor..source_right {
                        let index =
                            (source_y as usize * source_width as usize + source_x as usize) * 4;
                        for channel in 0..4 {
                            totals[channel] += u64::from(source[index + channel]);
                        }
                        count += 1;
                    }
                }
                let index = (target_y as usize * target_width as usize + target_x as usize) * 4;
                for channel in 0..4 {
                    target[index + channel] = u8::try_from(totals[channel] / count).unwrap();
                }
            }
        }
        target
    }

    /// A BGRA desktop-like frame: a dark sidebar, a light panel with rows of text-like strokes
    /// starting `scroll` rows down, and a fourth byte that varies as a screen read leaves it.
    fn screen(width: u32, height: u32, scroll: u32) -> Vec<u8> {
        let mut bgra = Vec::with_capacity(width as usize * height as usize * 4);
        for y in 0..height {
            for x in 0..width {
                let line = y + scroll;
                let text = line % 24 < 12 && x % 9 < 5 && !(x / 9 + line / 24).is_multiple_of(7);
                let value: u8 = match (x < width / 5, text) {
                    (true, _) => 32,
                    (false, true) => 24,
                    (false, false) => 245,
                };
                bgra.extend_from_slice(&[
                    value.saturating_add(8),
                    value,
                    value,
                    (x ^ y).to_le_bytes()[0],
                ]);
            }
        }
        bgra
    }

    fn flat(width: u32, height: u32) -> Vec<u8> {
        [200_u8, 210, 220, 0].repeat(width as usize * height as usize)
    }

    /// `frame` with one dark 9 x 16 glyph drawn at (`left`, `top`), clipped to the frame.
    fn with_glyph(mut frame: Vec<u8>, width: u32, left: u32, top: u32) -> Vec<u8> {
        let height = u32::try_from(frame.len() / 4).unwrap() / width;
        for y in top..(top + 16).min(height) {
            for x in left..(left + 9).min(width) {
                if (x - left) % 4 != 3 {
                    let index = (y as usize * width as usize + x as usize) * 4;
                    frame[index..index + 3].copy_from_slice(&[20, 20, 20]);
                }
            }
        }
        frame
    }

    fn comparison(bgra: &[u8], width: u32, height: u32) -> Vec<u8> {
        let mut frame = Vec::new();
        downscale_comparison_frame(bgra, width, height, &mut frame);
        frame
    }

    #[test]
    fn box_downscale_averages_source_pixels_into_opaque_rgba() {
        // Two by two BGRA pixels whose fourth bytes are unspecified, reduced by a factor of two.
        let source = [0, 0, 0, 9, 0, 0, 100, 0, 0, 100, 0, 7, 0, 100, 100, 1];
        let mut frame = Vec::new();
        // Up to 320 columns every pixel is kept, only reordered to RGBA.
        downscale_comparison_frame(&source, 2, 2, &mut frame);
        assert_eq!(
            frame,
            [
                0, 0, 0, 255, 100, 0, 0, 255, 0, 100, 0, 255, 100, 100, 0, 255
            ]
        );
        // 640 columns is the narrowest region that is reduced by two.
        let wide = [0_u8, 0, 0, 0, 0, 0, 100, 0].repeat(320);
        let mut stacked = wide.clone();
        stacked.extend([0_u8, 100, 0, 0, 0, 100, 100, 0].repeat(320));
        downscale_comparison_frame(&stacked, 640, 2, &mut frame);
        assert_eq!(frame, [50_u8, 50, 0, 255].repeat(320));
    }

    #[test]
    fn comparison_frames_match_the_previous_path_byte_for_byte() {
        // 1920 and 1366 columns reduce by 6 and 5 with clipped right and bottom blocks, 641 x 7
        // by 3 with a clipped last row band, and 300 columns keep full size.
        for (width, height) in [(1_920, 1_080), (1_366, 768), (641, 7), (300, 200)] {
            let frames = [
                flat(width, height),
                with_glyph(flat(width, height), width, width / 2, height / 3),
                screen(width, height, 0),
                screen(width, height, 12),
                // A glyph cut by the bottom-right corner lands in the clipped edge blocks.
                with_glyph(screen(width, height, 0), width, width - 4, height - 5),
            ];
            for bgra in &frames {
                let new = comparison(bgra, width, height);
                let old = reference_comparison_frame(bgra, width, height);
                assert_eq!(new, old, "{width}x{height}");
                assert_eq!(frame_fingerprint(&new), frame_fingerprint(&old));
            }
        }
    }

    #[test]
    fn change_and_settle_decisions_are_unchanged_for_flat_glyph_and_scrolling_frames() {
        let (width, height) = (1_920, 1_080);
        let threshold = 0.01;
        let stable = threshold / 4.0;
        let cases = [
            ("flat", flat(width, height), flat(width, height)),
            (
                "glyph",
                flat(width, height),
                with_glyph(flat(width, height), width, 700, 400),
            ),
            (
                "scroll",
                screen(width, height, 0),
                screen(width, height, 12),
            ),
        ];
        let mut differences = Vec::new();
        for (name, before, after) in &cases {
            let new = image_difference(
                &comparison(before, width, height),
                &comparison(after, width, height),
            )
            .unwrap();
            let old = image_difference(
                &reference_comparison_frame(before, width, height),
                &reference_comparison_frame(after, width, height),
            )
            .unwrap();
            assert_eq!(new.to_bits(), old.to_bits(), "{name}");
            differences.push(new);
        }
        // A still region never counts as changed and settles at once.
        assert!(differences[0].abs() < f64::EPSILON);
        // One glyph is visible to the comparison but below the default change and stable
        // thresholds, as before.
        assert!(differences[1] > 0.0 && differences[1] < stable);
        // Scrolling by half a text line is a change and is not mistaken for a settled frame.
        assert!(differences[2] >= threshold);
    }

    #[test]
    fn repeated_reads_reuse_the_comparison_buffer() {
        let (width, height) = (3_840, 2_160);
        let first = screen(width, height, 0);
        let second = screen(width, height, 12);
        let mut frame = Vec::new();
        downscale_comparison_frame(&first, width, height, &mut frame);
        let (pointer, capacity) = (frame.as_ptr(), frame.capacity());
        assert_eq!(frame.len(), 320 * 180 * 4);
        downscale_comparison_frame(&second, width, height, &mut frame);
        assert_eq!((frame.as_ptr(), frame.capacity()), (pointer, capacity));
        assert_eq!(frame, reference_comparison_frame(&second, width, height));
    }

    /// A wait refuses a baseline whose length differs from `comparison_frame_size`, so the size
    /// must be the length the downscale writes.
    #[test]
    fn comparison_frame_size_is_the_length_the_downscale_writes() {
        for (width, height) in [(1_920, 1_080), (1_366, 768), (641, 7), (300, 200), (1, 1)] {
            let (_, frame_width, frame_height) = comparison_frame_size(width, height);
            assert_eq!(
                comparison(&flat(width, height), width, height).len(),
                frame_width * frame_height * 4,
                "{width}x{height}"
            );
        }
    }
}

#[cfg(test)]
mod settle_tests {
    use super::*;

    #[test]
    fn changed_pixel_counts_stop_at_the_limit_and_ignore_identical_pixels() {
        let base = vec![10_u8; 4 * 100];
        let mut caret = base.clone();
        for pixel in caret
            .chunks_exact_mut(4)
            .take(SETTLE_MIN_CHANGED_PIXELS - 1)
        {
            pixel[0] = 0;
        }
        assert_eq!(changed_pixels(&base, &base, 1), 0);
        assert_eq!(
            changed_pixels(&base, &caret, SETTLE_MIN_CHANGED_PIXELS),
            SETTLE_MIN_CHANGED_PIXELS - 1
        );
        let glyph = vec![0_u8; 4 * 100];
        assert_eq!(changed_pixels(&base, &glyph, 7), 7);
        assert_eq!(changed_pixels(&base, &base[..4], 5), 5);
    }

    /// The comparison cost of one settle read on synthetic frames. Identical frames are the worst
    /// case, because the scan never stops early. Run with
    /// `cargo test -p controlfreak-platform --release --lib settle_compare -- --ignored --nocapture`.
    #[test]
    #[ignore = "synthetic latency benchmark; run explicitly"]
    fn settle_compare_latency() {
        for (width, height) in [(1_920_usize, 1_080_usize), (2_560, 1_600)] {
            let frame = vec![0x5a_u8; width * height * 4];
            let copy = frame.clone();
            let mut samples: Vec<f64> = (0..15)
                .map(|_| {
                    let started = Instant::now();
                    std::hint::black_box(changed_pixels(
                        std::hint::black_box(&frame),
                        std::hint::black_box(&copy),
                        SETTLE_MIN_CHANGED_PIXELS,
                    ));
                    started.elapsed().as_secs_f64() * 1_000.0
                })
                .collect();
            samples.sort_by(f64::total_cmp);
            eprintln!(
                "{width}x{height}: median={:.2}ms min={:.2}ms",
                samples[samples.len() / 2],
                samples[0]
            );
        }
    }

    #[test]
    fn region_watches_stay_inside_the_target_on_negative_origin_displays() {
        let window = DisplayBounds {
            left: -4000,
            top: -120,
            width: 3840,
            height: 2160,
        };
        let region = DisplayBounds {
            left: -200,
            top: -120,
            width: 40,
            height: 50,
        };
        assert!(check_watch_bounds(Some(window), region).is_ok());
        assert!(
            check_watch_bounds(
                Some(window),
                DisplayBounds {
                    width: 41,
                    ..region
                }
            )
            .is_err()
        );
        assert!(check_watch_bounds(Some(window), window).is_err());
        assert!(check_watch_bounds(None, region).is_err());
    }

    #[test]
    fn settle_watch_skips_unknown_empty_and_oversized_windows() {
        assert!(SettleWatch::begin(None).is_none());
        for (width, height) in [(0, 10), (10, 0), (7_680, 4_320)] {
            assert!(
                SettleWatch::begin(Some(DisplayBounds {
                    left: 0,
                    top: 0,
                    width,
                    height,
                }))
                .is_none()
            );
        }
    }
}

#[cfg(test)]
mod live_encode_benchmarks {
    use super::*;

    /// Times the shipped encoder against the previous default on the live primary display.
    /// Only sizes and times are printed; no pixels are kept.
    #[test]
    #[ignore = "reads the live desktop; run only on an approved disposable desktop"]
    fn live_png_encode_cost() {
        ensure_dpi_awareness().unwrap();
        let display = enumerate_displays()
            .unwrap()
            .into_iter()
            .find(|display| display.is_primary)
            .unwrap();
        let frame = capture_rgba(display.bounds).unwrap();
        let (width, height) =
            scaled_dimensions(display.bounds.width, display.bounds.height, Some(1280));
        let resized = resize_rgba_area(
            &frame,
            display.bounds.width,
            display.bounds.height,
            width,
            height,
        );
        let median = |encode: &dyn Fn() -> usize| {
            let mut size = 0;
            let mut samples: Vec<f64> = (0..7)
                .map(|_| {
                    let started = Instant::now();
                    size = encode();
                    started.elapsed().as_secs_f64() * 1_000.0
                })
                .collect();
            samples.sort_by(f64::total_cmp);
            (samples[samples.len() / 2], size)
        };
        let shipped = median(&|| encode_png(width, height, &resized).unwrap().len());
        let previous = median(&|| {
            let rgb: Vec<u8> = resized
                .chunks_exact(4)
                .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
                .collect();
            let mut output = Vec::new();
            let mut encoder = png::Encoder::new(&mut output, width, height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&rgb).unwrap();
            writer.finish().unwrap();
            output.len()
        });
        eprintln!(
            "{width}x{height}: shipped {:.1}ms {} bytes; balanced default {:.1}ms {} bytes",
            shipped.0, shipped.1, previous.0, previous.1
        );
    }
}

#[cfg(test)]
mod window_capture_tests {
    use super::*;

    /// A 4x3 BGRA frame whose pixel (x, y) is blue = x, green = y, red = 100 + x + y.
    fn gradient() -> Vec<u8> {
        let mut frame = Vec::new();
        for y in 0..3_u8 {
            for x in 0..4_u8 {
                frame.extend_from_slice(&[x, y, 100 + x + y, 0]);
            }
        }
        frame
    }

    #[test]
    fn cropping_keeps_the_visible_frame_and_converts_bgra_to_opaque_rgba() {
        // The window is 4x3; the visible frame is the 2x2 block at offset (1, 1), as when the
        // window has invisible resize borders.
        let rgba = crop_bgra_to_rgba(&gradient(), 4, 3, 1, 1, 2, 2).unwrap();
        assert_eq!(
            rgba,
            [
                102, 1, 1, 255, // x=1, y=1
                103, 1, 2, 255, // x=2, y=1
                103, 2, 1, 255, // x=1, y=2
                104, 2, 2, 255, // x=2, y=2
            ]
        );
        let whole = crop_bgra_to_rgba(&gradient(), 4, 3, 0, 0, 4, 3).unwrap();
        assert_eq!(whole.len(), 48);
        assert_eq!(&whole[..4], [100, 0, 0, 255]);
    }

    #[test]
    fn cropping_refuses_a_visible_frame_that_does_not_line_up_with_the_pixels() {
        let frame = gradient();
        for (left, top, width, height) in [
            (-1, 0, 2, 2),
            (0, -1, 2, 2),
            (3, 0, 2, 2),
            (0, 2, 2, 2),
            (0, 0, 5, 3),
            (i64::MAX, 0, 2, 2),
        ] {
            assert!(
                crop_bgra_to_rgba(&frame, 4, 3, left, top, width, height).is_none(),
                "{left},{top},{width},{height}"
            );
        }
        // A frame of the wrong length is never trusted.
        assert!(crop_bgra_to_rgba(&frame[..40], 4, 3, 0, 0, 2, 2).is_none());
    }

    fn rect(left: i32, top: i32, width: u32, height: u32) -> DisplayBounds {
        DisplayBounds {
            left,
            top,
            width,
            height,
        }
    }

    #[test]
    fn popups_are_clipped_to_the_display_and_the_area_is_their_union_with_the_window() {
        // A display left of the primary one, at a negative origin.
        let display = rect(-1920, 0, 1920, 1080);
        assert_eq!(
            clip_to_display(rect(-100, 1000, 300, 200), display),
            Some(rect(-100, 1000, 100, 80))
        );
        assert_eq!(
            clip_to_display(rect(-1800, 50, 200, 100), display),
            Some(rect(-1800, 50, 200, 100))
        );
        assert_eq!(clip_to_display(rect(0, 50, 200, 100), display), None);
        assert_eq!(clip_to_display(rect(-1920, 1080, 10, 10), display), None);
        let window = rect(-1500, 100, 800, 600);
        // A menu below and right of the window, and a drop-down above it.
        let parts = [rect(-800, 650, 200, 300), rect(-1400, 40, 100, 80)];
        assert_eq!(union_bounds(window, &parts), rect(-1500, 40, 900, 910));
        assert_eq!(union_bounds(window, &[]), window);
    }

    /// An RGBA frame of `area` filled with one value per channel.
    fn flat(area: DisplayBounds, value: u8) -> Vec<u8> {
        vec![value; usize::try_from(area.width * area.height * 4).unwrap()]
    }

    fn pixel(frame: &[u8], area: DisplayBounds, x: i32, y: i32) -> u8 {
        let index = usize::try_from(
            (i64::from(y - area.top) * i64::from(area.width) + i64::from(x - area.left)) * 4,
        )
        .unwrap();
        frame[index]
    }

    #[test]
    fn a_window_with_popups_is_composed_from_their_renders_over_the_screen() {
        // The window is 0..4 x 0..3; a menu at (3, 1) to (6, 3) overlaps its right edge.
        let area = rect(0, 0, 6, 3);
        let window = rect(0, 0, 4, 3);
        let menu = rect(3, 1, 3, 2);
        let screen = flat(area, 1);
        let (frame, window_method, popup_methods) = compose_with_popups(
            &screen,
            area,
            (Some(flat(window, 2)), window),
            vec![(Some(flat(menu, 3)), menu)],
        );
        assert_eq!(window_method, CAPTURE_METHOD_PRINT_WINDOW);
        assert_eq!(popup_methods, [CAPTURE_METHOD_PRINT_WINDOW]);
        assert_eq!(pixel(&frame, area, 0, 0), 2, "the window");
        assert_eq!(
            pixel(&frame, area, 3, 1),
            3,
            "the menu is drawn over the window"
        );
        assert_eq!(pixel(&frame, area, 5, 0), 1, "outside both: the screen");

        // A menu that does not render keeps the screen pixels, also where the window's own
        // rendering would have covered it, and says so.
        let (frame, window_method, popup_methods) = compose_with_popups(
            &screen,
            area,
            (Some(flat(window, 2)), window),
            vec![(None, menu)],
        );
        assert_eq!(window_method, CAPTURE_METHOD_PRINT_WINDOW);
        assert_eq!(popup_methods, [CAPTURE_METHOD_SCREEN]);
        assert_eq!(pixel(&frame, area, 3, 1), 1);
        assert_eq!(pixel(&frame, area, 2, 1), 2);

        // A window that does not render is the screen copy; a render of the wrong size is
        // never pasted.
        let (frame, window_method, popup_methods) = compose_with_popups(
            &screen,
            area,
            (None, window),
            vec![(Some(flat(rect(0, 0, 1, 1), 3)), menu)],
        );
        assert_eq!(window_method, CAPTURE_METHOD_SCREEN);
        assert_eq!(popup_methods, [CAPTURE_METHOD_SCREEN]);
        assert!(frame.iter().all(|value| *value == 1));
    }

    #[test]
    fn parts_outside_the_frame_are_neither_pasted_nor_cut() {
        let area = rect(10, 10, 4, 4);
        let mut frame = flat(area, 0);
        for part in [rect(9, 10, 2, 2), rect(13, 13, 2, 1), rect(10, 14, 1, 1)] {
            assert!(
                !paste_rgba(&mut frame, area, &flat(part, 9), part),
                "{part:?}"
            );
            assert!(cut_rgba(&frame, area, part).is_none(), "{part:?}");
        }
        assert!(frame.iter().all(|value| *value == 0));
        let inside = rect(12, 11, 2, 3);
        assert!(paste_rgba(&mut frame, area, &flat(inside, 9), inside));
        assert_eq!(cut_rgba(&frame, area, inside).unwrap(), flat(inside, 9));
    }

    #[test]
    fn a_hung_renderer_is_given_up_on_and_only_one_render_can_be_outstanding() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };
        static TEST_SLOT: RenderSlot = RenderSlot::new();
        let (release, hold) = mpsc::channel::<()>();
        let started = Instant::now();
        // A renderer that never answers until released, like a window that stops pumping messages.
        let result = render_within(Duration::from_millis(100), &TEST_SLOT, move || {
            let _ = hold.recv();
            Some(vec![1_u8])
        });
        assert!(result.is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(TEST_SLOT.is_busy());

        // While it is parked no second render starts at all.
        let attempts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&attempts);
        let second = render_within(Duration::from_millis(100), &TEST_SLOT, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Some(vec![2_u8])
        });
        assert!(second.is_none());
        assert_eq!(attempts.load(Ordering::SeqCst), 0);

        // Once the parked render returns, rendering works again.
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while TEST_SLOT.is_busy() {
            assert!(
                Instant::now() < deadline,
                "the abandoned render never finished"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let third = render_within(Duration::from_secs(5), &TEST_SLOT, || Some(vec![3_u8]));
        assert_eq!(third, Some(vec![3_u8]));
    }

    #[test]
    fn a_capture_behind_an_abandoned_render_falls_back_at_once() {
        use std::sync::mpsc;
        static SLOT: RenderSlot = RenderSlot::new();
        let (release, hold) = mpsc::channel::<()>();
        assert!(
            render_within(Duration::from_millis(50), &SLOT, move || {
                let _ = hold.recv();
                Some(1_u8)
            })
            .is_none()
        );
        let started = Instant::now();
        assert!(render_within(Duration::from_secs(30), &SLOT, || Some(2_u8)).is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while SLOT.is_busy() {
            assert!(
                Instant::now() < deadline,
                "the abandoned render never finished"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            render_within(Duration::from_secs(5), &SLOT, || Some(3_u8)),
            Some(3)
        );
    }

    #[test]
    fn a_second_render_waits_for_the_slot_instead_of_giving_up() {
        use std::sync::mpsc;
        static TEST_SLOT: RenderSlot = RenderSlot::new();
        let (release, hold) = mpsc::channel::<()>();
        let (started, running) = mpsc::channel::<()>();
        let first = std::thread::spawn(move || {
            render_within(Duration::from_secs(10), &TEST_SLOT, move || {
                started.send(()).unwrap();
                let _ = hold.recv();
                Some(1_u8)
            })
        });
        running.recv().unwrap();
        let second = std::thread::spawn(|| {
            render_within(Duration::from_secs(10), &TEST_SLOT, || Some(2_u8))
        });
        // The second capture has to be waiting, not already answered or abandoned.
        std::thread::sleep(Duration::from_millis(100));
        assert!(!second.is_finished());
        release.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Some(1));
        assert_eq!(second.join().unwrap(), Some(2));
    }

    #[test]
    fn a_render_that_answers_in_time_is_returned_and_a_failed_one_is_not() {
        static TEST_SLOT: RenderSlot = RenderSlot::new();
        assert_eq!(
            render_within(Duration::from_secs(5), &TEST_SLOT, || Some(7_u8)),
            Some(7)
        );
        assert_eq!(
            render_within::<u8>(Duration::from_secs(5), &TEST_SLOT, || None),
            None
        );
    }

    #[test]
    fn a_render_that_panics_still_frees_the_render_slot() {
        static TEST_SLOT: RenderSlot = RenderSlot::new();
        let panicked = render_within::<u8>(Duration::from_secs(5), &TEST_SLOT, || {
            panic!("synthetic render failure")
        });
        assert_eq!(panicked, None);
        // The worker clears the slot while unwinding; allow it a moment to finish doing so.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while TEST_SLOT.is_busy() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            render_within(Duration::from_secs(5), &TEST_SLOT, || Some(9_u8)),
            Some(9)
        );
    }

    #[test]
    fn only_a_fully_black_render_counts_as_a_failed_print() {
        assert!(is_blank_frame(&[0, 0, 0, 255, 0, 0, 0, 0]));
        assert!(!is_blank_frame(&[0, 0, 0, 255, 0, 1, 0, 255]));
        assert!(is_blank_frame(&[]));
    }

    #[test]
    fn the_window_is_rendered_itself_and_the_screen_copy_is_only_a_fallback() {
        let rendered = vec![1, 2, 3, 255];
        let (pixels, method) = window_pixels(Some(rendered.clone()), || {
            panic!("an occluded window must not be copied from the screen")
        })
        .unwrap();
        assert_eq!((pixels, method), (rendered, "windows_print_window"));
        let (pixels, method) = window_pixels(None, || Ok(vec![9, 9, 9, 255])).unwrap();
        assert_eq!((pixels, method), (vec![9, 9, 9, 255], "windows_gdi"));
        assert!(
            window_pixels(None, || Err(PlatformError::OperationFailed {
                operation: "BitBlt".into(),
                reason: "synthetic".into(),
            }))
            .is_err()
        );
    }

    #[test]
    fn pixel_fingerprints_ignore_the_fourth_byte_and_the_channel_layout_but_not_any_colour() {
        let bgra = vec![30, 20, 10, 0, 60, 50, 40, 0];
        let same = vec![30, 20, 10, 255, 60, 50, 40, 7];
        let rgba = vec![10, 20, 30, 255, 40, 50, 60, 255];
        assert_eq!(
            pixel_fingerprint(&bgra, false),
            pixel_fingerprint(&same, false)
        );
        assert_eq!(
            pixel_fingerprint(&bgra, false),
            pixel_fingerprint(&rgba, true)
        );
        let mut other = same.clone();
        other[5] = 51;
        assert_ne!(
            pixel_fingerprint(&bgra, false),
            pixel_fingerprint(&other, false)
        );
        assert_ne!(
            pixel_fingerprint(&bgra, false),
            pixel_fingerprint(&bgra[..7], false),
            "different sizes never match"
        );
    }

    #[test]
    fn png_rows_are_written_without_a_full_frame_rgb_copy_and_round_trip() {
        let (width, height) = (5_u32, 4_u32);
        let rgba: Vec<u8> = (0..width * height)
            .flat_map(|index| {
                let value = u8::try_from(index * 11).unwrap();
                [value, value / 2, 255 - value, 255]
            })
            .collect();
        let encoded = encode_png(width, height, &rgba).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(encoded))
            .read_info()
            .unwrap();
        let mut pixels = vec![0_u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((info.width, info.height), (width, height));
        let expected: Vec<u8> = rgba
            .chunks_exact(4)
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
            .collect();
        assert_eq!(pixels, expected);
        // Mismatched pixel data is refused instead of writing a corrupt image.
        assert!(encode_png(width, height, &rgba[..rgba.len() - 4]).is_err());
        assert!(encode_png(width + 1, height, &rgba).is_err());
    }
}

#[cfg(test)]
mod keyboard_display_tests {
    use super::*;
    use controlfreak_core::{UnlistedWindow, WindowInfo};

    const PRIMARY: &str = r"\\.\DISPLAY1";
    // Left of and above the primary display, so its origin is negative on both axes.
    const SECONDARY: &str = r"\\.\DISPLAY2";

    #[test]
    fn a_stop_before_evidence_prevents_display_and_foreground_reads() {
        let control = MutationControl::default();
        control.cancel();
        let options = ObservationOptions::default();
        for result in [
            observe_display("missing", &options, &control),
            observe_foreground(&options, &control),
        ] {
            assert_eq!(result.unwrap_err().reason_code(), Some("cancelled"));
        }
    }

    fn displays() -> Vec<DisplayInfo> {
        let display = |id: &str, left, top, is_primary| DisplayInfo {
            id: id.to_owned(),
            name: id.to_owned(),
            bounds: DisplayBounds {
                left,
                top,
                width: 1920,
                height: 1080,
            },
            is_primary,
        };
        vec![
            display(PRIMARY, 0, 0, true),
            display(SECONDARY, -1920, -200, false),
        ]
    }

    fn popup() -> ForegroundWindow {
        ForegroundWindow::Unlisted(UnlistedWindow {
            class_name: "#32768".to_owned(),
            process_id: 7,
            same_process_as_target: Some(true),
        })
    }

    fn listed(display_id: &str) -> ForegroundWindow {
        ForegroundWindow::Listed(WindowInfo {
            id: "window-1".to_owned(),
            title: "Synthetic".to_owned(),
            class_name: "SyntheticWindow".to_owned(),
            process_id: 7,
            bounds: WindowBounds {
                left: 10,
                top: 10,
                width: 300,
                height: 200,
            },
            display_id: display_id.to_owned(),
            is_foreground: true,
            is_minimized: false,
            owner: None,
        })
    }

    fn chosen(
        foreground: Option<&ForegroundWindow>,
        foreground_display: Option<&str>,
        target_display: Option<&str>,
    ) -> Option<String> {
        keyboard_observation_display(
            displays(),
            foreground,
            || foreground_display.map(str::to_owned),
            || target_display.map(str::to_owned),
        )
        .map(|display| display.id)
    }

    #[test]
    fn an_unlisted_popup_on_a_secondary_display_is_observed_there() {
        let chosen = keyboard_observation_display(
            displays(),
            Some(&popup()),
            || Some(SECONDARY.to_ascii_lowercase()),
            || Some(PRIMARY.to_owned()),
        )
        .unwrap();
        assert_eq!(chosen.id, SECONDARY);
        assert_eq!((chosen.bounds.left, chosen.bounds.top), (-1920, -200));
    }

    #[test]
    fn a_listed_window_is_observed_on_its_own_display_without_a_lookup() {
        let observed = keyboard_observation_display(
            displays(),
            Some(&listed(SECONDARY)),
            || panic!("a listed window already names its display"),
            || panic!("the target is not needed when the foreground is known"),
        );
        assert_eq!(
            observed.map(|display| display.id).as_deref(),
            Some(SECONDARY)
        );
        assert_eq!(
            chosen(Some(&listed(PRIMARY)), Some(SECONDARY), Some(SECONDARY)),
            Some(PRIMARY.to_owned())
        );
    }

    #[test]
    fn without_a_foreground_window_the_session_target_display_is_observed() {
        assert_eq!(
            chosen(None, None, Some(SECONDARY)),
            Some(SECONDARY.to_owned())
        );
        // An unlisted window that Windows cannot locate counts as no foreground window.
        assert_eq!(
            chosen(Some(&popup()), None, Some(SECONDARY)),
            Some(SECONDARY.to_owned())
        );
    }

    #[test]
    fn without_a_foreground_window_or_session_the_primary_display_is_observed() {
        assert_eq!(chosen(None, None, None), Some(PRIMARY.to_owned()));
        assert_eq!(chosen(Some(&popup()), None, None), Some(PRIMARY.to_owned()));
        // A display that is no longer active is skipped like an unknown one.
        assert_eq!(
            chosen(Some(&popup()), Some(r"\\.\DISPLAY9"), Some(r"\\.\DISPLAY8")),
            Some(PRIMARY.to_owned())
        );
    }

    #[test]
    fn no_display_is_chosen_without_a_primary_display_to_fall_back_to() {
        let secondary_only: Vec<_> = displays()
            .into_iter()
            .filter(|display| !display.is_primary)
            .collect();
        assert!(keyboard_observation_display(secondary_only, None, || None, || None).is_none());
    }
}
