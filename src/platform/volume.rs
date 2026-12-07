use anyhow::{Context, Result};
use std::path::Path;

#[cfg(unix)]
pub fn volume_available_bytes(path: &Path) -> Result<u64> {
    use anyhow::ensure;
    use std::process::Command;

    let path = path.canonicalize().context("无法定位磁盘卷路径")?;
    let output = Command::new("df")
        .env("LC_ALL", "C")
        .arg("-Pk")
        .arg(path)
        .output()
        .context("无法运行 df 读取磁盘卷可用空间")?;
    ensure!(output.status.success(), "df 无法读取磁盘卷可用空间");
    df_available_bytes(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(unix)]
fn df_available_bytes(output: &str) -> Result<u64> {
    use anyhow::ensure;

    // POSIX df -Pk 使用 1024 字节块。文件系统名与挂载路径都可能含空格，
    // 因此通过容量百分比定位三个连续的数值列。
    let fields = output.lines().skip(1).flat_map(str::split_whitespace);
    let fields: Vec<_> = fields.collect();
    let mut matches = fields.windows(4).filter_map(|columns| {
        columns[0].parse::<u64>().ok()?;
        columns[1].parse::<u64>().ok()?;
        let available = columns[2].parse::<i128>().ok()?;
        columns[3].strip_suffix('%')?.parse::<i64>().ok()?;
        Some(available)
    });
    let blocks = matches.next().context("无法解析 df 的可用空间列")?;
    ensure!(matches.next().is_none(), "df 的可用空间列不唯一");
    u64::try_from(blocks.max(0))?
        .checked_mul(1024)
        .context("磁盘卷可用空间超出计数范围")
}

#[cfg(windows)]
pub fn volume_available_bytes(path: &Path) -> Result<u64> {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let path = path.canonicalize().context("无法定位磁盘卷路径")?;
    let path = path.join("");
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    // SAFETY: wide 以 NUL 结尾，在函数返回前有效。available 是有效的输出地址。
    let success = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error()).context("无法读取磁盘卷可用空间");
    }
    Ok(available)
}

#[cfg(all(test, unix))]
mod tests {
    use super::df_available_bytes;

    #[test]
    fn reads_available_from_posix_df_with_spaces_in_names() -> anyhow::Result<()> {
        let output = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                      Shared disk 21330 13000 1023 90% /Volumes/Shared disk\n";
        assert_eq!(df_available_bytes(output)?, 1023 * 1024);
        let full = output.replace("1023 90%", "-2 101%");
        assert_eq!(df_available_bytes(&full)?, 0);
        Ok(())
    }
}
