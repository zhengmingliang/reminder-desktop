# 功能校验与补全记录（v1.1.0 分支第二轮）

本轮在 `docs/compat-audit.md`、`docs/reminder-ui-audit.md` 的基础上再做一次系统梳理：
重点放在「概览面板对齐」「历史记录」「边界场景」三个方向。
记录**发现并已修复**、**发现但有意保留**、**仍属缺口（需要产品决策或跨平台环境）**三类。

分支 `feat/v1.1.0-optimizations`。

## 一、本轮已修复 / 已补全

### UI 对齐（概览面板与同类场景）

Slint 的 `HorizontalLayout` 交叉轴默认是**顶端对齐**（`solve_box_layout_ortho` 里
非 Stretch 分支按 `padding.begin` 放置），固定高度的子元素会贴着行顶，而
`Text` 默认拉伸满行高再垂直居中绘制——两者一错位就是「点高字低」。

| 位置 | 现象 | 修复 |
| --- | --- | --- |
| `PriorityLine`（概览「待触发 · 按重要度」「待办」两卡） | 8px 色点贴行顶，与 12px 文字明显不居中 | 加 `cross-axis-self-alignment: center` |
| `ReminderItem` 重要度胶囊（主列表行） | 20px 胶囊被行 padding 顶到偏上 | 同上 |
| `popup.slint` 弹窗标题重要度胶囊 | `y: 3px` 写死偏移，字体度量一变就偏 | 改为 `cross-axis-self-alignment: center` |

`cross-axis-self-alignment` 是 Slint 1.18 布局引擎的内建属性
（`i-slint-compiler` 的 `RESERVED_LAYOUT_CELL_PROPERTIES`），
由布局缓存按行高实时求解，天然适配任意 DPI 与缩放，不依赖写死偏移。
已在 1600×1075 实机截图上逐像素验证过三个位置。

### 历史记录模块（新增）

详见 CHANGELOG「v1.1.1」。要点：

- `core/src/history.rs`：追加式事件日志，`history.json` 与提醒本体分文件，
  原子写盘、上限 2000 条、损坏当空、版本过新忽略，任何情况下不连累提醒数据。
- `Store` 全部生命周期方法自动落账：触发/提前/补发（runtime）、确认/完成/稍后/待办勾选/跳过/启停（glue 与 CLI）、
  回收站/恢复/彻底删除/清空/导入/备份恢复（Store）、批量操作（glue）。
- 主窗口新增「历史记录」页：倒序、时间（同天 HH:MM / 跨天 MM-DD HH:MM）、类型徽标（ok/warn/danger/neutral）、
  标题与补充说明；「全部 / 触发 / 处理 / 管理」四档筛选带组计数。
- 入口：侧栏「历史记录」条（带总数）与概览「最近记录」卡的「全部 →」。
- 概览「最近记录」优先取历史日志（覆盖全生命周期），无历史数据的老用户退回旧算法。

### 边界场景补漏

| 场景 | 原行为 | 修复 |
| --- | --- | --- |
| 批量移入回收站（多选/键盘 Del/编辑页删除） | 直接改内存绕过 `Store::delete`，不落历史 | `soft_delete_many` 逐条补 `Trashed` 事件 |
| 批量彻底删除 | 同上不落历史 | `purge_many` 落一条汇总 `Deleted` 事件（列前 5 条标题） |
| 批量启停 | 不落历史 | `multi_set_enabled` 逐条落 `Resumed`/`Paused` |
| 从备份恢复 | 不落历史 | `Store::restore` 落 `Restored` 事件（含恢复条数） |
| CLI `snooze`/`pause`/`resume`/`add` | 不落历史 | 分别补 `Snoozed`/`Paused`/`Resumed`/`Created` |
| 立即弹窗的「稍后」（新生成延迟提醒） | 只写日志 | 落 `Created` 事件，detail 标明来源 |
| 命令行添加经界面入库（poll_add_requests） | 只写日志 | 逐条落 `Created`，detail「命令行添加」 |
| 只读模式 | — | `record_event` 静默跳过：历史也是数据，不在坏盘上硬写（有单测） |

## 二、发现但**有意保留**（与既有审计结论一致或属产品取舍）

| 现象 | 保留理由 |
| --- | --- |
| 历史不进导出 JSON / `.ics` | 导出是「提醒本体」的交换格式；历史是本机行为日志，混进交换格式会污染导入方 |
| 历史不随备份/快照走 | 备份保的是提醒数据；历史丢最多损失行为轨迹，换来备份体积与频率的简单性。恢复事件本身会记录「从备份恢复 N 条」 |
| 「已触发未确认」直接关弹窗不落确认事件 | 与列表语义一致：直接关闭只算「已触发」，不制造「已确认」的假象 |
| 历史无搜索框 | 上限 2000 条 + 四档筛选在可预见的量级下够用；搜索入口等真实需求出现再加 |
| 历史页数量上限 2000 写死 | 与「弹窗合并上限 5 条」同属阈值类，等设置项化一起做 |

## 三、仍属缺口（延续 enterprise-gap.md，本轮未动）

- 权限/身份/集中下发、跨设备同步：需要服务端，单机 JSON 架构上不应继续堆。
- 安装包签名与公证（deb 未签名、无 rpm/MSI/dmg/AppImage）：需要维护者凭据。
- 操作系统级唤醒（关机期间的到点）：进程内调度无解，需要系统任务注册。
- 高对比主题联动与屏幕阅读器验收：需要可访问性专项。
- Cron 企业日历语义（节假日、第 N 个工作日）：需要日历数据源。
- Windows/macOS 托盘、Toast、公证：需要对应平台真机。

## 四、本轮验证

| 检查 | 结果 |
| --- | --- |
| `cargo test -p reminder-core` | 142 通过（新增 history 7 条 + store 落账 2 条） |
| `cargo test -p reminder-desktop` | 12 通过（新增历史页绑定 1 条） |
| `cargo fmt --all -- --check` / `cargo clippy --workspace --all-targets` | 零告警 |
| 实机截图 | 概览对齐三处、历史页空态/数据态、侧栏入口、概览「全部 →」均逐张核对 |
