//! PDF backend for tpt-canvas.
//!
//! Paths are written as `m`/`l`/`c`/`h` operators. Quadratics are degree-elevated to
//! cubics, and nothing is flattened, so output stays vector and small.
//!
//! - Solid fills and strokes use `rg`/`RG`, with alpha through an ExtGState.
//! - Blurred fills are rendered by the raster backend at one pixel per user unit and embedded
//!   as an image XObject with an alpha mask. The image data is zlib-compressed (FlateDecode).
//! - Linear and radial gradients are shading dictionaries (`sh`) with Type 2
//!   or stitched Type 3 functions. A gradient fill clips to the path and then shades.
//! - Gradient strokes clip to the stroker's outline, then shade.
//! - The content stream flips the y axis once, so coordinates follow the same
//!   y-down convention as the SVG backend.
//!
//! Limitations, counted by [`PdfBackend::unsupported`]: radial `Repeat`/`Reflect` spreads are
//! drawn as `Pad`, and glyph runs emit placeholder comments until text outlines are wired in.
//! Per-stop alpha is a luminosity soft mask built from the same shadings. Images and patterns
//! are embedded as compressed image XObjects and tiling patterns.
#![warn(missing_docs)]

use std::fmt::Write as _;

use tpt_canvas::color::interpolate;
use tpt_canvas::path::{quad_to_cubic, Path, PathCommand};
use tpt_canvas::stroke::stroke_outline;
use tpt_canvas::text::ShapedRun;
use tpt_canvas::ImageId;
use tpt_canvas::{
    Affine2, BlendMode, CanvasBackend, Color, ColorSpace, FillRule, ImageRef, LineCap, LineJoin,
    Paint, Rect, SpreadMode, Stop, StrokeStyle, Vec2,
};
use tpt_raster::colour::ColorSpaceId;
use tpt_raster::pixel::{Rgba32F, Rgba8};
use tpt_raster::Surface;

/// Decimal places written for every number.
const PRECISION: usize = 4;
/// Samples per segment used to emulate linear-light interpolation as sRGB stops.
const LINEAR_SAMPLES: usize = 8;
/// Tolerance used when flattening paths for gradient-stroke outlines (user units).
const STROKE_TOLERANCE: f32 = 0.05;
/// Largest side, in pixels, of a blurred shadow image. Larger shadows are counted and skipped.
const MAX_BLUR_SIDE: f32 = 2048.0;

/// An RGB image with a separate alpha channel, embedded as an image XObject.
struct PdfImage {
    width: u32,
    height: u32,
    /// Straight-alpha colour, three bytes per pixel.
    rgb: Vec<u8>,
    /// One byte per pixel.
    alpha: Vec<u8>,
}

/// A transparency group: the content drawn inside a layer, painted as one form XObject.
struct PdfForm {
    page: usize,
    content: String,
}

/// A luminosity soft mask for a translucent gradient. It is a transparency-group form whose
/// shadings paint each stop's alpha as grey. ExtGStates name it through a placeholder that
/// `resources` replaces with the mask's object number.
struct PdfMask {
    /// The area the mask covers, in user space.
    bbox: Rect,
    /// The form's resources: its shadings.
    resources: String,
    /// The form's content stream.
    content: String,
}

/// A tiling pattern: one image repeated over the page it was used on.
struct PdfPattern {
    page: usize,
    /// Index into `images` of the tile.
    image: usize,
    /// The six matrix numbers, mapping image pixels into the page's default space.
    matrix: String,
    width: u32,
    height: u32,
}

/// A `CanvasBackend` that writes a PDF with one or more pages.
pub struct PdfBackend {
    width: f32,
    height: f32,
    content: String,
    /// Pages already ended by `new_page`: width, height and content stream.
    finished: Vec<(f32, f32, String)>,
    /// ExtGState dictionaries; resource name is `GS{index}`. Shared by every page.
    ext_gstates: Vec<String>,
    /// Shading dictionaries; resource name is `Sh{index}`. Shared by every page.
    shadings: Vec<String>,
    /// Images for blurred fills; resource name is `Im{index}`. Shared by every page.
    images: Vec<PdfImage>,
    /// Images registered with `add_image`, drawn by `draw_image`.
    registered: Vec<(ImageId, Surface<'static, Rgba8>)>,
    /// Tiling patterns for `Paint::Pattern`. Each one belongs to the page it was used on.
    patterns: Vec<PdfPattern>,
    /// Transparency groups made by `pop_layer`. Each one belongs to the page it was used on.
    forms: Vec<PdfForm>,
    /// Luminosity soft masks for translucent gradients. Shared by every page.
    masks: Vec<PdfMask>,
    /// Open layers, innermost last: the content and `q` depth they interrupted, and the alpha.
    layers: Vec<(String, usize, f32)>,
    /// Image XObjects made for patterns, by image id: (id, index into `images`).
    pattern_images: Vec<(ImageId, usize)>,
    /// Open `q` levels from clips and transforms on the current page.
    depth: usize,
    unsupported: u32,
    blend: BlendMode,
    /// Whether any non-normal blend mode has been set. Once it has, every state says its mode,
    /// because a state without `/BM` keeps whatever mode was in force before it.
    blend_used: bool,
}

impl PdfBackend {
    /// Creates a backend whose first page has the given size.
    pub fn new(width: f32, height: f32) -> Self {
        PdfBackend {
            width,
            height,
            content: page_header(height),
            finished: Vec::new(),
            ext_gstates: Vec::new(),
            shadings: Vec::new(),
            images: Vec::new(),
            registered: Vec::new(),
            patterns: Vec::new(),
            forms: Vec::new(),
            masks: Vec::new(),
            layers: Vec::new(),
            pattern_images: Vec::new(),
            depth: 1,
            unsupported: 0,
            blend: BlendMode::Normal,
            blend_used: false,
        }
    }

    /// Registers pixels under `id` for `draw_image`. Replaces any image already registered
    /// under that id. Images are embedded as compressed image XObjects, one per draw.
    pub fn add_image(&mut self, id: ImageId, image: Surface<'static, Rgba8>) {
        match self.registered.iter_mut().find(|(k, _)| *k == id) {
            Some(slot) => slot.1 = image,
            None => self.registered.push((id, image)),
        }
    }

    /// Ends the current page and starts a new one of the given size. Drawing calls
    /// after this go to the new page.
    pub fn new_page(&mut self, width: f32, height: f32) {
        self.end_page();
        self.width = width;
        self.height = height;
        self.content = page_header(height);
        self.depth = 1;
    }

    /// Number of calls written as placeholder comments or approximated because they are
    /// not supported yet (pattern paints, glyph runs, images, and some gradient features).
    pub fn unsupported(&self) -> u32 {
        self.unsupported
    }

    /// Closes the current page's open state and moves its content into `finished`.
    fn end_page(&mut self) {
        for _ in 0..self.depth {
            self.content.push_str("Q\n");
        }
        self.depth = 0;
        let content = core::mem::take(&mut self.content);
        self.finished.push((self.width, self.height, content));
    }

    /// Closes open state, then returns a complete PDF document with every page.
    pub fn finish(mut self) -> Vec<u8> {
        self.end_page();
        let page_count = self.finished.len();

        // Object 1 is the catalog and 2 the page tree. Page i uses objects 3 + 2i (page)
        // and 4 + 2i (content stream).
        let kids: Vec<String> = (0..page_count)
            .map(|i| format!("{} 0 R", 3 + 2 * i))
            .collect();
        let mut objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {page_count} >>",
                kids.join(" ")
            )
            .into_bytes(),
        ];
        for (i, (w, h, content)) in self.finished.iter().enumerate() {
            let content_id = 4 + 2 * i;
            let resources = self.resources(page_count, i);
            objects.push(
                format!(
                    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {} {}] /Contents {content_id} 0 R /Resources {resources} >>",
                    fmt_num(*w),
                    fmt_num(*h)
                )
                .into_bytes(),
            );
            objects.push(
                format!(
                    "<< /Length {} >>\nstream\n{content}endstream",
                    content.len()
                )
                .into_bytes(),
            );
        }
        // Image objects come after the pages. Each image is followed by its alpha mask.
        for (i, img) in self.images.iter().enumerate() {
            let image_id = image_object_number(page_count, i);
            debug_assert_eq!(image_id, objects.len() + 1);
            let mask_id = image_id + 1;
            objects.push(binary_stream(
                &format!(
                    "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask {mask_id} 0 R",
                    img.width, img.height
                ),
                &img.rgb,
            ));
            objects.push(binary_stream(
                &format!(
                    "<< /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8",
                    img.width, img.height
                ),
                &img.alpha,
            ));
        }

        for (k, pat) in self.patterns.iter().enumerate() {
            // The tile is the image at its own pixel size, in image pixels with y down.
            let (w, h) = (pat.width, pat.height);
            let content = format!("q {w} 0 0 {} 0 {h} cm /Im{} Do Q\n", -(h as i64), pat.image);
            let image_id = image_object_number(page_count, pat.image);
            debug_assert_eq!(
                pattern_object_number(page_count, self.images.len(), k),
                objects.len() + 1
            );
            objects.push(
                format!(
                    "<< /Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 {w} {h}] /XStep {w} /YStep {h} /Matrix [{}] /Resources << /XObject << /Im{} {image_id} 0 R >> >> /Length {} >>\nstream\n{content}endstream",
                    pat.matrix,
                    pat.image,
                    content.len()
                )
                .into_bytes(),
            );
        }

        for (k, form) in self.forms.iter().enumerate() {
            let (w, h, _) = self.finished[form.page];
            let resources = self.resources(page_count, form.page);
            debug_assert_eq!(
                form_object_number(page_count, self.images.len(), self.patterns.len(), k),
                objects.len() + 1
            );
            objects.push(
                format!(
                    "<< /Type /XObject /Subtype /Form /BBox [0 0 {} {}] /Group << /S /Transparency /I true >> /Resources {resources} /Length {} >>\nstream\n{}endstream",
                    fmt_num(w),
                    fmt_num(h),
                    form.content.len(),
                    form.content
                )
                .into_bytes(),
            );
        }

        // Soft masks come last, after the forms, so their numbers follow every other object.
        for (k, mask) in self.masks.iter().enumerate() {
            debug_assert_eq!(
                mask_object_number(
                    page_count,
                    self.images.len(),
                    self.patterns.len(),
                    self.forms.len(),
                    k
                ),
                objects.len() + 1
            );
            let b = mask.bbox;
            objects.push(
                format!(
                    "<< /Type /XObject /Subtype /Form /BBox [{} {} {} {}] /Group << /S /Transparency /CS /DeviceRGB >> /Resources {} /Length {} >>\nstream\n{}endstream",
                    fmt_num(b.x),
                    fmt_num(b.y),
                    fmt_num(b.x + b.w),
                    fmt_num(b.y + b.h),
                    mask.resources,
                    mask.content.len(),
                    mask.content
                )
                .into_bytes(),
            );
        }

        let mut out: Vec<u8> = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
        let mut offsets = Vec::with_capacity(objects.len());
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_at = out.len();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for off in &offsets {
            let _ = writeln!(xref, "{off:010} 00000 n ");
        }
        let _ = write!(
            xref,
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_at}\n%%EOF\n",
            objects.len() + 1
        );
        out.extend_from_slice(xref.as_bytes());
        out
    }

    /// Replaces each soft-mask placeholder in an ExtGState with that mask's object number.
    fn resolve_masks(&self, gs: &str, page_count: usize) -> String {
        let mut out = gs.to_string();
        for k in 0..self.masks.len() {
            let num = mask_object_number(
                page_count,
                self.images.len(),
                self.patterns.len(),
                self.forms.len(),
                k,
            );
            out = out.replace(&format!("@M{k}@"), &format!("{num} 0 R"));
        }
        out
    }

    fn resources(&self, page_count: usize, page: usize) -> String {
        let mut r = String::from("<< ");
        if !self.ext_gstates.is_empty() {
            r.push_str("/ExtGState << ");
            for (i, gs) in self.ext_gstates.iter().enumerate() {
                let gs = self.resolve_masks(gs, page_count);
                let _ = write!(r, "/GS{i} {gs} ");
            }
            r.push_str(">> ");
        }
        if !self.shadings.is_empty() {
            r.push_str("/Shading << ");
            for (i, sh) in self.shadings.iter().enumerate() {
                let _ = write!(r, "/Sh{i} {sh} ");
            }
            r.push_str(">> ");
        }
        let forms_here: Vec<usize> = (0..self.forms.len())
            .filter(|&k| self.forms[k].page == page)
            .collect();
        if !self.images.is_empty() || !forms_here.is_empty() {
            r.push_str("/XObject << ");
            for i in 0..self.images.len() {
                let _ = write!(r, "/Im{i} {} 0 R ", image_object_number(page_count, i));
            }
            for k in forms_here {
                let num = form_object_number(page_count, self.images.len(), self.patterns.len(), k);
                let _ = write!(r, "/F{k} {num} 0 R ");
            }
            r.push_str(">> ");
        }
        let here: Vec<usize> = (0..self.patterns.len())
            .filter(|&k| self.patterns[k].page == page)
            .collect();
        if !here.is_empty() {
            r.push_str("/Pattern << ");
            for k in here {
                let num = pattern_object_number(page_count, self.images.len(), k);
                let _ = write!(r, "/P{k} {num} 0 R ");
            }
            r.push_str(">> ");
        }
        r.push_str(">>");
        r
    }

    /// Draws `image` stretched over the rectangle `(x, y, w, h)` in user space. Images are
    /// used through the `Im{index}` resource. With blending on, the image takes the current
    /// blend mode through a graphics state.
    fn place_image(&mut self, image: PdfImage, x: f32, y: f32, w: f32, h: f32) {
        self.images.push(image);
        let index = self.images.len() - 1;
        // The image's first row is at the top of its unit square. The matrix flips the image
        // so that row 0 sits at the top of the rectangle in the y-down user space.
        let state = if self.blend_used {
            format!("{} ", self.alpha_state(1.0))
        } else {
            String::new()
        };
        let _ = writeln!(
            self.content,
            "q {state}{} 0 0 {} {} {} cm /Im{index} Do Q",
            fmt_num(w),
            fmt_num(-h),
            fmt_num(x),
            fmt_num(y + h)
        );
    }

    /// Returns the ExtGState resource name for an opacity, registering it on first use.
    fn alpha_state(&mut self, alpha: f32) -> String {
        self.gstate(alpha, None)
    }

    /// Returns the ExtGState resource name for an opacity and an optional soft mask (an index
    /// into `masks`), registering it on first use. Each state names its mask, with `/None`
    /// when there is none, so a mask cannot carry over into the next state.
    fn gstate(&mut self, alpha: f32, mask: Option<usize>) -> String {
        // The blend mode lives in the same state, so it applies to whatever uses this `gs`.
        let blend = match self.blend {
            BlendMode::Normal if !self.blend_used => String::new(),
            BlendMode::Normal => " /BM /Normal".to_string(),
            mode => format!(" /BM /{}", pdf_blend_name(mode)),
        };
        let smask = match mask {
            Some(k) => format!(" /SMask << /S /Luminosity /G @M{k}@ >>"),
            None => " /SMask /None".to_string(),
        };
        let dict = format!(
            "<< /Type /ExtGState /CA {} /ca {}{smask}{blend} >>",
            fmt_num(alpha),
            fmt_num(alpha)
        );
        let idx = match self.ext_gstates.iter().position(|d| *d == dict) {
            Some(i) => i,
            None => {
                self.ext_gstates.push(dict);
                self.ext_gstates.len() - 1
            }
        };
        format!("/GS{idx} gs")
    }

    fn register_shading(&mut self, dict: String) -> String {
        self.shadings.push(dict);
        format!("/Sh{} sh", self.shadings.len() - 1)
    }

    /// Registers a luminosity mask painted by `shadings` over `extent`, and returns its index.
    fn register_mask(&mut self, shadings: Vec<String>, extent: Rect) -> usize {
        let mut resources = String::from("<< /Shading << ");
        let mut content = String::new();
        for (i, dict) in shadings.iter().enumerate() {
            let _ = write!(resources, "/Sh{i} {dict} ");
            let _ = writeln!(content, "/Sh{i} sh");
        }
        resources.push_str(">> >>");
        self.masks.push(PdfMask {
            bbox: extent,
            resources,
            content,
        });
        self.masks.len() - 1
    }

    /// Emits a gradient shading over whatever the current clip allows. `extent` is the
    /// clip's user-space bounding box, used to choose which tiles a repeated gradient needs.
    fn shade_gradient(&mut self, paint: &Paint, extent: Rect) -> bool {
        if gradient_shading(paint).is_none() {
            return false;
        }
        // Translucent stops become a luminosity mask: the same shadings, with each alpha as grey.
        // When no mask can be made, the spread check below counts the gradient, so it is counted once.
        let mask = if has_translucent_stops(paint) {
            alpha_shadings(paint, extent).map(|s| self.register_mask(s, extent))
        } else {
            None
        };
        if let Paint::LinearGradient {
            start,
            end,
            stops,
            spread,
            space,
        } = paint
        {
            if *spread != SpreadMode::Pad {
                let tiles = linear_tiles(*start, *end, stops, *space, *spread, extent);
                if let Some(tiles) = tiles {
                    let alpha = self.gstate(1.0, mask);
                    for dict in tiles {
                        let op = self.register_shading(dict);
                        let _ = writeln!(self.content, "{alpha} {op}");
                    }
                    return true;
                }
            }
        }
        if spread_of(paint) != SpreadMode::Pad {
            // Radial repeats, and linear repeats too long to tile, are drawn as Pad.
            self.unsupported += 1;
        }
        let Some(dict) = gradient_shading(paint) else {
            return false;
        };
        let op = self.register_shading(dict);
        let alpha = self.gstate(1.0, mask);
        let _ = writeln!(self.content, "{alpha} {op}");
        true
    }

    /// Returns the resource name (`/P{k}`) of a tiling pattern that repeats the registered
    /// image `id`, mapped by `transform`. Makes the pattern on first use. `None` when the
    /// image is not registered or is empty.
    fn pattern_name(&mut self, id: ImageId, transform: &Affine2) -> Option<String> {
        let image = match self.pattern_images.iter().find(|(k, _)| *k == id) {
            Some((_, index)) => *index,
            None => {
                let (_, surface) = self.registered.iter().find(|(k, _)| *k == id)?;
                if surface.width() == 0 || surface.height() == 0 {
                    return None;
                }
                let made = PdfImage::from_straight(
                    surface.width(),
                    surface.height(),
                    surface_pixels(surface),
                );
                self.images.push(made);
                let index = self.images.len() - 1;
                self.pattern_images.push((id, index));
                index
            }
        };
        // Image pixels map into user space through `transform`. The default space of the page
        // is flipped relative to user space, so the matrix also flips y about this page's height.
        let t = transform;
        let matrix = format!(
            "{} {} {} {} {} {}",
            fmt_num(t.a),
            fmt_num(-t.b),
            fmt_num(t.c),
            fmt_num(-t.d),
            fmt_num(t.e),
            fmt_num(self.height - t.f)
        );
        let page = self.finished.len();
        let existing = self
            .patterns
            .iter()
            .position(|p| p.page == page && p.image == image && p.matrix == matrix);
        let k = match existing {
            Some(k) => k,
            None => {
                let (width, height) = (self.images[image].width, self.images[image].height);
                self.patterns.push(PdfPattern {
                    page,
                    image,
                    matrix,
                    width,
                    height,
                });
                self.patterns.len() - 1
            }
        };
        Some(format!("/P{k}"))
    }
}

impl CanvasBackend for PdfBackend {
    fn set_blend_mode(&mut self, mode: BlendMode) {
        self.blend_used |= mode != BlendMode::Normal;
        self.blend = mode;
    }

    fn fill_path(&mut self, path: &Path, paint: &Paint, rule: FillRule) {
        let fill_op = match rule {
            FillRule::NonZero => "f",
            FillRule::EvenOdd => "f*",
        };
        match paint {
            Paint::Solid(c) => {
                let gs = self.alpha_state(c.a);
                let _ = writeln!(self.content, "{gs} {} rg", rgb_ops(*c));
                path_ops(&mut self.content, path);
                let _ = writeln!(self.content, "{fill_op}");
            }
            Paint::LinearGradient { .. } | Paint::RadialGradient { .. } => {
                self.content.push_str("q\n");
                if self.blend_used {
                    // Gradients are shaded, so the blend mode needs its own state here.
                    let gs = self.alpha_state(1.0);
                    let _ = writeln!(self.content, "{gs}");
                }
                path_ops(&mut self.content, path);
                let clip = match rule {
                    FillRule::NonZero => "W n",
                    FillRule::EvenOdd => "W* n",
                };
                let _ = writeln!(self.content, "{clip}");
                self.shade_gradient(paint, path.bounding_box());
                self.content.push_str("Q\n");
            }
            Paint::Pattern { image, transform } => match self.pattern_name(*image, transform) {
                Some(name) => {
                    if self.blend_used {
                        let gs = self.alpha_state(1.0);
                        let _ = writeln!(self.content, "{gs}");
                    }
                    let _ = writeln!(self.content, "/Pattern cs {name} scn");
                    path_ops(&mut self.content, path);
                    let _ = writeln!(self.content, "{fill_op}");
                }
                None => self.unsupported += 1,
            },
        }
    }

    fn stroke_path(&mut self, path: &Path, paint: &Paint, style: &StrokeStyle) {
        match paint {
            Paint::Solid(c) => {
                let gs = self.alpha_state(c.a);
                let _ = writeln!(self.content, "{gs} {} RG", rgb_ops(*c));
                let _ = writeln!(self.content, "{} w", fmt_num(style.width));
                let cap = match style.cap {
                    LineCap::Butt => 0,
                    LineCap::Round => 1,
                    LineCap::Square => 2,
                };
                let join = match style.join {
                    LineJoin::Miter => 0,
                    LineJoin::Round => 1,
                    LineJoin::Bevel => 2,
                };
                let _ = writeln!(
                    self.content,
                    "{cap} J {join} j {} M",
                    fmt_num(style.miter_limit)
                );
                if !style.dash.is_empty() {
                    let dashes: Vec<String> = style.dash.iter().map(|d| fmt_num(*d)).collect();
                    let _ = writeln!(
                        self.content,
                        "[{}] {} d",
                        dashes.join(" "),
                        fmt_num(style.dash_offset)
                    );
                }
                path_ops(&mut self.content, path);
                self.content.push_str("S\n");
            }
            Paint::LinearGradient { .. } | Paint::RadialGradient { .. } => {
                // Clip to the stroke outline, then shade it.
                let flat = path.flatten(STROKE_TOLERANCE);
                let outline = stroke_outline(&flat, style, STROKE_TOLERANCE);
                self.content.push_str("q\n");
                for poly in &outline {
                    polygon_ops(&mut self.content, poly);
                }
                self.content.push_str("W n\n");
                let extent = points_bbox(outline.iter().flatten().copied());
                self.shade_gradient(paint, extent);
                self.content.push_str("Q\n");
            }
            Paint::Pattern { image, transform } => match self.pattern_name(*image, transform) {
                Some(name) => {
                    // Clip to the stroke outline, then paint the pattern over its box.
                    let flat = path.flatten(STROKE_TOLERANCE);
                    let outline = stroke_outline(&flat, style, STROKE_TOLERANCE);
                    if outline.iter().any(|p| p.len() >= 3) {
                        self.content.push_str("q\n");
                        for poly in &outline {
                            polygon_ops(&mut self.content, poly);
                        }
                        self.content.push_str("W n\n");
                        if self.blend_used {
                            let gs = self.alpha_state(1.0);
                            let _ = writeln!(self.content, "{gs}");
                        }
                        let extent = points_bbox(outline.iter().flatten().copied());
                        let _ = writeln!(self.content, "/Pattern cs {name} scn");
                        let _ = writeln!(
                            self.content,
                            "{} {} {} {} re f",
                            fmt_num(extent.x),
                            fmt_num(extent.y),
                            fmt_num(extent.w),
                            fmt_num(extent.h)
                        );
                        self.content.push_str("Q\n");
                    }
                }
                None => self.unsupported += 1,
            },
        }
    }

    fn draw_glyphs(&mut self, run: &ShapedRun, _paint: &Paint) {
        // Context::draw_glyphs fills glyphs as outlines when a glyph source is set, so this is
        // only reached without one. The run cannot be drawn without outlines, so it is counted
        // as unsupported and noted in the stream.
        self.unsupported += 1;
        let _ = writeln!(
            self.content,
            "% glyph run without outlines: font {}, size {}, {} glyphs (set a glyph source)",
            run.font_id,
            fmt_num(run.font_size),
            run.glyphs.len()
        );
    }

    fn push_layer(&mut self, alpha: f32) {
        // The drawing inside the layer goes to a fresh content stream, which becomes a form.
        let saved = core::mem::take(&mut self.content);
        self.layers.push((saved, self.depth, alpha.clamp(0.0, 1.0)));
        self.depth = 0;
    }

    fn pop_layer(&mut self) {
        let Some((saved, depth, alpha)) = self.layers.pop() else {
            return;
        };
        for _ in 0..self.depth {
            self.content.push_str("Q\n");
        }
        let group = core::mem::replace(&mut self.content, saved);
        self.depth = depth;
        self.forms.push(PdfForm {
            page: self.finished.len(),
            content: group,
        });
        let index = self.forms.len() - 1;
        // The group is painted with the layer's alpha (and blend mode, when one is in force).
        let state = if alpha >= 1.0 && !self.blend_used {
            String::new()
        } else {
            format!("{} ", self.alpha_state(alpha))
        };
        let _ = writeln!(self.content, "q {state}/F{index} Do Q");
    }

    fn fill_path_blurred(&mut self, path: &Path, paint: &Paint, rule: FillRule, sigma: f32) {
        if !sigma.is_finite() || sigma <= 0.0 {
            return self.fill_path(path, paint, rule);
        }
        if matches!(paint, Paint::Pattern { .. }) {
            self.unsupported += 1;
            return;
        }
        // PDF has no blur operator, so the blurred shape is rendered by the raster backend
        // and embedded as an image. The region covers the shape plus three sigmas.
        let bb = path.bounding_box();
        let pad = (3.0 * sigma).ceil();
        let x0 = (bb.x - pad).floor();
        let y0 = (bb.y - pad).floor();
        let w = (bb.x + bb.w + pad).ceil() - x0;
        let h = (bb.y + bb.h + pad).ceil() - y0;
        if !(w >= 1.0 && h >= 1.0 && w <= MAX_BLUR_SIDE && h <= MAX_BLUR_SIDE) {
            self.unsupported += 1;
            return;
        }
        let (iw, ih) = (w as u32, h as u32);
        // One pixel per user unit, with the region's corner at the image origin.
        let Ok(mut raster) = Surface::<Rgba32F>::new(iw, ih, ColorSpaceId::Srgb) else {
            self.unsupported += 1;
            return;
        };
        raster.push_transform(&Affine2::translate(-x0, -y0));
        raster.fill_path_blurred(path, paint, rule, sigma);
        raster.pop_transform();
        let pixels = (0..ih).flat_map(|y| {
            let r = &raster;
            (0..iw).map(move |x| {
                let p = r.get_pixel(x, y);
                [p.r, p.g, p.b, p.a]
            })
        });
        let image = PdfImage::from_straight(iw, ih, pixels);
        self.place_image(image, x0, y0, w, h);
    }

    fn clear_path(&mut self, _path: &Path) {
        // PDF content streams only append, so earlier marks cannot be erased.
        self.unsupported += 1;
        self.content.push_str("% clear path: not supported\n");
    }

    fn draw_image(&mut self, image: &ImageRef, src_rect: Rect, dst_rect: Rect) {
        if dst_rect.w == 0.0 || dst_rect.h == 0.0 {
            return;
        }
        let Some((_, surface)) = self.registered.iter().find(|(k, _)| *k == image.id) else {
            self.unsupported += 1;
            let _ = writeln!(self.content, "% image {}: not registered", image.id.0);
            return;
        };
        // The source rectangle is snapped outwards to whole pixels, then cropped.
        let (pw, ph) = (surface.width() as f32, surface.height() as f32);
        let x0 = src_rect.x.floor().clamp(0.0, pw);
        let y0 = src_rect.y.floor().clamp(0.0, ph);
        let x1 = (src_rect.x + src_rect.w).ceil().clamp(0.0, pw);
        let y1 = (src_rect.y + src_rect.h).ceil().clamp(0.0, ph);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let (x0, y0, x1, y1) = (x0 as u32, y0 as u32, x1 as u32, y1 as u32);
        let cropped = PdfImage::from_straight(
            x1 - x0,
            y1 - y0,
            (y0..y1).flat_map(|y| (x0..x1).map(move |x| straight_f32(surface.get_pixel(x, y)))),
        );
        self.place_image(cropped, dst_rect.x, dst_rect.y, dst_rect.w, dst_rect.h);
    }

    fn push_clip(&mut self, path: &Path) {
        self.content.push_str("q\n");
        path_ops(&mut self.content, path);
        self.content.push_str("W n\n");
        self.depth += 1;
    }

    fn pop_clip(&mut self) {
        self.pop_level();
    }

    fn push_transform(&mut self, t: &Affine2) {
        let _ = writeln!(
            self.content,
            "q {} {} {} {} {} {} cm",
            fmt_num(t.a),
            fmt_num(t.b),
            fmt_num(t.c),
            fmt_num(t.d),
            fmt_num(t.e),
            fmt_num(t.f)
        );
        self.depth += 1;
    }

    fn pop_transform(&mut self) {
        self.pop_level();
    }
}

impl PdfBackend {
    fn pop_level(&mut self) {
        // Never pop the base level that holds the y-flip.
        if self.depth > 1 {
            self.depth -= 1;
            self.content.push_str("Q\n");
        }
    }
}

/// Most tiles a repeated linear gradient may use before it falls back to Pad.
const MAX_TILES: i64 = 4096;

/// The shadings of a translucent gradient's mask: the gradient's geometry, with each stop's
/// alpha as a grey colour, and tiled the same way as the colour shadings. `None` for a radial
/// gradient that repeats, which is drawn as Pad and counted.
fn alpha_shadings(paint: &Paint, extent: Rect) -> Option<Vec<String>> {
    let grey = |stops: &[Stop]| -> Vec<Stop> {
        stops
            .iter()
            .map(|s| Stop {
                offset: s.offset,
                color: Color::rgb(s.color.a, s.color.a, s.color.a),
            })
            .collect()
    };
    match paint {
        Paint::LinearGradient {
            start,
            end,
            stops,
            spread,
            ..
        } => {
            let stops = grey(stops);
            if *spread != SpreadMode::Pad {
                return linear_tiles(*start, *end, &stops, ColorSpace::Srgb, *spread, extent);
            }
            gradient_shading(&Paint::LinearGradient {
                start: *start,
                end: *end,
                stops,
                spread: SpreadMode::Pad,
                space: ColorSpace::Srgb,
            })
            .map(|d| vec![d])
        }
        Paint::RadialGradient {
            center,
            radius,
            stops,
            spread: SpreadMode::Pad,
            ..
        } => gradient_shading(&Paint::RadialGradient {
            center: *center,
            radius: *radius,
            stops: grey(stops),
            spread: SpreadMode::Pad,
            space: ColorSpace::Srgb,
        })
        .map(|d| vec![d]),
        _ => None,
    }
}

/// Whether any stop of a gradient has alpha below 1. PDF shadings ignore per-stop alpha, so
/// these gradients take a soft mask for it.
fn has_translucent_stops(paint: &Paint) -> bool {
    match paint {
        Paint::LinearGradient { stops, .. } | Paint::RadialGradient { stops, .. } => {
            stops.iter().any(|s| s.color.a < 1.0)
        }
        _ => false,
    }
}

fn spread_of(paint: &Paint) -> SpreadMode {
    match paint {
        Paint::LinearGradient { spread, .. } | Paint::RadialGradient { spread, .. } => *spread,
        _ => SpreadMode::Pad,
    }
}

/// Shadings for a `Repeat` or `Reflect` linear gradient, one per unit of the parameter
/// that overlaps `extent`. Each tile has `Extend false`, so tiles meet without overlap.
/// `None` when the gradient is degenerate or would need more than `MAX_TILES` tiles.
fn linear_tiles(
    start: Vec2,
    end: Vec2,
    stops: &[Stop],
    space: ColorSpace,
    spread: SpreadMode,
    extent: Rect,
) -> Option<Vec<String>> {
    let d = end - start;
    let len2 = d.dot(d);
    if len2 <= 0.0 || !len2.is_finite() {
        return None;
    }
    // Gradient parameter t at each corner of the extent; the tiles must cover [tmin, tmax].
    let corners = [
        Vec2::new(extent.x, extent.y),
        Vec2::new(extent.x + extent.w, extent.y),
        Vec2::new(extent.x, extent.y + extent.h),
        Vec2::new(extent.x + extent.w, extent.y + extent.h),
    ];
    let mut tmin = f32::INFINITY;
    let mut tmax = f32::NEG_INFINITY;
    for c in corners {
        let t = (c - start).dot(d) / len2;
        tmin = tmin.min(t);
        tmax = tmax.max(t);
    }
    if !tmin.is_finite() || !tmax.is_finite() {
        return None;
    }
    let k0 = tmin.floor() as i64;
    let k1 = tmax.ceil() as i64;
    if k1 - k0 > MAX_TILES {
        return None;
    }
    let func = stop_function(&prepare_stops(stops, space));
    let mut out = Vec::new();
    for k in k0..k1.max(k0 + 1) {
        let at = |t: i64| start + d * (t as f32);
        // Odd Reflect tiles run backwards, which mirrors the stops across the tile.
        let (p0, p1) = match spread {
            SpreadMode::Reflect if k.rem_euclid(2) == 1 => (at(k + 1), at(k)),
            _ => (at(k), at(k + 1)),
        };
        out.push(format!(
            "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [{} {} {} {}] /Function {func} /Extend [false false] >>",
            fmt_num(p0.x),
            fmt_num(p0.y),
            fmt_num(p1.x),
            fmt_num(p1.y),
        ));
    }
    Some(out)
}

/// Bounding box of a set of points. Empty input gives a zero rectangle.
fn points_bbox(points: impl Iterator<Item = Vec2>) -> Rect {
    let mut min = Vec2::new(f32::INFINITY, f32::INFINITY);
    let mut max = Vec2::new(f32::NEG_INFINITY, f32::NEG_INFINITY);
    let mut any = false;
    for p in points {
        any = true;
        min = Vec2::new(min.x.min(p.x), min.y.min(p.y));
        max = Vec2::new(max.x.max(p.x), max.y.max(p.y));
    }
    if !any {
        return Rect::new(0.0, 0.0, 0.0, 0.0);
    }
    Rect::new(min.x, min.y, max.x - min.x, max.y - min.y)
}

/// Builds the shading dictionary for a gradient paint, or `None` for other paints.
fn gradient_shading(paint: &Paint) -> Option<String> {
    match paint {
        // Spread modes other than Pad are drawn as Pad; see the module docs.
        Paint::LinearGradient {
            start,
            end,
            stops,
            space,
            ..
        } => {
            let func = stop_function(&prepare_stops(stops, *space));
            Some(format!(
                "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [{} {} {} {}] /Function {func} /Extend [true true] >>",
                fmt_num(start.x),
                fmt_num(start.y),
                fmt_num(end.x),
                fmt_num(end.y),
            ))
        }
        Paint::RadialGradient {
            center,
            radius,
            stops,
            space,
            ..
        } => {
            let func = stop_function(&prepare_stops(stops, *space));
            Some(format!(
                "<< /ShadingType 3 /ColorSpace /DeviceRGB /Coords [{} {} 0 {} {} {}] /Function {func} /Extend [true true] >>",
                fmt_num(center.x),
                fmt_num(center.y),
                fmt_num(center.x),
                fmt_num(center.y),
                fmt_num(*radius),
            ))
        }
        _ => None,
    }
}

/// Makes stops span `[0, 1]` and, for linear-light gradients, resamples them so that
/// sRGB-space interpolation between the samples matches the requested space.
fn prepare_stops(stops: &[Stop], space: ColorSpace) -> Vec<Stop> {
    let mut v: Vec<Stop> = Vec::new();
    if stops.is_empty() {
        return vec![
            Stop {
                offset: 0.0,
                color: Color::BLACK,
            },
            Stop {
                offset: 1.0,
                color: Color::BLACK,
            },
        ];
    }
    match space {
        ColorSpace::Srgb => v.extend_from_slice(stops),
        ColorSpace::LinearSrgb => {
            for pair in stops.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                v.push(a);
                for k in 1..LINEAR_SAMPLES {
                    let t = k as f32 / LINEAR_SAMPLES as f32;
                    let off = a.offset + (b.offset - a.offset) * t;
                    v.push(Stop {
                        offset: off,
                        color: interpolate(stops, off, ColorSpace::LinearSrgb),
                    });
                }
            }
            v.push(*stops.last().expect("checked non-empty"));
        }
    }
    if v[0].offset > 0.0 {
        v.insert(
            0,
            Stop {
                offset: 0.0,
                color: v[0].color,
            },
        );
    }
    let last = *v.last().expect("non-empty");
    if last.offset < 1.0 {
        v.push(Stop {
            offset: 1.0,
            color: last.color,
        });
    }
    v
}

/// Type 2 function for two stops, or a stitched Type 3 function for more.
fn stop_function(stops: &[Stop]) -> String {
    let c = |col: Color| format!("[{} {} {}]", fmt_num(col.r), fmt_num(col.g), fmt_num(col.b));
    let exp = |a: Color, b: Color| {
        format!(
            "<< /FunctionType 2 /Domain [0 1] /C0 {} /C1 {} /N 1 >>",
            c(a),
            c(b)
        )
    };
    // Segments with positive width become sub-functions; zero-width ones are dropped.
    let segments: Vec<(Stop, Stop)> = stops
        .windows(2)
        .filter(|w| w[1].offset > w[0].offset)
        .map(|w| (w[0], w[1]))
        .collect();
    match segments.len() {
        0 => exp(stops[0].color, stops[stops.len() - 1].color),
        1 => exp(segments[0].0.color, segments[0].1.color),
        _ => {
            let funcs: Vec<String> = segments
                .iter()
                .map(|(a, b)| exp(a.color, b.color))
                .collect();
            let bounds: Vec<String> = segments[1..]
                .iter()
                .map(|(a, _)| fmt_num(a.offset))
                .collect();
            let encode = vec!["0 1"; segments.len()].join(" ");
            format!(
                "<< /FunctionType 3 /Domain [0 1] /Functions [{}] /Bounds [{}] /Encode [{encode}] >>",
                funcs.join(" "),
                bounds.join(" ")
            )
        }
    }
}

fn rgb_ops(c: Color) -> String {
    format!("{} {} {}", fmt_num(c.r), fmt_num(c.g), fmt_num(c.b))
}

fn path_ops(out: &mut String, path: &Path) {
    let mut cur = Vec2::ZERO;
    let mut start = Vec2::ZERO;
    for cmd in path.commands() {
        match *cmd {
            PathCommand::MoveTo(p) => {
                let _ = writeln!(out, "{} {} m", fmt_num(p.x), fmt_num(p.y));
                cur = p;
                start = p;
            }
            PathCommand::LineTo(p) => {
                let _ = writeln!(out, "{} {} l", fmt_num(p.x), fmt_num(p.y));
                cur = p;
            }
            PathCommand::QuadTo(c, p) => {
                let (c1, c2, p3) = quad_to_cubic(cur, c, p);
                cubic_ops(out, c1, c2, p3);
                cur = p;
            }
            PathCommand::CubicTo(c1, c2, p) => {
                cubic_ops(out, c1, c2, p);
                cur = p;
            }
            PathCommand::Close => {
                out.push_str("h\n");
                cur = start;
            }
        }
    }
}

fn cubic_ops(out: &mut String, c1: Vec2, c2: Vec2, p: Vec2) {
    let _ = writeln!(
        out,
        "{} {} {} {} {} {} c",
        fmt_num(c1.x),
        fmt_num(c1.y),
        fmt_num(c2.x),
        fmt_num(c2.y),
        fmt_num(p.x),
        fmt_num(p.y)
    );
}

fn polygon_ops(out: &mut String, poly: &[Vec2]) {
    for (i, p) in poly.iter().enumerate() {
        let op = if i == 0 { "m" } else { "l" };
        let _ = writeln!(out, "{} {} {op}", fmt_num(p.x), fmt_num(p.y));
    }
    out.push_str("h\n");
}

/// Opening of a page's content stream. It flips y so user space matches the y-down
/// convention of the other backends, and its `q` is closed when the page ends.
fn page_header(height: f32) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "q 1 0 0 -1 0 {} cm", fmt_num(height));
    s
}

/// Fixed-precision number formatting with trailing zeros removed. `-0` becomes `0`.
pub fn fmt_num(v: f32) -> String {
    let mut s = format!("{:.*}", PRECISION, v);
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    if s == "-0" {
        s = "0".to_string();
    }
    s
}

/// Straight-alpha `[r, g, b, a]` in `0..=1` for an 8-bit pixel.
fn straight_f32(p: Rgba8) -> [f32; 4] {
    [
        f32::from(p.r) / 255.0,
        f32::from(p.g) / 255.0,
        f32::from(p.b) / 255.0,
        f32::from(p.a) / 255.0,
    ]
}

/// The pixels of a surface as straight `[r, g, b, a]` in row-major order.
fn surface_pixels<'s>(s: &'s Surface<'_, Rgba8>) -> impl Iterator<Item = [f32; 4]> + 's {
    (0..s.height()).flat_map(move |y| (0..s.width()).map(move |x| straight_f32(s.get_pixel(x, y))))
}

impl PdfImage {
    /// Builds an image from straight-alpha pixels, one per pixel in row-major order.
    fn from_straight(width: u32, height: u32, pixels: impl Iterator<Item = [f32; 4]>) -> Self {
        let n = (width as usize) * (height as usize);
        let mut rgb = Vec::with_capacity(n * 3);
        let mut alpha = Vec::with_capacity(n);
        for p in pixels {
            rgb.extend(p[..3].iter().map(|&c| to_byte(c)));
            alpha.push(to_byte(p[3]));
        }
        PdfImage {
            width,
            height,
            rgb,
            alpha,
        }
    }
}

/// The object number of form `index`. Forms follow the pattern objects.
fn form_object_number(page_count: usize, images: usize, patterns: usize, index: usize) -> usize {
    3 + 2 * page_count + 2 * images + patterns + index
}

/// The object number of soft mask `index`. Masks come after the forms.
fn mask_object_number(
    page_count: usize,
    images: usize,
    patterns: usize,
    forms: usize,
    index: usize,
) -> usize {
    3 + 2 * page_count + 2 * images + patterns + forms + index
}

/// The object number of pattern `index`. Patterns follow the image objects, which take two
/// numbers each.
fn pattern_object_number(page_count: usize, images: usize, index: usize) -> usize {
    3 + 2 * page_count + 2 * images + index
}

/// The object number of image `index`. Pages take objects 3 onward, two per page, so images
/// start after them. Each image takes two numbers: the image and its alpha mask.
fn image_object_number(page_count: usize, index: usize) -> usize {
    3 + 2 * page_count + 2 * index
}

/// A stream object with binary data, compressed with `FlateDecode`. `dict` is the dictionary
/// without its closing `>>`.
fn binary_stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let packed = tpt_raster::codec::deflate::zlib_compress(data);
    let mut out = format!(
        "{dict} /Filter /FlateDecode /Length {} >>\nstream\n",
        packed.len()
    )
    .into_bytes();
    out.extend_from_slice(&packed);
    out.extend_from_slice(b"\nendstream");
    out
}

/// A unit-range value as an 8-bit sample.
fn to_byte(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

/// The PDF name of a blend mode (`/BM`). `Normal` is written as `/Normal`.
fn pdf_blend_name(mode: BlendMode) -> &'static str {
    match mode {
        BlendMode::Normal => "Normal",
        BlendMode::Multiply => "Multiply",
        BlendMode::Screen => "Screen",
        BlendMode::Overlay => "Overlay",
        BlendMode::Darken => "Darken",
        BlendMode::Lighten => "Lighten",
        BlendMode::Difference => "Difference",
        BlendMode::Exclusion => "Exclusion",
        BlendMode::Hue => "Hue",
        BlendMode::Saturation => "Saturation",
        BlendMode::Color => "Color",
        BlendMode::Luminosity => "Luminosity",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_trimmed() {
        assert_eq!(fmt_num(2.0), "2");
        assert_eq!(fmt_num(-0.25), "-0.25");
    }

    #[test]
    fn two_stop_gradient_uses_type2_function() {
        let stops = [
            Stop {
                offset: 0.0,
                color: Color::BLACK,
            },
            Stop {
                offset: 1.0,
                color: Color::WHITE,
            },
        ];
        let f = stop_function(&prepare_stops(&stops, ColorSpace::Srgb));
        assert!(f.contains("/FunctionType 2"));
        assert!(!f.contains("/FunctionType 3"));
    }

    fn translucent_stops() -> Vec<Stop> {
        vec![
            Stop {
                offset: 0.0,
                color: Color::rgba(1.0, 0.0, 0.0, 0.0),
            },
            Stop {
                offset: 1.0,
                color: Color::rgba(0.0, 0.0, 1.0, 1.0),
            },
        ]
    }

    fn translucent_linear(spread: SpreadMode) -> Paint {
        Paint::LinearGradient {
            start: Vec2::new(0.0, 0.0),
            end: Vec2::new(60.0, 0.0),
            stops: translucent_stops(),
            spread,
            space: ColorSpace::Srgb,
        }
    }

    fn square_path() -> Path {
        let mut b = tpt_canvas::PathBuilder::new();
        b.rect(0.0, 0.0, 60.0, 60.0);
        b.build()
    }

    #[test]
    fn glyph_runs_with_a_glyph_source_are_drawn_as_outline_paths() {
        use tpt_canvas::{Context, GlyphSource, PositionedGlyph, ShapedRun, Vec2};

        struct Square;
        impl GlyphSource for Square {
            fn units_per_em(&self, _font_id: u32) -> Option<f32> {
                Some(100.0)
            }
            fn outline(&self, _font_id: u32, _glyph: u32) -> Option<tpt_canvas::Path> {
                Some(square_path())
            }
        }

        let mut run = ShapedRun::new(0, 20.0);
        run.glyphs.push(PositionedGlyph {
            id: 1,
            pos: Vec2::new(10.0, 40.0),
        });
        let mut ctx = Context::new(PdfBackend::new(64.0, 64.0));
        ctx.set_glyph_source(Box::new(Square));
        ctx.draw_glyphs(&run);
        let pdf = ctx.into_backend();
        assert_eq!(pdf.unsupported(), 0);
        let text = String::from_utf8_lossy(&pdf.finish()).into_owned();
        assert!(!text.contains("glyph run without outlines"), "{text}");
    }

    #[test]
    fn a_glyph_run_without_outlines_is_counted_and_noted() {
        use tpt_canvas::{Paint, ShapedRun};
        let run = ShapedRun::new(0, 20.0);
        let mut pdf = PdfBackend::new(64.0, 64.0);
        pdf.draw_glyphs(&run, &Paint::solid(tpt_canvas::Color::BLACK));
        assert_eq!(pdf.unsupported(), 1);
        let text = String::from_utf8_lossy(&pdf.finish()).into_owned();
        assert!(text.contains("glyph run without outlines"), "{text}");
    }

    #[test]
    fn translucent_gradient_is_drawn_through_a_luminosity_mask() {
        let mut pdf = PdfBackend::new(64.0, 64.0);
        pdf.fill_path(
            &square_path(),
            &translucent_linear(SpreadMode::Pad),
            FillRule::NonZero,
        );
        assert_eq!(pdf.unsupported(), 0, "per-stop alpha is drawn now");
        let text = String::from_utf8_lossy(&pdf.finish()).into_owned();
        assert!(
            text.contains("/SMask << /S /Luminosity /G "),
            "the state names a mask"
        );
        assert!(
            text.contains("/Subtype /Form /BBox"),
            "the mask is a form object"
        );
        assert!(!text.contains("@M"), "every mask placeholder is replaced");
    }

    #[test]
    fn repeated_translucent_linear_gradient_is_masked_too() {
        let mut pdf = PdfBackend::new(64.0, 64.0);
        pdf.fill_path(
            &square_path(),
            &translucent_linear(SpreadMode::Repeat),
            FillRule::NonZero,
        );
        assert_eq!(pdf.unsupported(), 0);
        let text = String::from_utf8_lossy(&pdf.finish()).into_owned();
        assert!(text.contains("/S /Luminosity"));
    }

    #[test]
    fn translucent_radial_repeat_is_counted_once() {
        let mut pdf = PdfBackend::new(64.0, 64.0);
        let paint = Paint::RadialGradient {
            center: Vec2::new(30.0, 30.0),
            radius: 20.0,
            stops: translucent_stops(),
            spread: SpreadMode::Repeat,
            space: ColorSpace::Srgb,
        };
        pdf.fill_path(&square_path(), &paint, FillRule::NonZero);
        assert_eq!(pdf.unsupported(), 1);
    }

    #[test]
    fn opaque_gradient_has_no_mask() {
        let mut pdf = PdfBackend::new(64.0, 64.0);
        let stops = vec![
            Stop {
                offset: 0.0,
                color: Color::rgb(1.0, 0.0, 0.0),
            },
            Stop {
                offset: 1.0,
                color: Color::rgb(0.0, 0.0, 1.0),
            },
        ];
        let paint = Paint::LinearGradient {
            start: Vec2::new(0.0, 0.0),
            end: Vec2::new(60.0, 0.0),
            stops,
            spread: SpreadMode::Pad,
            space: ColorSpace::Srgb,
        };
        pdf.fill_path(&square_path(), &paint, FillRule::NonZero);
        let text = String::from_utf8_lossy(&pdf.finish()).into_owned();
        assert!(!text.contains("/Luminosity"));
        assert!(text.contains("/SMask /None"), "states clear any mask");
    }

    #[test]
    fn multi_stop_gradient_uses_stitching_function() {
        let stops = [
            Stop {
                offset: 0.0,
                color: Color::BLACK,
            },
            Stop {
                offset: 0.5,
                color: Color::WHITE,
            },
            Stop {
                offset: 1.0,
                color: Color::BLACK,
            },
        ];
        let f = stop_function(&prepare_stops(&stops, ColorSpace::Srgb));
        assert!(f.contains("/FunctionType 3"));
        assert!(f.contains("/Bounds [0.5]"));
    }
}

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme_examples {}
