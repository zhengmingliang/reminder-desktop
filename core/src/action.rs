//! 提醒到期时可以顺手做的一件事：打开网址、打开文件/目录，或跑一条命令。
//!
//! 这里只放「描述、校验、拼参数」这些纯逻辑，真正拉起进程放在界面进程里做
//! （`app/src/action.rs`），这样 core 仍然不依赖任何平台 API，单测也好写。
//!
//! 设计上刻意做成「用户在弹窗上点一下才执行」，不自动跑：命令可能改文件、
//! 发请求，默默执行用户看不见，出了问题也无从追溯。

use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::model::{ACTION_MAX, COMMAND_MAX, WORKDIR_MAX};

/// 三种附加动作。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReminderAction {
    /// 用系统默认浏览器打开一个网址。
    OpenUrl { url: String },
    /// 用系统默认程序打开文件或目录。
    OpenPath { path: String },
    /// 跑一条命令，可指定工作目录。
    RunCommand {
        command: String,
        #[serde(default)]
        workdir: Option<String>,
    },
}

impl ReminderAction {
    /// 弹窗上那个按钮的文字。
    pub fn button_label(&self) -> &'static str {
        match self {
            Self::OpenUrl { .. } => "打开网址",
            Self::OpenPath { .. } => "打开文件",
            Self::RunCommand { .. } => "执行命令",
        }
    }

    /// 弹窗上的副标题，让用户知道点下去会发生什么。
    pub fn summary(&self) -> String {
        match self {
            Self::OpenUrl { url } => url.clone(),
            Self::OpenPath { path } => path.clone(),
            Self::RunCommand { command, workdir } => match workdir {
                Some(dir) if !dir.trim().is_empty() => format!("{command}（在 {dir}）"),
                _ => command.clone(),
            },
        }
    }

    /// 记日志用的一行说明。命令里可能有敏感参数，这里原样记，日志本来就在本机。
    pub fn log_text(&self) -> String {
        match self {
            Self::OpenUrl { url } => format!("打开网址 {url}"),
            Self::OpenPath { path } => format!("打开路径 {path}"),
            Self::RunCommand { command, workdir } => match workdir {
                Some(dir) if !dir.trim().is_empty() => {
                    format!("执行命令 {command}（工作目录 {dir}）")
                }
                _ => format!("执行命令 {command}"),
            },
        }
    }

    /// 按平台拼出实际要执行的程序与参数。
    /// 命令统一走 shell，这样管道、重定向、`&&` 都能用；代价是用户得自己保证内容可信，
    /// 所以这条入口只在用户自己写的提醒上出现，且执行前会记日志。
    pub fn command_plan(&self) -> CommandPlan {
        match self {
            Self::OpenUrl { url } => CommandPlan {
                program: opener().to_string(),
                args: vec![url.clone()],
                workdir: None,
            },
            Self::OpenPath { path } => CommandPlan {
                program: opener().to_string(),
                args: vec![path.clone()],
                workdir: None,
            },
            Self::RunCommand { command, workdir } => {
                #[cfg(target_os = "windows")]
                let (program, args) = ("cmd".to_string(), vec!["/C".to_string(), command.clone()]);
                #[cfg(not(target_os = "windows"))]
                let (program, args) = ("sh".to_string(), vec!["-c".to_string(), command.clone()]);
                CommandPlan {
                    program,
                    args,
                    workdir: workdir
                        .as_ref()
                        .map(|dir| dir.trim().to_string())
                        .filter(|dir| !dir.is_empty()),
                }
            }
        }
    }
}

/// 交给进程启动器的最小描述，方便在测试里断言而不真的执行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandPlan {
    pub program: String,
    pub args: Vec<String>,
    pub workdir: Option<String>,
}

/// 各平台「用默认程序打开」的命令。
pub fn opener() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "cmd"
    }
    #[cfg(target_os = "macos")]
    {
        "open"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "xdg-open"
    }
}

/// 解析并校验动作字段。三个字段留空时返回 Ok(None)，表示不挂动作。
pub fn parse_action(
    kind: &str,
    url: &str,
    path: &str,
    command: &str,
    workdir: &str,
) -> Result<Option<ReminderAction>, (&'static str, String)> {
    let kind = kind.trim();
    if kind.is_empty() || kind == "none" {
        // 选了「不执行」但字段里还留着内容时不报错，直接忽略，切回来时内容还在。
        return Ok(None);
    }
    match kind {
        "url" => {
            let value = url.trim();
            if value.is_empty() {
                return Err(("action-url", "请填写要打开的网址".into()));
            }
            if value.chars().count() > ACTION_MAX {
                return Err((
                    "action-url",
                    format!(
                        "网址最多 {ACTION_MAX} 个字符，当前 {} 个",
                        value.chars().count()
                    ),
                ));
            }
            let lower = value.to_ascii_lowercase();
            if !(lower.starts_with("http://")
                || lower.starts_with("https://")
                || lower.starts_with("file://"))
            {
                return Err(("action-url", "网址请以 http:// 或 https:// 开头".into()));
            }
            Ok(Some(ReminderAction::OpenUrl {
                url: value.to_string(),
            }))
        }
        "path" => {
            let value = path.trim();
            if value.is_empty() {
                return Err(("action-path", "请填写要打开的文件或目录".into()));
            }
            if value.chars().count() > ACTION_MAX {
                return Err((
                    "action-path",
                    format!(
                        "路径最多 {ACTION_MAX} 个字符，当前 {} 个",
                        value.chars().count()
                    ),
                ));
            }
            Ok(Some(ReminderAction::OpenPath {
                path: value.to_string(),
            }))
        }
        "command" => {
            let value = command.trim();
            if value.is_empty() {
                return Err(("action-command", "请填写要执行的命令".into()));
            }
            if value.chars().count() > COMMAND_MAX {
                return Err((
                    "action-command",
                    format!(
                        "命令最多 {COMMAND_MAX} 个字符，当前 {} 个",
                        value.chars().count()
                    ),
                ));
            }
            let dir = workdir.trim();
            if dir.chars().count() > WORKDIR_MAX {
                return Err((
                    "action-workdir",
                    format!("工作目录最多 {WORKDIR_MAX} 个字符"),
                ));
            }
            // 工作目录只在填了的时候检查存在性：定时任务常配绝对路径，
            // 目录被删掉时要当场提示，而不是等到点执行才发现。
            if !dir.is_empty() && !Path::new(dir).is_dir() {
                return Err(("action-workdir", format!("工作目录不存在或不是目录：{dir}")));
            }
            Ok(Some(ReminderAction::RunCommand {
                command: value.to_string(),
                workdir: if dir.is_empty() {
                    None
                } else {
                    Some(dir.to_string())
                },
            }))
        }
        other => Err(("action-kind", format!("不认识的附加动作：{other}"))),
    }
}

/// 界面上的动作选择（0 无 / 1 网址 / 2 文件 / 3 命令）与 serde 标签互转。
pub fn kind_index(action: Option<&ReminderAction>) -> i32 {
    match action {
        None => 0,
        Some(ReminderAction::OpenUrl { .. }) => 1,
        Some(ReminderAction::OpenPath { .. }) => 2,
        Some(ReminderAction::RunCommand { .. }) => 3,
    }
}

/// 反过来：serde 标签（或老数据的空串）转界面下标。
pub fn kind_name_to_index(kind: &str) -> i32 {
    match kind.trim() {
        "url" => 1,
        "path" => 2,
        "command" => 3,
        _ => 0,
    }
}

pub fn kind_name(index: i32) -> &'static str {
    match index {
        1 => "url",
        2 => "path",
        3 => "command",
        _ => "none",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_kind_means_no_action() {
        assert_eq!(parse_action("", "x", "y", "z", "").unwrap(), None);
        assert_eq!(parse_action("none", "x", "y", "z", "").unwrap(), None);
    }

    #[test]
    fn url_requires_scheme_and_keeps_text() {
        assert!(parse_action("url", "", "", "", "").is_err());
        assert!(parse_action("url", "example.com", "", "", "").is_err());
        let action = parse_action("url", "  https://example.com/a?b=1  ", "", "", "")
            .unwrap()
            .unwrap();
        assert_eq!(
            action,
            ReminderAction::OpenUrl {
                url: "https://example.com/a?b=1".into()
            }
        );
        assert_eq!(action.button_label(), "打开网址");
    }

    #[test]
    fn command_keeps_workdir_and_rejects_missing_dir() {
        let missing =
            parse_action("command", "", "", "echo hi", "/definitely/not/here").unwrap_err();
        assert_eq!(missing.0, "action-workdir");
        assert!(missing.1.contains("工作目录不存在"));

        let dir = std::env::temp_dir();
        let action = parse_action("command", "", "", "echo hi", dir.to_str().unwrap())
            .unwrap()
            .unwrap();
        match &action {
            ReminderAction::RunCommand { command, workdir } => {
                assert_eq!(command, "echo hi");
                assert_eq!(workdir.as_deref(), Some(dir.to_str().unwrap()));
            }
            other => panic!("unexpected {other:?}"),
        }
        // 留空工作目录时就是 None，不塞空串。
        let plain = parse_action("command", "", "", "echo hi", "   ")
            .unwrap()
            .unwrap();
        assert_eq!(
            plain,
            ReminderAction::RunCommand {
                command: "echo hi".into(),
                workdir: None
            }
        );
    }

    #[test]
    fn command_plan_uses_shell_and_opener() {
        let action = ReminderAction::RunCommand {
            command: "echo hi | wc -l".into(),
            workdir: Some("/tmp".into()),
        };
        let plan = action.command_plan();
        #[cfg(target_os = "windows")]
        {
            assert_eq!(plan.program, "cmd");
            assert_eq!(plan.args, vec!["/C", "echo hi | wc -l"]);
        }
        #[cfg(not(target_os = "windows"))]
        {
            assert_eq!(plan.program, "sh");
            assert_eq!(plan.args, vec!["-c", "echo hi | wc -l"]);
        }
        assert_eq!(plan.workdir.as_deref(), Some("/tmp"));

        let url = ReminderAction::OpenUrl {
            url: "https://example.com".into(),
        };
        let plan = url.command_plan();
        assert_eq!(plan.program, opener());
        assert_eq!(plan.args, vec!["https://example.com"]);
        assert_eq!(plan.workdir, None);
    }

    #[test]
    fn kind_index_roundtrips() {
        assert_eq!(kind_index(None), 0);
        assert_eq!(
            kind_index(Some(&ReminderAction::OpenUrl { url: "u".into() })),
            1
        );
        assert_eq!(
            kind_index(Some(&ReminderAction::OpenPath { path: "p".into() })),
            2
        );
        assert_eq!(
            kind_index(Some(&ReminderAction::RunCommand {
                command: "c".into(),
                workdir: None
            })),
            3
        );
        assert_eq!(kind_name(1), "url");
        assert_eq!(kind_name(2), "path");
        assert_eq!(kind_name(3), "command");
        assert_eq!(kind_name(0), "none");
        assert_eq!(kind_name_to_index("url"), 1);
        assert_eq!(kind_name_to_index("command"), 3);
        assert_eq!(kind_name_to_index(""), 0);
    }

    #[test]
    fn action_roundtrips_through_json() {
        let action = ReminderAction::RunCommand {
            command: "make daily".into(),
            workdir: Some("/srv/app".into()),
        };
        let text = serde_json::to_string(&action).unwrap();
        assert!(text.contains("\"kind\":\"run_command\""));
        let back: ReminderAction = serde_json::from_str(&text).unwrap();
        assert_eq!(back, action);
    }
}
