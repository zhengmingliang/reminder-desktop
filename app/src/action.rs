//! 提醒附加动作的执行：在弹窗上点「打开网址 / 打开文件 / 执行命令」时调用。
//!
//! 三条原则：
//! 1. 默认只在用户点击时执行；只有提醒显式开启「到期自动执行」才会在到期时自动跑。
//! 2. 每次执行都写日志，包括命令全文与工作目录，事后能查。
//! 3. 命令不阻塞界面：拉起后把输出重定向到日志目录下的 `action.log`，
//!    用户想看得见的东西自己写到那里，或者让命令自己弹窗。

use std::fs::OpenOptions;
use std::process::{Command, Stdio};

use reminder_core::{CommandPlan, ReminderAction};

use crate::logutil::Logger;

/// 执行一个附加动作。成功返回给用户看的一句话，失败返回原因。
pub fn run(action: &ReminderAction, log: &Logger) -> Result<String, String> {
    let plan = action.command_plan();
    log.log("INFO", &format!("执行附加动作：{}", action.log_text()));
    spawn(&plan, log)?;
    Ok(match action {
        ReminderAction::OpenUrl { .. } => "已在浏览器里打开".to_string(),
        ReminderAction::OpenPath { .. } => "已交给系统打开".to_string(),
        ReminderAction::RunCommand { .. } => "命令已在后台执行，输出写在 action.log".to_string(),
    })
}

/// 按 plan 拉起进程。命令类动作把 stdout/stderr 追加到日志目录，方便排查。
fn spawn(plan: &CommandPlan, log: &Logger) -> Result<(), String> {
    let mut command = Command::new(&plan.program);
    command.args(&plan.args);
    if let Some(dir) = &plan.workdir {
        command.current_dir(dir);
    }
    // 命令走 shell 时不接管输出：让它在后台自己跑，界面不卡。
    // 输出统一进 action.log，用户之后能在数据目录里翻到。
    match action_log_path(log) {
        Some(path) => match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => {
                let stderr = file
                    .try_clone()
                    .map_err(|error| format!("无法复制日志句柄：{error}"))?;
                command
                    .stdout(Stdio::from(file))
                    .stderr(Stdio::from(stderr));
            }
            Err(error) => {
                log.log(
                    "WARN",
                    &format!("无法打开附加动作日志：{error}，本次丢弃输出"),
                );
                command.stdout(Stdio::null()).stderr(Stdio::null());
            }
        },
        None => {
            command.stdout(Stdio::null()).stderr(Stdio::null());
        }
    }
    command
        .stdin(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("无法启动 {}：{error}", plan.program))
}

/// 动作日志与 app.log 放同一目录，叫 action.log。
fn action_log_path(log: &Logger) -> Option<std::path::PathBuf> {
    Some(log.sibling("action.log"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use reminder_core::ReminderAction;

    fn temp_logger(name: &str) -> (std::path::PathBuf, std::sync::Arc<Logger>) {
        let dir = std::env::temp_dir().join(format!(
            "rd-action-{name}-{}-{:?}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.log");
        (path.clone(), std::sync::Arc::new(Logger::open(path)))
    }

    /// 命令类动作真的能跑起来，并把输出落到 action.log。
    #[test]
    fn run_command_writes_to_action_log() {
        let (path, logger) = temp_logger("cmd");
        let marker = format!("rd-marker-{}", std::process::id());
        let action = ReminderAction::RunCommand {
            command: format!("echo {marker}"),
            workdir: None,
        };
        run(&action, &logger).expect("命令应能启动");
        // 进程是异步拉起的，给 shell 一点时间把输出写进去。
        let action_log = path.parent().unwrap().join("action.log");
        for _ in 0..40 {
            if let Ok(text) = std::fs::read_to_string(&action_log) {
                if text.contains(&marker) {
                    return;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("action.log 里没有看到命令输出");
    }

    /// 工作目录不存在时 shell 起不来，要给出明确错误而不是静默成功。
    #[test]
    fn missing_workdir_reports_error() {
        let (_path, logger) = temp_logger("badcwd");
        let action = ReminderAction::RunCommand {
            command: "true".into(),
            workdir: Some("/definitely/not/here".into()),
        };
        let error = run(&action, &logger).unwrap_err();
        assert!(error.contains("无法启动"), "错误要说清是启动失败：{error}");
    }
}
