//! 常驻内存分配工具 — 优先 PSRAM, 失败回退内部堆
//!
//! 内部堆只有 128KB, 大块 CPU 缓冲 (PCM 环/预录/网络) 必须落 PSRAM;
//! DMA 缓冲不能走这里 (必须在 `psram_allocator!` 注册前用内部堆分配)。
//! 所有分配块均常驻至重启 (泄漏语义), 调用点应只在启动/一次性路径。

use core::alloc::Layout;
use core::sync::atomic::{AtomicU32, Ordering};

/// 内部堆剩余字节 (诊断: 量化大块常驻分配的占用)
pub fn internal_free() -> usize {
    esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::Internal.into())
}

/// 外部堆 (PSRAM) 剩余字节
pub fn external_free() -> usize {
    esp_alloc::HEAP.free_caps(esp_alloc::MemoryCapability::External.into())
}

// ---------------------------------------------------------------------------
// esp-sr PSRAM 分配垫片诊断计数
//
// 启用 wakenet/afe 后内部堆稳态空闲仅 ~8KB, 大块 PSRAM 失败时绝不能
// 静默回退内部堆。垫片 (wake_net.rs) 对小对象允许回退、大对象直接失败;
// 这里只放跨模块可读的原子计数, 1Hz 诊断行 (debug-diag) 直接打印。
// ---------------------------------------------------------------------------

/// 小对象 PSRAM 失败后回退内部堆成功的次数
static ESP_SR_FALLBACK_COUNT: AtomicU32 = AtomicU32::new(0);
/// 小对象回退内部堆的最大请求字节数
static ESP_SR_FALLBACK_MAX_BYTES: AtomicU32 = AtomicU32::new(0);
/// PSRAM 失败且最终返回 NULL 的次数 (大对象拒绝回退/回退内部堆也失败)
static ESP_SR_FAIL_COUNT: AtomicU32 = AtomicU32::new(0);
/// 失败分配的最大请求字节数
static ESP_SR_FAIL_MAX_BYTES: AtomicU32 = AtomicU32::new(0);

fn size_u32(size: usize) -> u32 {
    u32::try_from(size).unwrap_or(u32::MAX)
}

/// 记录一次 esp-sr 内部堆回退成功 (垫片调用)
pub fn record_esp_sr_fallback(size: usize) {
    ESP_SR_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
    ESP_SR_FALLBACK_MAX_BYTES.fetch_max(size_u32(size), Ordering::Relaxed);
}

/// 记录一次 esp-sr PSRAM 分配失败/拒绝回退 (垫片调用)
pub fn record_esp_sr_fail(size: usize) {
    ESP_SR_FAIL_COUNT.fetch_add(1, Ordering::Relaxed);
    ESP_SR_FAIL_MAX_BYTES.fetch_max(size_u32(size), Ordering::Relaxed);
}

/// esp-sr 回退内部堆次数 (诊断)
pub fn esp_sr_fallback_count() -> u32 {
    ESP_SR_FALLBACK_COUNT.load(Ordering::Relaxed)
}

/// esp-sr 回退内部堆的最大请求字节数 (诊断)
pub fn esp_sr_fallback_max_bytes() -> u32 {
    ESP_SR_FALLBACK_MAX_BYTES.load(Ordering::Relaxed)
}

/// esp-sr 分配失败次数 (诊断)
pub fn esp_sr_fail_count() -> u32 {
    ESP_SR_FAIL_COUNT.load(Ordering::Relaxed)
}

/// esp-sr 分配失败的最大请求字节数 (诊断)
pub fn esp_sr_fail_max_bytes() -> u32 {
    ESP_SR_FAIL_MAX_BYTES.load(Ordering::Relaxed)
}

/// PSRAM 是否可用 (存在 size > 0 的 External 区域)
///
/// 本固件的音频大缓冲 (PCM 环/预录/网络) 合计 >150KB, 没有 PSRAM 时
/// 回退内部堆必然 OOM; 启动期用本函数做硬性检查。
pub fn psram_available() -> bool {
    esp_alloc::HEAP
        .stats()
        .region_stats
        .iter()
        .flatten()
        .any(|r| {
            r.size > 0
                && r.capabilities
                    .contains(esp_alloc::MemoryCapability::External)
        })
}

/// 分配字节缓冲: 优先 External (PSRAM), 失败回退内部堆; 返回块已清零
pub fn psram_bytes(len: usize) -> &'static mut [u8] {
    let layout = Layout::from_size_align(len, 4).expect("bad layout");
    // SAFETY: 非零布局, 分配块常驻
    let p =
        unsafe { esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout) };
    if p.is_null() {
        alloc::vec![0u8; len].leak()
    } else {
        // SAFETY: 可写 len 字节; 清零避免脏数据 (静音/缓冲初值)
        unsafe {
            core::ptr::write_bytes(p, 0, len);
            core::slice::from_raw_parts_mut(p, len)
        }
    }
}

/// 分配 i16 缓冲 (长度为样本数, 字节数 = len*2)
pub fn psram_i16(len: usize) -> &'static mut [i16] {
    let b = psram_bytes(len * 2);
    // SAFETY: 4 字节对齐, 长度按 i16 计
    unsafe { core::slice::from_raw_parts_mut(b.as_mut_ptr().cast(), len) }
}

/// 把常驻对象放到 PSRAM, 返回 `'static` 引用。
///
/// `Channels` 等对象放 PSRAM 可把 `.bss` 让给主任务栈 (opus 编码需要)。
/// 仅用于无原子类型、无 Drop 的常驻对象; PSRAM 上的 `Atomic*` 在 S3
/// 上不可靠 (esp-alloc 文档)。
pub fn psram_static<T>(value: T) -> &'static T {
    let layout = Layout::new::<T>();
    // SAFETY: 非零布局, 分配块常驻
    let p =
        unsafe { esp_alloc::HEAP.alloc_caps(esp_alloc::MemoryCapability::External.into(), layout) };
    if p.is_null() {
        alloc::boxed::Box::leak(alloc::boxed::Box::new(value))
    } else {
        // SAFETY: 布局匹配; 写入一次后由内部可变性访问
        unsafe {
            (p as *mut T).write(value);
            &*(p as *const T)
        }
    }
}
