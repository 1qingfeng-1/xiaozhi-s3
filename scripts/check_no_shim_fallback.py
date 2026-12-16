#!/usr/bin/env python3
"""守卫: esp_sr_malloc/calloc/realloc 中不得有无条件的内部堆回退。

允许「阈值内回退」(if (size <= X) return malloc(size);),
禁止 `return p != NULL ? p : malloc(size);` 这类静默兜底 —— 它会让
esp-sr 的大块权重/缓冲吃掉 128KB 内部堆, 把 WiFi/opus 推到 OOM。
"""
import re
import sys

LIMIT_NAMES = ("esp_sr_malloc", "esp_sr_calloc", "esp_sr_realloc")
BAD = (
    re.compile(r"return\s+\w+\s*!=\s*NULL\s*\?\s*\w+\s*:\s*malloc"),
    re.compile(r"return\s+\w+\s*\?\s*\w+\s*:\s*malloc"),
)

def main(path: str) -> int:
    src = open(path, encoding="utf-8").read()
    bad = []
    for fn in LIMIT_NAMES:
        m = re.search(r"void \*%s\([^)]*\)\s*\{(.*?)\n\}" % fn, src, re.S)
        if not m:
            continue
        if any(p.search(m.group(1)) for p in BAD):
            bad.append(fn)
    if bad:
        print(f"FAIL: {path} 存在无条件内部堆回退: {', '.join(bad)}", file=sys.stderr)
        return 1
    print(f"ok: {path} 无无条件 malloc 回退")
    return 0

if __name__ == "__main__":
    sys.exit(main(sys.argv[1]))
