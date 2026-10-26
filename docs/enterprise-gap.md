# 桌面提醒：能力对照与 Roadmap

对照对象是已经在企业里长期使用的桌面通知产品（Outlook / 飞书 / 钉钉日历提醒、Windows 通知中心策略，
以及 DeskAlerts 这类集中下发的桌面告警）。

这份文档分两半：**已经落地**的能力（对照 v1.1.0 代码，标出实现位置）与**还没做**的缺口。
它曾经是一份纯缺口清单，v1.1.0 落地了其中一大半，继续按原样保留会误导后来的人，所以改成现在这个结构。

## 一、已经在 v1.1.0 落地

### 提醒的基本形态

| 能力 | 实现位置 |
| --- | --- |
| 三种触发方式：延迟 / 指定时间 / 5 段 Cron（日字段支持 `L`） | `core/src/model.rs` `Schedule`、`core/src/validate.rs` |
| Cron 结束日期、最多触发次数、跳过下一次 | `Schedule::Cron{end_date_ms,max_occurrences}`、`validate::skip_next_occurrence` |
| 提前提醒（5/10/30 分钟、1 小时） | `Reminder::early_minutes`、`schedule::early_reminders` |
| 稍后提醒 5/15/30/60 分钟与「明早 9:00」 | `app/ui/popup.slint`、`validate::arm_snooze` |

### 处理状态与整理

| 能力 | 实现位置 |
| --- | --- |
| 区分「已完成」（点知道了）与「已触发」（直接关掉） | `Reminder::acknowledged_at_ms`、`schedule::time_bucket` |
| 标签与按标签筛选、同名同色 | `model::tag_color`、`glue.rs` 的标签筛选 |
| 两种排列：按状态分组 / 按时间分档 | `Settings::sort_mode`、`glue::group_key` |
| 多选（Ctrl 点选、Shift 范围选）、批量移入回收站 | `app/ui/main-window.slint` → `glue.rs` 选中集合 |
| 回收站与保留期 | `Reminder::deleted_at_ms`、`Store::restore_deleted/purge_trash`、`Settings::trash_keep_days` |
| 批量移入回收站的撤销横幅（v1.2，撤销栈一层） | `glue::show_undo_banner/undo_trash` |
| 待办（不定时间的提醒卡，可选开始/截止，勾选即完成，v1.2） | `Schedule::Someday`、`validate::parse_todo_date`、`schedule::todo_meta` |
| 搜索标题、正文、标签、Cron 表达式 | `glue::contains_query` |

### 通知策略

| 能力 | 实现位置 |
| --- | --- |
| 免打扰时段（支持跨午夜） | `settings::in_quiet_hours`、`Settings::{dnd_enabled,dnd_start,dnd_end}` |
| 勿扰两种模式：静音弹窗 / 只记录 + 事后补看 | `DndMode`、`schedule::recent_records` |
| 未处理时按间隔再响一次 | `Settings::repeat_minutes` |
| 纯 Wayland 的系统通知兜底 | `app/src/notify.rs` |
| 到期通知路由到消息通知模块（`alianga-notify`） | `app/src/notify.rs` 的 `dispatch` |
| X11 弹窗跨工作区置顶并主动激活 | `glue::pin_popup` |

### 稳定性与数据

| 能力 | 实现位置 |
| --- | --- |
| 主文件损坏回退 `.bak`，两份都坏则隔离 `.broken` 并暂停写入 | `core/src/store.rs` |
| 数据版本比程序新时拒绝覆盖 | `Store` 的版本判断 |
| 按天快照 + 从备份恢复 | `Store::daily_backup/list_backups/restore` |
| 导出 JSON / 导出 `.ics` / 合并导入 | `core/src/transfer.rs`、`Store::merge_import` |
| 托盘重试（20 秒一次、最多 10 分钟）、调度线程 `catch_unwind` | `glue.rs` 的 `TRAY_RETRY_*`、`app/src/runtime.rs` |

### 桌面集成

| 能力 | 实现位置 |
| --- | --- |
| 开机自启（三端） | `app/src/autostart.rs` |
| 全局快捷键（X11） | `app/src/hotkey.rs`、`core/src/hotkey.rs` |
| 托盘：X11 / Windows / macOS 原生 + Linux XEmbed / StatusNotifier | `app/src/xembed_tray.rs`、`app/src/sni.rs`、`app/ui/tray.slint` |
| 关窗到托盘、最小化到托盘、二次启动唤回 | `glue.rs`、`app/src/instance.rs` |
| 更新检查、sha256 校验、替换并重启 | `app/src/update.rs`、`core/src/update.rs` |
| 系统通知兜底（Linux） | `app/src/notify.rs` |

## 二、还没做的缺口

### 功能完整性

- 没有重复规则编辑器。Cron 能表达工作日和间隔，但没有「每月第几个工作日」「跳过节假日」这种企业日历语义。
- 没有负责人、关联业务单号。现在只是标题、正文和标签。
- 没有多条同时到期时的收件箱。超过 5 条会合成一条摘要，不能逐条签收。（v1.2 起：超过 5 条时第 6 条起进收件箱弹窗逐条签收，此缺口已闭合；前 5 条仍整弹，上限数值仍写死在代码里）
- 没有跨设备同步，也没有从日历、邮件、工单系统订阅提醒。数据只在本机 JSON 文件里。
- 备份有手动「立即备份」、启动按天快照与定时备份（v1.2 起，默认每 6 小时，可指定备份目录），但备份目录只能本机路径，没有异地 / 云端上传。

### 稳定性

- 调度在进程内。用户从托盘退出、关机、崩溃之后，错过的一次性提醒要等下次启动才补发，关机期间没有操作系统级唤醒。
- 没有看门狗。托盘线程或音频线程如果卡死，主进程不会把它拉起来。
  （v1.2 起部分闭合：调度线程有了心跳 + 看门狗补位与 ERROR 日志；托盘与音频线程仍未覆盖，
  Rust 无法强杀线程，「补位」只对能重新拉起的调度循环有效。）
- 弹窗靠应用自己置顶。全屏会议、游戏或另一个始终置顶窗口可以挡住它，没有「必须确认才消失」的系统级强制模式。
- 铃声设备只在启动时探测一次（这条在本分支的「稳定性」一项里已经处理，见 CHANGELOG）。

### 跨平台兼容性

- Linux 托盘分两套：Cinnamon / Xfce / MATE 走 XEmbed；KDE 和带 StatusNotifier 的桌面走 Slint 托盘。
  会话里始终没有 StatusNotifier 宿主（裸 wlroots 合成器）时仍然没有托盘图标，只能靠再次运行程序唤回主窗口。
- 没有签名的 Windows 安装包、macOS 公证包和 Linux 软件包。现在是一个可执行文件，发行和升级都要手工替换。
  （v1.2 起：deb 打包脚本已就位 `packaging/deb.sh`，压缩包脚本本就有；剩余缺口是签名与公证——需要维护者的
  GPG / Developer ID / 代码签名证书，以及 rpm / MSI / dmg 与 AppImage 的其余格式。）
- 多显示器按光标所在屏幕弹出（纯 Wayland 拿不到全局光标，退回主屏），没有「记住上次屏幕」的策略。
- 高对比度、放大镜和屏幕阅读器没有做过系统级验收。控件有 accessible-label，但没有和系统高对比主题联动。

### 用户权限管理

- 没有登录、没有用户身份，也没有管理员和普通用户的区别。任何能打开这个程序的人都能改全部提醒。
- 没有配置锁定。不能由管理员下发「不允许关闭铃声」「不允许退出托盘」。
- 没有把一份提醒授权给另一个人的机制。

### 通知策略配置

- 阈值写死在程序里：弹窗不自动关闭、一次最多展开 5 条、Cron 错过的周期合并成一条。用户不能改这些。（提醒数量上限已在 v1.2 改为设置项 reminder_cap，100-50000。）
- 没有按提醒类型设置声音、置顶策略。所有提醒共用同一套弹窗。

### 日志审计

- `app.log` 只记本机的启动、触发、保存、删除和托盘失败，超过 1 MB 轮转一次、保留 5 份历史（v1.2 起从 1 份扩到 5 份），没有签名，也没有防篡改。
- 日志里没有操作者，因为没有用户身份。不能回答「谁把这条提醒删了」。
- 不能把日志交到集中式日志系统。

### 异常容错

- `reminders.json` 是明文，可能包含敏感正文。导出时没有「不含正文」选项。
- 自定义铃声解码失败会退回默认提示音，弹窗上有单独说明，但不会阻止用户继续用坏文件。
- 单实例锁依赖文件锁。异常断电后锁会随进程消失，这一点是安全的；但数据目录放在网络盘时，文件锁行为没有验证。

## 三、建议的后续顺序

1. 权限、审计、集中下发需要服务端与身份体系，不适合继续堆在单机 JSON 上。真要做，先把数据层抽象成
   trait（`Store` trait 化），再接后端。
2. 安装包与签名（AppImage / deb / rpm / MSI / dmg + 包管理器分发），让程序在三端都能被标准流程部署。
3. 通知策略页继续细化：定时备份与备份目录、按提醒类型配声音与置顶。
4. 跨平台通知兜底：Windows Toast、macOS `UNUserNotificationCenter`。
5. 可访问性：高对比主题联动与屏幕阅读器验收。
