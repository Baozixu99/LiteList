//! Shared transport for the two console programs. Never open the task database.
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};

pub fn data_dir(custom: Option<PathBuf>) -> Result<PathBuf, String> {
    let dir = if let Some(dir) = custom {
        if dir.as_os_str().is_empty() {
            return Err("--data-dir 缺少目录参数".into());
        }
        dir
    } else {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let parent = exe.parent().ok_or("找不到程序目录")?;
        if parent
            .join("portable.flag")
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            parent.join("data")
        } else {
            PathBuf::from(
                std::env::var_os("LOCALAPPDATA")
                    .filter(|p| !p.is_empty())
                    .ok_or("找不到本地应用数据目录")?,
            )
            .join("LiteList")
        }
    };
    // Keep the ordinary Win32 spelling used for the previous release's mutex.
    let dir = std::path::absolute(dir).map_err(|e| e.to_string())?;
    Ok(dir.components().collect())
}

pub fn request_id() -> String {
    let mut bytes = [0u8; 16];
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            16,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    assert_eq!(status, 0, "无法生成请求 ID");
    format!("{:032x}", u128::from_le_bytes(bytes))
}

pub fn call(dir: &Path, tool: &str, arguments: Value) -> Value {
    let request = json!({"tool":tool, "arguments":arguments});
    let mut response = crate::ipc::call(dir, &request).unwrap_or_else(
        |message| json!({"success":false,"error":{"code":"unavailable","message":message}}),
    );
    if let Some(key) = request["arguments"]["request_id"].as_str()
        && !request["arguments"]["claim_token"]
            .as_str()
            .is_some_and(|token| key.contains(token))
    {
        response["request_id"] = json!(key);
    }
    response
}
