#!/usr/bin/env bash
# Compiles every entry point of src/canvas.hlsl to DXIL (dxc) and SPIR-V (dxc -spirv), then
# validates the SPIR-V with spirv-val. Run from any directory. Needs dxc and spirv-val on PATH
# or in the default Vulkan SDK location.
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
DXC="${DXC:-/g/Vulkan/Bin/dxc}"
SPIRV_VAL="${SPIRV_VAL:-/g/Vulkan/Bin/spirv-val}"
out="$here/compiled"
mkdir -p "$out"

vertex=(vs_main)
fragment=(fs_empty fs_clip fs_fill fs_fill_blend fs_composite fs_blur fs_mask_fill fs_mask_fill_blend)

compile() {
    local entry="$1" profile="$2"
    "$DXC" -T "$profile" -E "$entry" "$here/src/canvas.hlsl" -Fo "$out/$entry.dxil"
    # -fvk-use-dx-layout keeps the cbuffer offsets identical to the DXIL build.
    # -fspv-entrypoint-name: prism looks up the entry point as "main".
    "$DXC" -spirv -fvk-use-dx-layout -fspv-target-env=vulkan1.1 -fspv-entrypoint-name=main \
        -T "$profile" -E "$entry" "$here/src/canvas.hlsl" -Fo "$out/$entry.spv"
    "$SPIRV_VAL" "$out/$entry.spv"
}

for e in "${vertex[@]}"; do compile "$e" vs_6_0; done
for e in "${fragment[@]}"; do compile "$e" ps_6_0; done
echo "built $(( ${#vertex[@]} + ${#fragment[@]} )) entry points into $out"
