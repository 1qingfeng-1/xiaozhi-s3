//! OTA 检查 + 下载 + 烧写 (网络/flash 层)
//!
//! 开机由 [`boot_ota_task`] 独立任务执行 (勿内联 main — 会膨胀 main future
//! .bss、压缩主栈, opus SILK ~87KB 编码会栈溢出):
//! POST :8003/xiaozhi/ota/ → 版本比较; 有新版时下载 → 4KB 扇区擦写 →
//! 写 otadata → 重启。对齐 C++ ota.cc 全流程。
//!
//! 防护: 分区上界 / HTTP 200 / Content-Length 完整性 / 45s 超时 /
//! 同版本失败≥3 次退避 (NVS 0xC000)。

use embassy_net::{Ipv4Address, Stack, tcp::TcpSocket};
use embassy_time::{Duration, with_timeout};
use embedded_storage::{ReadStorage as _, Storage as _};

use defmt::{error, info, warn};
use esp_storage::FlashStorage;

use xiaozhi_core::http;
use xiaozhi_core::ota;

/// OTA 下发的 WebSocket 配置 (固定容量, 不借用清单生命周期)
pub use crate::wifi::store::WebsocketSettings as WirelessConfig;

/// 检查结果
#[derive(Clone, PartialEq, Eq)]
pub struct UpdateReport {
    /// 服务器最新版本
    pub latest_version: heapless::String<32>,
    /// 是否升级 (高于当前版本, 或服务端 `firmware.force == 1`)
    pub update_available: bool,
    /// 服务端强制升级标志 (`firmware.force == 1`)
    pub force: bool,
    /// 服务端时间 `(UTC Unix 毫秒, 时区偏移分钟)`; 清单未下发 → None。
    ///
    /// 时钟只使用 UTC 原值, 时区仅用于本地时间显示; C++ `ota.cc` 的
    /// `timestamp + timezone_offset` 本地化由消费方按需调用 `epoch_ms()`。
    pub server_time: Option<(u64, i32)>,
    /// 固件下载 url (清单 firmware.url)
    pub url: heapless::String<160>,
    /// 可选镜像 SHA-256 (清单 firmware.sha256 / hash; 服务端不支持时为 None)
    pub sha256: Option<heapless::String<64>>,
    /// MQTT 网关配置 (服务器启用 `mqtt_gateway` 时下发)
    pub mqtt: Option<crate::wifi::store::MqttSettings>,
    /// WebSocket 连接配置 (清单 `websocket` 对象; 缺失/非法 → None)
    pub websocket: Option<WirelessConfig>,
}

/// 板型标识 (服务器按 `board.type` 匹配 `data/bin/<type>_<version>.bin`;
/// 直接取 BSP 板名, 换板时无需改 OTA 代码)
const OTA_BOARD_TYPE: &str = crate::bsp::active::BOARD.name;

/// ota_0 / ota_1 / otadata 分区基址与大小 (与 partitions.csv 一致)
const OTA_0_BASE: u32 = 0x20_000;
const OTA_1_BASE: u32 = 0x41_0000;
const OTADATA_BASE: u32 = 0x10_000;
/// 单 app 分区大小 (0x3F0000): 烧写硬上界, 防写穿相邻分区
const APP_PARTITION_SIZE: u32 = 0x3F_0000;
const SECTOR: u32 = 4096;

/// 网络阶段整体超时 (检查/下载); 防半开连接卡死启动路径
const NET_TIMEOUT: Duration = Duration::from_secs(45);

/// OTA 失败记录扇区 (NVS 分区内空闲扇区, 与凭据 0xE000 / 音量 0xD000 分离)
const OTA_FAIL_SECTOR: u32 = 0xC000;
/// 同版本连续失败达此次数后跳过 (跨重启生效)
const OTA_FAIL_LIMIT: u8 = 3;

type RawMutex = embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;

/// main ↔ OTA 任务的 flash 归还通道 (容量 1)
pub type FlashChannel =
    embassy_sync::channel::Channel<RawMutex, &'static mut FlashStorage<'static>, 1>;

/// 开机 OTA 独立任务: 检查 → (有新版) 下载烧写 → 成功 reset / 失败归还 flash
///
/// 状态机在本任务 TaskStorage, **不进 main future** (否则 .bss 挤掉主栈)。
/// flash 以 `&'static mut` 独占传入, 结束时经通道归还给 main (无裸指针/unsafe)。
#[embassy_executor::task]
pub async fn boot_ota_task(
    stack: Stack<'static>,
    server: Ipv4Address,
    mac: heapless::String<32>,
    flash: &'static mut FlashStorage<'static>,
    done: embassy_sync::channel::Sender<'static, RawMutex, &'static mut FlashStorage<'static>, 1>,
) {
    let report = check(stack, server, &mac).await;
    // 服务端时间: 校准本次上电的单调时钟 (无 RTC, 重启后需重新同步)
    if let Some((timestamp_ms, tz_min)) = report.as_ref().and_then(|r| r.server_time) {
        crate::clock::set_from_server_time(timestamp_ms);
        info!(
            "服务器时间: {}ms UTC (时区 {} 分钟), 时钟已校准",
            timestamp_ms, tz_min
        );
    }
    // MQTT 网关配置: 服务器下发 → 持久化 (内容未变不重复擦写)
    if let Some(mqtt) = report.as_ref().and_then(|r| r.mqtt.as_ref())
        && crate::wifi::store::load_mqtt(flash).as_ref() != Some(mqtt)
    {
        match crate::wifi::store::save_mqtt(flash, mqtt) {
            Ok(()) => info!("MQTT 配置已更新: {}", mqtt.endpoint.as_str()),
            Err(e) => error!("MQTT 配置保存失败: {}", e),
        }
    }
    // WebSocket 配置 (mqtt 未下发时生效): 内容变化才写 flash
    if let Some(ws) = report.as_ref().and_then(|r| r.websocket.as_ref())
        && crate::wifi::store::load_websocket(flash).as_ref() != Some(ws)
    {
        match crate::wifi::store::save_websocket(flash, ws) {
            Ok(()) => info!("WebSocket 配置已更新: {}", ws.url.as_str()),
            Err(e) => error!("WebSocket 配置保存失败: {}", e),
        }
    }
    match report {
        Some(report) if report.update_available => {
            let pct = crate::app::BATTERY_PCT.load(core::sync::atomic::Ordering::Relaxed);
            let charging = crate::app::CHARGING.load(core::sync::atomic::Ordering::Relaxed);
            // 无已确认槽 (刚 USB 烧录 / OTA 后首启) 时忽略失败计数, 否则历史
            // 失败≥3 会让新装设备永远升不上去。
            let confirmed_slot = has_confirmed_slot(flash);
            if pct < 20 && !charging {
                // 低电升级中途掉电会留下不完整镜像, 需串口恢复
                warn!("OTA: 电量 {}% 且未充电, 跳过升级", pct);
            } else if confirmed_slot && should_skip(flash, report.latest_version.as_str()) {
                // should_skip 内已告警
            } else {
                if !confirmed_slot {
                    info!("OTA: 自举恢复 (无已确认槽), 忽略失败计数");
                }
                info!(
                    "OTA: 发现新版本 {}, 下载并烧写...",
                    report.latest_version.as_str()
                );
                match download_and_flash(
                    stack,
                    server,
                    report.url.as_str(),
                    report.sha256.as_deref(),
                    flash,
                )
                .await
                {
                    Some(v) => {
                        info!("OTA: 烧写成功 ({}), 重启...", v.as_str());
                        esp_hal::system::software_reset();
                    },
                    None => {
                        error!("OTA: 烧写失败, 继续使用当前版本");
                        record_failure(flash, report.latest_version.as_str());
                    },
                }
            }
        },
        Some(_) => {}, // 已是最新
        None => warn!("OTA: 检查失败 (服务器不可达/超时/响应异常), 跳过本次升级"),
    }
    // 归还 flash 独占所有权; main 收到后才继续使用
    let _ = done.send(flash).await;
}

/// 向服务器查询固件更新
///
/// 对齐 C++ `ota.cc::CheckVersion`: **POST** 带 `Device-Id` 头 + JSON body。
pub async fn check(stack: Stack<'static>, server: Ipv4Address, mac: &str) -> Option<UpdateReport> {
    with_timeout(NET_TIMEOUT, check_inner(stack, server, mac))
        .await
        .ok()?
}

async fn check_inner(
    stack: Stack<'static>,
    server: Ipv4Address,
    mac: &str,
) -> Option<UpdateReport> {
    // 大缓冲走 PSRAM (crate::mem::psram_bytes): 内部堆只有 128KB 且启用
    // WakeNet/AFE 后稳态仅剩约 8.5KB, 这些缓冲若落内部堆会把水位推到 91%
    // 并让后续 opus 编码器创建失败。勿用 mk_static (.bss 压缩主栈), 勿用栈。
    let rx = crate::mem::psram_bytes(1024);
    let tx = crate::mem::psram_bytes(512);
    let mut socket = TcpSocket::new(stack, rx, tx);
    if socket.connect((server, 8003)).await.is_err() {
        warn!("OTA: TCP 连接失败");
        return None;
    }

    let current = env!("CARGO_PKG_VERSION");
    let body = alloc::format!(
        "{{\"board\":{{\"type\":\"{}\"}},\"application\":{{\"version\":\"{}\"}}}}",
        OTA_BOARD_TYPE,
        current
    );
    let request = alloc::format!(
        "POST /xiaozhi/ota/ HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nDevice-Id: {}\r\nClient-Id: {}\r\nConnection: close\r\n\r\n{}",
        server,
        body.len(),
        mac,
        mac,
        body
    );
    write_all(&mut socket, request.as_bytes()).await.ok()?;

    // 2048: 清单含 firmware + mqtt 两个对象时 ~600B, 留足固件 url 余量。
    // 按字节累积 (不能逐字节 as char, 否则非 ASCII UTF-8 会被拆成 Latin-1)。
    let resp: &'static mut heapless::Vec<u8, 2048> =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(heapless::Vec::new()));
    let mut read_buf = [0u8; 256];
    let mut header_end: Option<usize> = None;
    let mut body_need: Option<usize> = None;
    loop {
        match socket.read(&mut read_buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => push_bytes(resp, &read_buf[..n]),
        }
        if header_end.is_none()
            && let Some(pos) = resp.windows(4).position(|w| w == b"\r\n\r\n")
        {
            header_end = Some(pos + 4);
            let head = core::str::from_utf8(&resp[..pos + 4]).unwrap_or("");
            body_need = http::parse_content_length(head).map(|n| n as usize);
        }
        // 有 Content-Length 时收到完整正文就停, 不等服务器关连接
        // (HTTP/1.1 keep-alive/代理会让旧实现白等 45s)
        if let (Some(off), Some(need)) = (header_end, body_need)
            && resp.len() >= off + need
        {
            break;
        }
        if resp.len() >= resp.capacity() {
            break;
        }
    }
    socket.abort();

    if resp.is_empty() {
        warn!("OTA: 检查响应为空 (服务器关闭连接)");
        return None;
    }
    let resp_str = core::str::from_utf8(resp).unwrap_or("");
    let (status, body) = http::split_response(resp_str)?;
    if status != 200 {
        warn!("OTA: 检查响应非 200 ({})", status);
        return None;
    }
    let Some(manifest) = ota::parse_manifest(body) else {
        warn!("OTA: 清单解析失败 (body 前 80B)");
        return None;
    };
    let current = env!("CARGO_PKG_VERSION");
    // firmware 段缺失/不完整 (缺 version 或 url) 时 core 返回空版本+空 url,
    // 仅丢弃固件段; server_time / mqtt / websocket 仍按已解析值生效。
    let firmware_usable = !manifest.version.is_empty() && !manifest.url.is_empty();
    // force=1: 即使版本不高于当前也升级 (服务端强制)
    let update_available = firmware_usable
        && (manifest.force
            || ota::compare_versions(manifest.version, current) == core::cmp::Ordering::Greater);
    // 反转义 + 定长: PHP 类服务端会把 `/` 输出为 `\/`, 原样使用会解析失败
    let latest = unescape_field::<32>(manifest.version)?;
    let url = unescape_field::<160>(manifest.url)?;
    if update_available {
        info!(
            "OTA: 有新版本 {} (当前 {}){}",
            latest.as_str(),
            current,
            if manifest.force {
                ", 服务端强制"
            } else {
                ""
            }
        );
    } else {
        info!("OTA: 已是最新 ({})", current);
    }
    let mqtt = ota::parse_mqtt_config(body).and_then(to_mqtt_settings);
    let websocket = manifest.websocket.and_then(to_websocket_settings);
    // 时钟只接受 UTC 原值 (时区偏移单独带回用于显示), 否则 now_unix_ms
    // 会按本地时间走, 未来接 TLS/日志时东八区会整体偏 +8h。
    let server_time = manifest
        .server_time
        .map(|st| (st.timestamp_ms, st.timezone_offset_min));
    // 可选 SHA-256: 出现但格式非法时拒绝清单 (不能悄悄跳过校验)
    let sha256 = match manifest.sha256 {
        Some(h) => match heapless::String::<64>::try_from(h) {
            Ok(s) if xiaozhi_core::udp::decode_hex::<32>(s.as_str()).is_some() => Some(s),
            _ => {
                warn!("OTA: SHA-256 字段非法 (需 64 位十六进制), 拒绝清单");
                return None;
            },
        },
        None => None,
    };
    Some(UpdateReport {
        latest_version: latest,
        update_available,
        force: manifest.force,
        server_time,
        url,
        sha256,
        mqtt,
        websocket,
    })
}

/// JSON 字符串字段 → 反转义后的定长字符串 (超长/非法转义 → None)
fn unescape_field<const N: usize>(src: &str) -> Option<heapless::String<N>> {
    let mut out = heapless::String::new();
    ota::unescape_json(src, &mut out)?;
    Some(out)
}

/// 清单里的 MQTT 配置 → 定长持久化结构 (字段超长则视为无效)
fn to_mqtt_settings(m: ota::MqttConfig<'_>) -> Option<crate::wifi::store::MqttSettings> {
    Some(crate::wifi::store::MqttSettings {
        endpoint: unescape_field::<64>(m.endpoint)?,
        client_id: unescape_field::<96>(m.client_id)?,
        username: unescape_field::<96>(m.username)?,
        password: unescape_field::<96>(m.password)?,
        publish_topic: unescape_field::<32>(m.publish_topic)?,
        subscribe_topic: unescape_field::<64>(m.subscribe_topic)?,
    })
}

/// 清单里的 WebSocket 配置 → 定长持久化结构 (字段超长/版本非法则丢弃)
fn to_websocket_settings(w: ota::WebsocketConfig<'_>) -> Option<WirelessConfig> {
    if !(1..=3).contains(&w.version) {
        warn!("OTA: WebSocket 协议版本非法 ({}), 忽略配置", w.version);
        return None;
    }
    Some(WirelessConfig {
        url: unescape_field::<160>(w.url)?,
        token: unescape_field::<96>(w.token)?,
        version: w.version,
    })
}

/// 下载固件 → 4KB 扇区擦写目标槽 → 写 otadata → 返回新版本串
///
/// 防护: HTTP 200 / Content-Length 完整性 / 可选 SHA-256 / 分区大小上界 / 整体超时。
/// 调用时机: `main()` 直线路径 (采集未启动, 无 I2S DMA 冲突)。
/// 成功时调用方负责 `esp_hal::system::software_reset()`。
/// 失败返回 `None`, 设备继续用当前固件; 失败计数由调用方 [`record_failure`]。
pub async fn download_and_flash(
    stack: Stack<'static>,
    server: Ipv4Address,
    url: &str,
    expected_sha256: Option<&str>,
    flash: &mut FlashStorage<'_>,
) -> Option<heapless::String<32>> {
    with_timeout(
        NET_TIMEOUT,
        download_and_flash_inner(stack, server, url, expected_sha256, flash),
    )
    .await
    .ok()?
}

async fn download_and_flash_inner(
    stack: Stack<'static>,
    server: Ipv4Address,
    url: &str,
    expected_sha256: Option<&str>,
    flash: &mut FlashStorage<'_>,
) -> Option<heapless::String<32>> {
    // 1. 读 otadata → 确定目标槽 (乒乓)
    // 只读两条 32B 条目: 勿用 8KB 静态缓冲 (挤占主任务栈 = RWDATA 剩余)
    let mut e0 = [0u8; 32];
    let mut e1 = [0u8; 32];
    flash.read(OTADATA_BASE, &mut e0).ok()?;
    flash
        .read(OTADATA_BASE + ota::otadata_entry_offset(1), &mut e1)
        .ok()?;
    let entries = [
        ota::OtaDataEntry::from_bytes(&e0),
        ota::OtaDataEntry::from_bytes(&e1),
    ];
    let (new_seq, target_slot) = ota::next_write(&entries, 2);
    let target_base = if target_slot == 0 {
        OTA_0_BASE
    } else {
        OTA_1_BASE
    };
    let target_name = if target_slot == 0 { "ota_0" } else { "ota_1" };
    info!("OTA: 烧写 → {} (seq {})", target_name, new_seq);

    // 2. HTTP GET
    let (url_host, port, path) = http::parse_url(url);
    // 清单 URL 未认证; 拒绝控制字符/空白, 防止 CRLF 注入请求头
    if path.bytes().any(|b| b <= 0x20 || b == 0x7F) {
        warn!("OTA: URL 路径含非法字符, 拒绝下载");
        return None;
    }
    // 字面量 IPv4 直接使用; 域名走 DHCP 下发的 DNS, 失败回退配置 server
    let host = if let Ok(ip) = url_host.parse::<Ipv4Address>() {
        ip
    } else {
        match with_timeout(
            Duration::from_secs(5),
            stack.dns_query(url_host, embassy_net::dns::DnsQueryType::A),
        )
        .await
        {
            Ok(Ok(addrs)) => addrs
                .iter()
                .map(|a| match a {
                    // 当前固件只启用 IPv4; 开 IPv6 时需补 Aaaa 分支
                    embassy_net::IpAddress::Ipv4(ip) => *ip,
                })
                .next()
                .unwrap_or(server),
            _ => {
                warn!("OTA: 域名解析失败 ({}), 回退配置 server", url_host);
                server
            },
        }
    };
    let rx = crate::mem::psram_bytes(4096);
    let tx = crate::mem::psram_bytes(1024);
    let mut socket = TcpSocket::new(stack, rx, tx);
    if let Err(e) = socket.connect((host, port)).await {
        warn!(
            "OTA: 下载连接失败 {}:{} ({:?})",
            defmt::Debug2Format(&host),
            port,
            defmt::Debug2Format(&e)
        );
        return None;
    }
    let req = alloc::format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        path,
        host
    );
    info!("OTA GET {}", req.as_str());
    if let Err(e) = write_all(&mut socket, req.as_bytes()).await {
        warn!("OTA: 请求发送失败: {:?}", defmt::Debug2Format(&e));
        return None;
    }

    // 3. 读 HTTP 头 + 校验状态码
    let head_buf = crate::mem::psram_bytes(1024);
    let mut head_len = 0usize;
    let body_off;
    loop {
        let n = match socket.read(&mut head_buf[head_len..]).await {
            Ok(0) => {
                warn!("OTA: 读响应头时连接被关闭 (已读 {}B)", head_len);
                return None;
            },
            Err(e) => {
                warn!(
                    "OTA: 读响应头失败 ({:?}, 已读 {}B)",
                    defmt::Debug2Format(&e),
                    head_len
                );
                return None;
            },
            Ok(n) => n,
        };
        head_len += n;
        if let Some(pos) = head_buf[..head_len]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
        {
            body_off = pos + 4;
            break;
        }
        if head_len >= head_buf.len() {
            return None;
        }
    }
    let head_str = core::str::from_utf8(&head_buf[..head_len]).unwrap_or("");
    let Some(status) = http::parse_status(head_str) else {
        warn!("OTA: 响应状态行无法解析: {:?}", head_str.get(..48));
        return None;
    };
    if status != 200 {
        warn!("OTA: 下载响应非 200 ({})", status);
        return None;
    }
    // Content-Length 必填: 完整性依赖它 (缺失无法证明镜像完整)
    let Some(expected) = http::parse_content_length(head_str) else {
        warn!("OTA: 响应缺少 Content-Length: {:?}", head_str.get(..64));
        return None;
    };
    if expected == 0 || expected > APP_PARTITION_SIZE {
        warn!(
            "OTA: Content-Length 非法 ({} > 分区 {} 或为 0)",
            expected, APP_PARTITION_SIZE
        );
        return None;
    }

    // 4. 读前 128B (e9 头) 校验
    let mut img_head = [0u8; 128];
    let rem = head_len - body_off;
    let cp = rem.min(128);
    img_head[..cp].copy_from_slice(&head_buf[body_off..body_off + cp]);
    let mut n = cp;
    while n < 128 {
        let r = match socket.read(&mut img_head[n..]).await {
            Ok(0) => {
                warn!("OTA: 读镜像头时连接关闭 (已读 {}B)", n);
                return None;
            },
            Err(e) => {
                warn!(
                    "OTA: 读镜像头失败 ({:?}, 已读 {}B)",
                    defmt::Debug2Format(&e),
                    n
                );
                return None;
            },
            Ok(r) => r,
        };
        n += r;
    }
    let Some(info) = ota::validate_image_header(&img_head) else {
        warn!("OTA: 镜像头校验失败 (magic/app_desc)");
        return None;
    };
    let mut version = heapless::String::<32>::new();
    let _ = version.push_str(info.version);
    info!("OTA: 镜像 {}, 开始烧写...", version.as_str());
    // 结构校验: 段头/段长/总长必须与逐字节收到的数据吻合。仅校验
    // Content-Length 不够 —— 服务器上的镜像本身被截断时长度也一致, 设备会
    // 照常写满分区并切槽, 只能靠引导器启动失败再回滚 (2026-12-17 真机发现)。
    let Some(mut img_check) = xiaozhi_core::image_check::ImageValidator::new(&img_head[..24])
    else {
        warn!("OTA: 镜像头结构非法 (段数/magic), 拒绝烧写");
        return None;
    };
    if img_check.feed(&img_head[24..128]) == xiaozhi_core::image_check::ImageCheck::Bad {
        warn!("OTA: 镜像段头非法 (magic/段数/段长), 拒绝烧写");
        return None;
    }

    // 5. 流式 4KB 扇区写入 (硬上界 = APP_PARTITION_SIZE)
    let sector_buf = crate::mem::psram_bytes(4096);
    sector_buf[..128].copy_from_slice(&img_head);
    // 头与正文可能在同一次 TCP 读里到达: 镜像头之后的字节必须原样
    // 转入扇区缓冲, 否则会被丢弃, 最终 total != Content-Length → 升级失败。
    let leftover = if rem > 128 {
        &head_buf[body_off + 128..head_len]
    } else {
        &[][..]
    };
    debug_assert!(128 + leftover.len() <= sector_buf.len());
    sector_buf[128..128 + leftover.len()].copy_from_slice(leftover);
    if img_check.feed(leftover) == xiaozhi_core::image_check::ImageCheck::Bad {
        warn!("OTA: 镜像结构非法 (首批正文), 拒绝烧写");
        return None;
    }
    let mut fill = 128 + leftover.len();
    let mut written = 0u32;
    // 扇区计数已包含前 128B 镜像头, 不能从 128 起算 (会多算 128B)
    let mut total = 0u32;
    let mut last_log = 0u32;
    // 可选 SHA-256: 与写 flash 同步流式计算 (不额外占 RAM)
    let mut hasher = xiaozhi_core::sha256::Sha256::new();

    loop {
        if fill < 4096 {
            let r = match socket.read(&mut sector_buf[fill..]).await {
                Ok(0) => break,
                Err(e) => {
                    warn!(
                        "OTA: 正文读取中断 ({:?}, 已收 {}B)",
                        defmt::Debug2Format(&e),
                        total + fill as u32
                    );
                    return None;
                },
                Ok(r) => r,
            };
            if img_check.feed(&sector_buf[fill..fill + r])
                == xiaozhi_core::image_check::ImageCheck::Bad
            {
                warn!(
                    "OTA: 镜像结构非法 (已收 {}B), 拒绝切槽",
                    total + fill as u32
                );
                return None;
            }
            fill += r;
        }
        while fill >= 4096 {
            // 分区上界: 写满前一扇区后下一地址不得越过 APP_PARTITION_SIZE
            if written * SECTOR >= APP_PARTITION_SIZE {
                error!("OTA: 镜像超出分区 {}B, 拒绝写入", APP_PARTITION_SIZE);
                return None;
            }
            let abs = target_base + written * SECTOR;
            hasher.update(&sector_buf[..4096]);
            if let Err(e) = flash.write(abs, &sector_buf[..4096]) {
                error!("OTA: 扇区写失败 @0x{:05X}: {:?}", abs, e);
                return None;
            }
            written += 1;
            total += SECTOR;
            sector_buf.copy_within(4096..fill, 0);
            fill -= 4096;
            if total - last_log >= 64 * 1024 {
                let pct = (total * 100) / expected;
                info!("OTA: {}% ({}/{}KB)", pct, total / 1024, expected / 1024);
                last_log = total;
            }
        }
    }
    if fill > 0 {
        if written * SECTOR >= APP_PARTITION_SIZE {
            error!("OTA: 镜像超出分区 {}B, 拒绝写入", APP_PARTITION_SIZE);
            return None;
        }
        // 末扇区: 只写实际字节 (Storage 会整扇区擦写, 无需单独 4KB 缓冲)
        let abs = target_base + written * SECTOR;
        hasher.update(&sector_buf[..fill]);
        if let Err(e) = flash.write(abs, &sector_buf[..fill]) {
            error!("OTA: 末扇区写失败 @0x{:05X}: {:?}", abs, e);
            return None;
        }
        written += 1;
        total += fill as u32;
    }
    socket.abort();

    // 结构完整性: 段边界与总长必须收敛到声明值 (镜像本身被截断/损坏时拒绝)
    if !matches!(
        img_check.finish(total as u64),
        xiaozhi_core::image_check::ImageCheck::Complete { .. }
    ) {
        warn!(
            "OTA: 镜像结构不完整 (已收 {}B, 声明 {}B), 拒绝切槽",
            total,
            img_check.declared_len()
        );
        return None;
    }
    // 完整性: 实收必须等于 Content-Length (截断/超长均拒绝, 防半截镜像被 VALID)
    if total != expected {
        warn!(
            "OTA: 镜像不完整 (收到 {}B != Content-Length {}B), 拒绝切槽",
            total, expected
        );
        return None;
    }
    // 可选哈希: 清单提供时必须匹配, 否则拒绝切槽 (Content-Length 不是认证)
    if let Some(want) = expected_sha256 {
        let digest = hasher.finish();
        match xiaozhi_core::udp::decode_hex::<32>(want) {
            Some(h) if h == digest => info!("OTA: SHA-256 校验通过"),
            _ => {
                warn!("OTA: SHA-256 校验失败, 拒绝切槽");
                return None;
            },
        }
    } else {
        info!("OTA: 清单未提供 SHA-256, 仅做长度校验");
    }

    // 6. 擦除目标 otadata 扇区并写 NEW 条目
    //
    // ⚠️ 必须写 NEW(0) 而不是 PENDING_VERIFY(1):
    // 启用 APP_ROLLBACK 的引导器会在每次启动时先把 PENDING_VERIFY 标为
    // ABORTED 并回退; 写 NEW 才会被它改为 PENDING_VERIFY 并首次启动。
    // 未启用回滚的引导器按 seq/crc 选择, NEW 同样可启动。
    // 应用在 WiFi 连通后由 confirm_running_image 写 VALID。
    let entry = ota::OtaDataEntry::new(new_seq, version.as_str(), ota::OtaImageState::New);
    let entry_bytes = entry.to_bytes();
    let entry_abs = OTADATA_BASE + ota::otadata_entry_offset(target_slot);
    let otadata_sector = OTADATA_BASE + target_slot as u32 * SECTOR;
    if let Err(e) =
        embedded_storage::nor_flash::NorFlash::erase(flash, otadata_sector, otadata_sector + SECTOR)
    {
        error!(
            "OTA: otadata 扇区擦除失败 @0x{:05X}: {:?}",
            otadata_sector, e
        );
        return None;
    }
    if let Err(e) = flash.write(entry_abs, &entry_bytes) {
        error!("OTA: otadata 写失败 @0x{:05X}: {:?}", entry_abs, e);
        return None;
    }

    info!(
        "OTA: 完成 ({}KB, {} 扇区), 重启进入 {}...",
        total / 1024,
        written,
        target_name
    );
    Some(version)
}

/// 是否存在已确认 (VALID) 的可启动槽。
///
/// 全新 USB 烧录后 otadata 常为擦除态或仅有一条 NEW/PENDING/ABORTED,
/// 此时失败计数不应阻止升级 (否则历史失败≥3 会让设备永久卡住)。
pub fn has_confirmed_slot(flash: &mut FlashStorage<'_>) -> bool {
    let mut e0 = [0u8; 32];
    let mut e1 = [0u8; 32];
    if flash.read(OTADATA_BASE, &mut e0).is_err()
        || flash
            .read(OTADATA_BASE + ota::otadata_entry_offset(1), &mut e1)
            .is_err()
    {
        return false;
    }
    [e0, e1]
        .iter()
        .map(|b| ota::OtaDataEntry::from_bytes(b))
        .any(|e| e.is_valid())
}

/// 是否应跳过该版本的 OTA 尝试 (同版本连续失败 ≥ [`OTA_FAIL_LIMIT`] 次)
pub fn should_skip(flash: &mut FlashStorage<'_>, version: &str) -> bool {
    match load_fail_record(flash) {
        Some((v, count)) if count >= OTA_FAIL_LIMIT && v == version => {
            warn!("OTA: 版本 {} 已连续失败 {} 次, 本次跳过", version, count);
            true
        },
        _ => false,
    }
}

/// 记录一次该版本的烧写失败 (跨重启累计; 成功路径会复位, 无需清零)
pub fn record_failure(flash: &mut FlashStorage<'_>, version: &str) {
    let (prev_ver, prev_count) = load_fail_record(flash).unwrap_or((heapless::String::new(), 0));
    let count = if prev_ver.as_str() == version {
        prev_count.saturating_add(1)
    } else {
        1
    };
    save_fail_record(flash, version, count);
}

fn load_fail_record(flash: &mut FlashStorage<'_>) -> Option<(heapless::String<32>, u8)> {
    let mut buf = [0u8; ota::FAILURE_RECORD_SIZE];
    flash.read(OTA_FAIL_SECTOR, &mut buf).ok()?;
    ota::decode_failure_record(&buf)
}

fn save_fail_record(flash: &mut FlashStorage<'_>, version: &str, count: u8) {
    // 只写 40B 记录, 不要 4KB 静态 (主任务栈吃紧)
    let buf = ota::encode_failure_record(version, count);
    // Storage::write 对非扇区对齐会整扇区 RMW, 40B 足够
    if let Err(e) = flash.write(OTA_FAIL_SECTOR, &buf) {
        error!("OTA: 失败计数写入失败: {:?}", e);
    }
}

/// 逐字节追加到 resp (容量满即停); 保持原始字节, 由调用方统一做 UTF-8 校验
fn push_bytes(resp: &mut heapless::Vec<u8, 2048>, chunk: &[u8]) {
    for b in chunk {
        if resp.push(*b).is_err() {
            return;
        }
    }
}

async fn write_all(socket: &mut TcpSocket<'_>, mut data: &[u8]) -> Result<(), ()> {
    while !data.is_empty() {
        let n = socket
            .write_with(|buf| {
                let n = usize::min(buf.len(), data.len());
                buf[..n].copy_from_slice(&data[..n]);
                (n, n)
            })
            .await
            .map_err(|_| {
                error!("OTA: 请求发送失败");
            })?;
        if n == 0 {
            return Err(());
        }
        data = &data[n..];
    }
    Ok(())
}

/// 启动确认: 若当前活动条目为 NEW 或 PENDING_VERIFY, 在 WiFi 连通后写 VALID。
///
/// NEW 对应未启用回滚引导器（状态不会被引导器改写）；PENDING_VERIFY 对应
/// 已启用回滚引导器（首次启动时由 NEW 转换）。两者都必须在运行稳定后确认。
/// 成功返回确认的 seq; 无待确认条目返回 None。
pub fn confirm_running_image(flash: &mut FlashStorage<'static>) -> Option<u32> {
    // 两条目各占一扇区 (4KB 间距), 不能按相邻 32B 读
    let mut b0 = [0xFFu8; 32];
    flash.read(OTADATA_BASE, &mut b0).ok()?;
    let mut b1 = [0xFFu8; 32];
    flash.read(OTADATA_BASE + SECTOR, &mut b1).ok()?;
    let e0 = ota::OtaDataEntry::from_bytes(&b0);
    let e1 = ota::OtaDataEntry::from_bytes(&b1);
    let (slot, entry) = if e0.needs_confirm() {
        (0usize, e0)
    } else if e1.needs_confirm() {
        (1usize, e1)
    } else {
        return None;
    };
    // 版本必须匹配当前运行镜像: 回滚后的旧应用不能把坏镜像的条目确认掉。
    // label 在 otadata 中只有 19 字节, 必须用同一截断规则构造期望值比较,
    // 否则版本串 ≥20 字符时确认永远失败, 条目停在 PENDING_VERIFY。
    let running = env!("CARGO_PKG_VERSION");
    let expected = ota::OtaDataEntry::new(0, running, ota::OtaImageState::Valid);
    if entry.label_str() != expected.label_str() {
        warn!(
            "OTA: 忽略不匹配的待确认条目 (label={}, running={})",
            entry.label_str(),
            expected.label_str()
        );
        return None;
    }
    // 写回同一条目: 另一条保留旧的 VALID 作为回滚候选
    let abs = OTADATA_BASE + slot as u32 * SECTOR;
    if embedded_storage::nor_flash::NorFlash::erase(flash, abs, abs + SECTOR).is_err() {
        error!("OTA: 确认镜像时擦除 otadata 失败");
        return None;
    }
    let valid = ota::OtaDataEntry::new(entry.ota_seq, entry.label_str(), ota::OtaImageState::Valid);
    if flash.write(abs, &valid.to_bytes()).is_err() {
        error!("OTA: 确认镜像写 VALID 失败");
        return None;
    }
    info!("OTA: 已确认运行镜像 seq={}", entry.ota_seq);
    Some(entry.ota_seq)
}
