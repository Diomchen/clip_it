//! 捕获线程与网络线程之间的单生产者单消费者环形队列。
//!
//! 输入热路径不允许加锁、分配或调用会阻塞的 API（`docs/kvm-design.md` §5），
//! 而捕获回调（Windows 低级钩子、macOS `CGEventTap`）本身运行在对延迟极度敏感
//! 的上下文里——在里面等一把互斥锁会直接拖慢整个系统的输入响应。
//!
//! 这里利用一个事实：单个输入事件正好能打包进 64 位（见 `capture` 模块），
//! 于是队列可以只用 `[AtomicU64]` 实现，**不需要任何 `unsafe`**。槽位数组在
//! 启动时一次性分配，之后每次收发都只是原子读写。

use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

struct Ring {
    slots: Box<[AtomicU64]>,
    mask: usize,
    /// 生产者写入位置。只有生产者线程会 store。
    head: AtomicUsize,
    /// 消费者读取位置。只有消费者线程会 store。
    tail: AtomicUsize,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        let capacity = capacity.next_power_of_two().max(2);
        let slots = (0..capacity).map(|_| AtomicU64::new(0)).collect();
        Self {
            slots,
            mask: capacity - 1,
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    fn push(&self, value: u64) -> bool {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= self.slots.len() {
            return false;
        }
        self.slots[head & self.mask].store(value, Ordering::Relaxed);
        // Release 保证槽位写入先于 head 发布可见，消费者据此安全读取。
        self.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }

    fn pop(&self) -> Option<u64> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if tail == head {
            return None;
        }
        let value = self.slots[tail & self.mask].load(Ordering::Relaxed);
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    fn len(&self) -> usize {
        self.head
            .load(Ordering::Acquire)
            .wrapping_sub(self.tail.load(Ordering::Acquire))
    }
}

/// 生产者端。刻意不实现 `Clone`：多生产者会破坏 SPSC 的正确性。
pub struct Producer {
    ring: Arc<Ring>,
    /// 队列满而被丢弃的事件数，用于诊断。
    dropped: AtomicUsize,
}

impl Producer {
    /// 投递一个事件。队列满时返回 `false` 并计数，**绝不阻塞**。
    ///
    /// 丢事件本身是可接受的：接收端的关键帧与累计计数器会把状态补回来
    /// （`docs/kvm-design.md` §7.3）。在捕获回调里阻塞则不可接受。
    pub fn push(&self, value: u64) -> bool {
        if self.ring.push(value) {
            true
        } else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// 消费者端。同样不实现 `Clone`。
pub struct Consumer {
    ring: Arc<Ring>,
}

impl Consumer {
    pub fn pop(&self) -> Option<u64> {
        self.ring.pop()
    }

    /// 一次尽可能多地取出事件，填进调用方的固定缓冲。返回取出的数量。
    pub fn drain(&self, out: &mut [u64]) -> usize {
        let mut count = 0;
        while count < out.len() {
            match self.ring.pop() {
                Some(value) => {
                    out[count] = value;
                    count += 1;
                }
                None => break,
            }
        }
        count
    }

    pub fn len(&self) -> usize {
        self.ring.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// 建一对收发端。`capacity` 会向上取整到 2 的幂。
pub fn channel(capacity: usize) -> (Producer, Consumer) {
    let ring = Arc::new(Ring::new(capacity));
    (
        Producer {
            ring: Arc::clone(&ring),
            dropped: AtomicUsize::new(0),
        },
        Consumer { ring },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_in_order() {
        let (producer, consumer) = channel(8);
        for value in 1..=5_u64 {
            assert!(producer.push(value));
        }
        for value in 1..=5_u64 {
            assert_eq!(consumer.pop(), Some(value));
        }
        assert_eq!(consumer.pop(), None);
    }

    #[test]
    fn capacity_rounds_up_to_a_power_of_two() {
        let (producer, consumer) = channel(5);
        // 5 向上取整到 8，因此能装下 8 个。
        for value in 0..8_u64 {
            assert!(producer.push(value), "第 {value} 个应当能放进去");
        }
        assert!(!producer.push(99), "第 9 个必须被拒绝");
        assert_eq!(consumer.len(), 8);
    }

    #[test]
    fn full_queue_drops_instead_of_blocking() {
        let (producer, consumer) = channel(2);
        assert!(producer.push(1));
        assert!(producer.push(2));
        assert!(!producer.push(3));
        assert_eq!(producer.dropped(), 1);
        // 已在队列中的数据不受影响。
        assert_eq!(consumer.pop(), Some(1));
        assert_eq!(consumer.pop(), Some(2));
        // 腾出空间后又能继续写入。
        assert!(producer.push(4));
        assert_eq!(consumer.pop(), Some(4));
    }

    #[test]
    fn indices_wrap_around_many_times() {
        let (producer, consumer) = channel(4);
        // 反复填满取空，验证 head/tail 绕过容量后仍然对齐。
        for round in 0..1000_u64 {
            assert!(producer.push(round));
            assert_eq!(consumer.pop(), Some(round));
        }
        assert!(consumer.is_empty());
    }

    #[test]
    fn zero_is_a_valid_payload() {
        // 队列用 head/tail 判空，不依赖哨兵值，因此 0 是合法数据。
        let (producer, consumer) = channel(4);
        assert!(producer.push(0));
        assert_eq!(consumer.pop(), Some(0));
        assert_eq!(consumer.pop(), None);
    }

    #[test]
    fn drain_fills_the_caller_buffer() {
        let (producer, consumer) = channel(16);
        for value in 0..5_u64 {
            producer.push(value);
        }
        let mut buffer = [0_u64; 3];
        assert_eq!(consumer.drain(&mut buffer), 3);
        assert_eq!(buffer, [0, 1, 2]);
        assert_eq!(consumer.drain(&mut buffer), 2);
        assert_eq!(buffer[..2], [3, 4]);
        assert_eq!(consumer.drain(&mut buffer), 0);
    }

    #[test]
    fn survives_a_real_producer_and_consumer_thread() {
        const TOTAL: u64 = 100_000;
        let (producer, consumer) = channel(64);

        let writer = std::thread::spawn(move || {
            let mut sent = 0_u64;
            while sent < TOTAL {
                if producer.push(sent) {
                    sent += 1;
                } else {
                    std::thread::yield_now();
                }
            }
        });

        let mut expected = 0_u64;
        while expected < TOTAL {
            match consumer.pop() {
                // 顺序必须严格保持，且一个不漏。
                Some(value) => {
                    assert_eq!(value, expected);
                    expected += 1;
                }
                None => std::thread::yield_now(),
            }
        }
        writer.join().unwrap();
        assert!(consumer.is_empty());
    }
}
