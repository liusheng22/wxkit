use super::{
    accounts::{Db, HEADER},
    paths::{lock_file, now, private_subdir, write_private},
    sqlcipher::{read_page, verify_page_key, KeyMode},
};
use anyhow::{anyhow, ensure, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, io, path::Path};

#[derive(Serialize, Deserialize)]
pub struct StoredKey {
    key_hex: String,
    pub mode: KeyMode,
    pub salt_hex: String,
    verified_at: u64,
}

impl StoredKey {
    pub fn bytes(&self) -> Result<[u8; 32]> {
        let mut key = [0; 32];
        hex::decode_to_slice(&self.key_hex, &mut key)
            .map_err(|_| anyhow!("密钥库中的记录格式无效"))?;
        Ok(key)
    }
}

#[derive(Serialize, Deserialize)]
pub struct Store {
    version: u32,
    wxid: String,
    updated_at: u64,
    pub keys: BTreeMap<String, StoredKey>,
}

impl Store {
    pub fn load(base: &Path, wxid: &str) -> Result<Self> {
        let path = base.join("accounts").join(wxid).join("keys.json");
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(Self {
                    version: 1,
                    wxid: wxid.to_owned(),
                    updated_at: 0,
                    keys: BTreeMap::new(),
                })
            }
            Err(e) => return Err(e.into()),
        };
        // serde 的具体错误可能包含输入文本。
        let store: Self = serde_json::from_slice(&bytes).map_err(|_| anyhow!("密钥库格式无效"))?;
        ensure!(
            store.version == 1 && store.wxid == wxid,
            "密钥库版本或账号不匹配"
        );
        Ok(store)
    }
}

pub fn merge_verified_keys(
    source: &Path,
    base: &Path,
    wxid: &str,
    db: &Db,
    key: &[u8; 32],
    hint: KeyMode,
) -> Result<bool> {
    let page = read_page(&db.abs_path)?;
    let Some(mode) = verify_page_key(&page, key, hint) else {
        return Ok(false);
    };
    let dir = private_subdir(source, base, &Path::new("accounts").join(wxid))?;
    let _lock = lock_file(&dir, "keys.lock".as_ref())?;
    let mut store = Store::load(base, wxid)?;
    let timestamp = now();
    store.keys.insert(
        db.rel_path.clone(),
        StoredKey {
            key_hex: hex::encode(key),
            mode,
            salt_hex: hex::encode(&page[..16]),
            verified_at: timestamp,
        },
    );
    store.updated_at = timestamp;
    write_private(&dir.join("keys.json"), &serde_json::to_vec_pretty(&store)?)?;
    Ok(true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Plaintext,
    Valid,
    Stale,
    Missing,
}

pub fn inspect_db_key_status(db: &Db, store: &Store) -> Result<Status> {
    let page = read_page(&db.abs_path)?;
    if page.starts_with(HEADER) {
        return Ok(Status::Plaintext);
    }
    let Some(stored) = store.keys.get(&db.rel_path) else {
        return Ok(Status::Missing);
    };
    if stored.salt_hex != hex::encode(&page[..16]) {
        return Ok(Status::Stale);
    }
    let Ok(key) = stored.bytes() else {
        return Ok(Status::Stale);
    };
    if verify_page_key(&page, &key, stored.mode) == Some(stored.mode) {
        Ok(Status::Valid)
    } else {
        Ok(Status::Stale)
    }
}
