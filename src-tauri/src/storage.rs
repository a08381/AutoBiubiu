use fs2::FileExt;
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
const EVENT_LOG: &str = "events.jsonl";
const EVENT_ARCHIVE: &str = "events.1.jsonl";
const EVENT_FILE_LIMIT: u64 = 5 * 1024 * 1024;
const MIGRATION_FILES: [&str; 8] = [
    "activities.json",
    "mappings.json",
    "run-history.json",
    "run.json",
    EVENT_ARCHIVE,
    EVENT_LOG,
    "settings.json",
    "app-settings.json",
];

/// 同一实例共用读写队列，跨实例由目录文件锁串行化。
#[derive(Clone)]
pub struct Storage {
    dir: Arc<PathBuf>,
    queue: Arc<Mutex<()>>,
}

impl Storage {
    pub fn new(dir: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&dir).map_err(|e| format!("建立数据目录失败：{e}"))?;
        Ok(Self {
            dir: Arc::new(dir),
            queue: Arc::new(Mutex::new(())),
        })
    }

    pub fn dir(&self) -> &Path {
        self.dir.as_path()
    }

    pub async fn read(&self, name: &str, default: Value) -> Result<Value, String> {
        let path = self.path(name)?;
        let dir = self.dir.clone();
        let guard = self.queue.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let bytes = {
                let _guard = guard;
                let _lock = directory_lock(&dir)?;
                retry_sharing_conflict(|| fs::read(&path))
            };
            match bytes {
                Ok(bytes) => serde_json::from_slice(&bytes)
                    .map_err(|e| format!("状态文件 {} 损坏：{e}", path.display())),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(default),
                Err(e) => Err(format!("读取状态文件 {} 失败：{e}", path.display())),
            }
        })
        .await
        .map_err(|e| format!("状态读取任务失败：{e}"))?
    }

    pub async fn read_events(&self) -> Result<Vec<u8>, String> {
        let dir = self.dir.clone();
        let guard = self.queue.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let _lock = directory_lock(&dir)?;
            let mut events = Vec::new();
            for name in [EVENT_ARCHIVE, EVENT_LOG] {
                let mut file = match retry_sharing_conflict(|| File::open(dir.join(name))) {
                    Ok(file) => file,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(format!("打开事件日志 {name} 失败：{e}")),
                };
                if !events.is_empty() && !events.ends_with(b"\n") {
                    events.push(b'\n');
                }
                file.read_to_end(&mut events)
                    .map_err(|e| format!("读取事件日志 {name} 失败：{e}"))?;
            }
            Ok(events)
        })
        .await
        .map_err(|e| format!("事件日志读取任务失败：{e}"))?
    }

    pub async fn write(&self, name: &str, value: &Value) -> Result<(), String> {
        let path = self.path(name)?;
        let bytes = serde_json::to_vec_pretty(value).map_err(|e| format!("状态序列化失败：{e}"))?;
        let dir = self.dir.clone();
        let guard = self.queue.clone().lock_owned().await;
        // Move the guard into the blocking operation: cancelling the caller must not
        // release serialization while its rename is still in progress.
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let _lock = directory_lock(&dir)?;
            // A damaged state is evidence, not an empty state to overwrite.
            match retry_sharing_conflict(|| fs::read(&path)) {
                Ok(old) => {
                    serde_json::from_slice::<Value>(&old)
                        .map_err(|e| format!("状态文件 {} 损坏：{e}", path.display()))?;
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(format!("读取原状态失败：{e}")),
            }
            atomic_write(&path, &bytes)
        })
        .await
        .map_err(|e| format!("状态写入任务失败：{e}"))?
    }

    pub async fn log(&self, event: &Value) -> Result<(), String> {
        let mut redacted = event.clone();
        redact_secrets(&mut redacted);
        let mut bytes =
            serde_json::to_vec(&redacted).map_err(|e| format!("日志序列化失败：{e}"))?;
        bytes.push(b'\n');
        let dir = self.dir.clone();
        let guard = self.queue.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let _lock = directory_lock(&dir)?;
            let path = dir.join(EVENT_LOG);
            let mut options = OpenOptions::new();
            options.create(true).read(true).append(true);
            private_mode(&mut options);
            let mut file = retry_sharing_conflict(|| options.open(&path))
                .map_err(|e| format!("打开日志失败：{e}"))?;
            let size = file
                .metadata()
                .map_err(|e| format!("读取日志大小失败：{e}"))?
                .len();
            if size > 0 {
                let mut last = [0];
                file.seek(SeekFrom::End(-1))
                    .and_then(|_| file.read_exact(&mut last))
                    .map_err(|e| format!("读取日志末尾失败：{e}"))?;
                let missing_newline = last[0] != b'\n';
                if size + bytes.len() as u64 + u64::from(missing_newline) > EVENT_FILE_LIMIT {
                    drop(file);
                    retry_sharing_conflict(|| fs::rename(&path, dir.join(EVENT_ARCHIVE)))
                        .map_err(|e| format!("归档事件日志失败：{e}"))?;
                    return atomic_write(&path, &bytes);
                }
                if missing_newline {
                    bytes.insert(0, b'\n');
                }
            }
            file.write_all(&bytes)
                .and_then(|_| file.sync_data())
                .map_err(|e| format!("写入日志失败：{e}"))
        })
        .await
        .map_err(|e| format!("日志写入任务失败：{e}"))?
    }

    fn path(&self, name: &str) -> Result<PathBuf, String> {
        if name.is_empty()
            || name.len() > 128
            || name.starts_with('.')
            || name.ends_with('.')
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        {
            return Err("状态文件名无效".to_owned());
        }
        let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ["COM", "LPT"].iter().any(|prefix| {
                stem.strip_prefix(prefix)
                    .map(|s| s.len() == 1 && matches!(s.as_bytes()[0], b'1'..=b'9'))
                    .unwrap_or(false)
            })
        {
            return Err("状态文件名无效".to_owned());
        }
        Ok(self.dir.join(name))
    }
}

fn private_mode(options: &mut OpenOptions) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    #[cfg(not(unix))]
    let _ = options;
}

fn directory_lock(dir: &Path) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    private_mode(&mut options);
    let file = options
        .open(dir.join(".storage.lock"))
        .map_err(|e| format!("打开存储锁失败：{e}"))?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            // Windows 的 ERROR_LOCK_VIOLATION 未必被映射为 WouldBlock，
            // 同时匹配 fs2 提供的平台锁竞争错误，保持独立 Storage 实例串行写入。
            Err(e)
                if (e.kind() == ErrorKind::WouldBlock
                    || e.raw_os_error() == fs2::lock_contended_error().raw_os_error())
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("获取存储锁失败：{e}")),
        }
    }
}

fn unique_suffix() -> String {
    format!(
        "{}-{}-{}",
        std::process::id(),
        crate::domain::now_ms(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    )
}

fn retry_sharing_conflict<T>(operation: impl Fn() -> std::io::Result<T>) -> std::io::Result<T> {
    #[cfg(windows)]
    for delay in [10, 25, 50, 100] {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
        match operation() {
            Err(e)
                if matches!(
                    e.raw_os_error().map(|code| code as u32),
                    Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
                ) =>
            {
                std::thread::sleep(Duration::from_millis(delay))
            }
            result => return result,
        }
    }
    operation()
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or_else(|| "状态文件目录无效".to_owned())?;
    let temp = parent.join(format!(".state-{}.tmp", unique_suffix()));
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    private_mode(&mut options);
    let mut file = options
        .open(&temp)
        .map_err(|e| format!("建立临时状态失败：{e}"))?;
    let result = (|| {
        file.write_all(bytes)
            .and_then(|_| file.sync_all())
            .map_err(|e| format!("写入临时状态失败：{e}"))?;
        drop(file);
        // Rust uses replace-existing rename on Windows; never remove the old file first.
        retry_sharing_conflict(|| fs::rename(&temp, path))
            .map_err(|e| format!("替换状态文件失败：{e}"))?;
        #[cfg(unix)]
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| format!("同步状态目录失败：{e}"))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn redact_secrets(value: &mut Value) {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                let key = key.to_ascii_lowercase().replace(['-', '_'], "");
                if matches!(
                    key.as_str(),
                    "cookie"
                        | "cookies"
                        | "setcookie"
                        | "authorization"
                        | "serviceticket"
                        | "csrftoken"
                        | "xcsrftoken"
                        | "accesstoken"
                        | "refreshtoken"
                ) {
                    *value = Value::String("[redacted]".to_owned());
                } else {
                    redact_secrets(value);
                }
            }
        }
        Value::Array(values) => values.iter_mut().for_each(redact_secrets),
        _ => {}
    }
}

/// Call BEFORE Storage::new. Existing destinations are left entirely untouched.
/// Only legacy user records are copied, under the cross-version run lease.
pub async fn prepare_data_directory(
    data_dir: &Path,
    legacy_dir: Option<&Path>,
    debug_port: u16,
) -> Result<(), String> {
    let data_dir = data_dir.to_owned();
    let legacy_dir = legacy_dir.map(Path::to_owned);
    tokio::task::spawn_blocking(move || {
        prepare_directory(&data_dir, legacy_dir.as_deref(), debug_port)
    })
    .await
    .map_err(|e| format!("数据迁移任务失败：{e}"))?
}

fn prepare_directory(
    data_dir: &Path,
    legacy_dir: Option<&Path>,
    debug_port: u16,
) -> Result<(), String> {
    match fs::metadata(data_dir) {
        Ok(meta) if meta.is_dir() => return Ok(()),
        Ok(_) => return Err("数据目录路径已被文件占用".to_owned()),
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("检查数据目录失败：{e}")),
    }
    let _lease = if legacy_dir.is_some() {
        Some(crate::lease::Lease::acquire(debug_port)?)
    } else {
        None
    };
    if let Some(legacy) = legacy_dir {
        check_legacy_lock(&legacy.join("automation.lock"))?;
    }
    let parent = data_dir
        .parent()
        .ok_or_else(|| "数据目录路径无效".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| format!("建立数据父目录失败：{e}"))?;
    let staging = parent.join(format!(".data-migration-{}", unique_suffix()));
    fs::create_dir(&staging).map_err(|e| format!("建立迁移暂存目录失败：{e}"))?;
    let result = (|| {
        if let Some(legacy) = legacy_dir {
            for name in MIGRATION_FILES {
                let source = legacy.join(name);
                let bytes = match fs::read(&source) {
                    Ok(bytes) => bytes,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(format!("读取旧版 {name} 失败：{e}")),
                };
                // Keep malformed files at the source and report them before installing a profile.
                if name.ends_with(".json") {
                    serde_json::from_slice::<Value>(&bytes)
                        .map_err(|e| format!("旧版状态文件 {name} 损坏：{e}"))?;
                }
                let mut options = OpenOptions::new();
                options.create_new(true).write(true);
                private_mode(&mut options);
                let mut destination = options
                    .open(staging.join(name))
                    .map_err(|e| format!("复制旧版 {name} 失败：{e}"))?;
                destination
                    .write_all(&bytes)
                    .and_then(|_| destination.sync_all())
                    .map_err(|e| format!("复制旧版 {name} 失败：{e}"))?;
            }
        }
        // Recheck after acquiring the lease. Never merge into an existing profile.
        if data_dir.exists() {
            return Ok(());
        }
        fs::rename(&staging, data_dir).map_err(|e| format!("安装迁移数据失败：{e}"))?;
        Ok(())
    })();
    // The only directory ever removed is this invocation's newly-created staging directory.
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    result
}

fn check_legacy_lock(path: &Path) -> Result<(), String> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("读取旧版运行锁 {} 失败：{e}", path.display())),
    };
    let pid = crate::lease::owner_pid(&bytes).ok_or_else(|| {
        format!(
            "旧版运行锁损坏。请确认旧版任务已结束，将以下文件改名备份后重新启动桌面版。\n{}",
            path.display()
        )
    })?;
    if crate::lease::process_alive(pid) {
        return Err("旧版仍在执行任务，请先停止旧版任务，再打开桌面版".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn missing_returns_default_but_corrupt_state_is_preserved() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().join("data")).unwrap();
        assert_eq!(
            storage
                .read("run.json", json!({"status":"idle"}))
                .await
                .unwrap()["status"],
            "idle"
        );
        fs::write(storage.dir().join("run.json"), b"broken").unwrap();
        assert!(storage.read("run.json", json!({})).await.is_err());
        assert!(storage.write("run.json", &json!({})).await.is_err());
        assert_eq!(fs::read(storage.dir().join("run.json")).unwrap(), b"broken");
    }

    #[tokio::test]
    async fn clones_and_separate_instances_serialize_atomic_writes() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let other = Storage::new(root.path().to_owned()).unwrap();
        let held = directory_lock(root.path()).unwrap();
        let read = other.read("run.json", Value::Null);
        tokio::pin!(read);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut read)
            .await
            .is_err());
        atomic_write(&root.path().join("run.json"), b"42").unwrap();
        drop(held);
        assert_eq!(read.await.unwrap(), 42);
        let mut writes = Vec::new();
        for n in 0..30 {
            let writer = if n % 2 == 0 {
                storage.clone()
            } else {
                other.clone()
            };
            writes.push(tokio::spawn(async move {
                writer
                    .write("run.json", &json!({"n":n,"padding":"x".repeat(5000)}))
                    .await
            }));
        }
        for write in writes {
            write.await.unwrap().unwrap();
        }
        let saved = storage.read("run.json", Value::Null).await.unwrap();
        assert_eq!(saved["padding"].as_str().unwrap().len(), 5000);
        storage
            .write("run.json", &json!({"final":true}))
            .await
            .unwrap();
        assert_eq!(
            storage.read("run.json", Value::Null).await.unwrap(),
            json!({"final":true})
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_state_replacement_handles_short_and_persistent_file_locks() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let path = root.path().join("run.json");
        fs::write(&path, b"1").unwrap();
        let reader = OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        let error = storage.write("run.json", &json!(2)).await.unwrap_err();
        assert!(error.contains("替换状态文件失败"), "{error}");
        assert_eq!(fs::read(&path).unwrap(), b"1");

        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(reader);
        });
        storage.write("run.json", &json!(2)).await.unwrap();
        release.join().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"2");
    }

    #[tokio::test]
    async fn logs_are_complete_lines_and_redact_session_fields() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        for n in 0..3 {
            storage
                .log(&json!({"n":n,"nested":{"Cookie":"secret","serviceTicket":"secret"}}))
                .await
                .unwrap();
        }

        let text = fs::read_to_string(root.path().join("events.jsonl")).unwrap();
        assert_eq!(text.lines().count(), 3);
        assert!(!text.contains("secret"));
        for line in text.lines() {
            assert!(serde_json::from_str::<Value>(line).is_ok());
        }
    }

    #[tokio::test]
    async fn missing_event_log_reads_as_empty() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        assert!(storage.read_events().await.unwrap().is_empty());
        storage
            .log(&json!({"time":1,"message":"test"}))
            .await
            .unwrap();
        assert_eq!(
            storage.read_events().await.unwrap(),
            b"{\"message\":\"test\",\"time\":1}\n"
        );
    }

    #[tokio::test]
    async fn rotation_preserves_partial_lines_and_reads_one_archive_before_current() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        let current = root.path().join(EVENT_LOG);
        let archive = root.path().join(EVENT_ARCHIVE);
        fs::write(&current, b"{\"n\":").unwrap();
        storage.log(&json!({"n":1})).await.unwrap();
        assert_eq!(fs::read(&current).unwrap(), b"{\"n\":\n{\"n\":1}\n");

        let mut previous = fs::read(&current).unwrap();
        previous.resize(EVENT_FILE_LIMIT as usize, b' ');
        fs::write(&current, &previous).unwrap();
        fs::create_dir(&archive).unwrap();
        assert!(storage.log(&json!({"n":2})).await.is_err());
        assert_eq!(fs::read(&current).unwrap(), previous);
        fs::remove_dir(&archive).unwrap();
        fs::write(&archive, b"old archive").unwrap();
        storage.log(&json!({"n":2})).await.unwrap();
        assert_eq!(fs::read(&archive).unwrap(), previous);
        assert_eq!(fs::read(&current).unwrap(), b"{\"n\":2}\n");
        previous.extend_from_slice(b"\n{\"n\":2}\n");
        assert_eq!(storage.read_events().await.unwrap(), previous);
    }

    #[tokio::test]
    async fn file_names_stay_in_data_directory() {
        let root = tempfile::tempdir().unwrap();
        let storage = Storage::new(root.path().to_owned()).unwrap();
        for name in [
            "",
            "..",
            "../a",
            "a/b",
            "a\\b",
            "C:stream",
            "run.json:secret",
            "NUL.json",
            ".storage.lock",
            "a.",
        ] {
            assert!(storage.write(name, &json!({})).await.is_err(), "{name}");
            assert!(storage.read(name, Value::Null).await.is_err(), "{name}");
        }
    }

    #[tokio::test]
    async fn migration_copies_only_user_records_and_never_overwrites_profile() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("legacy");
        let target = root.path().join("profile/data");
        fs::create_dir(&legacy).unwrap();
        let records = [
            ("run.json", r#"{"pending":{"kind":"draw"}}"#),
            ("events.1.jsonl", "{\"message\":\"archive\"}\n"),
            ("events.jsonl", "{\"message\":\"test\"}\n"),
            (
                "settings.json",
                r#"{"executablePath":"C:/x/biubiu.exe","debugPort":9222}"#,
            ),
            (
                "app-settings.json",
                r#"{"shutdownAfterCompletion":true,"closeBehavior":"exit"}"#,
            ),
        ];
        for (name, contents) in records {
            fs::write(legacy.join(name), contents).unwrap();
        }
        fs::write(legacy.join("research.txt"), "keep").unwrap();
        // 使用独立夹具端口，不争用真实客户端的运行锁。
        prepare_data_directory(&target, Some(&legacy), 64990)
            .await
            .unwrap();
        for (name, contents) in records {
            assert_eq!(fs::read_to_string(target.join(name)).unwrap(), contents);
        }
        assert!(!target.join("research.txt").exists());
        assert!(legacy.join("research.txt").exists());
        fs::write(target.join("run.json"), "{\"new\":true}").unwrap();
        prepare_data_directory(&target, Some(&legacy), 64990)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(target.join("run.json")).unwrap(),
            "{\"new\":true}"
        );
    }

    #[test]
    fn legacy_live_or_malformed_lock_blocks_copy() {
        let root = tempfile::tempdir().unwrap();
        let lock = root.path().join("automation.lock");
        fs::write(&lock, json!({"pid":std::process::id()}).to_string()).unwrap();
        assert!(check_legacy_lock(&lock).is_err());
        for invalid in ["", "corrupt", "{}", r#"{"pid":0}"#] {
            fs::write(&lock, invalid).unwrap();
            let error = check_legacy_lock(&lock).unwrap_err();
            assert!(error.contains(lock.to_str().unwrap()));
            assert_eq!(fs::read_to_string(&lock).unwrap(), invalid);
        }
    }
}
