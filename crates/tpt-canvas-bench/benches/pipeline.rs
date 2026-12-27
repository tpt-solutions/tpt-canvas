//! Benchmarks for the stages of the drawing pipeline. Run with `cargo bench -p tpt-canvas-bench`.

use tpt_benchmark::{black_box, tpt_bench, tpt_bench_group, Bencher};
use tpt_canvas::prelude::*;
use tpt_canvas::stroke::stroke_outline;
use tpt_canvas::tessellate::ear_clip;
use tpt_raster::colour::ColorSpaceId;
use tpt_raster::pixel::Rgba32F;
use tpt_raster::Surface;

/// A closed star with `n` points, so the curve work scales with `n`.
fn star(n: usize) -> Path {
    let mut b = PathBuilder::new();
    for i in 0..n * 2 {
        let r = if i % 2 == 0 { 100.0 } else { 40.0 };
        let a = i as f32 * core::f32::consts::PI / n as f32;
        let (x, y) = (128.0 + r * libm::cosf(a), 128.0 + r * libm::sinf(a));
        if i == 0 {
            b.move_to(x, y);
        } else {
            b.line_to(x, y);
        }
    }
    b.close();
    b.build()
}

/// A circle built from curves, so flattening has real work to do.
fn curved() -> Path {
    let mut b = PathBuilder::new();
    b.circle(128.0, 128.0, 100.0);
    b.build()
}

#[tpt_bench_group]
mod flatten {
    use super::*;

    #[tpt_bench]
    fn circle_tol_0_01(b: &mut Bencher) {
        let path = curved();
        b.iter(|| black_box(path.flatten(0.01)));
    }
}

#[tpt_bench_group]
mod stroke {
    use super::*;

    #[tpt_bench]
    fn star32_dashed(b: &mut Bencher) {
        let flat = star(32).flatten(0.01);
        let style = StrokeStyle {
            width: 4.0,
            dash: vec![6.0, 3.0],
            ..StrokeStyle::default()
        };
        b.iter(|| black_box(stroke_outline(&flat, &style, 0.01)));
    }
}

#[tpt_bench_group]
mod tessellate {
    use super::*;

    #[tpt_bench]
    fn ear_clip_star64(b: &mut Bencher) {
        let ring: Vec<Vec2> = star(64)
            .flatten(0.01)
            .polylines
            .into_iter()
            .flat_map(|p| p.points)
            .collect();
        b.iter(|| black_box(ear_clip(&ring, &[])));
    }
}

#[tpt_bench_group]
mod raster {
    use super::*;

    #[tpt_bench]
    fn fill_star32_256(b: &mut Bencher) {
        let path = star(32);
        let paint = Paint::solid(named::BLUE);
        b.iter(|| {
            let mut ctx =
                Context::new(Surface::<Rgba32F>::new(256, 256, ColorSpaceId::Srgb).unwrap());
            ctx.set_fill_paint(paint.clone());
            ctx.fill_path(&path);
            black_box(ctx.into_backend())
        });
    }
}

tpt_benchmark::main!(flatten, stroke, tessellate, raster);
