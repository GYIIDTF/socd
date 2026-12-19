//! Settings and mapping data model.
//!
//! 配置文件是 `settings.json`（JSON），直接 serde 序列化。v1 起不再兼容
//! 原版 hitboxer 的 `settings.socd` 文本格式。

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const SETTINGS_VERSION: u32 = 1;

/// Windows scan codes. Extended keys (arrows, numpad) carry the `0xE100` marker
/// that the original used to disambiguate from the colliding non-extended codes.
pub type ScanCode = u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MappingMode {
    Remap,
    Opposite,
    OppositeNoRepress,
    Neutral,
}

impl MappingMode {
    /// Human label shown in the UI.
    pub fn label(self) -> &'static str {
        match self {
            MappingMode::Remap => "重映射",
            MappingMode::Opposite => "对向·后按生效",
            MappingMode::OppositeNoRepress => "对向·不重按",
            MappingMode::Neutral => "对向·相互抵消",
        }
    }

    /// One-line explanation shown under the mode picker.
    pub fn hint(self) -> &'static str {
        match self {
            MappingMode::Remap => "按下左键时改为输出右键，原按键被吞掉。",
            MappingMode::Opposite => "两个相反方向同时按住时，后按的那个生效；松开后自动回到先按的方向。",
            MappingMode::OppositeNoRepress => "两个相反方向同时按住时，后按的那个生效；松开后不回到先按的方向。",
            MappingMode::Neutral => "两个相反方向同时按住时互相抵消，两个都不输出。",
        }
    }

    pub fn all() -> [MappingMode; 4] {
        [
            MappingMode::Remap,
            MappingMode::Opposite,
            MappingMode::OppositeNoRepress,
            MappingMode::Neutral,
        ]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mapping {
    pub source: ScanCode,
    pub destination: ScanCode,
    pub mode: MappingMode,
}

/// 准星样式。形状是固定几种，颜色和尺寸可调。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CrosshairStyle {
    /// 四段短线，中心留空
    Cross,
    /// 单点
    Dot,
    /// 空心圆环
    Ring,
    /// T 形：上左右三向，无下
    TShape,
}

/// 快捷键来源：键盘还是鼠标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HotkeyKind {
    Keyboard,
    Mouse,
}

/// 一个快捷键。键盘存扫描码，鼠标存按键位（0=左 1=右 2=中 3/4=侧键）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hotkey {
    pub kind: HotkeyKind,
    pub code: u16,
}

/// 快捷键的触发方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HotkeyMode {
    /// 按一下切换显示/隐藏
    Toggle,
    /// 按住时隐藏，松开恢复
    HoldToHide,
    /// 按住时显示，松开隐藏
    HoldToShow,
}

/// 准星设置。挂在 profile 上，跟着前台程序自动切换。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crosshair {
    pub enabled: bool,
    pub style: CrosshairStyle,
    /// RGB，各 0-255
    pub color: [u8; 3],
    /// 粗细（线宽），像素。圆点样式下是圆点直径。
    pub thickness: u32,
    /// 间距：中心留空的宽度，像素（十字/T 形两侧线段内端之间的距离）。
    pub gap: u32,
    /// 长度：十字/T 形每条臂的长度；圆环：圆环直径；圆点样式不使用。像素。
    pub size: u32,
    /// 不透明度 0-100
    pub opacity: u8,
    /// 描边宽度，像素，0 表示不加描边。深色背景上纯色准星容易看不见。
    pub outline: u32,
    /// 描边不透明度 0-100。独立于主体，方便在亮背景上把描边压淡。
    pub outline_opacity: u8,
    /// 中心点直径，像素
    pub center_dot_size: u32,
    /// 中心点。和主体分开控制——FPS 里常关掉主体只留一个点。
    pub center_dot: bool,
    /// 相对前台窗口中心的偏移，物理像素。正 X 向右，正 Y 向下。
    pub offset_x: i32,
    pub offset_y: i32,
}

impl Default for Crosshair {
    fn default() -> Self {
        Crosshair {
            enabled: false,
            style: CrosshairStyle::TShape,
            // 默认绿色（预设色板第二项）。白色在雪地、亮天空这类
            // 浅色背景上会糊掉，绿色对比度更稳。
            color: [0, 255, 120],
            thickness: 1,
            gap: 50,
            size: 25,
            opacity: 100,
            outline: 0,
            outline_opacity: 0,
            center_dot_size: 1,
            center_dot: false,
            offset_x: 0,
            offset_y: 0,
        }
    }
}

impl Crosshair {
    pub fn is_visible(&self) -> bool {
        self.enabled && self.opacity > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    /// 绑定的前台程序名；空串表示全局兜底配置。
    pub program: String,
    pub mappings: Vec<Mapping>,
    pub crosshair: Crosshair,
    /// 准星显示快捷键。跟配置走：不同应用可以用不同的键。
    #[serde(default)]
    pub hotkey: Option<Hotkey>,
    /// 准星启用（总闸）快捷键。
    #[serde(default)]
    pub enable_hotkey: Option<Hotkey>,
    #[serde(default)]
    pub hotkey_mode: HotkeyMode,
}

impl Profile {
    pub fn new(program: impl Into<String>) -> Self {
        Profile {
            program: program.into(),
            mappings: Vec::new(),
            crosshair: Crosshair::default(),
            hotkey: None,
            enable_hotkey: None,
            hotkey_mode: HotkeyMode::Toggle,
        }
    }
}

impl Default for HotkeyMode {
    fn default() -> Self {
        HotkeyMode::Toggle
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    /// 格式版本。与 `SETTINGS_VERSION` 不符时拒绝加载，而不是猜着读。
    pub version: u32,
    pub profiles: Vec<Profile>,
    /// 界面上当前选中的配置下标（只是编辑目标，不影响哪份配置生效）。
    #[serde(default)]
    pub active_profile_index: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            version: SETTINGS_VERSION,
            profiles: Vec::new(),
            active_profile_index: 0,
        }
    }
}

impl Settings {
    pub fn parse(text: &str) -> Result<Settings, String> {
        let mut s: Settings =
            serde_json::from_str(text).map_err(|e| format!("配置 JSON 解析失败：{e}"))?;
        if s.version != SETTINGS_VERSION {
            return Err(format!(
                "配置版本不支持：{}（当前为 {SETTINGS_VERSION}）",
                s.version
            ));
        }
        s.normalize();
        Ok(s)
    }

    /// 读盘后的形态修正：至少一个配置、选中下标不越界，
    /// 各项准星参数夹到界面滑杆范围内（手改配置写超了也不会显示错位）。
    fn normalize(&mut self) {
        if self.profiles.is_empty() {
            self.profiles.push(Profile::new(""));
        }
        if self.active_profile_index >= self.profiles.len() {
            self.active_profile_index = 0;
        }
        for p in &mut self.profiles {
            let c = &mut p.crosshair;
            c.thickness = c.thickness.clamp(1, 20);
            c.gap = c.gap.min(100);
            c.size = c.size.clamp(1, 100);
            c.opacity = c.opacity.min(100);
            c.outline = c.outline.min(10);
            c.outline_opacity = c.outline_opacity.min(100);
            c.center_dot_size = c.center_dot_size.clamp(1, 20);
            c.offset_x = c.offset_x.clamp(-4000, 4000);
            c.offset_y = c.offset_y.clamp(-4000, 4000);
        }
    }

    pub fn serialize(&self) -> String {
        // 草稿映射只存在于编辑中的界面，不落盘：没有真实按键的映射写进
        // 文件只会留下脏数据，重启后还会以「半截映射」的样子出现。
        let clean = Settings {
            version: self.version,
            profiles: self
                .profiles
                .iter()
                .map(|p| Profile {
                    mappings: p
                        .mappings
                        .iter()
                        .filter(|m| m.source != 0 && m.destination != 0)
                        .copied()
                        .collect(),
                    ..p.clone()
                })
                .collect(),
            active_profile_index: self.active_profile_index,
        };
        // 人读的缩进格式；保存和手工查看都方便
        serde_json::to_string_pretty(&clean).unwrap_or_else(|_| "{}".into())
    }

    pub fn load(path: &Path) -> Result<Settings, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("read {path:?}: {e}"))?;
        Settings::parse(&text)
    }

    /// 原子写入：先写同目录的临时文件，再原子替换。
    ///
    /// 直接 `fs::write` 会在写到一半崩溃时留下截断的配置，下次启动解析失败，
    /// 用户的全部映射就丢了。
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = self.serialize();

        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, &text).map_err(|e| format!("写入 {tmp:?} 失败：{e}"))?;

        replace_file(&tmp, path).map_err(|e| format!("替换 {path:?} 失败：{e}"))
    }
}

/// 用 `src` 原子替换 `dst`。
///
/// Windows 上 `fs::rename` 不能覆盖已存在的目标，常见写法是"先删再改名"，
/// 但那两步之间崩溃或断电就会把配置弄丢——用户看到的是映射全没了。
/// `MoveFileExW` 带 `MOVEFILE_REPLACE_EXISTING` 一步完成替换，没有这个窗口。
#[cfg(windows)]
fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;

    let wide = |p: &Path| -> Vec<u16> {
        p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    };

    let ok = unsafe { MoveFileExW(wide(src).as_ptr(), wide(dst).as_ptr(), MOVEFILE_REPLACE_EXISTING) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(windows))]
fn replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::rename(src, dst)
}

/// 配置文件位置：数据目录下的 `settings.json`。
///
/// 数据目录默认在 exe 旁边的 `Data` 文件夹（见 `paths` 模块），不可写时
/// 退回用户目录。
pub fn settings_path() -> PathBuf {
    if let Some(dir) = crate::paths::data_dir() {
        return dir.join("settings.json");
    }

    // 连用户目录都拿不到时退到当前工作目录，至少让程序能跑
    PathBuf::from("settings.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut s = Settings::default();
        let mut p = Profile::new("Hollow Knight.exe");
        p.mappings.push(Mapping {
            source: 0x11,
            destination: 0x1F,
            mode: MappingMode::Opposite,
        });
        p.mappings.push(Mapping {
            source: 0x19,
            destination: 0x1F,
            mode: MappingMode::Remap,
        });
        s.profiles.push(p);
        s.profiles.push(Profile::new("celeste.exe"));
        s.active_profile_index = 1;

        let text = s.serialize();
        let parsed = Settings::parse(&text).expect("parse");

        assert_eq!(parsed.profiles.len(), 2);
        assert_eq!(parsed.profiles[0].program, "Hollow Knight.exe");
        assert_eq!(parsed.profiles[0].mappings.len(), 2);
        assert_eq!(parsed.profiles[1].program, "celeste.exe");
        assert_eq!(parsed.active_profile_index, 1);
        assert_eq!(parsed.profiles[0].mappings[0].mode, MappingMode::Opposite);
    }

    #[test]
    fn serialized_format_is_readable_json() {
        let mut s = Settings::default();
        let mut p = Profile::new("game.exe");
        p.hotkey = Some(Hotkey { kind: HotkeyKind::Mouse, code: 3 });
        p.hotkey_mode = HotkeyMode::HoldToShow;
        p.crosshair.enabled = true;
        p.mappings.push(Mapping { source: 0x11, destination: 0x1F, mode: MappingMode::Remap });
        s.profiles.push(p);

        let text = s.serialize();
        assert!(text.contains("\"version\": 1"), "缺少版本字段：{text}");
        assert!(text.contains("\"profiles\""), "缺少 profiles：{text}");
        assert!(text.contains("\"program\": \"game.exe\""));
        assert!(text.contains("\"mode\": \"remap\""), "枚举应为 camelCase：{text}");
        assert!(text.contains("\"kind\": \"mouse\""), "枚举应为 camelCase：{text}");
        assert!(text.contains("\"hotkeyMode\": \"holdToShow\""), "枚举应为 camelCase：{text}");
        assert!(text.contains("\"crosshair\""));
    }

    #[test]
    fn hotkey_roundtrip() {
        let mut s = Settings::default();
        let mut p = Profile::new("game.exe");
        p.hotkey = Some(Hotkey { kind: HotkeyKind::Mouse, code: 3 });
        p.enable_hotkey = Some(Hotkey { kind: HotkeyKind::Keyboard, code: 0x3B });
        p.hotkey_mode = HotkeyMode::HoldToHide;
        s.profiles.push(p);
        let parsed = Settings::parse(&s.serialize()).expect("parse");
        assert_eq!(parsed.profiles[0].hotkey, Some(Hotkey { kind: HotkeyKind::Mouse, code: 3 }));
        assert_eq!(
            parsed.profiles[0].enable_hotkey,
            Some(Hotkey { kind: HotkeyKind::Keyboard, code: 0x3B })
        );
        assert_eq!(parsed.profiles[0].hotkey_mode, HotkeyMode::HoldToHide);
    }

    #[test]
    fn profiles_have_independent_hotkeys() {
        let mut s = Settings::default();
        let mut a = Profile::new("a.exe");
        a.hotkey = Some(Hotkey { kind: HotkeyKind::Mouse, code: 3 });
        a.hotkey_mode = HotkeyMode::HoldToShow;
        let mut b = Profile::new("b.exe");
        b.hotkey = Some(Hotkey { kind: HotkeyKind::Mouse, code: 4 });
        s.profiles.push(a);
        s.profiles.push(b);
        let parsed = Settings::parse(&s.serialize()).expect("parse");
        assert_eq!(parsed.profiles[0].hotkey.unwrap().code, 3);
        assert_eq!(parsed.profiles[0].hotkey_mode, HotkeyMode::HoldToShow);
        assert_eq!(parsed.profiles[1].hotkey.unwrap().code, 4);
        assert_eq!(parsed.profiles[1].hotkey_mode, HotkeyMode::Toggle);
    }

    #[test]
    fn default_crosshair_is_t_shape_green() {
        // 新配置的默认准星：T 形绿色细线，间距 50 / 长度 25，无描边。
        let c = Crosshair::default();
        assert_eq!(c.style, CrosshairStyle::TShape);
        assert_eq!(c.color, [0, 255, 120]);
        assert_eq!(c.thickness, 1);
        assert_eq!(c.gap, 50);
        assert_eq!(c.size, 25);
        assert_eq!(c.outline, 0);
        assert!(!c.center_dot);
        assert!(!c.enabled, "开关仍需手动打开");
        // 默认值必须落在界面滑杆范围内，否则打开面板会显示错位
        assert!((1..=20).contains(&c.thickness));
        assert!(c.gap <= 100);
        assert!((2..=100).contains(&c.size));
    }

    #[test]
    fn loaded_crosshair_is_clamped_to_slider_range() {
        // 手改配置写了超范围的值：加载时夹回界面滑杆范围，
        // 否则面板滑杆显示会和真实值对不上。
        let text = r#"{"version":1,"profiles":[{"program":"","mappings":[],"crosshair":{"enabled":false,"style":"cross","color":[255,255,255],"thickness":99,"gap":999,"size":999,"opacity":200,"outline":99,"outline_opacity":200,"center_dot_size":40,"center_dot":false,"offset_x":99999,"offset_y":-99999}}]}"#;
        let s = Settings::parse(text).expect("parse");
        let c = s.profiles[0].crosshair;
        assert_eq!(c.thickness, 20);
        assert_eq!(c.gap, 100);
        assert_eq!(c.size, 100);
        assert_eq!(c.opacity, 100);
        assert_eq!(c.outline, 10);
        assert_eq!(c.outline_opacity, 100);
        assert_eq!(c.center_dot_size, 20);
        assert_eq!((c.offset_x, c.offset_y), (4000, -4000));
    }

    #[test]
    fn crosshair_offset_roundtrip() {
        let mut s = Settings::default();
        let mut p = Profile::new("game.exe");
        p.crosshair.enabled = true;
        p.crosshair.offset_x = -120;
        p.crosshair.offset_y = 45;
        s.profiles.push(p);
        let parsed = Settings::parse(&s.serialize()).expect("parse");
        assert_eq!(parsed.profiles[0].crosshair.offset_x, -120);
        assert_eq!(parsed.profiles[0].crosshair.offset_y, 45);
    }

    #[test]
    fn missing_optional_fields_fall_back_to_defaults() {
        // 手写/精简的 JSON：只给必要字段也能读
        let text = r#"{"version":1,"profiles":[{"program":"a.exe","mappings":[],"crosshair":{"enabled":false,"style":"cross","color":[255,255,255],"thickness":2,"gap":4,"size":10,"opacity":100,"outline":1,"outline_opacity":70,"center_dot_size":4,"center_dot":false,"offset_x":0,"offset_y":0}}]}"#;
        let s = Settings::parse(text).expect("parse");
        assert_eq!(s.profiles.len(), 1);
        assert_eq!(s.profiles[0].hotkey, None);
        assert_eq!(s.profiles[0].hotkey_mode, HotkeyMode::Toggle);
        assert_eq!(s.active_profile_index, 0);
    }

    #[test]
    fn rejects_wrong_version() {
        let text = r#"{"version":99,"profiles":[],"activeProfileIndex":0}"#;
        assert!(Settings::parse(text).is_err());
    }

    #[test]
    fn rejects_non_json() {
        assert!(Settings::parse("not json").is_err());
        assert!(Settings::parse("[1] # Config version\nPROFILE_START\n").is_err());
    }

    #[test]
    fn drafts_are_not_serialized() {
        let mut s = Settings::default();
        let mut p = Profile::new("game.exe");
        p.mappings.push(Mapping { source: 0, destination: 0, mode: MappingMode::Opposite });
        p.mappings.push(Mapping { source: 0x11, destination: 0x1F, mode: MappingMode::Remap });
        s.profiles.push(p);
        let parsed = Settings::parse(&s.serialize()).expect("parse");
        assert_eq!(parsed.profiles[0].mappings.len(), 1);
    }
}
