//! KVM 延迟基准：`docs/kvm-design.md` §13 的「方法 A」。
//!
//! 它测的是**传输往返**——编码、MAC、系统调用、链路、解码、自愈状态机——不含
//! 输入捕获与注入的操作系统开销。因此它的用途是回归测试与 CI 门禁，
//! **不能用于对外宣称端到端延迟**。对外数字必须用方法 B（外部 HID 事件源 +
//! 双 GPIO 时间戳）测得。
//!
//! 基准密钥是源码里的常量，不是配对密钥。回显端只回送 MAC 校验通过的包，
//! 且回包与来包等长（无放大），但它仍然是一个显式开启、仅供测量的端点，
//! M5 引入配对会话后应当由真实会话取代。

use std::{
    net::SocketAddr,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};

use super::{
    net::{InputSocket, Sender},
    wire::{MAX_PACKET_LEN, WireError, decode},
};

/// 仅用于基准的固定密钥。它不保护任何真实输入，只用来把回显端与随机流量隔开。
const BENCH_KEY: [u8; 32] = *b"clipit-kvm-benchmark-key-v1-----";

const WARMUP_FRACTION: usize = 20; // 丢弃前 1/20 作为预热

#[derive(Debug)]
pub struct Report {
    pub samples: usize,
    pub lost: usize,
    pub p50: Duration,
    pub p99: Duration,
    pub p999: Duration,
    pub max: Duration,
}

impl std::fmt::Display for Report {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "样本 {} · 丢包 {} · P50 {:.3} ms · P99 {:.3} ms · P99.9 {:.3} ms · 最大 {:.3} ms",
            self.samples,
            self.lost,
            self.p50.as_secs_f64() * 1000.0,
            self.p99.as_secs_f64() * 1000.0,
            self.p999.as_secs_f64() * 1000.0,
            self.max.as_secs_f64() * 1000.0,
        )
    }
}

/// 回显端：收到 MAC 校验通过的包就原样回送。仅供跨机基准使用。
pub fn run_echo(port: u16) -> Result<()> {
    let socket = InputSocket::bind(port)?;
    println!(
        "KVM 基准回显端正在监听 {}（仅用于延迟测量，不是输入会话）",
        socket.local_addr()?
    );
    let mut buffer = [0_u8; MAX_PACKET_LEN];
    loop {
        let (length, peer) = match socket.recv_from(&mut buffer) {
            Ok(value) => value,
            Err(error) => {
                eprintln!("KVM 回显端接收失败: {error}");
                continue;
            }
        };
        // 只回送能通过校验的包：避免把这个端口变成任意流量的反射器。
        if decode(&buffer[..length], &BENCH_KEY).is_err() {
            continue;
        }
        if let Err(error) = socket.send_to(&buffer[..length], peer) {
            eprintln!("KVM 回显端发送失败: {error}");
        }
    }
}

/// 跑一轮往返基准。`target` 为空时在本进程内起一个回环回显线程。
pub fn run(target: Option<SocketAddr>, packets: usize) -> Result<Report> {
    if packets == 0 {
        bail!("基准包数必须大于 0");
    }

    // 会话运行期间捕获后端会把定时器精度提到 1 ms（`winsys::TimerResolution`）。
    // 基准若不做同样的事，量到的就不是会话的真实条件：Windows 默认 15.6 ms 的
    // 调度粒度会给回环往返凭空加上十几毫秒的尾部。
    #[cfg(target_os = "windows")]
    let _timer = crate::kvm::winsys::TimerResolution::acquire();

    let target = match target {
        Some(address) => address,
        None => {
            let echo = InputSocket::bind(0)?;
            let address = echo.local_addr()?;
            std::thread::spawn(move || {
                let mut buffer = [0_u8; MAX_PACKET_LEN];
                while let Ok((length, peer)) = echo.recv_from(&mut buffer) {
                    if decode(&buffer[..length], &BENCH_KEY).is_ok() {
                        let _ = echo.send_to(&buffer[..length], peer);
                    }
                }
            });
            SocketAddr::from(([127, 0, 0, 1], address.port()))
        }
    };

    let socket = InputSocket::bind(0)?;
    socket.connect(target)?;
    // 超时既防止对端不存在时永久阻塞，也把丢包变成可计数的事件。
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;

    let mut sender = Sender::new(0xB0B0, BENCH_KEY);
    let mut buffer = [0_u8; MAX_PACKET_LEN];
    let mut samples = Vec::with_capacity(packets);
    let mut lost = 0_usize;

    for _ in 0..packets {
        sender.accumulate_motion(1, 0);
        let bytes = sender
            .build(&[], 0)
            .map_err(|error: WireError| anyhow::anyhow!("组装基准包失败: {error}"))?;
        let started = Instant::now();
        socket.send(bytes).context("发送基准包失败")?;
        match socket.recv_from(&mut buffer) {
            Ok(_) => samples.push(started.elapsed()),
            Err(_) => lost += 1,
        }
    }

    if samples.is_empty() {
        bail!("没有收到任何回包；请确认对端已运行 `clip-it kvm listen`");
    }

    let warmup = samples.len() / WARMUP_FRACTION;
    let mut measured = samples.split_off(warmup.min(samples.len().saturating_sub(1)));
    measured.sort_unstable();

    Ok(Report {
        samples: measured.len(),
        lost,
        p50: percentile(&measured, 50.0),
        p99: percentile(&measured, 99.0),
        p999: percentile(&measured, 99.9),
        max: *measured.last().expect("已确认非空"),
    })
}

/// 最近秩法：不插值，避免在小样本上造出实际未观测到的数字。
fn percentile(sorted: &[Duration], quantile: f64) -> Duration {
    let rank = (quantile / 100.0 * sorted.len() as f64).ceil() as usize;
    let index = rank.saturating_sub(1).min(sorted.len() - 1);
    sorted[index]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_nearest_rank() {
        let samples: Vec<Duration> = (1..=100).map(Duration::from_micros).collect();
        assert_eq!(percentile(&samples, 50.0), Duration::from_micros(50));
        assert_eq!(percentile(&samples, 99.0), Duration::from_micros(99));
        assert_eq!(percentile(&samples, 100.0), Duration::from_micros(100));
    }

    #[test]
    fn percentile_handles_a_single_sample() {
        let samples = [Duration::from_micros(7)];
        assert_eq!(percentile(&samples, 99.9), Duration::from_micros(7));
    }

    #[test]
    fn loopback_benchmark_completes_and_reports() {
        let report = run(None, 200).unwrap();
        assert!(report.samples > 0);
        assert_eq!(report.lost, 0, "回环链路不应丢包");
        assert!(report.p50 <= report.p99);
        assert!(report.p99 <= report.max);
    }

    #[test]
    fn zero_packets_is_rejected() {
        assert!(run(None, 0).is_err());
    }
}
