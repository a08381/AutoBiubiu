use fs2::FileExt;
use serde_json::{json, Value};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::PathBuf,
};

/// 与旧 Node 版共用 JSON 锁；额外文件锁由操作系统在进程退出时释放。
pub struct Lease {
    path: PathBuf,
    token: String,
    _guard: File,
}

impl Lease {
    pub fn acquire(port: u16) -> Result<Self, String> {
        Self::at(
            std::env::temp_dir()
                .join("autobiubiu")
                .join(format!("automation-{port}.lock")),
            confirm_recovery,
        )
    }

    fn at(path: PathBuf, confirm: impl Fn(&str) -> bool) -> Result<Self, String> {
        let dir = path.parent().ok_or("运行锁路径无效")?;
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let guard = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("guard"))
            .map_err(|e| e.to_string())?;
        guard
            .try_lock_exclusive()
            .map_err(|_| "另一份 AutoBiubiu 正在执行任务".to_owned())?;
        let token = format!("{}-{}", std::process::id(), crate::domain::now_ms());
        // 旧版只识别 JSON 锁，完整写入后再发布，且不能覆盖旧版刚创建的锁。
        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        temp.write_all(
            json!({"pid":std::process::id(),"token":token})
                .to_string()
                .as_bytes(),
        )
        .and_then(|_| temp.as_file().sync_all())
        .map_err(|e| e.to_string())?;
        for _ in 0..2 {
            match temp.persist_noclobber(&path) {
                Ok(_) => {
                    return Ok(Self {
                        path,
                        token,
                        _guard: guard,
                    });
                }
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    temp = e.file;
                    let bytes = fs::read(&path).map_err(|e| e.to_string())?;
                    let pid = owner_pid(&bytes);
                    if pid.is_some_and(process_alive) {
                        return Err("另一份 AutoBiubiu 正在执行任务，请先退出旧版".to_owned());
                    }
                    if pid.is_some() {
                        fs::remove_file(&path).map_err(|e| e.to_string())?;
                        continue;
                    }
                    let message = format!("运行锁损坏，请确认旧版任务已结束。\n{}", path.display());
                    if !confirm(&message) {
                        return Err(message);
                    }
                    if fs::read(&path).map_err(|e| e.to_string())? != bytes {
                        return Err("运行锁已变化，请重新检查任务状态".into());
                    }
                    fs::rename(&path, path.with_extension(format!("lock.{token}.bak")))
                        .map_err(|e| format!("备份运行锁失败：{e}"))?;
                }
                Err(error) => return Err(error.to_string()),
            }
        }
        Err("获取运行锁失败".to_owned())
    }
}

pub(crate) fn owner_pid(bytes: &[u8]) -> Option<u32> {
    let owner = serde_json::from_slice::<Value>(bytes).ok()?;
    u32::try_from(owner["pid"].as_u64()?)
        .ok()
        .filter(|pid| *pid > 0)
}

#[cfg(windows)]
fn confirm_recovery(message: &str) -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_YESNO,
    };
    let prompt: Vec<u16> = format!("{message}\n\n是否备份损坏的锁并继续？")
        .encode_utf16()
        .chain([0])
        .collect();
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            prompt.as_ptr(),
            windows_sys::w!("AutoBiubiu · 恢复运行锁"),
            MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING,
        ) == IDYES
    }
}

#[cfg(not(windows))]
fn confirm_recovery(_: &str) -> bool {
    false
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Ok(bytes) = fs::read(&self.path) {
            if let Ok(owner) = serde_json::from_slice::<Value>(&bytes) {
                if owner["token"].as_str() == Some(&self.token) {
                    let _ = fs::remove_file(&self.path);
                }
            }
        }
    }
}

#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER},
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    // 查询失败但不是“进程不存在”时，保守地视为仍在运行。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let mut code = 0;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok == 0 || code == 259
    }
}

#[cfg(not(windows))]
pub fn process_alive(pid: u32) -> bool {
    // `kill -0` 的非零退出码同时表示 ESRCH 与 EPERM；后者代表进程仍在，
    // 不能像简单的 status.success() 那样把权限不足误判为空闲锁。
    match std::process::Command::new("kill")
        .env("LC_ALL", "C")
        .args(["-0", &pid.to_string()])
        .output()
    {
        Ok(output) if output.status.success() => true,
        Ok(output) => !String::from_utf8_lossy(&output.stderr)
            .to_ascii_lowercase()
            .contains("no such process"),
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exclusive_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.lock");
        let first = Lease::at(path.clone(), |_| false).unwrap();
        assert!(Lease::at(path.clone(), |_| true).is_err());
        drop(first);
        assert!(!path.exists());
        assert!(Lease::at(path, |_| false).is_ok());
    }
    #[test]
    fn respects_legacy_live_owner_and_corrupt_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.lock");
        fs::write(&path, json!({"pid":std::process::id()}).to_string()).unwrap();
        assert!(Lease::at(path.clone(), |_| panic!()).is_err());
        fs::write(&path, "{broken").unwrap();
        let error = Lease::at(path.clone(), |_| false).err().unwrap();
        assert!(error.contains(path.to_str().unwrap()));
        assert!(Lease::at(path.clone(), |_| {
            fs::write(&path, json!({"pid":std::process::id()}).to_string()).unwrap();
            true
        })
        .is_err());
        fs::write(&path, "{broken").unwrap();
        let lease = Lease::at(path.clone(), |_| true).unwrap();
        assert_eq!(
            fs::read_to_string(path.with_extension(format!("lock.{}.bak", lease.token))).unwrap(),
            "{broken"
        );
    }
}
