//! 屏幕拓扑与边缘切换判定。
//!
//! 这里决定「光标什么时候离开本机」以及「到达对端时落在哪里」。它完全不碰
//! 操作系统 API，因此切换逻辑——最容易出体感 bug 的部分——可以被完整测试。
//!
//! 两个刻意的设计（见 `docs/kvm-design.md` §8.3）：
//!
//! - **迟滞**：光标必须先贴到边缘，再继续朝外推够 `threshold` 的累计位移才切换。
//!   只判断「坐标越界」会让人在边缘正常操作时被频繁误切。
//! - **预热**：进入 `PREWARM_DISTANCE` 且朝向链接边缘时提前通知对端，
//!   把注入路径的冷启动成本挪出切换的关键路径。

use uuid::Uuid;

/// 触发切换所需的、贴边后继续朝外推的累计像素。
pub const DEFAULT_SWITCH_THRESHOLD: i32 = 24;

/// 距离链接边缘多远开始发预热包。
pub const PREWARM_DISTANCE: i32 = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }

    /// 线上用的紧凑编码（2 位）。
    pub fn index(self) -> u8 {
        match self {
            Self::Left => 0,
            Self::Right => 1,
            Self::Top => 2,
            Self::Bottom => 3,
        }
    }

    pub fn from_index(index: u8) -> Self {
        match index & 0b11 {
            0 => Self::Left,
            1 => Self::Right,
            2 => Self::Top,
            _ => Self::Bottom,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Screen {
    pub width: i32,
    pub height: i32,
}

/// 一条链接：本机的某条边通向某台设备的对边。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Link {
    pub edge: Edge,
    pub peer: Uuid,
    /// 沿边方向的偏移，用于两块屏幕没有对齐时的落点修正。
    pub offset: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub x: i32,
    pub y: i32,
}

/// 边缘判定的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// 什么也不做。
    Stay,
    /// 光标正朝某条链接边缘接近，应当给对端发预热包。
    Prewarm { peer: Uuid },
    /// 切换：焦点交给 `peer`，光标从对边的 `entry` 位置进入。
    Switch {
        peer: Uuid,
        edge: Edge,
        entry: Cursor,
    },
}

pub struct Layout {
    screen: Screen,
    links: Vec<Link>,
    threshold: i32,
    cursor: Cursor,
    /// 贴边之后累计的、朝屏幕外的推进量。
    pressure: i32,
    /// 当前正在积累压力的边；换边会清零，避免沿边滑动时错误累加。
    pressing: Option<Edge>,
}

impl Layout {
    pub fn new(screen: Screen, links: Vec<Link>, threshold: i32) -> Self {
        Self {
            screen,
            links,
            threshold: threshold.max(1),
            cursor: Cursor {
                x: screen.width / 2,
                y: screen.height / 2,
            },
            pressure: 0,
            pressing: None,
        }
    }

    pub fn cursor(&self) -> Cursor {
        self.cursor
    }

    pub fn screen(&self) -> Screen {
        self.screen
    }

    /// 把光标放到指定位置并清空迟滞状态。焦点回到本机时调用。
    pub fn place(&mut self, cursor: Cursor) {
        self.cursor = Cursor {
            x: cursor.x.clamp(0, self.screen.width - 1),
            y: cursor.y.clamp(0, self.screen.height - 1),
        };
        self.pressure = 0;
        self.pressing = None;
    }

    pub fn link_for(&self, edge: Edge) -> Option<&Link> {
        self.links.iter().find(|link| link.edge == edge)
    }

    /// 光标当前位置沿 `edge` 的比例，用于跨屏落点交接。
    ///
    /// 左右边看纵向位置，上下边看横向位置。
    pub fn fraction_along(&self, edge: Edge) -> f32 {
        let (position, span) = match edge {
            Edge::Left | Edge::Right => (self.cursor.y, self.screen.height - 1),
            Edge::Top | Edge::Bottom => (self.cursor.x, self.screen.width - 1),
        };
        if span <= 0 {
            return 0.0;
        }
        (position as f32 / span as f32).clamp(0.0, 1.0)
    }

    /// 由「进入边 + 沿边比例」算出本机屏幕上的落点。
    ///
    /// 从左边进入就贴着左边缘，以此类推——这样光标看起来是连续地滑进来的。
    pub fn entry_from_fraction(&self, edge: Edge, fraction: f32) -> Cursor {
        let fraction = fraction.clamp(0.0, 1.0);
        let width = self.screen.width - 1;
        let height = self.screen.height - 1;
        match edge {
            Edge::Left => Cursor {
                x: 0,
                y: (fraction * height as f32).round() as i32,
            },
            Edge::Right => Cursor {
                x: width,
                y: (fraction * height as f32).round() as i32,
            },
            Edge::Top => Cursor {
                x: (fraction * width as f32).round() as i32,
                y: 0,
            },
            Edge::Bottom => Cursor {
                x: (fraction * width as f32).round() as i32,
                y: height,
            },
        }
    }

    /// 消费一次鼠标位移，返回是否要预热或切换。
    pub fn advance(&mut self, dx: i32, dy: i32) -> Decision {
        let before = self.cursor;
        self.cursor = Cursor {
            x: (before.x + dx).clamp(0, self.screen.width - 1),
            y: (before.y + dy).clamp(0, self.screen.height - 1),
        };

        // 只有「已经贴边」且「仍在朝外推」才累计压力。
        let outward = self.outward_edge(dx, dy);
        match outward {
            Some(edge) if self.link_for(edge).is_some() => {
                if self.pressing != Some(edge) {
                    self.pressing = Some(edge);
                    self.pressure = 0;
                }
                self.pressure += Self::outward_amount(edge, dx, dy);
                if self.pressure >= self.threshold {
                    let link = *self.link_for(edge).expect("上面刚判断过存在");
                    self.pressure = 0;
                    self.pressing = None;
                    return Decision::Switch {
                        peer: link.peer,
                        edge,
                        entry: self.entry_point(edge, link.offset),
                    };
                }
                return Decision::Stay;
            }
            _ => {
                self.pressure = 0;
                self.pressing = None;
            }
        }

        // 没贴边时，判断是否值得预热。
        if let Some(link) = self.approaching(dx, dy) {
            return Decision::Prewarm { peer: link.peer };
        }
        Decision::Stay
    }

    /// 光标已经贴在哪条边上，且这次位移仍朝那条边外侧。
    fn outward_edge(&self, dx: i32, dy: i32) -> Option<Edge> {
        if self.cursor.x == 0 && dx < 0 {
            Some(Edge::Left)
        } else if self.cursor.x == self.screen.width - 1 && dx > 0 {
            Some(Edge::Right)
        } else if self.cursor.y == 0 && dy < 0 {
            Some(Edge::Top)
        } else if self.cursor.y == self.screen.height - 1 && dy > 0 {
            Some(Edge::Bottom)
        } else {
            None
        }
    }

    fn outward_amount(edge: Edge, dx: i32, dy: i32) -> i32 {
        match edge {
            Edge::Left => -dx,
            Edge::Right => dx,
            Edge::Top => -dy,
            Edge::Bottom => dy,
        }
    }

    /// 是否正在接近某条链接边缘：距离够近，且这次位移朝着它。
    fn approaching(&self, dx: i32, dy: i32) -> Option<&Link> {
        self.links.iter().find(|link| {
            let (distance, moving_toward) = match link.edge {
                Edge::Left => (self.cursor.x, dx < 0),
                Edge::Right => (self.screen.width - 1 - self.cursor.x, dx > 0),
                Edge::Top => (self.cursor.y, dy < 0),
                Edge::Bottom => (self.screen.height - 1 - self.cursor.y, dy > 0),
            };
            moving_toward && distance <= PREWARM_DISTANCE
        })
    }

    /// 光标进入对端时的落点：沿边方向保持当前位置并叠加链接偏移。
    ///
    /// 返回的是「相对于对端屏幕边缘」的坐标，真实落点由对端按自己的分辨率钳制。
    fn entry_point(&self, edge: Edge, offset: i32) -> Cursor {
        match edge {
            Edge::Left | Edge::Right => Cursor {
                x: 0,
                y: self.cursor.y + offset,
            },
            Edge::Top | Edge::Bottom => Cursor {
                x: self.cursor.x + offset,
                y: 0,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer() -> Uuid {
        Uuid::from_u128(1)
    }

    fn layout_with_right_link() -> Layout {
        Layout::new(
            Screen {
                width: 1920,
                height: 1080,
            },
            vec![Link {
                edge: Edge::Right,
                peer: peer(),
                offset: 0,
            }],
            DEFAULT_SWITCH_THRESHOLD,
        )
    }

    #[test]
    fn reaching_the_edge_alone_does_not_switch() {
        let mut layout = layout_with_right_link();
        layout.place(Cursor { x: 1900, y: 500 });
        // 一次位移把光标推到最右列，但还没有「继续朝外推」的累计量。
        assert_eq!(layout.advance(19, 0), Decision::Stay);
        assert_eq!(layout.cursor().x, 1919);
    }

    #[test]
    fn sustained_outward_pressure_switches() {
        let mut layout = layout_with_right_link();
        layout.place(Cursor { x: 1919, y: 500 });

        // 累计推进必须达到阈值才切换。
        assert_eq!(layout.advance(10, 0), Decision::Stay);
        assert_eq!(layout.advance(10, 0), Decision::Stay);
        assert_eq!(
            layout.advance(10, 0),
            Decision::Switch {
                peer: peer(),
                edge: Edge::Right,
                entry: Cursor { x: 0, y: 500 },
            }
        );
    }

    #[test]
    fn pressure_resets_when_moving_back_inward() {
        let mut layout = layout_with_right_link();
        layout.place(Cursor { x: 1919, y: 500 });
        assert_eq!(layout.advance(20, 0), Decision::Stay);
        // 往回走一下，之前积累的压力必须清零，否则用户会莫名其妙被切走。
        layout.advance(-50, 0);
        layout.place(Cursor { x: 1919, y: 500 });
        assert_eq!(layout.advance(20, 0), Decision::Stay);
    }

    #[test]
    fn sliding_along_the_edge_does_not_accumulate() {
        let mut layout = layout_with_right_link();
        layout.place(Cursor { x: 1919, y: 500 });
        // 纯垂直移动不是朝外推，不应累计压力。
        for _ in 0..50 {
            assert_eq!(layout.advance(0, 5), Decision::Stay);
        }
    }

    #[test]
    fn edges_without_a_link_never_switch() {
        let mut layout = layout_with_right_link();
        layout.place(Cursor { x: 0, y: 500 });
        for _ in 0..20 {
            assert_eq!(layout.advance(-30, 0), Decision::Stay);
        }
    }

    #[test]
    fn approaching_a_linked_edge_prewarms() {
        let mut layout = layout_with_right_link();
        layout.place(Cursor { x: 1850, y: 500 });
        assert_eq!(layout.advance(5, 0), Decision::Prewarm { peer: peer() });

        // 远离时不预热。
        layout.place(Cursor { x: 100, y: 500 });
        assert_eq!(layout.advance(5, 0), Decision::Stay);

        // 距离够近但朝反方向走，也不预热。
        layout.place(Cursor { x: 1850, y: 500 });
        assert_eq!(layout.advance(-5, 0), Decision::Stay);
    }

    #[test]
    fn cursor_never_leaves_the_screen() {
        let mut layout = layout_with_right_link();
        layout.place(Cursor { x: 10, y: 10 });
        layout.advance(-10_000, -10_000);
        assert_eq!(layout.cursor(), Cursor { x: 0, y: 0 });

        layout.place(Cursor { x: 10, y: 10 });
        layout.advance(10_000, 10_000);
        assert_eq!(layout.cursor(), Cursor { x: 1919, y: 1079 });
    }

    #[test]
    fn place_clamps_and_clears_hysteresis() {
        let mut layout = layout_with_right_link();
        layout.place(Cursor { x: 1919, y: 500 });
        layout.advance(20, 0);
        // 重新放置应清空压力：下一次推进要从零开始重新累计。
        layout.place(Cursor { x: 99_999, y: -5 });
        assert_eq!(layout.cursor(), Cursor { x: 1919, y: 0 });
        assert_eq!(layout.advance(20, 0), Decision::Stay);
    }

    #[test]
    fn entry_point_follows_the_link_offset() {
        let mut layout = Layout::new(
            Screen {
                width: 1920,
                height: 1080,
            },
            vec![Link {
                edge: Edge::Bottom,
                peer: peer(),
                offset: -200,
            }],
            10,
        );
        layout.place(Cursor { x: 800, y: 1079 });
        assert_eq!(
            layout.advance(0, 15),
            Decision::Switch {
                peer: peer(),
                edge: Edge::Bottom,
                entry: Cursor { x: 600, y: 0 },
            }
        );
    }

    #[test]
    fn switching_edges_restarts_the_pressure_count() {
        let mut layout = Layout::new(
            Screen {
                width: 100,
                height: 100,
            },
            vec![
                Link {
                    edge: Edge::Right,
                    peer: peer(),
                    offset: 0,
                },
                Link {
                    edge: Edge::Top,
                    peer: Uuid::from_u128(2),
                    offset: 0,
                },
            ],
            20,
        );
        // 在右边缘攒一半压力。
        layout.place(Cursor { x: 99, y: 50 });
        assert_eq!(layout.advance(10, 0), Decision::Stay);
        // 跑到上边缘：压力必须重置，不能把右边缘的累计量带过来直接触发。
        layout.place(Cursor { x: 50, y: 0 });
        assert_eq!(layout.advance(0, -10), Decision::Stay);
    }

    #[test]
    fn edge_opposites_are_symmetric() {
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            assert_eq!(edge.opposite().opposite(), edge);
            assert_ne!(edge.opposite(), edge);
        }
    }

    #[test]
    fn edge_indices_round_trip() {
        for edge in [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom] {
            assert_eq!(Edge::from_index(edge.index()), edge);
        }
    }

    #[test]
    fn fraction_reflects_position_along_the_edge() {
        let mut layout = layout_with_right_link();
        layout.place(Cursor { x: 1919, y: 0 });
        assert!((layout.fraction_along(Edge::Right) - 0.0).abs() < 0.001);
        layout.place(Cursor { x: 1919, y: 1079 });
        assert!((layout.fraction_along(Edge::Right) - 1.0).abs() < 0.001);
        layout.place(Cursor { x: 960, y: 539 });
        assert!((layout.fraction_along(Edge::Bottom) - 0.5).abs() < 0.01);
    }

    #[test]
    fn entry_point_lands_on_the_entering_edge() {
        let layout = layout_with_right_link();
        assert_eq!(
            layout.entry_from_fraction(Edge::Left, 0.0),
            Cursor { x: 0, y: 0 }
        );
        assert_eq!(
            layout.entry_from_fraction(Edge::Left, 1.0),
            Cursor { x: 0, y: 1079 }
        );
        assert_eq!(
            layout.entry_from_fraction(Edge::Right, 0.5),
            Cursor { x: 1919, y: 540 }
        );
        assert_eq!(
            layout.entry_from_fraction(Edge::Top, 0.0),
            Cursor { x: 0, y: 0 }
        );
        assert_eq!(
            layout.entry_from_fraction(Edge::Bottom, 1.0),
            Cursor { x: 1919, y: 1079 }
        );
    }

    #[test]
    fn fraction_survives_a_resolution_change() {
        // 关键性质：比例在不同分辨率的两台机器之间保持视觉对应。
        let tall = Layout::new(
            Screen {
                width: 1920,
                height: 1080,
            },
            vec![],
            24,
        );
        let short = Layout::new(
            Screen {
                width: 1280,
                height: 720,
            },
            vec![],
            24,
        );
        let entry_tall = tall.entry_from_fraction(Edge::Left, 0.5);
        let entry_short = short.entry_from_fraction(Edge::Left, 0.5);
        assert_eq!(entry_tall.y, 540);
        assert_eq!(entry_short.y, 360);
    }

    #[test]
    fn out_of_range_fractions_are_clamped() {
        let layout = layout_with_right_link();
        assert_eq!(
            layout.entry_from_fraction(Edge::Left, -5.0),
            Cursor { x: 0, y: 0 }
        );
        assert_eq!(
            layout.entry_from_fraction(Edge::Left, 9.0),
            Cursor { x: 0, y: 1079 }
        );
    }
}
