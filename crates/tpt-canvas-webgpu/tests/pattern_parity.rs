//! Pattern fills on the WebGPU reference executor must match the raster backend. The shapes sit
//! on whole pixels, so coverage is exact on both and the pixels can be compared tightly.

use tpt_canvas::{Affine2, CanvasBackend, FillRule, ImageId, Paint, Path, PathBuilder};
use tpt_raster::colour::ColorSpaceId;
use tpt_raster::pixel::Rgba32F;
use tpt_raster::Surface;

fn raster_surface(width: u32, height: u32) -> Surface<'static, Rgba32F> {
    Surface::<Rgba32F>::new(width, height, ColorSpaceId::Srgb).expect("test size fits")
}

/// Builds an 8-bit RGBA image as a straight-alpha float surface.
fn surface_from_rgba8(width: u32, height: u32, rgba: &[u8]) -> Surface<'static, Rgba32F> {
    assert_eq!(rgba.len(), (width * height * 4) as usize);
    let mut s = raster_surface(width, height);
    for (i, p) in rgba.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (i as u32 % width, i as u32 / width);
        let c = |v: u8| f32::from(v) / 255.0;
        s.set_pixel(
            x,
            y,
            Rgba32F {
                r: c(p[0]),
                g: c(p[1]),
                b: c(p[2]),
                a: c(p[3]),
            },
        );
    }
    s
}
use tpt_canvas_webgpu::reference::execute;
use tpt_canvas_webgpu::WebGpuBackend;

const W: u32 = 40;
const H: u32 = 40;

fn tile() -> Surface<'static, Rgba32F> {
    // A 3 by 2 image with translucent pixels, so the alpha path is exercised too.
    let rgba = [
        255, 0, 0, 255, 0, 255, 0, 128, 0, 0, 255, 255, //
        255, 255, 0, 64, 255, 0, 255, 255, 0, 255, 255, 255,
    ];
    surface_from_rgba8(3, 2, &rgba)
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Path {
    let mut b = PathBuilder::new();
    b.rect(x, y, w, h);
    b.build()
}

fn paint(transform: Affine2) -> Paint {
    Paint::Pattern {
        image: ImageId(4),
        transform,
    }
}

fn assert_same(name: &str, transform: Affine2) {
    let image = tile();
    let mut raster = raster_surface(W, H);
    raster.add_image(ImageId(4), tile());
    raster.fill_path(
        &rect(4.0, 4.0, 32.0, 32.0),
        &paint(transform),
        FillRule::NonZero,
    );
    let want = raster.premultiplied_pixels();

    let mut gpu = WebGpuBackend::new(W, H);
    assert!(gpu.add_image(
        ImageId(4),
        image.width(),
        image.height(),
        image.premultiplied_pixels()
    ));
    gpu.fill_path(
        &rect(4.0, 4.0, 32.0, 32.0),
        &paint(transform),
        FillRule::NonZero,
    );
    assert_eq!(
        gpu.draw_list().unsupported,
        0,
        "{name}: a registered pattern is drawn"
    );
    let got = execute(gpu.draw_list()).data;

    for (i, (w, g)) in want.iter().zip(&got).enumerate() {
        for c in 0..4 {
            assert!(
                (w[c] - g[c]).abs() < 1e-4,
                "{name} pixel {i} channel {c}: raster {w:?}, reference {g:?}"
            );
        }
    }
}

#[test]
fn scaled_pattern_matches_the_raster_backend() {
    assert_same("scale 6", Affine2::scale(6.0, 6.0));
}

#[test]
fn rotated_and_offset_pattern_matches_the_raster_backend() {
    let t = Affine2::translate(3.0, 5.0) * Affine2::rotate(0.4) * Affine2::scale(5.0, 5.0);
    assert_same("rotated", t);
}

#[test]
fn unregistered_pattern_is_counted_and_draws_nothing() {
    let mut gpu = WebGpuBackend::new(W, H);
    gpu.fill_path(
        &rect(0.0, 0.0, 8.0, 8.0),
        &paint(Affine2::IDENTITY),
        FillRule::NonZero,
    );
    assert_eq!(gpu.draw_list().unsupported, 1);
    assert!(gpu.draw_list().commands.is_empty());
}

#[test]
fn a_pixel_count_that_does_not_match_is_refused() {
    let mut gpu = WebGpuBackend::new(W, H);
    assert!(!gpu.add_image(ImageId(1), 2, 2, vec![[0.0; 4]; 3]));
    assert!(gpu.draw_list().images.is_empty());
}

fn assert_image_same(name: &str, src: tpt_canvas::Rect, dst: tpt_canvas::Rect) {
    use tpt_canvas::ImageRef;
    let image = tile();
    let r = ImageRef {
        id: ImageId(4),
        width: image.width(),
        height: image.height(),
    };
    let mut raster = raster_surface(W, H);
    raster.add_image(ImageId(4), tile());
    raster.draw_image(&r, src, dst);
    let want = raster.premultiplied_pixels();

    let mut gpu = WebGpuBackend::new(W, H);
    assert!(gpu.add_image(
        ImageId(4),
        image.width(),
        image.height(),
        image.premultiplied_pixels()
    ));
    gpu.draw_image(&r, src, dst);
    assert_eq!(
        gpu.draw_list().unsupported,
        0,
        "{name}: a registered image is drawn"
    );
    let got = execute(gpu.draw_list()).data;

    for (i, (w, g)) in want.iter().zip(&got).enumerate() {
        for c in 0..4 {
            assert!(
                (w[c] - g[c]).abs() < 1e-4,
                "{name} pixel {i} channel {c}: raster {w:?}, reference {g:?}"
            );
        }
    }
}

#[test]
fn stretched_image_matches_the_raster_backend() {
    use tpt_canvas::Rect;
    assert_image_same(
        "stretched",
        Rect {
            x: 0.0,
            y: 0.0,
            w: 3.0,
            h: 2.0,
        },
        Rect {
            x: 4.0,
            y: 4.0,
            w: 32.0,
            h: 32.0,
        },
    );
}

#[test]
fn cropped_image_matches_the_raster_backend() {
    use tpt_canvas::Rect;
    assert_image_same(
        "cropped",
        Rect {
            x: 1.0,
            y: 0.0,
            w: 2.0,
            h: 2.0,
        },
        Rect {
            x: 4.0,
            y: 8.0,
            w: 24.0,
            h: 20.0,
        },
    );
}

#[test]
fn unregistered_draw_image_is_counted() {
    use tpt_canvas::{ImageRef, Rect};
    let mut gpu = WebGpuBackend::new(W, H);
    gpu.draw_image(
        &ImageRef {
            id: ImageId(9),
            width: 3,
            height: 2,
        },
        Rect {
            x: 0.0,
            y: 0.0,
            w: 3.0,
            h: 2.0,
        },
        Rect {
            x: 0.0,
            y: 0.0,
            w: 8.0,
            h: 8.0,
        },
    );
    assert_eq!(gpu.draw_list().unsupported, 1);
    assert!(gpu.draw_list().commands.is_empty());
}

#[test]
fn source_past_the_image_edge_clamps_like_the_raster_backend() {
    use tpt_canvas::Rect;
    assert_image_same(
        "past the edge",
        Rect {
            x: 0.0,
            y: 0.0,
            w: 5.0,
            h: 2.0,
        },
        Rect {
            x: 4.0,
            y: 4.0,
            w: 32.0,
            h: 32.0,
        },
    );
}
