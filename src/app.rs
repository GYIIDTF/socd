//! Application controller: owns settings, applies profiles, serves the WebView UI.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::settings::{settings_path, HotkeyMode, Mapping, MappingMode, Profile, Settings, ScanCode};
use crate::win::{self, HookState};

/* ---------- wire types shared with the frontend ---------- */

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MappingView {
    pub source: ScanCode,
    pub destination: ScanCode,
    pub source_name: String,
    pub destination_name: String,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileView {
    pub program: String,
    pub mappings: Vec<MappingView>,
    pub crosshair: crate::settings::Crosshair,
    /// 该配置的准星快捷键与触发方式（每应用独立）
    pub hotkey: Option<crate::settings::Hotkey>,
    pub hotkey_name: Option<String>,
    pub enable_hotkey: Option<crate::settings::Hotkey>,
    pub enable_hotkey_name: Option<String>,
    pub hotkey_mode: crate::settings::HotkeyMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StateView {
    pub profiles: Vec<ProfileView>,
    /// 界面当前选中的配置（只是编辑目标，不影响哪份配置生效）
    pub active_index: usize,
    /// 当前前台程序名。没有前台窗口或读不到进程时为 null。
    pub focused_program: Option<String>,
    /// 按前台程序自动选中的生效配置下标。
    /// 全局配置对所有程序生效，所以总有值。
    pub effective_index: Option<usize>,
    /// 生效配置绑定的程序名；全局配置为 null。
    pub armed_program: Option<String>,
    pub hooked: bool,
    /// 配置读取失败的用户可见说明，正常时为 null
    pub load_error: Option<String>,
    pub modes: Vec<ModeOption>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeOption {
    pub value: String,
    pub label: String,
    pub hint: String,
}

/// 鼠标键的显示名。编号约定见 `rawinput` 模块。
fn mouse_key_name(code: u16) -> &'static str {
    match code {
        0 => "Mouse Left",
        1 => "Mouse Right",
        2 => "Mouse Middle",
        3 => "Mouse Side 1",
        4 => "Mouse Side 2",
        _ => "Mouse",
    }
}

fn mode_options() -> Vec<ModeOption> {
    MappingMode::all()
        .iter()
        .map(|m| ModeOption {
            value: serde_json::to_value(m).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default(),
            label: m.label().to_string(),
            hint: m.hint().to_string(),
        })
        .collect()
}

/// 触发方式对应的初始显示状态。
///
/// 「按住时显示」下未按键就是隐藏，「按住时隐藏」下未按键就是显示；
/// 「切换」不看这个值（它只认启用键）。启动和切模式都走这一处，
/// 保证两边不会给出不一样的结果。
fn initial_armed(mode: crate::settings::HotkeyMode) -> bool {
    !matches!(mode, crate::settings::HotkeyMode::HoldToShow)
}

/// 草稿映射的标记值：源键为 0（Windows 没有对应的物理键）。
pub const DRAFT_SCAN: ScanCode = 0;

/// 新建映射的缺省模式：「对向·后按生效」。
pub const DEFAULT_MAPPING_MODE: MappingMode = MappingMode::Opposite;

/// 这类模式会在目标键上补一条反向映射，因此占用目标键的槽位。
/// REMAP 是单向的，不占。
fn is_pairing_mode(mode: MappingMode) -> bool {
    matches!(
        mode,
        MappingMode::Opposite | MappingMode::OppositeNoRepress | MappingMode::Neutral
    )
}

fn mapping_view(m: &Mapping) -> MappingView {
    // 两侧都设好才算一条可用的映射；只填了一侧时仍按草稿呈现
    let has_source = m.source != DRAFT_SCAN;
    let has_destination = m.destination != DRAFT_SCAN;

    MappingView {
        source: m.source,
        destination: m.destination,
        source_name: if has_source { win::key_name(m.source) } else { String::new() },
        destination_name: if has_destination {
            win::key_name(m.destination)
        } else {
            String::new()
        },
        mode: serde_json::to_value(m.mode).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default(),
    }
}

/* ---------- controller ---------- */

pub struct App {
    pub settings: Settings,
    pub path: PathBuf,
    pub hook: Arc<HookState>,
    /// 生效配置绑定的程序名（全局配置或未匹配时为 None）
    pub armed: Option<String>,
    /// 当前按前台程序解析出的生效配置下标。None 表示没有配置匹配前台，
    /// 也没有全局兜底配置。
    pub effective_index: Option<usize>,
    /// 最近一次轮询到的前台程序名，供界面显示
    pub focused_program: Option<String>,
    pub guard: Option<win::HookGuard>,
    /// 本次启动是否生成了全新配置。首次运行需要提示用户去托盘找界面，
    /// 否则静默启动看起来像什么都没发生。
    pub first_run: bool,
    /// 配置文件存在但读不出来时的说明。非空表示"当前界面上是空配置，
    /// 继续操作会覆盖原文件"，必须让用户看见。
    pub load_error: Option<String>,
    /// 准星叠加层。创建失败时为 None，功能降级但不影响按键映射。
    pub overlay: Option<Arc<crate::crosshair::Overlay>>,
    /// 准星显示开关（显示快捷键派生，不写盘）。
    /// Toggle 模式下不使用它；按住类模式下由"当前是否按住"派生。
    pub crosshair_armed: bool,
    /// 快捷键当前是否按住。按住类模式靠它决定显示与否。
    pub hotkey_held: bool,
}

/// 按前台程序解析生效配置：同名程序优先，否则回退到全局配置
/// （`program` 为空的那个）。都没有时返回 None。
pub fn resolve_effective(profiles: &[Profile], focused: Option<&str>) -> Option<usize> {
    if let Some(f) = focused {
        if let Some(i) = profiles
            .iter()
            .position(|p| !p.program.is_empty() && p.program.eq_ignore_ascii_case(f))
        {
            return Some(i);
        }
    }
    profiles.iter().position(|p| p.program.is_empty())
}

impl App {
    pub fn load() -> App {
        let path = settings_path();
        // 首次运行没有配置文件是正常状态，不是错误：用默认值启动，并把这份
        // 默认配置写盘，下次启动就有文件了。
        let first_run = !path.exists();
        let mut load_error = None;
        let settings = match Settings::load(&path) {
            Ok(s) => s,
            Err(e) => {
                if !first_run {
                    crate::logging::warn(&format!("读取配置失败（{e}），使用默认值"));
                    // 文件存在但读不出来（截断、版本不符、带 BOM、被占用）。
                    // 接下来任何一次保存都会用默认内容覆盖它，用户此前的
                    // 全部映射就没了。先留一份备份，并让界面提示这件事。
                    let backup = path.with_extension("json.bak");
                    let _ = std::fs::copy(&path, &backup);
                    load_error = Some(format!(
                        "配置文件读取失败，已备份为 {}。当前显示的是空配置，\
                         继续操作会覆盖原文件。",
                        backup
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| "settings.json.bak".into())
                    ));
                }
                Settings::default()
            }
        };

        let mut app = App {
            settings,
            path,
            hook: Arc::new(HookState::new()),
            armed: None,
            effective_index: None,
            focused_program: None,
            guard: None,
            first_run,
            load_error,
            overlay: crate::crosshair::Overlay::new(),
            crosshair_armed: true,
            hotkey_held: false,
        };

        if app.settings.profiles.is_empty() {
            app.settings.profiles.push(Profile::new(""));
        }

        match win::install(app.hook.clone()) {
            Ok(g) => app.guard = Some(g),
            Err(e) => crate::logging::warn(&format!("键盘钩子安装失败：{e}")),
        }

        app.reapply();

        if first_run {
            let _ = app.save();
        }

        app
    }

    /// 把配置装进运行时：映射表、准星快捷键。
    ///
    /// `idx` 为 None 表示当前没有任何配置匹配前台程序（只有连全局
    /// 配置都没有时才可能发生）。
    ///
    /// `reset_input_state` 为 true 表示生效配置发生了切换：按住状态
    /// 清零、显示开关回到该触发方式的初始值。仅仅编辑了配置内容时
    /// 传 false，不要打断用户正按着的键。
    fn apply_profile_to_runtime(&mut self, idx: Option<usize>, reset_input_state: bool) {
        let profile = idx.and_then(|i| self.settings.profiles.get(i));
        {
            // 草稿没有按键，不能进查找表，否则会把扫描码 0 当成真实按键
            let effective: Vec<Mapping> = profile
                .map(|p| {
                    p.mappings
                        .iter()
                        .filter(|m| m.source != DRAFT_SCAN && m.destination != DRAFT_SCAN)
                        .copied()
                        .collect()
                })
                .unwrap_or_default();
            let mut m = self.hook.machine.lock().unwrap();
            // 换查找表前先把还按着的目标键松开，再清状态。
            // 顺序不能反：reset 会清掉计数，之后就没法知道该补发哪些 up 了。
            for code in m.keys.take_pending() {
                win::inject_scancode(code, true);
            }
            m.table.install(&effective);
            m.keys.reset();
        }

        // 快捷键跟着生效配置走：不同应用可以用不同的键。
        let (hotkey, enable_hotkey, mode) = profile
            .map(|p| (p.hotkey, p.enable_hotkey, p.hotkey_mode))
            .unwrap_or((None, None, HotkeyMode::Toggle));
        if let Some(overlay) = self.overlay.as_ref() {
            overlay.set_hotkey(hotkey, enable_hotkey);
        }
        if reset_input_state {
            self.hotkey_held = false;
            self.crosshair_armed = initial_armed(mode);
        }
        self.effective_index = idx;
    }

    /// 按当前前台重新解析并装载生效配置。界面改动配置后调用。
    pub fn reapply(&mut self) {
        let focused = win::foreground_program();
        self.focused_program = focused.clone();
        let idx = resolve_effective(&self.settings.profiles, focused.as_deref());
        let switched = idx != self.effective_index;
        self.apply_profile_to_runtime(idx, switched);
        self.sync_enabled();
        self.refresh_crosshair();
    }

    /// 根据生效配置更新钩子的启停和 armed 状态。
    fn sync_enabled(&mut self) {
        let should_enable = self.effective_index.is_some();
        let was = self.hook.enabled.swap(should_enable, Ordering::Relaxed);
        if was != should_enable {
            // 跨越启停边界：先把还按着的目标键补发 up，再清空状态。
            //
            // 只 reset 是不够的——被注入按下的 Ctrl/方向键不会因为钩子关闭
            // 而自动松开，物理键的 keyup 也不再经过我们，于是那个键会一直
            // 卡在按下状态，直到用户重新按一次。
            win::release_injected(&self.hook);
            self.hook.machine.lock().unwrap().keys.reset();
        }
        // armed 表示"当前实际生效的程序名"。全局配置没有程序名，armed
        // 保持 None——界面上"对所有程序生效"靠配置本身表达。
        self.armed = self
            .effective_index
            .and_then(|i| self.settings.profiles.get(i))
            .filter(|p| !p.program.is_empty())
            .map(|p| p.program.clone());
    }

    /// Called on a timer: resolves the profile bound to the foreground program
    /// and switches mappings, crosshair and hotkeys to it.
    pub fn poll_focus(&mut self) {
        if self.settings.profiles.is_empty() {
            return;
        }
        let focused = win::foreground_program();
        self.focused_program = focused.clone();
        let idx = resolve_effective(&self.settings.profiles, focused.as_deref());

        // 前台切到别的应用：换映射表、换准星参数、换快捷键。
        // 必须先于热键事件处理——事件要按新生效配置的触发方式和状态来解释。
        if idx != self.effective_index {
            self.apply_profile_to_runtime(idx, true);
        }
        // 快捷键事件来自准星窗口的 Raw Input 监听，按当前生效配置处理
        self.poll_hotkey();
        self.sync_enabled();
        self.refresh_crosshair();
    }

    /// 处理准星快捷键事件，按模式更新显示状态。
    ///
    /// 事件作用于"当前生效配置"——用户按的是前台应用所对应配置的快捷键。
    fn poll_hotkey(&mut self) {
        let Some(overlay) = self.overlay.clone() else { return };
        let events = overlay.drain_hotkey_events();
        if events.is_empty() {
            return;
        }
        let Some(idx) = self.effective_index else { return };
        let Some(mode) = self.settings.profiles.get(idx).map(|p| p.hotkey_mode) else {
            return;
        };

        // 两个快捷键各管一摊：
        //
        //   Enable —— 准星功能的总闸。翻的是配置里的 enabled，写盘，
        //             重启后保持。典型用法：打战术据枪时打开（游戏不画
        //             准星），普通开镜时关掉（游戏自己有，别叠加）。
        //
        //   Show   —— 总闸打开时的显示控制。不写盘，只在本次运行内有效。
        //             配合"按住显示"，可以用右键开镜时临时显示准星。
        let mut enable_dirty = false;
        for ev in events {
            match ev.slot {
                crate::rawinput::HotkeySlot::Enable => {
                    // 只认按下那一下，按住不放不该连续翻转
                    if ev.down {
                        if let Some(p) = self.settings.profiles.get_mut(idx) {
                            p.crosshair.enabled = !p.crosshair.enabled;
                            enable_dirty = true;
                        }
                    }
                }
                crate::rawinput::HotkeySlot::Show => {
                    self.hotkey_held = ev.down;
                    match mode {
                        // 「切换」模式只认启用键，显示键无效
                        HotkeyMode::Toggle => {}
                        HotkeyMode::HoldToHide => {
                            self.crosshair_armed = !ev.down;
                        }
                        HotkeyMode::HoldToShow => {
                            self.crosshair_armed = ev.down;
                        }
                    }
                }
            }
        }
        if enable_dirty {
            let _ = self.save();
        }
    }

    /// 按当前状态决定准星是否显示、显示成什么样。
    ///
    /// 作用对象是前台程序对应的生效配置（全局配置兜底）。三个条件同时满足才显示：
    ///   1. 配置的准星 enabled（启用快捷键可翻，写盘）
    ///   2. 显示开关打开（crosshair_armed，显示快捷键可翻，不写盘；切换模式不用它）
    ///   3. 前台窗口客户区拿得到
    fn refresh_crosshair(&mut self) {
        let Some(overlay) = self.overlay.clone() else {
            return;
        };

        let Some(profile) = self.effective_index.and_then(|i| self.settings.profiles.get(i)) else {
            overlay.hide();
            return;
        };

        let cfg = profile.crosshair;

        // 「切换」模式不用显示快捷键——显示与否完全由启用键控制。
        // 这时 crosshair_armed 可能是切模式前的旧值，不该挡住显示。
        let armed = profile.hotkey_mode == HotkeyMode::Toggle || self.crosshair_armed;

        if !cfg.is_visible() || !armed {
            overlay.hide();
            return;
        }

        let Some(client) = crate::crosshair::foreground_client_rect() else {
            overlay.hide();
            return;
        };

        // 定位基准是「前台窗口中心所在的显示器」，不是鼠标位置。
        //
        // 之前跟鼠标走，光标移到副屏时准星会跳过去，和游戏画面错位——
        // 准星是给游戏画的，游戏在哪块屏，它就该在哪块屏。
        let window_center = (
            (client.0 + client.2) / 2,
            (client.1 + client.3) / 2,
        );
        if crate::crosshair::monitor_containing(window_center).is_none() {
            overlay.hide();
            return;
        }

        // 直接用客户区矩形，不做「与显示器取交集」。
        //
        // 取交集看着能防止准星画到别的屏上，实际会改掉中心点：窗口跨屏时
        // 交集比窗口窄，中心随之偏移，准星就不在画面正中。而且这个中心
        // 已经在上面确认过落在某块显示器里，画出来本来就不会跑到别处。
        if client.2 <= client.0 || client.3 <= client.1 {
            overlay.hide();
            return;
        }

        overlay.apply(&cfg, client);
    }

    fn hotkey_display_name(h: Option<crate::settings::Hotkey>) -> Option<String> {
        h.map(|h| match h.kind {
            crate::settings::HotkeyKind::Keyboard => win::key_name(h.code as u32),
            crate::settings::HotkeyKind::Mouse => mouse_key_name(h.code).to_string(),
        })
    }

    pub fn state_view(&self) -> StateView {
        let active = self
            .settings
            .active_profile_index
            .min(self.settings.profiles.len().saturating_sub(1));

        StateView {
            profiles: self
                .settings
                .profiles
                .iter()
                .map(|p| ProfileView {
                    program: p.program.clone(),
                    mappings: p.mappings.iter().map(mapping_view).collect(),
                    crosshair: p.crosshair,
                    hotkey: p.hotkey,
                    hotkey_name: Self::hotkey_display_name(p.hotkey),
                    enable_hotkey: p.enable_hotkey,
                    enable_hotkey_name: Self::hotkey_display_name(p.enable_hotkey),
                    hotkey_mode: p.hotkey_mode,
                })
                .collect(),
            active_index: active,
            focused_program: self.focused_program.clone(),
            effective_index: self.effective_index,
            armed_program: self.armed.clone(),
            hooked: self.guard.is_some(),
            load_error: self.load_error.clone(),
            modes: mode_options(),
        }
    }

    /// 保存配置。失败必须让调用方知道：界面若不报错，用户会以为改动已生效，
    /// 重启后却全部丢失。
    fn save(&self) -> Result<(), String> {
        self.settings.save(&self.path).map_err(|e| {
            crate::logging::warn(&format!("保存配置失败：{e}"));
            format!("无法写入配置文件（{e}）。改动只在本次运行有效。")
        })
    }

    /// 拒绝会造成“看得见但不生效”的映射。
    ///
    /// 分成两个阶段，对应界面上两次按键：
    ///   * 源键：按第一个框时就能判断这个键能不能用；
    ///   * 配对：按第二个框时判断这两键能不能成对。
    ///
    /// 早一点报错，用户就不用把两个键都按完才发现白做。
    ///
    /// REMAP 不占用目标槽位，多个键指向同一目标完全合理。
    fn validate_source(
        &self,
        source: ScanCode,
        mode: MappingMode,
        skip_index: Option<usize>,
    ) -> Result<(), String> {
        let Some(profile) = self.active_profile() else {
            return Ok(());
        };
        check_source(source, mode, &profile.mappings, skip_index)
    }

    fn validate_pair(
        &self,
        m: &Mapping,
        skip_index: Option<usize>,
    ) -> Result<(), String> {
        let Some(profile) = self.active_profile() else {
            return Ok(());
        };
        validate_against(m, &profile.mappings, skip_index)
    }

    /// 只填了目标键时也要校验：用户可能先点右边的框。
    /// 这里不涉及"和源键配不配"，只判断这个键能不能当目标。
    fn validate_destination(
        &self,
        destination: ScanCode,
        mode: MappingMode,
        skip_index: Option<usize>,
    ) -> Result<(), String> {
        let Some(profile) = self.active_profile() else {
            return Ok(());
        };
        check_destination(destination, mode, &profile.mappings, skip_index)
    }

    fn active_profile(&self) -> Option<&Profile> {
        let idx = self
            .settings
            .active_profile_index
            .min(self.settings.profiles.len().saturating_sub(1));
        self.settings.profiles.get(idx)
    }
}

/// 把一条映射描述成「A → B」，用于错误提示里指名道姓。
fn describe(existing: &Mapping) -> String {
    format!(
        "{} → {}",
        win::key_name(existing.source),
        win::key_name(existing.destination)
    )
}

/// 扫描码必须落在查找表范围内，否则 install 会静默丢弃这条映射——
/// 界面上显示正常，实际永不生效。
const MAX_SCAN: ScanCode = crate::socd::BindTable::SIZE as ScanCode - 1;

fn check_scan_bound(key: ScanCode) -> Result<(), String> {
    if key > MAX_SCAN {
        return Err(format!("这个键的编码超出支持范围（0x{key:04X}）"));
    }
    Ok(())
}

/// 目标键能不能用。
///
/// 与源键的区别：目标键可以被重映射重复使用（多个键指向同一目标），
/// 但对向类模式下它还会被反向映射占用，只能属于一对。
fn check_destination(
    key: ScanCode,
    mode: MappingMode,
    existing_all: &[Mapping],
    skip_index: Option<usize>,
) -> Result<(), String> {
    check_scan_bound(key)?;
    for (i, existing) in existing_all.iter().enumerate() {
        if Some(i) == skip_index || existing.source == DRAFT_SCAN {
            continue;
        }
        // 已经是别的映射的源键 → 那个槽位被占
        if existing.source == key {
            return Err(format!(
                "{} 已经用在「{}」里了，不能再当目标键。
                 请先删掉那一条，或换成别的键。",
                win::key_name(key),
                describe(existing)
            ));
        }
        // 对向类：目标键只能属于一对
        if is_pairing_mode(mode)
            && is_pairing_mode(existing.mode)
            && existing.destination == key
        {
            return Err(format!(
                "{} 已经和 {} 配成对了（「{}」），一个键只能属于一对。
                 请先删掉那一条，或者把这条改用「重映射」。",
                win::key_name(key),
                win::key_name(existing.source),
                describe(existing)
            ));
        }
    }
    Ok(())
}

/// 阶段一：这个键能不能当源键（或目标键）用。
///
/// 冲突有两种：
///   * 它已经是某条映射的源键——表按源键索引，会互相覆盖；
///   * 它已是对向映射的目标键——那个槽位被反向映射占着。
fn check_source(
    key: ScanCode,
    mode: MappingMode,
    existing_all: &[Mapping],
    skip_index: Option<usize>,
) -> Result<(), String> {
    check_scan_bound(key)?;
    for (i, existing) in existing_all.iter().enumerate() {
        if Some(i) == skip_index || existing.source == DRAFT_SCAN {
            continue;
        }
        if existing.source == key {
            return Err(format!(
                "{} 已经用在「{}」里了。请先删掉那一条，或换成别的键。",
                win::key_name(key),
                describe(existing)
            ));
        }
        // 对向映射的目标键被反向映射占着，不能再当源键
        if is_pairing_mode(existing.mode) && existing.destination == key {
            return Err(format!(
                "{} 已经作为「{}」的目标键配成对了，一个键只能属于一对。
                 请先删掉那一条，或换成别的键。",
                win::key_name(key),
                describe(existing)
            ));
        }
    }
    let _ = mode;
    Ok(())
}

/// 阶段二：两个键能不能配成一对。假设源键、目标键各自都已单独查过。
///
/// 剩下的只有"两者之间的关系"：不能映射到自己，以及源键不能是
/// 别的对向映射的目标键（那种情况下它的槽位被反向映射占着）。
fn validate_against(
    m: &Mapping,
    existing_all: &[Mapping],
    skip_index: Option<usize>,
) -> Result<(), String> {
    if m.source == m.destination {
        return Err(format!(
            "{} 不能映射到它自己。请换一个目标键。",
            win::key_name(m.source)
        ));
    }

    check_source(m.source, m.mode, existing_all, skip_index)?;
    check_destination(m.destination, m.mode, existing_all, skip_index)?;

    if !is_pairing_mode(m.mode) {
        return Ok(());
    }

    for (i, existing) in existing_all.iter().enumerate() {
        if Some(i) == skip_index || existing.source == DRAFT_SCAN {
            continue;
        }
        // 源键是别的对向映射的目标键 → 它的槽位被反向映射占着
        if is_pairing_mode(existing.mode) && existing.destination == m.source {
            return Err(format!(
                "{} 已经和 {} 配成对了（「{}」），不能再和 {} 配对。
                 请先删掉那一条，或换成别的键。",
                win::key_name(m.source),
                win::key_name(existing.source),
                describe(existing),
                win::key_name(m.destination)
            ));
        }
    }
    Ok(())
}

impl App {
    /* ---------- command dispatch ---------- */

    pub fn handle(&mut self, command: &str, payload: Value) -> Result<Value, String> {
        match command {
            "getState" => Ok(serde_json::to_value(self.state_view()).map_err(|e| e.to_string())?),

            "listPrograms" => Ok(json!({ "programs": win::running_programs() })),

            "addProfile" => {
                let program = payload
                    .get("program")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if program.is_empty() {
                    return Err("请先填写程序名".into());
                }
                // 程序名会进 JSON 配置和界面标题；换行只是脏数据，直接拒绝。
                if program.contains(['\n', '\r']) {
                    return Err("程序名不能包含换行".into());
                }
                if self
                    .settings
                    .profiles
                    .iter()
                    .any(|p| p.program.eq_ignore_ascii_case(&program))
                {
                    return Err(format!("已经存在名为 {program} 的配置文件"));
                }
                self.settings.profiles.push(Profile::new(program));
                self.settings.active_profile_index = self.settings.profiles.len() - 1;
                self.save()?;
                self.reapply();
                Ok(self.state()?)
            }

            "deleteProfile" => {
                let index = payload.get("index").and_then(Value::as_u64).ok_or("missing index")? as usize;
                if index >= self.settings.profiles.len() {
                    return Err("这个配置文件不存在，可能已经被删除了".into());
                }
                // 全局配置是所有未匹配程序时的兜底，删掉会让映射在某些情况下
                // 完全失效。它只能被改名，不能被删除。这条优先于数量检查，
                // 否则只剩全局时给的是"至少保留一个"，用户会以为是数量限制。
                if self.settings.profiles[index].program.is_empty() {
                    return Err("全局配置不能删除，它是没有匹配程序时的兜底".into());
                }
                if self.settings.profiles.len() <= 1 {
                    return Err("至少要保留一个配置文件".into());
                }
                self.settings.profiles.remove(index);
                // 删掉的项在当前选中之前时，后面所有项都往前挪了一位，
                // 选中索引必须跟着减一，否则会莫名其妙跳到下一个配置。
                if index < self.settings.active_profile_index {
                    self.settings.active_profile_index -= 1;
                }
                if self.settings.active_profile_index >= self.settings.profiles.len() {
                    self.settings.active_profile_index = self.settings.profiles.len() - 1;
                }
                self.save()?;
                self.reapply();
                Ok(self.state()?)
            }

            "selectProfile" => {
                let index = payload.get("index").and_then(Value::as_u64).ok_or("missing index")? as usize;
                if index >= self.settings.profiles.len() {
                    return Err("这个配置文件不存在，可能已经被删除了".into());
                }
                // active_profile_index 只是界面选中的编辑目标。运行时生效配置
                // 由前台程序决定（effective_index），切标签不影响它，所以不需要
                // 重装映射表或重置按键状态。
                self.settings.active_profile_index = index;
                self.save()?;
                Ok(self.state()?)
            }

            // 新建一条草稿映射。草稿没有按键，不写配置、不进查找表，
            // 等用户按下按键后由 updateMappingBinding 转正。
            "addMapping" => {
                let mode = parse_mode(payload.get("mode"))
                    // 新建的映射默认用「对向·后按生效」：这是这个工具最常用的场景
                    .unwrap_or(DEFAULT_MAPPING_MODE);

                let draft = Mapping {
                    source: DRAFT_SCAN,
                    destination: DRAFT_SCAN,
                    mode,
                };
                let profile = self.active_profile_mut()?;
                // 只允许存在一条草稿，避免反复点“添加”堆出一堆空行
                if let Some(pos) = profile.mappings.iter().position(|m| m.source == DRAFT_SCAN) {
                    profile.mappings.remove(pos);
                }
                profile.mappings.push(draft);
                Ok(self.state()?)
            }

            // ---- 准星 ----

            "updateCrosshair" => {
                // 界面会带上改动发起时的配置下标。拖动滑杆后 90ms 防抖期间
                // 用户可能已经切到别的配置标签——按"当前选中"写会把这边的
                // 参数写进另一份配置。带上下标就不会串；下标越界（配置已删）
                // 直接报错，不夹到别的配置上。
                let idx = self.profile_index_from(&payload)?;
                let payload_cfg = payload.get("crosshair").cloned().unwrap_or(Value::Null);
                let profile = self
                    .settings
                    .profiles
                    .get_mut(idx)
                    .ok_or("这个配置文件不存在，可能已经被删除了")?;
                let mut c = profile.crosshair;

                if let Some(v) = payload_cfg.get("enabled").and_then(Value::as_bool) {
                    c.enabled = v;
                }
                if let Some(v) = payload_cfg.get("style") {
                    if let Ok(s) = serde_json::from_value::<crate::settings::CrosshairStyle>(v.clone()) {
                        c.style = s;
                    }
                }
                if let Some(arr) = payload_cfg.get("color").and_then(Value::as_array) {
                    if arr.len() == 3 {
                        let mut rgb = [0u8; 3];
                        for (i, x) in arr.iter().enumerate() {
                            rgb[i] = x.as_u64().unwrap_or(255).min(255) as u8;
                        }
                        c.color = rgb;
                    }
                }
                if let Some(v) = payload_cfg.get("thickness").and_then(Value::as_u64) {
                    c.thickness = v.clamp(1, 20) as u32;
                }
                if let Some(v) = payload_cfg.get("gap").and_then(Value::as_u64) {
                    c.gap = v.min(100) as u32;
                }
                if let Some(v) = payload_cfg.get("size").and_then(Value::as_u64) {
                    c.size = v.clamp(1, 100) as u32;
                }
                if let Some(v) = payload_cfg.get("opacity").and_then(Value::as_u64) {
                    // 先夹到 0-100 再转 u8：`v as u8` 会截断，传 300 会变成 44，
                    // 用户看到的却是完全不相干的透明度。
                    c.opacity = v.min(100) as u8;
                }
                if let Some(v) = payload_cfg.get("outline").and_then(Value::as_u64) {
                    c.outline = v.min(10) as u32;
                }
                if let Some(v) = payload_cfg.get("outline_opacity").and_then(Value::as_u64) {
                    c.outline_opacity = v.min(100) as u8;
                }
                if let Some(v) = payload_cfg.get("center_dot").and_then(Value::as_bool) {
                    c.center_dot = v;
                }
                if let Some(v) = payload_cfg.get("center_dot_size").and_then(Value::as_u64) {
                    // 与界面滑杆和粗细的上限一致（1-20）
                    c.center_dot_size = v.clamp(1, 20) as u32;
                }
                if let Some(v) = payload_cfg.get("offset_x").and_then(Value::as_i64) {
                    c.offset_x = (v as i32).clamp(-4000, 4000);
                }
                if let Some(v) = payload_cfg.get("offset_y").and_then(Value::as_i64) {
                    c.offset_y = (v as i32).clamp(-4000, 4000);
                }

                if let Some(profile) = self.settings.profiles.get_mut(idx) {
                    profile.crosshair = c;
                }
                self.save()?;
                // 生效配置的准星参数从 settings 现取，刷新一次即可；
                // 改的是别的配置不影响前台显示。
                self.refresh_crosshair();
                Ok(self.state()?)
            }

            "setCrosshairKey" => {
                // hotkey / enableHotkey 二选一，传 null 表示清空。
                // 两者都是 {kind, code} 结构。按配置存储：带 profileIndex
                // 指定改哪份（界面编辑的那份），缺省为界面选中项。
                let parse = |key: &str| -> Result<Option<crate::settings::Hotkey>, String> {
                    match payload.get(key) {
                        Some(v) if !v.is_null() => {
                            let kind: crate::settings::HotkeyKind =
                                serde_json::from_value(v.get("kind").cloned().unwrap_or(Value::Null))
                                    .map_err(|_| "bad hotkey kind".to_string())?;
                            let raw = v
                                .get("code")
                                .and_then(Value::as_u64)
                                .ok_or("bad hotkey code")?;
                            if raw > u16::MAX as u64 {
                                return Err("快捷键编码超出范围".into());
                            }
                            // 鼠标键只有 5 个（左/右/中/侧键1/侧键2）
                            if kind == crate::settings::HotkeyKind::Mouse && raw > 4 {
                                return Err("鼠标键编号无效".into());
                            }
                            Ok(Some(crate::settings::Hotkey { kind, code: raw as u16 }))
                        }
                        _ => Ok(None),
                    }
                };
                let idx = self.profile_index_from(&payload)?;
                let Some(cur) = self.settings.profiles.get(idx) else {
                    return Err("这个配置文件不存在，可能已经被删除了".into());
                };
                // 先算好新值并完成校验，全部通过后再写回，避免校验失败时
                // 留下改了一半的内存状态。
                let new_hotkey = if payload.get("hotkey").is_some() {
                    parse("hotkey")?
                } else {
                    cur.hotkey
                };
                let new_enable = if payload.get("enableHotkey").is_some() {
                    parse("enableHotkey")?
                } else {
                    cur.enable_hotkey
                };
                // 两个快捷键不能是同一个键：Raw Input 里显示键优先匹配，
                // 启用键会被完全挡住，设了也没用。
                if let (Some(h), Some(e)) = (new_hotkey, new_enable) {
                    if h == e {
                        return Err("启用快捷键和显示快捷键不能是同一个键".into());
                    }
                }
                let new_mode = cur.hotkey_mode;
                if let Some(profile) = self.settings.profiles.get_mut(idx) {
                    profile.hotkey = new_hotkey;
                    profile.enable_hotkey = new_enable;
                }
                self.save()?;
                // 改的是当前生效配置：重新注册 Raw Input 并复位按住状态。
                // 换键前若正按着（准星亮着），松开事件不会再到——旧键已不再
                // 监听——准星会一直留着，所以按住状态必须清零。
                if self.effective_index == Some(idx) {
                    if let Some(overlay) = self.overlay.as_ref() {
                        overlay.set_hotkey(new_hotkey, new_enable);
                    }
                    self.hotkey_held = false;
                    if new_mode != HotkeyMode::Toggle {
                        self.crosshair_armed = initial_armed(new_mode);
                    }
                    self.refresh_crosshair();
                }
                Ok(self.state()?)
            }

            "setHotkeyMode" => {
                let mode = parse_hotkey_mode(payload.get("mode")).ok_or("bad hotkey mode")?;
                let idx = self.profile_index_from(&payload)?;
                let Some(profile) = self.settings.profiles.get_mut(idx) else {
                    return Err("这个配置文件不存在，可能已经被删除了".into());
                };
                profile.hotkey_mode = mode;
                self.save()?;
                // 切模式时按新语义重置显示状态：按住类从"没按住"开始。
                // 改的是当前生效配置才需要动运行时状态。
                if self.effective_index == Some(idx) {
                    self.hotkey_held = false;
                    if mode != HotkeyMode::Toggle {
                        self.crosshair_armed = initial_armed(mode);
                    }
                    self.refresh_crosshair();
                }
                Ok(self.state()?)
            }

            "updateMappingMode" => {
                let index = payload.get("index").and_then(Value::as_u64).ok_or("missing index")? as usize;
                let mode = parse_mode(payload.get("mode")).ok_or("bad mode")?;
                // 换模式同样会改变占用关系：重映射不占目标槽，对向类要占。
                // 不校验的话，把 B→D（重映射）改成对向就会和 A→D 抢 D，
                // 后装的那对镜像装不进去，界面上两条都显示正常却有一条不工作。
                let candidate = {
                    let profile = self.active_profile_mut()?;
                    let m = profile.mappings.get(index).ok_or("这条映射不存在，可能已经被删除了")?;
                    Mapping { source: m.source, destination: m.destination, mode }
                };
                let is_draft = candidate.source == DRAFT_SCAN || candidate.destination == DRAFT_SCAN;
                if !is_draft {
                    self.validate_pair(&candidate, Some(index))?;
                }
                let profile = self.active_profile_mut()?;
                let m = profile.mappings.get_mut(index).ok_or("这条映射不存在，可能已经被删除了")?;
                m.mode = mode;
                self.save()?;
                self.reapply();
                Ok(self.state()?)
            }

            "deleteMapping" => {
                let index = payload.get("index").and_then(Value::as_u64).ok_or("missing index")? as usize;
                let profile = self.active_profile_mut()?;
                if index >= profile.mappings.len() {
                    return Err("这条映射不存在，可能已经被删除了".into());
                }
                profile.mappings.remove(index);
                self.save()?;
                self.reapply();
                Ok(self.state()?)
            }

            "applyPreset" => {
                let preset = payload.get("preset").and_then(Value::as_str).ok_or("missing preset")?;
                let mode = parse_mode(payload.get("mode")).ok_or("bad mode")?;
                let mappings = preset_mappings(preset, mode)?;
                {
                    let profile = self.active_profile_mut()?;
                    profile.mappings = mappings;
                }
                self.save()?;
                self.reapply();
                Ok(self.state()?)
            }

            "resolveVirtualKey" => {
                let vk = payload.get("vk").and_then(Value::as_u64).ok_or("missing vk")? as u32;
                let scan = win::vk_to_scan(vk)
                    .ok_or_else(|| "这个按键不在支持的 108 键键盘范围内，无法绑定".to_string())?;
                Ok(json!({ "scan": scan, "name": win::key_name(scan) }))
            }

            "updateMappingBinding" => {
                let index = payload.get("index").and_then(Value::as_u64).ok_or("missing index")? as usize;
                let source = payload.get("source").and_then(Value::as_u64).ok_or("missing source")? as ScanCode;
                let destination = payload.get("destination").and_then(Value::as_u64).ok_or("missing destination")? as ScanCode;
                let mode = parse_mode(payload.get("mode")).ok_or("bad mode")?;
                // 只设了一侧时仍是草稿：不落盘、不进查找表。
                // 但**校验照做**——按第一个框时就该知道自己是不是白按。
                //
                // 源键为空时目标键没有意义（无主的映射既不能用也说不清），
                // 一并清掉，避免留下"只有目标"的半截状态。
                let destination = if source == DRAFT_SCAN { DRAFT_SCAN } else { destination };
                let complete = source != DRAFT_SCAN && destination != DRAFT_SCAN;

                if source != DRAFT_SCAN {
                    // 阶段一：这个键能不能当源键
                    self.validate_source(source, mode, Some(index))?;
                }
                if destination != DRAFT_SCAN {
                    // 目标键单独填写时也要校验——用户可能先点右边的框
                    self.validate_destination(destination, mode, Some(index))?;
                }
                if complete {
                    // 阶段二：两个键能不能配成对
                    self.validate_pair(
                        &Mapping { source, destination, mode },
                        Some(index),
                    )?;
                }
                {
                    let profile = self.active_profile_mut()?;
                    let m = profile.mappings.get_mut(index).ok_or("index out of range")?;
                    m.source = source;
                    m.destination = destination;
                    m.mode = mode;
                }

                // 草稿不参与 reapply（查找表会忽略它），但要落盘：
                // 清空已有键位时正是走到这里，不保存的话磁盘上留着旧映射，
                // 重启后又"复活"了。serialize 会跳过草稿行，所以不会写脏数据。
                self.save()?;
                self.reapply();
                Ok(self.state()?)
            }

            other => Err(format!("unknown command: {other}")),
        }
    }

    fn state(&self) -> Result<Value, String> {
        serde_json::to_value(self.state_view()).map_err(|e| e.to_string())
    }

    fn active_profile_mut(&mut self) -> Result<&mut Profile, String> {
        let idx = self
            .settings
            .active_profile_index
            .min(self.settings.profiles.len().saturating_sub(1));
        self.settings.profiles.get_mut(idx).ok_or_else(|| "no profile".into())
    }

    /// 解析命令里带的 `profileIndex`：缺省用界面当前选中项；带了但越界要报错，
    /// 不能悄悄夹到最后一个配置上（界面在防抖请求未发出时删掉配置就会带旧下标）。
    fn profile_index_from(&self, payload: &Value) -> Result<usize, String> {
        resolve_profile_index(
            payload.get("profileIndex"),
            self.settings.profiles.len(),
            self.settings.active_profile_index,
        )
    }
}

/// `profileIndex` 解析规则（纯函数，可单测）。
fn resolve_profile_index(
    requested: Option<&Value>,
    profile_count: usize,
    active: usize,
) -> Result<usize, String> {
    match requested.and_then(Value::as_u64) {
        Some(v) => {
            let idx = v as usize;
            if idx >= profile_count {
                return Err("这个配置文件不存在，可能已经被删除了".into());
            }
            Ok(idx)
        }
        None => Ok(active.min(profile_count.saturating_sub(1))),
    }
}

/// 从 JSON 值解析枚举（界面传来的 mode/style 等）。
fn parse_mode(v: Option<&Value>) -> Option<MappingMode> {
    v.and_then(|v| serde_json::from_value(v.clone()).ok())
}

fn parse_hotkey_mode(v: Option<&Value>) -> Option<HotkeyMode> {
    v.and_then(|v| serde_json::from_value(v.clone()).ok())
}

/// WASD and arrow presets, mirroring the original's two opposite pairs.
fn preset_mappings(preset: &str, mode: MappingMode) -> Result<Vec<Mapping>, String> {
    let (up, down, left, right) = match preset {
        "wasd" => (0x11u32, 0x1F, 0x1E, 0x20),
        "arrows" => (0xE148, 0xE150, 0xE14B, 0xE14D),
        other => return Err(format!("未知的预设：{other}")),
    };
    if !matches!(
        mode,
        MappingMode::Opposite | MappingMode::Neutral | MappingMode::OppositeNoRepress
    ) {
        return Err("预设只适用于对向模式".into());
    }

    Ok(vec![
        Mapping { source: up, destination: down, mode },
        Mapping { source: down, destination: up, mode },
        Mapping { source: left, destination: right, mode },
        Mapping { source: right, destination: left, mode },
    ])
}

/// Periodically re-evaluates which profile should be armed.
pub struct FocusPoller {
    last: Instant,
    interval: Duration,
}

impl FocusPoller {
    pub fn new() -> Self {
        FocusPoller {
            last: Instant::now(),
            interval: Duration::from_millis(120),
        }
    }

    pub fn due(&mut self) -> bool {
        if self.last.elapsed() >= self.interval {
            self.last = Instant::now();
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_prefers_exact_program_then_global() {
        let mut a = Profile::new("gameA.exe");
        a.crosshair.enabled = true;
        let mut b = Profile::new("GAMEB.EXE");
        b.hotkey_mode = HotkeyMode::HoldToShow;
        let g = Profile::new("");
        let profiles = vec![a, g, b];

        // 匹配到同名 program（忽略大小写）
        assert_eq!(resolve_effective(&profiles, Some("gamea.exe")), Some(0));
        assert_eq!(resolve_effective(&profiles, Some("gameB.exe")), Some(2));
        // 没有同名配置：回退全局
        assert_eq!(resolve_effective(&profiles, Some("other.exe")), Some(1));
        // 拿不到前台：同样回退全局
        assert_eq!(resolve_effective(&profiles, None), Some(1));
    }

    #[test]
    fn resolve_without_global_returns_none_for_unknown() {
        let profiles = vec![Profile::new("gameA.exe")];
        assert_eq!(resolve_effective(&profiles, Some("gameA.exe")), Some(0));
        assert_eq!(resolve_effective(&profiles, Some("other.exe")), None);
        assert_eq!(resolve_effective(&profiles, None), None);
    }

    #[test]
    fn resolve_prefers_named_over_global_even_if_global_is_first() {
        let profiles = vec![Profile::new(""), Profile::new("gameA.exe")];
        assert_eq!(resolve_effective(&profiles, Some("gameA.exe")), Some(1));
        assert_eq!(resolve_effective(&profiles, Some("other.exe")), Some(0));
    }

    #[test]
    fn initial_armed_matches_mode() {
        assert!(initial_armed(HotkeyMode::Toggle));
        assert!(initial_armed(HotkeyMode::HoldToHide));
        assert!(!initial_armed(HotkeyMode::HoldToShow));
    }

    #[test]
    fn presets_have_two_pairs() {
        let m = preset_mappings("wasd", MappingMode::Opposite).unwrap();
        assert_eq!(m.len(), 4);
        assert_eq!(m[0].source, 0x11);
        assert_eq!(m[0].destination, 0x1F);
    }

    #[test]
    fn arrows_use_extended_codes() {
        let m = preset_mappings("arrows", MappingMode::Neutral).unwrap();
        assert_eq!(m[0].source, 0xE148);
        assert!(m.iter().all(|x| x.source & 0xE100 != 0));
    }

    #[test]
    fn remap_is_rejected_for_presets() {
        assert!(preset_mappings("wasd", MappingMode::Remap).is_err());
    }

    #[test]
    fn unknown_preset_rejected() {
        assert!(preset_mappings("qwerty", MappingMode::Neutral).is_err());
    }

    #[test]
    fn default_mapping_mode_is_opposite() {
        assert_eq!(DEFAULT_MAPPING_MODE, MappingMode::Opposite);
    }

    #[test]
    fn resolve_profile_index_rejects_out_of_range() {
        // 越界报错而不是夹到最后一个配置
        let payload = serde_json::json!({ "profileIndex": 5 });
        assert!(resolve_profile_index(payload.get("profileIndex"), 2, 0).is_err());
        let payload = serde_json::json!({ "profileIndex": 1 });
        assert_eq!(resolve_profile_index(payload.get("profileIndex"), 2, 0), Ok(1));
        // 缺省用当前选中（并夹到合法范围）
        assert_eq!(resolve_profile_index(None, 2, 1), Ok(1));
        assert_eq!(resolve_profile_index(None, 2, 99), Ok(1));
        assert_eq!(resolve_profile_index(None, 0, 0), Ok(0));
    }

    #[test]
    fn mode_strings_roundtrip() {
        for m in MappingMode::all() {
            let v = serde_json::to_value(m).unwrap();
            let back: MappingMode = serde_json::from_value(v).unwrap();
            assert_eq!(back, m);
        }
    }

    fn m(source: ScanCode, destination: ScanCode, mode: MappingMode) -> Mapping {
        Mapping { source, destination, mode }
    }

    #[test]
    fn allows_normal_pairs() {
        // A->D 与 W->S 是两组独立的方向对
        let existing = [m(0x1E, 0x20, MappingMode::Opposite)];
        assert!(validate_against(&m(0x11, 0x1F, MappingMode::Opposite), &existing, None).is_ok());
    }

    #[test]
    fn rejects_shared_destination() {
        // 用户实际遇到的情况：3->4 已存在，再加 2->4
        let existing = [m(3, 4, MappingMode::Opposite)];
        let err = validate_against(&m(2, 4, MappingMode::Opposite), &existing, None)
            .expect_err("目标键被占用时必须拒绝");
        assert!(err.contains("只能属于一对"), "提示不够清楚：{err}");
    }

    #[test]
    fn rejects_shared_destination_in_neutral() {
        // 相互抵消同样会补反向映射，限制一样
        let existing = [m(3, 4, MappingMode::Neutral)];
        assert!(validate_against(&m(2, 4, MappingMode::Neutral), &existing, None).is_err());
    }

    #[test]
    fn rejects_target_used_as_other_source() {
        // 已有 4->3，再配 2->4：4 已被占为源键
        let existing = [m(4, 3, MappingMode::Opposite)];
        assert!(validate_against(&m(2, 4, MappingMode::Opposite), &existing, None).is_err());
    }

    #[test]
    fn rejects_source_that_is_other_mirror() {
        // 已有 3->4（会自动占住 4），再配 4->1：源键 4 已被镜像占住
        let existing = [m(3, 4, MappingMode::Opposite)];
        assert!(validate_against(&m(4, 1, MappingMode::Opposite), &existing, None).is_err());
    }

    #[test]
    fn remap_may_share_destination() {
        // 重映射是单向的，多个键指向同一目标完全合理
        let existing = [m(3, 4, MappingMode::Remap)];
        assert!(validate_against(&m(2, 4, MappingMode::Remap), &existing, None).is_ok());
    }

    #[test]
    fn remap_into_pair_target_is_allowed() {
        // 对向映射 3->4 存在时，再加一条 2->4 的重映射是允许的：
        // 重映射不占目标键槽位，不会破坏 3 和 4 的配对
        let existing = [m(3, 4, MappingMode::Opposite)];
        assert!(validate_against(&m(2, 4, MappingMode::Remap), &existing, None).is_ok());
    }

    #[test]
    fn rejects_duplicate_source() {
        let existing = [m(3, 4, MappingMode::Opposite)];
        assert!(validate_against(&m(3, 9, MappingMode::Opposite), &existing, None).is_err());
    }

    #[test]
    fn rejects_self_mapping() {
        assert!(validate_against(&m(5, 5, MappingMode::Opposite), &[], None).is_err());
    }

    #[test]
    fn skip_index_ignores_itself() {
        // 编辑已有映射时，不该和自己冲突
        let existing = [m(3, 4, MappingMode::Opposite)];
        assert!(
            validate_against(&m(3, 4, MappingMode::Opposite), &existing, Some(0)).is_ok()
        );
    }

    #[test]
    fn draft_is_ignored() {
        let existing = [m(DRAFT_SCAN, 4, MappingMode::Opposite)];
        assert!(validate_against(&m(2, 4, MappingMode::Opposite), &existing, None).is_ok());
    }

    /* ---- 阶段一：源键按下时就该拦 ---- */

    #[test]
    fn source_stage_rejects_used_source() {
        // 3 已经是源键，第一次按框就该拒绝，不必等第二个框
        let existing = [m(3, 4, MappingMode::Opposite)];
        let err = check_source(3, MappingMode::Opposite, &existing, None)
            .expect_err("重复源键应在第一阶段就拦住");
        assert!(err.contains("已经用在"), "提示不够清楚：{err}");
    }

    #[test]
    fn source_stage_rejects_pair_target() {
        // 4 是 3->4 的目标键，被反向映射占着，不能当源键
        let existing = [m(3, 4, MappingMode::Opposite)];
        let err = check_source(4, MappingMode::Opposite, &existing, None)
            .expect_err("目标键被反向映射占用时应当拦住");
        assert!(err.contains("配成对了"), "提示不够清楚：{err}");
    }

    #[test]
    fn source_stage_allows_free_key() {
        let existing = [m(3, 4, MappingMode::Opposite)];
        assert!(check_source(9, MappingMode::Opposite, &existing, None).is_ok());
    }

    #[test]
    fn source_stage_ignores_self_when_editing() {
        let existing = [m(3, 4, MappingMode::Opposite)];
        assert!(check_source(3, MappingMode::Opposite, &existing, Some(0)).is_ok());
    }

    #[test]
    fn remap_target_can_be_used_as_source() {
        // 重映射不占目标槽位，所以 4 作为重映射的目标后，仍可当源键
        let existing = [m(3, 4, MappingMode::Remap)];
        assert!(check_source(4, MappingMode::Opposite, &existing, None).is_ok());
    }

    /* ---- 错误提示要给出解法 ---- */

    #[test]
    fn conflict_message_names_the_blocking_mapping() {
        let existing = [m(3, 4, MappingMode::Opposite)];
        let err = validate_against(&m(2, 4, MappingMode::Opposite), &existing, None)
            .expect_err("应当拒绝");
        assert!(err.contains("请先删掉"), "缺少操作指引：{err}");
        assert!(err.contains("重映射"), "缺少替代方案：{err}");
    }

    #[test]
    fn rejects_scan_code_out_of_range() {
        // 查找表只有 0xE200 个槽位，超出的会被静默丢弃
        assert!(check_source(0xF000, MappingMode::Opposite, &[], None).is_err());
        assert!(check_destination(0xF000, MappingMode::Opposite, &[], None).is_err());
        assert!(check_source(0xE14B, MappingMode::Opposite, &[], None).is_ok());
    }

    #[test]
    fn self_mapping_message_offers_action() {
        let err = validate_against(&m(5, 5, MappingMode::Opposite), &[], None)
            .expect_err("应当拒绝");
        assert!(err.contains("换一个目标键"), "缺少操作指引：{err}");
    }

    /* ---- 只填目标键时的单独校验 ---- */

    #[test]
    fn destination_stage_rejects_used_source() {
        // A 已经是源键，不能拿来当目标
        let existing = [m(0x1E, 0x20, MappingMode::Opposite)];
        let err = check_destination(0x1E, MappingMode::Opposite, &existing, None)
            .expect_err("源键不能当目标键");
        assert!(err.contains("不能再当目标键"), "提示不清楚：{err}");
    }

    #[test]
    fn destination_stage_rejects_pair_target() {
        // D 已是 A->D 的目标，再指向 D 会撞车
        let existing = [m(0x1E, 0x20, MappingMode::Opposite)];
        assert!(
            check_destination(0x20, MappingMode::Opposite, &existing, None).is_err()
        );
    }

    #[test]
    fn destination_stage_allows_free_key() {
        let existing = [m(0x1E, 0x20, MappingMode::Opposite)];
        assert!(check_destination(0x1F, MappingMode::Opposite, &existing, None).is_ok());
    }

    #[test]
    fn remap_destination_may_repeat() {
        // 重映射的目标可以重复指向
        let existing = [m(0x1E, 0x20, MappingMode::Remap)];
        assert!(check_destination(0x20, MappingMode::Remap, &existing, None).is_ok());
    }

    #[test]
    fn remap_target_usable_as_pair_destination() {
        // 重映射用过 D 之后，对向映射仍可把 D 当目标
        let existing = [m(0x1E, 0x20, MappingMode::Remap)];
        assert!(
            check_destination(0x20, MappingMode::Opposite, &existing, None).is_ok()
        );
    }
}
