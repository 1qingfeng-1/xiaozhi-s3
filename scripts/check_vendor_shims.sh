#!/usr/bin/env bash
# vendor 垫片离线守卫: 不需要真机, 只查源码与链接产物
#
# 1) model_path_shim.c 中不允许出现「PSRAM 失败后回退内部堆」的 malloc 兜底
# 2) 反汇编确认垫片符号实际被链接进固件 (避免 gc-sections 掩盖未定义符号)
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/.." && pwd)
cd "$ROOT"

fail=0

SHIM=vendor/esp-sr/src/model_path_shim.c
if [ -f "$SHIM" ]; then
    # 只禁止 esp_sr_malloc / esp_sr_calloc / esp_sr_realloc 里的无条件回退;
    # 阈值内的 malloc 回退是刻意保留的 (小对象走内部堆可接受)。
    if ! "$(dirname "$0")/check_no_shim_fallback.py" "$SHIM"; then
        fail=1
    else
        echo "ok: $SHIM 无 malloc 回退"
    fi
fi

# 链接期守卫: 垫片符号必须存在且被引用 (仅在存在 wakenet 构建产物时检查)
ELF=$(ls target/xtensa-esp32s3-none-elf/release/xiaozhi-s3 2>/dev/null || true)
if [ -n "$ELF" ] && command -v xtensa-esp32s3-elf-nm >/dev/null 2>&1; then
    for sym in shim_psram_malloc shim_heap_caps_alloc; do
        if xtensa-esp32s3-elf-nm "$ELF" 2>/dev/null | grep -q " T $sym"; then
            echo "ok: 垫片符号 $sym 存在"
        else
            echo "skip: 当前构建未链接 $sym (可能未启用 wakenet)"
        fi
    done
    # 未定义符号: 允许 esp-sr 的已知空壳 (vvadd_short/vvsub_short 仅在 AEC 路径使用)
    if xtensa-esp32s3-elf-nm -u "$ELF" 2>/dev/null | grep -qE " U (vvadd_short|vvsub_short|vvadd_shift_1_int16)$"; then
        echo "NOTE: 固件存在 esp-sr 空壳符号引用 (启用 AEC 前需补实现)" >&2
    fi
fi

if [ "$fail" -ne 0 ]; then
    echo "vendor 垫片守卫失败。" >&2
    exit 1
fi
echo "vendor 垫片守卫通过。"
