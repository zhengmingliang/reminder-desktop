use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// 日志超过这个大小轮转一次。
const ROTATE_SIZE: u64 = 1_048_576;
/// 轮转保留几份历史（`app.log.1` 是最近一份，编号越大越老），更早的删掉。
const ROTATE_KEEP: usize = 5;

pub struct Logger {
    path: PathBuf,
    file: Mutex<()>,
}

impl Logger {
    pub fn open(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Self {
            path,
            file: Mutex::new(()),
        }
    }

    /// 同目录下的另一个日志文件，例如 `action.log`。
    pub fn sibling(&self, name: &str) -> PathBuf {
        self.path
            .parent()
            .map(|dir| dir.join(name))
            .unwrap_or_else(|| PathBuf::from(name))
    }

    /// 第 generation 份历史日志的路径：`app.log.1`、`app.log.2`…
    fn rotated_path(&self, generation: usize) -> PathBuf {
        self.path.with_extension(format!("log.{generation}"))
    }

    /// 从最老的一份开始往前挪：先删掉将溢出的 `app.log.{KEEP}`，
    /// 再依次 `app.log.4→5`、…、`app.log.1→2`，最后当前文件变成 `app.log.1`。
    /// 挪动顺序保证每个目标位都是空的——Windows 上 rename 不覆盖已存在的文件。
    fn rotate(&self) {
        let _ = fs::remove_file(self.rotated_path(ROTATE_KEEP));
        for generation in (1..ROTATE_KEEP).rev() {
            let from = self.rotated_path(generation);
            if from.exists() {
                let _ = fs::rename(&from, self.rotated_path(generation + 1));
            }
        }
        let _ = fs::remove_file(self.rotated_path(1));
        let _ = fs::rename(&self.path, self.rotated_path(1));
    }

    pub fn log(&self, level: &str, message: &str) {
        let line = format!(
            "{} {level} {message}\n",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        );
        let Ok(_guard) = self.file.lock() else {
            return;
        };
        if let Ok(meta) = fs::metadata(&self.path) {
            if meta.len() > ROTATE_SIZE {
                self.rotate();
            }
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Logger;
    use std::fs;

    #[test]
    fn rotates_oversized_log_repeatedly_and_stays_bounded() {
        let dir = std::env::temp_dir().join(format!("rd-log-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("app.log");
        let logger = Logger::open(path.clone());
        let gen = |n: usize| path.with_extension(format!("log.{n}"));

        // 写满一次后再次写入，应触发轮转，留下 app.log.1，app.log 重新开始。
        logger.log("INFO", &"x".repeat(1_100_000));
        logger.log("INFO", "after-first");
        assert!(gen(1).is_file(), "超过 1 MB 后应生成 app.log.1");
        assert!(fs::metadata(&path).unwrap().len() < 1_048_576);

        // 连续再写满 6 次：历史应依次往后挪，最多保留 5 份，
        // 第 6 份以后的旧日志被删掉，app.log 本身始终回到阈值以内。
        for round in 2..=7 {
            logger.log("INFO", &"y".repeat(1_100_000));
            logger.log("INFO", &format!("after-{round}"));
            assert!(
                fs::metadata(&path).unwrap().len() < 1_048_576,
                "第 {round} 次轮转后 app.log 应重新开始"
            );
        }
        assert!(gen(5).is_file(), "应保留第 5 份历史");
        assert!(!gen(6).exists(), "第 6 份及更早的历史应被清理");

        // 历史顺序要正确：编号越大越老。app.log.1 是最近一轮（第 7 次的大块日志，
        // 连同第 6 次收尾的 after-6），当前 app.log 里是 after-7。
        let newest = fs::read_to_string(gen(1)).unwrap_or_default();
        assert!(newest.contains("after-6"), "app.log.1 应是最近一轮");
        assert!(!newest.contains("after-7"), "after-7 应在当前 app.log 里");
        let current = fs::read_to_string(&path).unwrap_or_default();
        assert!(current.contains("after-7"));

        let _ = fs::remove_dir_all(&dir);
    }
}
