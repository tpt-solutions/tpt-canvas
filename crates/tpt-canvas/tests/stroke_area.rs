//! Stroke outline areas. Each outline is filled with `tpt-raster` and the coverage summed.
//!
//! Integration test on purpose: `tpt-raster` depends on `tpt-canvas`, so a unit test could not
//! use it without linking two copies of the crate.

use tpt_canvas::prelude::*;
use tpt_canvas::stroke::stroke_outline;
use tpt_canvas::FlattenedPath;
use tpt_raster::colour::ColorSpaceId;
use tpt_raster::pixel::Rgba32F;
use tpt_raster::Surface;

fn line(a: Vec2, b: Vec2) -> FlattenedPath {
    let mut pb = PathBuilder::new();
    pb.move_to(a.x, a.y);
    pb.line_to(b.x, b.y);
    pb.build().flatten(0.01)
}

/// Area of the union of `polys` (nonzero rule), measured by filling them on a `tpt-raster` surface.
fn union_area(polys: &[Vec<Vec2>], w: u32, h: u32) -> f32 {
    let mut pb = PathBuilder::new();
    for poly in polys {
        let mut pts = poly.iter();
        if let Some(first) = pts.next() {
            pb.move_to(first.x, first.y);
            for p in pts {
                pb.line_to(p.x, p.y);
            }
            pb.close();
        }
    }
    let surface = Surface::<Rgba32F>::new(w, h, ColorSpaceId::Srgb).expect("test size fits");
    let mut ctx = Context::new(surface);
    ctx.set_fill_paint(Paint::solid(named::BLACK));
    ctx.fill_path(&pb.build());
    ctx.into_backend()
        .premultiplied_pixels()
        .iter()
        .map(|px| px[3])
        .sum()
}

fn shift(polys: &[Vec<Vec2>], d: Vec2) -> Vec<Vec<Vec2>> {
    polys
        .iter()
        .map(|p| p.iter().map(|q| *q + d).collect())
        .collect()
}

#[test]
fn butt_line_is_a_rectangle() {
    let style = StrokeStyle {
        width: 2.0,
        ..StrokeStyle::default()
    };
    let out = stroke_outline(
        &line(Vec2::new(0.0, 0.0), Vec2::new(10.0, 0.0)),
        &style,
        0.01,
    );
    assert_eq!(out.len(), 1);
    let shifted = shift(&out, Vec2::new(0.0, 2.0));
    assert!((union_area(&shifted, 12, 4) - 20.0).abs() < 0.05);
}

#[test]
fn square_caps_extend_by_half_width() {
    let style = StrokeStyle {
        width: 2.0,
        cap: LineCap::Square,
        ..StrokeStyle::default()
    };
    let out = stroke_outline(
        &line(Vec2::new(0.0, 0.0), Vec2::new(10.0, 0.0)),
        &style,
        0.01,
    );
    // Caps are on the sides of the x-range; shift the line so both caps are on-canvas.
    let shifted = shift(&out, Vec2::new(2.0, 4.0));
    assert!((union_area(&shifted, 16, 10) - 24.0).abs() < 0.05);
}

#[test]
fn dashes_split_length_evenly() {
    // Length 10 with on=2, off=2 gives on-pieces [0,2], [4,6], [8,10].
    let style = StrokeStyle {
        width: 1.0,
        dash: vec![2.0, 2.0],
        ..StrokeStyle::default()
    };
    let out = stroke_outline(
        &line(Vec2::new(0.0, 0.0), Vec2::new(10.0, 0.0)),
        &style,
        0.01,
    );
    assert_eq!(out.len(), 3);
    let shifted = shift(&out, Vec2::new(0.0, 2.0));
    assert!((union_area(&shifted, 12, 6) - 6.0).abs() < 0.05);
}

#[test]
fn miter_join_on_right_angle_fills_outer_corner() {
    let mut pb = PathBuilder::new();
    pb.move_to(2.0, 2.0);
    pb.line_to(12.0, 2.0);
    pb.line_to(12.0, 12.0);
    let flat = pb.build().flatten(0.01);
    let style = StrokeStyle {
        width: 2.0,
        ..StrokeStyle::default()
    };
    let out = stroke_outline(&flat, &style, 0.01);
    // Two 10x2 bars overlapping in a 1x1 square, plus the 1x1 outer miter square.
    let area = union_area(&out, 16, 16);
    assert!((area - 40.0).abs() < 0.1, "area = {area}");
}

#[test]
fn bevel_join_drops_the_miter_corner() {
    let mut pb = PathBuilder::new();
    pb.move_to(2.0, 2.0);
    pb.line_to(12.0, 2.0);
    pb.line_to(12.0, 12.0);
    let flat = pb.build().flatten(0.01);
    let style = StrokeStyle {
        width: 2.0,
        join: LineJoin::Bevel,
        ..StrokeStyle::default()
    };
    let area = union_area(&stroke_outline(&flat, &style, 0.01), 16, 16);
    // Bevel removes the half-unit triangle the miter would have added.
    assert!((area - 39.5).abs() < 0.1, "area = {area}");
}
