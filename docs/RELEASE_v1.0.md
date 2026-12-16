<!-- markdownlint-disable-file MD013 -->
# xiaozhi-s3 v1.0 发布说明

> 状态：发布资产草稿（未打 tag、未发布）。
> 适用硬件：gezipai（ESP32-S3R8、16MB Flash、8MB Octal PSRAM，ES8311 + ES7210 + ST7789）。
> 固件版本：主 crate 与 `xiaozhi-core` 均为 `1.0.0`。
> 验收证据截至 2026-12-16 夜；历史已通过项在表中单独注明日期。
> 配套文档：[`ROADMAP.md`](ROADMAP.md)、[`CI.md`](CI.md)、[`MQTT_UDP.md`](MQTT_UDP.md)、[`PARITY.md`](PARITY.md)。

## 功能性摘要

以下为 v1.0 已实现、用户可感知的能力（具体验收状态见下一节，未通过项不视为已验证）。

| 能力 | 说明 |
| --- | --- |
| 语音唤醒 | 默认构建为能量 VAD 唤醒（原始电平域自适应阈值、去抖与冷却）；`--features wakenet` 可切换为本地关键词「你好小智」唤醒，模型加载失败自动回退 VAD。唤醒后进入会话并按需建连，不自动常连服务器。 |
| 多轮对话 | 16kHz/60ms 单声道 Opus 上行；支持 WebSocket 协议 v1/v2/v3（默认 v1），以及 OTA 下发配置的 MQTT+UDP 传输（音频 AES-128-CTR）。等回复 20s 超时自动收尾回待机；支持配网 SoftAP 表单与 NVS 凭据持久化。 |
| 打断 | 播报中按 BOOT 键发送 `{"type":"abort"}` 并转入自动聆听；`--features wakenet` 构建下，播报中还可通过本地 WakeNet「你好小智」关键词打断（起始保护 400ms，TtsStart 清除唤醒冷却）。 |
| TTS 播报 | 服务器 24kHz Opus 下行，设备侧解码重采样到 16kHz 播放；350ms 预缓冲、欠载 4ms 淡入、丢包隐藏（PLC）、TtsStop 排空后回聆听；多段本地提示音（空闲、唤醒应答、低电、错误、alert、成功）。 |
| MCP 设备控制 | hello 宣告 `mcp:true`，支持 JSON-RPC 2.0 `initialize` / `tools/list` / `tools/call`；已实现 4 个工具：`self.get_device_status`、`self.audio_speaker.set_volume`、`self.get_system_info`、`self.reboot`。 |
| OTA 双槽自升级 | 开机独立任务 POST `:8003/xiaozhi/ota/` 检查版本 → 下载校验 → 4KB 扇区流式写入另一 app 槽 → 写 otadata → 复位。防护含 HTTP 200、Content-Length 完整性、可选 SHA-256、分区上界 `0x3F0000`、45s 超时、同版本失败 3 次退避（NVS `0xC000`）、低电（<20% 且未充电）跳过升级。 |
| 显示 | ST7789 240×240 显示 3×5 ASCII 状态行（`IDLE` / `CONN` / `LISTEN` / `WAIT` / `TTS`）与临时通知行（音量、静音、低电、情绪、`ALERT`、`NET ERROR`）；低功耗待机时关闭背光。 |
| 电池与电源 | Idle 状态下每 10s 读取一次电池 ADC（避开 WiFi PHY 共用的 SARADC 限制），充电/充满状态由 GPIO 实时检测；电量 <20% 且放电时提示一次；电量与充电态通过 MCP 状态接口上报。 |
| 空闲提示与低功耗待机 | 60s 无活动播放「我先休息啦，叫我就行」；提示音结束后关闭功放、熄灭 LED 与屏幕背光，WiFi 切到 `PowerSaveMode::Minimum`，主循环放宽到 40ms；会话期间 WiFi 切到 `PowerSaveMode::None`，唤醒/按键立即恢复功放并退出低功耗。 |
| 音量与交互 | 音量存 NVS `0xD000` 并在开机恢复到 ES8311 硬件；音量键单击 ±10、长按直达最大/静音；BOOT 按住对讲；BOOT 开机按住 3s 清除 WiFi 凭据重回配网。 |

## 已知限制

| 限制 | 影响 | 规避 / 现状 |
| --- | --- | --- |
| 无固件签名校验（仅 e9 镜像头与完整性校验；清单提供 `firmware.sha256` 时校验 SHA-256；otadata 条目为 CRC-32，无签名验签） | 能防下载损坏与截断，但不能防服务端被控或中间人伪造/篡改固件；攻击者若控制 OTA 服务端或 DNS，可下发任意可启动镜像。 | 仅在受信内网部署 OTA 服务；按 `SECURITY.md` / [ADR-0004](adr/0004-no-ota-signature-yet.md) 执行，签名验签列为后续工作。 |
| 坏镜像回滚已真机验证，但首次安装回滚引导器必须 USB 全量烧录 | 2026-12-16 真机通过（`NEW` → `PENDING_VERIFY` → `ABORTED`，回退 `ota_0`；日志 `otadata[1] is marking as ABORTED` → `Active otadata[0]` → 启动 `ota_0`）。但 OTA 只写 app 分区，不会替换 bootloader；从旧版本升级到首个带回滚引导器的版本仅走 OTA 时，仍会保留旧引导器，自动回滚不生效。 | 首次升级或从旧版本迁移时，用 `merged.bin` 做一次 USB 全量烧录安装回滚引导器；之后再用 OTA 升级 app。引导器本身损坏或不启动时仍需 USB 恢复。 |
| 无 AEC，播报中依赖本地 WakeNet 打断而非服务端回声消除 | 设备会拾取自身扬声器/环境声，立即追问（无间隔）可能形成短循环或自问自答；安静环境间隔 1~2s 才稳定。默认发布构建按默认 feature 编译（VAD 路径，不含 `wakenet`），此时播报中仅 BOOT 按键可打断；关键词打断需 `--features wakenet` 构建。 | 等待播报结束或使用 BOOT 按键打断；需要「你好小智」唤醒/打断时使用 `--features wakenet` 构建；AEC 归 v1.1（缺 TDM 回采参考通道与 AFE 任务桥接）。 |
| MQTT 仅明文 1883，仅受信内网 | MQTT 控制通道（含 MCP、会话控制与网关下发的 UDP 密钥）明文传输，可被同网段嗅探或篡改；UDP 音频虽为 AES-128-CTR，但密钥经明文 MQTT 下发，不构成端到端安全。 | 仅在受信内网/隔离 VLAN 使用，勿将 1883 暴露到公网；公网部署需网关侧 TLS 或网络隔离，设备侧 TLS 推迟 v1.1。 |
| 无 LVGL 显示 UI（仅 3×5 ASCII 状态） | 屏幕只显示阶段缩写与短通知；无中文点阵、表情、聊天气泡、状态栏、待机时钟、亮度 PWM/息屏，`stt`/`tts.sentence_start` 文本仅缓存不渲染。 | 以串口 defmt 日志作为主要诊断手段；中文/表情/时钟等显示 UI 与资源分区待后续版本。 |
| `self.upgrade_firmware` / `self.screen.set_brightness` MCP 工具未实现 | 服务器无法通过 MCP 触发指定 URL 的固件升级，也无法调节屏幕亮度；调用会返回 `Unknown tool`。当前已注册工具仅 4 个：`self.get_device_status`、`self.audio_speaker.set_volume`、`self.get_system_info`、`self.reboot`。 | 固件升级使用开机 OTA 检查或 USB 烧录；亮度当前不可调（仅低功耗待机自动关背光），待背光 PWM 实现后再注册。 |
| AEC / TLS / assets OTA 推迟 v1.1 | v1.0 不提供设备端回声消除、MQTT TLS（8883）、屏幕 UI 资源 OTA；相关服务端能力无法在设备侧启用。 | 使用 WS v1 或受信内网 MQTT+UDP；屏幕资源随固件发布；等待 v1.1 规划落地。 |
| 深睡 / 自动关机未启用 | 深睡期间 CPU 停摆，无法运行 WakeNet 关键词推理；当前低功耗待机仍保持采集与唤醒链路运行，待机功耗高于深睡，且无自动关机。 | 待机使用空闲提示后的低功耗档（关功放/背光/LED、WiFi `Minimum`）；长期不用请外接供电或手动断电。深睡推迟 v1.1（GPIO1/18/2 本身 RTC-capable，不是障碍）。 |

## 验收状态

### M10 验收清单（v1.0 打 tag 前 12 项）

| # | 项 | 状态 | 证据 / 说明 |
| --- | --- | --- | --- |
| 1 | 首刷新分区表 | ✅ 已验证（2026-10-24） | 真机记录：`ota_0` 启动，分区/PSRAM 正常（见 `ROADMAP.md`「真机验收记录」）。 |
| 2 | 正常 OTA 升级 | ⏳ 待实测 | 本夜（2026-12-16）正在跑，结果未定。 |
| 3 | 截断下载 | ⏳ 待实测 | 本夜正在跑，结果未定。 |
| 4 | 超大镜像 | ⏳ 待实测 | 本夜正在跑，结果未定。 |
| 5 | 非 200 响应 | ⏳ 待实测 | 本夜正在跑，结果未定。 |
| 6 | 连续失败退避 | ⏳ 待实测 | 本夜正在跑，结果未定。 |
| 7 | 音量断电恢复 | ⏳ 待实测 | 断电重启未测；2026-10-24 真机记录已验证复位路径（`VOL+` 至 90% → 复位 → 日志「音量恢复: 90%」）。 |
| 8 | 音量键活跃期 | ⏳ 待实测 | 今晚结论未覆盖，待下一轮。 |
| 9 | 服务器不可达 | ✅ 已验证（2026-10-24） | 真机记录：TCP 失败 → 跳过升级 → 正常进主循环（见 `ROADMAP.md`）；连接失败立即返回，45s 上限未单独计时。 |
| 10 | 过夜稳定 | ⏳ 待实测 | 本夜（2026-12-16）挂机中。 |
| 11 | 空闲功耗 | ✅ 已验证（2026-12-16，日志） | 真机日志验证功能路径：WiFi 省电 `Minimum (空闲)` ↔ `关闭 (会话中)` 正确往返，空闲提示音后关功放；**电流表数值未实测**。 |
| 12 | 回归 M8 清单 | ⏳ 待实测 | 语音相关（唤醒灵敏度、打断、自适应判停、预缓冲 350ms、长句破音、待机温度）需人说话，待下一轮；历史 2026-10-24 M8 记录见 `ROADMAP.md`，不能替代本轮回归。 |

### 补充验证（2026-12-16 夜真机）

| 项 | 状态 | 日志证据 |
| --- | --- | --- |
| 坏镜像自动回滚 | ✅ 已验证（2026-12-16） | `otadata[1] is marking as ABORTED` → `Active otadata[0]` → 启动 `ota_0`（`NEW` → `PENDING_VERIFY` → `ABORTED` 回退旧槽）。 |
| 看门狗复位 | ✅ 已验证（2026-12-16） | `rst:0x7 (TG0WDT_SYS_RST)`：阻塞 12s 后 8s 内复位并自恢复。 |
| 空闲提示音 + 低功耗待机 + WiFi 省电切换 | ✅ 已验证（2026-12-16） | `Minimum (空闲)` ↔ `关闭 (会话中)` 正确往返；空闲提示音播完后关功放。 |

> 说明：本夜仍在运行 / 未决项：正常 OTA 升级、截断下载、超大镜像、非 200 响应、连续失败退避（本夜正在跑，结果未定）；语音相关项（唤醒灵敏度、打断、自适应判停、预缓冲 350ms、长句破音、待机温度）需人说话，待下一轮；过夜稳定本夜挂机中。所有「已验证」均对应上表所列日志或 `ROADMAP.md` 的既有真机记录。

## 升级到 v1.0 的操作步骤

### 方式 A：USB 全量烧录 merged 镜像（首次安装 / 旧版本迁移 / 恢复）

#### 适用场景（USB 全量烧录）

- 全新板首次烧录。
- 从旧版本升级到首个带回滚引导器的 v1.0：**必须做一次 USB 全量烧录**，因为 OTA 只更新 app 分区、不会替换 bootloader；不做这一步，后续 OTA 不具备自动回滚能力。
- OTA 失败、引导器/分区异常或无法启动时的串口恢复。

**使用 GitHub Release 资产**（`release.yml` 产出）

```bash
sha256sum -c SHA256SUMS
espflash image_info --chip esp32s3 xiaozhi-s3-v1.0.0.bin

# 整片镜像：bootloader + 分区表 + app，写入偏移 0x0
espflash write-bin 0x0 xiaozhi-s3-v1.0.0-merged.bin
```

#### 从源码构建并烧录

```bash
# 可选：发布前跑门禁（与 CI 同序）
./scripts/check.sh --with-docs

# 生成 dist/xiaozhi-s3.bin（应用镜像）与 dist/xiaozhi-s3-merged.bin（整片镜像）
just image

# 整片镜像 USB 全量烧录
espflash write-bin 0x0 dist/xiaozhi-s3-merged.bin

# 或者使用 espflash 配置直接构建 + 烧录 + defmt 监视
cargo run --release --bin xiaozhi-s3
```

> 如果修改了分区表或引导器配置，先运行 `./scripts/build_bootloader.sh` 重新生成
> `assets/bootloader-esp32s3-rollback.bin` 并提交产物，再用 `just image` / `just flash` 构建。

#### 首次配网（无 WiFi 凭据时）

1. 设备进入配网模式：SoftAP 热点 `xiaozhi-gezipai`，密码 `xiaozhi-setup`（启动日志会打印）。
2. 手机连接热点，浏览器打开 `http://192.168.4.1:8080/`，填写 WiFi 名称（2.4GHz）、密码与服务器地址并保存；设备保存 NVS 后重启并连接 STA。
3. 需要重新配网时，开机按住 BOOT 3s 清除 WiFi 凭据；开机后按 BOOT 按住对讲、音量键调音量。

### 方式 B：OTA 升级（已安装回滚引导器的设备）

#### 适用场景（OTA 升级）

- 设备已运行 v1.0 或已通过方式 A 安装过回滚引导器的版本，且与 OTA 服务器处于受信内网。
- 只想更新 app 分区，不需要替换 bootloader/分区表；升级失败时保留旧版本运行。
- 注意：低电（<20% 且未充电）会跳过升级；同版本连续失败 3 次后本次开机会跳过，避免反复刷写（NVS `0xC000`）。

#### 准备固件与服务器

1. 生成应用镜像（**不要用 merged 镜像做 OTA**）：

   ```bash
   just image
   # 产物 dist/xiaozhi-s3.bin 即应用镜像；发布包中为 xiaozhi-s3-<tag>.bin
   ```

2. 将应用镜像部署到 OTA 服务器清单指向的位置。设备开机由独立 OTA 任务向服务器
   `POST :8003/xiaozhi/ota/` 查询清单，按主 crate 版本比较 `firmware.version`；
   现有部署的固件路径为 `data/bin/gezipai_<version>.bin`（见 `ROADMAP.md` 的
   2026-09-06 真机记录），服务器返回的 `firmware.url` 需指向该镜像。
   仓库内没有自动上传服务器镜像的脚本，按现有 `xiaozhi-server` 部署流程放置即可。
   清单中版本需高于设备当前版本，或由服务端下发 `firmware.force=1` 强制升级。

#### 设备侧升级流程

1. 给设备上电（或重启）；启动后自动检查 OTA，日志可见
   `OTA: 发现新版本 <version> (当前 1.0.0)`，随后按 4KB 扇区烧写目标槽
   （如 `OTA: 烧写 → ota_1 (seq 2)`、`OTA: 50%`、`OTA: 完成 (...), 重启进入 ota_1...`）。
2. 设备自动 `software_reset()` 重启进入新槽；联网后启动确认写 `VALID`，日志
   `OTA: 已确认运行镜像 seq=<N>`。
3. 若新镜像在确认前崩溃或重启，回滚引导器会把 `PENDING_VERIFY` 标为 `ABORTED`
   并回退到旧槽（2026-12-16 真机已验证，日志 `otadata[1] is marking as ABORTED`
   → `Active otadata[0]` → 启动 `ota_0`）。
4. 升级失败（非 200、截断、超大、校验失败等）不会切槽，设备继续使用当前版本；
   失败计数记入 NVS `0xC000`。

#### 其他说明

- 只有应用镜像可通过 OTA 更新；引导器仅在方式 A 的 `merged.bin` 中更新。
- OTA 清单还可附带 `server_time`（UTC 校时）与 `websocket` / `mqtt` 配置；
  接入 MQTT 网关的部署与限制见 [`MQTT_UDP.md`](MQTT_UDP.md)。
- OTA 当前无签名验签，仅建议受信内网使用；发布前确认 `Cargo.toml` / `xiaozhi-core`
  版本一致、门禁通过，并核对 app_desc 版本（快速改版本号可能复用缓存导致镜像版本未更新）。
