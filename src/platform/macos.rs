use super::{CaptureOptions, CaptureSummary};
use crate::core::{accounts::Db, keystore::merge_verified_keys, sqlcipher::KeyMode};
use anyhow::{anyhow, bail, Context, Result};
use dialoguer::Input;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::NamedTempFile;

static WXKIT_KEY_DUMPER_DYLIB: &[u8] = include_bytes!(env!("WXKIT_KEY_DUMPER_DYLIB_PATH"));

pub fn default_bin() -> PathBuf {
    PathBuf::from("/Applications/WeChat.app")
}

pub fn default_data_root(home: &Path) -> Result<PathBuf> {
    Ok(home.join("Library/Containers/com.tencent.xinWeChat/Data/Documents/xwechat_files"))
}

pub fn storage(home: &Path) -> (PathBuf, PathBuf) {
    (
        home.join("Library/Application Support/wxkit"),
        home.join("Library/Caches/wxkit"),
    )
}

struct TempDylib {
    file: NamedTempFile,
}

impl TempDylib {
    fn new() -> Result<Self> {
        let mut file = tempfile::Builder::new()
            .prefix("wxkit_key_dumper_")
            .suffix(".dylib")
            .tempfile()
            .context("创建临时 dylib 文件失败")?;
        file.write_all(WXKIT_KEY_DUMPER_DYLIB)
            .context("写入临时 dylib 失败")?;
        file.flush().ok();
        Ok(Self { file })
    }

    fn path(&self) -> &Path {
        self.file.path()
    }
}

struct ChildGuard {
    child: Child,
    terminated: bool,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self {
            child,
            terminated: false,
        }
    }

    fn has_exited(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_some()
    }

    fn terminate(&mut self) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        let _ = Command::new("/bin/kill")
            .arg("-TERM")
            .arg(self.child.id().to_string())
            .status();
        for _ in 0..10 {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            thread::sleep(Duration::from_millis(300));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// clean 等写操作前的进程守卫：微信是否正在运行。
/// 以传入程序路径构造匹配串；路径不存在时无法定位程序，返回 false。
pub fn wechat_running(wechat_bin: &Path) -> bool {
    if !wechat_bin.try_exists().unwrap_or(false) {
        return false;
    }
    wechat_is_running(wechat_bin)
}

fn wechat_is_running(wechat_app: &Path) -> bool {
    let mut needles: Vec<String> = vec![format!("{}/", wechat_app.display())];
    if wechat_app
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name.ends_with(".app"))
    {
        needles.push(format!("{}/Contents/", wechat_app.display()));
    } else {
        for ancestor in wechat_app.ancestors() {
            if ancestor
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|name| name.ends_with(".app"))
            {
                needles.push(format!("{}/Contents/", ancestor.display()));
                break;
            }
        }
    }

    let Ok(out) = Command::new("/bin/ps").args(["-A", "-o", "args="]).output() else {
        return false;
    };
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .any(|line| needles.iter().any(|needle| line.contains(needle)))
}

fn wait_for_wechat_exit(wechat_app: &Path, no_interactive: bool) -> Result<()> {
    if !wechat_is_running(wechat_app) {
        return Ok(());
    }
    if no_interactive || !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        bail!("检测到微信仍在运行：macOS 抓取密钥前请先完全退出微信后重试");
    }

    loop {
        eprintln!("检测到微信仍在运行：必须先完全退出微信才能继续抓取密钥。");
        let input: String = Input::new()
            .with_prompt("确认已退出微信后按回车继续（输入 q 取消）")
            .default(String::new())
            .interact_text()
            .context("读取输入失败")?;
        if input.trim().eq_ignore_ascii_case("q") {
            bail!("已取消");
        }
        if !wechat_is_running(wechat_app) {
            return Ok(());
        }
        eprintln!("仍检测到微信进程，请确认已完全退出。");
    }
}

fn codesign_is_adhoc(app_path: &Path) -> bool {
    let Ok(out) = Command::new("/usr/bin/codesign")
        .arg("-dvv")
        .arg(app_path)
        .output()
    else {
        return false;
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    text.contains("Signature=adhoc")
}

fn read_bundle_version(app_path: &Path) -> Option<String> {
    let plist = app_path.join("Contents/Info.plist");
    if !plist.is_file() {
        return None;
    }
    let out = Command::new("/usr/bin/plutil")
        .args(["-extract", "CFBundleVersion", "raw"])
        .arg(&plist)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let version = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!version.is_empty()).then_some(version)
}

fn ensure_wechat_runnable_copy(src_app: &Path, cache_dir: &Path) -> Result<PathBuf> {
    if codesign_is_adhoc(src_app) {
        return Ok(src_app.to_path_buf());
    }

    let cache_app = cache_dir.join("WeChat.app");
    fs::create_dir_all(cache_dir).context("创建缓存目录失败")?;

    let src_ver = read_bundle_version(src_app);
    let dst_ver = read_bundle_version(&cache_app);
    if src_ver != dst_ver || !cache_app.exists() {
        eprintln!("准备 WeChat 副本（首次需要一点时间）...");
        let _ = fs::remove_dir_all(&cache_app);
        let status = Command::new("/bin/cp")
            .arg("-R")
            .arg(src_app)
            .arg(&cache_app)
            .status()
            .context("复制 WeChat.app 失败")?;
        if !status.success() {
            bail!("复制 WeChat.app 失败");
        }
        let _ = Command::new("/usr/bin/xattr")
            .arg("-cr")
            .arg(&cache_app)
            .status();
    }

    if !codesign_is_adhoc(&cache_app) {
        eprintln!("对 WeChat 副本进行 ad-hoc 重签名（用于 DYLD 注入）...");
        let status = Command::new("/usr/bin/codesign")
            .args(["--force", "--deep", "--sign", "-"])
            .arg(&cache_app)
            .status()
            .context("codesign 失败")?;
        if !status.success() {
            bail!("重签名失败（codesign exit != 0）");
        }
    }

    Ok(cache_app)
}

fn create_private_file(path: &Path, contents: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    file.write_all(contents)?;
    file.flush()?;
    Ok(())
}

fn parse_key_line(line: &str) -> Option<(&str, KeyMode, [u8; 32])> {
    let mut parts = line.trim_end_matches(['\r', '\n']).split('\t');
    let rel = parts.next()?;
    let mode = match parts.next()? {
        "raw" => KeyMode::Raw,
        "passphrase" => KeyMode::Passphrase,
        _ => return None,
    };
    let key_hex = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let mut key = [0u8; 32];
    hex::decode_to_slice(key_hex, &mut key).ok()?;
    Some((rel, mode, key))
}

pub fn capture_keys(
    source_root: &Path,
    data_dir: &Path,
    cache_dir: &Path,
    targets: &[&Db],
    opts: &CaptureOptions<'_>,
) -> Result<CaptureSummary> {
    if !opts.wechat_bin.exists() {
        return Err(anyhow!("WeChat.app 不存在：{}", opts.wechat_bin.display()));
    }

    let mut pending: BTreeMap<&str, &Db> = targets
        .iter()
        .copied()
        .filter(|db| !db.is_plaintext && db.salt_hex.is_some())
        .map(|db| (db.rel_path.as_str(), db))
        .collect();
    if pending.is_empty() {
        return Ok(CaptureSummary {
            captured: 0,
            timed_out: false,
            log_file: opts.log_file.to_path_buf(),
        });
    }

    wait_for_wechat_exit(opts.wechat_bin, opts.no_interactive)?;

    if let Some(parent) = opts.log_file.parent() {
        fs::create_dir_all(parent).ok();
    }
    let _ = create_private_file(opts.log_file, b"[info] wxkit macOS key capture started\n");

    let work_dir = tempfile::Builder::new()
        .prefix("wxkit_sync_")
        .tempdir()
        .context("创建临时工作目录失败")?;
    fs::set_permissions(work_dir.path(), fs::Permissions::from_mode(0o700))?;

    let manifest_path = work_dir.path().join("manifest.tsv");
    let mut manifest = String::new();
    for db in pending.values() {
        if let Some(salt_hex) = &db.salt_hex {
            manifest.push_str(salt_hex);
            manifest.push('\t');
            manifest.push_str(&db.rel_path);
            manifest.push('\n');
        }
    }
    create_private_file(&manifest_path, manifest.as_bytes())?;

    let keys_out_path = work_dir.path().join("keys.tsv");
    create_private_file(&keys_out_path, b"")?;

    let dylib = TempDylib::new()?;
    let run_app = ensure_wechat_runnable_copy(opts.wechat_bin, cache_dir)?;

    let total = pending.len();
    eprintln!("即将启动临时 WeChat 副本抓取 {total} 个数据库的密钥...");
    eprintln!("请在弹出的微信中完成登录（如需表情库请打开一次表情面板；如需历史消息分片请滚动对应聊天）。");

    let child = Command::new(run_app.join("Contents/MacOS/WeChat"))
        .env("WXKIT_SALT_MANIFEST", &manifest_path)
        .env("WXKIT_KEYS_OUT", &keys_out_path)
        .env("WXKIT_KEY_LOG", opts.log_file)
        .env("DYLD_INSERT_LIBRARIES", dylib.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("启动 WeChat 失败")?;
    let mut guard = ChildGuard::new(child);

    let deadline = Instant::now() + opts.timeout;
    let mut processed_lines = 0usize;
    let mut captured = 0usize;
    let mut timed_out = false;

    loop {
        if let Ok(content) = fs::read_to_string(&keys_out_path) {
            let lines: Vec<&str> = content.lines().collect();
            if lines.len() > processed_lines {
                for line in &lines[processed_lines..] {
                    if let Some((rel, mode, key)) = parse_key_line(line) {
                        if let Some(&db) = pending.get(rel) {
                            if merge_verified_keys(
                                source_root,
                                data_dir,
                                opts.wxid,
                                db,
                                &key,
                                mode,
                            )? {
                                pending.remove(rel);
                                captured += 1;
                                eprintln!("已捕获 {captured}/{total}: {rel}");
                            }
                        }
                    }
                }
                processed_lines = lines.len();
            }
        }

        if pending.is_empty() {
            thread::sleep(Duration::from_millis(1500));
            break;
        }
        if guard.has_exited() {
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }

    guard.terminate();

    Ok(CaptureSummary {
        captured,
        timed_out,
        log_file: opts.log_file.to_path_buf(),
    })
}
