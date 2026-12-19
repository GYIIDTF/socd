//! Win32 platform layer: keyboard hook, injection, focus detection, key names.
//!
//! The hook callback runs on an arbitrary thread and must be fast, so it only
//! reads a shared snapshot and pushes actions onto a queue that the UI thread
//! drains. It never allocates or locks anything contended.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};

use windows_sys::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::ProcessStatus::K32EnumProcesses;
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyNameTextW, SendInput, INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetForegroundWindow, GetWindowThreadProcessId,
    SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_EXTENDED,
    LLKHF_INJECTED, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
};

use crate::settings::ScanCode;
use crate::socd::{self, BindTable, Inject, KeyState, Pass};

const MAX_PATH: usize = 260;
/// Windows reports extended keys with a bare scan code that collides with the
/// numpad. We tag them so the two never alias, same trick as the original.
const EXTENDED_TAG: u32 = 0xE100;
const NUMLOCK_SCAN: u32 = 69;

pub struct HookState {
    /// Grouped so a profile switch swaps table+keys atomically with respect to
    /// the hook thread. Contention is near zero: the hook only takes it when
    /// the state actually changes.
    pub machine: Mutex<Machine>,
    /// Set by the focus watcher; when false the hook passes everything through.
    pub enabled: AtomicBool,
}

impl HookState {
    pub fn new() -> Self {
        HookState {
            machine: Mutex::new(Machine::default()),
            enabled: AtomicBool::new(false),
        }
    }
}

#[derive(Default)]
pub struct Machine {
    pub table: BindTable,
    pub keys: KeyState,
}

/// Owns the installed hook. Dropping it uninstalls.
pub struct HookGuard {
    handle: isize,
}

unsafe impl Send for HookGuard {}

impl Drop for HookGuard {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe { UnhookWindowsHookEx(self.handle as _) };
        }
    }
}

static STATE: Mutex<Option<Arc<HookState>>> = Mutex::new(None);

/// Installs the global low-level keyboard hook.
pub fn install(state: Arc<HookState>) -> Result<HookGuard, String> {
    *STATE.lock().unwrap() = Some(state);

    unsafe {
        let module: HINSTANCE = GetModuleHandleW(std::ptr::null());
        let handle = SetWindowsHookExW(WH_KEYBOARD_LL as i32, Some(hook_proc), module, 0);
        if handle.is_null() {
            return Err("SetWindowsHookExW failed".into());
        }
        Ok(HookGuard { handle: handle as isize })
    }
}

unsafe extern "system" fn hook_proc(n_code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if n_code != HC_ACTION as i32 {
        return CallNextHookEx(std::ptr::null_mut(), n_code, wparam, lparam);
    }

    let Some(state) = current_state() else {
        return unsafe { CallNextHookEx(std::ptr::null_mut(), n_code, wparam, lparam) };
    };

    let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };

    // Our own injections come back through this hook; let them pass untouched.
    if kb.flags & LLKHF_INJECTED != 0 {
        return unsafe { CallNextHookEx(std::ptr::null_mut(), n_code, wparam, lparam) };
    }

    // NumLock chatter around numpad keys carries no user intent.
    if kb.scanCode == NUMLOCK_SCAN {
        return unsafe { CallNextHookEx(std::ptr::null_mut(), n_code, wparam, lparam) };
    }

    let is_down = wparam as u32 == WM_KEYDOWN as u32 || wparam as u32 == WM_SYSKEYDOWN as u32;

    let mut scan = kb.scanCode;
    if kb.flags & LLKHF_EXTENDED != 0 {
        scan |= EXTENDED_TAG;
    }

    if !state.enabled.load(Ordering::Relaxed) {
        return unsafe { CallNextHookEx(std::ptr::null_mut(), n_code, wparam, lparam) };
    }

    // If the UI thread is mid-swap we skip this event rather than block input.
    let outcome = match state.machine.try_lock() {
        Ok(mut m) => {
            let repeat = m.keys.is_down(scan) && is_down;
            let Machine { table, keys } = &mut *m;
            // 注入计数由 handle 内部维护（见 KeyState::acquire/release），
            // 钩子关闭时靠它补发 up。
            socd::handle_with(table, keys, scan, is_down, repeat, is_modifier_scan(scan))
        }
        Err(TryLockError::WouldBlock) => {
            return unsafe { CallNextHookEx(std::ptr::null_mut(), n_code, wparam, lparam) };
        }
        Err(TryLockError::Poisoned(p)) => {
            let mut m = p.into_inner();
            let repeat = m.keys.is_down(scan) && is_down;
            let Machine { table, keys } = &mut *m;
            socd::handle_with(table, keys, scan, is_down, repeat, is_modifier_scan(scan))
        }
    };

    for action in &outcome.actions {
        let (code, flags_up) = match action {
            Inject::Down(c) => (*c, false),
            Inject::Up(c) => (*c, true),
        };
        inject_scancode(code, flags_up);
    }

    let swallowed = outcome.pass == Pass::Swallow;

    if swallowed {
        1
    } else {
        unsafe { CallNextHookEx(std::ptr::null_mut(), n_code, wparam, lparam) }
    }
}

/// 这些扫描码对应系统的修饰键。键盘钩子必须知道它们，因为 Windows 对
/// 裸修饰键（尤其 Alt）有额外的系统行为，放行就会触发。
pub fn is_modifier_scan(scan: ScanCode) -> bool {
    // 扩展键的标记是 EXTENDED_TAG（0xE100）：右 Ctrl 0xE11D、右 Alt 0xE138、
    // 左/右 Win 0xE15B / 0xE15C。别写成 0xE01D / 0xE038，那样永远匹配不上。
    matches!(
        scan,
        0x2A | 0x36        // 左/右 Shift
        | 0x1D | 0xE11D    // 左/右 Ctrl
        | 0x38 | 0xE138    // 左/右 Alt
        | 0xE15B | 0xE15C  // 左/右 Win
    )
}

/// 补发所有"已注入按下、尚未松开"的目标键。
///
/// 钩子即将被禁用时必须调用：禁用后物理键的 keyup 不再经过我们，
/// 被注入的键就没有机会收到 up，会在系统里一直保持按下。
pub fn release_injected(state: &HookState) {
    let mut m = state.machine.lock().unwrap();
    for code in m.keys.take_pending() {
        inject_scancode(code, true);
    }
}

fn current_state() -> Option<Arc<HookState>> {
    // try_lock: a contended lock means the UI is mid-swap, so skip this event
    // rather than stall the input pipeline.
    STATE.try_lock().ok().and_then(|g| g.clone())
}

pub fn inject_scancode(scan: u32, key_up: bool) {
    let extended = scan & EXTENDED_TAG != 0;
    let code = (scan & 0xFF) as u16;

    let mut flags = KEYEVENTF_SCANCODE;
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }

    unsafe {
        let mut input: INPUT = std::mem::zeroed();
        input.r#type = INPUT_KEYBOARD;
        input.Anonymous.ki = KEYBDINPUT {
            wVk: 0,
            wScan: code,
            dwFlags: flags,
            time: 0,
            dwExtraInfo: 0,
        };
        SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
    }
}

/// 标准 108 键布局的虚拟键白名单：104 键 ANSI 布局 + 4 个媒体键
/// （音量减 / 音量加 / 静音 / 播放暂停，108 键键盘多出来的就是这一排）。
///
/// 不在表里的键一律拒绝绑定：F13–F24、浏览器键、其他多媒体键、
/// 日韩输入法专用键等都不属于 108 键键盘。
const SUPPORTED_VKS: &[u32] = &[
    // ---- 主键区 ----
    // 字母 A-Z
    0x41, 0x42, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4A, 0x4B, 0x4C, 0x4D,
    0x4E, 0x4F, 0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5A,
    // 数字 0-9
    0x30, 0x31, 0x32, 0x33, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39,
    // 符号：` - = [ ] \ ; ' , . /
    0xC0, 0xBD, 0xBB, 0xDB, 0xDD, 0xDC, 0xBA, 0xDE, 0xBC, 0xBE, 0xBF,
    // 控制键：Esc Backspace Tab Enter CapsLock Space
    0x1B, 0x08, 0x09, 0x0D, 0x14, 0x20,
    // 修饰键与 Win/Menu。
    // 浏览器按下 Shift/Ctrl/Alt 时 keyCode 给的是通用码 0x10/0x11/0x12，
    // 不区分左右（0xA0–0xA5 是 IE 时代的左右区分码，现代浏览器不会发出，已删）。
    0x10, 0x11, 0x12, 0x5B, 0x5C, 0x5D,
    // ---- 功能键 F1-F12 ----
    0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7A, 0x7B,
    // ---- 编辑/导航区 ----
    // PrintScreen ScrollLock Pause
    0x2C, 0x91, 0x13,
    // Insert Delete Home End PageUp PageDown
    0x2D, 0x2E, 0x24, 0x23, 0x21, 0x22,
    // 方向键
    0x25, 0x26, 0x27, 0x28,
    // ---- 小键盘 ----
    // NumLock / * - + . 和 0-9（小键盘 Enter 与主 Enter 共用 VK 0x0D）
    0x90, 0x6F, 0x6A, 0x6B, 0x6D, 0x6E,
    0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    // ---- 108 键多出来的 4 个媒体键 ----
    0xAD, 0xAE, 0xAF, 0xB3,
];

/// Converts a browser virtual-key code (`KeyboardEvent.keyCode`) into the
/// scan code this program uses everywhere else.
///
/// The page cannot know scan codes, and `MapVirtualKey` alone cannot tell an
/// arrow key from the numpad clone, so extended keys are handled explicitly.
pub fn vk_to_scan(vk: u32) -> Option<u32> {
    // 只支持标准 108 键布局里的键，其余一律拒绝
    if !SUPPORTED_VKS.contains(&vk) {
        return None;
    }

    // 这些键的物理扫描码是固定的扩展码，`MapVirtualKeyW` 给不出来：
    // 媒体键返回的是"同名的普通键"扫描码（音量静音→0x20 即 D 键），
    // 菜单键/PrintScreen 返回不带扩展标记的错误值，Pause 直接返回 0。
    // 拿错值比拿不到更糟——用户按音量键，被改掉的却是 D 键。
    const FIXED: &[(u32, u32)] = &[
        (0x5D, 0xE15D), // 菜单键
        (0x2C, 0xE137), // PrintScreen
        (0x13, 0x45),   // Pause（Ctrl+Pause 的前半）
        (0xAD, 0xE020), // 音量静音
        (0xAE, 0xE02E), // 音量减
        (0xAF, 0xE030), // 音量加
        (0xB3, 0xE022), // 播放/暂停
    ];
    if let Some(&(_, scan)) = FIXED.iter().find(|(v, _)| *v == vk) {
        return Some(scan);
    }

    // 其余扩展键：MapVirtualKeyW 返回的扫描码本身正确，只差扩展标记。
    // 注意 ScrollLock(0x91) 不在此列：它的扫描码是普通的 0x46，
    // 带上扩展标记会变成 Break。
    let extended = matches!(
        vk,
        0x21..=0x28 | 0x2D..=0x2E | 0x90 | 0x6F | 0x5B | 0x5C
    );

    let scan = unsafe {
        windows_sys::Win32::UI::Input::KeyboardAndMouse::MapVirtualKeyW(vk, MAPVK_VK_TO_VSC)
    };
    if scan == 0 {
        return None;
    }
    Some(if extended { scan | EXTENDED_TAG } else { scan })
}

const MAPVK_VK_TO_VSC: u32 = 0;

/// Reads the timestamp field out of a `KBDLLHOOKSTRUCT`; kept for parity with
/// the debug view's ordering needs.
///
/// 显示名直接用 Windows 返回的英文键名；只有媒体键等系统命名不可靠的
/// 键按扫描码给出英文名（GetKeyNameTextW 会把音量静音显示成 "D"）。
pub fn key_name(scan: u32) -> String {
    if let Some(name) = media_key_name(scan) {
        return name.to_string();
    }

    let extended = scan & EXTENDED_TAG != 0;
    let lparam = (scan & 0xFF) << 16 | if extended { 1 << 24 } else { 0 };
    let mut buf = [0u16; 128];

    let len = unsafe { GetKeyNameTextW(lparam as i32, buf.as_mut_ptr(), buf.len() as i32) };
    if len <= 0 {
        return format!("0x{scan:X}");
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

/// 系统命名不可靠的键，按扫描码直接给英文名。
/// 这些键 GetKeyNameTextW 会返回错误的名字（如音量静音显示成 "D"）。
fn media_key_name(scan: u32) -> Option<&'static str> {
    Some(match scan {
        0xE020 => "Volume Mute",
        0xE02E => "Volume Down",
        0xE030 => "Volume Up",
        0xE022 => "Play/Pause",
        0xE15D => "Menu",
        0xE137 => "PrintScreen",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::{key_name, vk_to_scan};

    #[test]
    fn named_keys_use_system_names() {
        // 普通键直接显示 Windows 返回的英文名
        assert_eq!(key_name(0x1E), "A");
        assert_eq!(key_name(0x3B), "F1");
        assert_eq!(key_name(0x39), "Space");
        assert_eq!(key_name(0xE14B), "Left");
        assert_eq!(key_name(0xE151), "Page Down");
    }

    /// 媒体键、菜单键、PrintScreen 的物理扫描码是固定的扩展码。
    /// 这些必须走固定表：MapVirtualKeyW 会把音量静音映射成 0x20（D 键），
    /// 用户按音量键会把 D 改掉。
    #[test]
    fn media_keys_use_real_scan_codes() {
        assert_eq!(vk_to_scan(0xAD), Some(0xE020), "音量静音不能是 D 键");
        assert_eq!(vk_to_scan(0xAE), Some(0xE02E), "音量减不能是 C 键");
        assert_eq!(vk_to_scan(0xAF), Some(0xE030), "音量加不能是 B 键");
        assert_eq!(vk_to_scan(0xB3), Some(0xE022), "播放不能是 G 键");
        assert_eq!(vk_to_scan(0x5D), Some(0xE15D), "菜单键要带扩展标记");
        assert_eq!(vk_to_scan(0x2C), Some(0xE137), "PrintScreen 是 0x37|ext");
        assert_eq!(vk_to_scan(0x13), Some(0x45), "Pause 不能返回 None");
    }

    #[test]
    fn scroll_lock_is_not_extended() {
        // ScrollLock 的扫描码是普通 0x46；带扩展标记会变成 Break(0xE146)
        assert_eq!(vk_to_scan(0x91), Some(0x46));
        assert_eq!(vk_to_scan(0x90), Some(0xE145), "NumLock 才是扩展键");
    }

    #[test]
    fn non_108_keys_are_rejected() {
        // F13–F24、Sleep、浏览器键、其他多媒体键、日韩输入法键都不在 108 键布局里
        for vk in [
            0x7C, 0x7D, 0x85, 0x87, // F13–F24
            0x5F, // Sleep
            0xA6, 0xA7, 0xAC, // 浏览器后退/前进/主页
            0xB0, 0xB1, 0xB2, // 下一首/上一首/停止
            0xB4, 0xB5, 0xB6, 0xB7, // 邮件/媒体选择/应用键
            0x2F, 0xC1, 0xE9, 0xF1, 0xFB, // Help/ABNT/日韩输入法
            0x01, 0x09 + 0xF0, // 保留码
        ] {
            assert_eq!(vk_to_scan(vk), None, "0x{vk:X} 不属于 108 键，应拒绝");
        }
    }

    #[test]
    fn supported_vk_set_matches_108_key_layout() {
        // 108 个物理键对应 104 个浏览器 keyCode：
        //   小键盘 Enter 与主 Enter 共用 0x0D（-1）
        //   Shift/Ctrl/Alt 左右各 2 键共用 0x10/0x11/0x12（-3）
        use super::SUPPORTED_VKS;
        assert_eq!(SUPPORTED_VKS.len(), 104);
        // 每个都真的能解析出扫描码
        for &vk in SUPPORTED_VKS {
            assert!(vk_to_scan(vk).is_some(), "白名单里的 0x{vk:X} 解析失败");
        }
        // IE 时代的左右区分码浏览器不会发出，已删
        for vk in [0xA0, 0xA1, 0xA2, 0xA3, 0xA4, 0xA5] {
            assert_eq!(vk_to_scan(vk), None, "0x{vk:X} 不应再支持");
        }
    }

    #[test]
    fn modifier_scan_tag_matches_extended_convention() {
        use super::is_modifier_scan;
        // 左右 Shift/Ctrl/Alt 的两种扫描码都要认，扩展键带 0xE100 标记
        for scan in [
            0x2A, 0x36, 0x1D, 0xE11D, 0x38, 0xE138, 0xE15B, 0xE15C,
        ] {
            assert!(is_modifier_scan(scan), "0x{scan:X} 应算修饰键");
        }
        // 旧的错误标记不能命中（它们不是任何真实扫描码）
        for scan in [0xE01D, 0xE038, 0xE05B, 0xE05C] {
            assert!(!is_modifier_scan(scan), "0x{scan:X} 不是真实扫描码");
        }
        assert!(!is_modifier_scan(0x1E), "A 不是修饰键");
        assert!(!is_modifier_scan(0x39), "空格不是修饰键");
    }

    #[test]
    fn media_key_names_ignore_system_lookup() {
        // GetKeyNameTextW 对扩展 0x20 会返回 "D"，必须按扫描码覆盖
        assert_eq!(key_name(0xE020), "Volume Mute");
        assert_eq!(key_name(0xE022), "Play/Pause");
        assert_eq!(key_name(0xE15D), "Menu");
        assert_eq!(key_name(0xE137), "PrintScreen");
    }

    #[test]
    fn ordinary_keys_still_work() {
        assert_eq!(vk_to_scan(0x41), Some(0x1E), "A");
        assert_eq!(vk_to_scan(0x44), Some(0x20), "D");
        assert_eq!(vk_to_scan(0x20), Some(0x39), "空格");
        assert_eq!(vk_to_scan(0x25), Some(0xE14B), "方向键带扩展标记");
    }

}

/// Returns the basename of the executable owning the foreground window, or
/// `None` when nothing is focused (or the process is not readable).
/// 最近一次查询的前台窗口及其程序名。
///
/// 调用方每 120ms 轮询一次，而 `OpenProcess` + `QueryFullProcessImageNameW`
/// 是两次系统调用。窗口没变时没必要重查，缓存一次即可省掉绝大部分开销。
static LAST_FG: Mutex<Option<(usize, u32, Option<String>)>> = Mutex::new(None);

pub fn foreground_program() -> Option<String> {
    unsafe {
        let hwnd: HWND = GetForegroundWindow();
        if hwnd.is_null() {
            return None;
        }

        let key = hwnd as usize;
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        // 缓存同时记 HWND 和 PID。只比 HWND 是不够的：USER32 会回收窗口
        // 句柄，旧窗口销毁后新窗口可能拿到同一个值，于是返回上一个进程的
        // 名字——配置会在错误的程序里激活，或者在正确的程序里不激活。
        if let Ok(cache) = LAST_FG.lock() {
            if let Some((cached_hwnd, cached_pid, ref name)) = *cache {
                if cached_hwnd == key && cached_pid == pid {
                    return name.clone();
                }
            }
        }

        if pid == 0 {
            // Windows reports the idle process for a brief moment while a window
            // minimizes or is destroyed.
            return None;
        }

        let name = process_exe_name(pid);

        if let Ok(mut cache) = LAST_FG.lock() {
            *cache = Some((key, pid, name.clone()));
        }
        name
    }
}

fn process_exe_name(pid: u32) -> Option<String> {
    unsafe {
        // 只请求 QUERY_LIMITED_INFORMATION。QueryFullProcessImageNameW 需要的
        // 就是它，而 QUERY_INFORMATION 是更宽的权限——同时申请两者时，系统
        // 按最严的那个判定，受保护进程（带反作弊的游戏等）会直接拒绝，
        // 明明只申请 LIMITED 就能读。权限要得越少，能打开的进程越多。
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }

        let mut buf = [0u16; MAX_PATH];
        let mut size = MAX_PATH as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut size);
        windows_sys::Win32::Foundation::CloseHandle(handle);

        if ok == 0 || size == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..size as usize]);
        Some(
            path.rsplit(['\\', '/'])
                .next()
                .unwrap_or(&path)
                .to_string(),
        )
    }
}

/// Enumerates running executables, for the "add profile" picker.
pub fn running_programs() -> Vec<String> {
    let mut pids = vec![0u32; 4096];
    let mut needed: u32 = 0;

    unsafe {
        let ok = K32EnumProcesses(
            pids.as_mut_ptr(),
            (pids.len() * std::mem::size_of::<u32>()) as u32,
            &mut needed,
        );
        if ok == 0 {
            return Vec::new();
        }
        pids.truncate(needed as usize / std::mem::size_of::<u32>());
    }

    let mut names: Vec<String> = pids
        .into_iter()
        .filter(|&pid| pid != 0)
        .filter_map(process_exe_name)
        .collect();

    names.sort_by_key(|n| n.to_ascii_lowercase());
    names.dedup();
    names
}
