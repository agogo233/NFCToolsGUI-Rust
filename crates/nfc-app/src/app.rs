//! 主窗口：自绘标题栏 + 引导条 + 三栏工作台（docs/06 界面改版）。
//!
//! 布局：`title_bar`（logo + 应用名 + 设备下拉/状态胶囊 + 右侧控制） →
//! `missing_tools_bar` → `guidance_bar` → 左 [`crate::ui::ops_panel`]
//! （操作按钮组）+ 中 [`crate::ui::workbench`]（卡片档案 / 扇区编辑器）
//! + 右 [`crate::ui::rail`]（设备 / 任务 / 事件 / 控制台）。
//!
//! 窗口可用宽不足 1280px 时三栏退化为纵向堆叠。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{Align, Frame, Layout, RichText, ScrollArea, Sense, Ui};

use nfc_core::engine::{Action, Engine};
use nfc_core::i18n::t;
use nfc_core::serial::{DEVICE_NONE, DEVICE_PREFIX};
use nfc_core::state::{AppState, DeviceState, Event, EventKind, Indicator};
use nfc_core::theme::Theme;

use crate::dialogs_host::{self, DialogHost};
use crate::dialogs_ui;
use crate::panels;
use crate::theme_ui;

/// 原版日志首行（`index.html:141`）。
pub const LOG_GREETING: &str = "Hello cardman!";
/// 事件条最多保留的行数（`index.js:117` `EVENT_MAX`）。
const EVENT_MAX: usize = 30;
/// 热插拔轮询间隔（docs/03 S8）。
pub const HOTPLUG_INTERVAL: Duration = Duration::from_millis(500);
/// 计时器步进间隔（`index.js:40` `setInterval(..., 1000)`）。
pub const TICK: Duration = Duration::from_secs(1);

/// 主题模式三态（对标 Electron `nativeTheme.themeSource`）。
///
/// 原版是 `main.js:31-39` 的 `dark` / `light` / `system` 三个 ipc handler，
/// `system` 交给系统。此处三态都自己解析：`System` 每帧问 egui
/// （`Context::system_theme()`），故系统切换主题时能自动跟随。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeMode {
    Dark,
    Light,
    /// 跟随系统（`nativeTheme.themeSource = 'system'`）。
    #[default]
    System,
}

impl ThemeMode {
    /// 解析成实际调色板。`system_dark` 来自 `Context::system_theme()`。
    pub fn resolve(self, system_dark: bool) -> Theme {
        match self {
            ThemeMode::Dark => nfc_core::theme::dark(),
            ThemeMode::Light => nfc_core::theme::light(),
            ThemeMode::System => {
                if system_dark {
                    nfc_core::theme::dark()
                } else {
                    nfc_core::theme::light()
                }
            }
        }
    }

    /// 同步给 egui，让其原生部件（`ComboBox` 下拉、tooltip）跟着换底色。
    pub fn egui_preference(self) -> egui::ThemePreference {
        match self {
            ThemeMode::Dark => egui::ThemePreference::Dark,
            ThemeMode::Light => egui::ThemePreference::Light,
            ThemeMode::System => egui::ThemePreference::System,
        }
    }
}

/// 引导条按钮：`(action 名, 按钮文案, 动作参数)`。
///
/// 第三元素为动作入参：`DumpSaved` 引导「写这张卡」直接带 dumpId
/// （对标 `command.js:127-130` 的带参跳确认框）；其余引导不传参（`None`，
/// 等同旧行为——弹文件框选择）。
pub type GuidanceButton = (&'static str, String, Option<String>);

/// 应用的全部 UI 状态。
pub struct NfcApp {
    pub state: AppState,
    /// 引导条（`(文案, 按钮列表)`），`None` 为隐藏。
    pub guidance: Option<(String, Vec<GuidanceButton>)>,
    /// S15：冷启动引导已展示过（一次性，避免每帧刷屏 / 连接后反复弹）。
    pub cold_guided: bool,
    /// 锁滚动（`index.js:3` `isLockScroll`）。
    pub lock_scroll: bool,
    /// 任务计时器已启动（`index.js:4` `isTimerRunning`）。
    pub timer_running: bool,
    /// 计时秒数（`index.js:6`）。
    pub timer_second: u32,
    /// 上次计时步进时刻。
    last_tick: Instant,
    /// 上次热插拔轮询时刻。
    last_hotplug: Instant,

    /// 待派发给 core 的动作队列。
    pub pending: Vec<Action>,
    /// 窗口关闭请求。
    pub close_requested: bool,
    /// 用户已在二次确认里放行关闭（或确认时无任务在跑）。
    ///
    /// 置真后**不再拦截**系统关窗请求，直接让 eframe 关掉窗口。
    /// 必要性：`ViewportCommand::Close` 在 egui-winit 里只是往当前视口
    /// push 一个 `ViewportEvent::Close`，于是下一帧 `close_requested()` 又为真；
    /// 若每帧都先 `CancelClose` 再 `Close`，两者互相抵消、窗口永远关不掉。
    pub closing_confirmed: bool,
    /// 主题模式三态（S9 settings 面板切换）。
    pub theme_mode: ThemeMode,
    /// 当前调色板。由 `theme_mode` + 系统主题解析而来，故每帧可能变。
    pub theme: Theme,
    /// S9 面板的表单状态。
    pub forms: panels::Forms,
    /// 动作编排器（S11）。`pending` 由它消费，不再每帧丢弃。
    pub engine: Engine,
    /// 路径表，供 `Engine` 构造工具参数。
    pub paths: nfc_core::paths::Paths,
    /// 对话框提供者（S11-2）。
    ///
    /// 生产路径上它不再是「假」实现：app 的应用内确认窗点确定后，把 `true`
    /// 预置进 `confirm_results`，engine 侧的 `prepare_*` 便取到现成答案，
    /// 全程不弹系统框。文件框由 [`Self::dialogs`] 单独负责。
    pub dialogs: nfc_core::dialogs::ScriptedDialog,
    /// 需用户确认的动作，与「已获批准」成对存放。
    ///
    /// 与 [`Self::pending`] 分开是因为批准必须**跟着动作走**：见
    /// [`Self::consume_pending`] 里关于热插拔抢批的说明。
    pub pending_with_approval: VecDeque<(Action, bool)>,
    /// 系统文件对话框的线程宿主。
    pub dialogs_host: DialogHost,
    /// 待用户确认的危险操作模态窗。
    pub confirm: Option<dialogs_ui::ConfirmModal>,
    /// `save-log` 待写出的日志快照。系统弹窗是异步的，得先把内容存住。
    pub log_pending: Option<String>,
    /// 文件框 / 工具目录的启动期探测结论。
    ///
    /// **刻意偏离原版**：`framework/bin` 是 gitignore 的（不在仓库里），
    /// 原版缺失时要等用户点下按钮才在 `spawn` 处抛 IO 错误——用户看到的是
    /// 一条看不懂的英文报错。此处在启动时就给出明确引导。
    pub tool_dir_ok: bool,
    /// 工具目录（exe 相对定位，见 `main.rs`）。
    pub bin_dir: PathBuf,
    /// 缺的具体工具名（`KNOWN_TOOLS` 的子集）。
    pub missing_tools: Vec<&'static str>,
    /// 内置字典 `dict.dic` 是否缺失。dict-test 的硬依赖：原版字典是打包
    /// 资源必然存在，本仓它是运行时资源、不内嵌，手工部署遗漏时字典测试
    /// 会以 C 工具报错失败——启动时就并入引导条提示（Windows/开发态仓库
    /// 根必有，通常不触发）。
    pub dict_missing: bool,
    /// 是否已经就「无桌面门户」提示过用户，避免每帧刷屏。
    pub warned_no_portal: bool,
    /// 本机系统文件对话框是否可用（启动时探测一次，见 `dialogs_host`）。
    ///
    /// 存成字段而非每次现算，一是探测有 `stat` 开销，二是 `--selftest` 需要
    /// 能在无头 CI 里把它置真来跑完整的文件流程。
    pub file_dialogs_ok: bool,
    /// 自绘标题栏左上角的 logo 纹理。生产路径由 `main.rs` 注入，
    /// 测试 / 无头环境为 `None`（只少个标识，不影响任何功能）。
    pub logo: Option<egui::TextureHandle>,
    /// 界面改版：解卡落盘后的卡片快照（中栏卡片档案条数据源）。
    pub card_snapshot: Option<crate::ui::workbench::CardSnapshot>,
    /// 落盘 / 各入口载入转储后置位，由中栏扇区编辑器渲染帧消费：
    /// 把编辑器卡片滚动对齐到视口（stack 档必需；宽档为 no-op）。
    pub scroll_to_editor: bool,
    /// dirty 确认通过后待执行的编辑器载入参数（`open-dump-editor` 的
    /// 原始载荷）：确认框是异步的，载荷先挂起、批准后再执行载入。
    pub pending_editor_load: Option<String>,
    /// 编辑器「写入此转储」刚生成的快照副本（`<原 stem>_edit_<时间戳>.mfd`）。
    ///
    /// 取消确认窗时**删除**该副本（不留垃圾进历史面板）；批准写卡时
    /// 保留（用户可从历史面板复查 / 删除）。只指向本应用生成的副本，
    /// 用户自己放进 `dumpfiles/` 的转储永不清理。
    pub editor_snapshot_path: Option<std::path::PathBuf>,
    /// 本次会话写卡已成功（左栏「写卡」组状态点=完成）。取消任务/失败不置位；
    /// 重新读卡（新卡快照）时重置——写的是新卡，旧完成态不再成立。
    pub write_done: bool,
    /// P2-10：mfcuk 全加密爆破的进度 `(当前扇区, 总扇区)`。由每帧
    /// `sync_task_flags` 从 engine 同步；`None` = 无任务或尚无游标输出。
    pub mfcuk_progress: Option<(u32, u32)>,
    /// 右下角拖拽抓角的进行时状态：`(拖拽起点指针位置, 起始窗口尺寸)`。
    /// 自绘标题栏下部分平台原生边缘热区难命中，抓角是常驻可见的缩放兜底。
    pub resize_drag: Option<(egui::Pos2, egui::Vec2)>,
}

impl NfcApp {
    pub fn new(mut state: AppState) -> Self {
        let now = Instant::now();
        // 原版 main.js 启动时 `nativeTheme.themeSource` 未经设置，
        // Electron 默认 'system'，故这里也默认 System。
        let theme_mode = ThemeMode::default();
        // 内置字典兜底：原版模块级 `dictPath` 指向打包资源，此处置解析值
        // （打包=exe 旁，开发=仓库根），让「字典测试」开箱可用；用户选过
        // 字典后由 `apply_dict_choice` 覆盖。
        state.dict_path = nfc_core::paths::dict_file();
        Self {
            state,
            guidance: None,
            cold_guided: false,
            lock_scroll: false,
            timer_running: false,
            timer_second: 0,
            last_tick: now,
            last_hotplug: now,
            pending: Vec::new(),
            close_requested: false,
            closing_confirmed: false,
            theme_mode,
            // 首帧拿不到系统主题（`system_theme()` 在 winit 事件到达前为 None），
            // 此时按深色起步；下一帧 `sync_theme` 会纠正。
            theme: theme_mode.resolve(true),
            forms: panels::Forms::default(),
            engine: Engine::new(Box::new(nfc_core::runner::MockToolRunner::new(Vec::new()))),
            paths: nfc_core::paths::Paths::from_app_data(),
            dialogs: nfc_core::dialogs::ScriptedDialog::new(),
            pending_with_approval: VecDeque::new(),
            dialogs_host: DialogHost::spawn(),
            confirm: None,
            log_pending: None,
            tool_dir_ok: true,
            bin_dir: std::path::PathBuf::new(),
            missing_tools: Vec::new(),
            dict_missing: false,
            warned_no_portal: false,
            file_dialogs_ok: dialogs_host::file_dialogs_supported(),
            logo: None,
            card_snapshot: None,
            scroll_to_editor: false,
            pending_editor_load: None,
            editor_snapshot_path: None,
            write_done: false,
            mfcuk_progress: None,
            resize_drag: None,
        }
        .with_no_portal_warning()
    }

    /// 设置自绘标题栏左上角的 logo（`main.rs` 注入；`--selftest` 不设）。
    pub fn with_logo(mut self, logo: Option<egui::TextureHandle>) -> Self {
        self.logo = logo;
        self
    }

    /// Linux 上没有桌面门户时，启动即给一条明确提示。
    ///
    /// rfd 的阻塞 API 不区分「用户取消」与「后端不可用」（`dialogs_host` 的
    /// 已知限制），所以在无头 / SSH 环境下点「写卡」会表现为毫无反应。
    /// 启动时提前讲清楚，好过让人反复点。
    fn with_no_portal_warning(mut self) -> Self {
        if !self.file_dialogs_ok {
            self.warned_no_portal = true;
            self.push_event(
                EventKind::Error,
                "未检测到桌面门户服务（DBus 会话总线不可用），系统文件对话框不可用。\n\
                 写卡 / 存日志 / 选字典等需要选文件的操作将无法完成。",
            );
            self.state.apply(Event::Log(
                "\n[警告] 未检测到 XDG 桌面门户，系统文件对话框不可用。\n".into(),
            ));
        }
        self
    }

    /// 换成真工具，并做 `framework/bin` 启动自检。S11 第二步由 `main.rs` 调用。
    ///
    /// `bin_dir` 必须由调用方按 **exe 相对**规则算好（见 `main.rs`）——
    /// 不能拿 `paths.base()`（用户数据目录）去向上找，那会一路找到 `$HOME`。
    pub fn with_real_engine(mut self, engine: Engine, bin_dir: std::path::PathBuf) -> Self {
        self.engine = engine;
        self.bin_dir = bin_dir;
        self.check_tool_dir();
        self
    }

    /// 探测 `framework/bin` 下缺哪些工具，缺失则给一条明确的启动引导。
    ///
    /// 原版无此步骤：缺失只在 `spawn` 时报 IO 错误。顺带探测内置字典
    /// （[`Self::check_dict`]），同为启动期硬依赖。
    pub fn check_tool_dir(&mut self) {
        let bin = self.bin_dir.clone();
        let missing = nfc_core::runner::missing_tools(&bin);
        self.tool_dir_ok = missing.is_empty();
        self.missing_tools = missing;
        if !self.tool_dir_ok {
            let list = self.missing_tools.join("、");
            self.state.apply(Event::Log(format!(
                "\n{}\n{}: {}\n{}\n",
                t("html_framework_bin_missing"),
                t("html_framework_bin_missing_short"),
                list,
                bin.display()
            )));
            self.push_event(EventKind::Error, &t("html_framework_bin_missing"));
        }
        self.check_dict();
    }

    /// 内置字典缺失检查：`dict_path` 指向的文件不存在时置位并提示。
    ///
    /// 用户改选字典成功后由 `apply_dict_choice`（DictFile 回传）清除。
    pub fn check_dict(&mut self) {
        self.dict_missing = !self.state.dict_path.is_file();
        if self.dict_missing {
            self.state
                .apply(Event::Log(format!("\n{}\n", t("html_dict_missing"))));
            self.push_event(EventKind::Error, &t("html_dict_missing"));
        }
    }

    /// 换成带脚本的 `MockToolRunner`，供 `--selftest` 驱动完整的
    /// 「派发 → 输出回流 → 退出收尾」链路。
    pub fn with_mock_backend(mut self, script: Vec<nfc_core::runner::Chunk>) -> Self {
        self.engine = Engine::new(Box::new(nfc_core::runner::MockToolRunner::new(script)));
        self
    }

    /// 跑一帧 `logic` 的动作消费部分（`--selftest` 用；真机走 eframe 钩子）。
    ///
    /// 每次 `dispatch` 前后都把「已确认」预置队列清空：若某次派发因为门禁被拒
    /// 而没走到 `confirm_danger`，那个 `true` 绝不能留给下一个动作——否则一次
    /// 误批会让后续的写卡 / 锁卡 / 删除**跳过**自己的确认框直接执行。
    ///
    /// 批准与动作**成对入队**（`pending_with_approval`），而不是靠队列位置
    /// 碰运气：热插拔每 500ms 会往 `pending` 里塞一个 `ScanUsb`（`tick`），
    /// 若批准单独存在、派发时按位置取，就可能先被 `ScanUsb` 消费掉，导致用户
    /// 在「锁死 UFUID」上点了确定却什么都没发生。
    pub fn consume_pending(&mut self) {
        // 先进先出：先处理成对入队的（动作, 已批准）。
        while let Some((action, approved)) = self.pending_with_approval.pop_front() {
            if approved {
                self.dialogs.confirm_results.push(true);
            }
            self.dispatch_one(action);
        }
        // 再处理裸动作（热插拔轮询、面板直发等）。
        for action in std::mem::take(&mut self.pending) {
            self.dispatch_one(action);
        }
    }

    /// 每帧从 engine 的最新状态同步派生 UI 标志（P1-5 / P2-10）。
    ///
    /// - `write_done`：日志出现「写卡成功」即置位。直接读**全量**日志尾巴，
    ///   因为 pump 产生的日志不经过 `dispatch_one`。
    /// - mfcuk 进度：engine 侧解析 `RECOVER: 0 1 2 ...` 的扇区游标（见
    ///   `Engine::mfcuk_progress`），这里取来供任务卡画进度条。
    fn sync_task_flags(&mut self) {
        if !self.write_done && self.state.log_buffer.contains(&t("log_msg_write_success")) {
            self.write_done = true;
        }
        self.mfcuk_progress = self.engine.mfcuk_progress();
    }

    /// P0（docs/02 §6）：读卡失败（`card_lost`）后清空卡片档案 / 引导条并出
    /// 一次事件（数据仍在历史 / `dumpfiles/` 中，可重新打开）。
    ///
    /// **只**按 `card_lost` 清，不按 `current_uid` 与档案的临时失配清：成功读到
    /// 另一张卡时 `on_dump_saved_ui` 会重建档案，此刻清档只会造成「档案短暂
    /// 空态 + 误导错误事件」；真正的危险场景（换卡未读卡）`current_uid` 陈旧、
    /// 失配也发现不了，由引擎 `start_next_stage` 硬闸兜底。
    fn sync_card_context(&mut self) {
        if !self.state.card_lost {
            return;
        }
        let had_context = self.card_snapshot.is_some() || self.guidance.is_some();
        self.card_snapshot = None;
        self.guidance = None;
        if had_context {
            self.push_event(EventKind::Error, &t("log_msg_read_failed_context_reset"));
        }
    }

    /// 派发单个动作：预置本次批准 → dispatch → 清空批准。
    fn dispatch_one(&mut self, action: Action) {
        // P3：删除可能命中编辑器当前文件，先记下名单，dispatch 后同步 origin。
        let deleted_names = match &action {
            Action::DeleteDumps(names) => Some(names.clone()),
            _ => None,
        };
        let r = self
            .engine
            .dispatch(action, &mut self.state, &self.paths, &mut self.dialogs);
        // 安全网：本次派发没消耗掉的批准一律丢弃。
        self.dialogs.confirm_results.clear();
        if let Err(e) = r {
            self.on_dispatch_error(&e);
        }
        if let Some(names) = deleted_names {
            self.detach_deleted_editor_origin(&names);
        }
        // 写卡组状态点 / mfcuk 进度：统一在 tick 的 sync_task_flags 里
        // 从 engine 最新状态派生（pump 产生的日志不经过本函数）。
        self.sync_task_flags();
    }

    /// P3（docs/02 §6）：编辑器的「当前文件」被历史面板删除时，解除 `origin` /
    /// `file_name` 关联（内容保留）——否则「保存」会按旧名把删掉的文件悄悄
    /// 重建。用户可另存新名。
    fn detach_deleted_editor_origin(&mut self, names: &[String]) {
        let Some(origin) = self.forms.editor.origin.clone() else {
            return;
        };
        let dir = self.paths.dumpfiles_dir();
        // 仅当文件**确实不在了**才解绑：删除没成功（文件仍在）时保持来源，
        // 否则「保存」会写到 dumpfiles/<默认名> 而非用户还看着的那份文件。
        if names.iter().any(|n| {
            let p = dir.join(n);
            origin == p && !p.exists()
        }) {
            self.forms.editor.origin = None;
            self.forms.editor.file_name = None;
            self.state.apply(Event::Log(format!(
                "\n{}\n",
                t("log_msg_editor_origin_detached")
            )));
            self.push_event(EventKind::Success, &t("log_msg_editor_origin_detached"));
        }
    }

    /// 把 engine 挂起的保存请求投递去弹框（每帧一次）。
    ///
    /// `engine.pending_save()` 一直非空直到 `resolve_save` 把它取走，故这里
    /// 还要看 `dialogs_host` 是否已在等——否则每帧都会重复投递、弹出几十个框。
    ///
    /// 无门户时 rfd 的保存框**永不返回**，请求照发会让 `pending_save` 一直
    /// 占着任务位（状态条卡「运行中」且无提示）。改为对齐 `on_file_reply` 的
    /// 取消续接直接收尾，并给出数据去向（偏离登记于 docs/02 §6.43）。
    fn pump_pending_save(&mut self) {
        if self.dialogs_host.is_pending() {
            return;
        }
        if !self.file_dialogs_ok && self.engine.pending_save().is_some() {
            self.warn_no_portal();
            let nonce = self.engine.hn_saving();
            self.engine.resolve_save(None, &mut self.state, &self.paths);
            if nonce {
                // collectOnly 取消＝保留 nonces.bin：补位置提示方便找回
                // （read-IC 取消＝默认名落盘，`dump_commit` 日志自带完整路径）。
                self.state.apply(Event::Log(format!(
                    "\n{} {}\n",
                    t("log_msg_nonce_kept_at"),
                    self.paths.nonces_file().display()
                )));
            } else if let Some(path) = self.engine.take_last_dump_saved() {
                self.on_dump_saved_ui(path);
            }
            return;
        }
        let Some(pending) = self.engine.pending_save() else {
            return;
        };
        let purpose = if self.engine.hn_saving() {
            dialogs_host::FilePurpose::NoncesSave
        } else {
            dialogs_host::FilePurpose::ReadIcSave
        };
        self.dialogs_host
            .request_save(purpose, pending.request.clone());
    }

    /// 一个系统文件框回来了。
    ///
    /// 具体续接逻辑按 `purpose` 分派。**取消（`path == None`）一律静默收场**——
    /// 原版用户关掉文件框也是静默返回（`command.js:134` 的
    /// `if (result["canceled"] === true) return`），不记错误。
    fn on_file_reply(&mut self, reply: dialogs_host::FileReply) {
        // S11-7：这两条要**连取消一起**送回 engine——取消的语义两边不同
        // （read-IC 收尾取消＝用默认名存；collectOnly 取消＝保留 nonces.bin），
        // 由 `Engine::resolve_save` 自己分派，故必须在下面那个 `let Some(path)`
        // 早退**之前**处理。
        match reply.purpose {
            dialogs_host::FilePurpose::ReadIcSave | dialogs_host::FilePurpose::NoncesSave => {
                self.engine
                    .resolve_save(reply.path, &mut self.state, &self.paths);
                // core 的 `DumpSaved` 只落历史列表（core 不该知道 UI 长什么样），
                // 引导条与自动打开编辑器必须在 app 侧这个真实续接点补上。
                // nonce 续接不落 dump，`take_last_dump_saved` 为空即跳过。
                if let Some(path) = self.engine.take_last_dump_saved() {
                    self.on_dump_saved_ui(path);
                }
                return;
            }
            _ => {}
        }
        let Some(path) = reply.path else {
            // 原版 `save-log` 取消时会留一条「未保存」（command.js:547）
            if reply.purpose == dialogs_host::FilePurpose::SaveLog {
                self.state
                    .apply(Event::Log(format!("\n{}\n", t("log_msg_not_saved"))));
            }
            return;
        };
        match reply.purpose {
            dialogs_host::FilePurpose::WriteDump => {
                // 写卡是覆盖性危险操作：统一挂 B6 随机码门槛。
                self.confirm = Some(
                    dialogs_ui::ConfirmModal::new(
                        dialogs_ui::ConfirmKind::WriteDump {
                            dump: path.to_string_lossy().into_owned(),
                        },
                        &dialogs_ui::danger_title(),
                        t("dialog_msg_confirm_write_dump"),
                    )
                    .with_code(dialogs_ui::random_code()),
                );
            }
            dialogs_host::FilePurpose::WriteUidDump => {
                // 原版 `command.js:210-214` 把 block0 hex **显示给用户看**
                // 再让用户确认。engine 侧的 `prepare_write_uid` 虽然也会重读
                // 并拼进 `confirm_danger` 的正文，但那次确认框不再呈现，
                // 所以必须在这里自己读一次、显示出来——否则用户是在不知道
                // 将写入哪个 0 块的情况下授权改写 UFUID。
                //
                // `dump` 必须存**完整路径**：它要作为载荷交给 engine，
                // `prepare_write_uid` 拿它去读文件。展示用的文件名另取。
                let full = path.to_string_lossy().into_owned();
                let name = path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match nfc_core::tasks::card_write::read_block0_hex(&path) {
                    Ok(hex) if nfc_core::tasks::card_write::block0_is_valid(&hex) => {
                        // 写 UFUID 覆盖 0 块：挂 B6 随机码门槛。
                        self.confirm = Some(
                            dialogs_ui::ConfirmModal::new(
                                dialogs_ui::ConfirmKind::WriteUid {
                                    dump: full.clone(),
                                    block0: hex.clone(),
                                },
                                &dialogs_ui::danger_title(),
                                nfc_core::tasks::card_write::write_uid_confirm(&hex).message,
                            )
                            .with_code(dialogs_ui::random_code()),
                        );
                    }
                    Ok(_) => self.push_event(
                        EventKind::Error,
                        &format!("{name}: {}", t("log_msg_dump_file_too_short")),
                    ),
                    Err(e) => self.push_event(
                        EventKind::Error,
                        &format!("{name}: {} ({e})", t("log_msg_read_dump_file_failed")),
                    ),
                }
            }
            // command.js:375-378：写回 dictPath 并把文件名显示在字典面板上
            dialogs_host::FilePurpose::DictFile => {
                let name = path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.state.dict_path = path;
                self.forms.dict_test.file_name = name;
                // 用户已改选字典：按实际文件重新判定缺失态（选到的必须存在）
                self.dict_missing = !self.state.dict_path.is_file();
            }
            // command.js:546-556
            dialogs_host::FilePurpose::SaveLog => {
                // 挂起期间重复触发的回传：快照已被第一次回传取走，拿空内容
                // 写盘会把用户刚选的路径覆盖成 0 字节文件（docs/02 §6.43）。
                let Some(content) = self.log_pending.take() else {
                    return;
                };
                match std::fs::write(&path, content) {
                    Ok(()) => {
                        // 日志正文含恢复出的密钥，与内部 keys_file 同样收紧到 0600（Windows no-op）。
                        nfc_core::paths::restrict_owner(&path);
                        let name = path.to_string_lossy().into_owned();
                        self.push_event(EventKind::Success, &name);
                        self.state.apply(Event::Log(format!(
                            "\n\n{} {name}\n",
                            t("log_msg_file_already_saved_to")
                        )));
                    }
                    Err(e) => {
                        self.state
                            .apply(Event::Log(format!("\n{}\n", t("log_msh_save_failed"))));
                        self.push_event(EventKind::Error, &format!("{e}"));
                    }
                }
            }
            // command.js:423-432：读进来按 32 hex 切块、每 4 块一扇区。
            // 传**完整路径**：用户在文件框选的 dump 可能在 dumpfiles 之外，
            // 「保存」须写回原文件（P2-4）。P1：与档案条「编辑转储」同源——
            // 有未保存更改先弹丢弃确认，不再静默覆盖（docs/02 §6.48）。
            dialogs_host::FilePurpose::EditorFile => {
                self.request_open_dump_editor(Some(path.to_string_lossy().into_owned()));
            }
            // command.js:449-458：另存为
            dialogs_host::FilePurpose::EditorSaveAs => {
                self.write_editor_to(&path, true);
            }
            // command.js:477-486
            dialogs_host::FilePurpose::ComparatorA => self.load_comparator_side(true, &path),
            dialogs_host::FilePurpose::ComparatorB => self.load_comparator_side(false, &path),
            // S11-7：这两个由 `pump_pending_save` 投递、在上面的 match 之前
            // 就已 `return` 了，走不到这里。
            dialogs_host::FilePurpose::ReadIcSave | dialogs_host::FilePurpose::NoncesSave => {}
            // S18：CUID 空卡写入——选好源 dump 后进确认窗（engine 再过一道闸）。
            dialogs_host::FilePurpose::CuidDump => {
                self.confirm = Some(
                    dialogs_ui::ConfirmModal::new(
                        dialogs_ui::ConfirmKind::CuidWrite {
                            dump: path.to_string_lossy().into_owned(),
                        },
                        &dialogs_ui::danger_title(),
                        t("dialog_msg_confirm_cuid_write"),
                    )
                    .with_code(dialogs_ui::random_code()),
                );
            }
            // S18：编辑器导出密钥字典——把当前编辑器内容的密钥写进用户选的文件。
            dialogs_host::FilePurpose::ExportKeys => {
                let lines = nfc_core::model::dumpcheck::key_dict(&self.forms.editor.sectors);
                // `key_dict` 对结构非法 / 容量非法（512B、非 hex 行等）返回空。
                // 此时**不能**写出 0 字节文件再报「已保存」——用户会拿到一个
                // 空文件却以为导出成功。明确报错并放弃写盘。
                if lines.is_empty() {
                    let msg = t("html_data_not_classic_layout");
                    self.state.apply(Event::Log(format!("\n{msg}\n")));
                    self.push_event(EventKind::Error, &msg);
                    return;
                }
                let body = lines.join("\n");
                match std::fs::write(&path, body) {
                    Ok(()) => {
                        // 导出的密钥字典是恢复出的真实密钥，收紧到 0600（Windows no-op）。
                        nfc_core::paths::restrict_owner(&path);
                        let name = path.to_string_lossy().into_owned();
                        self.push_event(EventKind::Success, &name);
                        self.state.apply(Event::Log(format!(
                            "\n\n{} {name}\n",
                            t("log_msg_file_already_saved_to")
                        )));
                    }
                    Err(e) => {
                        self.state
                            .apply(Event::Log(format!("\n{}\n", t("log_msh_save_failed"))));
                        self.push_event(EventKind::Error, &format!("{e}"));
                    }
                }
            }
        }
    }

    /// 把「用户已点确定」与动作成对入队。
    pub fn push_approved(&mut self, action: Action) {
        self.pending_with_approval.push_back((action, true));
    }

    /// 确认窗被点掉了。返回 `true` 表示应当真的关窗。
    ///
    /// 点「确定」时把批准与动作成对入队（见 [`Self::push_approved`]），
    /// engine 侧照常调 `confirm_danger`，拿到的就是预置值。未点确定时队列里
    /// 没有任何预置值，engine 拿到安全默认值 `false`，写卡 / 锁卡 / 删除
    /// 一律拒绝。
    pub fn on_confirm_result(&mut self, m: dialogs_ui::ConfirmModal, ok: bool) -> bool {
        if !ok {
            // 取消：挂起的编辑器载入一并放弃（只可能是 DropEditorEdits 置的）。
            self.pending_editor_load = None;
            // 取消「写入此转储」：刚为写卡生成的快照副本一并删除，不留垃圾进
            // 历史面板；只清理本应用生成的副本，用户自己的转储永不动。
            if let Some(snap) = self.editor_snapshot_path.take() {
                let _ = std::fs::remove_file(&snap);
                let msg = t("log_msg_editor_snapshot_removed");
                self.state
                    .apply(nfc_core::state::Event::Log(format!("\n{msg}\n")));
                self.push_event(EventKind::Success, &msg);
            }
            return false;
        }
        // 批准：快照副本按既有语义保留（历史面板可复查 / 删除），追踪字段
        // 一并清掉——否则之后取消**另一个**确认窗会误删这份已批准的副本。
        self.editor_snapshot_path = None;
        match m.kind {
            dialogs_ui::ConfirmKind::CloseWhileRunning => {
                // 关窗前先停掉正在跑的任务：确认即退出，若不 kill，mfoc 等
                // 子进程会变成孤儿继续占用串口，下次启动连接必报
                // "Unable to open NFC device"。`cancel-task` 统一走既有
                // 清理路径（kill + 复位 running / pending_save / conn）。
                let _ = self.engine.dispatch(
                    Action::Plain("cancel-task"),
                    &mut self.state,
                    &self.paths,
                    &mut self.dialogs,
                );
                true
            }
            dialogs_ui::ConfirmKind::WriteDump { dump } => {
                self.push_approved(Action::WithArg("write-IC", dump));
                false
            }
            dialogs_ui::ConfirmKind::WriteUid { dump, block0 } => {
                self.push_approved(Action::WriteUid { dump, block0 });
                false
            }
            dialogs_ui::ConfirmKind::Lock => {
                self.push_approved(Action::Plain("lock-ufuid"));
                false
            }
            dialogs_ui::ConfirmKind::DeleteDumps(names) => {
                self.push_approved(Action::DeleteDumps(names));
                false
            }
            dialogs_ui::ConfirmKind::PhwWriteUid { .. } => {
                self.push_approved(Action::Plain("phw-write-uid"));
                false
            }
            dialogs_ui::ConfirmKind::PhwWriteData { .. } => {
                self.push_approved(Action::Plain("phw-write-data"));
                false
            }
            dialogs_ui::ConfirmKind::FormatCard => {
                self.push_approved(Action::Plain("format-card"));
                false
            }
            // S18：CUID 空卡写入确认后，源 dump 作为载荷交给 engine。
            dialogs_ui::ConfirmKind::CuidWrite { dump } => {
                self.push_approved(Action::WithArg("cuid-write", dump));
                false
            }
            // S18：手输卡号写 UFUID 确认后，原始输入文本作为载荷交给 engine
            // （engine 侧 `input_uid_write` 再做清洗 / 拼块 / BCC 判定）。
            dialogs_ui::ConfirmKind::UidInputWrite { text } => {
                self.push_approved(Action::WithArg("done-input-uid-write", text));
                false
            }
            // docs/02 §6.48：编辑器有未保存更改时覆盖载入，须先确认丢弃。
            // 批准后执行确认期间挂起的载入（载荷在 `pending_editor_load`）。
            dialogs_ui::ConfirmKind::DropEditorEdits => {
                let arg = self.pending_editor_load.take();
                self.do_open_dump_editor(arg.as_deref());
                false
            }
        }
    }

    /// 把「引擎拒绝执行」翻译成用户看得懂的话。
    fn on_dispatch_error(&mut self, e: &nfc_core::runner::ToolError) {
        let text = match e.i18n_key() {
            Some(k) => t(k),
            None => e.to_string(),
        };
        self.push_event(EventKind::Error, &text);
        self.state.apply(Event::Log(format!("\n{text}\n")));
    }

    /// 依 `theme_mode` 重新解析调色板并刷到 egui。每帧调用。
    pub fn sync_theme(&mut self, ctx: &egui::Context) {
        // egui 的 `system_theme()` 在原生后端已接 winit 的事件流，
        // 拿不到时（首帧 / 某些平台）退回深色，与 `Paint::is_dark` 的判定一致。
        let system_dark = ctx.system_theme().is_none_or(|t| t == egui::Theme::Dark);
        let resolved = self.theme_mode.resolve(system_dark);
        // 同步给 egui，让 `ComboBox` 弹层 / tooltip 跟着换底色
        ctx.set_theme(self.theme_mode.egui_preference());
        if resolved != self.theme {
            self.theme = resolved;
            // 两桶都写：egui 按活动桶取 `Visuals`，只写活动桶会让另一桶永远是
            // 出厂色。本写入幂等且与 `resolved` 无关，故首次写入靠 `main.rs`
            // 的启动钩子补上——首帧守卫可能不触发。
            theme_ui::apply_visuals(ctx);
        }
    }

    /// 当前调色板的 newtype（供 theme_ui 转换用）。
    pub fn paint(&self) -> theme_ui::Paint {
        theme_ui::Paint(self.theme)
    }

    /// 落盘成功后的 UI 收尾：弹引导条 + 静默载入转储编辑器表单（不自动开面板）。
    ///
    /// 生产路径上 core 的 `Event::DumpSaved` 只落历史列表和一条成功事件
    /// （core 不该知道 UI 长什么样），引导条此前因此永远不出现——现由
    /// [`Self::on_file_reply`] 在读盘续接完成后调本方法补上。
    ///
    /// 编辑器表单**静默载入**刚落的盘，但**不再自动弹** 720×640 的编辑器
    /// 浮窗——stack 档小窗上它几乎盖住整个中栏（真机反馈）。手动入口：
    /// 卡片档案「编辑转储」按钮 / 事件卡可点行 / 引导条。原「落盘即开
    /// 编辑器」的约定见 docs/02 §6.44，已按真机体验修订。
    ///
    /// 引导条「写这张卡」带**完整路径**：用户在保存框选了 `dumpfiles/` 以外的
    /// 目录时，把裸名拼回 `dumpfiles/` 会指到一个不存在的文件。
    fn on_dump_saved_ui(&mut self, path: PathBuf) {
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let dump_arg = Some(path.to_string_lossy().into_owned());
        // 界面改版：落盘后重建中栏卡片快照。新卡 → 旧会话的写卡完成态不再
        // 成立，重置左栏「写卡」组状态点。
        let snap = crate::ui::workbench::build_snapshot(&path);
        if snap.is_none() {
            // 静默失败可见化（docs/02 §6.47，放宽 docs/06 §12 校正 5 的「构建
            // 失败静默」约定）：转储已落盘、引导条照常，但中栏卡片档案建不出时
            // 必须给出具体原因，否则中栏会无声停在「尚未读取卡片」。
            let detail = match std::fs::read(&path) {
                Ok(bytes) => nfc_core::model::dump::to_sector_lines(&bytes)
                    .err()
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "未知原因".to_owned()),
                Err(e) => format!("无法读取文件：{e}"),
            };
            self.push_event(
                EventKind::Error,
                &format!(
                    "{}: {}（{detail}）",
                    t("log_msg_snapshot_build_failed"),
                    path.display()
                ),
            );
        }
        let has_snap = snap.is_some();
        self.card_snapshot = snap;
        self.write_done = false;
        // P2（docs/02 §6）：快照建不出（非法转储）时不展示「写这张卡」入口——
        // 写了也必然走完 B6 确认 + 备份读卡后才在 mfclassic 处失败。
        let mut buttons: Vec<GuidanceButton> = Vec::new();
        if has_snap {
            buttons.push(("write-IC", t("html_write_this_dump"), dump_arg));
        }
        buttons.push(("open-dump-folder", t("html_open_dump_folder"), None));
        self.guidance = Some((name, buttons));
        // 失败不清空：载入失败时保留编辑器已有内容，`load_error` 驱动中栏
        // 失败条（docs/02 §6.49）；成功则切换为刚落的转储。
        self.load_dump_from_path(&path);
    }

    /// 把 core 事件翻译成 UI 侧状态。
    ///
    /// `Event::Guidance` / `BinaryData` 等在 `AppState::apply` 里是 no-op
    /// （core 不该知道 UI 长什么样），必须在此显式消费。
    pub fn apply(&mut self, e: Event) {
        match e {
            Event::Guidance { text, buttons } => {
                // 若 core 侧暂存了同一条引导（生产路径经 `state.apply`），
                // 先取走避免下一帧 `tick` 再消费一次。
                self.state.take_pending_guidance();
                self.guidance = Some((
                    text,
                    buttons
                        .into_iter()
                        .map(|(action, label)| (action, label, None))
                        .collect(),
                ));
            }
            Event::DumpSaved(path) => {
                // core 的 `DumpSaved` 会落历史列表 + 发一条同文本 success 事件；
                // 这里把 core 那条**换成**带 `event_dump_saved` 前缀的版本
                // （P2-12：事件卡据此把它变成可点击项，点击 → 打开转储编辑器）。
                // 先照常转发给 core（落 dump_history），再把刚推的事件文本改写。
                self.state.apply(Event::DumpSaved(path.clone()));
                if let Some(ev) = self.state.events.last_mut() {
                    if ev.kind == EventKind::Success && !ev.text.starts_with(&t("event_dump_saved"))
                    {
                        ev.text = format!("{}{}", t("event_dump_saved"), ev.text);
                    }
                }
                self.on_dump_saved_ui(path);
            }
            Event::Status { text, indicator } => {
                self.state.apply(Event::Status { text, indicator });
                self.sync_timer_from_status(Instant::now());
            }
            other => self.state.apply(other),
        }
    }

    /// 追加一条事件摘要，超出 `EVENT_MAX` 丢最旧的（`index.js:124`）。
    pub fn push_event(&mut self, kind: EventKind, text: &str) {
        self.state.events.push(nfc_core::state::EventItem {
            kind,
            text: text.to_owned(),
        });
        while self.state.events.len() > EVENT_MAX {
            self.state.events.remove(0);
        }
    }

    /// 重置状态（`index.js:132` `resetStatus`）。
    pub fn reset_timer(&mut self, _from_main: bool) {
        self.timer_running = false;
        self.timer_second = 0;
        self.last_tick = Instant::now();
    }

    /// 按 `state.status.indicator` 同步计时器（`index.js:28` 的 running / free / error）。
    fn sync_timer_from_status(&mut self, now: Instant) {
        if matches!(
            self.state.status.indicator,
            nfc_core::state::Indicator::Running
        ) {
            if !self.timer_running {
                self.timer_running = true;
                self.timer_second = 0;
                self.last_tick = now;
            } else if now.duration_since(self.last_tick) >= TICK {
                let elapsed = now.duration_since(self.last_tick).as_secs();
                self.timer_second += elapsed.max(1) as u32;
                self.last_tick = now;
            }
        } else if self.timer_running {
            self.reset_timer(true);
        }
    }

    /// selftest 专用：把上次计时起点拨到指定时刻（不 sleep 也能测空闲跳秒）。
    pub(crate) fn set_last_tick_for_test(&mut self, now: Instant) {
        self.last_tick = now;
    }

    /// 本帧是否需要拦截系统关窗请求。纯决策，便于自检覆盖（不碰 egui）。
    ///
    /// `system_close` 为 `ctx.input(|i| i.viewport().close_requested())`。
    ///
    /// 返回 `true` 表示调用方应发 `CancelClose` 并把流程交给「确认 or 关闭」分支。
    /// `closing_confirmed` 为真时返回 `false`——用户已放行，不能再拦，否则
    /// `CancelClose` 与 `ViewportCommand::Close` 会每帧互相抵消，窗口永远关不掉。
    pub fn should_intercept_close(system_close: bool, closing_confirmed: bool) -> bool {
        system_close && !closing_confirmed
    }

    /// `App::logic` 的全部内容。eframe 的 [`eframe::Frame`] 字段全
    /// `pub(crate)`，测试里构造不了；自检要用它模拟「窗被遮挡时 eframe
    /// 只调 `logic` 不调 `ui`」，故把与 `Frame` 无关的本体放在这里。
    pub fn logic_body(&mut self, ctx: &egui::Context) {
        // 全局快捷键先于任何绘制处理，保证关掉面板的那一帧不再画它。
        self.handle_keys(ctx);

        // S16：全局排版 token 每帧同步一次；只写 spacing/text_styles，
        // 不会覆盖 `sync_theme` 设置的 `Visuals`。
        theme_ui::apply_style(ctx);

        // 每帧推进要先于任何绘制：这样下面画出来的就是刚 pump 过的新状态。
        self.tick();

        // 主题三态每帧解析一次：S9 settings 面板可切，且 System 模式要跟
        // 随系统主题变化（用户在系统设置里改深浅色时立即生效）。
        self.sync_theme(ctx);

        // S15：冷启动引导（未连接设备时出现一次「先选设备」）
        self.maybe_cold_start_guidance();

        // 面板在主窗口之后画，保证模态浮在最上层
        panels::show(ctx, self);

        // S11-2：危险确认用应用内模态窗（S11 第一步之前是 guidance 按钮）。
        if let Some(m) = self.confirm.clone() {
            let danger = self.paint().color(self.paint().danger);
            if let Some(ok) = dialogs_ui::show(ctx, &m, danger) {
                self.confirm = None;
                if self.on_confirm_result(m, ok) {
                    // 必须先放行，再发 Close：否则下一帧的
                    // `close_requested()` 拦截会把它 CancelClose 掉，窗口永不关闭。
                    self.closing_confirmed = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        // 系统级关窗（Alt+F4 / 任务栏「关闭窗口」/ 桌面会话结束）：egui 会把
        // winit 的 `CloseRequested` 变成当前视口的 `close_requested()`，
        // 并在**本帧结束时**退出进程，除非这里发 `CancelClose`。
        // 只拦自绘关闭按钮（`close_requested`）是不够的——无边框窗口下用户
        // 完全可能从任务栏关窗，那时任务还在跑却没有二次确认（R1 的初衷失效）。
        let cancel_close = Self::should_intercept_close(
            ctx.input(|i| i.viewport().close_requested()),
            self.closing_confirmed,
        );
        if cancel_close {
            // egui 在根视口收到 CloseRequested 后，若本帧不发 CancelClose 就会退出；
            // 这里先拦下，统一交给下面的 close_requested 分支决定「确认 or 关闭」。
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.close_requested = true;
        }

        if self.close_requested {
            self.close_requested = false;
            // R1：运行中关窗要二次确认
            if self.state.is_running_task {
                self.confirm = Some(dialogs_ui::close_while_running_modal());
            } else {
                // 置位后不再拦截系统请求；这里的 `Close` 只是让自绘按钮路径
                // 与系统路径走同一个出口（下一帧 `closing_confirmed` 生效，
                // 不会与 `CancelClose` 互相抵消）。
                self.closing_confirmed = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        // S11：`pending` 不再丢弃，逐条交给 `Engine` 真正执行。
        self.consume_pending();
    }

    /// 全局快捷键：Esc 取消确认窗 / 关闭最上层面板；Ctrl(⌘)+S 保存转储。
    ///
    /// Esc 一律朝安全侧收敛：确认窗视为「取消」，面板只关不跑动作。
    fn handle_keys(&mut self, ctx: &egui::Context) {
        let (esc, save) = ctx.input(|i| {
            let mod_down = i.modifiers.ctrl || i.modifiers.command;
            (
                i.key_pressed(egui::Key::Escape),
                mod_down && i.key_pressed(egui::Key::S),
            )
        });

        // 中栏编辑器有可保存内容（已载入 + 校验通过）且没有确认窗挡在上面
        // 时才保存；"0" = 非另存为（与编辑器按钮行一致）。
        if save && self.confirm.is_none() && self.forms.editor.can_save() {
            self.exec("dump-editor-save", Some("0".to_owned()));
            return;
        }
        if !esc {
            return;
        }
        if self.confirm.is_some() {
            // Esc 与「取消」等价：走统一清理，删除写卡快照副本、清挂起载入等。
            if let Some(m) = self.confirm.take() {
                self.on_confirm_result(m, false);
            }
            return;
        }
        // 面板按 `Panel::ALL` 顺序绘制，最后画的在最上层，故只关最上层那一个。
        panels::close_topmost(&mut self.state.panels);
    }

    /// 连接中禁用设备下拉（R5）。**由 `device_state` 派生**，不单独存字段——
    /// 早前那个手写字段从未被任何代码写入，恒为 `false`，R5 形同虚设。
    pub fn connecting_now(&self) -> bool {
        matches!(self.state.device_state, DeviceState::Connecting)
    }

    /// 每帧推进计时器与热插拔轮询。
    pub fn tick(&mut self) {
        // S11：无论有没有任务在跑都 pump 一次——kill 之后仍可能有残余输出，
        // 且 `exit()` 的观察契约要求 pump 先行。
        self.engine.pump(&mut self.state, &self.paths);
        self.sync_task_flags();
        self.sync_card_context();

        // 引擎在 `pump` 期间写入的引导（如未知密钥检测）在这里交给 UI。
        if let Some((text, buttons)) = self.state.take_pending_guidance() {
            self.guidance = Some((
                text,
                buttons
                    .into_iter()
                    .map(|(action, label)| (action, label, None))
                    .collect(),
            ));
        }

        // S11-2：系统文件框在别的线程上阻塞着，这里每帧收一次结果。
        while let Some(reply) = self.dialogs_host.poll() {
            self.on_file_reply(reply);
        }

        // S11-7：engine 挂起中的保存请求（read-IC 收尾 / collectOnly）在这里
        // 弹框。必须在 pump **之后**：请求是收尾时才产生的。
        self.pump_pending_save();

        let now = Instant::now();
        self.sync_timer_from_status(now);
        if now.duration_since(self.last_hotplug) >= HOTPLUG_INTERVAL {
            self.pending.push(Action::ScanUsb);
            self.last_hotplug = now;
        }
    }

    /// 把 `dumpfiles/` 下的一个 dump 读进编辑器。
    ///
    /// 对标 `command.js:423-432` 的 `fs.readFile` + 按 32 hex 切块、每 4 块
    /// 一扇区。读失败不 panic：原版是 `if (err) throw err`（整个窗口崩），
    /// 此处只把错误记成事件，让 UI 继续可用。
    pub fn load_dump_into_editor(&mut self, file_name: &str) -> bool {
        // 只接受裸文件名——与 `dumpfiles::delete/rename` 同一道防线；
        // 名字含分隔符（或 `..`）时直接拒绝，不拼任何路径。
        if !nfc_core::dumpfiles::is_plain_name(file_name) {
            self.push_event(EventKind::Error, &format!("{file_name}: 非法的转储文件名"));
            return false;
        }
        let dir = self.paths.dumpfiles_dir();
        let path = dir.join(file_name);
        match std::fs::read(&path) {
            Ok(bytes) => {
                let name = nfc_core::tasks::dict_test::dict_file_name(file_name).to_owned();
                match self.forms.editor.load(Some(name), &bytes) {
                    Ok(()) => {
                        // 记住完整路径：「保存」要写回这个 dumpfiles 里的文件。
                        self.forms.editor.origin = Some(path);
                        // 载入成功即请求定位中栏编辑器（stack 档必需）。
                        self.scroll_to_editor = true;
                        true
                    }
                    Err(e) => {
                        self.push_event(EventKind::Error, &e);
                        false
                    }
                }
            }
            Err(e) => {
                // 读不出文件同样留痕：中栏失败条与结构错误同源展示。
                self.forms.editor.load_error = Some(format!("读取出错：{e}"));
                self.push_event(EventKind::Error, &format!("{file_name}: {e}"));
                false
            }
        }
    }

    /// 从**完整路径**载入 dump 进编辑器（系统文件框 / `dump-editor-choose-file`
    /// 带参）。
    ///
    /// 与 [`Self::load_dump_into_editor`]（历史列表的裸名 → dumpfiles）不同：
    /// 这里路径由用户在文件框选定或作为参数传入，是外部绝对路径，**不过**
    /// `is_plain_name` 校验，直接读该路径并记住 `origin`——否则外部 dump 打开后
    /// 「保存」会被写回 dumpfiles 下的同名副本（P2-4 修复前的缺陷）。
    pub fn load_dump_from_path(&mut self, path: &std::path::Path) -> bool {
        let name = nfc_core::tasks::dict_test::dict_file_name(&path.to_string_lossy()).to_owned();
        match std::fs::read(path) {
            Ok(bytes) => match self.forms.editor.load(Some(name), &bytes) {
                Ok(()) => {
                    self.forms.editor.origin = Some(path.to_path_buf());
                    // 载入成功即请求定位中栏编辑器（stack 档必需）。
                    self.scroll_to_editor = true;
                    true
                }
                Err(e) => {
                    self.push_event(EventKind::Error, &e);
                    false
                }
            },
            Err(e) => {
                // 读不出文件同样留痕：中栏失败条与结构错误同源展示。
                self.forms.editor.load_error = Some(format!("读取出错：{e}"));
                self.push_event(EventKind::Error, &format!("{e}"));
                false
            }
        }
    }

    /// 「载入转储进编辑器」的统一入口（P1，docs/02 §6.48）：档案条「编辑转储」/
    /// 事件卡 / 历史 / 注册表（`open-dump-editor`）与编辑器自带「打开文件」
    /// （`dump-editor-choose-file`，含文件框回传）都走这里——有未保存更改时先弹
    /// 丢弃确认，批准再覆盖；否则直接按载负载入。
    fn request_open_dump_editor(&mut self, target: Option<String>) {
        if self.forms.editor.dirty {
            self.pending_editor_load = target;
            self.confirm = Some(dialogs_ui::ConfirmModal::new(
                dialogs_ui::ConfirmKind::DropEditorEdits,
                &dialogs_ui::danger_title(),
                t("dialog_msg_confirm_drop_edits"),
            ));
        } else {
            self.do_open_dump_editor(target.as_deref());
        }
    }

    /// 执行「按载负载入」（`open-dump-editor` 的实际动作）。
    ///
    /// 载荷分流：含路径分隔符 → 完整路径（档案条「编辑转储」/ 文件框回传，
    /// 可在 dumpfiles/ 之外）；否则按裸文件名限定在 `dumpfiles/` 内（事件卡 /
    /// 历史 / 注册表入口，[`Self::load_dump_into_editor`] 内部有 `is_plain_name`
    /// 防穿越）。不带载荷则保留编辑器当前内容（对标原版「打开浮窗看当前
    /// 转储」语义）。
    ///
    /// **失败不清空**：载入失败时已有内容保留（`EditorForm::load_error` 驱动
    /// 中栏失败条，见 docs/02 §6.49）。成功载入后若内容与点击前无变化
    /// （宽档滚动定位又是 no-op），追加一句确认事件——点击零反馈是曾经的
    /// 缺陷：用户点「编辑转储」看不到任何动静。
    fn do_open_dump_editor(&mut self, arg: Option<&str>) {
        match arg {
            // 完整路径：可在 dumpfiles/ 之外（档案条按钮 / 文件框回传）
            Some(a) if a.contains('/') || a.contains('\\') => {
                let path = std::path::Path::new(a);
                let unchanged = self.editor_shows(path);
                let ok = self.load_dump_from_path(path);
                if ok && unchanged {
                    self.notify_editor_opened();
                }
            }
            // 裸名：限定 dumpfiles/（事件卡 / 历史 / 注册表 / 日志按钮）
            Some(name) => {
                let target = self.paths.dumpfiles_dir().join(name);
                let unchanged = self.editor_shows(&target);
                let ok = self.load_dump_into_editor(name);
                if ok && unchanged {
                    self.notify_editor_opened();
                }
            }
            // 无载荷：内容从不变化（保留当前 + 滚动定位），点击同样需要一句
            // 确认（宽档下滚动是 no-op，否则零反馈）。
            None => {
                self.notify_editor_opened();
            }
        }
        self.scroll_to_editor = true;
    }

    /// 编辑器当前显示的内容是否正是 `path`（来源相同且无未保存修改）。
    ///
    /// 磁盘仍会重新读入（磁盘为准，外部改过文件时内容会刷新）；此判定只
    /// 用于「本次点击是否还有可见效果」的确认事件。
    fn editor_shows(&self, path: &std::path::Path) -> bool {
        !self.forms.editor.dirty && self.forms.editor.origin.as_deref() == Some(path)
    }

    /// 「打开编辑器」点击无可见变化时的一句确认。
    ///
    /// 文案取当前已载入的文件名（空编辑器为 `-`），与复制 UID / 保存成功
    /// 的 Success 事件同一风格。
    fn notify_editor_opened(&mut self) {
        let name = self
            .forms
            .editor
            .file_name
            .clone()
            .unwrap_or_else(|| "-".to_owned());
        self.push_event(
            EventKind::Success,
            &format!("{}{name}", t("log_msg_dump_editor_opened")),
        );
    }

    /// 把编辑器的当前内容写成二进制转储。返回是否落盘成功。
    ///
    /// 对标 `command.js:436-443`：`Buffer.from(hexData, "hex")` → 落盘 →
    /// 通知编辑器更新当前文件名。成功与否由调用方决定下一步——「写入此转储」
    /// 要在确认框出现前先确认文件真的写出去了。
    fn write_editor_to(&mut self, path: &std::path::Path, update_origin: bool) -> bool {
        // `from_sector_lines` 自身就会拒绝空列表（`DumpError::Empty`）与非 hex
        // 内容，故不必另加空值检查。
        // `update_origin` 决定「当前文件」是否切换过去：另存为要切（原版的
        // currentFilePath 跟着走），但「写入此转储」的快照不该切换——
        // 切换后「保存」就会写到那份快照，而原始解卡结果永远停留在旧内容。
        let bytes = match nfc_core::model::dump::from_sector_lines(&self.forms.editor.sectors) {
            Ok(b) => b,
            Err(e) => {
                self.push_event(EventKind::Error, &e.to_string());
                self.state
                    .apply(Event::Log(format!("\n{}\n", t("log_msh_save_failed"))));
                return false;
            }
        };
        // 原子写 + 收紧为仅本人可读：编辑器写回的是完整卡数据（含密钥扇区），
        // 且不能因中途崩溃留下半截 dump（与 keys/registry 同一策略）。
        match nfc_core::paths::write_private_atomic(path, &bytes) {
            Ok(()) => {
                if update_origin {
                    if let Some(name) = path.file_name() {
                        self.forms.editor.file_name = Some(name.to_string_lossy().into_owned());
                    }
                    // 记住落点：后续「保存」继续写回这里（另存为尤其重要）。
                    self.forms.editor.origin = Some(path.to_path_buf());
                    self.forms.editor.dirty = false;
                }
                // 内容已验证可写（`from_sector_lines` 过检）：收起过期的「载入
                // 失败」条（§6.49 的「至下次载入」语义放宽为「内容一变即失效」
                // 的同款逻辑——成功写盘同样证明内容合法）。
                self.forms.editor.load_error = None;
                let name = path.to_string_lossy().into_owned();
                self.push_event(EventKind::Success, &name);
                self.state.apply(Event::Log(format!(
                    "\n\n{} {name}\n",
                    t("log_msg_file_already_saved_to")
                )));
                true
            }
            Err(e) => {
                self.state
                    .apply(Event::Log(format!("\n{}\n", t("log_msh_save_failed"))));
                self.push_event(EventKind::Error, &format!("{e}"));
                false
            }
        }
    }

    /// 编辑器「写入此转储」：先把当前编辑内容另存成副本，再走写卡确认。
    ///
    /// 偏离原版（原版 dumpEditor 没有任何写卡路径，写卡只能从主面板 / 历史
    /// 列表发起）：解卡后编辑器已自动载入，用户应能「改完直接写回去」。
    /// 保存走**另存**而非覆盖——原始解卡结果保留，写卡用的副本按
    /// `<原名>_edit_<时间戳>.mfd` 落在 `dumpfiles/`，可从历史面板复查或删除。
    ///
    /// 写卡本体不新造：确认后走既有 `write-IC`（备份当前卡 →
    /// `nfc-mfclassic w` → 完成行判定），载荷是**完整路径**，engine 的
    /// `resolve_dump_id` 对绝对路径原样使用、不再拼 `dumpfiles/`。
    pub fn write_editor_to_card(&mut self) {
        // 与主面板写卡按钮同一道门禁：未连接 / 有任务在跑时在这里给出原因，
        // 而不是点了之后才在日志里看到报错。
        if !self.precheck_gate("write-IC") {
            return;
        }
        // 与「保存」同一道把关：未载入文件 / 空内容 / 校验不过都不写。
        // UI 按钮已按 can_save 置灰，这里是防御性兜底。
        if !self.forms.editor.can_save() {
            self.push_event(
                EventKind::Error,
                &self
                    .forms
                    .editor
                    .validate(true)
                    .err()
                    .unwrap_or_else(|| t("dialog_msg_choose_dump_file")),
            );
            return;
        }
        let name = self.forms.editor.file_name.clone().unwrap_or_default();
        // 副本名由原 stem + `_edit_` + 时间戳拼成（stem 可为中文，但只可能是
        // 单个文件名、不含路径分隔符），故 join `dumpfiles/` 无需再过 `is_plain_name`。
        let copy = nfc_core::paths::Paths::edited_copy_name(&name, &nfc_core::paths::timestamp());
        let path = self.paths.dumpfiles_dir().join(&copy);
        if self.write_editor_to(&path, false) {
            // 记住快照副本：确认窗被取消时按 `on_confirm_result` 的清理语义删除。
            self.editor_snapshot_path = Some(path.clone());
            // 写卡是覆盖性危险操作：统一挂 B6 随机码门槛。
            self.confirm = Some(
                dialogs_ui::ConfirmModal::new(
                    dialogs_ui::ConfirmKind::WriteDump {
                        dump: path.to_string_lossy().into_owned(),
                    },
                    &dialogs_ui::danger_title(),
                    t("dialog_msg_confirm_write_dump"),
                )
                .with_code(dialogs_ui::random_code()),
            );
        }
    }

    /// 把一个 dump 读进比较器的某一侧（`is_a` 为真则 A 侧）。
    fn load_comparator_side(&mut self, is_a: bool, path: &std::path::Path) {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                self.push_event(EventKind::Error, &format!("{e}"));
                return;
            }
        };
        let sectors = match nfc_core::model::dump::to_sector_lines(&bytes) {
            Ok(s) => s,
            Err(e) => {
                self.push_event(EventKind::Error, &e.to_string());
                return;
            }
        };
        let name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if is_a {
            self.forms.comparator.a = Some(sectors);
            self.forms.comparator.a_name = Some(name);
        } else {
            self.forms.comparator.b = Some(sectors);
            self.forms.comparator.b_name = Some(name);
        }
    }

    /// 格式化计时（`index.js:43-47`）。`None` = 未在计时（显示空）。
    pub fn timer_text(&self) -> Option<String> {
        if !self.timer_running {
            return None;
        }
        Some(format_duration(self.timer_second))
    }

    /// HardNested autoRun 的进度行（P1-7）：`第 n/total 扇区 · 目标扇区 X`。
    ///
    /// 数据源与 engine 状态条同源（`HardNestedRunner` 的 total/queue + config），
    /// 仅供任务卡展示更具体的进度；非 autoRun 或无任务时返回 `None`。
    pub fn hard_nested_progress_line(&self) -> Option<String> {
        let cfg = self.state.hard_nested_task.config.as_ref()?;
        if !cfg.auto_run {
            return None;
        }
        let total = self.engine.hn_total_unknown();
        if total == 0 {
            return None;
        }
        let remaining = self.state.unknown_key_info.len();
        let idx = nfc_core::tasks::hard_nested::HardNestedRunner::progress_text(remaining, total);
        Some(format!(
            "{} {idx} · {} {}",
            t("html_hn_round"),
            t("html_target_sector_info"),
            cfg.target_sector
        ))
    }

    /// 投递一个「选文件」请求，构造请求体并交给工作线程。
    ///
    /// 请求体逐字对标原版各 `showOpenDialog` 的 options。
    pub fn open_file_for(&mut self, purpose: dialogs_host::FilePurpose) {
        if !self.file_dialogs_ok {
            self.warn_no_portal();
            return;
        }
        let req = match purpose {
            // command.js:130-138；CuidDump 是 S18 CUID 空卡写入的源 dump，同款过滤器
            dialogs_host::FilePurpose::WriteDump
            | dialogs_host::FilePurpose::WriteUidDump
            | dialogs_host::FilePurpose::CuidDump => {
                nfc_core::tasks::card_write::open_dump_request(&self.paths.dumpfiles_dir())
            }
            // command.js:416-422 / command.js:470-476：原版这里把
            // `defaultPath` 写成 `dictPath`（笔误），选转储的框会默认停在
            // 字典文件上。此处修正为 dumpfiles 目录（与写卡选文件同款），
            // 偏离登记于 docs/02 §6.30。
            dialogs_host::FilePurpose::EditorFile
            | dialogs_host::FilePurpose::ComparatorA
            | dialogs_host::FilePurpose::ComparatorB => nfc_core::dialogs::OpenDialogRequest {
                title: t("dialog_title_choose_dump_file"),
                default_path: self.paths.dumpfiles_dir(),
                button_label: t("dialog_button_open"),
                filters: vec![nfc_core::dialogs::dump_filter("Dump Files")],
                message: t("dialog_msg_choose_dump_file"),
            },
            // command.js:368-374
            dialogs_host::FilePurpose::DictFile => nfc_core::dialogs::OpenDialogRequest {
                title: t("dialog_title_choose_dictionary_file"),
                default_path: self.state.dict_path.clone(),
                button_label: t("dialog_button_open"),
                filters: vec![nfc_core::dialogs::FileFilter {
                    name: t("file_type_dict"),
                    extensions: vec!["txt".to_owned(), "dic".to_owned()],
                }],
                message: t("dialog_msg_choose_dictionary_file"),
            },
            // 保存类不走「打开」框。
            // S11-7：同 ReadIcSave 等挂起保存，不由 `save_file_for` 发起。
            dialogs_host::FilePurpose::SaveLog
            | dialogs_host::FilePurpose::EditorSaveAs
            | dialogs_host::FilePurpose::ReadIcSave
            | dialogs_host::FilePurpose::NoncesSave
            // S18：导出密钥是「保存到」，走 `save_file_for`，不在这里弹打开框。
            | dialogs_host::FilePurpose::ExportKeys => return,
        };
        self.dialogs_host.request_open(purpose, req);
    }

    /// 投递一个「保存到」请求。
    ///
    /// `default_path` 可为**裸文件名**（原版 `defaultPath` 就是裸名，`command.js:541` /
    /// `:450`），此时 `dialogs_host::run_save` 取不到 `parent()`，保存框停在系统
    /// 上次使用目录 / 进程 CWD；也可为**完整路径**（如编辑器另存时传 origin），
    /// 此时 `run_save` 拆出文件名与目录，并把目录设为保存框起始目录。
    pub fn save_file_for(
        &mut self,
        purpose: dialogs_host::FilePurpose,
        default_path: PathBuf,
        filters: Vec<nfc_core::dialogs::FileFilter>,
    ) -> bool {
        if !self.file_dialogs_ok {
            self.warn_no_portal();
            return false;
        }
        let req = nfc_core::dialogs::SaveDialogRequest {
            title: t("dialog_title_save_to"),
            default_path,
            filters,
            message: t("dialog_msg_choose_save_path"),
        };
        self.dialogs_host.request_save(purpose, req);
        true
    }

    /// 系统文件框不可用时提示一次（不刷屏）。
    fn warn_no_portal(&mut self) {
        if self.warned_no_portal {
            return;
        }
        self.warned_no_portal = true;
        self.push_event(
            EventKind::Error,
            "未检测到桌面门户服务，系统文件对话框不可用（详见启动日志）",
        );
    }

    /// M1（docs/02 §6）：危险动作弹确认框**之前**的门禁预检。
    ///
    /// 引擎门禁在派发时才拒绝——那时用户已敲完 B6 随机码（或已走完文件框），
    /// 白走一趟。这里在 exec 阶段先查「未连接 / 有任务在跑 / 正在连接」：
    /// 失败直接出错误事件，连弹窗都不给。不在门禁表的动作（纯 UI 等）放行。
    fn precheck_gate(&mut self, name: &str) -> bool {
        let Some(spec) = nfc_core::command::spec(name) else {
            return true;
        };
        match nfc_core::command::gate(spec, &self.state) {
            Ok(()) => true,
            Err(e) => {
                let reason = t(e.i18n_key());
                self.state
                    .apply(nfc_core::state::Event::Log(format!("\n{reason}\n")));
                self.push_event(EventKind::Error, &reason);
                false
            }
        }
    }

    /// P2 预检（docs/02 §6）：写卡 / CUID 写共用的一道源文件门禁——
    /// 裸名要过 `is_plain_name` 防线，随后按 `dump_file_failure` 拒绝
    /// 缺失 / 空 / 非 64 字节倍数的文件。失败直接出错误事件（不弹确认窗），
    /// 返回是否可继续。
    fn precheck_dump_file(&mut self, dump: &str) -> bool {
        let plain = nfc_core::dumpfiles::is_plain_name(dump);
        let abs = std::path::Path::new(dump).is_absolute();
        if !plain && !abs {
            self.push_event(EventKind::Error, "非法的转储文件名");
            return false;
        }
        let resolved = if plain {
            self.paths.dumpfiles_dir().join(dump)
        } else {
            std::path::PathBuf::from(dump)
        };
        if let Some(reason) = nfc_core::tasks::card_write::dump_file_failure(&resolved) {
            let msg = format!("{}: {}", t(reason.i18n_key()), resolved.display());
            self.state
                .apply(nfc_core::state::Event::Log(format!("\n{msg}\n")));
            self.push_event(EventKind::Error, &msg);
            return false;
        }
        true
    }

    /// 派发一个动作。
    pub fn exec(&mut self, name: &'static str, arg: Option<String>) {
        match name {
            "scan-usb-devices" => self.pending.push(Action::ScanUsb),
            "conn-usb-devices" => {
                if let Some(dev) = arg {
                    self.pending.push(Action::ConnUsb(dev));
                }
            }
            // S9：面板开关就地处理（core 侧只是 UI 标志，不进动作队列）
            "open-settings-window" => panels::open(&mut self.state.panels, panels::Panel::Settings),
            "open-about" => panels::open(&mut self.state.panels, panels::Panel::About),
            // S14：手机/手环面板开关。每次打开重置扇区/块输入（对齐上游默认 0/1）。
            "open-phw-window" => {
                self.forms.phw = panels::PhwForm::default();
                panels::open(&mut self.state.panels, panels::Panel::PhoneWristband);
            }
            "input-keys-read-IC" => {
                // 原版 inputkeys.html 的输入框默认值 `ffffffffffff,`
                // 且每次打开都重置（`createInputKeysWindow` 每次新建窗口）。
                self.forms.input_keys.clear();
                self.forms.input_keys.push_str(panels::INPUT_KEYS_DEFAULT);
                panels::open(&mut self.state.panels, panels::Panel::InputKeys);
            }
            "hard-nested" => {
                // 预填检测结果（command.js:240-246）：有已知/未知密钥就带上，
                // 没有就开空面板（`catch` 分支 → 全禁用 + 提示）。
                self.forms.hard_nested.reset_from(&self.state);
                panels::open(&mut self.state.panels, panels::Panel::HardNested);
            }
            "dict-test" => {
                self.forms.dict_test.reset_from(&self.state);
                panels::open(&mut self.state.panels, panels::Panel::DictTest);
            }
            // S10：dump 三面板
            "open-dump-editor" => {
                // 原版 `command.js:412-413` 开独立 dumpEditor 窗口；编辑器并入
                // 中栏后（docs/02 §6.48）本动作改为「载入 + 滚动定位」。
                // 载荷两种形态：完整路径（档案条「编辑转储」/ 文件框回传，可
                // 在 dumpfiles/ 之外）或裸文件名（事件卡 / 历史 / 注册表，限定
                // dumpfiles/）。编辑器有未保存更改时先弹确认框，批准再覆盖。
                self.request_open_dump_editor(arg);
            }
            "open-dump-comparator" => {
                // 载荷是 `A` / `B` 两个文件名（`command.js:461`）；带参进来时
                // 直接载入两侧，不让用户再选一遍。
                self.forms.comparator = panels::ComparatorForm::default();
                if let Some(pair) = arg {
                    if let Some((a, b)) = pair.split_once('\u{1}') {
                        // 两侧都只接受裸文件名（同 `dumpfiles::delete/rename` 的防线）。
                        // 非法名时记错误但仍开面板——与 dump-editor「载入失败也开面板」
                        // 的行为保持一致；空面板 + 一条错误，用户自己再选。
                        if !nfc_core::dumpfiles::is_plain_name(a)
                            || !nfc_core::dumpfiles::is_plain_name(b)
                        {
                            self.push_event(EventKind::Error, "非法的转储文件名");
                        } else {
                            let dir = self.paths.dumpfiles_dir();
                            self.load_comparator_side(true, &dir.join(a));
                            self.load_comparator_side(false, &dir.join(b));
                        }
                    }
                }
                panels::open(&mut self.state.panels, panels::Panel::DumpComparator);
            }
            "dump-history" => {
                // 原版每次打开都重新 readdir（`command.js:498-503`），
                // 故清空勾选，避免选中已不存在的文件。
                self.forms.history_selected.clear();
                panels::open(&mut self.state.panels, panels::Panel::DumpHistory);
            }
            "cancel-task" => {
                // R3：空闲时 cancel 也要清计时 + 隐藏进度
                self.reset_timer(true);
                self.state.progress = None;
                self.pending.push(Action::Plain(name));
            }
            // S11-2：需要文件框 / 危险确认的动作**不直接派发**，改为先把
            // 系统弹窗投递到工作线程；结果回来后再走确认窗 → 派发。
            // 「选哪个文件」与「是否真的写」是两步，故这里只管第一步。
            "write-IC" => match arg {
                Some(dump) => {
                    // M1：门禁预检前置（未连接/有任务时不给确认框）。
                    if !self.precheck_gate("write-IC") {
                        return;
                    }
                    // P2 预检（docs/02 §6）：源文件缺失 / 空 / 非 64 字节倍数
                    // 时立即报错，不让用户白走 B6 随机码 + 备份读卡。
                    if !self.precheck_dump_file(&dump) {
                        return;
                    }
                    // 写卡是覆盖性危险操作：统一挂 B6 随机码门槛。
                    self.confirm = Some(
                        dialogs_ui::ConfirmModal::new(
                            dialogs_ui::ConfirmKind::WriteDump { dump },
                            &dialogs_ui::danger_title(),
                            t("dialog_msg_confirm_write_dump"),
                        )
                        .with_code(dialogs_ui::random_code()),
                    );
                }
                None => {
                    if !self.precheck_gate("write-IC") {
                        return;
                    }
                    self.open_file_for(dialogs_host::FilePurpose::WriteDump);
                }
            },
            "write-ufuid-uid" => {
                if !self.precheck_gate("write-ufuid-uid") {
                    return;
                }
                self.open_file_for(dialogs_host::FilePurpose::WriteUidDump);
            }
            "lock-ufuid" => {
                if !self.precheck_gate("lock-ufuid") {
                    return;
                }
                // 锁 UFUID 不可逆：随机码门槛与格式化同档。
                self.confirm = Some(
                    dialogs_ui::ConfirmModal::new(
                        dialogs_ui::ConfirmKind::Lock,
                        &dialogs_ui::danger_title(),
                        t("dialog_msg_card_will_be_locked"),
                    )
                    .with_code(dialogs_ui::random_code()),
                );
            }
            // S17：手机/手环两个写动作此前**没有**应用内确认窗，engine 侧
            // `confirm_danger` 拿不到预置值一律返回 false，等于按钮点了没反应。
            // 此处补上确认窗（正文含缓存的卡号 / 目标扇区块），确认后才派发。
            "phw-write-uid" => {
                let Some(block0) = self.state.phw.block0.clone() else {
                    self.pending.push(Action::Plain(name));
                    return;
                };
                self.confirm = Some(
                    dialogs_ui::ConfirmModal::new(
                        dialogs_ui::ConfirmKind::PhwWriteUid {
                            block0: block0.clone(),
                        },
                        &dialogs_ui::danger_title(),
                        nfc_core::tasks::phw::write_uid_confirm(&block0).message,
                    )
                    .with_code(dialogs_ui::random_code()),
                );
            }
            "phw-write-data" => {
                let Some(block0) = self.state.phw.block0.clone() else {
                    self.pending.push(Action::Plain(name));
                    return;
                };
                let sector = self.state.phw.sector;
                let block = self.state.phw.block;
                self.confirm = Some(
                    dialogs_ui::ConfirmModal::new(
                        dialogs_ui::ConfirmKind::PhwWriteData {
                            block0: block0.clone(),
                            sector,
                            block,
                        },
                        &dialogs_ui::danger_title(),
                        nfc_core::tasks::phw::write_data_confirm(
                            &block0,
                            nfc_core::tasks::phw::SectorBlock { sector, block },
                        )
                        .message,
                    )
                    .with_code(dialogs_ui::random_code()),
                );
            }
            "read-IC" | "detect-card-type" => match arg {
                Some(a) => self.pending.push(Action::WithArg(name, a)),
                None => self.pending.push(Action::Plain(name)),
            },
            // S17：格式化卡片补应用内确认窗（原版 `command.js:144-149` 直接开跑，
            // 误点即清空卡片）。确认后 engine 侧 `prepare_format` 再过一道闸。
            "format-card" => {
                if !self.precheck_gate("format-card") {
                    return;
                }
                // 全卡访问位重置、不可逆：挂最高档 B6 随机码。
                self.confirm = Some(
                    dialogs_ui::ConfirmModal::new(
                        dialogs_ui::ConfirmKind::FormatCard,
                        &dialogs_ui::danger_title(),
                        t("dialog_msg_confirm_format_card"),
                    )
                    .with_code(dialogs_ui::random_code()),
                );
            }
            // command.js:538-556。默认文件名是**裸名**（原版无 path.join），
            // 过滤器 txt。日志内容先快照存住——弹窗是异步的，
            // 等它回来时缓冲区可能已被追加。
            "save-log" => {
                let default = PathBuf::from(nfc_core::paths::Paths::log_file_name(
                    &nfc_core::paths::timestamp(),
                ));
                // 先弹框、**投递成功才**快照：`save_file_for` 在无桌面门户时
                // 会早退（不投递任何请求）。若先赋 `log_pending`，那份快照就
                // 永远没人取——等到用户下次成功保存时，写下去的会是**上一次**
                // 的旧日志，却记在这个新路径名下（静默错配，用户无从发现）。
                let content = arg.unwrap_or_else(|| self.state.log_buffer.clone());
                if self.save_file_for(
                    dialogs_host::FilePurpose::SaveLog,
                    default,
                    vec![nfc_core::dialogs::FileFilter {
                        name: t("file_type_txt"),
                        extensions: vec!["txt".to_owned()],
                    }],
                ) {
                    self.log_pending = Some(content);
                }
            }
            "open-dict-file" => self.open_file_for(dialogs_host::FilePurpose::DictFile),
            // command.js:415-422：带路径则直接读，不弹框。P1：带参（完整路径）与
            // 文件框回传统一走 `request_open_dump_editor`——有未保存更改先弹
            // 丢弃确认，不再静默覆盖（docs/02 §6.48）。
            "dump-editor-choose-file" => match arg {
                Some(p) => {
                    // 带参数进来的是完整路径（面板内触发选文件的回调直接塞路径），
                    // 按路径载入而非 basename——否则外部 dump 会被 is_plain_name 拒。
                    self.request_open_dump_editor(Some(p));
                }
                None => self.open_file_for(dialogs_host::FilePurpose::EditorFile),
            },
            // command.js:435-458：`saveAs` 为真才弹框，过滤器是 mfd/dump
            "dump-editor-save" => {
                let save_as = arg.as_deref().map(|a| a == "1").unwrap_or(false);
                let current = self
                    .forms
                    .editor
                    .file_name
                    .clone()
                    .unwrap_or_else(|| "dump.mfd".to_owned());
                if save_as {
                    // 另存对话框默认落在 origin（打开时的目录/文件名），
                    // 未载入过文件才退回 dumpfiles/<current>。
                    let default = self
                        .forms
                        .editor
                        .origin
                        .clone()
                        .unwrap_or_else(|| self.paths.dumpfiles_dir().join(&current));
                    // 这里没有需要预存的内容，故忽略「是否投递」的返回值。
                    let _ = self.save_file_for(
                        dialogs_host::FilePurpose::EditorSaveAs,
                        default,
                        vec![nfc_core::dialogs::dump_filter(&t("file_type_dump"))],
                    );
                } else if let Some(origin) =
                    self.forms.editor.origin.clone().filter(|o| o.is_file())
                {
                    // 有完整来源（外部文件或 dumpfiles 内文件）且仍存在 → 写回原处。
                    // origin 被外部删除/改名（`!is_file`）时落到下方 dumpfiles 回落，
                    // 避免在已失效的旧路径上悄悄重建文件。
                    self.write_editor_to(&origin, true);
                } else {
                    // 无 origin（从未载入）或 origin 已失效：回落 dumpfiles/<file_name>。
                    if !nfc_core::dumpfiles::is_plain_name(&current) {
                        self.push_event(EventKind::Error, "非法的转储文件名");
                        return;
                    }
                    self.write_editor_to(&self.paths.dumpfiles_dir().join(&current), true);
                }
            }
            "dump-comparator-choose-file" => {
                // 载荷是 "A" / "B"（`dumpComparator.js` 的 type）
                let is_a = arg.as_deref() != Some("B");
                self.open_file_for(if is_a {
                    dialogs_host::FilePurpose::ComparatorA
                } else {
                    dialogs_host::FilePurpose::ComparatorB
                });
            }
            // command.js:491-495 / command.js:409：交给操作系统打开
            "open-dump-folder" | "open-history-keys" => {
                let target = if name == "open-history-keys" {
                    // 首次运行时 `keys.txt` 尚未被任务创建；直接让操作系统打开
                    // 不存在的文件会失败，故先确保空文件存在。
                    if let Err(e) = nfc_core::tasks::detect::check_key_file_exists(&self.paths) {
                        self.push_event(EventKind::Error, &format!("无法准备密钥文件: {e}"));
                    }
                    self.paths.keys_file()
                } else {
                    self.paths.dumpfiles_dir()
                };
                // 键文件首次运行时尚未创建，原版 `cp.exec` 会静默失败；
                // 此处记一条事件，让人知道为什么没反应。
                if let Err(msg) = open_in_os(&target) {
                    self.push_event(EventKind::Error, &msg);
                }
            }
            // 面板确认类（S9 面板按钮直接构造带配置的动作，不走字符串 arg）
            "done-input-keys-read-IC" => {
                if let Some(a) = arg {
                    self.pending.push(Action::WithArg(name, a));
                }
            }
            // S18：CUID 空卡写入。带 dumpId（引导条带）直接进确认窗，
            // 不带则弹文件框选源 dump。
            "cuid-write" => {
                if !self.precheck_gate("cuid-write") {
                    return;
                }
                match arg {
                    Some(dump) => {
                        // 与写卡同一道 P2 预检（docs/02 §6）：源文件缺失 / 空 /
                        // 非 64 字节倍数时不弹确认框——CUID 写会覆盖整卡，
                        // 用坏文件白走一趟 B6 随机码是旧缺陷。
                        if !self.precheck_dump_file(&dump) {
                            return;
                        }
                        self.confirm = Some(
                            dialogs_ui::ConfirmModal::new(
                                dialogs_ui::ConfirmKind::CuidWrite { dump },
                                &dialogs_ui::danger_title(),
                                t("dialog_msg_confirm_cuid_write"),
                            )
                            .with_code(dialogs_ui::random_code()),
                        );
                    }
                    None => self.open_file_for(dialogs_host::FilePurpose::CuidDump),
                }
            }
            // S18：手输卡号写 UFUID。开 UidInput 面板，载荷是初始文本（空串）。
            "input-uid-write" => {
                self.forms.input_uid = String::new();
                panels::open(&mut self.state.panels, panels::Panel::UidInput);
            }
            // S18：面板「确定」后在此先过 app 层确认（危险操作随机码 B6），
            // 确认后 `on_confirm_result` 才把输入文本作为载荷派发给 engine
            // （engine 侧 `input_uid_write` 再做清洗 / 拼块 / BCC 判定）。
            // 正文复用 core 的 `input_uid_confirm`，让用户在一处看到与真正
            // 写入一致的 0 块 hex（含强制 BCC 警示）——与 `phw-write-uid`
            // 用 `write_uid_confirm` 构造正文的做法一致。
            "done-input-uid-write" => {
                let Some(text) = arg else {
                    return;
                };
                if !self.precheck_gate("done-input-uid-write") {
                    return;
                }
                // 与 engine `input_uid_write` 同源：清洗 → 拼 0 块 → 判 BCC。
                // 非法输入不弹确认框，只记一条错误。
                let Some(cleaned) = nfc_core::tasks::card_write::clean_uid_input(&text) else {
                    self.state.apply(Event::Log(format!(
                        "\n{}\n",
                        t("dialog_msg_invalid_uid_input")
                    )));
                    self.push_event(EventKind::Error, &t("dialog_msg_invalid_uid_input"));
                    return;
                };
                let block0 = if cleaned.len() == 8 {
                    nfc_core::tasks::card_write::uid_to_block0(&cleaned)
                } else {
                    cleaned
                };
                let force_bcc = !nfc_core::tasks::phw::block0_bcc_ok(&block0);
                self.confirm = Some(
                    dialogs_ui::ConfirmModal::new(
                        dialogs_ui::ConfirmKind::UidInputWrite { text },
                        &dialogs_ui::danger_title(),
                        nfc_core::tasks::card_write::input_uid_confirm(&block0, force_bcc).message,
                    )
                    .with_code(dialogs_ui::random_code()),
                );
            }
            // S18：编辑器体检/修复/导出。check/fix 是纯 UI 动作（不进队列）；
            // export 弹保存框，把当前编辑器内容的密钥字典另存为文件。
            "dump-editor-export-keys" => {
                // M5：先判空再弹框——空 / 结构非法的编辑器内容没有可导出的
                // 密钥，白走一趟系统保存框再报错是旧缺陷（docs/02 §6）。
                if nfc_core::model::dumpcheck::key_dict(&self.forms.editor.sectors).is_empty() {
                    let msg = t("html_data_not_classic_layout");
                    self.state.apply(Event::Log(format!("\n{msg}\n")));
                    self.push_event(EventKind::Error, &msg);
                    return;
                }
                let default =
                    PathBuf::from(format!("NFCTools_keys_{}", nfc_core::paths::timestamp()));
                // 这里没有需要预存的内容，故忽略「是否投递」的返回值。
                let _ = self.save_file_for(
                    dialogs_host::FilePurpose::ExportKeys,
                    default,
                    vec![nfc_core::dialogs::FileFilter {
                        name: t("file_type_txt"),
                        extensions: vec!["txt".to_owned()],
                    }],
                );
            }
            // S18：全加密爆破（mfcuk）。纯启动，无文件框、无确认窗。
            "run-mfcuk" => self.pending.push(Action::Plain(name)),
            // 面板类（S10）与 about（S11）暂由后续里程碑接管
            "open-card-registry" => {
                panels::open(&mut self.state.panels, panels::Panel::CardRegistry);
            }
            other => self.pending.push(Action::Plain(other)),
        }
    }
}

/// 把文件 / 目录交给操作系统打开。
///
/// 对标 `shell.openPath`（`command.js:493`）与
/// `cp.exec("notepad.exe" / "open")`（`command.js:409`）。用 `open` crate 而
/// 不是手搓 `Command`：它按平台选好打开方式，且**不等待**子进程——后者很关键，
/// 文本编辑器会一直开着，等它退出等于卡死。
fn open_in_os(target: &std::path::Path) -> Result<(), String> {
    open::that_detached(target).map_err(|e| format!("{target:?}: {e}"))
}

/// 事件条时间戳（`index.js:118` 的 `HH:MM:SS`，本地时区，S18 F3 修正）。
///
/// 秒 → `HH:MM:SS`（`index.js:43-47`）。
pub fn format_duration(total: u32) -> String {
    let (h, m, s) = (total / 3600, (total / 60) % 60, total % 60);
    format!("{h:02}:{m:02}:{s:02}")
}

/// 标题栏的可拖拽空白区间：`bar` 去掉 `blockers` 覆盖的横向范围。
///
/// 拖拽区必须避开所有可点击控件：egui 命中测试会把压在最上层的纯拖拽
/// 控件当成按下目标，按钮因此收不到点击；只有点在按钮外
/// `interact_radius`（默认 5px）内，才会回退命中最近的按钮——这正是
/// 「只有贴着边框点才有效」的成因。故按控件矩形把标题栏切成空白段。
fn title_bar_drag_spans(bar: egui::Rect, blockers: &[egui::Rect]) -> Vec<egui::Rect> {
    let mut cuts: Vec<(f32, f32)> = blockers
        .iter()
        .map(|r| {
            (
                r.left().clamp(bar.left(), bar.right()),
                r.right().clamp(bar.left(), bar.right()),
            )
        })
        .filter(|(l, r)| r > l)
        .collect();
    cuts.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut spans = Vec::new();
    let mut x = bar.left();
    for (left, right) in cuts {
        if left > x {
            spans.push(egui::Rect::from_min_max(
                egui::pos2(x, bar.top()),
                egui::pos2(left, bar.bottom()),
            ));
        }
        x = x.max(right);
    }
    if x < bar.right() {
        spans.push(egui::Rect::from_min_max(
            egui::pos2(x, bar.top()),
            egui::pos2(bar.right(), bar.bottom()),
        ));
    }
    spans
}

// ───────────────────────────── 布局 ─────────────────────────────

/// 当前视口是否最大化（读 winit 回传的窗口态；拿不到时按非最大化处理）。
fn is_maximized(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.viewport().maximized.unwrap_or(false))
}

impl NfcApp {
    /// 主窗口内容。自绘标题栏故不用 egui 的 `TopBottomPanel`——
    /// 那会额外画一条分隔线，与原版「无边框、整体自绘」不符。
    pub fn draw(&mut self, ui: &mut Ui) {
        // 每帧推进在 `App::logic` 里做（早于本方法）：窗被最小化/遮挡时
        // eframe 只调 `logic` 不调 `ui`，放在这里会让子进程输出无人排空。
        self.title_bar(ui);
        if !self.tool_dir_ok || self.dict_missing {
            self.missing_tools_bar(ui);
        }
        self.guidance_bar(ui);
        // 界面改版（docs/06）+ 响应式四档（docs/design/ui-responsive-tiers-proposal.html）。
        // egui 0.36 的面板从父 Ui 切分空间（`Panel::show(self, ui, ..)`），
        // CentralPanel 必须最后添加。按可用宽分四档：
        //   ≥1280        标准三栏（左 236 / 右 340）
        //   1060~1279    压缩三栏（右栏 clamp(280, 余量, 340)）
        //   820~1059     图标条两栏（左 56 仅图标 + 右 280）
        //   <820         纵向堆叠（820 为最小窗宽，此档兜底极端缩放环境）
        let w = ui.available_rect_before_wrap().width();
        if w < 820.0 {
            ScrollArea::vertical()
                .id_salt("stacked-main")
                .max_height(ui.available_height())
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    crate::ui::ops_panel::draw(ui, self, false, true);
                    ui.add_space(8.0);
                    crate::ui::workbench::draw(ui, self, true);
                    ui.add_space(8.0);
                    crate::ui::rail::draw(ui, self, true);
                });
        } else {
            let icon_mode = w < 1060.0;
            let rail_w = if w >= 1280.0 {
                340.0
            } else if icon_mode {
                280.0
            } else {
                (w - 236.0 - 560.0).clamp(280.0, 340.0)
            };
            egui::Panel::left("nfc-ops")
                .exact_size(if icon_mode { 56.0 } else { 236.0 })
                .show(ui, |ui| {
                    crate::ui::ops_panel::draw(ui, self, icon_mode, false)
                });
            egui::Panel::right("nfc-rail")
                .exact_size(rail_w)
                .show(ui, |ui| crate::ui::rail::draw(ui, self, false));
            egui::CentralPanel::default().show(ui, |ui| {
                crate::ui::workbench::draw(ui, self, false);
            });
        }
        // 右下角缩放抓手（含最小尺寸钳制），各档位通用。
        self.resize_grip(ui);
    }

    /// `framework/bin` 缺失时的红条（S12 交付项：启动自检引导）。
    ///
    /// 刻意偏离原版：原版没有这一步，缺失只会在用户点按钮后于 `spawn`
    /// 抛一条看不懂的 IO 错误。
    fn missing_tools_bar(&mut self, ui: &mut Ui) {
        let paint = self.paint();
        // 工具缺失与字典缺失共用同一条红条，文案按命中的问题拼接。
        let mut title = String::new();
        let mut detail = String::new();
        if !self.tool_dir_ok {
            title.push_str(t("html_framework_bin_missing").as_str());
            detail.push_str(&format!(
                "{} {}\n{}",
                t("html_framework_bin_missing_short"),
                self.missing_tools.join("、"),
                self.bin_dir.display()
            ));
        }
        if self.dict_missing {
            if !title.is_empty() {
                title.push('\n');
            }
            title.push_str(t("html_dict_missing").as_str());
        }
        Frame::NONE
            .fill(paint.color(paint.danger))
            // 与引导条（RADIUS[1]）统一，避免同为通栏提示条却一圆一直。
            .corner_radius(egui::CornerRadius::same(nfc_core::theme::RADIUS[1] as u8))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.label(RichText::new(title).strong());
                    if !detail.is_empty() {
                        ui.label(detail);
                    }
                });
            });
    }

    /// 自绘标题栏：左 logo + 应用名 + 设备下拉/状态胶囊 + 工具菜单，
    /// 右侧为主题切换 / 设置 / 最小化 / 关闭（R2 无边框自绘）。
    ///
    /// 无边框窗口原生不可拖动，故把「可点击控件之外」的空白区间做成拖拽区。
    /// 拖拽区**绝不能覆盖按钮**：egui 命中测试会把最上层的纯拖拽控件当成
    /// 按下目标，按钮会收不到点击（详见 `title_bar_drag_spans`）。
    fn title_bar(&mut self, ui: &mut Ui) {
        let paint = self.paint();
        // 可点击控件的位置：拖拽区只在这些矩形之外生成。
        // 新增标题栏控件时必须登记，否则会被拖拽区盖住、点不动。
        let mut blockers: Vec<egui::Rect> = Vec::new();
        let bar = Frame::NONE
            .fill(paint.color(paint.toolbar))
            // 顶部两角随系统窗口圆角自然收边，避免标题栏直角割裂观感。
            .corner_radius(egui::CornerRadius::same(nfc_core::theme::RADIUS[1] as u8))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    // 台阶的真正成因：ui.horizontal 的初始行高固定为 interact_size.y(24)，
                    // 而 ComboBox 默认 button_padding.y=8 会把按钮撑到 ~34 并向行底溢出。
                    // 压到 2 让所有按钮都落在 24 行内，整行文字中心线统一。
                    ui.spacing_mut().button_padding.y = 2.0;
                    // 文字在按钮内垂直居中（Button 的 atom 走 text_valign）。style 是 CoW，
                    // 只影响本 horizontal 及其子控件，不污染全局 style。
                    ui.style_mut().override_text_valign = Some(Align::Center);
                    // 左上角 logo（20px，见 `main.rs::load_title_logo`）。
                    if let Some(tex) = &self.logo {
                        ui.add(egui::Image::new(tex).max_size(egui::vec2(20.0, 20.0)));
                    }
                    ui.label(RichText::new(t("app_name")).strong().size(15.0))
                        .on_hover_text(format!(
                            "{} {} {}",
                            t("html_current_version"),
                            env!("APP_VERSION"),
                            env!("BUILDER")
                        ));
                    blockers.push(self.device_combo(ui).interact_rect);
                    self.device_status_chip(ui);
                    blockers.push(self.tools_button(ui).interact_rect);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let close = ui
                            .add_sized(
                                [32.0, 24.0],
                                egui::Button::new(RichText::new("×").size(14.0)),
                            )
                            .on_hover_text(t("html_close"));
                        blockers.push(close.interact_rect);
                        if close.clicked() {
                            self.close_requested = true;
                        }
                        // 最大化/还原（自绘方块图标）；代码顺序 close → max → min
                        // 在 right_to_left 布局下呈现为视觉上的「最小化 最大化 关闭」。
                        blockers.push(self.maximize_button(ui).interact_rect);
                        let minimize = ui
                            .add_sized(
                                [32.0, 24.0],
                                egui::Button::new(RichText::new("–").size(14.0)),
                            )
                            .on_hover_text(t("html_minimize"));
                        blockers.push(minimize.interact_rect);
                        if minimize.clicked() {
                            ui.ctx()
                                .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                        blockers.push(self.theme_toggle_button(ui).interact_rect);
                        // S16：设置只保留标题栏一个入口，工具菜单不再重复挂。
                        // 定尺寸与 close/min/theme 同高（24px）：自然高的文字钮
                        // 会比左右三个 24px 方块矮一截，右簇边缘参差（docs/02 §6.50）。
                        let settings = ui.add_sized(
                            [56.0, 24.0],
                            egui::Button::new(RichText::new(t("html_settings")).size(13.0)),
                        );
                        blockers.push(settings.interact_rect);
                        if settings.clicked() {
                            self.exec("open-settings-window", None);
                        }
                    });
                });
            })
            .response
            .rect;
        // `CLICK | DRAG` 不带 `FOCUSABLE`，不会给空白标题栏制造键盘焦点。
        for (i, span) in title_bar_drag_spans(bar, &blockers).into_iter().enumerate() {
            let drag = ui.interact(
                span,
                ui.id().with(("title_bar_drag", i)),
                Sense::CLICK | Sense::DRAG,
            );
            if drag.drag_started_by(egui::PointerButton::Primary) {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
            // 双击标题栏空白区切换最大化（Windows 桌面习惯；与最大化钮同一命令）。
            if drag.double_clicked() {
                let cur = is_maximized(ui.ctx());
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Maximized(!cur));
            }
        }
    }

    /// 标题栏主题切换钮：自绘小圆点，深 = 实心、浅 = 空心、系统 = 半实心。
    ///
    /// 用 `Painter` 画而非 `Button`：三种态里一种是「半个圆」，表情域字符
    /// （如 ☾/◐）跨平台渲染不稳定，自绘最稳。返回响应供标题栏登记可点击区。
    fn theme_toggle_button(&mut self, ui: &mut Ui) -> egui::Response {
        let paint = self.paint();
        let mode = self.theme_mode;
        // 悬停文案带上当前模式名，点之前就知道会切到哪
        let mode_key = match mode {
            ThemeMode::Dark => "html_toggle_dark_mode",
            ThemeMode::Light => "html_toggle_light_mode",
            ThemeMode::System => "html_follow_system_mode",
        };
        let tip = format!("{}（{}）", t("html_switch_theme"), t(mode_key));
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(32.0, 24.0), egui::Sense::click());
        let c = rect.center();
        let fg = paint.color(paint.text);
        let painter = ui.painter();
        match mode {
            ThemeMode::Dark => {
                painter.circle_filled(c, 7.0, fg);
            }
            ThemeMode::Light => {
                painter.circle_stroke(c, 7.0, egui::Stroke::new(1.5, fg));
            }
            ThemeMode::System => {
                // 左半实心 + 全圈描边，示意「跟随」
                let left = egui::Rect::from_min_size(
                    rect.min,
                    egui::vec2(rect.width() / 2.0, rect.height()),
                );
                painter.with_clip_rect(left).circle_filled(c, 7.0, fg);
                painter.circle_stroke(c, 7.0, egui::Stroke::new(1.5, fg));
            }
        }
        let resp = resp.on_hover_text(tip);
        if resp.clicked() {
            self.cycle_theme();
        }
        resp
    }

    /// 标题栏最大化 / 还原钮。自绘方块图标（最大化=单框、还原=前后双框），
    /// 不依赖系统字体的 ❐/□ 字形（跨平台字体覆盖不稳，与主题小圆钮同一思路）。
    /// 点击发 `ViewportCommand::Maximized`，当前态读 winit 回传的视口信息。
    fn maximize_button(&self, ui: &mut Ui) -> egui::Response {
        let paint = self.paint();
        let maximized = is_maximized(ui.ctx());
        // 与 close/min/theme 同为 32×24（此前 30×26 比兄弟控件高 2px，右簇不齐）
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(32.0, 24.0), egui::Sense::click());
        let painter = ui.painter();
        let stroke = egui::Stroke::new(1.5, paint.color(paint.text));
        if maximized {
            // 还原态：左上后框 + 右下前框（前框先垫底色遮住后框重叠段）。
            let back =
                egui::Rect::from_min_size(rect.min + egui::vec2(7.0, 3.0), egui::vec2(12.0, 12.0));
            let front =
                egui::Rect::from_min_size(rect.min + egui::vec2(4.0, 6.0), egui::vec2(12.0, 12.0));
            painter.rect_stroke(
                back,
                egui::CornerRadius::same(2u8),
                stroke,
                egui::StrokeKind::Inside,
            );
            painter.rect_filled(front, 2.0, paint.color(paint.surface));
            painter.rect_stroke(
                front,
                egui::CornerRadius::same(2u8),
                stroke,
                egui::StrokeKind::Inside,
            );
        } else {
            let square = egui::Rect::from_min_size(
                rect.center() - egui::vec2(6.0, 6.0),
                egui::vec2(12.0, 12.0),
            );
            painter.rect_stroke(
                square,
                egui::CornerRadius::same(2u8),
                stroke,
                egui::StrokeKind::Inside,
            );
        }
        let resp = resp.on_hover_text(t(if maximized {
            "html_restore"
        } else {
            "html_maximize"
        }));
        if resp.clicked() {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
        }
        resp
    }

    /// 主题三态循环：深 → 浅 → 系统 → 深（标题栏小圆钮用）。
    pub fn cycle_theme(&mut self) {
        self.theme_mode = match self.theme_mode {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::System,
            ThemeMode::System => ThemeMode::Dark,
        };
    }

    /// 设备下拉。R5 连接中禁用。返回按钮响应，供标题栏登记可点击区。
    fn device_combo(&mut self, ui: &mut Ui) -> egui::Response {
        // ComboBox 的闭包借用 `self` 时，`self.state` 已被不可变借用，
        // 故先把要用的数据取到局部变量。
        let devices = self.state.device_list.clone();
        let current = self.state.current_device.clone();
        let mut picked: Option<String> = None;
        // R5：连接中禁用整个下拉（不只是清空列表）。
        // 用 `add_enabled_ui` 而非 `add_enabled`：后者要求闭包本身是一个
        // `Widget`——`ComboBox::show_ui` 返回的是 `InnerResponse`，两者不兼容。
        let resp = ui
            .add_enabled_ui(!self.connecting_now(), |ui| {
                egui::ComboBox::from_id_salt("usb-port")
                    .width(220.0)
                    // width 只是最小宽：长设备名会把按钮撑宽、挤爆标题栏，
                    // truncate 锁死在 220 内（全名在弹开列表里可见）。
                    .truncate()
                    .selected_text(
                        current
                            .as_deref()
                            .map(|d| d.replace(DEVICE_PREFIX, ""))
                            .filter(|s| !s.is_empty() && s != DEVICE_NONE)
                            .unwrap_or_else(|| t("html_choose_device")),
                    )
                    .show_ui(ui, |ui| {
                        for dev in &devices {
                            // 对标 index.js:79 的
                            // `v.replace(mainProcess.devicePrefix, "")`
                            // ——是**子串**替换而非前缀剥离。
                            let label = dev.replace(DEVICE_PREFIX, "");
                            if ui
                                .selectable_label(current.as_deref() == Some(dev.as_str()), label)
                                .clicked()
                            {
                                picked = Some(dev.clone());
                            }
                        }
                    })
                    .response
            })
            .inner;
        // 闭包结束后借用释放，才可再可变借用 self。
        if let Some(dev) = picked {
            self.exec("conn-usb-devices", Some(dev));
        }
        resp
    }

    /// 工具按钮 + 下拉菜单（`index.html:25-36` 的 `.tools-list`）。
    ///
    /// **刻意偏离**：原版菜单只有 5 项（`index.html:31-35`），而 settings
    /// 的入口按钮在 `index.html:38-40` 被**注释掉了**——即原版的
    /// `createSettingsWindow` / `settings.html` / `open-settings-window`
    /// 三个部分都实现好了却从主窗口进不去。此处把 settings 作为第 6 项
    /// 挂在菜单末尾，否则 S9 实现的 settings 面板是死代码。
    /// 登记于 docs/02 §6.6。
    ///
    /// 用 `ComboBox` 承载而非自绘：它自带「点外面自动收起」，与原版
    /// `dropdown-menu` 的行为一致，省掉手写开关逻辑。
    ///
    /// 返回按钮响应，供标题栏登记可点击区。
    fn tools_button(&mut self, ui: &mut Ui) -> egui::Response {
        /// 菜单项（action, i18n key）。S16：恢复原版 5 项；设置入口改由标题栏承担。
        /// P2-9：新增「卡历史档案」（registry.json 可查表）。
        const ITEMS: [(&str, &str); 6] = [
            ("open-history-keys", "html_edit_history_key"),
            ("open-dump-editor", "html_sector_editor"),
            ("open-dump-comparator", "html_dump_comparator"),
            ("dump-history", "html_dump_history"),
            ("open-card-registry", "html_card_registry_title"),
            ("open-about", "html_about"),
        ];

        // S15：文字 + ComboBox 自带箭头，替掉表情符号 🛠（跨平台渲染漂移）
        egui::ComboBox::from_id_salt("tools-menu")
            .selected_text(RichText::new(t("html_tools")))
            .show_ui(ui, |ui| {
                for (action, key) in ITEMS {
                    if ui.selectable_label(false, t(key)).clicked() {
                        self.exec(action, None);
                    }
                }
            })
            .response
    }

    /// S16：设备状态胶囊。合并原来独立的设备状态条，避免“下拉 + 状态条”两处重复。
    fn device_status_chip(&self, ui: &mut Ui) {
        let paint = self.paint();
        let dot = paint.device_dot(self.state.device_state);
        let text = match self.state.device_state {
            DeviceState::None => t("html_no_device"),
            DeviceState::Connecting => t("html_device_connecting"),
            DeviceState::Connected => t("html_device_connected"),
            DeviceState::Failed => t("html_device_failed"),
        };
        // 裸 `ui.horizontal` 是 scope：子 Ui 的 available_rect 从行顶开始、不参与
        // 父行的 cross_align 居中，会让胶囊比两侧 ComboBox 高一截。改用固定高度的
        // 容器走 next_space，外框才会按父行 cross_align 居中；宽度给 0 即可——
        // cursor 按 widget_rect 推进、Label 是 Extend 模式（main_wrap=false），
        // 内容自然撑开，无需硬编码宽度。
        let chip_h = ui.spacing().interact_size.y;
        let inner = ui.allocate_ui_with_layout(
            egui::vec2(0.0, chip_h),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.colored_label(dot, RichText::new("●").size(10.0));
                ui.label(RichText::new(&text).size(12.0));
            },
        );
        // 引导文案上移（用户反馈）：未连接/失败时胶囊悬停即见完整引导，
        // 工作台空态不再重复占用一整行（见 workbench::card_context）。
        let tip = match self.state.device_state {
            DeviceState::None | DeviceState::Failed => t("html_card_none_hint_not_connected"),
            _ => text.clone(),
        };
        inner.response.on_hover_text(tip);
    }

    /// 右下角自绘拖拽抓角：`with_decorations(false)` 后部分平台原生边缘
    /// 热区难以命中，这里给一个常驻可见的缩放兜底——按住拖动即改窗口
    /// 尺寸（`ViewportCommand::InnerSize`），钳制在最小尺寸与合理上限之间。
    fn resize_grip(&mut self, ui: &mut Ui) {
        // 最大化时窗口尺寸由系统接管，抓角不再调窗（拖了也会被平台还原）。
        if is_maximized(ui.ctx()) {
            return;
        }
        let min = egui::vec2(crate::WIN_MIN_W, crate::WIN_MIN_H);
        let max = egui::vec2(3840.0, 2160.0);
        egui::Area::new(egui::Id::new("resize-grip"))
            .order(egui::Order::Foreground)
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::Vec2::ZERO)
            .show(ui.ctx(), |ui| {
                let (rect, resp) =
                    ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::drag());
                if resp.hovered() || resp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeNwSe);
                }
                let cur = ui
                    .ctx()
                    .input(|i| i.viewport().inner_rect.map(|r| r.size()))
                    .unwrap_or_else(|| ui.ctx().input(|i| i.viewport_rect()).size());
                if resp.drag_started() {
                    self.resize_drag = Some((resp.interact_pointer_pos().unwrap_or_default(), cur));
                }
                if resp.drag_stopped() {
                    self.resize_drag = None;
                }
                if resp.dragged() {
                    if let Some((start, size)) = self.resize_drag {
                        if let Some(pos) = resp.interact_pointer_pos() {
                            let new = (size + (pos - start)).clamp(min, max);
                            ui.ctx()
                                .send_viewport_cmd(egui::ViewportCommand::InnerSize(new));
                        }
                    }
                }
                // 双斜线 grip：次级色常显，悬停/拖动提亮为主文字色。
                let paint = self.paint();
                let c = if resp.hovered() || resp.dragged() {
                    paint.color(paint.text)
                } else {
                    paint.color(paint.text_secondary)
                };
                let st = egui::Stroke::new(1.5, c);
                let rb = rect.right_bottom();
                ui.painter()
                    .line_segment([rb - egui::vec2(4.0, 12.0), rb - egui::vec2(12.0, 4.0)], st);
                ui.painter()
                    .line_segment([rb - egui::vec2(4.0, 7.0), rb - egui::vec2(7.0, 4.0)], st);
            });
    }

    /// S15：冷启动引导。未连接设备时展示一次「请先选择设备并连接」+
    /// 「刷新设备列表」按钮；点掉按钮或设备连上后即收起，且不会重复弹出。
    pub fn maybe_cold_start_guidance(&mut self) {
        let none = matches!(self.state.device_state, DeviceState::None);
        // 冷启动引导的唯一标记：按钮动作是 `scan-usb-devices`
        let is_cold_hint = self
            .guidance
            .as_ref()
            .is_some_and(|(_, btns)| btns.iter().any(|(a, _, _)| *a == "scan-usb-devices"));
        if is_cold_hint && !none {
            self.guidance = None;
            self.cold_guided = true;
            return;
        }
        if none && !self.cold_guided {
            self.cold_guided = true;
            self.guidance = Some((
                t("html_guidance_connect_first"),
                vec![("scan-usb-devices", t("html_refresh_device_list"), None)],
            ));
        }
    }

    /// 引导条（`index.js:52-63`）。S16：改为可换行卡片，避免窄窗口溢出。
    fn guidance_bar(&mut self, ui: &mut Ui) {
        let paint = self.paint();
        let Some((text, buttons)) = self.guidance.clone() else {
            return;
        };
        Frame::NONE
            .fill(paint.color(paint.surface2))
            .corner_radius(egui::CornerRadius::same(nfc_core::theme::RADIUS[1] as u8))
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(text).size(nfc_core::theme::FONT_SIZE[1]));
                    for (action, label, arg) in buttons {
                        if ui.button(label).clicked() {
                            self.exec(action, arg.clone());
                            self.guidance = None;
                        }
                    }
                });
            });
    }
}

impl eframe::App for NfcApp {
    /// eframe 0.36 的 `App::ui` 拿到的是根 `Ui`（不是 `Context`），
    /// 绘制主窗口；而面板这类浮层要另拿 `Context`，故走 `logic` 这个钩子。
    ///
    /// **注意顺序**：eframe 在 `update` 里先调 `logic` 再调 `ui`
    /// （`epi_integration.rs` 里两个 `profiling::scope!` 的顺序），
    /// 与旧注释写的相反。更要紧的是窗被**最小化或遮挡**时 eframe 走
    /// `update_logic_only`，**只调 `logic`、根本不调 `ui`**——
    /// 所以每帧推进（`tick`：pump 子进程输出 / 收文件框结果 / 弹挂起的保存框 /
    /// 推进计时器与热插拔轮询）必须放在 `logic` 里；放在 `draw`（即 `ui`）里
    /// 的后果是用户一最小化，子进程输出就没人排空，进程变僵尸、进度条冻结。
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.logic_body(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: f32, right: f32) -> egui::Rect {
        egui::Rect::from_min_max(egui::pos2(left, 0.0), egui::pos2(right, 30.0))
    }

    #[test]
    fn drag_spans_without_blockers() {
        let spans = title_bar_drag_spans(rect(0.0, 100.0), &[]);
        assert_eq!(spans, vec![rect(0.0, 100.0)]);
    }

    #[test]
    fn drag_spans_split_around_controls() {
        let spans = title_bar_drag_spans(rect(0.0, 100.0), &[rect(10.0, 20.0), rect(30.0, 40.0)]);
        assert_eq!(
            spans,
            vec![rect(0.0, 10.0), rect(20.0, 30.0), rect(40.0, 100.0)]
        );
    }

    #[test]
    fn drag_spans_merge_overlaps_and_clamp() {
        let spans = title_bar_drag_spans(
            rect(0.0, 100.0),
            &[rect(-10.0, 20.0), rect(15.0, 35.0), rect(110.0, 130.0)],
        );
        assert_eq!(spans, vec![rect(35.0, 100.0)]);
    }
}
