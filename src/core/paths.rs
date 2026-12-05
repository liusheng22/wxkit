use anyhow::{bail, ensure, Context, Result};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;

pub fn home() -> Result<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(name)
        .map(PathBuf::from)
        .context("无法定位用户目录")
}

pub fn data_root(explicit: Option<&Path>) -> Result<PathBuf> {
    let path = match explicit {
        Some(path) => path.to_owned(),
        None => crate::platform::default_data_root(&home()?)?,
    };
    ensure!(
        path.is_dir(),
        "找不到微信数据目录，请指定 --wechat-data-dir"
    );
    Ok(path.canonicalize()?)
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

// 逐段解析实际父目录，包括符号链接、尚未创建的目录和 ..。
// 在创建目录或临时文件之前完成检查。
fn resolve_path(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            part => {
                resolved.push(part.as_os_str());
                if matches!(part, Component::Normal(_)) {
                    match fs::symlink_metadata(&resolved) {
                        Ok(_) => resolved = resolved.canonicalize()?,
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }
    }
    Ok(resolved)
}

pub fn resolve(path: &Path) -> Result<PathBuf> {
    resolve_path(path)
}

pub fn outside_source(source: &Path, path: &Path) -> Result<PathBuf> {
    let source = resolve_path(source)?;
    let exists = source.try_exists()?;
    let resolved = resolve_path(path)?;
    for ancestor in resolved.ancestors() {
        if ancestor == source
            || (exists && same_directory(ancestor, &source)?)
            || (!exists
                && cfg!(any(target_os = "macos", windows))
                && ancestor.to_string_lossy().to_lowercase()
                    == source.to_string_lossy().to_lowercase())
        {
            bail!("目标路径位于微信数据目录内");
        }
    }
    Ok(resolved)
}

#[cfg(unix)]
fn same_directory(path: &Path, source: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let metadata = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let source = fs::metadata(source)?;
    Ok(metadata.dev() == source.dev() && metadata.ino() == source.ino())
}

#[cfg(windows)]
fn same_directory(path: &Path, source: &Path) -> Result<bool> {
    Ok(path.to_string_lossy().to_lowercase() == source.to_string_lossy().to_lowercase())
}

fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    ensure!(fs::symlink_metadata(path)?.is_dir(), "私有目录路径无效");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

// 私有目录树只接受真实目录。不要通过遗留的符号链接写入源库或修改其权限。
pub fn private_subdir(source: &Path, base: &Path, relative: &Path) -> Result<PathBuf> {
    let mut dir = outside_source(source, base)?;
    if let Ok(meta) = fs::symlink_metadata(base) {
        ensure!(meta.is_dir(), "私有目录路径无效");
    }
    private_dir(&dir)?;
    for part in relative.components() {
        let Component::Normal(name) = part else {
            bail!("私有目录名无效");
        };
        dir.push(name);
        outside_source(source, &dir)?;
        private_dir(&dir)?;
    }
    Ok(dir)
}

pub fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("目标路径缺少父目录")?;
    let mut file = NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

pub fn lock_file(dir: &Path, name: &OsStr) -> Result<File> {
    let path = dir.join(name);
    if let Ok(meta) = fs::symlink_metadata(&path) {
        ensure!(meta.is_file(), "锁文件路径无效");
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    file.lock()?;
    Ok(file)
}
