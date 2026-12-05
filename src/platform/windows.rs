use super::{CaptureOptions, CaptureSummary};
use crate::core::{
    accounts::Db,
    keyscan::{extract_config_cipher_candidates, extract_key_candidates, MultiTargetMatcher},
    keystore::merge_verified_keys,
};
use anyhow::{anyhow, Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Memory::{
    VirtualQueryEx, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_EXECUTE_READ,
    PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_READONLY, PAGE_READWRITE,
    PAGE_WRITECOPY,
};
use windows_sys::Win32::System::Registry::{
    RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
};

const MAX_USER_ADDRESS: usize = 0x0000_7FFF_FFFF_FFFF;
const CHUNK_SIZE: usize = 1024 * 1024;
const OVERLAP: usize = 256;
const MAX_REGION_SIZE: usize = 1024 * 1024 * 1024;

// 微信 4.1+ 把每个已打开数据库的 key 以 x'<64hex key><32hex salt>' 形式
// 存放在 WCDB Config.Cipher 对象里，并用固定的 32 字节掩码做 XOR 混淆。
const CONFIG_CIPHER_NAME: &[u8] = b"com.Tencent.WCDB.Config.Cipher";
const CONFIG_CIPHER_XOR_MASK: [u8; 32] = [
    0xd2, 0xc7, 0x44, 0x24, 0x58, 0x02, 0x00, 0x00, 0x00, 0x48, 0x89, 0x44, 0x24, 0x50, 0x48, 0x8b,
    0x45, 0x00, 0x48, 0x84, 0x4c, 0x24, 0x48, 0x48, 0x89, 0x44, 0x25, 0x40, 0x48, 0x58, 0x4c, 0x24,
];
const CONFIG_CIPHER_BLOB_MAX: usize = 1024;

fn registry_path(root: HKEY, subkey: &str, name: Option<&str>) -> Option<PathBuf> {
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
    let name = name.map(wide);
    let mut buf = [0u16; 2048];
    let mut bytes = (buf.len() * 2) as u32;
    let result = unsafe {
        RegGetValueW(
            root,
            wide(subkey).as_ptr(),
            name.as_ref().map_or(std::ptr::null(), |v| v.as_ptr()),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if result != 0 {
        return None;
    }
    let text = String::from_utf16(&buf[..bytes as usize / 2]).ok()?;
    Some(text.trim_end_matches('\0').trim_matches('"').into())
}

pub fn default_bin() -> PathBuf {
    for exe in ["Weixin", "WeChat"] {
        let filename = format!("{exe}.exe");
        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            let install = format!(r"Software\Tencent\{exe}");
            let app = format!(r"Software\Microsoft\Windows\CurrentVersion\App Paths\{filename}");
            let paths = [
                registry_path(root, &install, Some("InstallPath")).map(|p| p.join(&filename)),
                registry_path(root, &app, None),
            ];
            if let Some(path) = paths.into_iter().flatten().find(|p| p.is_file()) {
                return path;
            }
        }
        for base in ["ProgramFiles", "ProgramFiles(x86)"]
            .into_iter()
            .filter_map(std::env::var_os)
        {
            let path = PathBuf::from(base)
                .join("Tencent")
                .join(exe)
                .join(&filename);
            if path.is_file() {
                return path;
            }
        }
    }
    "Weixin.exe".into()
}

pub fn default_data_root(home: &Path) -> Result<PathBuf> {
    [
        home.join("xwechat_files"),
        home.join("Documents/xwechat_files"),
    ]
    .into_iter()
    .find(|p| p.is_dir())
    .context("找不到微信数据目录，请指定 --wechat-data-dir")
}

pub fn storage(home: &Path) -> (PathBuf, PathBuf) {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("AppData/Local"))
        .join("wxkit");
    (base.clone(), base.join("cache"))
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !is_invalid_handle(self.0) {
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn is_invalid_handle(handle: HANDLE) -> bool {
    let raw = handle as usize;
    raw == 0 || raw == usize::MAX
}

#[derive(Debug, Clone)]
struct ProcessEntry {
    pid: u32,
    ppid: u32,
    name: String,
}

fn snapshot_processes() -> Vec<ProcessEntry> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if is_invalid_handle(snapshot) {
            return Vec::new();
        }
        let _guard = HandleGuard(snapshot);

        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

        let mut out = Vec::new();
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                let name_len = entry
                    .szExeFile
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..name_len]);
                out.push(ProcessEntry {
                    pid: entry.th32ProcessID,
                    ppid: entry.th32ParentProcessID,
                    name,
                });
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        out
    }
}

fn is_wechat_process_name(name: &str) -> bool {
    let stem = name
        .trim()
        .to_ascii_lowercase()
        .trim_end_matches(".exe")
        .to_string();
    matches!(
        stem.as_str(),
        "weixin" | "wechat" | "wechatappex" | "wechatplayer"
    )
}

/// clean 等写操作前的进程守卫：微信是否正在运行。
/// 程序路径不存在时无法定位微信（测试可注入假路径），返回 false。
pub fn wechat_running(wechat_bin: &Path) -> bool {
    wechat_bin.try_exists().unwrap_or(false) && !wechat_pids().is_empty()
}

fn wechat_pids() -> Vec<u32> {
    let mut pids: Vec<u32> = snapshot_processes()
        .into_iter()
        .filter(|entry| is_wechat_process_name(&entry.name))
        .map(|entry| entry.pid)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

fn open_process_for_read(pid: u32) -> Result<HANDLE> {
    let mut handle = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if is_invalid_handle(handle) {
        handle =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid) };
    }
    if is_invalid_handle(handle) {
        return Err(anyhow!("OpenProcess 失败（pid={pid}），可能权限不足"));
    }
    Ok(handle)
}

fn is_readable_protection(protect: u32) -> bool {
    if protect & PAGE_GUARD != 0 {
        return false;
    }
    let page = protect & 0xFF;
    matches!(
        page,
        PAGE_READONLY
            | PAGE_READWRITE
            | PAGE_WRITECOPY
            | PAGE_EXECUTE_READ
            | PAGE_EXECUTE_READWRITE
            | PAGE_EXECUTE_WRITECOPY
    )
}

fn visit_readable_chunks(
    handle: HANDLE,
    deadline: Instant,
    mut visit: impl FnMut(usize, &[u8]) -> bool,
    carry: usize,
) -> Result<()> {
    let mut buffer = vec![0u8; CHUNK_SIZE];
    let mut address: usize = 0;
    let mut pending: Vec<u8> = Vec::new();
    let mut pending_base: usize = 0;
    while address <= MAX_USER_ADDRESS {
        if Instant::now() >= deadline {
            return Ok(());
        }
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let queried = unsafe {
            VirtualQueryEx(
                handle,
                address as *const c_void,
                &mut info,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if queried == 0 {
            break;
        }
        let base = info.BaseAddress as usize;
        let size = info.RegionSize;
        let Some(next) = base.checked_add(size) else {
            break;
        };
        let next = next.max(address + 1);

        if info.State == MEM_COMMIT
            && is_readable_protection(info.Protect)
            && size > 0
            && size <= MAX_REGION_SIZE
        {
            let end = (base + size).min(MAX_USER_ADDRESS + 1);
            let mut offset = base;
            while offset < end {
                if Instant::now() >= deadline {
                    return Ok(());
                }
                let wanted = (end - offset).min(buffer.len());
                let mut read = 0usize;
                let ok = unsafe {
                    ReadProcessMemory(
                        handle,
                        offset as *const c_void,
                        buffer.as_mut_ptr() as *mut c_void,
                        wanted,
                        &mut read,
                    )
                };
                if ok == 0 || read == 0 {
                    break;
                }
                if pending.is_empty() {
                    pending_base = offset;
                }
                pending.extend_from_slice(&buffer[..read]);
                if !visit(pending_base, &pending) {
                    return Ok(());
                }
                if pending.len() > carry {
                    let drop = pending.len() - carry;
                    pending.drain(..drop);
                    pending_base += drop;
                }
                offset += read;
            }
            pending.clear();
        }
        address = next;
    }
    Ok(())
}

fn read_remote(handle: HANDLE, base: usize, size: usize) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; size];
    let mut read = 0usize;
    let ok = unsafe {
        ReadProcessMemory(
            handle,
            base as *const c_void,
            buf.as_mut_ptr() as *mut c_void,
            size,
            &mut read,
        )
    };
    if ok == 0 || read != size {
        return None;
    }
    Some(buf)
}

fn remote_u64(data: &[u8], offset: usize) -> u64 {
    if offset + 8 > data.len() {
        return 0;
    }
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

fn persist_hits(
    source_root: &Path,
    data_dir: &Path,
    wxid: &str,
    db_map: &BTreeMap<&str, &Db>,
    hits: Vec<(String, [u8; 32], crate::core::sqlcipher::KeyMode)>,
    captured: &mut usize,
    total: usize,
) -> Result<()> {
    for (rel, key, mode) in hits {
        if let Some(&db) = db_map.get(rel.as_str()) {
            if merge_verified_keys(source_root, data_dir, wxid, db, &key, mode)? {
                *captured += 1;
                eprintln!("已捕获 {}/{total}: {rel}", *captured);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scan_process_for_config_cipher_keys(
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
    let handle = open_process_for_read(pid)?;
    let _guard = HandleGuard(handle);

    let mut needle_addresses: HashSet<u64> = HashSet::new();
    visit_readable_chunks(
        handle,
        deadline,
        |base, data| {
            if data.len() < CONFIG_CIPHER_NAME.len() {
                return true;
            }
            let mut pos = data
                .windows(CONFIG_CIPHER_NAME.len())
                .position(|w| w == CONFIG_CIPHER_NAME);
            while let Some(p) = pos {
                needle_addresses.insert((base + p) as u64);
                pos = data[p + 1..]
                    .windows(CONFIG_CIPHER_NAME.len())
                    .position(|w| w == CONFIG_CIPHER_NAME)
                    .map(|rp| p + 1 + rp);
            }
            true
        },
        CONFIG_CIPHER_NAME.len() - 1,
    )?;
    if needle_addresses.is_empty() {
        return Ok(());
    }

    let mut seen_blobs: HashSet<Vec<u8>> = HashSet::new();
    let mut persist_err: Option<anyhow::Error> = None;
    visit_readable_chunks(
        handle,
        deadline,
        |base, data| {
            if matcher.is_empty() || persist_err.is_some() || data.len() < 16 {
                return false;
            }
            for off in 0..=data.len() - 16 {
                let ptr = remote_u64(data, off);
                if !needle_addresses.contains(&ptr) {
                    continue;
                }
                if remote_u64(data, off + 8) != CONFIG_CIPHER_NAME.len() as u64 {
                    continue;
                }
                let qaddr = base + off;
                let Some(node) = read_remote(handle, qaddr.saturating_sub(0x10), 0x50) else {
                    continue;
                };
                if remote_u64(&node, 0x18) != CONFIG_CIPHER_NAME.len() as u64 {
                    continue;
                }
                let config_ptr = remote_u64(&node, 0x28) as usize;
                if !(0x10000..MAX_USER_ADDRESS).contains(&config_ptr) {
                    continue;
                }
                let Some(obj) = read_remote(handle, config_ptr + 0x88, 0x28) else {
                    continue;
                };
                let data_ptr = remote_u64(&obj, 0x8) as usize;
                let data_len = remote_u64(&obj, 0x10) as usize;
                if data_len == 0
                    || data_len > CONFIG_CIPHER_BLOB_MAX
                    || !(0x10000..MAX_USER_ADDRESS).contains(&data_ptr)
                {
                    continue;
                }
                let Some(blob) = read_remote(handle, data_ptr, data_len) else {
                    continue;
                };
                if !seen_blobs.insert(blob.clone()) {
                    continue;
                }
                for candidate in extract_config_cipher_candidates(&blob, &CONFIG_CIPHER_XOR_MASK) {
                    let hits = matcher.try_candidate(candidate);
                    if !hits.is_empty() {
                        if let Err(err) =
                            persist_hits(source_root, data_dir, wxid, db_map, hits, captured, total)
                        {
                            persist_err = Some(err);
                            return false;
                        }
                        if matcher.is_empty() {
                            return false;
                        }
                    }
                }
            }
            true
        },
        16,
    )?;
    if let Some(err) = persist_err {
        return Err(err);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn scan_process_for_plain_keys(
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
    let handle = open_process_for_read(pid)?;
    let _guard = HandleGuard(handle);

    let mut persist_err: Option<anyhow::Error> = None;
    visit_readable_chunks(
        handle,
        deadline,
        |_base, data| {
            if matcher.is_empty() || persist_err.is_some() {
                return false;
            }
            for candidate in extract_key_candidates(data) {
                let hits = matcher.try_candidate(candidate);
                if !hits.is_empty() {
                    if let Err(err) =
                        persist_hits(source_root, data_dir, wxid, db_map, hits, captured, total)
                    {
                        persist_err = Some(err);
                        return false;
                    }
                    if matcher.is_empty() {
                        return false;
                    }
                }
            }
            true
        },
        OVERLAP,
    )?;
    if let Some(err) = persist_err {
        return Err(err);
    }
    Ok(())
}

struct LaunchedWechat {
    child: Child,
    root_pid: u32,
    cleaned: bool,
}

impl LaunchedWechat {
    fn new(wechat_bin: &Path) -> Result<Self> {
        let child = Command::new(wechat_bin)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("启动微信失败：{}", wechat_bin.display()))?;
        let root_pid = child.id();
        Ok(Self {
            child,
            root_pid,
            cleaned: false,
        })
    }

    fn refresh(&self) -> Vec<u32> {
        let snapshot = snapshot_processes();
        let mut members = Vec::new();
        let mut frontier = vec![self.root_pid];
        let mut seen = HashSet::new();
        while let Some(pid) = frontier.pop() {
            if !seen.insert(pid) {
                continue;
            }
            members.push(pid);
            for entry in &snapshot {
                if entry.ppid == pid && is_wechat_process_name(&entry.name) {
                    frontier.push(entry.pid);
                }
            }
        }
        members.sort_unstable();
        members.dedup();
        members
    }

    fn has_exited(&mut self) -> bool {
        self.child.try_wait().ok().flatten().is_some() && self.refresh().is_empty()
    }

    fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        self.cleaned = true;
        kill_process_tree(self.root_pid);
        let _ = self.child.wait();
    }
}

impl Drop for LaunchedWechat {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn kill_process_tree(pid: u32) {
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn append_log(path: &Path, message: &str) {
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{message}");
    }
}

pub fn capture_keys(
    source_root: &Path,
    data_dir: &Path,
    _cache_dir: &Path,
    targets: &[&Db],
    opts: &CaptureOptions<'_>,
) -> Result<CaptureSummary> {
    let mut matcher = MultiTargetMatcher::from_dbs(targets)?;
    let total = matcher.remaining_len();
    if total == 0 {
        return Ok(CaptureSummary {
            captured: 0,
            timed_out: false,
            log_file: opts.log_file.to_path_buf(),
        });
    }

    if let Some(parent) = opts.log_file.parent() {
        fs::create_dir_all(parent).ok();
    }
    let _ = fs::write(opts.log_file, "[info] wxkit Windows key capture started\n");

    let db_map: BTreeMap<&str, &Db> = targets
        .iter()
        .copied()
        .map(|d| (d.rel_path.as_str(), d))
        .collect();
    let deadline = Instant::now() + opts.timeout;
    let mut captured = 0usize;

    let running_pids = wechat_pids();
    let mut launched: Option<LaunchedWechat> = None;
    if running_pids.is_empty() {
        eprintln!("未检测到运行中的微信，正在启动临时实例抓取 {total} 个数据库密钥...");
        launched = Some(LaunchedWechat::new(opts.wechat_bin)?);
    } else {
        eprintln!("正在扫描运行中的微信进程以抓取 {total} 个数据库密钥（无需退出微信）...");
    }

    let mut timed_out = false;
    loop {
        let pids = if let Some(ref proc_guard) = launched {
            proc_guard.refresh()
        } else {
            wechat_pids()
        };

        for pid in pids {
            if matcher.is_empty() || Instant::now() >= deadline {
                break;
            }
            if let Err(err) = scan_process_for_config_cipher_keys(
                pid,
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
                    &format!("[warn] cipher scan pid={pid}: {err}"),
                );
            }
            if matcher.is_empty() || Instant::now() >= deadline {
                break;
            }
            if let Err(err) = scan_process_for_plain_keys(
                pid,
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
                    &format!("[warn] plain scan pid={pid}: {err}"),
                );
            }
        }

        if matcher.is_empty() {
            break;
        }
        if let Some(ref mut proc_guard) = launched {
            if proc_guard.has_exited() {
                break;
            }
        } else if wechat_pids().is_empty() {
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
