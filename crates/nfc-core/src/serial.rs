//! 串口枚举与设备连接。对标原版 `SerialPort.list()` / `conn-usb-devices` / `setNFCConfig`。
//!
//! 生产实现走 `serialport` crate（`real-serial` feature），单测用 `MockSerial`，
//! 因此本模块默认编译不引入系统库依赖。

use std::fs;
use std::time::{Duration, Instant};

use crate::i18n;
use crate::paths::{Paths, DEVICE_SPEED};
use crate::runner::{Chunk, GateState, ToolError, ToolRunner};
use crate::state::{AppState, DeviceState, Event, Indicator};

/// 下拉列表展示时剥离的串口前缀，对标 preload.js `devicePrefix`。
pub const DEVICE_PREFIX: &str = "/dev/tty.";

/// 「断开设备」的动作参数。原版用单个空格表示。
pub const DEVICE_NONE: &str = " ";

/// 连接成功标记，对标原版 `value.indexOf("NFC device: NFC_Device opened") >= 0`。
pub const MARKER_OPENED: &str = "NFC device: NFC_Device opened";

/// 连接失败标记。
pub const MARKER_UNABLE: &str = "Unable to open NFC device";

/// 连接握手超时。nfc-list 正常 1–2s 内出结论；半开串口 / 读卡器挂死时
/// 原版会永久停在「连接中」且全部任务被门禁挡死（仅剩手动「停止」逃生门）。
/// 超时即 kill 并按普通连接失败收尾（§6.2 #33）。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// 串口枚举与连接流程的错误。
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
pub enum DeviceError {
    /// 枚举失败（权限 / 系统调用失败）。
    #[error("serial enumeration failed: {0}")]
    Enumerate(String),
    /// 写 `libnfc.conf` 失败。
    #[error("write libnfc.conf failed: {0}")]
    WriteConfig(String),
    /// `nfc-list` 启动失败。保留 `ToolError` 原类型，调用方可区分
    /// NotConnected（门禁拒绝）/ Busy（任务运行中）/ SpawnFailed。
    #[error(transparent)]
    Tool(#[from] ToolError),
}

/// 串口枚举抽象。生产实现 `RealSerial`，单测与演示用 `MockSerial`。
/// `Send + Sync`：允许持 `Box<dyn SerialTrait>` 的 `PortScanner` 跨线程移动。
pub trait SerialTrait: Send + Sync {
    /// 枚举全部串口短名，对标 `SerialPort.list()` 后取 `port["path"]`。
    fn available_ports(&self) -> Result<Vec<String>, DeviceError>;
}

/// 固定列表实现，供单测与零硬件演示使用。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MockSerial {
    pub ports: Vec<String>,
}

/// 可在测试运行中替换端口列表的 mock，用 `Arc<Mutex<..>>` 共享。
///
/// 热插拔的真实形态是**同一个** scanner 每 500ms 轮询一次、列表发生变化。
/// 固定列表的 `MockSerial` 做不到这点——换 scanner 会把 `last` 一并重置，
/// 于是"拔线"（列表变空）会被误判成"首次扫描"，测不出变化检测逻辑。
#[derive(Debug, Clone, Default)]
pub struct MutableSerial {
    inner: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl MutableSerial {
    pub fn new(ports: &[&str]) -> Self {
        Self {
            inner: std::sync::Arc::new(std::sync::Mutex::new(
                ports.iter().map(|s| (*s).to_string()).collect(),
            )),
        }
    }

    /// 替换端口列表（模拟热插拔）。
    pub fn set(&self, ports: &[&str]) {
        *self.inner.lock().unwrap() = ports.iter().map(|s| (*s).to_string()).collect();
    }
}

impl SerialTrait for MutableSerial {
    fn available_ports(&self) -> Result<Vec<String>, DeviceError> {
        Ok(self.inner.lock().unwrap().clone())
    }
}

impl MockSerial {
    pub fn from<I, S>(ports: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            ports: ports.into_iter().map(Into::into).collect(),
        }
    }
}

impl SerialTrait for MockSerial {
    fn available_ports(&self) -> Result<Vec<String>, DeviceError> {
        Ok(self.ports.clone())
    }
}

/// 生产实现，对标 `SerialPort.list()`。
#[cfg(feature = "real-serial")]
#[derive(Debug, Default, Clone, Copy)]
pub struct RealSerial;

#[cfg(feature = "real-serial")]
impl SerialTrait for RealSerial {
    fn available_ports(&self) -> Result<Vec<String>, DeviceError> {
        // serialport 4.x 的 `SerialPortInfo` 没有 `path` 字段，设备路径为 `port_name`。
        serialport::available_ports()
            .map(|ports| ports.into_iter().map(|p| p.port_name).collect())
            .map_err(|e| DeviceError::Enumerate(e.to_string()))
    }
}

/// 对标 renderer `isListEqual`：长度相同且逐元素相等（顺序敏感）。
pub fn is_device_list_equal(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x == y)
}

/// 热插拔扫描器：结果与上次推送比对，变化才返回 `Some`。
///
/// 轮询周期（500ms）由 app 侧定时器负责，本结构只管比对。
pub struct PortScanner {
    serial: Box<dyn SerialTrait>,
    last: Vec<String>,
}

impl PortScanner {
    pub fn new(serial: Box<dyn SerialTrait>) -> Self {
        Self {
            serial,
            last: Vec::new(),
        }
    }

    /// 上次推送的列表（从未推送过时为空）。
    pub fn ports(&self) -> &[String] {
        &self.last
    }

    pub fn scan_if_changed(&mut self) -> Result<Option<Vec<String>>, DeviceError> {
        let ports = self.serial.available_ports()?;
        if is_device_list_equal(&ports, &self.last) {
            Ok(None)
        } else {
            self.last = ports.clone();
            Ok(Some(ports))
        }
    }
}

/// `libnfc.conf` 解析器无法表示的字符（`conf.c` 的 `escaped_value` 见到下一个
/// 引号就截断，且**不做**反斜杠转义）。命中则整行被截断、剩余部分变成伪行，
/// 连接必然失败而原因极难查，故宁可在写文件前直接拒绝。
fn invalid_device_chars(device: &str) -> Option<char> {
    const BAD: &[char] = &['"', '\n', '\r', '\0'];
    BAD.iter().find(|c| device.contains(**c)).copied()
}

/// 写 `libnfc.conf`。内容见 `Paths::libnfc_conf`，波特率由调用方指定
/// （S18：设置面板可调；默认 [`crate::paths::DEVICE_SPEED`]）。
pub fn write_nfc_config(paths: &Paths, device: &str, speed: u32) -> Result<(), DeviceError> {
    if let Some(ch) = invalid_device_chars(device) {
        return Err(DeviceError::WriteConfig(format!(
            "invalid device name {device:?}: {ch:?} cannot be represented in libnfc.conf"
        )));
    }
    if let Some(parent) = paths.nfc_config().parent() {
        fs::create_dir_all(parent).map_err(|e| DeviceError::WriteConfig(e.to_string()))?;
    }
    fs::write(paths.nfc_config(), Paths::libnfc_conf(device, speed))
        .map_err(|e| DeviceError::WriteConfig(e.to_string()))
}

/// 判定累计的 `nfc-list` 输出：`Some(true)` 已连接、`Some(false)` 未连接、`None` 未知。
///
/// 两个标记同现时以成功优先（实际输出不会同时出现）。
pub fn judge_connect(text: &str) -> Option<bool> {
    if text.contains(MARKER_OPENED) {
        Some(true)
    } else if text.contains(MARKER_UNABLE) {
        Some(false)
    } else {
        None
    }
}

/// 只在本次新增 / 跨边界完成的标记上判定连接。
///
/// `prev_len` 是追加当前 chunk 前的累计长度。已判过的旧标记不会反复触发；
/// 后到的新标记仍可覆盖先前的结论（opened → unable / unable → opened）。
fn judge_connect_new(text: &str, prev_len: usize) -> Option<bool> {
    let mut best: Option<(usize, bool)> = None;
    for (marker, value) in [(MARKER_OPENED, true), (MARKER_UNABLE, false)] {
        if let Some(pos) = text.rfind(marker) {
            let end = pos + marker.len();
            if end > prev_len && (best.is_none() || end > best.unwrap().0) {
                best = Some((end, value));
            }
        }
    }
    best.map(|(_, value)| value)
}

/// `nfc-list` 连接流程。对标原版 `conn-usb-devices` + `setNFCConfig`：
/// `begin` 写配置并启动，`pump` 逐块判定，`finish` 收尾。
///
/// 调用方须先设置 `state.current_device` 再算 `GateState`，否则 `gate` 会把
/// `nfc-list` 判为 `NotConnected`（原版门禁在 `currentDevice === null` 时无条件拒绝）。
pub struct ConnectFlow {
    device: String,
    /// 连接时写入 `libnfc.conf` 的波特率。S18：由 `state.current_speed` 提供，
    /// 默认 115200。
    speed: u32,
    output: String,
    connected: Option<bool>,
    /// 握手死线：`new` 起算 `CONNECT_TIMEOUT`。到点仍无定论即判超时。
    deadline: Instant,
    /// 超时强制收尾标记：`finish` 据此把 kill 造成的信号退出伪装成
    /// 「正常退出的连接失败」，不触发 `TaskDone` 的 killed 分支
    /// （那会弹「任务被终止」——超时不是用户终止的）。
    timed_out: bool,
}

impl ConnectFlow {
    pub fn new(device: impl Into<String>) -> Self {
        Self {
            device: device.into(),
            speed: DEVICE_SPEED,
            output: String::new(),
            connected: None,
            deadline: Instant::now() + CONNECT_TIMEOUT,
            timed_out: false,
        }
    }

    /// 是否已有连接定论（opened / unable 任一命中）。
    ///
    /// 判定本身见 `pump`：两条通道各自独立、后到者仍可覆盖——这里只是
    /// 供超时判据查询「有没有定论」，不得短路判定（S12-8 门禁盯着）。
    fn has_verdict(&self) -> bool {
        self.connected.is_some()
    }

    /// 握手是否已到死线且尚无定论（已判定成功/失败、或已进入超时收尾的不再触发）。
    pub(crate) fn expired(&self) -> bool {
        !self.has_verdict() && !self.timed_out && Instant::now() >= self.deadline
    }

    /// 进入超时收尾：调用方随即 kill 子进程，`finish` 按普通失败语义落账。
    pub(crate) fn mark_timed_out(&mut self) {
        self.timed_out = true;
    }

    /// 测试专用：重设死线（传 `Duration::ZERO` 即下一帧立即超时），免得单测真等 10 秒。
    #[cfg(test)]
    pub(crate) fn arm_timeout(&mut self, d: Duration) {
        self.deadline = Instant::now() + d;
    }

    /// S18：连接前设置波特率（设置面板改速后重连时由 engine 传入）。
    pub fn with_speed(mut self, speed: u32) -> Self {
        self.speed = speed;
        self
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    /// 写 `libnfc.conf` 并启动 `nfc-list`。任何一步失败都置 `DeviceState::Failed`。
    pub fn begin(
        &mut self,
        paths: &Paths,
        runner: &mut dyn ToolRunner,
        gs: &GateState,
        emit: &mut dyn FnMut(Event),
    ) -> Result<(), DeviceError> {
        emit(Event::Status {
            text: i18n::t("indicator_connecting_device"),
            indicator: Indicator::Running,
        });
        if let Err(e) = write_nfc_config(paths, &self.device, self.speed) {
            emit(Event::DeviceState(DeviceState::Failed));
            emit(Event::Status {
                text: i18n::t("indicator_error"),
                indicator: Indicator::Error,
            });
            return Err(e);
        }
        emit(Event::DeviceState(DeviceState::Connecting));
        emit(Event::Log(format!(
            "\n\n### {} ###\n",
            i18n::t("log_msg_start_connect_device")
        )));
        runner.start("nfc-list", &[], gs).map_err(|e| {
            emit(Event::DeviceState(DeviceState::Failed));
            emit(Event::Status {
                text: i18n::t("indicator_error"),
                indicator: Indicator::Error,
            });
            DeviceError::Tool(e)
        })
    }

    /// 排空已到达的输出块。先推原始输出块，命中判定标记后再追加结论日志
    /// （对标原版 `printLog(data)` 之后才调 `processHandler`）。
    ///
    /// 判定分两条独立通道，对标原版 `command.js:793-802`：
    /// - stdout 里的 `NFC device: … opened` → 连上了（`processHandler`）
    /// - stderr 里的 `Unable to open NFC device` → 打不开（`stderrHandler`）
    ///
    /// 原版这两条**互不覆盖**：stderr 那条在进程退出时才跑，且会把先前的
    /// true 纠正成 false。我们早先把两个流混进一个缓冲区、用 `judge_connect`
    /// 一次判定，导致「先 opened 后 unable」永远停在 true——UI 显示已连接，
    /// 而卡实际读不出来，且无任何错误提示。pn532 打开成功但握手失败即此情形。
    pub fn pump(&mut self, runner: &mut dyn ToolRunner, emit: &mut dyn FnMut(Event)) {
        runner.pump(&mut |c: &Chunk| {
            emit(Event::Log(c.text.clone()));
            let prev_len = self.output.len();
            self.output.push_str(&c.text);
            // 两个标记各自独立判定、与到达顺序无关：任一命中即可定论，
            // **后到的那个仍会覆盖**——这正是原版两个回调的语义。
            // 用累计输出 + 新增长度，避免跨块标记被漏判。
            if let Some(v) = judge_connect_new(&self.output, prev_len) {
                if self.connected != Some(v) {
                    emit(Event::Log(format!(
                        "\n*** {} ***\n",
                        i18n::t(if v {
                            "log_msg_discover_device"
                        } else {
                            "log_msg_not_found_device"
                        })
                    )));
                }
                self.connected = Some(v);
            }
        });
    }

    /// 进程退出后收尾。返回判定结果，`None` 表示尚未退出。
    ///
    /// 顺序对标原版 `setNFCConfig` 的 close 回调：先 `update-device-status`，
    /// 再走 `printExitLog`（即 `TaskDone`）。
    pub fn finish(
        &mut self,
        runner: &mut dyn ToolRunner,
        emit: &mut dyn FnMut(Event),
    ) -> Option<bool> {
        let exit = runner.exit()?;
        // 超时收尾：把 kill 造成的信号退出伪装成「正常退出的连接失败」——
        // `TaskDone{killed}` 分支会弹「任务被终止」并把状态条定音为「空闲」，
        // 而超时不是用户终止的，应与普通连接失败同貌（Failed + 出错）。
        let timed_out = self.timed_out;
        let connected = self.connected.unwrap_or(false) && !timed_out;
        emit(Event::DeviceState(if connected {
            DeviceState::Connected
        } else {
            DeviceState::Failed
        }));
        emit(Event::TaskDone {
            code: if timed_out { Some(0) } else { exit.code },
            killed: exit.is_signal() && !timed_out,
        });
        // 自然退出才复位状态条，对齐普通任务的 printExitLog。`begin` 已发
        // `indicator_connecting_device`，不复位则状态条永久挂「正在连接设备」。
        // 被 kill（cancel）时 TaskDone 的 killed 分支已 exit_log 定音为「空闲」，
        // 此处再发会把它盖成「出错」而自相矛盾，故 `exit.is_signal()` 时跳过；
        // 超时虽是 kill，但已按普通失败语义落账，状态条照常落「出错」。
        if !exit.is_signal() || timed_out {
            emit(Event::Status {
                text: i18n::t(if connected {
                    "indicator_free"
                } else {
                    "indicator_error"
                }),
                indicator: if connected {
                    Indicator::Free
                } else {
                    Indicator::Error
                },
            });
        }
        Some(connected)
    }
}

/// 断开设备：对标原版 `conn-usb-devices` 的 `device === " "` 分支
/// （清 `currentDevice` + 回推 `device` 状态）。
///
/// 走 `state.apply` 而非只改字段：`AppState::apply(Event::DeviceState)` 才会
/// 同步 `is_device_connected` 与 `device_state`。早期版本只把 `current_device`
/// 置 None 就返回，导致 `is_device_connected` 仍为 true —— UI 上表现为拔线后
/// 状态条还挂着"已连接"，且 `gate()` 继续放行需要连接的 action。
pub fn disconnect(state: &mut AppState, emit: &mut dyn FnMut(Event)) {
    state.current_device = None;
    let e = Event::DeviceState(DeviceState::None);
    state.apply(e.clone());
    emit(e);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::MockToolRunner;
    use std::fs;
    use std::path::PathBuf;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/");

    /// 临时目录序号，避免同一进程内并行测试撞名。
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// 可移植地构造「父目录不可创建」的 Paths：在临时目录里放一个普通文件，
    /// 把 base 挂到该文件之下，`create_dir_all` 在 Linux/Windows 都必然失败。
    /// （不要用 `/proc`：Windows 会把它解析成当前盘的 `C:\proc` 而成功创建。）
    fn blocked_paths() -> (Paths, TempDir) {
        let (_, guard) = tmp_guarded();
        let blocker = guard.0.join("blocker-file");
        fs::write(&blocker, b"").unwrap();
        (Paths::new(blocker), guard)
    }

    fn read_fixture(name: &str) -> String {
        fs::read_to_string(format!("{FIXTURES}{name}")).unwrap()
    }

    /// 建临时目录并返回配套守卫：守卫只删自己那一个目录，
    /// 避免 libtest 多线程下互相删目录。
    fn tmp_guarded() -> (Paths, TempDir) {
        let p = std::env::temp_dir().join(format!(
            "nfc-s3-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        (Paths::new(p.clone()), TempDir(p))
    }

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tmp_paths(tag: &str) -> Paths {
        let dir = std::env::temp_dir().join(format!(
            "nfc-core-s3-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        DIRS.with(|d| d.borrow_mut().push(dir.clone()));
        Paths::new(dir)
    }

    /// 收集本测试创建的临时目录，末尾统一清理（测试并行，不可用同一目录名）。
    fn drop_dirs(dirs: &[std::path::PathBuf]) {
        for d in dirs {
            let _ = fs::remove_dir_all(d);
        }
    }

    thread_local! {
        static DIRS: std::cell::RefCell<Vec<std::path::PathBuf>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn kind(e: &Event) -> &'static str {
        match e {
            Event::Log(_) => "Log",
            Event::Status { .. } => "Status",
            Event::DeviceList(_) => "DeviceList",
            Event::DeviceState(DeviceState::None) => "DeviceState:None",
            Event::DeviceState(DeviceState::Connecting) => "DeviceState:Connecting",
            Event::DeviceState(DeviceState::Connected) => "DeviceState:Connected",
            Event::DeviceState(DeviceState::Failed) => "DeviceState:Failed",
            Event::Progress(_) => "Progress",
            Event::EventItem { .. } => "EventItem",
            Event::Guidance { .. } => "Guidance",
            Event::DumpSaved(_) => "DumpSaved",
            Event::BinaryData { .. } => "BinaryData",
            Event::HardNestedConfig(_) => "HardNestedConfig",
            Event::DictTestConfig(_) => "DictTestConfig",
            Event::DictHistory(_) => "DictHistory",
            Event::DictFileName(_) => "DictFileName",
            Event::SavedBinary { .. } => "SavedBinary",
            Event::TaskDone { .. } => "TaskDone",
            Event::CardContextInvalidated => "CardContextInvalidated",
        }
    }

    fn gs() -> GateState {
        GateState {
            has_current_device: true,
            is_device_connected: false,
            is_running_task: false,
            deep_scan: false,
        }
    }

    // ---------- is_device_list_equal ----------

    #[test]
    fn is_list_equal_matrix() {
        let a = vec!["a".to_string(), "b".to_string()];
        assert!(is_device_list_equal(
            &a,
            &["a".to_string(), "b".to_string()]
        ));
        assert!(is_device_list_equal(&[], &[]));
        assert!(!is_device_list_equal(&a, &["b".into(), "a".into()]));
        assert!(!is_device_list_equal(&a, &["a".into()]));
        assert!(!is_device_list_equal(&[], &["a".into()]));
        assert!(!is_device_list_equal(&a, &[]));
    }

    // ---------- PortScanner ----------

    #[test]
    fn port_scanner_drops_duplicate_lists() {
        let mut s = PortScanner::new(Box::new(MockSerial::from(["a", "b"])));
        assert!(s.scan_if_changed().unwrap().is_some());
        assert!(s.scan_if_changed().unwrap().is_none());
        assert_eq!(s.ports(), &["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn port_scanner_reports_hotplug_both_ways() {
        let mut s = PortScanner::new(Box::new(MockSerial::from(["a"])));
        assert!(s.scan_if_changed().unwrap().is_some());
        // 拔线 → 空列表也算变化
        s.serial = Box::new(MockSerial::from([] as [&str; 0]));
        assert!(s.scan_if_changed().unwrap().unwrap().is_empty());
        // 热插入两个 → 顺序变化也算变化
        let mut s = PortScanner::new(Box::new(MockSerial::from(["b", "a"])));
        assert_eq!(
            s.scan_if_changed().unwrap().unwrap(),
            vec!["b".to_string(), "a".to_string()]
        );
    }

    #[test]
    fn port_scanner_propagates_enumeration_error() {
        struct Boom;
        impl SerialTrait for Boom {
            fn available_ports(&self) -> Result<Vec<String>, DeviceError> {
                Err(DeviceError::Enumerate("no permission".into()))
            }
        }
        let mut s = PortScanner::new(Box::new(Boom));
        assert_eq!(
            s.scan_if_changed(),
            Err(DeviceError::Enumerate("no permission".into()))
        );
        assert!(s.ports().is_empty());
    }

    // ---------- judge_connect ----------

    /// libnfc 的 `ERR()`（nfc-list.c:155）走 **stderr**，而
    /// `NFC device: … opened` 走 **stdout**。原版 `command.js:794-802` 因此把它们
    /// 分给两个回调：`processHandler` 读 stdout（连上 → true），
    /// `stderrHandler` 读 stderr（打不开 → false）——后者在**进程退出时**才跑。
    ///
    /// 我们把两个流混进一个缓冲区、用 `judge_connect` 判，且判到一次就
    /// `connected.is_none()` 短路不再改。若 stderr 在 opened 之后才到unable，
    /// 最终状态会永远停在 true。
    ///
    /// 这不是臆想的场景：pn532 打开成功但握手失败时，libnfc 会先 ERR 出一条
    /// `Unable to open NFC device` 再非零退出。此时 UI 显示「已连接」，
    /// 用户点读卡却什么都读不出来，且没有任何错误提示。
    #[test]
    fn opened_then_unable_must_not_stay_reported_as_connected() {
        let paths = tmp_paths("mix");
        let mut runner = MockToolRunner::new(vec![]).with_scripts(vec![vec![
            Chunk::stdout("NFC device: NFC_Device opened\n"),
            // 握手失败：libnfc ERR() 写 stderr
            Chunk::stderr_chunk("Unable to open NFC device\n"),
        ]]);
        let mut flow = ConnectFlow::new("/dev/ttyACM0");
        let mut events = Vec::new();
        flow.begin(&paths, &mut runner, &gs(), &mut |e| events.push(e))
            .unwrap();
        for _ in 0..8 {
            flow.pump(&mut runner, &mut |e| events.push(e));
        }
        assert_eq!(
            flow.finish(&mut runner, &mut |e| events.push(e)),
            Some(false),
            "最终必须报未连接：原版 close 回调会把 isDeviceConnected 纠正成 false"
        );
        drop_dirs(&DIRS.with(|d| d.borrow().clone()));
    }

    #[test]
    fn judge_connect_opened_fixture_is_true() {
        assert_eq!(
            judge_connect(&read_fixture("nfc-list-opened.txt")),
            Some(true)
        );
    }

    #[test]
    fn judge_connect_unable_fixture_is_false() {
        assert_eq!(
            judge_connect(&read_fixture("nfc-list-unable.txt")),
            Some(false)
        );
    }

    #[test]
    fn judge_connect_quiet_output_is_unknown() {
        // 只含噪声、不含任一标记 → 判不出（等更多输出）
        assert_eq!(judge_connect(""), None);
        assert_eq!(
            judge_connect("0 ISO14443A passive target(s) found.\n"),
            None
        );
        // 半截标记不算命中：真实 `ERR("Unable to open NFC device: %s", …)`
        // （nfc-list.c:155）带设备串，但仅凭前缀也不足以定论——此处锁死
        // 「标记必须完整出现」，防止将来把 `Unable` 单独当判定依据。
        assert_eq!(judge_connect("Unable to open NFC"), None);
        assert_eq!(judge_connect("NFC device: NFC_Device open"), None);
    }

    #[test]
    fn judge_connect_survives_marker_split_across_chunks() {
        // 原版按 data 块判定，标记被拆两块会漏判；累计判定可命中
        assert_eq!(judge_connect("NFC device: NFC_"), None);
        assert_eq!(judge_connect("NFC device: NFC_Device opened"), Some(true));
    }

    #[test]
    fn judge_connect_both_markers_prefers_opened() {
        assert_eq!(
            judge_connect(&format!("{MARKER_UNABLE}\n{MARKER_OPENED}")),
            Some(true)
        );
    }

    #[test]
    fn judge_connect_new_only_accepts_newly_completed_markers() {
        let full = format!("{MARKER_OPENED}\n");
        let prev_len = full.len();
        // 旧标记已经完成，不能再次定论。
        assert_eq!(judge_connect_new(&full, prev_len), None);
        // 标记跨块完成：前一段是 partial，后一段补齐。
        let partial = "NFC device: NFC_";
        assert_eq!(judge_connect_new(partial, 0), None);
        let text = format!("{partial}Device opened");
        assert_eq!(judge_connect_new(&text, partial.len()), Some(true));
    }

    #[test]
    fn judge_connect_new_later_marker_overrides_earlier_verdict() {
        let opened = format!("{MARKER_OPENED}\n");
        let text = format!("{opened}{MARKER_UNABLE}\n");
        assert_eq!(judge_connect_new(&text, opened.len()), Some(false));
        let text2 = format!("{text}{MARKER_OPENED}\n");
        assert_eq!(judge_connect_new(&text2, text.len()), Some(true));
    }

    // ---------- write_nfc_config ----------

    #[test]
    fn write_nfc_config_writes_expected_content() {
        let paths = tmp_paths("write");
        write_nfc_config(&paths, "/dev/ttyACM0", DEVICE_SPEED).unwrap();
        assert!(paths.nfc_config().is_file());
        assert_eq!(
            fs::read_to_string(paths.nfc_config()).unwrap(),
            "device.name = \"NFC_Device\"\ndevice.connstring = \"pn532_uart:/dev/ttyACM0:115200\""
        );
        let dirs: Vec<_> = DIRS.with(|d| d.borrow().clone());
        drop_dirs(&dirs);
    }

    #[test]
    fn write_nfc_config_respects_custom_speed() {
        let paths = tmp_paths("write-speed");
        write_nfc_config(&paths, "/dev/ttyACM0", 921_600).unwrap();
        assert_eq!(
            fs::read_to_string(paths.nfc_config()).unwrap(),
            Paths::libnfc_conf("/dev/ttyACM0", 921_600)
        );
        let dirs: Vec<_> = DIRS.with(|d| d.borrow().clone());
        drop_dirs(&dirs);
    }

    #[test]
    fn write_nfc_config_rejects_unrepresentable_device_names() {
        let paths = tmp_paths("bad-name");
        let err = write_nfc_config(&paths, "/dev/tty\"ACM0", DEVICE_SPEED).unwrap_err();
        assert!(matches!(err, DeviceError::WriteConfig(_)));
        assert!(err.to_string().contains("libnfc.conf"));
        assert!(
            !paths.nfc_config().exists(),
            "非法设备名不能写出半份 libnfc.conf"
        );
        drop_dirs(&DIRS.with(|d| d.borrow().clone()));
    }

    #[test]
    fn write_nfc_config_reports_error_when_parent_missing() {
        let (paths, _guard) = blocked_paths();
        let err = write_nfc_config(&paths, "/dev/ttyACM0", DEVICE_SPEED).unwrap_err();
        assert!(matches!(err, DeviceError::WriteConfig(_)));
        assert!(err.to_string().contains("libnfc.conf"));
    }

    // ---------- ConnectFlow ----------

    #[test]
    fn begin_writes_conf_and_starts_nfc_list() {
        let paths = tmp_paths("begin");
        let mut runner = MockToolRunner::new(vec![]);
        let mut flow = ConnectFlow::new("/dev/ttyACM0");
        let mut events = Vec::new();
        let r = flow.begin(&paths, &mut runner, &gs(), &mut |e| events.push(e));
        assert!(r.is_ok());
        assert_eq!(
            fs::read_to_string(paths.nfc_config()).unwrap(),
            Paths::libnfc_conf("/dev/ttyACM0", DEVICE_SPEED)
        );
        let st = runner.started.first().expect("已 start nfc-list");
        assert_eq!(st.0, "nfc-list");
        assert!(st.1.is_empty());
        let kinds: Vec<_> = events.iter().map(kind).collect();
        // 顺序锁定，对标原版 conn-usb-devices：状态条 → 连接中 → 日志横幅
        assert_eq!(kinds, vec!["Status", "DeviceState:Connecting", "Log"]);
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Log(t) if t.contains("开始连接设备"))));
        assert!(events
            .iter()
            .all(|e| !matches!(e, Event::DeviceState(DeviceState::Failed))));
        let dirs: Vec<_> = DIRS.with(|d| d.borrow().clone());
        drop_dirs(&dirs);
    }

    #[test]
    fn begin_write_failure_marks_failed_and_does_not_start() {
        let mut runner = MockToolRunner::new(vec![]);
        let mut flow = ConnectFlow::new("/dev/ttyACM0");
        let mut events = Vec::new();
        let (blocked, _guard) = blocked_paths();
        let r = flow.begin(&blocked, &mut runner, &gs(), &mut |e| events.push(e));
        assert!(matches!(r, Err(DeviceError::WriteConfig(_))));
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::DeviceState(DeviceState::Failed))));
        // 状态条必须落「出错」，不能挂在「正在连接设备」
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Status { indicator, .. } if matches!(indicator, Indicator::Error)
        )));
        assert!(runner.started.is_empty());
    }

    #[test]
    fn begin_spawn_rejection_marks_failed_and_status_error() {
        let (paths, _guard) = tmp_guarded();
        let mut runner = MockToolRunner::new(vec![]);
        let mut flow = ConnectFlow::new("/dev/ttyACM0");
        let mut events = Vec::new();
        // 门禁拒 nfc-list（current_device 为空）→ begin 走 spawn 失败分支
        let gs = GateState {
            has_current_device: false,
            is_device_connected: false,
            is_running_task: false,
            deep_scan: false,
        };
        let r = flow.begin(&paths, &mut runner, &gs, &mut |e| events.push(e));
        assert!(matches!(r, Err(DeviceError::Tool(ToolError::NotConnected))));
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::DeviceState(DeviceState::Failed))));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Status { indicator, .. } if matches!(indicator, Indicator::Error)
        )));
        assert!(runner.started.is_empty());
    }

    #[test]
    fn finish_emits_device_state_before_task_done() {
        let (paths, _guard) = tmp_guarded();
        let mut runner =
            MockToolRunner::new(vec![Chunk::stdout(read_fixture("nfc-list-opened.txt"))]);
        let mut flow = ConnectFlow::new("/dev/ttyACM0");
        let mut events = Vec::new();
        // 必须先 begin：pump 只在 runner 已 start 后才有输出可读
        // （MockToolRunner 在 job 为 None 时直接返回）。
        flow.begin(
            &paths,
            &mut runner,
            &GateState {
                has_current_device: true,
                is_device_connected: false,
                is_running_task: false,
                deep_scan: false,
            },
            &mut |e| events.push(e),
        )
        .unwrap();
        flow.pump(&mut runner, &mut |e| events.push(e));
        flow.finish(&mut runner, &mut |e| events.push(e));
        let dev = events
            .iter()
            .position(|e| matches!(e, Event::DeviceState(DeviceState::Connected)))
            .unwrap_or_else(|| panic!("未见 Connected 事件，实际: {events:?}"));
        let done = events
            .iter()
            .position(|e| matches!(e, Event::TaskDone { .. }))
            .unwrap_or_else(|| panic!("未见 TaskDone 事件，实际: {events:?}"));
        assert!(dev < done, "update-device-status 应早于 printExitLog");
        // 连接成功收尾：状态条必须落「空闲」，不能挂在「正在连接设备」
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Status { indicator, .. } if matches!(indicator, Indicator::Free)
        )));
    }

    #[test]
    fn finish_failure_sets_status_error() {
        let (paths, _guard) = tmp_guarded();
        let mut runner = MockToolRunner::new(vec![Chunk::stderr_chunk(read_fixture(
            "nfc-list-unable.txt",
        ))]);
        let mut flow = ConnectFlow::new("/dev/ttyACM0");
        let mut events = Vec::new();
        flow.begin(&paths, &mut runner, &gs(), &mut |e| events.push(e))
            .unwrap();
        flow.pump(&mut runner, &mut |e| events.push(e));
        let done = flow.finish(&mut runner, &mut |e| events.push(e));
        assert_eq!(done, Some(false), "unable 标记应判为未连接");
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::DeviceState(DeviceState::Failed))));
        // 连接失败收尾：状态条必须落「出错」，不能挂在「正在连接设备」
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Status { indicator, .. } if matches!(indicator, Indicator::Error)
        )));
    }

    #[test]
    fn disconnect_clears_device_and_state() {
        let mut s = AppState::new();
        s.current_device = Some("/dev/ttyACM0".into());
        s.apply(Event::DeviceState(DeviceState::Connected));
        let mut events = Vec::new();
        disconnect(&mut s, &mut |e| events.push(e));
        assert!(s.current_device.is_none());
        assert!(!s.is_device_connected);
        assert!(matches!(s.device_state, DeviceState::None));
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], Event::DeviceState(DeviceState::None)));
    }

    #[test]
    fn sentinels_match_original() {
        assert_eq!(DEVICE_NONE, " ");
        assert_eq!(DEVICE_PREFIX, "/dev/tty.");
        assert!(MARKER_OPENED.starts_with("NFC device: NFC_"));
        assert_eq!(MARKER_UNABLE, "Unable to open NFC device");
    }
}
