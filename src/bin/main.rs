//! 主入口 — 智能音箱产品固件
//!
//! 流程: create_board (音频+PSRAM) → esp-rtos → 读凭据 (无则配网) →
//! WiFi 连接 → 主应用循环 (唤醒监听 / 对话 / 播报 / 打断)。
//!
//! 采集常驻运行; RX 饱和故障时在直线路径重建句柄后重进主循环
//! (async 生成器里条件路径的 drop→重启借用检查过不去, 见 AGENTS.md)。
//!
//! panic 时打印回溯栈 (bt: 0x...) 后软复位; 符号化:
//! ```bash
//! xtensa-esp32s3-elf-addr2line -pfiaC -e target/xtensa-esp32s3-none-elf/release/xiaozhi-s3 <地址...>
//! ```

#![no_std]
#![no_main]
#![deny(
    clippy::mem_forget,
    reason = "mem::forget is generally not safe to do with esp_hal types, especially those \
    holding buffers for the duration of a data transfer."
)]

use embassy_executor::Spawner;
use embassy_sync::channel::Channel;
use esp_hal::{
    clock::CpuClock, interrupt::software::SoftwareInterruptControl, timer::timg::TimerGroup,
};
use esp_storage::FlashStorage;

use defmt::{error, info};
use esp_println as _;

use xiaozhi_s3::app::{self, AppArgs, Channels};
use xiaozhi_s3::bsp::components::Rgb565;
use xiaozhi_s3::bsp::create_board;
use xiaozhi_s3::wifi::{self, Mode, store};

#[panic_handler]
fn panic(panic_info: &core::panic::PanicInfo) -> ! {
    error!("{}", panic_info);
    // 回溯栈: 异常/panic 时的调用链 PC (用 addr2line 映射到源码位置,
    // 命令见 main 文档注释)
    let bt = esp_backtrace::Backtrace::capture();
    for frame in bt.frames() {
        error!("bt: 0x{:x}", frame.program_counter());
    }
    esp_hal::system::software_reset()
}

extern crate alloc;

// This creates a default app-descriptor required by the esp-idf bootloader.
esp_bootloader_esp_idf::esp_app_desc!();

/// 采集排空缓冲 = 整条 RX 链 (8×4092): esp-hal 的 pop 是全量语义
/// (缓冲必须容纳当前 accumulated 的全部数据, 否则 BufferTooSmall)
const POP_BUF_SIZE: usize = 4092 * 8;
/// 单 DMA 描述符字节数 (4092B ≈ 64ms @ 16kHz 立体声)
const BLOCK_BYTES: usize = 4092;

use xiaozhi_s3::mem::{psram_bytes, psram_i16, psram_static};

// ota-selftest-crash 在启动后无条件 panic, 后续初始化代码在编译期不可达;
// 这是自测 feature 的预期形态, 显式允许相关 lint。
#[cfg_attr(feature = "ota-selftest-crash", allow(unreachable_code, unused_variables))]
#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    let config = esp_hal::Config::default().with_cpu_clock(CpuClock::max());
    let peripherals = esp_hal::init(config);

    info!("=== 小智音箱启动 ===");
    info!(
        "复位原因: {:?}",
        defmt::Debug2Format(&esp_hal::system::reset_reason())
    );
    #[cfg(feature = "ota-selftest-crash")]
    {
        defmt::error!("OTA 回滚自测: 确认前主动 panic");
        panic!("ota-selftest-crash");
    }

    // 板子工厂: 内部堆第一行注册 → 音频 DMA 缓冲 → PSRAM 最后注册
    let (mut board, extras) = create_board(peripherals);
    info!("板子 [{}] 初始化完成", board.name);
    // 调度器必须先于 AFE/WakeNet 初始化: esp-sr 模型/算法内部依赖
    // esp-rtos 的时基/任务基础设施; 真机对比发现"离线可检出、在线永不命中"
    // 与模型在 scheduler 启动前创建有关。
    let timg0 = TimerGroup::new(extras.timg0);
    // MWDT 与 timer0 同组: 先取出看门狗句柄, timer0 交给 embassy 时基
    let mwdt = timg0.wdt;
    let sw_interrupt = SoftwareInterruptControl::new(extras.sw_interrupt);
    esp_rtos::start(timg0.timer0, sw_interrupt.software_interrupt0);
    // 音频大缓冲 (PCM 环 512KB + 预录/MQTT 等) 必须落 PSRAM; 没有 PSRAM
    // 时内部堆 128KB 必然 OOM。与其随机崩溃, 不如明确报错重启 (硬件故障)。
    if !xiaozhi_s3::mem::psram_available() {
        error!("PSRAM 不可用: 音频缓冲无法分配, 10s 后重启");
        embassy_time::Timer::after(embassy_time::Duration::from_secs(10)).await;
        esp_hal::system::software_reset();
    }

    // 唤醒检测器常驻: WakeNet 模型加载 (解压 + PSRAM 分配) 必须在采集
    // 启动前完成, 否则模型加载期间 RX DMA 环形溢出 → CaptureFault 重入 →
    // 又加载一次模型 (死循环)。放在开机提示音之前, 也避免 TX 环形补静音空档。
    info!(
        "堆基线: internal_free={} external_free={}",
        xiaozhi_s3::mem::internal_free(),
        xiaozhi_s3::mem::external_free()
    );
    // AFE 与唤醒检测器都在采集启动前创建 (模型/算法状态主要落 PSRAM)
    #[cfg(feature = "afe")]
    let mut afe = match xiaozhi_s3::audio::frontend::FrontEnd::new() {
        Ok(a) => {
            info!("AFE 已启用: NS/AGC/VAD (无回采参考, AEC 关闭)");
            Some(a)
        },
        Err(e) => {
            defmt::warn!("AFE 初始化失败, 使用原始音频: {}", e);
            None
        },
    };
    #[cfg(not(feature = "afe"))]
    let mut afe: Option<xiaozhi_s3::audio::frontend::FrontEnd> = None;

    // WakeNet 消费原始 2 麦交织输入 (不经过 AFE AGC), 直连麦克风数字电平
    // 仅 1~5% 满幅, 必须用默认 600% 增益; AFE 只影响上行/预录。
    #[cfg(feature = "wakenet")]
    let wn_gain = xiaozhi_s3::audio::wake_net::DEFAULT_GAIN_PERCENT;
    #[cfg(not(feature = "wakenet"))]
    let wn_gain = 600;

    let mut wake =
        xiaozhi_s3::audio::wake_source::WakeDetector::new(xiaozhi_s3::app::VAD_THRESHOLD, wn_gain);
    info!(
        "唤醒源创建后: internal_free={} external_free={}",
        xiaozhi_s3::mem::internal_free(),
        xiaozhi_s3::mem::external_free()
    );

    // 电池电量: ADC 只在 WiFi 启动前读一次 (S3 的 WiFi PHY 与 SARADC 共用,
    // WiFi 激活期间读 ADC1 会干扰 PHY, 曾触发 WiFi blob 崩溃, 见 app.rs)
    let power_status = board.power.status();
    xiaozhi_s3::app::BATTERY_PCT.store(
        board.battery.reported_percentage(power_status).unwrap_or(0),
        core::sync::atomic::Ordering::Relaxed,
    );
    // 供电状态供 OTA 低电保护使用 (充电中/已充满不拦截升级)
    xiaozhi_s3::app::CHARGING.store(
        matches!(
            power_status,
            xiaozhi_core::board::PowerStatus::Charging | xiaozhi_core::board::PowerStatus::Charged
        ),
        core::sync::atomic::Ordering::Relaxed,
    );

    let flash = xiaozhi_s3::mk_static!(FlashStorage<'static>, FlashStorage::new(extras.flash));

    // 音量恢复 (NVS 0xD000; 无记录 → 默认 60): 原子量 + ES8311 硬件同步
    let saved_vol = xiaozhi_s3::wifi::store::load_volume(flash);
    xiaozhi_s3::app::VOLUME_PCT.store(saved_vol, core::sync::atomic::Ordering::Relaxed);
    // 开机软启动: 提示音/首轮限到 50%, 防高音量瞬时电流掉压复位
    let boot_vol = saved_vol.min(50);
    board.audio.set_volume(boot_vol);
    info!("音量恢复: {}% (软启动 {}%)", saved_vol, boot_vol);

    // xiaozhi WS 协议版本 (NVS 0xB000, 默认 1): ≥2 时上行帧带时间戳
    // (最终传输方式由 OTA 是否下发 MQTT 配置决定, 见下方会话任务选择)
    let ws_version = store::load_ws_version(flash);
    info!(
        "默认 WS 协议版本: v{} (OTA websocket 配置可覆盖)",
        ws_version
    );

    // BOOT 键**持续按住 3s**: 清除凭据强制重回配网
    // (下载模式 BOOT+RST 也会在复位时按住 BOOT, 不能一按下就清)
    if board.buttons.boot_pressed() {
        info!("BOOT 按住: 3s 后清除 WiFi 配置 (防下载模式误清)");
        let mut held_ms = 0u32;
        while board.buttons.boot_pressed() && held_ms < 3_000 {
            embassy_time::Timer::after(embassy_time::Duration::from_millis(100)).await;
            held_ms += 100;
        }
        if held_ms >= 3_000 {
            info!("BOOT 长按确认: 清除 WiFi 配置...");
            let _ = store::clear(flash);
            embassy_time::Timer::after(embassy_time::Duration::from_millis(200)).await;
        }
    }

    // 任务间通道: 约 23KB, 放 PSRAM 以保住主任务栈 (opus 编码需要)
    let channels = psram_static(Channels {
        uplink: Channel::new(),
        downlink: Channel::new(),
        command: Channel::new(),
        event: Channel::new(),
        ui: Channel::new(),
    });

    // WiFi: 有凭据连 STA; 无凭据/连接失败 → 配网模式 (SoftAP 表单, 保存后重启)
    // controller 必须活到 main 结束 (保活射频状态), 勿提前 drop
    let (stack, server, controller, mac) = match wifi::boot_mode(flash) {
        Mode::Station(config) => {
            match wifi::connect_station(&spawner, &config, extras.wifi).await {
                Ok((stack, controller, mac)) => {
                    let server = match config.server.as_str().parse() {
                        Ok(ip) => ip,
                        Err(_) => {
                            // 旧配置/手误写入非法地址: 复位但不改配置会形成无限
                            // 重启循环, 这里清凭据回到配网。
                            error!(
                                "服务器地址无效: {} — 清除凭据进入配网",
                                config.server.as_str()
                            );
                            let _ = store::clear(flash);
                            esp_hal::system::software_reset();
                        },
                    };
                    (stack, server, controller, mac)
                },
                Err(wifi::ConnectError::Association) => {
                    error!("WiFi 关联/认证失败, 清除凭据重启进入配网");
                    let _ = store::clear(flash);
                    esp_hal::system::software_reset();
                },
                Err(wifi::ConnectError::DhcpTimeout) => {
                    // DHCP 池满/路由器异常: 保留凭据, 稍后重启重试
                    error!("DHCP 超时, 保留凭据, 10s 后重启重试");
                    embassy_time::Timer::after(embassy_time::Duration::from_secs(10)).await;
                    esp_hal::system::software_reset();
                },
            }
        },
        Mode::Provision => wifi::provision::run(spawner, extras.wifi, flash).await,
    };
    // WiFi 省电: UDP 音频对丢包/抖动敏感, modem sleep 会让 AP 缓存并突发
    // 投递下行包 (实测长句 TTS 断序 ~18% → 卡顿/杂音), 会话设备必须关闭。
    // 代价是待机功耗略升; 后续可按会话状态自适应切换。
    use esp_radio::wifi::PowerSaveMode;
    let mut controller = controller;
    let _ = controller.set_power_saving(PowerSaveMode::None);
    // 控制器交给重连任务保活射频: 运行期断线自动重连 (原先仅 main 持有)
    let reconnect_token = wifi::reconnect_task(controller).unwrap();
    spawner.spawn(reconnect_token);
    info!("设备 ID: {}", mac.as_str());

    // 启动确认: 新镜像首次跑到这里 (WiFi 已连通) 才置 VALID, 否则引导器回滚
    let _ = xiaozhi_s3::ota_check::confirm_running_image(flash);

    // 开机 OTA: **独立任务** (勿内联 main — main future 膨胀会挤掉 opus 主栈)
    // 采集未 start; flash 交出后等 done 再用; 成功路径任务内 reset
    let ota_done = xiaozhi_s3::mk_static!(
        xiaozhi_s3::ota_check::FlashChannel,
        xiaozhi_s3::ota_check::FlashChannel::new()
    );
    let ota_token =
        xiaozhi_s3::ota_check::boot_ota_task(stack, server, mac.clone(), flash, ota_done.sender())
            .unwrap();
    spawner.spawn(ota_token);
    // 等任务归还 flash 独占所有权 (成功则任务内复位, 不会到达这里)
    let flash = ota_done.receiver().receive().await;

    // 会话常驻缓冲 (帧长/常量与 app.rs 对齐: 960 样本 @16kHz 60ms)
    // 堆分配而非 mk_static: 大数组进 bss 会把主栈压到 <87KB (opus SILK)
    // 大块 CPU 缓冲放 PSRAM: 内部堆只有 128KB, 不能把 40KB 常驻缓冲留在内部
    let pop_buf: &'static mut [u8] = psram_bytes(POP_BUF_SIZE);
    let mono_buf: &'static mut [i16] = psram_i16(POP_BUF_SIZE / 4);
    // AFE 输出缓冲 (NS/AGC 处理后的音频): 最多比输入多一个 10ms carry 帧
    let afe_buf: &'static mut [i16] = psram_i16(POP_BUF_SIZE / 4 + 160);
    // 2 麦 L/R 交织缓冲: POP_BUF_SIZE 字节 = POP_BUF_SIZE/4 帧 → 2×i16
    let wake_buf: &'static mut [i16] = psram_i16(2 * (POP_BUF_SIZE / 4));
    let acc_buf: &'static mut [i16] = psram_i16(1920);
    let silence_buf: &'static mut [u8] = psram_bytes(BLOCK_BYTES);

    // 注: 不在主固件里跑 wakenet_selftest/afe_selftest —— 它们会在
    // 常驻模型/AFE 之外再创建一份实例, 共享的 esp-sr 模型状态会被二次
    // 初始化/销毁破坏, 真机表现为"录音离线可检出、在线永不命中"。
    // 自检请用独立 bin (`wakenet-probe` / `wakenet-live-probe`)。

    // 开机预热: 先让 I2S/DAC 输出 300ms 静音, 稳定 Codec/功放后再出声
    // (reset/刷机后的第一轮播报杂音即上电瞬态)
    embassy_time::Timer::after(embassy_time::Duration::from_millis(300)).await;
    // 开机画面 + 提示音
    board.display.draw_status("XIAOZHI S3", Rgb565::WHITE);
    board.audio.beep(150);
    // 提示音播完 (~150ms + 环形延迟) 再恢复用户音量
    embassy_time::Timer::after(embassy_time::Duration::from_millis(400)).await;
    board.audio.set_volume(saved_vol);

    // 传输方式: OTA 下发过 MQTT 网关配置 → MQTT+UDP, 否则 WebSocket
    // embassy_executor::task: 调用返回 SpawnToken, 必须交给 spawner.spawn
    // (丢弃 token 会 panic)
    // 配置损坏/endpoint 非法时回退 WS (否则 mqtt 任务会永久休眠,
    // 设备表现为"联网但无语音通道")
    let mqtt_cfg = match store::load_mqtt(flash) {
        Some(cfg) if xiaozhi_s3::mqtt_session::parse_endpoint(cfg.endpoint.as_str()).is_some() => {
            Some(cfg)
        },
        Some(cfg) => {
            error!(
                "MQTT endpoint 非法 ({}), 清除配置并回退 WS",
                cfg.endpoint.as_str()
            );
            let _ = store::clear_mqtt(flash);
            None
        },
        None => None,
    };
    // WS 端点: OTA 下发的 websocket 配置优先 (mqtt 未下发时才实际走 WS);
    // URL 解析失败/版本非法 → 回退默认服务器:8000 + 构建期 token。
    let ws_endpoint = match store::load_websocket(flash) {
        Some(cfg) => match xiaozhi_s3::session::parse_endpoint(
            cfg.url.as_str(),
            cfg.token.as_str(),
            cfg.version,
        ) {
            Some(ep) => {
                info!(
                    "WS 配置: {:?}:{}{} (v{})",
                    defmt::Debug2Format(&ep.host),
                    ep.port,
                    ep.path.as_str(),
                    ep.version
                );
                ep
            },
            None => {
                defmt::warn!(
                    "WS 配置 URL 无法解析 ({}), 回退默认服务器",
                    cfg.url.as_str()
                );
                xiaozhi_s3::session::WsEndpoint::default_for(server, ws_version)
            },
        },
        None => xiaozhi_s3::session::WsEndpoint::default_for(server, ws_version),
    };
    let ws_version = u16::from(ws_endpoint.version);

    // 服务端 AEC 需要上行时间戳与参考对齐。WS v2 帧带 timestamp, 可用;
    // MQTT+UDP 当前链路时间戳恒 0 (网关日志可证), AEC 无法对齐 → 播报中
    // 上行会被自己的 TTS 触发, 形成自问自答循环。MQTT 暂走半双工。
    let aec_off = cfg!(feature = "aec-off");
    let server_aec = !aec_off && ws_version == 2 && mqtt_cfg.is_none();
    if aec_off {
        info!("诊断 aec-off: 播报中不上行");
    }
    if server_aec {
        info!("服务端 AEC: 开 (上行帧携带时间戳)");
    }
    if let Some(cfg) = mqtt_cfg {
        info!(
            "传输: MQTT+UDP ({} → {})",
            cfg.endpoint.as_str(),
            cfg.subscribe_topic.as_str()
        );
        let token = xiaozhi_s3::mqtt_session::mqtt_session_task(
            xiaozhi_s3::mqtt_session::MqttSessionArgs {
                stack,
                config: cfg,
                channels,
            },
        )
        .unwrap();
        spawner.spawn(token);
    } else {
        // 会话任务 (WS 连接/收发; 长阻塞 await 集中于此)
        // 任务的 future 状态机 ~18KB: 放 PSRAM 而非 .bss, 否则启用 WakeNet/AFE
        // 后主任务栈会被压到 96KiB 下限以下 (opus SILK 编码需要 ~87KB)。
        let session_storage = psram_static(app::SessionTaskStorage::new());
        let token = app::spawn_session_task(
            session_storage,
            app::SessionArgs {
                stack,
                endpoint: ws_endpoint,
                mac: mac.clone(),
                channels,
            },
        )
        .unwrap();
        spawner.spawn(token);
    }

    // 看门狗: OTA/配网之后启用, 主循环每轮喂狗 (卡死 8s 硬复位)
    xiaozhi_s3::wdt::init(mwdt);
    #[cfg(feature = "watchdog-selftest")]
    {
        error!("看门狗自测: 阻塞主循环 12s, 8s 内应复位");
        esp_hal::delay::Delay::new().delay_millis(12_000);
    }

    // 常驻播放管线/预录环: 只分配一次, CaptureFault 重入时复用
    // (放在 run() 里会导致每次重入泄漏 192KB + 32KB)
    let mut playback = xiaozhi_s3::audio::playback::Playback::new();
    let preroll = app::alloc_preroll();

    // 采集常驻 + 主循环 (采集故障 → 直线路径重建 → 重进)
    let mut cap = match board.capture.start() {
        Ok(t) => t,
        Err(e) => {
            error!("采集启动失败: {:?}", e);
            esp_hal::system::software_reset()
        },
    };
    loop {
        let outcome = app::run(
            AppArgs {
                audio: &mut board.audio,
                buttons: &mut board.buttons,
                leds: &mut board.leds,
                display: &mut board.display,
                battery: &mut board.battery,
                power: &mut board.power,
                cap: &mut cap,
                channels,
                flash,
                playback: &mut playback,
                preroll: &mut preroll[..],
                wake: &mut wake,
                afe: &mut afe,
                afe_buf: &mut afe_buf[..],
                wake_buf: &mut wake_buf[..],
                server_aec,
            },
            &mut pop_buf[..],
            &mut mono_buf[..],
            &mut acc_buf[..],
            &mut silence_buf[..],
        )
        .await;
        // app::run 仅在采集故障时返回: 直线路径 drop→重建 (async 借用约束)
        debug_assert_eq!(outcome, app::RunOutcome::CaptureFault);
        drop(cap);
        cap = match board.capture.start() {
            Ok(t) => t,
            Err(e) => {
                error!("采集重建失败: {:?}", e);
                esp_hal::system::software_reset()
            },
        };
    }
}
