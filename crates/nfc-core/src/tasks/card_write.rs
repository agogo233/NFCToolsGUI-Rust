//! 写卡类任务。对标 `command.js:107-146`（`write-IC` / `format-card`）与
//! `command.js:185-241`（`write-ufuid-uid` / `lock-ufuid`）。
//!
//! 偏离登记见 docs/02 §6。
//!
//! 三类写卡工具（`nfc-mfclassic` / `nfc-mfsetuid` / `nfc-mflock`）经核实
//! **完全不解析 stdout**，只按退出码判定（见 docs/04 §2），故本模块只负责：
//! 参数拼装、危险确认、block0 读取与校验、结果文案。运行编排在 S11 接 `ToolRunner`。
//!
//! S18 新增：卡数据体检摘要（`dumpcheck`）、CUID 空卡密钥文件、手输卡号写
//! UFUID（`clean_uid_input` / `uid_to_block0`，对标上游 Tauri `commands.rs`）、
//! 全加密爆破 `mfcuk` 的参数与 mfcuk 输出解析。

use std::path::{Path, PathBuf};

use crate::dialogs::{DialogProvider, FileFilter, OpenDialogRequest};
use crate::i18n;
use crate::model::dumpcheck;
use crate::paths::Paths;
use crate::state::{AppState, Event};

/// `nfc-mfclassic` 子命令。
pub const MFCLASSIC_WRITE: &str = "w";
pub const MFCLASSIC_FORMAT: &str = "f";

/// 写卡前的处置结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PrepareOutcome {
    /// 可以执行写卡，携带已解析的 dump 路径。
    ///
    /// 路径必须随结果返回：`write-IC` 选了哪个文件是执行阶段的唯一输入，
    /// 丢弃它等于让调用方无从构造 `nfc-mfclassic` 的第 4 个参数。
    Ready(PathBuf),
    /// 可以执行，且无需选文件（`lock-ufuid` / `format-card`）。
    ReadyNoFile,
    /// 用户取消（关闭确认框 / 关闭文件选择框）
    Cancelled,
    /// 出错并已落日志，应 `printExitLog(1)`
    Failed { reason: WriteFailure },
}

/// 写卡准备阶段的失败原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteFailure {
    /// 转储文件读取失败，对标 `command.js:194`
    ReadFailed,
    /// 转储文件不足 16 字节，读不出完整 block0，对标 `command.js:200`
    TooShort,
    /// 转储文件大小非 64 字节倍数（P0 预检，docs/02 §6）：mfclassic 必然失败，
    /// 提前拦下省一次 B6 确认 + 备份读卡。
    BadLayout,
    /// 用户确认时展示的 block0 与执行前重读到的 block0 不一致（审计批次安全闸）。
    SourceChanged,
}

impl WriteFailure {
    /// 对应 i18n key。
    pub fn i18n_key(self) -> &'static str {
        match self {
            WriteFailure::ReadFailed => "log_msg_read_dump_file_failed",
            WriteFailure::TooShort => "log_msg_dump_file_too_short",
            WriteFailure::BadLayout => "log_msg_dump_file_bad_layout",
            WriteFailure::SourceChanged => "log_msg_write_uid_source_changed",
        }
    }
}

/// 卡号标识归一化（P0 交叉核对，docs/02 §6）：任取 UID / block0 hex 的前 8 位
/// （4 字节），小写。7 字节卡号取 4 字节前缀（与档案条显示一致）；引擎写卡
/// 硬闸按同一口径比对（见 [`uid_gate`]）。
pub fn uid_cmp_hex(uid_or_block0: &str) -> String {
    uid_or_block0
        .chars()
        .take(8)
        .collect::<String>()
        .to_lowercase()
}

/// 写卡硬闸的卡号判据（P0-A，docs/02 §6）：取 block0 hex 前 4 字节（8 位
/// hex，小写）。普通写卡 `w` **跳过 block0**——厂商字节（bytes 4..16）根本
/// 不会写进卡片，因此只比卡号、不比整个 block0：用户改了厂商字节不应被误拦。
/// 与 `nfc-mfclassic` 自带的 UID 校验（keyfile 前 4 字节 vs 当前卡）同口径。
///
/// 前 8 字符不足 8 位或含非 hex 字符（读卡未成 / 备份残缺）时返回 `None`，
/// 调用方一律**中止写卡**（fail-safe，而非跳过校验继续写）。
pub fn uid_gate(block0_hex: &str) -> Option<String> {
    let head: String = block0_hex.chars().take(8).collect();
    (head.len() == 8 && head.chars().all(|c| c.is_ascii_hexdigit())).then(|| head.to_lowercase())
}

/// 手机/手环的 block0 缓存是否仍与当前卡身份一致。
///
/// `current_uid` 为 `None`（尚未读卡）时不额外拦：此时缓存只能来自本会话的
/// 读卡号动作，危险由“未读卡”提示承担；已知卡号但 block0 来自另一张卡时，
/// 写 UID / 写数据扇区必须中止。
pub fn block0_matches_current_uid(state: &AppState, block0_hex: &str) -> bool {
    state
        .current_uid
        .as_ref()
        .is_none_or(|uid| uid == &uid_cmp_hex(block0_hex))
}

/// 写卡源文件预检（P0，docs/02 §6）：非文件 / 空 / 非 64 倍数 → 对应失败原因。
/// 成功（可继续写卡）返回 `None`。
pub fn dump_file_failure(path: &Path) -> Option<WriteFailure> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Some(WriteFailure::ReadFailed);
    };
    if !meta.is_file() || meta.len() == 0 {
        return Some(WriteFailure::ReadFailed);
    }
    if meta.len() % 64 != 0 {
        return Some(WriteFailure::BadLayout);
    }
    None
}

/// 读取 dump 的 block0 并转大写 hex，对标 `command.js:193-196`。
///
/// 原版 `fs.readFileSync(p).subarray(0, 16).toString("hex").toUpperCase()`：
/// 不足 16 字节时 `subarray` 静默截短，随后靠 `length !== 32` 拦下。
/// 此处直接 `min(16)` 取值，长度校验交给调用方，与原版等价。
pub fn read_block0_hex(path: &Path) -> std::io::Result<String> {
    let data = std::fs::read(path)?;
    let n = data.len().min(16);
    Ok(crate::model::hex::hex_encode_upper(&data[..n]))
}

/// block0 是否足够写 UFUID（需满 16 字节 = 32 hex，且全为 hex 字符）。
///
/// 显式校验字符集：`read_block0_hex` 的输出天然是 ASCII hex，但调用方的
/// 后续用法（`uid_prefix` 取前 8 位）靠该不变量成立，此处让它在函数内
/// 自证，换数据源时不会静默失效。
pub fn block0_is_valid(hex: &str) -> bool {
    hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 从 block0 hex 取前 8 位（UID 段），供事件条展示与 CUID 密钥文件用。
///
/// 用 `get` 而非下标切片：长度不足时退化为整串，不因字节边界 panic。
/// `block0_is_valid` 通过时此函数恒返回前 8 位。
pub fn uid_prefix(hex: &str) -> &str {
    hex.get(..8).unwrap_or(hex)
}

/// 危险确认框的通用构造，对标 `command.js:111-116` / `command.js:214-219`。
pub fn danger_request(message_key: &str) -> crate::dialogs::ConfirmRequest {
    crate::dialogs::ConfirmRequest {
        title: i18n::t("dialog_title_danger_operation"),
        message: i18n::t(message_key),
    }
}

/// `write-IC` 的危险确认框，`command.js:112`。
pub fn write_dump_confirm() -> crate::dialogs::ConfirmRequest {
    danger_request("dialog_msg_confirm_write_dump")
}

/// `lock-ufuid` 的危险确认框，`command.js:222`。
pub fn lock_confirm() -> crate::dialogs::ConfirmRequest {
    danger_request("dialog_msg_card_will_be_locked")
}

/// `write-ufuid-uid` 的危险确认框，`command.js:212-214`：**正文拼接 block0 hex**。
pub fn write_uid_confirm(block0_hex: &str) -> crate::dialogs::ConfirmRequest {
    crate::dialogs::ConfirmRequest {
        title: i18n::t("dialog_title_danger_operation"),
        message: format!("{}{}", i18n::t("dialog_msg_confirm_write_uid"), block0_hex),
    }
}

/// 选 dump 文件的对话框，`command.js:130-138`。
pub fn open_dump_request(dumps_dir: &Path) -> OpenDialogRequest {
    OpenDialogRequest {
        title: i18n::t("dialog_title_choose_dump_need_to_write"),
        default_path: dumps_dir.to_path_buf(),
        button_label: i18n::t("dialog_button_open"),
        filters: vec![FileFilter {
            name: i18n::t("file_type_dump"),
            extensions: vec!["dump".to_string(), "mfd".to_string()],
        }],
        message: i18n::t("dialog_msg_choose_dump_file"),
    }
}

/// 解析 `write-IC` 传入的 dumpId：绝对路径直接用，相对路径拼到 `dumpfiles/`。
///
/// 对标 `command.js:127`：`path.isAbsolute(dumpId) ? dumpId : path.join(dumpsFolder, dumpId)`。
pub fn resolve_dump_id(dump_id: &str, dumps_dir: &Path) -> PathBuf {
    let p = Path::new(dump_id);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        dumps_dir.join(dump_id)
    }
}

/// `nfc-mfclassic <sub> A u <src> <dst>` 的公共拼装逻辑。
fn mfclassic_args(sub: &str, src: &Path, dst: &Path) -> Vec<String> {
    // 五个位置参数：子命令、鉴权键、卡号模式、源 dump、keyfile。
    // **不加**原版 `command.js` 末尾的 `f`（force）：C 工具自带「keyfile 卡号
    // vs 当前卡卡号」校验（前 4 字节），force 会关掉它、卡号不符也照写
    // （docs/02 §6.55 P0-D）。去掉后写卡 / 格式化 / phw 写回 / CUID 在两段
    // 间隙换卡时由 C 工具层直接中止，与引擎 P0 硬闸形成双保险。
    vec![
        sub.to_string(),
        "A".to_string(),
        "u".to_string(),
        src.display().to_string(),
        dst.display().to_string(),
    ]
}

/// `nfc-mfclassic w A u <src> <temp>`（无 force，见 [`mfclassic_args`]），
/// 对标 `command.js:117`（原版的 `f` 已按 §6.55 移除）。
///
/// 五个参数分别是：子命令、鉴权键、卡号模式、源 dump、keyfile（备份卡）。
pub fn mfclassic_write_args(src: &Path, temp: &Path) -> Vec<String> {
    mfclassic_args(MFCLASSIC_WRITE, src, temp)
}

/// `nfc-mfclassic f A u <temp> <temp>`（无 force），对标 `command.js:145`。
///
/// 源与目标同为 `temp.mfd`——先读出当前卡内容到 temp，再把 temp 写回去。
pub fn mfclassic_format_args(temp: &Path) -> Vec<String> {
    mfclassic_args(MFCLASSIC_FORMAT, temp, temp)
}

/// `nfc-mfsetuid -q <block0_hex>`，对标 `command.js:220`。
pub fn mfsetuid_args(block0_hex: &str) -> Vec<String> {
    vec!["-q".to_string(), block0_hex.to_string()]
}

/// `nfc-mflock -q`，对标 `command.js:231`。无额外参数。
pub fn mflock_args() -> Vec<String> {
    vec!["-q".to_string()]
}

/// 把准备阶段的失败落进日志，对标 `command.js:195` / `command.js:201`。
pub fn report_failure(state: &mut AppState, reason: WriteFailure) {
    state.apply(Event::Log(format!("\n\n{}\n", i18n::t(reason.i18n_key()))));
}

/// `write-IC` 的完整准备流程：选文件 → 危险确认。
///
/// 对标 `command.js:108-140`。`dump_id` 为 `Some` 时跳过文件选择框（原版从
/// `dump-saved` 引导按钮带参调用），`None` 则弹框。
pub fn prepare_write(
    paths: &Paths,
    dump_id: Option<&str>,
    dialog: &mut dyn DialogProvider,
) -> PrepareOutcome {
    let chosen = match dump_id {
        Some(id) => resolve_dump_id(id, &paths.dumpfiles_dir()),
        None => match dialog.show_open_dialog(&open_dump_request(&paths.dumpfiles_dir())) {
            Some(p) => p,
            None => return PrepareOutcome::Cancelled,
        },
    };
    if dialog.confirm_danger(&write_dump_confirm()) {
        PrepareOutcome::Ready(chosen)
    } else {
        PrepareOutcome::Cancelled
    }
}

/// `write-ufuid-uid` 的完整准备流程：选文件 → 读 block0 → 校验 → 危险确认。
///
/// 对标 `command.js:186-222`。返回 `Ok(hex)` 表示可执行 `nfc-mfsetuid`。
pub fn prepare_write_uid(
    state: &mut AppState,
    paths: &Paths,
    dialog: &mut dyn DialogProvider,
    dump_path: Option<PathBuf>,
    expected_block0: Option<&str>,
) -> Result<String, PrepareOutcome> {
    // 文件框默认落在 dumpfiles 目录（dump 的存放处），而非进程 CWD——
    // 后者取决于启动方式，用户得自己翻目录树才能找到自己的卡。
    let path = match dump_path
        .or_else(|| dialog.show_open_dialog(&open_dump_request(&paths.dumpfiles_dir())))
    {
        Some(p) => p,
        None => return Err(PrepareOutcome::Cancelled),
    };
    let hex = match read_block0_hex(&path) {
        Ok(h) => h,
        Err(_) => {
            report_failure(state, WriteFailure::ReadFailed);
            return Err(PrepareOutcome::Failed {
                reason: WriteFailure::ReadFailed,
            });
        }
    };
    if !block0_is_valid(&hex) {
        report_failure(state, WriteFailure::TooShort);
        return Err(PrepareOutcome::Failed {
            reason: WriteFailure::TooShort,
        });
    }
    if expected_block0.is_some_and(|expected| !expected.eq_ignore_ascii_case(&hex)) {
        // 用户在确认框里看到的是旧文件内容；源文件在确认后被替换时，
        // 必须中止并让用户重新选择 / 重新确认。
        report_failure(state, WriteFailure::SourceChanged);
        return Err(PrepareOutcome::Failed {
            reason: WriteFailure::SourceChanged,
        });
    }
    if dialog.confirm_danger(&write_uid_confirm(&hex)) {
        Ok(hex)
    } else {
        Err(PrepareOutcome::Cancelled)
    }
}

/// `lock-ufuid` 的准备流程：只有危险确认。
pub fn prepare_lock(dialog: &mut dyn DialogProvider) -> PrepareOutcome {
    if dialog.confirm_danger(&lock_confirm()) {
        PrepareOutcome::ReadyNoFile
    } else {
        PrepareOutcome::Cancelled
    }
}

/// `format-card` 的准备流程：只有危险确认（S17 新增，原版无确认框）。
///
/// 对标 `command.js:144-149`。确认后返回 `ReadyNoFile`（无需选文件）。
pub fn prepare_format(dialog: &mut dyn DialogProvider) -> PrepareOutcome {
    if dialog.confirm_danger(&format_confirm()) {
        PrepareOutcome::ReadyNoFile
    } else {
        PrepareOutcome::Cancelled
    }
}

/// `format-card` 的危险确认框（S17 新增，原版无）。
pub fn format_confirm() -> crate::dialogs::ConfirmRequest {
    danger_request("dialog_msg_confirm_format_card")
}

/// 写卡后的结果文案，对标 `command.js:121`（`code === 0` 判成败）。
pub fn report_write_result(state: &mut AppState, code: Option<i32>) {
    let key = if code == Some(0) {
        "log_msg_write_success"
    } else {
        "log_msg_write_failed"
    };
    state.apply(Event::Log(format!("\n\n{}\n", i18n::t(key))));
}

// ─────────────────────── S18：体检摘要 / CUID / 手输卡号 / mfcuk ───────────────────────

/// 读一个 dump 文件做体检，返回**问题行**（`write-IC` / `cuid-write` 的
/// 确认框正文追加用）。文件不可读 / 结构不合法时返回空（确认框保持原样）；
/// 完全干净也返回空（不追加「未发现问题」噪音，问题才提示）。
pub fn dump_check_lines(path: &Path) -> Vec<String> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(sectors) = crate::model::dump::to_sector_lines(&bytes) else {
        return Vec::new();
    };
    dumpcheck::problem_lines(&sectors)
}

/// CUID 空卡密钥文件（对标 MifareOneTool `S50(uid)` + `Wipe`，
/// `ClassMifareS50.cs:170-207/336-345`）：1024B 全默认密钥，block0 =
/// 卡号 + BCC + Fudan 厂商字节。`uid_hex` 为 8 位 hex（4 字节 UID）。
///
/// `nfc-mfclassic` 的 keyfile 机制只读前 4 字节选卡（UID），密钥段取
/// 默认全 FF——恰好匹配出厂 CUID 卡（全 FF 密钥、`ff078069` 访问位）。
pub fn cuid_keyfile_bytes(uid_hex: &str) -> Option<Vec<u8>> {
    let uid = hex4(uid_hex)?;
    let mut out = vec![0u8; 1024];
    out[0..4].copy_from_slice(&uid);
    out[4] = uid[0] ^ uid[1] ^ uid[2] ^ uid[3];
    // Fudan 厂商段：08 04 00 + "bcdEfghi"
    out[5..16].copy_from_slice(&[
        0x08, 0x04, 0x00, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    ]);
    for s in 0..16 {
        let t = s * 64 + 48;
        out[t..t + 6].copy_from_slice(&[0xff; 6]);
        out[t + 6..t + 10].copy_from_slice(&[0xff, 0x07, 0x80, 0x69]);
        out[t + 10..t + 16].copy_from_slice(&[0xff; 6]);
    }
    Some(out)
}

/// 取 8 位 hex → 4 字节。非法返回 `None`。
fn hex4(s: &str) -> Option<[u8; 4]> {
    let b = crate::model::hex::hex_decode(s.trim()).ok()?;
    if b.len() != 4 {
        return None;
    }
    Some([b[0], b[1], b[2], b[3]])
}

/// `cuid-write` 的第二段参数：`nfc-mfclassic W A u <src> <cuidkey>`
/// （大写 W = 解锁写，keyfile 用 CUID 空卡；无 force，§6.55）。
pub fn cuid_write_args(src: &Path, keyfile: &Path) -> Vec<String> {
    vec![
        "W".to_string(),
        "A".to_string(),
        "u".to_string(),
        src.display().to_string(),
        keyfile.display().to_string(),
    ]
}

/// 手输卡号清洗（对标上游 Tauri `clean_uid_input`）：剥分隔符，
/// 只接受 8 位（UID）或 32 位（完整 0 块）hex，输出大写。
pub fn clean_uid_input(text: &str) -> Option<String> {
    let trimmed: String = text
        .chars()
        .filter(|&c| !matches!(c, ' ' | '\t' | '\r' | '\n' | ':' | '-' | '_' | '.'))
        .collect();
    if trimmed.is_empty()
        || !trimmed.chars().all(|c| c.is_ascii_hexdigit())
        || !(trimmed.len() == 8 || trimmed.len() == 32)
    {
        return None;
    }
    Some(trimmed.to_uppercase())
}

/// 8 位 UID → 完整 32 位 0 块（对标上游 Tauri `uid_to_block0`）：
/// UID(4) + BCC(1) + SAK/ATQA(08 04 00) + 8 字节补零。
pub fn uid_to_block0(uid: &str) -> String {
    let b = hex4(uid).unwrap_or([0u8; 4]);
    let bcc = b[0] ^ b[1] ^ b[2] ^ b[3];
    let mut s = crate::model::hex::hex_encode_upper(&b);
    s.push_str(&crate::model::hex::hex_encode_upper(&[
        bcc, 0x08, 0x04, 0x00,
    ]));
    s.push_str("0000000000000000");
    s
}

/// 手输 0 块写入 UFUID 的确认正文（`write-ufuid-uid` 同构，BCC 不自洽时
/// 追加「将强制执行写入」警示）。
pub fn input_uid_confirm(block0_hex: &str, force_bcc: bool) -> crate::dialogs::ConfirmRequest {
    let mut message = format!("{}{}", i18n::t("dialog_msg_confirm_write_uid"), block0_hex);
    if force_bcc {
        message.push('\n');
        message.push_str(&i18n::t("log_msg_bcc_force"));
    }
    crate::dialogs::ConfirmRequest {
        title: i18n::t("dialog_title_danger_operation"),
        message,
    }
}

/// `run-mfcuk` 的参数。取 MifareOneTool `buttonMfcuk` 的组合
/// （`-v 3 -C -R -1 -s 250 -S 250`：全扇区采集 + 爆破，verbose 3）。
pub const MFCUK_ARGS: &[&str] = &["-v", "3", "-C", "-R", "-1", "-s", "250", "-S", "250"];

/// `run-mfcuk` 的启动参数（`MFCUK_ARGS` 的所有权版本）。
pub fn mfcuk_args() -> Vec<String> {
    MFCUK_ARGS.iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每个测试**只删自己那一个**目录。
    ///
    /// 不能用「共享 Vec + drop 时 drain 全部」的写法：libtest 默认多线程并行，
    /// 任一测试结束就会连带删掉其他正在使用中的目录，导致随机失败。
    struct TempGuard(PathBuf);

    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 目录名带测试名 + 进程 id，同一进程内不会撞名。
    fn tempdir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("nfc-s6-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    // ---------------------------------------------------------- 参数拼装

    #[test]
    fn mfclassic_write_args_five_tokens_without_force() {
        let a = mfclassic_write_args(Path::new("/d/in.mfd"), Path::new("/d/temp.mfd"));
        assert_eq!(a.len(), 5, "无 force：C 工具层卡号校验生效（§6.55 P0-D）");
        assert_eq!(a, vec!["w", "A", "u", "/d/in.mfd", "/d/temp.mfd"]);
    }

    #[test]
    fn mfclassic_format_args_use_temp_twice() {
        let a = mfclassic_format_args(Path::new("/d/temp.mfd"));
        assert_eq!(a, vec!["f", "A", "u", "/d/temp.mfd", "/d/temp.mfd"]);
        // 源与目标同路径
        assert_eq!(a[3], a[4]);
    }

    #[test]
    fn mfsetuid_and_mflock_args() {
        assert_eq!(
            mfsetuid_args("AABBCCDDEEFF0011223344556677"),
            vec!["-q", "AABBCCDDEEFF0011223344556677"]
        );
        assert_eq!(mflock_args(), vec!["-q"]);
    }

    #[test]
    fn resolve_dump_id_handles_absolute_and_relative() {
        let dir = Path::new("/data/dumpfiles");
        assert_eq!(
            resolve_dump_id("/abs/x.mfd", dir),
            PathBuf::from("/abs/x.mfd")
        );
        assert_eq!(
            resolve_dump_id("x.mfd", dir),
            PathBuf::from("/data/dumpfiles/x.mfd")
        );
        assert_eq!(
            resolve_dump_id("sub/x.mfd", dir),
            PathBuf::from("/data/dumpfiles/sub/x.mfd")
        );
    }

    // ---------------------------------------------------------- block0

    #[test]
    fn read_block0_hex_is_uppercase_and_16_bytes() {
        let dir = tempdir("block0");
        let _guard = TempGuard(dir.clone());
        let p = dir.join("a.mfd");
        let mut data = vec![0xab; 32];
        data[15] = 0xcd;
        std::fs::write(&p, &data).unwrap();
        let hex = read_block0_hex(&p).unwrap();
        assert_eq!(hex, "ABABABABABABABABABABABABABABABCD");
        assert_eq!(hex.len(), 32);
        assert!(block0_is_valid(&hex));
    }

    #[test]
    fn read_block0_hex_truncates_short_file_but_is_invalid() {
        let dir = tempdir("short");
        let _guard = TempGuard(dir.clone());
        let p = dir.join("s.mfd");
        std::fs::write(&p, [0xab; 10]).unwrap();
        let hex = read_block0_hex(&p).unwrap();
        assert_eq!(hex.len(), 20, "10 字节 → 20 hex");
        assert!(!block0_is_valid(&hex), "不足 16 字节应判无效");
    }

    #[test]
    fn read_block0_hex_missing_file_errors() {
        let dir = tempdir("nofile");
        let _guard = TempGuard(dir.clone());
        assert!(read_block0_hex(&dir.join("nope.mfd")).is_err());
    }

    #[test]
    fn block0_is_valid_rejects_wrong_lengths() {
        assert!(!block0_is_valid(""));
        assert!(!block0_is_valid("ABCD"));
        assert!(!block0_is_valid(&"A".repeat(31)));
        assert!(!block0_is_valid(&"A".repeat(33)));
        assert!(block0_is_valid(&"A".repeat(32)));
    }

    #[test]
    fn block0_is_valid_rejects_non_hex() {
        // 长度够但含非 hex 字符：后续 uid_prefix 按字符取前 8 位，
        // 非 hex 数据在此被拦下，不把脏数据放行到事件条 / 密钥文件。
        assert!(!block0_is_valid(&"G".repeat(32)));
        assert!(!block0_is_valid("AABBCCDD0011223344556677889900ZZ"));
        // 小写同样合法（真实输出是大写，但判定不该把合法的 hex 误杀）
        assert!(block0_is_valid(&"a".repeat(32)));
    }

    #[test]
    fn uid_prefix_takes_first_eight_or_degrades() {
        assert_eq!(uid_prefix("AABBCCDD11223344AABBCCDDEEFF0011"), "AABBCCDD");
        // 不足 8 位：退化整串而非按字节切片 panic
        assert_eq!(uid_prefix("AABB"), "AABB");
        assert_eq!(uid_prefix(""), "");
    }

    // ---------------------------------------------------------- 确认框

    #[test]
    fn write_uid_confirm_appends_block0_to_message() {
        let req = write_uid_confirm("AABBCCDDEEFF0011223344556677");
        assert_eq!(req.title, "危险操作警告");
        assert!(
            req.message.ends_with("AABBCCDDEEFF0011223344556677"),
            "正文应拼上 block0: {}",
            req.message
        );
        assert!(req.message.starts_with("该操作将会改写UFUID卡片的0块"));
    }

    #[test]
    fn lock_confirm_message_warns_irreversible() {
        let req = lock_confirm();
        assert!(req.message.contains("锁死"), "实际: {}", req.message);
        assert!(req.message.contains("不可恢复"));
    }

    #[test]
    fn open_dump_request_uses_dumpfiles_dir_and_filter() {
        let req = open_dump_request(Path::new("/data/dumpfiles"));
        assert_eq!(req.default_path, PathBuf::from("/data/dumpfiles"));
        assert_eq!(req.button_label, "打开");
        assert_eq!(req.filters[0].extensions, vec!["dump", "mfd"]);
    }

    // ---------------------------------------------------------- prepare

    #[test]
    fn prepare_write_confirmed_is_ready() {
        let dir = tempdir("pw-ok");
        let _guard = TempGuard(dir.clone());
        let paths = Paths::new(&dir);
        let mut dlg = crate::dialogs::MockDialog::new()
            .with_open(Some(dir.join("a.mfd")))
            .with_confirm(true);
        assert_eq!(
            prepare_write(&paths, None, &mut dlg),
            PrepareOutcome::Ready(dir.join("a.mfd"))
        );
        assert_eq!(dlg.confirm_calls(), 1);
        assert!(!dlg.confirm_requests.is_empty(), "确认请求应被记录");
    }

    #[test]
    fn prepare_write_cancelled_does_not_confirm() {
        let dir = tempdir("pw-cancel");
        let _guard = TempGuard(dir.clone());
        let paths = Paths::new(&dir);
        let mut dlg = crate::dialogs::MockDialog::new()
            .with_open(Some(dir.join("a.mfd")))
            .with_confirm(false);
        assert_eq!(
            prepare_write(&paths, None, &mut dlg),
            PrepareOutcome::Cancelled
        );
        // 确认框确实弹了，只是用户点了取消
        assert_eq!(dlg.confirm_calls(), 1);
    }

    #[test]
    fn prepare_write_open_cancelled_skips_confirm() {
        let dir = tempdir("pw-open-cancel");
        let _guard = TempGuard(dir.clone());
        let paths = Paths::new(&dir);
        let mut dlg = crate::dialogs::MockDialog::new()
            .with_open(None)
            .with_confirm(true);
        assert_eq!(
            prepare_write(&paths, None, &mut dlg),
            PrepareOutcome::Cancelled
        );
        assert_eq!(dlg.confirm_calls(), 0, "文件框就取消不该再弹确认框");
    }

    #[test]
    fn prepare_write_with_dump_id_skips_open_dialog() {
        let dir = tempdir("pw-id");
        let _guard = TempGuard(dir.clone());
        let paths = Paths::new(&dir);
        std::fs::create_dir_all(paths.dumpfiles_dir()).unwrap();
        let mut dlg = crate::dialogs::MockDialog::new().with_confirm(true);
        assert_eq!(
            prepare_write(&paths, Some("a.mfd"), &mut dlg),
            PrepareOutcome::Ready(paths.dumpfiles_dir().join("a.mfd")),
            "带 dumpId 时应解析为 dumpfiles 目录下的绝对路径"
        );
        assert!(dlg.open_requests.is_empty(), "带 dumpId 不应弹文件框");
    }

    #[test]
    fn prepare_write_uid_valid_flow() {
        let dir = tempdir("pwu-ok");
        let _guard = TempGuard(dir.clone());
        let paths = Paths::new(&dir);
        let p = dir.join("a.mfd");
        std::fs::write(&p, vec![0x5a; 32]).unwrap();
        let mut s = AppState::new();
        let mut dlg = crate::dialogs::MockDialog::new().with_confirm(true);
        let hex = prepare_write_uid(&mut s, &paths, &mut dlg, Some(p), None).expect("应通过");
        assert!(s.log_buffer.is_empty(), "成功路径不该报错");
        assert_eq!(hex.len(), 32);
        assert_eq!(dlg.confirm_calls(), 1);
        assert!(dlg.confirm_requests[0].message.contains(&hex));
    }

    #[test]
    fn prepare_write_uid_short_file_reports_and_skips_confirm() {
        let dir = tempdir("pwu-short");
        let _guard = TempGuard(dir.clone());
        let paths = Paths::new(&dir);
        let p = dir.join("s.mfd");
        std::fs::write(&p, vec![0x5a; 8]).unwrap();
        let mut s = AppState::new();
        let mut dlg = crate::dialogs::MockDialog::new().with_confirm(true);
        let e = prepare_write_uid(&mut s, &paths, &mut dlg, Some(p), None).unwrap_err();
        assert_eq!(
            e,
            PrepareOutcome::Failed {
                reason: WriteFailure::TooShort
            }
        );
        assert_eq!(dlg.confirm_calls(), 0, "过短不该弹确认框");
        assert!(
            s.log_buffer.contains("转储文件太短，无法读取0块"),
            "实际: {}",
            s.log_buffer
        );
    }

    #[test]
    fn prepare_write_uid_unreadable_reports_read_failed() {
        let dir = tempdir("pwu-nofile");
        let _guard = TempGuard(dir.clone());
        let mut s = AppState::new();
        let mut dlg = crate::dialogs::MockDialog::new().with_confirm(true);
        let paths = Paths::new(&dir);
        let e = prepare_write_uid(
            &mut s,
            &paths,
            &mut dlg,
            Some(dir.join("nonexistent.mfd")),
            None,
        )
        .unwrap_err();
        assert_eq!(
            e,
            PrepareOutcome::Failed {
                reason: WriteFailure::ReadFailed
            }
        );
        assert!(s.log_buffer.contains("无法读取转储文件"));
        assert_eq!(dlg.confirm_calls(), 0);
    }

    #[test]
    fn prepare_write_uid_cancelled_at_confirm() {
        let dir = tempdir("pwu-cancel");
        let _guard = TempGuard(dir.clone());
        let paths = Paths::new(&dir);
        let p = dir.join("a.mfd");
        std::fs::write(&p, vec![0x5a; 32]).unwrap();
        let mut s = AppState::new();
        let mut dlg = crate::dialogs::MockDialog::new().with_confirm(false);
        assert_eq!(
            prepare_write_uid(&mut s, &paths, &mut dlg, Some(p), None).unwrap_err(),
            PrepareOutcome::Cancelled
        );
        assert!(s.log_buffer.is_empty(), "取消不该报错");
    }

    #[test]
    fn prepare_write_uid_rejects_source_change_after_confirm() {
        let dir = tempdir("pwu-changed");
        let _guard = TempGuard(dir.clone());
        let paths = Paths::new(&dir);
        let p = dir.join("a.mfd");
        std::fs::write(&p, vec![0x5a; 32]).unwrap();
        let mut s = AppState::new();
        let mut dlg = crate::dialogs::MockDialog::new().with_confirm(true);
        let e = prepare_write_uid(&mut s, &paths, &mut dlg, Some(p), Some(&"AB".repeat(16)))
            .unwrap_err();
        assert_eq!(
            e,
            PrepareOutcome::Failed {
                reason: WriteFailure::SourceChanged
            }
        );
        assert_eq!(dlg.confirm_calls(), 0, "源文件变化不得再弹确认");
        assert!(s.log_buffer.contains("变化"), "实际: {}", s.log_buffer);
    }

    #[test]
    fn prepare_format_confirmed_and_cancelled() {
        // 格式化会重置全部扇区的访问控制位，是破坏性操作：必须弹确认，
        // 且取消时绝不返回可执行结果。
        let mut ok = crate::dialogs::MockDialog::new().with_confirm(true);
        assert_eq!(prepare_format(&mut ok), PrepareOutcome::ReadyNoFile);
        assert_eq!(ok.confirm_calls(), 1, "格式化必须弹一次确认");

        let mut no = crate::dialogs::MockDialog::new().with_confirm(false);
        assert_eq!(prepare_format(&mut no), PrepareOutcome::Cancelled);
        assert_eq!(no.confirm_calls(), 1, "取消路径也应只弹一次");
    }

    /// 格式化确认框必须带「会重置访问控制位」的警示文案。
    ///
    /// `danger_request` 返回的是经 `i18n::t()` 翻译后的文案，故断言关键词
    /// 而非 key 本身。
    #[test]
    fn format_confirm_warns_about_access_bits() {
        let req = format_confirm();
        assert!(
            req.message.contains("访问控制位"),
            "确认文案须讲清会重置访问控制位，实际: {:?}",
            req.message
        );
        assert_eq!(req.title, i18n::t("dialog_title_danger_operation"));
    }

    #[test]
    fn prepare_lock_confirmed_and_cancelled() {
        let mut ok = crate::dialogs::MockDialog::new().with_confirm(true);
        assert_eq!(prepare_lock(&mut ok), PrepareOutcome::ReadyNoFile);
        let mut no = crate::dialogs::MockDialog::new().with_confirm(false);
        assert_eq!(prepare_lock(&mut no), PrepareOutcome::Cancelled);
        assert_eq!(no.confirm_calls(), 1);
    }

    /// 安全锁：任何未预设确认结果的实现者都必须拒绝写卡。
    #[test]
    fn unconfirmed_always_cancels() {
        let dir = tempdir("unsafe");
        let _guard = TempGuard(dir.clone());
        let paths = Paths::new(&dir);
        let mut dlg = crate::dialogs::MockDialog::new().with_open(Some(dir.join("a.mfd")));
        assert_eq!(
            prepare_write(&paths, None, &mut dlg),
            PrepareOutcome::Cancelled
        );
        assert_eq!(prepare_lock(&mut dlg), PrepareOutcome::Cancelled);
    }

    // ---------------------------------------------------------- 结果文案

    #[test]
    fn report_write_result_branches_on_zero() {
        let mut s = AppState::new();
        report_write_result(&mut s, Some(0));
        assert!(s.log_buffer.contains("写卡成功"));
        report_write_result(&mut s, Some(1));
        assert!(s.log_buffer.contains("写卡失败"));
        // 被 kill（code=None）也算失败
        report_write_result(&mut s, None);
        assert_eq!(s.log_buffer.matches("写卡失败").count(), 2);
    }

    #[test]
    fn report_failure_uses_reason_key() {
        let mut s = AppState::new();
        report_failure(&mut s, WriteFailure::TooShort);
        assert!(s.log_buffer.contains("转储文件太短"));
        let mut s2 = AppState::new();
        report_failure(&mut s2, WriteFailure::ReadFailed);
        assert!(s2.log_buffer.contains("无法读取转储文件"));
    }

    // ---------------------------------------------------------- P0 写卡预检 / UID 归一化

    #[test]
    fn uid_cmp_hex_normalizes_uid_and_block0() {
        // 4 字节 UID（8 hex）原样小写。
        assert_eq!(uid_cmp_hex("A1B2C3D4"), "a1b2c3d4");
        // 7 字节 UID（14 hex）取前 8 位（4 字节前缀），与档案条显示一致。
        assert_eq!(uid_cmp_hex("A1B2C3D4000890"), "a1b2c3d4");
        // 32 位 block0 hex 同样取前 8 位。
        assert_eq!(uid_cmp_hex("AABBCCDD556677889900112233445566"), "aabbccdd");
        // 不足 8 位不 panic（退化整串）。
        assert_eq!(uid_cmp_hex("ab"), "ab");
    }

    #[test]
    fn uid_gate_takes_first_four_bytes_and_fails_safe() {
        // 完整 32 位 block0：取前 4 字节（卡号），小写。
        assert_eq!(
            uid_gate("11223344FFFF0804006263646566676869"),
            Some("11223344".to_string())
        );
        // 厂商字节（后 24 位）不参与判定。
        assert_eq!(
            uid_gate("11223344000000000000000000000000"),
            Some("11223344".to_string())
        );
        // 备份残缺（< 4 字节 = 不足 8 位 hex）→ fail-safe 返回 None。
        assert_eq!(uid_gate("112233"), None, "3 字节备份读不出完整卡号");
        assert_eq!(uid_gate(""), None);
        // 非 hex 字符（脏数据）→ None，不放行到比较。
        assert_eq!(uid_gate("ZZZZ3344FFFF"), None);
        // 小写 hex 合法，归一化为小写。
        assert_eq!(uid_gate("aabbccddFFFF"), Some("aabbccdd".to_string()));
    }

    #[test]
    fn dump_file_failure_rejects_missing_empty_and_bad_size() {
        let dir = tempdir("dump-file-failure");
        let _guard = TempGuard(dir.clone());
        // 缺失 → ReadFailed
        assert_eq!(
            dump_file_failure(&dir.join("nope.mfd")),
            Some(WriteFailure::ReadFailed)
        );
        // 空文件 → ReadFailed
        let empty = dir.join("empty.mfd");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(dump_file_failure(&empty), Some(WriteFailure::ReadFailed));
        // 非 64 倍数 → BadLayout
        let odd = dir.join("odd.mfd");
        std::fs::write(&odd, vec![0u8; 63]).unwrap();
        assert_eq!(dump_file_failure(&odd), Some(WriteFailure::BadLayout));
        // 64 倍数（合法转储）→ None
        let ok = dir.join("ok.mfd");
        std::fs::write(&ok, vec![0u8; 1024]).unwrap();
        assert_eq!(dump_file_failure(&ok), None);
    }

    #[test]
    fn bad_layout_maps_to_i18n_key() {
        assert_eq!(
            WriteFailure::BadLayout.i18n_key(),
            "log_msg_dump_file_bad_layout"
        );
    }

    // ---------------------------------------------------------- S18 新增

    #[test]
    fn cuid_keyfile_layout_and_bcc() {
        let bytes = cuid_keyfile_bytes("a1b2c3d4").unwrap();
        assert_eq!(bytes.len(), 1024);
        assert_eq!(&bytes[0..4], &[0xa1, 0xb2, 0xc3, 0xd4]);
        assert_eq!(bytes[4], 0xa1 ^ 0xb2 ^ 0xc3 ^ 0xd4, "BCC 自洽");
        assert_eq!(
            &bytes[5..16],
            &[0x08, 0x04, 0x00, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69]
        );
        // 全部 16 个尾块：默认密钥 + ff078069 访问位
        for s in 0..16 {
            let t = s * 64 + 48;
            assert_eq!(&bytes[t..t + 6], &[0xff; 6]);
            assert_eq!(&bytes[t + 6..t + 10], &[0xff, 0x07, 0x80, 0x69]);
            assert_eq!(&bytes[t + 10..t + 16], &[0xff; 6]);
        }
        // 数据块全零
        assert_eq!(bytes[64..128][..32], [0u8; 32][..]);
    }

    #[test]
    fn cuid_keyfile_rejects_bad_uid() {
        assert!(cuid_keyfile_bytes("xyz").is_none());
        assert!(cuid_keyfile_bytes("a1b2c3").is_none(), "不足 4 字节");
        assert!(cuid_keyfile_bytes("a1b2c3d4e5f6").is_none(), "超过 4 字节");
    }

    #[test]
    fn cuid_write_args_are_uppercase_w_with_keyfile() {
        let a = cuid_write_args(Path::new("/d/src.mfd"), Path::new("/d/cuid.mfd"));
        assert_eq!(a, vec!["W", "A", "u", "/d/src.mfd", "/d/cuid.mfd"]);
    }

    #[test]
    fn clean_uid_input_accepts_8_or_32_hex_and_strips_separators() {
        assert_eq!(clean_uid_input("a1-b2:c3.d4"), Some("A1B2C3D4".to_string()));
        assert_eq!(clean_uid_input("a1 b2 c3 d4"), Some("A1B2C3D4".to_string()));
        let block0 = "A1B2C3D4040804006263646566676869"; // 32 hex 完整 0 块
        assert_eq!(clean_uid_input(block0), Some(block0.to_string()));
        assert_eq!(clean_uid_input("a1b2c3d"), None, "7 位不行");
        assert_eq!(clean_uid_input("a1b2c3d4e5"), None, "10 位不行");
        assert_eq!(clean_uid_input("a1b2c3g4"), None, "非 hex");
        assert_eq!(clean_uid_input(" "), None);
    }

    #[test]
    fn uid_to_block0_matches_original_layout() {
        // UID(4) + BCC(1) + 08 04 00 + 8 字节补零；a1^b2^c3^d4 = 04
        let b = uid_to_block0("a1b2c3d4");
        assert_eq!(b, "A1B2C3D4040804000000000000000000");
        assert_eq!(b.len(), 32);
        // 全零 UID
        assert_eq!(
            uid_to_block0("00000000"),
            "00000000000804000000000000000000"
        );
    }

    #[test]
    fn input_uid_confirm_appends_force_note_only_when_bcc_bad() {
        let normal = input_uid_confirm("A1B2C3D4040804000000000000000000", false);
        assert!(normal.message.ends_with("A1B2C3D4040804000000000000000000"));
        assert!(!normal.message.contains("强制执行"), "BCC 自洽不该提示强制");
        let forced = input_uid_confirm("A1B2C3D4EE0804000000000000000000", true);
        assert!(
            forced.message.contains("强制执行"),
            "BCC 不自洽必须警示强制写入"
        );
    }

    #[test]
    fn mfcuk_args_follow_mifare_one_tool_combo() {
        assert_eq!(
            mfcuk_args(),
            vec!["-v", "3", "-C", "-R", "-1", "-s", "250", "-S", "250"]
        );
    }

    #[test]
    fn dump_check_lines_empty_for_clean_or_unreadable() {
        let dir = tempdir("dclean");
        let _guard = TempGuard(dir.clone());
        let paths = Paths::new(&dir);
        let _ = std::fs::create_dir_all(paths.dumpfiles_dir());
        // 干净 1K dump（全默认值）→ 空
        let mut bytes = vec![0u8; 1024];
        for s in 0..16 {
            let t = s * 64 + 48;
            bytes[t..t + 6].copy_from_slice(&[0xff; 6]);
            bytes[t + 6..t + 10].copy_from_slice(&[0xff, 0x07, 0x80, 0x69]);
            bytes[t + 10..t + 16].copy_from_slice(&[0xff; 6]);
        }
        let p = paths.dumpfiles_dir().join("ok.mfd");
        std::fs::write(&p, &bytes).unwrap();
        assert!(
            dump_check_lines(&p).is_empty(),
            "干净卡数据不给确认框添噪音"
        );
        // 坏 BCC → 有问题行
        let p2 = paths.dumpfiles_dir().join("bad.mfd");
        let mut bad = bytes.clone();
        bad[4] = 0xEE; // BCC 错误（UID 全 0，期望 0）
        std::fs::write(&p2, &bad).unwrap();
        assert!(!dump_check_lines(&p2).is_empty(), "坏 BCC 应有提示行");
        // 读不到 → 空
        assert!(dump_check_lines(&paths.dumpfiles_dir().join("nope.mfd")).is_empty());
    }
}
