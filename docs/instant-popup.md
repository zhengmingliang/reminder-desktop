# 立即弹窗

到点提醒之外，还可以当场弹一次。窗口用的是应用里那块原生提醒弹窗（标题、正文、稍后提醒、知道了、打开主窗口），不是终端里多印一行。

命令本身不等待你关掉窗口。脚本、编辑器或别的程序可以在任务做完时调一下，然后继续往下走。

## 命令行

```bash
reminder --popup --title "构建完成" --body "流水线已通过，可以合并"
reminder popup 喝水 --body "该起来走走了"
```

| 参数 | 含义 |
| --- | --- |
| `--popup` | 触发立即弹窗。也可以把第一个词写成子命令 `popup` |
| `--title <标题>` | 标题。也可以不写这个旗标，直接把标题跟在 `--popup` 后面 |
| `--body <正文>` | 正文，可省略。过长时在弹窗里滚动，和到点提醒一样 |
| `--popup-run` | 前台显示，直到关掉才退出。一般不用手敲，`--popup` 在没有界面运行时会自己拉起它 |

标题最长 80 个字，正文最长 4000 个字，和普通提醒相同。

成功时标准输出一行：

```text
已弹出提醒：构建完成
```

界面已经在跑时，请求交给那个进程显示，输出是：

```text
已弹出提醒：构建完成（交由正在运行的实例显示）
```

正在跑的界面必须是带这个功能的版本。更早的进程占着单实例锁时，请求先记在 `popup.request` 里，等用这次的程序重新打开界面后才会弹出来。

原来的 `add` / `list` / `show` 等子命令不看这个旗标。`reminder list --popup` 仍然只是列表；`reminder add 喝水 --in 5m --popup` 仍然会报未知选项。

弹出之后：

- 样式、按钮和快捷键与到点提醒相同。`1`/`2`/`3`/`4` 是 5/15/30/60 分钟稍后，回车和 Esc 是「知道了」，`O` 打开主窗口。
- 不写入提醒列表。点「知道了」或关掉窗口就结束。
- 点「稍后」时：界面在跑，会另存一条延迟提醒，到点由它再弹；界面没在跑，这个弹窗进程自己等到时间再出现一次。
- 立即弹窗不走勿扰时段。它就是给外部系统在任务完成、出错这类时刻用的强提醒。
- Linux 纯 Wayland、Windows、macOS 上，若系统通知兜底本来就会发，这里同样发一条，避免弹窗被全屏窗口挡住。

没有图形环境时可以先只检查参数和输出：

```bash
REMINDER_POPUP_DRY_RUN=1 reminder --popup --title "构建完成" --body "通过"
```

## 给别的程序调用（MCP）

`reminder --mcp` 在标准输入输出上提供一个 MCP 服务，stdout 只写协议帧。工具名是 `popup`。调用后马上返回，不等窗口关闭。

编辑器或代理的配置示例：

```json
{
  "mcpServers": {
    "reminder-desktop": {
      "command": "reminder-desktop",
      "args": ["--mcp"]
    }
  }
}
```

工具参数：

```json
{ "title": "构建完成", "body": "流水线已通过，可以合并" }
```

`title` 必填，`body` 可省略。

传输是 JSON-RPC 2.0。每条消息前加 `Content-Length` 头（按字节计），也接受一行一个 JSON。一次调用的消息体：

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"demo","version":"0"}}}
```

```json
{"jsonrpc":"2.0","method":"notifications/initialized"}
```

```json
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"popup","arguments":{"title":"构建完成","body":"可以合并"}}}
```

应答里的 `result.content[0].text` 与命令行那一行相同。参数不合法时 `isError` 为 `true`，连接不断。

## 自测时用的环境变量

日常使用不用设。自动化确认「窗口真的出现过、进程会退出」时用：

| 变量 | 作用 |
| --- | --- |
| `REMINDER_POPUP_AUTOCLOSE_MS` | 前台弹窗显示这么多毫秒后自己关掉 |
| `REMINDER_POPUP_READY_FILE` | 窗口 `show` 成功后把进程号写进这个文件 |
| `REMINDER_POPUP_DONE_FILE` | 事件循环结束、窗口已丢掉之后写入 `ok` |
| `REMINDER_POPUP_DRY_RUN` | 设为 `1` 时不创建窗口 |

数据目录仍按系统默认（Linux 可用 `XDG_DATA_HOME` 指到临时目录），不会改现有提醒文件的格式。
