# Changelog

## Unreleased

### Removed (raster stand-in)
- `tpt_canvas::raster` (`Rasterizer`, `ScanlineRasterizer`, `Coverage`) is deleted. `tpt-raster`
  depends on `tpt-canvas`, so the canvas cannot use it. Its three unit tests go with the module.
- The five stroke-area unit tests moved to `tests/stroke_area.rs`. They fill each outline with
  `tpt-raster` (a dev-dependency) and sum the coverage. Integration test, so the crate is linked once.

### Decided
- `tpt_canvas::text::StrokeFont` stays as tpt-canvas's own test font. It is not a stand-in for
  tpt-text (decision 2026-12-31).

### Changed (testkit stand-in replaced by tpt-testkit)
- The `tpt_canvas::testkit` module and the `testkit` feature are gone. The production crate no
  longer carries a test harness (spec §7.14 rule 6). Tests and the snapshot helper use
  `tpt-testkit`, pinned at `56c599e4236fe8267bfc1a20fe7cfba23014ed89`.
- Breaking for downstream code: `tpt_canvas::testkit::{Rng, fuzz, check_golden}` are removed.
  Use `tpt_testkit::fuzz::Rng` and `tpt_testkit::golden::{check_text, check_bytes, update_requested}`.
- `tpt-testkit`'s `Rng` is xorshift64* and its `fuzz` is a module, so seeded test inputs differ from
  the old SplitMix64 stub. The `range` and `index` helpers the tests used are re-implemented in each
  test file (test-only).
- Golden fixtures: `scene.svg` is unchanged (text). `scene.pdf` and the snapshot `solid_rect.rgba`
  now use the testkit binary format (hex in JSON). Their decoded bytes match the old files exactly.
  The snapshot test's mismatch assertion now checks `mismatch`, the testkit wording.

### Changed (math stand-in replaced by tpt-math)
- `tpt_canvas::math` (`Vec2`, `Affine2`) now runs its arithmetic on `tpt-math-linalg-fixed`
  (`Vector2`, `Matrix3`), pinned to `tpt-math` at `b6eda3ad80dba339a54bdfc1e2e7ea6126706375`.
  Public names and fields are unchanged. `Rect` stays local: `tpt-math` has no rect type.
- `Affine2::invert` keeps the `|det| <= 1e-12` singularity test and inverts with zero pivot
  tolerance, so small valid pivots are not rejected.
- The crate's `[dependencies]` gain `tpt-math-linalg-fixed` (`default-features = false`, no_std).

### Changed (templates)
- The cargo-generate templates live in `.templates/`, not `templates/`. Their `Cargo.toml` files hold
  `{{project-name}}` placeholders, which are not valid package names. Cargo reads every manifest in a
  git checkout, so the placeholders broke every build that fetched tpt-canvas by git. Cargo skips
  hidden directories, so the placeholders no longer cause errors. `templates/README.md` explains how
  to generate a project from them.

### Changed (raster backend moves to tpt-raster)
- The raster backend is `tpt-raster`, a sibling repo. The workspace crates that drew with
  `tpt-canvas-raster` now use it: `tpt-canvas-svg` and `tpt-canvas-pdf` (their image stores), the
  snapshot, diff, playground, facade (`raster` feature), gallery, bench, text and WebGPU tests.
- Breaking: `SvgBackend::add_image` and `PdfBackend::add_image` take `Surface<'static, Rgba8>`
  from `tpt-raster` instead of `Pixmap`. Images decode with
  `tpt_raster::codec::png::decode_rgba8` and encode with `tpt_raster::codec::png::encode_surface`.
- Workspace `rust-version` is now 1.95, the MSRV that `tpt-raster` requires.
- Raster blurs use three box passes with the widths of `tpt_canvas::blur::box_radii`, as the
  WebGPU reference does. They were a true Gaussian, which differed by up to 0.03 per channel.
- Raster `draw_image` past the source edge repeats the edge pixel, as the other backends do.
  The raster backend used to skip those pixels.
- `tpt-canvas-raster` is removed. Its job is done by `tpt-raster`.

### Added (tpt-canvas-text)
- New crate `tpt-canvas-text`: real text from [tpt-text](https://github.com/tpt-solutions/tpt-text), pinned to commit `dc8f578`. `TextRuns::from_layout` converts a tpt-text paragraph layout into `ShapedRun`s, placed as tpt-text's own SVG output places them. `TextRuns::glyph_source` answers outline requests through `GlyphSource`, with outlines flipped to y up. `TextRuns::draw` installs the source and draws every run, so raster and WebGPU both draw real fonts.
- tpt-text is not on crates.io, so the crate is not published. The swap guide and the TODO say so.
- Tests: one run holds every glyph of a line, glyphs advance left to right on one baseline, outlines are y up with capitals above the baseline, a space has no outline, wrapped text takes more lines, text lands inside its layout box on raster, and the WebGPU reference's ink matches raster's within 5%. On the local GPU, shaped text matches the reference. Negating the outline flip, in every segment, fails two tests.
- The test font is Noto Sans Regular, under the SIL Open Font License, with its licence and notice vendored under `tests/fonts/`.

### Added (PDF gradient alpha)
- Per-stop alpha on PDF gradients. PDF shadings ignore alpha, so a translucent gradient gets a luminosity soft mask: a transparency-group form whose shadings paint each stop's alpha as grey, with the same geometry and repeat tiles as the colour shading. The colour shading's ExtGState names the mask. Radial gradients with Pad and linear gradients with Repeat or Reflect are both covered.
- Every ExtGState now names its soft mask, with `/SMask /None` when it has none, as blend modes already do. The golden scene PDF changed by those two entries and was regenerated.
- A translucent radial gradient with a repeat spread is still counted once, as before.
- Tests: a translucent gradient draws through a mask with nothing counted, a repeated one is masked too, an opaque gradient has no mask, and a translucent radial repeat is counted once. PyMuPDF renders a padded and a repeated translucent ramp to the analytic values within 0.025. MuPDF samples about half a pixel off the centre, so the ramp reads about 0.01 low.

### Added (WebGPU glyph runs)
- Glyph runs were already drawn on WebGPU through a `GlyphSource`: `Context::draw_glyphs` turns each glyph into a fill before any backend sees it. The WebGPU module doc and the TODO still said glyph runs were unsupported, and they are corrected. A run with no source is counted, as on every backend.
- Tests: a square-glyph run matches raster to within 0.001. The built-in `StrokeFont` draws on WebGPU with nothing counted. A run with no source is counted once, as on raster. On the local GPU, a glyph run matches the reference.

### Added (WebGPU blur)
- Blurred shadows on WebGPU. `fill_path_blurred` records a `BlurredFill`: the shape is drawn into a mask as white coverage, the mask is blurred by three box passes, and the paint is covered where the blurred mask and the clip allow. Blend modes apply as they do to fills. The passes use the radii raster uses, computed from sigma in device pixels.
- `box_radii` moved from the raster crate into `tpt_canvas::blur`, so both backends pick the same widths. The raster blur calls it unchanged.
- The reference executor runs the same passes on the CPU: each pass is a horizontal box then a vertical box over the whole canvas, with zero outside.
- Precision: the GPU mask is 8 bits per channel, so each pass rounds. Parity with the reference stays within the 0.02 channel tolerance, and the reference stays within 0.01 of raster, which rounds each blur as well.
- Tests: a blurred square matches raster to within 0.01, keeps its mass away from the edges, reaches exactly its radius, is symmetric, is cut by a clip after the blur, and is an ordinary fill at zero sigma. Its radii follow the transform's scale. On the local GPU, a blurred rect, a blurred even-odd star, and a blurred shadow under a transform, a clip and a blend all match the reference. Dividing the blur by `2r + 2` in the shader, or dropping the mask from the paint, each fails all three GPU tests.

### Added (playground)
- `tpt-canvas-playground`: a small scene language (`rect`, `circle`, `text`, colours, shadows, blend modes, transforms) parsed with line-numbered errors and drawn into any `Context`. Its wasm entry point `draw_script` draws onto a canvas through the Canvas2D backend.
- `docs/playground/index.html` is a static page with an editor. `just playground` builds its wasm module into `docs/playground/pkg/`, which is git-ignored.

### Added (docs)
- `docs/migration-tiny-skia.md`: maps tiny-skia 0.12 onto tpt-canvas. Its snippets, and the claims about tiny-skia's API, were compiled and run in a scratch project against the real crate.

### Added (text labels)
- `tpt_canvas::text::StrokeFont`: a built-in stroke font for digits, capitals (lowercase maps to them) and a few symbols. It is a `GlyphSource`, so labels go through `draw_glyphs` on every backend. `StrokeFont::layout` and `StrokeFont::width` lay out a string. The `labels` example renders it.

### Added (pattern paints)
- `Paint::Pattern` works on SVG, PDF and Canvas2D, as well as raster. The image repeats in its own pixel space, and the paint's transform maps that space into user space, as on raster. SVG writes a `<pattern>`. PDF writes a tiling pattern whose matrix carries the page's y flip, and patterns belong to the page they are used on. Canvas2D fills in image space through the inverse transform and a canvas pattern. Pattern strokes clip to the stroke outline. An unregistered image is counted. WebGPU still counts pattern paints.

### Added (image drawing)
- Canvas2D `add_image(id, width, height, rgba)` copies pixels into an offscreen canvas once, and `draw_image` calls `drawImage` with nearest-neighbour smoothing. Checked in headless Chrome.
- `draw_image` works on PDF and SVG. Each backend has `add_image(id, Pixmap)`. A draw crops the source rectangle to whole pixels and places it at the destination. SVG embeds the crop as a PNG data URI with `image-rendering="pixelated"`, and PDF embeds it as an image XObject. An unregistered image is counted. WebGPU still counts image draws. Canvas2D draws them through an offscreen canvas per image, and a browser test checks the output.
- The PDF blurred-shadow code and `draw_image` now share one image path, `place_image`.

### Added (PDF group opacity)
- push_layer and pop_layer on PDF: the layer's content becomes a transparency-group form XObject, painted once with the layer's alpha (and blend mode, when set). Overlaps inside a layer are not faded twice. PyMuPDF confirms it: inside a half-alpha layer the overlap reads (255,129,129), the same as a single shape, where ungrouped alpha gives (255,64,64). Canvas2D and WebGPU still count the call.

### Added (display diff)
- `tpt_canvas::display::diff`: `diff` compares two display lists op by op. It returns the longest common subsequence as same, removed and added steps. It refuses lists whose table would exceed 16 M cells. The `display_diff` example shows a changed shape as a removal and an addition.

### Added (WebGPU group opacity)
- push_layer and pop_layer on WebGPU are commands: BeginGroup opens a group and EndGroup{alpha} closes it. The reference executor keeps a stack of transparent layers, with the canvas at the bottom, and composites a closed group source-over, scaled by its alpha. A group left open at the end is composited at full alpha.
- The GPU adapter gives each group its own texture. A BeginGroup pass clears it, fills and blends inside the group draw into it, and EndGroup runs a composite pass that samples it, scales it by the alpha in a uniform, and blends it onto the layer below. The stencil is cleared by that pass, so a clip stays inside its group.
- Tests: overlaps, nested groups and a clipped group match the expected values on the reference. On the local GPU, group opacity, nested groups and a group under a clip with a blend match the reference. Making the composite ignore the alpha in the shader fails all three GPU group tests.
- The WebGPU group texture needs COPY_SRC, since a blended fill inside a group copies it. Without that, wgpu rejects the pass.

### Added (WebGPU images)
- draw_image on WebGPU is a fill of the destination rectangle, with a pattern whose transform stretches the source onto it. The paint entry carries the source rectangle, outside which the image is transparent rather than repeated. The reference executor and the GPU both clamp at the image's edge, as raster does.
- Tests: stretched and cropped draws match raster on the reference, and a source past the image's edge matches as well. On the local GPU, a drawn image past its edge matches the reference. Making the crop wrap instead of clamp in the shader fails that GPU test.
- WebGPU still counts blur.

### Added (WebGPU pattern paints)
- WebGpuBackend::add_image registers the premultiplied pixels of an image for pattern paints. The reference executor samples it with the same repeat and nearest-neighbour rules as raster. The GPU adapter uploads each image as an Rgba32Float texture, and the paint uniform carries the inverse pattern matrix and the image size. Ordinary fills bind the pattern at binding 2, and blended fills bind it there too, with the canvas copy at 5.
- Tests: the reference matches raster for a scaled and a rotated pattern, and an unregistered image or a wrong pixel count is refused. On the local GPU, a scaled, a rotated and a blended clipped pattern match the reference. Breaking one term of the pattern matrix in the shader fails all three GPU pattern tests.
- draw_image is still counted on WebGPU. Blur and group opacity are too.

### Added (WebGPU blend modes)
- Command::Fill carries its blend mode. The reference executor blends with the W3C formula, and matches the raster backend for all twelve modes. The GPU adapter copies the canvas before a blended fill, and a blend pass reads that copy to compute the result in WGSL. The GPU tests compare every mode, and a blended even-odd fill inside a clip, with the reference, on the local GPU. Changing one mode's index in the adapter makes the blend test fail.
- Blended draws are no longer counted as unsupported on WebGPU. Patterns, images, blur and group opacity are still counted there.

### Added (Canvas2D group opacity)
- push_layer and pop_layer on Canvas2D draw the layer on an offscreen canvas, which is composited when the layer closes with the layer's alpha and the blend mode in force. The backend records the transforms in force, and the layer replays them, because its drawing is in those coordinates. The clips in force are not replayed, since the composite is already under them. Browser tests in Chrome: overlaps in a half-alpha layer are not faded twice, and the layer respects an enclosing clip and transform. A mutation that drops the transform replay fails the transform test.

### Added (scene)
- `tpt_canvas::Scene`: ordered display-list items with `add`, `replace`, `set_visible`, `remove` and `take_dirty`. `render_dirty` erases the dirty area and redraws the items that reach it, clipped. A random-edit test checks it against a full render pixel for pixel. Items must be self-contained, and glyph or image items dirty the whole canvas.

### Added (benchmark gate)
- `scripts/bench_compare.py`, with `just bench-save` and `just bench-check`, fails when a benchmark is more than a threshold slower than a saved criterion baseline. A `bench-regression` CI job compares a pull request with its base, at 50%.

### Added (compression)
- `zlib_compress` (raster crate) is a DEFLATE encoder: greedy LZ77 with a hash chain, written as one fixed-Huffman block. `Pixmap::to_png` and PDF image streams use it, replacing stored blocks. PDF image and mask streams declare `/FlateDecode`.
- The hero PNG went from 288 KB to 21 KB, and PyMuPDF decodes the new file to the same samples as the old one. The hero PDF is 4.9 KB, and its rendering is unchanged.

### Added (PNG decoding)
- `Pixmap::from_png` decodes PNG into a premultiplied pixmap, which then goes to `RasterBackend::add_image` and draws through `draw_image` or as a pattern. The decoder has its own inflate, supports every colour type and bit depth with the five row filters and palette transparency, and checks each chunk's CRC. Interlaced (Adam7) files are decoded too. 16-bit samples keep their high byte.
- Tests use fixtures from Python's zlib (dynamic, stored and fixed Huffman blocks, all filters), and one file written by libpng with its expected bytes computed independently. The pixel formulas were also checked against PyMuPDF.

### Added (templates)
- `templates/`: four cargo-generate templates (`cli-renderer`, `custom-backend`, `chart-library`, `wasm-app`) and a README on using them. Each template was instantiated and built, and its tests run, against the local crates.

### Fixed (PDF blend modes)
- A fill drawn after a blend mode inherited that mode in PDF output, because a state without `/BM` keeps the mode in force. Once any blend mode has been used, every later state names its mode, so a normal fill says `/BM /Normal`. Documents that never blend are byte-identical to before.

### Added (PDF blurred shadows)
- Blurred fills in PDF are rendered by the raster backend at one pixel per user unit and embedded as an uncompressed image with an alpha mask. Regions over 2048 units on a side are counted and skipped. The hero example writes `gallery-out/hero.pdf`, which was checked by rendering it with PyMuPDF.

### Added (blend modes)
- `Context::set_blend_mode(BlendMode)` and `blend_mode()`. Twelve modes: Normal, the eight separable modes (Multiply, Screen, Overlay, Darken, Lighten, Difference, Exclusion) and the four non-separable ones (Hue, Saturation, Color, Luminosity). The mode is saved and restored with `save`/`restore`. It applies to fills and strokes, not to group layers or `clear_rect`.
- New required `CanvasBackend::set_blend_mode`. Raster composites with the W3C formula. SVG writes `mix-blend-mode`, PDF writes `/BM` into its ExtGState (gradients too), and Canvas2D sets `globalCompositeOperation`. Canvas2D is checked in headless Chrome. WebGPU counts blended draws.
- `DrawOp::SetBlendMode` in the display list, encoded as tag 12 with one byte per mode (0 to 11). Older decoders reject this tag.

### Added (SVG blur)
- Blurred shadows are an `feGaussianBlur` filter on SVG, sized to the blur spread.

### Added (shadows)
- Shadows on strokes. An unblurred stroke shadow is the stroke moved by the offset. A blurred one is the stroke outline (flattened at a fixed tolerance) blurred as a fill.
- `Context::set_shadow(Shadow { color, offset, blur })` and `clear_shadow()`. A shadow is drawn under each fill and stroke, and it is saved and restored with the other state.
- New required `CanvasBackend::fill_path_blurred(path, paint, rule, sigma)`. Raster blurs the coverage with three box passes and clips it. SVG and Canvas2D draw it as a filter. PDF embeds it as an image. WebGPU counts the call and draws nothing for it.
- `DrawOp::FillPathBlurred` in the display list, encoded as tag 11. Older decoders reject this tag.

### Added (benchmarks)
- `tpt-canvas-bench`: criterion benchmarks for flatten, stroke, tessellate and raster fill. CI runs them once each (`bench-smoke`).

### Added (testing and tooling)
- `tpt-canvas-snapshot`: `assert_render!(width, height, scene, "name")` renders a scene on the raster backend and compares it byte-exact with `snapshots/<name>.rgba`. Set `TPT_UPDATE_GOLDEN=1` to write goldens.
- `tpt-canvas-diff`: renders one scene on the raster backend and the WebGPU reference executor, and reports coverage mismatches and channel deltas. SVG and PDF are not compared yet.
- `fuzz/` cargo-fuzz targets (`svg_path`, `path_deserialize`) and a nightly workflow in `.github/workflows/fuzz.yml`.
- A `justfile` with the common tasks, and a `cargo-semver-checks` job on pull requests.
- `docs/migration-html-canvas.md`: maps the HTML Canvas API to tpt-canvas.

### Fixed (CI)
- The `no_std` build step named the `tpt-*-stub` crates, which were removed, so it could not pass. It builds `tpt-canvas` now.

### Added (group opacity)
- `Context::push_layer(alpha)` and `Context::pop_layer()` composite everything drawn inside the group as one unit with `alpha`. Overlapping shapes in the group are not double-faded, unlike setting global alpha. `restore` also closes an open layer.
- New required `CanvasBackend::push_layer` and `pop_layer`. Raster composites a real offscreen group. SVG writes `<g opacity>`. Canvas2D, PDF and WebGPU count the call; they cannot composite a group yet.
- `DrawOp::PushLayer` and `DrawOp::PopLayer` (codec tags 9 and 10).
- `Context::pop_layer` only closes a layer that is the latest thing pushed at its save level. It is a no-op otherwise.

### Added (clearing)
- `Context::clear_rect(x, y, w, h)` sets a rectangle back to transparent, like canvas `clearRect`. The fill paint and global alpha do not apply; the transform and clip do.
- New required `CanvasBackend::clear_path` method. Backend authors must implement it. Raster erases covered pixels (partial coverage fades them). Canvas2D uses `destination-out`. SVG, PDF and WebGPU cannot erase, so they count the call in `unsupported()`.
- `DrawOp::ClearPath` in the display list, encoded as tag 8. Older decoders reject this tag, so lists with clears need a current reader.

### Added (CI and project automation)
- `deny.toml` policy for `cargo deny`: permissive licenses only, no unknown registries, no wildcard versions outside the workspace. CI runs it in a `deny` job. The `-sys` name audit stays in the `check` job, because cargo-deny cannot match name patterns.
- CI builds the rustdoc with `RUSTDOCFLAGS=-D warnings`. The doc warnings that failed it are fixed.
- CI runs the gallery examples, checks their PDFs with `qpdf --check`, and uploads the outputs as an artifact.
- CI runs the wgpu parity tests on Mesa's lavapipe software Vulkan driver, so they no longer skip on the runner.
- CI coverage job with `cargo-llvm-cov` that uploads an lcov file.
- Dependabot for cargo and GitHub Actions, with the wgpu and wasm-bindgen stacks grouped.
- Issue templates for bug reports and feature requests.

### Changed (inlined stand-ins)
- The `tpt-math-stub`, `tpt-color-stub`, `tpt-text-stub`, `tpt-raster-stub` and `tpt-testkit-stub` crates are gone. Their code now lives in `tpt-canvas` as the `math`, `color`, `text`, `raster` and `testkit` modules, so the public crates have no unpublished dependencies.
- Import paths change: `tpt_color_stub::X` becomes `tpt_canvas::color::X`, and the same pattern applies to the other four.
- `testkit::check_golden` is behind the new `testkit` feature of `tpt-canvas`, because it needs std.

### Added (follow-up round 2)
- Raster backend draws images: `RasterBackend::add_image` registers pixels (`Pixmap::from_rgba8`), and `draw_image` and `Paint::Pattern` sample them nearest-neighbour. Unregistered images are counted.
- Linear gradients with `Repeat` or `Reflect` are tiled in the PDF backend. Radial spreads and per-stop alpha are still approximated and counted.
- Canvas2D counts gradients with non-pad spreads, which it draws as pad.
- `Path::contains_point` (non-zero and even-odd) and `Path::stroke_contains_point`.
- `Path::from_svg_d` parses SVG path data (all commands, absolute and relative). `SvgPathError` reports the byte offset. The `path!` macro wraps it.
- `Context::set_global_alpha` and `global_alpha`, restored by `restore`. `Paint::with_opacity` does the scaling.
- `PdfBackend::new_page`, for multi-page documents.
- `tpt-gallery` crate (`publish = false`) with examples: `all_backends`, `bar_chart`, `analog_clock`, `pdf_table`, `display_dump`.
- `tpt-canvas-facade` crate with backend feature flags (`publish = false`).
- `CONTRIBUTING.md` and `docs/tour.md`.

### Added (review follow-ups)
- `Context::restore` pops backend clips and transforms in the order they were pushed. Before, all clips were popped before all transforms.
- `unsupported()` on the raster, SVG, PDF and Canvas2D backends counts calls they skip or approximate: pattern paints, glyph runs, images, and PDF gradients with a non-Pad spread or per-stop alpha.
- `Pixmap::to_png()`: dependency-free PNG encoder (8-bit RGBA, stored deflate).
- `tpt_canvas::color` (`ColorExt`: `from_hex`, `from_rgb8`, `from_rgba8`, `mix`, `lighten`, `darken`; `named` colours).
- `Paint::linear` and `Paint::radial` constructors.
- `Context::fill_rect`, `stroke_rect` and `fill_circle`.
- `tpt_canvas::prelude`.

### Changed
- README: WebGPU and Canvas2D are described as present, and there is a raster pixel-readout example. The example is compiled in a test.

### Added (this round)
- `GlyphSource` seam: `Context::draw_glyphs` draws glyph runs as paths, so every backend draws text.
- Browser tests for Canvas2D run in headless Chrome, and a CI job runs them.
- Per-crate README, CHANGELOG, keywords and categories.

### Added
- Cargo workspace with `rust-toolchain.toml` and CI (fmt, clippy `-D warnings`, tests,
  `no_std` builds for `wasm32-unknown-unknown` and `thumbv7em-none-eabihf`, FFI audit).
- Stub crates: `tpt-math-stub`, `tpt-color-stub`, `tpt-text-stub`, `tpt-raster-stub`, `tpt-testkit-stub`.
- `tpt-canvas` core (`no_std` + `alloc`):
  - `Path`, `PathCommand`, `PathBuilder` with lines, quads, cubics, close, rect, rounded rect, ellipse and circle.
  - Arcs: HTML5 `arc()`, tangent `arc_to()`, and SVG endpoint arcs. All are lowered to cubics of at most 90°.
  - Exact bounding boxes, affine transform, flattening with a guaranteed tolerance, and a compact serialized form.
  - Stroker: caps, joins, miter limit, dash arrays and offsets.
  - Styles: `FillRule`, `Paint` (solid, linear and radial gradients, pattern), `StrokeStyle`, `SpreadMode`.
  - `Context` with a save/restore state stack, transforms, clipping, and immediate-mode drawing.
  - `CanvasBackend` trait and `DisplayList` for retained mode (also a recording backend).
- `tpt-canvas-svg`: SVG backend, with a golden-file scene test.
- `tpt-canvas-pdf`: PDF backend, with xref validation and a golden-file scene test.
- `tpt-canvas-raster`: raster backend with clip masks, gradients, and stroking. Has fuzz and determinism tests.

### Added (Phase 4)
- `tpt_canvas::tessellate`: ear clipping for contours with holes, and fan triangulation.
- `tpt-canvas-webgpu`: headless WebGPU backend. Stencil-then-cover command lists, mask-layer clips, and a CPU reference executor used for parity tests against the raster backend.
- `tpt-canvas-canvas2d`: Canvas2D backend for wasm32, with headless Chrome tests.
- Display-list binary serialization (`DisplayList::serialize` / `deserialize`).
- Examples: `button` (spec §4 pipeline), `pie`, `gear`, and `quickstart`.

### Not yet implemented
- Glyph outlines and image pixels in every backend (placeholders or unsupported counters).
- Pattern paints in every backend.
- Repeat and Reflect gradient spreads in the PDF and Canvas2D backends (drawn as Pad).
- Doc comments on every public item in the real crates, with `#![warn(missing_docs)]`.
- `tpt-canvas-wgpu`: wgpu adapter running WebGPU draw lists on a GPU (stencil-then-cover, R8 clip layers, WGSL). Parity tests pass on a local GPU.
- Real text shaping and outlines (`tpt-text` is not published); image decoding and pattern paints.
