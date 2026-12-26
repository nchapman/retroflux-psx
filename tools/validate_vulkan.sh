#!/bin/sh
# Run the Vulkan tests under the Khronos validation layer, and fail if a test
# does or if the layer has anything to say. Arguments select tests by name.
set -eu
log=$(mktemp)
trap 'rm -f "$log"' EXIT
# Older layers read the settings by their names, newer ones also these.
export VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation
export VK_LAYER_VALIDATE_SYNC=1 VK_LAYER_SYNCVAL_SHADER_ACCESSES_HEURISTIC=1
export VK_LOADER_DEBUG="${VK_LOADER_DEBUG:-layer}"
# Layers need the Vulkan loader, not MoltenVK alone. macOS keeps this variable
# from reaching a system shell.
if [ "$(uname)" = Darwin ]; then
    export DYLD_LIBRARY_PATH="${DYLD_LIBRARY_PATH:-/opt/homebrew/lib}"
fi
status=0
cargo test --locked --release --features hardware --lib "${1:-enhanced::tests::hardware}" -- \
    --ignored --nocapture --skip time_ >"$log" 2>&1 || status=$?
grep -E '^test |^error|panicked|test result' "$log" || :
if ! grep -q 'Insert instance layer.*VK_LAYER_KHRONOS_validation\|VK_LAYER_KHRONOS_validation.*lib' "$log"; then
    echo 'The validation layer was not loaded. Install it or set VK_LAYER_PATH.' >&2
    exit 1
fi
if grep -E 'VUID-|SYNC-HAZARD|Validation (Error|Warning)' "$log" | sort | uniq -c | cut -c1-400 | head -40 | grep .; then
    exit 1
fi
exit "$status"
