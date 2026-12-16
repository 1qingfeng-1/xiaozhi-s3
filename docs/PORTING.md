<!-- markdownlint-disable-file MD013 -->
# 多板与跨芯片移植指南

本项目把**可计算逻辑**放在 `xiaozhi-core`（host 单测），把**硬件操作**留给
`xiaozhi-s3` 固件 crate。移植分两类：同芯片换板（已完成路径，可直接照做）
与跨芯片移植（C3/C6/P4，需要新建目标与固件 crate，当前未验证）。

> 最近一次对照当前代码核对：2026-12-17（分支基线 main `c07cf53`）。
> 引脚与地址以 `src/bsp/gezipai.rs`、`src/bsp/board.rs` 为准；本文件与代码
> 冲突时以代码为准并回头修正文档。

## 1. 同芯片换板（ESP32-S3）

BSP 采用「组合优先于继承」：`BoardConfig` 是纯数据契约，`create_board(peripherals)`
按配置组装运行时组件，返回 `(Board, BoardExtras)`。`BoardExtras` 定义在板子工厂文件
（当前为 `src/bsp/gezipai.rs`）中，字段 `timg0`、`sw_interrupt`、`flash`、`wifi`、
`usb_device` 被 `src/bin/main.rs`、`src/bin/hil-agent.rs`、`src/bin/audio-loopback.rs`
直接读取（启动 esp-rtos 调度器、FlashStorage、WiFi、USB Serial/JTAG）；工厂不得再让
bin 用 `Peripherals::steal()`，新板工厂必须原样归还这组外设。

新增一块板四步：

1. 复制 `src/bsp/gezipai.rs` 为 `src/bsp/<board>.rs`，填写 `BOARD` 常量，并实现
   `create_board(peripherals) -> (Board, BoardExtras)`。工厂内要改的不只是 I2C 地址：
   包括 `peripherals.GPIOx`/外设 token、功放初电平、LEDC/LED 参数、显示 SPI 引脚与
   尺寸，以及工厂顶部覆盖全部硬接线的 `const _: () = assert!(...)`（逐项改成新 `BOARD` 值）。
   注意现有组件的耦合边界：
   - `src/bsp/components/audio.rs` 的 `Audio::new` 绑定 I2S0 + ES8311/ES7210 寄存器序列
     （序列来自 `xiaozhi-core::audio::codec`），I2C0 初始化写在工厂里；
   - `src/bsp/components/display.rs` 绑定 ST7789，`make_spi` 固定 SPI2/20MHz/Mode0；
   - `src/bsp/components/battery.rs` 固定 `ADC1` + `GPIO3` 类型，`Battery::new` 形参也是
     `GPIO3<'static>`；`BoardConfig.power.battery_adc_gpio` 目前只参与工厂断言，换 ADC 脚
     需同时泛化该组件；
   - 同型号 Codec/屏只需改引脚、地址、尺寸/PA 参数；**换 Codec/屏型号**需要新增或泛化
     组件与寄存器序列，不能只在工厂里改配置。
2. `src/bsp/mod.rs` 增加 `pub mod <board>;`（当前 `pub mod gezipai;` 为无条件编译），
   并加两行 feature 门控转发：

   ```rust
   #[cfg(feature = "board-<board>")]
   pub use <board> as active;
   #[cfg(feature = "board-<board>")]
   pub use <board>::create_board;
   ```

   同时必须把文件末尾的选板守卫 `#[cfg(not(any(feature = "board-gezipai")))]` 扩展为
   包含 `feature = "board-<board>"`，否则 `--no-default-features --features board-<board>`
   会触发「未选择开发板」编译错误。若有第二块板，再启用末尾已注释的互斥
   `compile_error!` 并补全条件；注意启用后 `cargo clippy --all-features`（`scripts/check.sh`
   与 pre-commit 使用）会同时打开所有 `board-*` 而失败，需同步调整门禁或改为按单板
   feature 检查。
3. `Cargo.toml` 的 `[features]` 增加 `board-<board> = []`，并视情况调整
   `default = ["board-gezipai"]`。`scripts/check_features.sh` 的 `COMBOS` 目前全部写死为
   `board-gezipai` 组合，新板需把对应组合补进去，否则 CI 的 feature 矩阵不会覆盖新板。
4. 同步更新调试 bin 里残留的板级硬编码（当前代码的例外，见下节「约束」）：
   `src/bin/i2c-scan.rs` 与 `src/bin/gpio-test.rs` 顶部各有一条 `const _: () = assert!(...)`
   写死 gezipai 引脚；`gpio-test.rs`、`wifi-test.rs`、`i2c-scan.rs` 还直接使用
   `peripherals.GPIO17/41/42/1/18/2/38/47`。新板的 `cargo check` 默认会编译这些 bin，
   断言不匹配会直接编译失败，需改成读取 `BOARD` 或按新板调整。

约束：

- 应用/驱动只读 `bsp::active::BOARD` 与 `Board` 组件 API，**禁止硬编码 GPIO/I2C 地址**。
  库代码的硬接线 `const _: () = assert!(...)` 集中在板子工厂 `gezipai.rs:130`；当前
  `src/bin/gpio-test.rs:24`、`src/bin/i2c-scan.rs:45` 仍各有一条历史遗留断言，属于上述
  换板时必须清理的例外（不要在新板里继续扩散）。
- Codec 角色解耦仅限公共契约：`BoardConfig.codec_ctrl` 按 `dac_addr` / `adc_addr`
  功能角色寻址，`dac_chip` / `adc_chip` 只用于日志展示；实际寄存器序列与型号仍由
  `src/bsp/components/audio.rs` + `xiaozhi-core::audio::codec` 写死为 ES8311/ES7210。
- **分配顺序硬约束**：`create_board()` 第一行先注册内部堆
  `esp_alloc::heap_allocator!(size: 128_000)`；随后初始化音频等组件（`Audio::new`
  用内部堆分配 TX/RX 环形缓冲与 DMA 描述符）；`esp_alloc::psram_allocator!` 必须在
  音频 DMA 缓冲分配**之后**、工厂末尾（`gezipai.rs:267`）注册。S3 的 GDMA 访问不了
  PSRAM，若先注册 PSRAM，I2S 缓冲会落进外部 RAM 并报
  `DmaError(UnsupportedMemoryRegion)`。PSRAM 只给纯 CPU 缓冲（PCM 队列、Channels、
  网络/MQTT 缓冲）用。`src/bin/main.rs` 还会在调度器启动后检查 `psram_available()`，
  不可用时打印错误并 10s 后复位。
- **WiFi 网络栈 socket 预算**：`embassy-net` 的 `StackResources<N>` 按每张表硬计数，
  超容时 `TcpSocket::new` / `UdpSocket::new` panic → 设备重启循环。当前代码：
  STA 栈 `StackResources<6>`（`src/wifi/mod.rs:122`，DHCP + OTA TCP + 会话 TCP + UDP
  音频 + 余量；MQTT+UDP 同时占 TCP 与 UDP）；SoftAP 配网表 `StackResources<8>`
  （`src/wifi/provision.rs:90`，DHCP UDP + 并发 HTTP TCP，实际 socket 池
  `POOL_SIZE = 4` 复用）；`wifi-test` 调试 bin 为 `StackResources<3>`。换板/放大网络
  功能时同步重估，socket 跨重连复用，勿每次新建。
- **电池 ADC 读取时机（S3）**：S3 的 WiFi PHY 与 SARADC 共用 ADC1；电池检测脚
  GPIO3 只在 `main.rs` 启动阶段（WiFi 启动前）读一次，主循环里仅在 `DialogState::Idle`
  且距上次读取 **≥10s** 时读取（`src/app.rs:1137`）。会话/播报期绝不可读 ADC1，
  否则会干扰 PHY 并导致 WiFi blob 崩溃；充电状态用 GPIO 41/42 实时读取，不走 ADC。
  新板只要把电池接在 ADC1 就必须保留这一节流逻辑。
- 音频运行时：I2S 全双工、TX 为主时钟、RX 从机依赖 TX 时钟（`signal_loopback`），
  TX 必须常流；每轮必须全量排空 RX（`POP_BUF_SIZE = 4092 * 8`），否则
  `DmaError::Late` 且内部计数损坏，只能在 main 直线路径重建采集。`app::run` 主循环
  和 `session_task` 中不得放 Flash 擦写/长阻塞操作。
- 日志与诊断 feature 同名保留：`debug-diag`、`*-selftest`、`*-off`、`ps-adaptive`、
  `wakenet`、`afe`、`hil` 均在 `Cargo.toml` 定义，新板不要另起一套。

编译验证（无硬件也可做）：

```bash
cargo check --locked --no-default-features --features board-<board>
```

如果新板也提供 `wakenet`/`afe` 等组合，建议按 `scripts/check_features.sh` 的格式补组合后执行：

```bash
./scripts/check_features.sh
```

## 2. 跨芯片移植（C3 / C6 / P4）

这些芯片与 S3 的差异不是「换引脚」级别，单个 `xiaozhi-s3` crate 无法同时
编译（target、外设、内存映射都不同）。推荐做法：

| 层 | 复用方式 |
| --- | --- |
| `xiaozhi-core` | 原样复用（纯 no_std 逻辑、无芯片依赖；`Cargo.toml` 仅依赖 `heapless`） |
| 协议/传输 | `src/session.rs`、`src/mqtt_session.rs` 可参考复制，但**不是**只依赖 embassy-net：`session.rs` 用 `esp_hal::rng::Rng`；`mqtt_session.rs` 用 `esp_hal::time::Instant`，还依赖 `crate::app::{Channels,...}`、`crate::wifi::store`、`crate::mem::psram_bytes` 与 defmt，需拆掉这些耦合 |
| BSP 契约 | 复制 `src/bsp/board.rs` 契约，按芯片能力裁剪组件；`BoardExtras` 与 `create_board` 签名也要随新 crate 调整 |
| 固件 crate | 新建 `xiaozhi-<chip>` crate + 对应 rust target；`build.rs`、`vendor/` 里的 S3 预编译资产不能原样复用 |

按芯片的已知差异：

- **ESP32-C3**（RISC-V，160MHz，400KB SRAM，无 PSRAM）：
  - target `riscv32imc-unknown-none-elf`，需另建 `.cargo/config.toml`（当前父仓库
    target 锁死 xtensa）；`Cargo.toml` 的 `esp-hal`/`esp-radio`/`esp-rtos`/`esp-storage`
    feature 需从 `esp32s3` 换成 `esp32c3`（已安装的 esp-hal 1.1.2、esp-radio
    1.0.0-beta.0、esp-rtos 0.3.0 均提供 `esp32c3` feature）；
  - 无 PSRAM：`src/audio/playback.rs` 的 `QUEUE_MAX` 512KB 以及 `main.rs` 里经
    `psram_bytes` 分配的 pop 缓冲、mono/afe/wake 缓冲、Channels、MQTT 缓冲都失去
    外部 RAM 依托，必须缩小或改流式，并且 `main.rs` 的 `psram_available()` 硬检查要重写；
  - esp-hal 1.1.2 的 `i2s::master` 支持 `esp32c3`（含 `signal_loopback` 分支），但本仓库
    `src/bsp/components/audio.rs` 只按 S3 写死 `I2S0`/`I2S0_RXEOF_NUM=0x6000_f064`
    及调试寄存器 `0x6000_f000`，这些裸寄存器补丁需按 C3 手册重写/删除；
  - WiFi 只有 2.4G 单频（esp-radio 无 WiFi 6），且没有 S3 的 8MB PSRAM 余量；
  - `build.rs` 目前只在 target 含 `xtensa-esp32s3` 时编译 `vendor/libopus`（且硬编码
    `xtensa-esp32s3-elf-gcc`）；C3 必须改成 RISC-V 交叉编译器并放开目标判断，否则
    opus 符号缺失、opu 编码不可用；
  - `vendor/esp-sr` 的 `libwakenet.a` 等是 esp32s3 预编译库，`wakenet`/`afe` 在 C3 上
    不能直接链接，需要 Espressif 的 C3 版库或回退能量 VAD。
- **ESP32-C6**（RISC-V，WiFi 6 + Thread/Zigbee）：
  - target `riscv32imac-unknown-none-elf`；esp-hal/esp-radio/esp-rtos/esp-storage 均已有
    `esp32c6` feature，但 `esp-hal` 的 I2S 内部是 C6/H2 专用寄存器分支（与 S3 代码路径
    不同），裸寄存器补丁同样不可照搬；
  - 若要做 Matter/Thread 需要额外协议栈，当前固件不含；
  - 512KB SRAM（略大于 C3 的 400KB，但仍不够当前 512KB PCM 队列 + 预录/MQTT 缓冲，
    音频链路与缓冲必须精简或改流式）；`wakenet`/`afe` 同样缺 C6 预编译库。
- **ESP32-P4**（RISC-V 双核，无内置 WiFi，需外挂 C6 做无线）：
  - 需要双芯片通信（SDIO/SPI）与独立网络协处理器固件；
  - **当前依赖链尚不支持 P4**：本地已验证的 esp-hal 1.1.2、esp-radio 1.0.0-beta.0、
    esp-rtos 0.3.0、esp-storage 0.8.1、esp-alloc 0.10.0、esp-bootloader-esp-idf 0.5.0
    的 Cargo features 均没有 `esp32p4`（只有 esp32/esp32c2/c3/c5/c6/c61/h2/s2/s3）；
    因此 P4 不能只靠「新建 crate + target」落地，须先等上游 HAL/radio 支持或改用
    其他 HAL/ESP-IDF 方案，再评估音频/显示与网络栈；
  - 音频外设丰富、内存大，适合高音质/显示增强，但在 HAL 支持到位前工程量最大。

低功耗与深睡（移植时勿误判原因）：

- **v1.0 不做深睡**，真正原因是深睡期间 CPU 停摆，无法运行 WakeNet 关键词推理，
  等于放弃「随时喊你好小智」的产品定位；**不是**唤醒脚不是 RTC-capable 的问题——
  S3 的 RTC GPIO 覆盖 GPIO0–21，当前按键 GPIO1/18/2 都是 RTC-capable。
- 过往 `Rtc::sleep_light` 轻睡实验出现过无法唤醒/USB 串口失效，已回退移除（见
  `Cargo.toml` 与 `docs/ROADMAP.md` 记录）；在没有隔离 USB/JTAG、WiFi 与唤醒源前
  不要重新启用。当前低功耗手段是空闲关功放/LED、主循环降频与 WiFi 省电切换
  （`ps-adaptive` 为全程 `None` 的 A/B 开关；默认空闲 `Minimum` / 会话 `None`）。
- 跨芯片若改为不依赖 WakeNet（例如只做按键/VAD 唤醒），才可以重新评估深睡/轻睡，
  并且要为新芯片的 RTC 唤醒源与 USB 调试通路单独验证。

落地步骤（建议按此顺序）：

1. 新建 crate，先确认目标芯片在当前 esp-hal/esp-radio/esp-rtos 依赖树中有对应
   feature 与 rust target（C3/C6 有，P4 暂缺），跑通 esp-hal hello + WiFi + 时间基（embassy）；
2. 接入 `xiaozhi-core`，用 host 单测保证状态机/协议不变；
3. 打通音频：修改 `build.rs` 的 libopus 目标判断与交叉编译器，按新芯片重写
   `src/bsp/components/audio.rs` 的 I2S 配置与裸寄存器补丁，先用回环 bin 验证
   采集/播放，再接入 opus；
4. 若目标不是 S3，移除/替换 `vendor/esp-sr` 的 S3 预编译库与 `wakenet`/`afe`；
5. 最后接 `src/session.rs`/`src/mqtt_session.rs`（先拆掉对 `crate::app`/`mem` 的
   耦合），跑一遍 hello → TTS 回放。

**现状（2026-12-17）**：同芯片换板路径已具备并被 gezipai 验证（仅一块板时的守卫与
调试 bin 例外见第 1 节）；C3/C6/P4 尚未移植（无硬件、无对应 target crate），其中
C3/C6 的 HAL/radio 依赖 feature 已具备，P4 在当前 esp-hal 1.1.x 依赖树中尚无支持。
本文件仅给出工程路径与差异清单。

## 3. 移植后验收清单（无设备也要做的部分）

移植完第一版、上机前至少完成以下离线检查；每条都给出可直接执行的命令（以
`<board>` 替换新板名，S3 ELF 路径以默认板为例，新芯片需替换 ELF 路径与工具链前缀）：

### 3.1 编译与静态门禁

```bash
# 代码格式、clippy、全量检查（使用 esp 工具链；新芯片需换 rust-toolchain）
cargo fmt --all -- --check
cargo clippy --locked --all-features -- -D warnings
cargo check --locked --all

# 显式锁定新板 feature（含诊断/自测组合；脚本内 COMBOS 也需补新板）
cargo check --locked --no-default-features --features board-<board>
./scripts/check_features.sh

# core 分层门禁：确认 xiaozhi-core 未引入 esp-hal/embassy 等硬件依赖
./scripts/check_layering.sh

# core host 单测（必须 cd 进子目录并显式 +stable）
(cd xiaozhi-core && cargo +stable nextest run --locked)
```

### 3.2 栈预算

主任务栈 = DRAM 剩余空间，opus SILK 60ms 编码需要约 87KB，CI 硬性下限 **96KiB
（98304B）**；改堆大小、缓冲布局或帧长后必须重跑：

```bash
cargo build --release --locked
./scripts/check_stack.sh target/xtensa-esp32s3-none-elf/release/xiaozhi-s3
```

脚本默认使用 `xtensa-esp32s3-elf-nm`；新芯片可用环境变量覆盖 nm（栈符号来自
esp-rtos 的 `_stack_start_cpu0/_stack_end_cpu0`，非 S3 也需传入自己的 ELF）：

```bash
XTENSA_NM=<chip>-elf-nm ./scripts/check_stack.sh <path-to-release-elf>
```

### 3.3 镜像大小上限与 OTA 槽

无 factory 分区，双 app 槽 `ota_0 @0x20000` / `ota_1 @0x410000`，每槽 **0x3F0000**
字节；CI 要求应用镜像 ≤ 槽大小 90%（`0x3F0000 * 9 / 10 = 3715891` 字节），超出
后 OTA 写入会失败。`espflash save-image` 会同时打印 `App/part. size: .../4,128,768`
占比：

```bash
mkdir -p dist
ELF=target/xtensa-esp32s3-none-elf/release/xiaozhi-s3
espflash save-image --chip esp32s3 --flash-size 16mb \
  --partition-table partitions.csv \
  --bootloader assets/bootloader-esp32s3-rollback.bin \
  "$ELF" dist/xiaozhi-s3.bin
SIZE=$(stat -c%s dist/xiaozhi-s3.bin)
LIMIT=$((0x3F0000))
echo "app image: ${SIZE} / ${LIMIT} bytes ($((SIZE * 100 / LIMIT))%)"
test "$SIZE" -le $((LIMIT * 9 / 10))
```

跨芯片/新板若改分区表，`0x3F0000` 与 90% 上限需按自己的 `partitions.csv` 重算。

### 3.4 `espflash save-image --merge` 产物核对

整片镜像必须能覆盖「第 0 扇区引导器 + 0x8000 分区表 + 0x20000 应用」；先核对
分区表定义，再生成并检查 magic 与偏移（不依赖设备）：

```bash
# 打印/转换分区表，确认 ota_0 起点与大小
espflash partition-table partitions.csv
tmp=$(mktemp)
espflash partition-table --to-binary -o "$tmp/part.bin" partitions.csv
espflash partition-table --to-csv "$tmp/part.bin"

# 生成整片镜像（与 CI/release 一致；新板换 bootloader 与 partition-table）
espflash save-image --chip esp32s3 --flash-size 16mb --merge --skip-padding \
  --partition-table partitions.csv \
  --bootloader assets/bootloader-esp32s3-rollback.bin \
  "$ELF" dist/xiaozhi-s3-merged.bin

# 核对关键偏移：0x0=引导器 magic 0xE9，0x8000=分区表 magic 0xAA50，0x20000=应用 magic 0xE9
test "$(xxd -p -l 1 -s 0x0 dist/xiaozhi-s3-merged.bin)" = "e9"
test "$(xxd -p -l 2 -s 0x8000 dist/xiaozhi-s3-merged.bin)" = "aa50"
test "$(xxd -p -l 1 -s 0x20000 dist/xiaozhi-s3-merged.bin)" = "e9"

# 引导器资产完整性（改过引导器/分区后先 ./scripts/build_bootloader.sh 并更新校验和）
(cd assets && sha256sum -c bootloader-esp32s3-rollback.bin.sha256)
```

> `espflash` 4.3.0 没有 `image_info` 子命令（`docs/CI.md` 旧示例中的
> `espflash image_info` 已失效）；用 `espflash save-image` 的占比输出、
> `espflash partition-table` 与上面的 magic/大小检查代替。

### 3.5 文档与 lint（改动文档/feature 时）

```bash
# 如果本地已安装 markdownlint-cli2 / typos（CI 用 npx markdownlint-cli2@0.17.2）
markdownlint-cli2 "**/*.md" "#target" "#vendor" "#CHANGELOG.md" "#docs/archive"
typos
```
