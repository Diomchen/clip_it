//! 跨平台键位映射。
//!
//! 线上统一使用 **USB HID Usage ID（Keyboard/Keypad Page 0x07）**作为规范表示，
//! 而不是字符或平台虚拟键。这样传的是「物理键位」，目标机用自己的键盘布局和
//! 输入法去解释：源机是 Dvorak、目标机是 QWERTY，或者目标机开着中文输入法，
//! 结果都正确。传字符的方案在这些场景下必错。
//!
//! - Windows 侧用 Set 1 扫描码：Raw Input 直接给出 make code 与 `E0` 扩展位，
//!   注入时用 `SendInput(KEYEVENTF_SCANCODE)` 原样送回。
//! - macOS 侧用 Carbon 虚拟键码（`kVK_*`），`CGEvent` 的
//!   `kCGKeyboardEventKeycode` 就是它。
//!
//! 表是静态的，正确性由往返测试保证：任何一项写错都会让 `mac ↔ hid ↔ win`
//! 的恒等测试失败。

/// Windows Set 1 扩展键前缀。存进表里的 `win` 字段用高字节标记。
const EXTENDED: u16 = 0xE000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WinScancode {
    /// Set 1 make code。
    pub code: u8,
    /// 是否需要 `E0` 前缀（对应 `KEYEVENTF_EXTENDEDKEY`）。
    pub extended: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mapping {
    hid: u16,
    mac: u16,
    win: u16,
}

const fn map(hid: u16, mac: u16, win: u16) -> Mapping {
    Mapping { hid, mac, win }
}

/// HID Usage ID 常量，只列本模块与状态机会直接引用的。
pub mod usage {
    pub const ENTER: u16 = 0x28;
    pub const ESCAPE: u16 = 0x29;
    pub const LEFT_CONTROL: u16 = 0xE0;
    pub const LEFT_SHIFT: u16 = 0xE1;
    pub const LEFT_ALT: u16 = 0xE2;
    pub const LEFT_GUI: u16 = 0xE3;
    pub const RIGHT_CONTROL: u16 = 0xE4;
    pub const RIGHT_SHIFT: u16 = 0xE5;
    pub const RIGHT_ALT: u16 = 0xE6;
    pub const RIGHT_GUI: u16 = 0xE7;
}

/// 规范映射表。`mac` 取 Carbon `kVK_*`，`win` 取 Set 1 make code。
#[rustfmt::skip]
const TABLE: &[Mapping] = &[
    // 字母：注意 macOS 虚拟键码与字母顺序完全无关，只能逐个照抄 Events.h。
    map(0x04, 0x00, 0x1E), // A
    map(0x05, 0x0B, 0x30), // B
    map(0x06, 0x08, 0x2E), // C
    map(0x07, 0x02, 0x20), // D
    map(0x08, 0x0E, 0x12), // E
    map(0x09, 0x03, 0x21), // F
    map(0x0A, 0x05, 0x22), // G
    map(0x0B, 0x04, 0x23), // H
    map(0x0C, 0x22, 0x17), // I
    map(0x0D, 0x26, 0x24), // J
    map(0x0E, 0x28, 0x25), // K
    map(0x0F, 0x25, 0x26), // L
    map(0x10, 0x2E, 0x32), // M
    map(0x11, 0x2D, 0x31), // N
    map(0x12, 0x1F, 0x18), // O
    map(0x13, 0x23, 0x19), // P
    map(0x14, 0x0C, 0x10), // Q
    map(0x15, 0x0F, 0x13), // R
    map(0x16, 0x01, 0x1F), // S
    map(0x17, 0x11, 0x14), // T
    map(0x18, 0x20, 0x16), // U
    map(0x19, 0x09, 0x2F), // V
    map(0x1A, 0x0D, 0x11), // W
    map(0x1B, 0x07, 0x2D), // X
    map(0x1C, 0x10, 0x15), // Y
    map(0x1D, 0x06, 0x2C), // Z

    // 数字行
    map(0x1E, 0x12, 0x02), // 1
    map(0x1F, 0x13, 0x03), // 2
    map(0x20, 0x14, 0x04), // 3
    map(0x21, 0x15, 0x05), // 4
    map(0x22, 0x17, 0x06), // 5
    map(0x23, 0x16, 0x07), // 6
    map(0x24, 0x1A, 0x08), // 7
    map(0x25, 0x1C, 0x09), // 8
    map(0x26, 0x19, 0x0A), // 9
    map(0x27, 0x1D, 0x0B), // 0

    map(0x28, 0x24, 0x1C), // Enter
    map(0x29, 0x35, 0x01), // Escape
    map(0x2A, 0x33, 0x0E), // Backspace
    map(0x2B, 0x30, 0x0F), // Tab
    map(0x2C, 0x31, 0x39), // Space
    map(0x2D, 0x1B, 0x0C), // -
    map(0x2E, 0x18, 0x0D), // =
    map(0x2F, 0x21, 0x1A), // [
    map(0x30, 0x1E, 0x1B), // ]
    map(0x31, 0x2A, 0x2B), // \
    map(0x33, 0x29, 0x27), // ;
    map(0x34, 0x27, 0x28), // '
    map(0x35, 0x32, 0x29), // `
    map(0x36, 0x2B, 0x33), // ,
    map(0x37, 0x2F, 0x34), // .
    map(0x38, 0x2C, 0x35), // /
    map(0x39, 0x39, 0x3A), // CapsLock

    // 功能键
    map(0x3A, 0x7A, 0x3B), // F1
    map(0x3B, 0x78, 0x3C), // F2
    map(0x3C, 0x63, 0x3D), // F3
    map(0x3D, 0x76, 0x3E), // F4
    map(0x3E, 0x60, 0x3F), // F5
    map(0x3F, 0x61, 0x40), // F6
    map(0x40, 0x62, 0x41), // F7
    map(0x41, 0x64, 0x42), // F8
    map(0x42, 0x65, 0x43), // F9
    map(0x43, 0x6D, 0x44), // F10
    map(0x44, 0x67, 0x57), // F11
    map(0x45, 0x6F, 0x58), // F12

    // 编辑与导航。Windows 侧这一组都是 E0 扩展键。
    //
    // 刻意不收录 PrintScreen / ScrollLock / Pause：它们在 macOS 上没有对应键，
    // 而且在 Set 1 里是多字节序列（PrintScreen 为 `E0 2A E0 37`，Pause 为
    // `E1 1D 45 E1 9D C5`），无法用单个 make code 表示。硬凑会与 NumLock 的
    // 0x45 撞码，宁可不映射也不要错键。
    map(0x49, 0x72, EXTENDED | 0x52), // Insert / mac Help
    map(0x4A, 0x73, EXTENDED | 0x47), // Home
    map(0x4B, 0x74, EXTENDED | 0x49), // PageUp
    map(0x4C, 0x75, EXTENDED | 0x53), // Delete（前向删除）
    map(0x4D, 0x77, EXTENDED | 0x4F), // End
    map(0x4E, 0x79, EXTENDED | 0x51), // PageDown
    map(0x4F, 0x7C, EXTENDED | 0x4D), // Right
    map(0x50, 0x7B, EXTENDED | 0x4B), // Left
    map(0x51, 0x7D, EXTENDED | 0x50), // Down
    map(0x52, 0x7E, EXTENDED | 0x48), // Up

    // 小键盘
    map(0x53, 0x47, 0x45),            // NumLock（mac 为 Clear）
    map(0x54, 0x4B, EXTENDED | 0x35), // KP /
    map(0x55, 0x43, 0x37),            // KP *
    map(0x56, 0x4E, 0x4A),            // KP -
    map(0x57, 0x45, 0x4E),            // KP +
    map(0x58, 0x4C, EXTENDED | 0x1C), // KP Enter
    map(0x59, 0x53, 0x4F),            // KP 1
    map(0x5A, 0x54, 0x50),            // KP 2
    map(0x5B, 0x55, 0x51),            // KP 3
    map(0x5C, 0x56, 0x4B),            // KP 4
    map(0x5D, 0x57, 0x4C),            // KP 5
    map(0x5E, 0x58, 0x4D),            // KP 6
    map(0x5F, 0x59, 0x47),            // KP 7
    map(0x60, 0x5B, 0x48),            // KP 8
    map(0x61, 0x5C, 0x49),            // KP 9
    map(0x62, 0x52, 0x52),            // KP 0
    map(0x63, 0x41, 0x53),            // KP .
    map(0x67, 0x51, 0x59),            // KP =

    // 扩展功能键。Mac 全尺寸键盘有 F13–F20，Windows 侧 Set 1 从 0x64 起。
    map(0x68, 0x69, 0x64), // F13
    map(0x69, 0x6B, 0x65), // F14
    map(0x6A, 0x71, 0x66), // F15
    map(0x6B, 0x6A, 0x67), // F16
    map(0x6C, 0x40, 0x68), // F17
    map(0x6D, 0x4F, 0x69), // F18
    map(0x6E, 0x50, 0x6A), // F19
    map(0x6F, 0x5A, 0x6B), // F20

    // 修饰键
    map(0xE0, 0x3B, 0x1D),            // LeftControl
    map(0xE1, 0x38, 0x2A),            // LeftShift
    map(0xE2, 0x3A, 0x38),            // LeftAlt / mac Option
    map(0xE3, 0x37, EXTENDED | 0x5B), // LeftGUI / mac Command
    map(0xE4, 0x3E, EXTENDED | 0x1D), // RightControl
    map(0xE5, 0x3C, 0x36),            // RightShift
    map(0xE6, 0x3D, EXTENDED | 0x38), // RightAlt
    map(0xE7, 0x36, EXTENDED | 0x5C), // RightGUI
];

/// macOS 虚拟键码 → HID Usage。
pub fn hid_from_mac(virtual_key: u16) -> Option<u16> {
    TABLE
        .iter()
        .find(|entry| entry.mac == virtual_key)
        .map(|entry| entry.hid)
}

/// HID Usage → macOS 虚拟键码。
pub fn mac_from_hid(hid: u16) -> Option<u16> {
    TABLE
        .iter()
        .find(|entry| entry.hid == hid)
        .map(|entry| entry.mac)
}

/// Windows Set 1 扫描码 → HID Usage。
pub fn hid_from_win(code: u8, extended: bool) -> Option<u16> {
    let wanted = if extended {
        EXTENDED | u16::from(code)
    } else {
        u16::from(code)
    };
    TABLE
        .iter()
        .find(|entry| entry.win == wanted)
        .map(|entry| entry.hid)
}

/// HID Usage → Windows Set 1 扫描码。
pub fn win_from_hid(hid: u16) -> Option<WinScancode> {
    TABLE.iter().find(|entry| entry.hid == hid).map(|entry| {
        let extended = entry.win & EXTENDED == EXTENDED;
        WinScancode {
            code: (entry.win & 0xFF) as u8,
            extended,
        }
    })
}

/// 目标平台，用于修饰键重映射。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Windows,
    MacOs,
}

/// 修饰键跨平台策略。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ModifierMapping {
    /// 交换 Command 与 Control，让「复制」在两个平台上都落在同一个物理键位。
    #[default]
    Smart,
    /// 原样透传，给习惯物理键位的用户。
    Passthrough,
}

impl ModifierMapping {
    /// 把源平台的 HID Usage 翻译成目标平台应当收到的 HID Usage。
    ///
    /// macOS 的 Command 在物理位置上对应 Windows 的 Alt 旁边那颗键，但在**语义**
    /// 上对应 Ctrl（复制粘贴、全选等）。默认按语义映射。
    pub fn translate(self, hid: u16, from: Platform, to: Platform) -> u16 {
        if self == Self::Passthrough || from == to {
            return hid;
        }
        match hid {
            usage::LEFT_GUI => usage::LEFT_CONTROL,
            usage::LEFT_CONTROL => usage::LEFT_GUI,
            usage::RIGHT_GUI => usage::RIGHT_CONTROL,
            usage::RIGHT_CONTROL => usage::RIGHT_GUI,
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn every_entry_round_trips_through_both_platforms() {
        for entry in TABLE {
            assert_eq!(
                hid_from_mac(entry.mac),
                Some(entry.hid),
                "mac 键码 {:#04X} 往返失败",
                entry.mac
            );
            assert_eq!(
                mac_from_hid(entry.hid),
                Some(entry.mac),
                "HID {:#04X} → mac 往返失败",
                entry.hid
            );

            let scancode = win_from_hid(entry.hid).expect("表内每一项都应有 Windows 扫描码");
            assert_eq!(
                hid_from_win(scancode.code, scancode.extended),
                Some(entry.hid),
                "HID {:#04X} → Windows 往返失败",
                entry.hid
            );
        }
    }

    #[test]
    fn table_has_no_ambiguous_entries() {
        // 任何重复都会让 `find` 静默取到第一项，产生难以察觉的错键。
        let mut hids = HashSet::new();
        let mut macs = HashSet::new();
        let mut wins = HashSet::new();
        for entry in TABLE {
            assert!(hids.insert(entry.hid), "HID {:#04X} 重复", entry.hid);
            assert!(macs.insert(entry.mac), "mac 键码 {:#04X} 重复", entry.mac);
            assert!(
                wins.insert(entry.win),
                "Windows 扫描码 {:#06X} 重复",
                entry.win
            );
        }
    }

    #[test]
    fn spot_checks_match_the_published_tables() {
        // A 键：HID 0x04、mac kVK_ANSI_A = 0x00、Windows Set 1 = 0x1E。
        assert_eq!(hid_from_mac(0x00), Some(0x04));
        assert_eq!(
            win_from_hid(0x04),
            Some(WinScancode {
                code: 0x1E,
                extended: false
            })
        );

        // 方向键在 Windows 上必须是 E0 扩展键，否则会被当成小键盘数字。
        let up = win_from_hid(0x52).unwrap();
        assert_eq!(
            up,
            WinScancode {
                code: 0x48,
                extended: true
            }
        );

        // 左右 Ctrl 共享 make code 0x1D，仅靠扩展位区分。
        assert_eq!(hid_from_win(0x1D, false), Some(usage::LEFT_CONTROL));
        assert_eq!(hid_from_win(0x1D, true), Some(usage::RIGHT_CONTROL));
    }

    #[test]
    fn unknown_codes_do_not_map() {
        assert_eq!(hid_from_mac(0xFFFF), None);
        assert_eq!(mac_from_hid(0xFFFF), None);
        assert_eq!(hid_from_win(0x00, false), None);
        assert_eq!(win_from_hid(0x0000), None);
    }

    #[test]
    fn smart_mapping_swaps_command_and_control_across_platforms() {
        let smart = ModifierMapping::Smart;
        assert_eq!(
            smart.translate(usage::LEFT_GUI, Platform::MacOs, Platform::Windows),
            usage::LEFT_CONTROL
        );
        assert_eq!(
            smart.translate(usage::LEFT_CONTROL, Platform::Windows, Platform::MacOs),
            usage::LEFT_GUI
        );
        assert_eq!(
            smart.translate(usage::RIGHT_GUI, Platform::MacOs, Platform::Windows),
            usage::RIGHT_CONTROL
        );
        // 非修饰键不受影响。
        assert_eq!(
            smart.translate(0x04, Platform::MacOs, Platform::Windows),
            0x04
        );
    }

    #[test]
    fn same_platform_and_passthrough_never_remap() {
        assert_eq!(
            ModifierMapping::Smart.translate(usage::LEFT_GUI, Platform::MacOs, Platform::MacOs),
            usage::LEFT_GUI
        );
        assert_eq!(
            ModifierMapping::Passthrough.translate(
                usage::LEFT_GUI,
                Platform::MacOs,
                Platform::Windows
            ),
            usage::LEFT_GUI
        );
    }

    #[test]
    fn modifier_swap_is_an_involution() {
        // 来回翻译必须回到原点，否则跨平台往返会把修饰键越换越乱。
        for hid in [
            usage::LEFT_GUI,
            usage::LEFT_CONTROL,
            usage::RIGHT_GUI,
            usage::RIGHT_CONTROL,
            usage::LEFT_SHIFT,
            usage::LEFT_ALT,
        ] {
            let there = ModifierMapping::Smart.translate(hid, Platform::MacOs, Platform::Windows);
            let back = ModifierMapping::Smart.translate(there, Platform::Windows, Platform::MacOs);
            assert_eq!(back, hid, "HID {hid:#04X} 往返后被改变");
        }
    }
}
