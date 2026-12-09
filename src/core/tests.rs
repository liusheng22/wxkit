use super::{
    accounts::{self, Scope, HEADER},
    cache,
    keystore::{self, Status, Store},
    paths::suffixed,
    sqlcipher::{self, KeyMode},
    wal,
};
use aes::Aes256;
use anyhow::{bail, Result};
use cbc::cipher::{block_padding::NoPadding, BlockEncryptMut, KeyIvInit};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac_array;
use rusqlite::Connection;
use sha2::Sha512;
use std::{fs, path::Path};

const SIZE: usize = 4096;
const KEY: [u8; 32] = [0x96; 32];

fn plain_image(byte: u8) -> Vec<u8> {
    let mut page = vec![byte; SIZE];
    page[..16].copy_from_slice(HEADER);
    page[16..20].copy_from_slice(&[16, 0, 1, 1]);
    page[20] = 80;
    page[4016..].fill(0);
    page
}

fn encrypt(plain: &[u8], salt: [u8; 16], mode: KeyMode) -> Vec<u8> {
    let data_key = match mode {
        KeyMode::Raw => KEY,
        KeyMode::Passphrase => pbkdf2_hmac_array::<Sha512, 32>(&KEY, &salt, 256_000),
    };
    let mut mac_salt = salt;
    for byte in &mut mac_salt {
        *byte ^= 0x3a;
    }
    let mac_key = pbkdf2_hmac_array::<Sha512, 32>(&data_key, &mac_salt, 2);
    let mut image = plain.to_vec();
    for (index, page) in image.as_chunks_mut::<SIZE>().0.iter_mut().enumerate() {
        let number = index as u32 + 1;
        let iv = [0xb3; 16];
        let start = if index == 0 {
            page[..16].copy_from_slice(&salt);
            16
        } else {
            0
        };
        let body = &mut page[start..4016];
        cbc::Encryptor::<Aes256>::new(&data_key.into(), &iv.into())
            .encrypt_padded_mut::<NoPadding>(body, body.len())
            .unwrap();
        page[4016..4032].copy_from_slice(&iv);
        let mut mac = Hmac::<Sha512>::new_from_slice(&mac_key).unwrap();
        mac.update(&page[start..4032]);
        mac.update(&number.to_le_bytes());
        page[4032..].copy_from_slice(&mac.finalize().into_bytes());
    }
    image
}

#[test]
fn two_page_cipher_roundtrip_and_authentication() -> Result<()> {
    let plain = [plain_image(12), plain_image(34)].concat();
    for mode in [KeyMode::Passphrase, KeyMode::Raw] {
        let mut image = encrypt(&plain, [3; 16], mode);
        assert_eq!(
            sqlcipher::verify_page_key(&image[..SIZE], &KEY, KeyMode::Raw),
            Some(mode)
        );
        assert_eq!(
            sqlcipher::decrypt_db_bytes(&image, &[], Some((&KEY, mode)))?,
            plain
        );
        image[SIZE + 93] ^= 1;
        assert!(sqlcipher::decrypt_db_bytes(&image, &[], Some((&KEY, mode))).is_err());
        image[4040] ^= 1;
        assert_eq!(sqlcipher::verify_page_key(&image[..SIZE], &KEY, mode), None);
    }
    Ok(())
}

// 帧头字段和存储的校验和总是大端，包括 little-endian magic。
fn wal_file(big: bool, frames: &[(u32, u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![0; 32];
    let magic = if big { 0x377f0683_u32 } else { 0x377f0682 };
    out[..4].copy_from_slice(&magic.to_be_bytes());
    out[4..8].copy_from_slice(&3007000_u32.to_be_bytes());
    out[8..12].copy_from_slice(&(SIZE as u32).to_be_bytes());
    out[16..24].copy_from_slice(b"wal test");
    let mut chain = wal::wal_checksum(&out[..24], 0, 0, big);
    out[24..28].copy_from_slice(&chain.0.to_be_bytes());
    out[28..32].copy_from_slice(&chain.1.to_be_bytes());
    for (pg, commit, image) in frames {
        let mut frame = Vec::new();
        frame.extend(pg.to_be_bytes());
        frame.extend(commit.to_be_bytes());
        let mid = wal::wal_checksum(&frame, chain.0, chain.1, big);
        chain = wal::wal_checksum(image, mid.0, mid.1, big);
        frame.extend(b"wal test");
        frame.extend(chain.0.to_be_bytes());
        frame.extend(chain.1.to_be_bytes());
        frame.extend(image);
        out.extend(frame);
    }
    out
}

#[test]
fn wal_chain_commit_boundaries_and_resize() -> Result<()> {
    let a = plain_image(1);
    let b = plain_image(2);
    let c = plain_image(3);
    for big in [false, true] {
        let log = wal_file(
            big,
            &[
                (2, 0, b.clone()),
                (3, 3, c.clone()),
                (1, 0, c.clone()),
                (1, 1, b.clone()),
            ],
        );
        let apply = |log: &[u8]| sqlcipher::decrypt_db_bytes(&a, log, None);
        assert_eq!(apply(&log)?, b);
        let grown = [&a[..], &b, &c].concat();
        assert_eq!(apply(&log[..log.len() - 1])?, grown);
        let mut broken = log.clone();
        *broken.last_mut().unwrap() ^= 1;
        assert_eq!(apply(&broken)?, grown);
        broken[24] ^= 1;
        assert_eq!(apply(&broken)?, a);
        let mut target = a.clone();
        assert!(wal::replay(&mut target, &log, SIZE, |n, p| {
            if n == 3 {
                bail!("测试页校验失败");
            }
            Ok(p.to_vec())
        })
        .is_err());
        assert_eq!(target, a);
    }
    Ok(())
}

#[test]
fn sqlcipher_wal_page_number_is_authenticated() -> Result<()> {
    let base = plain_image(1);
    let encrypted = encrypt(&base, [7; 16], KeyMode::Raw);
    let updated = [plain_image(8), plain_image(9)].concat();
    let frames = encrypt(&updated, [7; 16], KeyMode::Raw);
    let log = wal_file(
        false,
        &[
            (1, 0, frames[..SIZE].to_vec()),
            (2, 2, frames[SIZE..].to_vec()),
        ],
    );
    assert_eq!(
        sqlcipher::decrypt_db_bytes(&encrypted, &log, Some((&KEY, KeyMode::Raw)))?,
        updated
    );
    let swapped = wal_file(false, &[(2, 2, frames[..SIZE].to_vec())]);
    assert!(sqlcipher::decrypt_db_bytes(&encrypted, &swapped, Some((&KEY, KeyMode::Raw))).is_err());
    Ok(())
}

fn put(root: &Path, rel: &str, data: &[u8]) -> Result<()> {
    let path = root.join("account/db_storage").join(rel);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, data)?;
    Ok(())
}

#[test]
fn account_scan_and_scope() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    fs::create_dir(root.join("not-an-account"))?;
    for rel in [
        "contact/contact.db",
        "message/message_0.db",
        "message/message_12.db",
        "message/message_fts.db",
        "message/message_resource.db",
        "message/biz_message_1.db",
        "message/nested/message_2.db",
        "session/session.db",
        "emoticon/emoticon.db",
        "ignored.db-wal",
        "ignored.db-shm",
        "ignored.db-journal",
    ] {
        put(root, rel, &plain_image(1))?;
    }
    let encrypted = encrypt(&plain_image(1), [5; 16], KeyMode::Raw);
    for rel in ["favorite/favorite.db", "favorite/extra.db"] {
        put(root, rel, &encrypted)?;
    }
    put(root, "small.db", &[0; 40])?;
    put(root, "nested/sub/extra.db", &[4; 4096])?;
    put(root, "contact/contact.db-wal", &[1; 100])?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(root, root.join("account/db_storage/cycle"))?;
    let accounts = accounts::discover(root)?;
    assert_eq!(accounts.len(), 1);
    let dbs = accounts[0].scan()?;
    assert_eq!(dbs.len(), 12);
    let favorites = accounts::select(&dbs, Scope::Favorite, None)?;
    assert_eq!(favorites.len(), 1);
    assert_eq!(favorites[0].rel_path, "favorite/favorite.db");
    assert_eq!(dbs.iter().filter(|db| db.category == "favorite").count(), 2);
    let chat: Vec<&str> = accounts::select(&dbs, Scope::Chat, None)?
        .into_iter()
        .map(|d| d.rel_path.as_str())
        .collect();
    assert_eq!(
        chat,
        vec![
            "contact/contact.db",
            "message/message_0.db",
            "message/message_12.db",
            "session/session.db"
        ]
    );
    assert_eq!(
        accounts::select(&dbs, Scope::Emoji, None)?[0].category,
        "emoticon"
    );
    let articles: Vec<_> = accounts::select(&dbs, Scope::Articles, None)?
        .into_iter()
        .map(|db| db.rel_path.as_str())
        .collect();
    assert_eq!(articles, ["contact/contact.db", "message/biz_message_1.db"]);
    assert!(!accounts::is_article_shard(
        "message/nested/biz_message_1.db"
    ));
    assert!(!accounts::is_article_shard("message/biz_message_fts.db"));
    assert_eq!(dbs[0].wal_size_bytes, Some(100));
    assert!(dbs[0].is_plaintext);
    let extra = accounts::select(&dbs, Scope::Chat, Some("nested/sub/extra.db"))?[0];
    assert_eq!(
        extra.salt_hex.as_deref(),
        Some("04040404040404040404040404040404")
    );
    assert_eq!(extra.category, "other");
    assert!(accounts::select(&dbs, Scope::All, Some("../escape.db")).is_err());
    Ok(())
}

#[test]
fn keystore_keeps_other_entries_and_rechecks_current_page() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("xwechat_files");
    let data = tmp.path().join("state");
    let encrypted = encrypt(&plain_image(3), [9; 16], KeyMode::Raw);
    for name in ["a.db", "b.db"] {
        put(&root, name, &encrypted)?;
    }
    let dbs = accounts::discover(&root)?[0].scan()?;
    let load = || Store::load(&data, "account");
    assert_eq!(
        keystore::inspect_db_key_status(&dbs[0], &load()?)?,
        Status::Missing
    );
    std::thread::scope(|scope| {
        let jobs: Vec<_> = dbs
            .iter()
            .map(|db| {
                scope.spawn(|| {
                    keystore::merge_verified_keys(&root, &data, "account", db, &KEY, KeyMode::Raw)
                })
            })
            .collect();
        for job in jobs {
            assert!(job.join().unwrap().unwrap());
        }
    });
    assert_eq!(load()?.keys.len(), 2);
    for db in &dbs {
        assert_eq!(
            keystore::inspect_db_key_status(db, &load()?)?,
            Status::Valid
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(data.join("accounts/account/keys.json"))?
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(data.join("accounts/account"))?
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    let changed = encrypt(&plain_image(4), [10; 16], KeyMode::Raw);
    put(&root, "a.db", &changed)?;
    assert_eq!(
        keystore::inspect_db_key_status(&dbs[0], &load()?)?,
        Status::Stale
    );
    assert!(keystore::merge_verified_keys(
        &root,
        &data,
        "account",
        &dbs[0],
        &KEY,
        KeyMode::Raw
    )?);
    let store = load()?;
    assert_eq!(store.keys["b.db"].salt_hex, hex::encode([9; 16]));
    let mut damaged = changed;
    damaged[300] ^= 1;
    put(&root, "a.db", &damaged)?;
    assert_eq!(
        keystore::inspect_db_key_status(&dbs[0], &store)?,
        Status::Stale
    );
    Ok(())
}

#[test]
fn cache_reuses_snapshot_and_replays_real_sqlite_wal() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("xwechat_files");
    let cache = tmp.path().join("cache");
    let dir = root.join("account/db_storage");
    fs::create_dir_all(&dir)?;
    let source = dir.join("a.db");
    let writer = Connection::open(&source)?;
    writer.execute_batch("PRAGMA page_size=4096; CREATE TABLE t(x); INSERT INTO t VALUES(1);")?;
    let dbs = accounts::discover(&root)?[0].scan()?;
    let snap = || cache::snapshot(&root, &cache, "account", &dbs[0], None);
    let read = || -> Result<i64> {
        let snapshot = snap()?;
        let conn = Connection::open_with_flags(
            snapshot.path.as_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        Ok(conn.query_row("SELECT sum(x) FROM t", [], |r| r.get(0))?)
    };
    assert_eq!(read()?, 1);
    let path = snap()?.path.clone();
    // 将缓存标成过去的时刻，确保命中时文件没有被重写。
    fs::File::options()
        .write(true)
        .open(&path)?
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(86400))?;
    let previous = fs::metadata(&path)?.modified()?;
    assert_eq!(read()?, 1);
    assert_eq!(fs::metadata(&path)?.modified()?, previous);
    writer.execute_batch("INSERT INTO t VALUES(2);")?;
    assert_eq!(read()?, 3);
    writer.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; INSERT INTO t VALUES(4);",
    )?;
    let main_before = fs::read(&source)?;
    let wal_before = fs::read(suffixed(&source, "-wal"))?;
    assert_eq!(read()?, 7);
    assert_eq!(fs::read(&source)?, main_before);
    assert_eq!(fs::read(suffixed(&source, "-wal"))?, wal_before);
    writer.execute_batch("INSERT INTO t VALUES(8);")?;
    assert_eq!(read()?, 15);
    drop(writer);
    assert!(!suffixed(&source, "-wal").exists());
    assert_eq!(read()?, 15);
    Ok(())
}

#[test]
fn encrypted_snapshot_opens_in_sqlite() -> Result<()> {
    use rusqlite::{ffi, OpenFlags};
    let tmp = tempfile::tempdir()?;
    let plain = tmp.path().join("plain.db");
    let conn = Connection::open(&plain)?;
    let mut reserve = 80_i32;
    // 在分配第一页前按 SQLCipher 4 格式为 IV 和 HMAC 留出空间。
    let result = unsafe {
        ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_RESERVE_BYTES,
            (&mut reserve as *mut i32).cast(),
        )
    };
    assert_eq!(result, ffi::SQLITE_OK);
    conn.execute_batch("PRAGMA page_size=4096; CREATE TABLE sample(value BLOB); INSERT INTO sample VALUES(zeroblob(12000));")?;
    drop(conn);
    let bytes = fs::read(plain)?;
    assert_eq!(bytes[20], 80);
    let root = tmp.path().join("xwechat_files");
    let data = tmp.path().join("data");
    let encrypted = encrypt(&bytes, [89; 16], KeyMode::Raw);
    put(&root, "contact/contact.db", &encrypted)?;
    let dbs = accounts::discover(&root)?[0].scan()?;
    assert!(keystore::merge_verified_keys(
        &root,
        &data,
        "account",
        &dbs[0],
        &KEY,
        KeyMode::Raw
    )?);
    let store = Store::load(&data, "account")?;
    let snap = cache::snapshot(
        &root,
        &tmp.path().join("cache"),
        "account",
        &dbs[0],
        store.keys.get("contact/contact.db"),
    )?;
    let out = tmp.path().join("export.sqlite");
    cache::export(&root, &snap, &out)?;
    let conn = Connection::open_with_flags(out, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    assert_eq!(
        conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))?,
        "ok"
    );
    assert_eq!(
        conn.query_row("SELECT length(value) FROM sample", [], |r| r
            .get::<_, i64>(0))?,
        12000
    );
    assert_eq!(fs::read(&dbs[0].abs_path)?, encrypted);
    Ok(())
}

#[test]
fn keyscan_extracts_plain_xor_and_matches_multiple_targets() -> Result<()> {
    use super::keyscan::{
        extract_config_cipher_candidates, extract_key_candidates, KeyCandidate, MultiTargetMatcher,
    };

    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("xwechat_files");
    let salt_a = [0x11u8; 16];
    let salt_b = [0x22u8; 16];
    let db_a = encrypt(&plain_image(5), salt_a, KeyMode::Raw);
    let db_b = encrypt(&plain_image(6), salt_b, KeyMode::Raw);
    put(&root, "contact/contact.db", &db_a)?;
    put(&root, "session/session.db", &db_b)?;

    let dbs = accounts::discover(&root)?[0].scan()?;
    let refs: Vec<_> = dbs.iter().collect();
    let mut matcher = MultiTargetMatcher::from_dbs(&refs)?;
    assert_eq!(matcher.remaining_len(), 2);

    // 1) Config.Cipher XOR 混淆 blob 匹配带 salt 的目标 contact.db
    let mask = [0x5au8; 32];
    let pragma = format!("x'{}{}'", hex::encode(KEY), hex::encode(salt_a));
    let blob: Vec<u8> = pragma
        .as_bytes()
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ mask[i % mask.len()])
        .collect();
    let candidates = extract_config_cipher_candidates(&blob, &mask);
    assert_eq!(
        candidates,
        vec![KeyCandidate {
            key: KEY,
            salt: Some(salt_a)
        }]
    );
    let hits_a = matcher.try_candidate(candidates[0]);
    assert_eq!(hits_a.len(), 1);
    assert_eq!(hits_a[0].0, "contact/contact.db");
    assert_eq!(matcher.remaining_len(), 1);

    // 2) 无 salt 候选回退匹配剩余目标 session.db
    let plain_mem = format!("prefix X'{}' suffix", hex::encode(KEY));
    let plain_candidates = extract_key_candidates(plain_mem.as_bytes());
    assert_eq!(
        plain_candidates,
        vec![KeyCandidate {
            key: KEY,
            salt: None
        }]
    );
    let hits_b = matcher.try_candidate(plain_candidates[0]);
    assert_eq!(hits_b.len(), 1);
    assert_eq!(hits_b[0].0, "session/session.db");
    assert!(matcher.is_empty());
    Ok(())
}
