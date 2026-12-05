use super::{CaptureOptions, CaptureSummary};
use crate::core::{
    accounts::Db,
    keyscan::{extract_key_candidates, MultiTargetMatcher},
    keystore::merge_verified_keys,
};
use anyhow::{anyhow, bail, Context, Result};
use dialoguer::Input;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SESSION_TOKEN_ENV: &str = "WXKIT_SESSION_TOKEN";

pub fn default_bin() -> PathBuf {
    PathBuf::from("/opt/wechat/wechat")
}

fn xdg(name: &str, fallback: PathBuf) -> PathBuf {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or(fallback)
}

pub fn storage(home: &Path) -> (PathBuf, PathBuf) {
    (
        xdg("XDG_DATA_HOME", home.join(".local/share")).join("wxkit"),
        xdg("XDG_CACHE_HOME", home.join(".cache")).join("wxkit"),
    )
}

pub fn default_data_root(home: &Path) -> Result<PathBuf> {
    let config = xdg("XDG_CONFIG_HOME", home.join(".config")).join("user-dirs.dirs");
    let text = fs::read_to_string(config).unwrap_or_default();
    let documents = text.lines().find_map(|line| {
        let value = line
            .trim()
            .strip_prefix("XDG_DOCUMENTS_DIR=")?
            .trim()
            .strip_prefix('"')?
            .strip_suffix('"')?;
        if let Some(rel) = value.strip_prefix("$HOME/") {
            return Some(home.join(rel));
        }
        if value == "$HOME" {
            return Some(home.to_owned());
        }
        let path = PathBuf::from(value);
        path.is_absolute().then_some(path)
    });
    documents
        .into_iter()
        .chain([home.join("Documents"), home.join("文档")])
        .map(|p| p.join("xwechat_files"))
        .find(|p| p.is_dir())
        .context("找不到微信数据目录，请指定 --wechat-data-dir")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MemoryRegion {
    start: u64,
    end: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessIdentity {
    pid: u32,
    process_group: u32,
    start_time: u64,
    executable: PathBuf,
}

fn parse_readable_regions(maps: &str) -> Vec<MemoryRegion> {
    maps.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let range = parts.next()?;
            let permissions = parts.next()?;
            if !permissions.starts_with('r') {
                return None;
            }
            let (start, end) = range.split_once('-')?;
            let start = u64::from_str_radix(start, 16).ok()?;
            let end = u64::from_str_radix(end, 16).ok()?;
            (end > start).then_some(MemoryRegion { start, end })
        })
        .collect()
}

fn is_wechat_process_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "wechat" | "wechatappex" | "weixin"
    )
}

fn process_name(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|name| name.trim().to_string())
}

fn parse_process_stat(pid: u32, stat: &str, executable: PathBuf) -> Option<ProcessIdentity> {
    let close_paren = stat.rfind(')')?;
    let fields: Vec<&str> = stat.get(close_paren + 1..)?.split_whitespace().collect();
    let process_group = fields.get(2)?.parse().ok()?;
    let start_time = fields.get(19)?.parse().ok()?;
    Some(ProcessIdentity {
        pid,
        process_group,
        start_time,
        executable,
    })
}

fn process_identity(pid: u32) -> Option<ProcessIdentity> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let executable = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    parse_process_stat(pid, &stat, executable)
}

fn process_belongs_to_current_user(pid: u32) -> bool {
    let Ok(self_uid) = fs::metadata("/proc/self").map(|meta| meta.uid()) else {
        return false;
    };
    fs::metadata(format!("/proc/{pid}"))
        .map(|meta| meta.uid() == self_uid)
        .unwrap_or(false)
}

/// clean 等写操作前的进程守卫：微信是否正在运行。
/// 程序路径不存在时无法定位微信（测试可注入假路径），返回 false。
pub fn wechat_running(wechat_bin: &Path) -> bool {
    wechat_bin.try_exists().unwrap_or(false) && !wechat_pids().is_empty()
}

fn wechat_pids() -> HashSet<u32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return HashSet::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
        })
        .filter(|pid| {
            process_belongs_to_current_user(*pid)
                && process_name(*pid)
                    .as_deref()
                    .is_some_and(is_wechat_process_name)
        })
        .collect()
}

fn wait_for_wechat_exit(no_interactive: bool) -> Result<()> {
    if wechat_pids().is_empty() {
        return Ok(());
    }
    if no_interactive || !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        bail!("检测到微信仍在运行：Linux 抓取密钥前请先完全退出微信后重试");
    }
    loop {
        eprintln!("检测到微信仍在运行：请完全退出微信后按回车继续。");
        let input: String = Input::new()
            .with_prompt("确认已退出微信后按回车继续（输入 q 取消）")
            .default(String::new())
            .interact_text()
            .context("读取输入失败")?;
        if input.trim().eq_ignore_ascii_case("q") {
            bail!("已取消");
        }
        if wechat_pids().is_empty() {
            return Ok(());
        }
        eprintln!("仍检测到微信进程，请确认已完全退出。");
    }
}

fn new_session_token() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!("{}-{nanos}", std::process::id())
}

fn process_has_session_token(pid: u32, token: &str) -> bool {
    let Ok(environ) = fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    let expected = format!("{SESSION_TOKEN_ENV}={token}");
    environ
        .split(|byte| *byte == 0)
        .any(|entry| entry == expected.as_bytes())
}

fn session_members(token: &str, process_group: u32, install_root: &Path) -> Vec<ProcessIdentity> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut members: Vec<ProcessIdentity> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
        })
        .filter(|pid| process_belongs_to_current_user(*pid))
        .filter_map(process_identity)
        .filter(|identity| {
            identity.executable.starts_with(install_root)
                && (process_has_session_token(identity.pid, token)
                    || identity.process_group == process_group)
        })
        .collect();
    members.sort_by_key(|identity| identity.pid);
    members
}

fn send_signal(identity: &ProcessIdentity, signal: &str) {
    if process_identity(identity.pid).as_ref() != Some(identity) {
        return;
    }
    let _ = Command::new("/bin/kill")
        .args([signal, &identity.pid.to_string()])
        .status();
}

struct LaunchedWechat {
    child: Child,
    session_token: String,
    process_group: u32,
    install_root: PathBuf,
    tracked: HashMap<u32, ProcessIdentity>,
    cleaned: bool,
}

impl LaunchedWechat {
    fn refresh(&mut self) -> Vec<ProcessIdentity> {
        let members = session_members(&self.session_token, self.process_group, &self.install_root);
        for identity in &members {
            self.tracked.insert(identity.pid, identity.clone());
        }
        members
    }

    fn has_live_members(&self) -> bool {
        self.tracked
            .values()
            .any(|identity| process_identity(identity.pid).as_ref() == Some(identity))
    }

    fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            for identity in self.refresh() {
                send_signal(&identity, "-TERM");
            }
            if self.child.try_wait().ok().flatten().is_some() && !self.has_live_members() {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
        let reap_deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < reap_deadline {
            for identity in self.refresh() {
                send_signal(&identity, "-KILL");
            }
            let _ = self.child.kill();
            if self.child.try_wait().ok().flatten().is_some() && !self.has_live_members() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for LaunchedWechat {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn append_log(path: &Path, message: &str) {
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
    {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        let _ = writeln!(file, "{message}");
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_process(
    pid: u32,
    matcher: &mut MultiTargetMatcher,
    source_root: &Path,
    data_dir: &Path,
    wxid: &str,
    db_map: &BTreeMap<&str, &Db>,
    captured: &mut usize,
    total: usize,
    deadline: Instant,
) -> Result<()> {
    const CHUNK_SIZE: usize = 1024 * 1024;
    const OVERLAP: usize = 256;

    let maps = fs::read_to_string(format!("/proc/{pid}/maps"))
        .with_context(|| format!("无法读取 /proc/{pid}/maps"))?;
    let mem = File::open(format!("/proc/{pid}/mem"))
        .with_context(|| format!("无法读取 /proc/{pid}/mem"))?;
    let mut buffer = vec![0u8; CHUNK_SIZE];

    for region in parse_readable_regions(&maps) {
        let mut offset = region.start;
        let mut tail = Vec::new();
        while offset < region.end {
            if matcher.is_empty() || Instant::now() >= deadline {
                return Ok(());
            }
            let wanted = ((region.end - offset) as usize).min(buffer.len());
            let read = match mem.read_at(&mut buffer[..wanted], offset) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            tail.extend_from_slice(&buffer[..read]);
            for candidate in extract_key_candidates(&tail) {
                let hits = matcher.try_candidate(candidate);
                for (rel, key, mode) in hits {
                    if let Some(&db) = db_map.get(rel.as_str()) {
                        if merge_verified_keys(source_root, data_dir, wxid, db, &key, mode)? {
                            *captured += 1;
                            eprintln!("已捕获 {}/{total}: {rel}", *captured);
                        }
                    }
                }
                if matcher.is_empty() {
                    return Ok(());
                }
            }
            if tail.len() > OVERLAP {
                tail.drain(..tail.len() - OVERLAP);
            }
            offset += read as u64;
        }
    }
    Ok(())
}

pub fn capture_keys(
    source_root: &Path,
    data_dir: &Path,
    _cache_dir: &Path,
    targets: &[&Db],
    opts: &CaptureOptions<'_>,
) -> Result<CaptureSummary> {
    if !opts.wechat_bin.is_file() {
        return Err(anyhow!(
            "Linux 微信程序不存在：{}",
            opts.wechat_bin.display()
        ));
    }
    let mut matcher = MultiTargetMatcher::from_dbs(targets)?;
    let total = matcher.remaining_len();
    if total == 0 {
        return Ok(CaptureSummary {
            captured: 0,
            timed_out: false,
            log_file: opts.log_file.to_path_buf(),
        });
    }

    wait_for_wechat_exit(opts.no_interactive)?;

    if let Some(parent) = opts.log_file.parent() {
        fs::create_dir_all(parent).ok();
    }
    if let Ok(mut log) = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(opts.log_file)
    {
        let _ = fs::set_permissions(opts.log_file, fs::Permissions::from_mode(0o600));
        let _ = log.write_all(b"[info] wxkit Linux key capture started\n");
    }

    let canonical_bin = fs::canonicalize(opts.wechat_bin)
        .with_context(|| format!("解析 Linux 微信程序路径失败：{}", opts.wechat_bin.display()))?;
    let install_root = canonical_bin
        .parent()
        .ok_or_else(|| anyhow!("无法确定 Linux 微信安装目录：{}", canonical_bin.display()))?
        .to_path_buf();
    let session_token = new_session_token();
    let child = Command::new(&canonical_bin)
        .env(SESSION_TOKEN_ENV, &session_token)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .with_context(|| format!("启动 Linux 微信失败：{}", opts.wechat_bin.display()))?;
    let root_pid = child.id();
    let mut launched = LaunchedWechat {
        child,
        session_token,
        process_group: root_pid,
        install_root,
        tracked: HashMap::new(),
        cleaned: false,
    };

    let db_map: BTreeMap<&str, &Db> = targets
        .iter()
        .copied()
        .map(|d| (d.rel_path.as_str(), d))
        .collect();
    let deadline = Instant::now() + opts.timeout;
    let mut captured = 0usize;
    let mut child_exited = false;
    let mut timed_out = false;

    eprintln!("已启动临时 Linux 微信实例抓取 {total} 个数据库密钥，请完成登录...");
    loop {
        let members = launched.refresh();
        for identity in &members {
            if matcher.is_empty() || Instant::now() >= deadline {
                break;
            }
            if let Err(err) = scan_process(
                identity.pid,
                &mut matcher,
                source_root,
                data_dir,
                opts.wxid,
                &db_map,
                &mut captured,
                total,
                deadline,
            ) {
                append_log(
                    opts.log_file,
                    &format!("[warn] pid={}: {err}", identity.pid),
                );
            }
        }
        if matcher.is_empty() {
            break;
        }
        if !child_exited && launched.child.try_wait().ok().flatten().is_some() {
            child_exited = true;
        }
        if child_exited && !launched.has_live_members() {
            break;
        }
        if Instant::now() >= deadline {
            timed_out = true;
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }

    Ok(CaptureSummary {
        captured,
        timed_out,
        log_file: opts.log_file.to_path_buf(),
    })
}
