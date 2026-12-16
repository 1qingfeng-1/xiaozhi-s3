/* esp-sr v1.9.5 esp-hal (no_std) 环境垫片 — feature `wakenet` 专用
 *
 * 职责:
 * 1. model_path 官方契约的 RAM 实现: 直接解析 Rust 侧内嵌的 srmodels.bin
 *    (pack_model.py 打包的 wn9_nihaoxiaozhi 模型包), 无需 SPIFFS/分区表;
 * 2. 文件 IO 兜底 (hufzip 走 fopen 路径时, 按文件名后缀提供内嵌数据);
 * 3. IDF/FreeRTOS 环境符号的无害化 (日志/断言/队列/任务/Cache/heap_caps)。
 *
 * 已知风险 (真机阶段验证):
 * - xTaskCreatePinnedToCore 为空转桩: 若 wakenet create 内部依赖 mfcc 任务,
 *   检测将不工作 (需引入真实任务桥接);
 * - vvadd_shift_1_int16 语义按 esp-dl 惯例推定 (右移饱和), 未对照源码。
 */

#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <stdbool.h>

/* ------------------------------------------------------------------ */
/* Rust 注入的内嵌模型 (src/audio/wake_net.rs include_bytes!)           */
/* ------------------------------------------------------------------ */
static const uint8_t *g_root;
static int g_root_len;

void shim_srmodel_init(const uint8_t *root, int len) {
    g_root = root;
    g_root_len = len;
}

/* ------------------------------------------------------------------ */
/* model_path.h 契约实现 (RAM 加载路径, 对齐官方 srmodel_load 解析)      */
/* ------------------------------------------------------------------ */

#define SRMODEL_STRING_LENGTH 32

typedef struct {
    int num;
    char **files;
    char **data;
    int *sizes;
} srmodel_data_t;

/* 布局必须与 include/model_path.h (ESP_PLATFORM 分支) 完全一致:
 * model_name, model_info, partition, mmap_handle, num, model_data。
 * 预编译库按 ESP_PLATFORM 编译, 省掉 partition 会让 num/model_data 错位。 */
typedef struct {
    char **model_name;
    char **model_info;
    void *partition; /* esp_partition_t*, 本环境不使用 */
    void *mmap_handle;
    int num;
    srmodel_data_t **model_data;
} srmodel_list_t;

#include "dl_lib_coefgetter_if.h"

static uint32_t read_le32(const char *p) {
    const uint8_t *b = (const uint8_t *)p;
    return (uint32_t)b[0] | ((uint32_t)b[1] << 8) | ((uint32_t)b[2] << 16) | ((uint32_t)b[3] << 24);
}

static char *g_name;
static char *g_info;
static char *g_files[3];
static char *g_datas[3];
static int g_sizes[3];
static srmodel_data_t g_model_data;
static srmodel_data_t *g_model_data_ptr;
static char *g_names[1];
static char *g_infos[1];
static srmodel_list_t g_models;
static srmodel_list_t *g_loaded;
static char g_wake_words[128];

static char *dup_range(const char *src, int len) {
    /* src 为 minified 包内字符串 (定长 32, 带尾 0) */
    char *out = (char *)malloc(len + 1);
    if (out == NULL) return NULL;
    memcpy(out, src, len);
    out[len] = 0;
    return out;
}

srmodel_list_t *esp_srmodel_init(const char *partition_label) {
    (void)partition_label;
    if (g_loaded != NULL) return g_loaded;
    if (g_root == NULL || g_root_len < 4) return NULL;

    const char *p = (const char *)g_root;
    uint32_t model_num = read_le32(p);
    p += 4;
    if (model_num < 1) return NULL;

    /* 仅打包了 1 个模型 (wn9_nihaoxiaozhi) */
    const char *name = p;
    p += SRMODEL_STRING_LENGTH;
    uint32_t file_num = read_le32(p);
    p += 4;
    if (file_num > 3) file_num = 3;

    g_model_data.num = (int)file_num;
    for (uint32_t i = 0; i < file_num; i++) {
        const char *fname = p;
        p += SRMODEL_STRING_LENGTH;
        uint32_t start = read_le32(p);
        p += 4;
        uint32_t len = read_le32(p);
        p += 4;
        g_files[i] = dup_range(fname, SRMODEL_STRING_LENGTH);
        g_datas[i] = (char *)(g_root + start);
        g_sizes[i] = (int)len;
    }
    g_model_data.files = g_files;
    g_model_data.data = g_datas;
    g_model_data.sizes = g_sizes;
    g_model_data_ptr = &g_model_data;

    g_name = dup_range(name, SRMODEL_STRING_LENGTH);
    g_names[0] = g_name;

    /* model_info: 从 _MODEL_INFO_ 文件内容复制并去掉结尾换行
     * (格式: wakenet9_v1h12_<唤醒词>_<窗口>_<阈值90>_<阈值95>) */
    g_info = NULL;
    for (int i = 0; i < (int)file_num; i++) {
        if (strcmp(g_files[i], "_MODEL_INFO_") == 0 && g_sizes[i] > 0) {
            int len = g_sizes[i];
            if (len > 127) len = 127;
            g_info = (char *)malloc((size_t)len + 1);
            if (g_info != NULL) {
                memcpy(g_info, g_datas[i], (size_t)len);
                while (len > 0 && (g_info[len - 1] == '\n' || g_info[len - 1] == '\r')) {
                    len--;
                }
                g_info[len] = 0;
            }
            break;
        }
    }
    g_infos[0] = g_info;

    g_models.model_name = g_names;
    g_models.model_info = g_infos;
    g_models.partition = NULL;
    g_models.mmap_handle = NULL;
    g_models.num = 1;
    g_models.model_data = &g_model_data_ptr;
    g_loaded = &g_models;
    return g_loaded;
}

void esp_srmodel_deinit(srmodel_list_t *models) {
    (void)models; /* 内嵌数据为静态存储, 无需释放 */
}

char *esp_srmodel_filter(srmodel_list_t *models, const char *keyword1, const char *keyword2) {
    if (models == NULL) return NULL;
    for (int i = 0; i < models->num; i++) {
        if (strncmp(models->model_name[i], keyword1, strlen(keyword1)) == 0) {
            if (keyword2 == NULL || strstr(models->model_name[i], keyword2) != NULL) {
                return models->model_name[i];
            }
        }
    }
    return NULL;
}

/* 官方契约: 返回模型下标, 不存在返回 -1 */
int esp_srmodel_exists(srmodel_list_t *models, char *model_name) {
    if (models == NULL) return -1;
    for (int i = 0; i < models->num; i++) {
        if (strcmp(models->model_name[i], model_name) == 0) return i;
    }
    return -1;
}

/* 与官方 get_wake_words_from_info 一致: 按下划线切分, 第 3、7、11... 段
 * (i % 4 == 3, i 从 1 起) 为唤醒词, 多词用 ';' 连接 */
char *esp_srmodel_get_wake_words(srmodel_list_t *models, char *model_name) {
    const char *info = NULL;
    if (models != NULL) {
        for (int i = 0; i < models->num; i++) {
            if (model_name == NULL || strcmp(models->model_name[i], model_name) == 0) {
                if (models->model_info != NULL) info = models->model_info[i];
                break;
            }
        }
    }
    if (info == NULL) return NULL;

    g_wake_words[0] = 0;
    size_t out = 0;
    int idx = 1;
    const char *p = info;
    while (*p != 0) {
        const char *start = p;
        while (*p != 0 && *p != '_') p++;
        size_t len = (size_t)(p - start);
        if (idx % 4 == 3) {
            if (out != 0 && out + 1 < sizeof(g_wake_words)) {
                g_wake_words[out++] = ';';
            }
            if (out + len >= sizeof(g_wake_words)) {
                len = sizeof(g_wake_words) - 1 - out;
            }
            memcpy(g_wake_words + out, start, len);
            out += len;
            g_wake_words[out] = 0;
        }
        if (*p == '_') p++;
        idx++;
    }
    return out != 0 ? g_wake_words : NULL;
}

char *get_model_base_path(void) {
    return "/srmodel";
}

srmodel_list_t *get_static_srmodels(void) {
    return esp_srmodel_init(NULL);
}

srmodel_list_t *srmodel_load(const void *root) {
    /* RAM 加载入口: root 已由 shim_srmodel_init 注入时无需重设。
     * 无长度参数, 不能安全解析新指针, 保持现有 g_root/g_root_len。 */
    (void)root;
    return esp_srmodel_init(NULL);
}

/* wn5 时代编译入模型的 getter; wn9 走 model_data RAM 指针, 不经此路径。
 * 返回 NULL (而非全零表): 调用方若解引用全零表的函数指针会跳 0 地址 */
model_coeff_getter_t *srmodel_get_model_coeff(char *model_name) {
    (void)model_name;
    return NULL;
}

/* ------------------------------------------------------------------ */
/* 文件 IO 兜底: hufzip 的 fopen 路径按文件名后缀提供内嵌数据            */
/* ------------------------------------------------------------------ */

typedef struct {
    const uint8_t *data;
    int len;
    int pos;
    int eof;
} shim_file_t;

static srmodel_data_t *find_model_data(void) {
    srmodel_list_t *m = get_static_srmodels();
    if (m == NULL || m->num < 1) return NULL;
    return m->model_data[0];
}

void *fopen(const char *path, const char *mode) {
    (void)mode;
    srmodel_data_t *d = find_model_data();
    if (d == NULL) return NULL;
    for (int i = 0; i < d->num; i++) {
        /* 按后缀匹配 (路径形如 /srmodel/wn9_nihaoxiaozhi/wn9_data) */
        const char *suffix = strstr(path, d->files[i]);
        if (suffix != NULL && strlen(suffix) == strlen(d->files[i])) {
            shim_file_t *f = (shim_file_t *)malloc(sizeof(shim_file_t));
            if (f == NULL) return NULL;
            f->data = (const uint8_t *)d->data[i];
            f->len = d->sizes[i];
            f->pos = 0;
            f->eof = 0;
            return f;
        }
    }
    return NULL;
}

size_t fread(void *ptr, size_t size, size_t n, void *stream) {
    shim_file_t *f = (shim_file_t *)stream;
    if (f == NULL) return 0;
    size_t want = size * n;
    size_t rem = (size_t)(f->len - f->pos);
    size_t take = want < rem ? want : rem;
    memcpy(ptr, f->data + f->pos, take);
    f->pos += (int)take;
    if (f->pos >= f->len) f->eof = 1;
    return take / size;
}

int fseek(void *stream, long off, int whence) {
    shim_file_t *f = (shim_file_t *)stream;
    if (f == NULL) return -1;
    long target = off;
    if (whence == 1) target = f->pos + off;      /* SEEK_CUR */
    else if (whence == 2) target = f->len + off; /* SEEK_END */
    if (target < 0 || target > f->len) return -1;
    f->pos = (int)target;
    f->eof = 0;
    return 0;
}

long ftell(void *stream) {
    shim_file_t *f = (shim_file_t *)stream;
    return f ? (long)f->pos : -1L;
}

int fclose(void *stream) {
    shim_file_t *f = (shim_file_t *)stream;
    if (f) free(f);
    return 0;
}

int feof(void *stream) {
    shim_file_t *f = (shim_file_t *)stream;
    return f ? f->eof : 1;
}

size_t fwrite(const void *ptr, size_t size, size_t n, void *stream) {
    (void)ptr;
    (void)size;
    (void)n;
    (void)stream;
    return 0;
}

int fflush(void *stream) {
    (void)stream;
    return 0;
}

/* ------------------------------------------------------------------ */
/* esp_log / 断言 / 退出 / stdio 无害化                                 */
/* ------------------------------------------------------------------ */

void esp_log_write(int level, const char *tag, const char *format, ...) {
    (void)level; (void)tag; (void)format;
}

int esp_log_level_get(const char *tag) { (void)tag; return 1; }
void esp_log_level_set(const char *tag, int level) { (void)tag; (void)level; }
unsigned int esp_log_timestamp(void) { return 0; }

void exit(int status) {
    (void)status;
    for (;;) { }
}

void perror(const char *s) { (void)s; }

int puts(const char *s) { (void)s; return 0; }
int putchar(int c) { (void)c; return c; }

int getopt(int argc, char **argv, const char *optstring) {
    (void)argc; (void)argv; (void)optstring;
    return -1;
}
char *optarg;
int optind = 1;

/* ------------------------------------------------------------------ */
/* FreeRTOS 队列/任务桩 (单线程语义; 真实任务桥接待真机阶段)             */
/* ------------------------------------------------------------------ */

void *xQueueGenericCreate(int len, int width, int tag) {
    (void)len; (void)tag;
    return malloc((size_t)(width > 0 ? width : 4));
}
void *xQueueCreateMutex(int type) { (void)type; return malloc(8); }
int xQueueGenericSend(void *q, const void *item, unsigned int ticks, int copy) {
    (void)q; (void)item; (void)ticks; (void)copy;
    return 1; /* pdPASS */
}
int xQueueSemaphoreTake(void *q, unsigned int ticks) {
    (void)q; (void)ticks;
    return 1; /* pdPASS */
}
int xQueueReceive(void *q, void *out, unsigned int ticks) {
    (void)q; (void)out; (void)ticks;
    return 0; /* 立即超时: 无数据 */
}
void vQueueDelete(void *q) { free(q); }
int xTaskCreatePinnedToCore(void *fn, const char *name, unsigned int stack,
                            void *param, int prio, void **handle, int core) {
    (void)fn; (void)name; (void)stack; (void)param; (void)prio; (void)core;
    if (handle) *handle = 0;
    return 1; /* 假装成功: 任务体不会运行 (已知风险) */
}

/* ------------------------------------------------------------------ */
/* ESP-ROM/Cache 与堆能力 API                                          */
/* ------------------------------------------------------------------ */

uint32_t Cache_Start_DCache_Preload(uint32_t addr, uint32_t size) {
    (void)addr; (void)size;
    return 0;
}
uint32_t Cache_DCache_Preload_Done(void) { return 1; }

void *memalign(size_t align, size_t size) {
    /* 简单对齐分配: 多分配 align 字节, 手动对齐 */
    if (align == 0) align = 1;
    uintptr_t raw = (uintptr_t)malloc(size + align);
    if (raw == 0) return NULL;
    uintptr_t aligned = (raw + align - 1) & ~(uintptr_t)(align - 1);
    return (void *)aligned;
}

/* newlib reent 接口: 全部映射到全局堆 (单线程, reent 忽略) */
#include <sys/reent.h>
static struct _reent g_reent; /* 零初始化全局 reent (单线程) */
struct _reent *__getreent(void) {
    return &g_reent;
}
void *_malloc_r(struct _reent *reent, size_t size) { (void)reent; return malloc(size); }
void *_calloc_r(struct _reent *reent, size_t n, size_t size) { (void)reent; return calloc(n, size); }
void *_realloc_r(struct _reent *reent, void *p, size_t size) { (void)reent; return realloc(p, size); }
void _free_r(struct _reent *reent, void *p) { (void)reent; free(p); }
void *_sbrk_r(struct _reent *reent, ptrdiff_t inc) {
    (void)reent; (void)inc;
    return (void *)-1; /* 无 sbrk 堆: newlib 内部分配失败即报错 */
}

/* MALLOC_CAP_SPIRAM (1 << 10): 模型权重/解压缓冲必须落 PSRAM。
 * esp-alloc 的普通 malloc 从内部堆 (128KB) 起分配, 模型必然 OOM;
 * 这些块全部由 C 侧 free() 释放, shim_psram_malloc 采用与 esp-alloc
 * 相同的 4 字节头, 因此 free() 可直接回收。 */
#define MALLOC_CAP_SPIRAM (1u << 10)

extern void *shim_heap_caps_alloc(size_t size, unsigned int caps, bool zero);

void *heap_caps_malloc(size_t size, unsigned int caps) {
    if (caps & MALLOC_CAP_SPIRAM) {
        return shim_heap_caps_alloc(size, caps, false);
    }
    return malloc(size);
}

void *heap_caps_calloc(size_t n, size_t size, unsigned int caps) {
    if (caps & MALLOC_CAP_SPIRAM) {
        if (size != 0 && n > (size_t)-1 / size) return NULL; /* 溢出 */
        return shim_heap_caps_alloc(n * size, caps, true);
    }
    return calloc(n, size);
}

/* ------------------------------------------------------------------ */
/* esp-sr 专用分配器                                                   */
/*                                                                     */
/* build.rs 用 objcopy 把 esp-sr 预编译库里的 malloc/calloc/realloc/   */
/* free 重命名为 esp_sr_*。这样只有 esp-sr 的堆分配优先落 PSRAM,       */
/* WiFi/opus/newlib 的全局 malloc 行为不受影响。                       */
/*                                                                     */
/* 返回块沿用 esp-alloc 的 4 字节头, 因此 C 侧 free() 可直接回收;      */
/* PSRAM 不可用/分配失败时回退内部堆。                                 */
/* ------------------------------------------------------------------ */

extern void *shim_psram_malloc(size_t size);

/* 内部堆回退阈值: 超过此值的请求 PSRAM 失败时直接返回 NULL。
 *
 * 内部堆只有 128KB, 启用 WakeNet/AFE 后稳态空闲仅约 8.5KB; esp-sr 的模型
 * 权重与解压缓冲动辄数十 KB~数百 KB, 静默回退内部堆会把 WiFi/opus 推到 OOM。
 * 小对象 (元数据、少量描述符) 仍允许回退, 避免因 PSRAM 碎片化直接失败。
 * 回退与失败计数由 Rust 侧 shim 统计 (src/audio/wake_net.rs)。 */
#define ESP_SR_FALLBACK_MAX_BYTES (8u * 1024u)

void *esp_sr_malloc(size_t size) {
    void *p = shim_psram_malloc(size);
    if (p != NULL) return p;
    if (size <= ESP_SR_FALLBACK_MAX_BYTES) {
        return malloc(size);
    }
    return NULL;
}

void *esp_sr_calloc(size_t n, size_t size) {
    if (size != 0 && n > (size_t)-1 / size) return NULL; /* 溢出 */
    size_t total = n * size;
    void *p = esp_sr_malloc(total);
    if (p != NULL) memset(p, 0, total);
    return p;
}

void esp_sr_free(void *ptr) {
    free(ptr);
}

void *esp_sr_realloc(void *ptr, size_t size) {
    if (ptr == NULL) return esp_sr_malloc(size);
    if (size == 0) {
        esp_sr_free(ptr);
        return NULL;
    }
    size_t old_total = ((size_t *)ptr)[-1]; /* esp-alloc 头部: 总大小 */
    size_t old_len = old_total >= 4 ? old_total - 4 : 0;
    void *p = esp_sr_malloc(size);
    if (p == NULL) return NULL;
    memcpy(p, ptr, old_len < size ? old_len : size);
    esp_sr_free(ptr);
    return p;
}

/* WebRTC SPL 初始化用 pthread_once (单线程固件: 直接执行一次) */
int pthread_once(int *once_control, void (*init_routine)(void)) {
    static int fallback_once;
    if (once_control == NULL) once_control = &fallback_once;
    if (*once_control == 0) {
        if (init_routine != NULL) init_routine();
        *once_control = 1;
    }
    return 0;
}

/* esp_aes (模型加密路径; 免费模型未加密, 不应被调用) */
struct esp_aes_context { int dummy; };
static struct esp_aes_context g_aes;
void *esp_aes_init(void) { return &g_aes; }
int esp_aes_setkey(void *ctx, const unsigned char *key, unsigned int bits) {
    (void)ctx; (void)key; (void)bits; return 0;
}
int esp_aes_crypt_ctr(void *ctx, size_t len, size_t *nc_off, unsigned char nonce_counter[16],
                      unsigned char stream_block[16], const unsigned char *in, unsigned char *out) {
    (void)ctx; (void)len; (void)nc_off; (void)nonce_counter; (void)stream_block;
    memcpy(out, in, len); /* 透传: 未加密模型 */
    return 0;
}
void esp_aes_free(void *ctx) { (void)ctx; }

/* __cxa_pure_virtual (C++ 虚表兜底, 理论上不触发) */
void __cxa_pure_virtual(void) { for (;;) { } }


/* ------------------------------------------------------------------ */
/* ctype 表与 float 解析 (原由 -lc 提供; 避免 newlib ssp/stdio 依赖)     */
/* ------------------------------------------------------------------ */

const unsigned short _ctype_[257] = { 0 }; /* 仅占位: hufzip 用 isspace/isdigit 走宏查表 */
const unsigned short *__ctype_b_loc(void) { return &_ctype_[1]; }
int isprint(int c) { (void)c; return 0; }
int isspace(int c) { return c == ' ' || c == '\t' || c == '\n' || c == '\r'; }
int isdigit(int c) { return c >= '0' && c <= '9'; }
int isalpha(int c) { return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z'); }
int isupper(int c) { return c >= 'A' && c <= 'Z'; }
int tolower(int c) { return (c >= 'A' && c <= 'Z') ? c + 32 : c; }
int toupper(int c) { return (c >= 'a' && c <= 'z') ? c - 32 : c; }

/* 极简 strtof/strtod: 十进制 (含小数/负号), 满足模型元数据解析 */
static double parse_decimal(const char **pp) {
    const char *s = *pp;
    int neg = 0;
    if (*s == '-') { neg = 1; s++; } else if (*s == '+') s++;
    double v = 0;
    while (isdigit((unsigned char)*s)) { v = v * 10 + (*s - '0'); s++; }
    if (*s == '.') {
        s++;
        double frac = 1;
        while (isdigit((unsigned char)*s)) { frac /= 10; v += (*s - '0') * frac; s++; }
    }
    if (*s == 'e' || *s == 'E') {
        s++;
        int eneg = 0;
        if (*s == '-') { eneg = 1; s++; } else if (*s == '+') s++;
        int e = 0;
        while (isdigit((unsigned char)*s)) { e = e * 10 + (*s - '0'); s++; }
        double mul = 1;
        while (e--) mul *= 10;
        v = eneg ? v / mul : v * mul;
    }
    *pp = s;
    return neg ? -v : v;
}

float strtof(const char *s, char **end) {
    double v = parse_decimal(&s);
    if (end) *end = (char *)s;
    return (float)v;
}

double strtod(const char *s, char **end) {
    double v = parse_decimal(&s);
    if (end) *end = (char *)s;
    return v;
}

static char *g_strtok_next;

char *strtok(char *s, const char *delim) {
    if (s == NULL) s = g_strtok_next;
    if (s == NULL) return NULL;
    while (*s && strchr(delim, *s)) s++;
    if (*s == 0) { g_strtok_next = NULL; return NULL; }
    char *start = s;
    while (*s && !strchr(delim, *s)) s++;
    if (*s) { *s = 0; g_strtok_next = s + 1; } else { g_strtok_next = NULL; }
    return start;
}

char *strdup(const char *s) {
    size_t n = strlen(s) + 1;
    char *out = (char *)malloc(n);
    if (out) memcpy(out, s, n);
    return out;
}
