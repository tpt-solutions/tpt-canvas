// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 TPT Solutions

//! Compiled canvas shaders, embedded with `include_bytes!`.
//!
//! The source is `shaders/src/canvas.hlsl`. `shaders/build.sh` compiles each entry point to
//! DXIL (dxc) and to SPIR-V (dxc `-spirv`), and validates the SPIR-V. The binaries in
//! `shaders/compiled/` are committed so the crate builds without the compilers.

use tpt_prism_pipeline::Shader;

macro_rules! shader {
    ($name:ident, $entry:literal) => {
        #[doc = concat!("The `", $entry, "` entry point of `canvas.hlsl`.")]
        pub const $name: Shader = Shader {
            spirv: include_bytes!(concat!("../shaders/compiled/", $entry, ".spv")),
            msl: &[],
            dxil: include_bytes!(concat!("../shaders/compiled/", $entry, ".dxil")),
        };
    };
}

shader!(VS_MAIN, "vs_main");
shader!(FS_EMPTY, "fs_empty");
shader!(FS_CLIP, "fs_clip");
shader!(FS_FILL, "fs_fill");
shader!(FS_FILL_BLEND, "fs_fill_blend");
shader!(FS_COMPOSITE, "fs_composite");
shader!(FS_BLUR, "fs_blur");
shader!(FS_MASK_FILL, "fs_mask_fill");
shader!(FS_MASK_FILL_BLEND, "fs_mask_fill_blend");
