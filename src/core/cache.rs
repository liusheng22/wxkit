use super::{
    accounts::{wal_metadata, Db, HEADER},
    keystore::StoredKey,
    paths::{lock_file, outside_source, private_subdir, suffixed, write_private},
    sqlcipher::{decrypt_db_bytes, verify_db_key},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

#[derive(Serialize, Deserialize, PartialEq)]
struct Stamp {
    source: PathBuf,
    source_size: u64,
    source_mtime: u128,
    wal_size: Option<u64>,
    wal_mtime: Option<u128>,
    salt_hex: Option<String>,
}

impl Stamp {
    fn read(db: &Db) -> Result<Self> {
        let ns = |m: &Metadata| -> Result<u128> {
            Ok(m.modified()?.duration_since(UNIX_EPOCH)?.as_nanos())
        };
        let mut source = File::open(&db.abs_path)?;
        let m = source.metadata()?;
        let mut header = [0; 16];
        source.read_exact(&mut header)?;
        let wal = wal_metadata(&db.abs_path)?;
        Ok(Self {
            source: db.abs_path.clone(),
            source_size: m.len(),
            source_mtime: ns(&m)?,
            wal_size: wal.as_ref().map(Metadata::len),
            wal_mtime: wal.as_ref().map(ns).transpose()?,
            salt_hex: (&header != HEADER).then(|| hex::encode(header)),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Sidecar {
    stamp: Stamp,
    snapshot_size: u64,
}

pub struct Snapshot {
    pub path: PathBuf,
    _lock: File,
}

pub fn snapshot(
    source: &Path,
    cache: &Path,
    wxid: &str,
    db: &Db,
    stored: Option<&StoredKey>,
) -> Result<Snapshot> {
    let relative = Path::new("decrypted").join(wxid).join(&db.rel_path);
    let parent = private_subdir(source, cache, relative.parent().context("缓存路径无效")?)?;
    let path = parent.join(relative.file_name().context("缓存文件名无效")?);
    let sidecar = suffixed(&path, ".meta.json");
    let lock = lock_file(&parent, suffixed(&path, ".lock").file_name().unwrap())?;
    for _ in 0..3 {
        let before = Stamp::read(db)?;
        let material = match &before.salt_hex {
            Some(salt) => {
                let s = stored
                    .filter(|s| &s.salt_hex == salt)
                    .context("密钥缺失或已失效")?;
                Some((s.bytes()?, s.mode))
            }
            None => None,
        };
        let meta = fs::read(&sidecar)
            .ok()
            .and_then(|v| serde_json::from_slice::<Sidecar>(&v).ok());
        if let Some(meta) = meta.filter(|m| m.stamp == before) {
            if path
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() == meta.snapshot_size)
            {
                if let Some((key, mode)) = &material {
                    ensure!(
                        verify_db_key(&db.abs_path, key, *mode)? == Some(*mode),
                        "密钥已失效"
                    );
                }
                if Stamp::read(db)? == before {
                    return Ok(Snapshot { path, _lock: lock });
                }
                continue;
            }
        }
        let build = || -> Result<Vec<u8>> {
            let bytes = fs::read(&db.abs_path)?;
            let wal = if before.wal_size.is_some() {
                fs::read(suffixed(&db.abs_path, "-wal"))?
            } else {
                vec![]
            };
            decrypt_db_bytes(&bytes, &wal, material.as_ref().map(|(k, m)| (k, *m)))
        };
        let result = build();
        if Stamp::read(db)? != before {
            continue;
        }
        let bytes = result?;
        // 先撤下旧标记，进程在两次替换之间退出时，下次会重建。
        match fs::remove_file(&sidecar) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        write_private(&path, &bytes)?;
        let meta = Sidecar {
            stamp: before,
            snapshot_size: bytes.len() as u64,
        };
        write_private(&sidecar, &serde_json::to_vec(&meta)?)?;
        return Ok(Snapshot { path, _lock: lock });
    }
    bail!("读取期间源库或 WAL 持续变化，请重试")
}

pub fn export(source: &Path, snapshot: &Snapshot, out: &Path) -> Result<()> {
    let path = outside_source(source, out)?;
    let parent = path.parent().context("导出路径缺少父目录")?;
    // 有热日志的现有目标不能仅替换主文件。
    for suffix in ["-wal", "-shm", "-journal"] {
        ensure!(
            !suffixed(&path, suffix).try_exists()?,
            "导出目标存在 SQLite 日志文件"
        );
    }
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(&mut File::open(&snapshot.path)?, &mut temp)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}
