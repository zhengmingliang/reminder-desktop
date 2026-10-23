//! `reminder --popup` 的纯逻辑：解析标题与正文，并在界面已经在跑时
//! 用请求文件把「马上弹一次」交给它。这里不创建窗口。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{BODY_MAX, TITLE_MAX};

/// 一条不落库的立即弹窗。标题和正文按调用方原样保留（只去掉标题两端空白）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstantPopup {
    pub title: String,
    pub body: String,
}

/// 界面进程轮询的请求文件。一行一条 JSON，追加而不是覆盖，连续调用不会互相挤掉。
pub const POPUP_REQUEST_FILE: &str = "popup.request";

/// 解析 `--popup` / `popup` / `--popup-run` 的参数。
///
/// `--title` 与直接写在后面的词都可以当标题，但不要混用。`--body` 可省略。
/// 调用方自己决定这是「马上返回」还是「前台等到关掉」。
pub fn parse_popup_args(args: &[String]) -> Result<PopupArgs, String> {
    let args = if args.first().is_some_and(|token| token == "popup") {
        &args[1..]
    } else {
        args
    };

    let mut foreground = false;
    let mut title: Option<String> = None;
    let mut body: Option<String> = None;
    let mut positionals: Vec<String> = Vec::new();

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--popup" => {}
            "--popup-run" => foreground = true,
            "--title" => {
                if title.is_some() {
                    return Err("--title 只能写一次".into());
                }
                title = Some(take_value(args, &mut index, "--title")?);
            }
            "--body" => {
                if body.is_some() {
                    return Err("--body 只能写一次".into());
                }
                body = Some(take_value(args, &mut index, "--body")?);
            }
            "--mcp" | "--hidden" | "--smoke" | "--after-update" | "--check" => {
                return Err(format!(
                    "{} 不能和立即弹窗一起用。立即弹窗是：reminder --popup --title 标题 --body 正文",
                    args[index]
                ));
            }
            other if other.starts_with('-') => return Err(format!("未知选项：{other}")),
            other => positionals.push(other.to_string()),
        }
        index += 1;
    }

    let title = match (title, positionals.is_empty()) {
        (Some(text), true) => text,
        (Some(_), false) => {
            return Err("标题请只写一次：用 --title，或者直接跟在 --popup 后面".into());
        }
        (None, _) => positionals.join(" "),
    };
    let title = title.trim().to_string();
    let body = body.unwrap_or_default();
    check_text(&title, &body)?;
    Ok(PopupArgs {
        title,
        body,
        foreground,
    })
}

/// 命令行上已经解析好的立即弹窗。`foreground` 为真时进程要等到窗口关掉才退出。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PopupArgs {
    pub title: String,
    pub body: String,
    pub foreground: bool,
}

/// 标题、正文的长度限制与普通提醒相同，这样「稍后提醒」可以原样落成一条延迟提醒。
pub fn check_text(title: &str, body: &str) -> Result<(), String> {
    if title.trim().is_empty() {
        return Err(
            "请给出提醒标题，例如：reminder --popup --title 喝水 --body 该起来走走了".into(),
        );
    }
    let title_len = title.chars().count();
    if title_len > TITLE_MAX {
        return Err(format!("标题最多 {TITLE_MAX} 个字，当前 {title_len} 个"));
    }
    let body_len = body.chars().count();
    if body_len > BODY_MAX {
        return Err(format!("正文最多 {BODY_MAX} 个字，当前 {body_len} 个"));
    }
    Ok(())
}

fn take_value(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} 缺少值"))
}

/// 把一条立即弹窗追加到请求文件。界面在跑时用它，避免再开一个窗口进程。
pub fn append_popup_request(path: &Path, popup: &InstantPopup) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(popup).unwrap_or_default();
    line.push(b'\n');
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(&line)
}

/// 取走请求文件里的全部弹窗。先改名再读，避免和正在追加的进程抢同一份文件。
/// 读完就删掉临时文件，不在数据目录里留残留。
pub fn take_popup_requests(path: &Path) -> Vec<InstantPopup> {
    let staging = processing_path(path);
    if std::fs::rename(path, &staging).is_err() {
        return Vec::new();
    }
    let bytes = std::fs::read(&staging).unwrap_or_default();
    let _ = std::fs::remove_file(&staging);
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_slice(line).ok())
        .collect()
}

fn processing_path(path: &Path) -> PathBuf {
    path.with_extension("processing")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn parses_title_flag_body_and_positionals() {
        let parsed = parse_popup_args(&args(&[
            "--popup",
            "--title",
            "构建完成",
            "--body",
            "可以合并",
        ]))
        .unwrap();
        assert_eq!(parsed.title, "构建完成");
        assert_eq!(parsed.body, "可以合并");
        assert!(!parsed.foreground);

        let parsed = parse_popup_args(&args(&["popup", "喝水", "--body", "起来走走"])).unwrap();
        assert_eq!(parsed.title, "喝水");
        assert_eq!(parsed.body, "起来走走");

        let parsed =
            parse_popup_args(&args(&["--popup-run", "--title", "等我", "--body", ""])).unwrap();
        assert!(parsed.foreground);
        assert_eq!(parsed.body, "");
    }

    #[test]
    fn rejects_missing_title_conflicts_and_unknown_flags() {
        assert!(parse_popup_args(&args(&["--popup"])).is_err());
        assert!(parse_popup_args(&args(&["--popup", "--title"])).is_err());
        assert!(parse_popup_args(&args(&["--popup", "--title", "甲", "乙"])).is_err());
        assert!(parse_popup_args(&args(&["--popup", "--title", "甲", "--hidden"])).is_err());
        assert!(parse_popup_args(&args(&["--popup", "--title", "甲", "--mcp"])).is_err());
        assert!(parse_popup_args(&args(&["--popup", "--nope"])).is_err());
        let long = "题".repeat(TITLE_MAX + 1);
        assert!(parse_popup_args(&args(&["--popup", "--title", &long])).is_err());
    }

    #[test]
    fn request_file_roundtrips_and_leaves_nothing() {
        let dir = std::env::temp_dir().join(format!("rd-instant-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(POPUP_REQUEST_FILE);
        let first = InstantPopup {
            title: "构建完成".into(),
            body: "流水线已通过".into(),
        };
        let second = InstantPopup {
            title: "喝水".into(),
            body: String::new(),
        };
        append_popup_request(&path, &first).unwrap();
        append_popup_request(&path, &second).unwrap();
        let taken = take_popup_requests(&path);
        assert_eq!(taken, vec![first, second]);
        assert!(!path.exists(), "取走后请求文件应被移走");
        assert!(take_popup_requests(&path).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_line_is_skipped_and_file_still_removed() {
        let dir = std::env::temp_dir().join(format!("rd-instant-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(POPUP_REQUEST_FILE);
        std::fs::write(&path, "{\"title\":\"好\",\"body\":\"正文\"}\n这不是 json\n").unwrap();
        let taken = take_popup_requests(&path);
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].title, "好");
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
