//! Text and filled shapes on a [`Surface`], with DirectWrite and Direct2D.

use std::cell::RefCell;

use windows::{
    Foundation::Numerics::Vector2,
    Win32::{
        Foundation::{D2DERR_RECREATE_TARGET, RECT},
        Graphics::{
            Direct2D::{
                Common::{
                    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
                    D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, D2D1_PIXEL_FORMAT,
                },
                D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
                D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
                D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                D2D1_RENDER_TARGET_USAGE_NONE, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
                D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory, ID2D1SolidColorBrush,
            },
            DirectWrite::{
                DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_WEIGHT, DWRITE_LINE_METRICS, DWRITE_LINE_SPACING_METHOD_UNIFORM,
                DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
                DWriteCreateFactory, IDWriteFactory, IDWriteFactory5, IDWriteFontCollection,
                IDWriteTextLayout,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        },
    },
    core::{HSTRING, IUnknown, Interface, w},
};

use crate::{
    error::{CallError, Named},
    gdi::Surface,
};

/// Red, green and blue.
pub type Rgb = [u8; 3];

fn color([red, green, blue]: Rgb) -> D2D1_COLOR_F {
    let part = |value: u8| f32::from(value) / 255.0;
    D2D1_COLOR_F {
        r: part(red),
        g: part(green),
        b: part(blue),
        a: 1.0,
    }
}

/// Sets text in the fonts that come with the program, or in the system's when those do not load.
pub struct Typesetter {
    dwrite: IDWriteFactory,
    fonts: IDWriteFontCollection,
    bundled: bool,
}

/// A laid out text.
pub struct Text {
    layout: IDWriteTextLayout,
    pub width: f32,
    pub lines: u32,
    /// The baseline of the first line, from its top.
    pub baseline: f32,
    /// The height the font gives a line.
    natural_line: f32,
}

impl Text {
    /// Gives every line exactly `line` pixels, with the text in the middle of it. Returns the
    /// baseline of the first line, from the top.
    pub fn set_line(&self, line: f32) -> Result<f32, CallError> {
        let baseline = self.baseline + (line - self.natural_line) / 2.0;
        // SAFETY: The layout is live.
        unsafe {
            self.layout
                .SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line, baseline)
        }
        .named("SetLineSpacing")?;
        Ok(baseline)
    }
}

impl Typesetter {
    /// `fonts` are the contents of font files.
    pub fn new(fonts: &[&[u8]]) -> Result<Self, CallError> {
        // SAFETY: Makes a factory of the kind that is asked for.
        let factory: IDWriteFactory5 = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
            .named("DWriteCreateFactory")?;
        let dwrite: IDWriteFactory = factory.cast().named("IDWriteFactory")?;
        let (fonts, bundled) = match load_fonts(&factory, fonts) {
            Ok(fonts) => (fonts, true),
            Err(_) => (system_fonts(&dwrite)?, false),
        };
        Ok(Self {
            dwrite,
            fonts,
            bundled,
        })
    }

    /// Whether the fonts that come with the program loaded.
    pub const fn has_bundled_fonts(&self) -> bool {
        self.bundled
    }

    /// Sets `text`, on one line or in lines of at most `wrap` pixels.
    pub fn text(
        &self,
        text: &str,
        family: &str,
        weight: i32,
        size: f32,
        wrap: Option<f32>,
    ) -> Result<Text, CallError> {
        // SAFETY: The strings are terminated and the collection is live; what is kept is copied.
        let format = unsafe {
            self.dwrite.CreateTextFormat(
                &HSTRING::from(family),
                &self.fonts,
                DWRITE_FONT_WEIGHT(weight),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                w!("en-us"),
            )
        }
        .named("CreateTextFormat")?;
        let wrapping = if wrap.is_some() {
            DWRITE_WORD_WRAPPING_WRAP
        } else {
            DWRITE_WORD_WRAPPING_NO_WRAP
        };
        // SAFETY: The format is live.
        unsafe { format.SetWordWrapping(wrapping) }.named("SetWordWrapping")?;
        let units: Vec<u16> = text.encode_utf16().collect();
        // A pixel of slack keeps a line that exactly fits its measured width from wrapping.
        let most = wrap.map_or(100_000.0, |width| width + 1.0);
        // SAFETY: The text goes with its length and is copied; the format is live.
        let layout = unsafe {
            self.dwrite
                .CreateTextLayout(&units, &format, most, 100_000.0)
        }
        .named("CreateTextLayout")?;
        let mut metrics = DWRITE_TEXT_METRICS::default();
        // SAFETY: The layout is live and `metrics` is a writable local.
        unsafe { layout.GetMetrics(&raw mut metrics) }.named("GetMetrics")?;
        let room = usize::try_from(metrics.lineCount.max(1)).unwrap_or(1);
        let mut lines = vec![DWRITE_LINE_METRICS::default(); room];
        let mut count = 0;
        // SAFETY: The layout is live, the list goes with its length, and `count` is a writable
        // local.
        unsafe { layout.GetLineMetrics(Some(&mut lines), &raw mut count) }
            .named("GetLineMetrics")?;
        Ok(Text {
            layout,
            width: metrics.width,
            lines: count.max(1),
            baseline: lines[0].baseline,
            natural_line: lines[0].height,
        })
    }
}

fn load_fonts(
    factory: &IDWriteFactory5,
    fonts: &[&[u8]],
) -> Result<IDWriteFontCollection, CallError> {
    // SAFETY: Every call gets live objects made here. Without an owner object the loader copies the
    // bytes of a font, which go with their length, so nothing borrows them afterwards.
    unsafe {
        let loader = factory
            .CreateInMemoryFontFileLoader()
            .named("CreateInMemoryFontFileLoader")?;
        factory
            .RegisterFontFileLoader(&loader)
            .named("RegisterFontFileLoader")?;
        let builder = factory
            .CreateFontSetBuilder()
            .named("CreateFontSetBuilder")?;
        for font in fonts {
            let file = loader
                .CreateInMemoryFontFileReference(
                    factory,
                    font.as_ptr().cast(),
                    u32::try_from(font.len()).unwrap_or(0),
                    None::<&IUnknown>,
                )
                .named("CreateInMemoryFontFileReference")?;
            builder.AddFontFile(&file).named("AddFontFile")?;
        }
        let set = builder.CreateFontSet().named("CreateFontSet")?;
        factory
            .CreateFontCollectionFromFontSet(&set)
            .and_then(|collection| collection.cast())
            .named("CreateFontCollectionFromFontSet")
    }
}

fn system_fonts(factory: &IDWriteFactory) -> Result<IDWriteFontCollection, CallError> {
    const CALL: &str = "GetSystemFontCollection";
    let mut collection = None;
    // SAFETY: The factory is live and `collection` is a writable local.
    unsafe { factory.GetSystemFontCollection(&raw mut collection, false) }.named(CALL)?;
    collection.ok_or_else(|| CallError::new(CALL, &"returned no system font collection"))
}

/// Draws into surfaces, on the thread that made it.
pub struct Easel {
    d2d: ID2D1Factory,
    software: bool,
    /// Replaced when Direct2D loses it, as after a display driver reset.
    target: RefCell<ID2D1DCRenderTarget>,
}

/// A drawing that has begun.
pub struct Drawing<'a> {
    d2d: &'a ID2D1Factory,
    target: &'a ID2D1DCRenderTarget,
}

impl Easel {
    /// `software` draws on the processor: some graphics drivers crash when many threads create and
    /// drop devices, as tests do.
    pub fn new(software: bool) -> Result<Self, CallError> {
        // SAFETY: Makes a factory of the kind that is asked for, for this thread only.
        let d2d: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .named("D2D1CreateFactory")?;
        let target = RefCell::new(create_target(&d2d, software)?);
        Ok(Self {
            d2d,
            software,
            target,
        })
    }

    /// Clears the surface and draws on it. A target that Direct2D lost is made again and the
    /// picture drawn once more; losing the new one too is an error. A drawing begun inside `paint`
    /// is refused.
    pub fn draw(
        &self,
        surface: &mut Surface,
        paint: &dyn Fn(&Drawing<'_>) -> Result<(), CallError>,
    ) -> Result<(), CallError> {
        self.draw_with(surface, paint, |ended| ended)
    }

    /// [`Self::draw`] with what `EndDraw` returned passed through `ended`, so a test can lose the
    /// target.
    fn draw_with(
        &self,
        surface: &mut Surface,
        paint: &dyn Fn(&Drawing<'_>) -> Result<(), CallError>,
        mut ended: impl FnMut(windows::core::Result<()>) -> windows::core::Result<()>,
    ) -> Result<(), CallError> {
        for _ in 0..2 {
            let end = {
                // Held for the whole drawing: a drawing begun inside `paint` would bind the one
                // target to its own surface under this one.
                let target = self.target.try_borrow_mut().map_err(|_| {
                    CallError::new("BeginDraw", &"a drawing is already under way on this easel")
                })?;
                begin(&target, surface)?;
                let painted = paint(&Drawing {
                    d2d: &self.d2d,
                    target: &target,
                });
                // SAFETY: Ends the drawing that `begin` began, even when a step of it failed.
                let end = ended(unsafe { target.EndDraw(None, None) });
                if !target_lost(&end) {
                    painted?;
                    return end.named("EndDraw");
                }
                end
            };
            drop(end);
            self.target
                .replace(create_target(&self.d2d, self.software)?);
        }
        Err(CallError::new(
            "EndDraw",
            &"Direct2D lost its drawing target twice in a row",
        ))
    }
}

fn begin(target: &ID2D1DCRenderTarget, surface: &mut Surface) -> Result<(), CallError> {
    let all = RECT {
        left: 0,
        top: 0,
        right: i32::try_from(surface.width()).unwrap_or(i32::MAX),
        bottom: i32::try_from(surface.height()).unwrap_or(i32::MAX),
    };
    let clear = D2D1_COLOR_F::default();
    // SAFETY: The target and the context of the surface are live, and the caller holds the surface
    // until the drawing ends. The rectangle and the color are locals.
    unsafe {
        target
            .BindDC(surface.dc(), &raw const all)
            .named("BindDC")?;
        target.BeginDraw();
        target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        target.Clear(Some(&raw const clear));
    }
    Ok(())
}

/// Whether Direct2D lost the target, so it must be made again before the next drawing.
fn target_lost(ended: &windows::core::Result<()>) -> bool {
    ended
        .as_ref()
        .is_err_and(|error| error.code() == D2DERR_RECREATE_TARGET)
}

fn create_target(d2d: &ID2D1Factory, software: bool) -> Result<ID2D1DCRenderTarget, CallError> {
    let properties = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: if software {
            D2D1_RENDER_TARGET_TYPE_SOFTWARE
        } else {
            D2D1_RENDER_TARGET_TYPE_DEFAULT
        },
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        // One unit is one physical pixel, so straight edges land on whole pixels.
        dpiX: 96.0,
        dpiY: 96.0,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
    };
    // SAFETY: The factory is live and the record is a local.
    unsafe { d2d.CreateDCRenderTarget(&raw const properties) }.named("CreateDCRenderTarget")
}

impl Drawing<'_> {
    fn brush(&self, fill: Rgb, opacity: f32) -> Result<ID2D1SolidColorBrush, CallError> {
        let color = color(fill);
        // SAFETY: The target is live and the color is a local.
        let brush = unsafe { self.target.CreateSolidColorBrush(&raw const color, None) }
            .named("CreateSolidColorBrush")?;
        // SAFETY: The brush is live.
        unsafe { brush.SetOpacity(opacity) };
        Ok(brush)
    }

    /// Fills left, top, right and bottom.
    pub fn fill_rect(
        &self,
        (left, top, right, bottom): (f32, f32, f32, f32),
        fill: Rgb,
    ) -> Result<(), CallError> {
        let brush = self.brush(fill, 1.0)?;
        let rect = D2D_RECT_F {
            left,
            top,
            right,
            bottom,
        };
        // SAFETY: The target and the brush are live and the rectangle is a local.
        unsafe { self.target.FillRectangle(&raw const rect, &brush) };
        Ok(())
    }

    /// Fills the shape whose corners are `points`. Fewer than two make no shape.
    pub fn fill_shape(
        &self,
        points: &[(f32, f32)],
        fill: Rgb,
        opacity: f32,
    ) -> Result<(), CallError> {
        let [first, rest @ ..] = points else {
            return Ok(());
        };
        if rest.is_empty() {
            return Ok(());
        }
        let place = |&(x, y): &(f32, f32)| Vector2::new(x, y);
        let brush = self.brush(fill, opacity)?;
        // SAFETY: Every object is live and made by this factory and target. The shape is closed
        // before it is used.
        unsafe {
            let shape = self.d2d.CreatePathGeometry().named("CreatePathGeometry")?;
            let outline = shape.Open().named("ID2D1PathGeometry::Open")?;
            outline.BeginFigure(place(first), D2D1_FIGURE_BEGIN_FILLED);
            for corner in rest {
                outline.AddLine(place(corner));
            }
            outline.EndFigure(D2D1_FIGURE_END_CLOSED);
            outline.Close().named("ID2D1GeometrySink::Close")?;
            self.target.FillGeometry(&shape, &brush, None);
        }
        Ok(())
    }

    /// Writes a text with its top left corner at this place.
    pub fn write(&self, text: &Text, x: f32, y: f32, ink: Rgb) -> Result<(), CallError> {
        let brush = self.brush(ink, 1.0)?;
        // SAFETY: The target, the layout and the brush are live.
        unsafe {
            self.target.DrawTextLayout(
                Vector2::new(x, y),
                &text.layout,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::Error;

    const RED: Rgb = [255, 0, 0];

    fn middle(surface: &mut Surface) -> u32 {
        surface.pixels()[4 * 8 + 4]
    }

    #[test]
    fn shapes_and_texts_land_on_the_surface() {
        let easel = Easel::new(true).unwrap();
        let mut surface = Surface::new(8, 8).unwrap();
        let square = [(1.0, 1.0), (7.0, 1.0), (7.0, 7.0), (1.0, 7.0)];
        easel
            .draw(&mut surface, &|drawing| {
                drawing.fill_shape(&square, RED, 1.0)
            })
            .unwrap();
        assert_eq!(middle(&mut surface), 0xffff_0000);
        easel
            .draw(&mut surface, &|drawing| {
                drawing.fill_shape(&[], RED, 1.0)?;
                drawing.fill_shape(&square[..1], RED, 1.0)
            })
            .unwrap();
        assert_eq!(middle(&mut surface), 0, "cleared, and nothing to fill");
        easel
            .draw(&mut surface, &|drawing| {
                drawing.fill_rect((0.0, 0.0, 8.0, 8.0), RED)
            })
            .unwrap();
        assert_eq!(middle(&mut surface), 0xffff_0000);

        let typesetter = Typesetter::new(&[]).unwrap();
        let text = typesetter.text("M", "Segoe UI", 400, 24.0, None).unwrap();
        assert!(text.width > 0.0 && text.lines == 1);
        let mut surface = Surface::new(40, 40).unwrap();
        easel
            .draw(&mut surface, &|drawing| drawing.write(&text, 2.0, 2.0, RED))
            .unwrap();
        assert!(surface.pixels().iter().any(|pixel| *pixel != 0));
    }

    #[test]
    fn a_lost_target_is_made_again_once() {
        let easel = Easel::new(true).unwrap();
        let mut surface = Surface::new(8, 8).unwrap();
        let paint = |drawing: &Drawing<'_>| drawing.fill_rect((0.0, 0.0, 8.0, 8.0), RED);
        let lost = || Err(Error::from_hresult(D2DERR_RECREATE_TARGET));

        let mut ends = 0;
        easel
            .draw_with(&mut surface, &paint, |ended| {
                ends += 1;
                if ends == 1 { lost() } else { ended }
            })
            .unwrap();
        assert_eq!(ends, 2);
        assert_eq!(middle(&mut surface), 0xffff_0000, "drawn on the new target");

        let twice = easel.draw_with(&mut surface, &paint, |_| lost());
        assert!(twice.unwrap_err().reason.contains("twice in a row"));
        easel.draw(&mut surface, &paint).unwrap();
    }

    #[test]
    fn a_drawing_inside_a_drawing_is_refused() {
        let easel = Easel::new(true).unwrap();
        let mut outer = Surface::new(8, 8).unwrap();
        let nested = std::cell::Cell::new(None);
        easel
            .draw(&mut outer, &|drawing| {
                let mut inner = Surface::new(8, 8).unwrap();
                nested.set(Some(easel.draw(&mut inner, &|_| Ok(()))));
                drawing.fill_rect((0.0, 0.0, 8.0, 8.0), RED)
            })
            .unwrap();
        let refused = nested.take().unwrap().unwrap_err();
        assert!(refused.reason.contains("already under way"));
        assert_eq!(middle(&mut outer), 0xffff_0000, "drawn on its own surface");
    }

    #[test]
    fn a_step_that_fails_ends_the_drawing_and_reports_it() {
        let easel = Easel::new(true).unwrap();
        let mut surface = Surface::new(8, 8).unwrap();
        let failure = CallError::new("a step", &"no");
        let failed = easel.draw(&mut surface, &|_| Err(failure.clone()));
        assert_eq!(failed, Err(failure));
        easel.draw(&mut surface, &|_| Ok(())).unwrap();
    }
}
