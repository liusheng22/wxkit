use super::{accounts::HEADER, wal};
use aes::Aes256;
use anyhow::{ensure, Context, Result};
use cbc::cipher::{block_padding::NoPadding, BlockDecryptMut, KeyIvInit};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac_array;
use serde::{Deserialize, Serialize};
use sha2::Sha512;
use std::{fs::File, io::Read, path::Path};

pub const PAGE_SIZE: usize = 4096;
const IV_OFFSET: usize = PAGE_SIZE - 80;
const MAC_OFFSET: usize = PAGE_SIZE - 64;
// SQLite designates the page at file offset 1 GiB for filesystem locks.
const LOCK_BYTE_PAGE: usize = 0x4000_0000 / PAGE_SIZE + 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyMode {
    Raw,
    Passphrase,
}

struct PageCipher {
    key: [u8; 32],
    mac_key: [u8; 32],
}

impl PageCipher {
    fn new(input: &[u8; 32], salt: &[u8; 16], mode: KeyMode) -> Self {
        let key = match mode {
            KeyMode::Raw => *input,
            KeyMode::Passphrase => pbkdf2_hmac_array::<Sha512, 32>(input, salt, 256_000),
        };
        let mac_key = pbkdf2_hmac_array::<Sha512, 32>(&key, &salt.map(|b| b ^ 0x3a), 2);
        Self { key, mac_key }
    }

    fn authenticates(&self, image: &[u8], page_no: u32) -> bool {
        if image.len() != PAGE_SIZE {
            return false;
        }
        let offset = if page_no == 1 { 16 } else { 0 };
        let mut mac = Hmac::<Sha512>::new_from_slice(&self.mac_key).unwrap();
        mac.update(&image[offset..MAC_OFFSET]);
        mac.update(&page_no.to_le_bytes());
        mac.verify_slice(&image[MAC_OFFSET..]).is_ok()
    }

    fn decrypt_page_image(&self, image: &[u8], page_no: u32) -> Result<Vec<u8>> {
        ensure!(
            self.authenticates(image, page_no),
            "数据库第 {page_no} 页 HMAC 不匹配"
        );
        let mut output = image.to_vec();
        let offset = if page_no == 1 {
            output[..16].copy_from_slice(HEADER);
            16
        } else {
            0
        };
        cbc::Decryptor::<Aes256>::new_from_slices(&self.key, &image[IV_OFFSET..MAC_OFFSET])
            .unwrap()
            .decrypt_padded_mut::<NoPadding>(&mut output[offset..IV_OFFSET])
            .map_err(|_| anyhow::anyhow!("数据库页解密失败"))?;
        output[IV_OFFSET..].fill(0);
        Ok(output)
    }

    fn append_database_page(
        &self,
        output: &mut Vec<u8>,
        image: &[u8],
        page_no: usize,
    ) -> Result<()> {
        if page_no == LOCK_BYTE_PAGE && image.iter().all(|&byte| byte == 0) {
            output.extend_from_slice(image);
        } else {
            output.extend(self.decrypt_page_image(image, u32::try_from(page_no)?)?);
        }
        Ok(())
    }
}

pub fn read_page(path: &Path) -> Result<[u8; PAGE_SIZE]> {
    let mut page = [0; PAGE_SIZE];
    File::open(path)?.read_exact(&mut page)?;
    Ok(page)
}

pub fn verify_page_key(page: &[u8], key: &[u8; 32], preferred: KeyMode) -> Option<KeyMode> {
    if page.len() != PAGE_SIZE || page.starts_with(HEADER) {
        return None;
    }
    let other = match preferred {
        KeyMode::Raw => KeyMode::Passphrase,
        KeyMode::Passphrase => KeyMode::Raw,
    };
    [preferred, other].into_iter().find(|mode| {
        PageCipher::new(key, page[..16].try_into().unwrap(), *mode).authenticates(page, 1)
    })
}

pub fn verify_db_key(path: &Path, key: &[u8; 32], preferred: KeyMode) -> Result<Option<KeyMode>> {
    Ok(verify_page_key(&read_page(path)?, key, preferred))
}

pub fn decrypt_db_bytes(
    source: &[u8],
    log: &[u8],
    material: Option<(&[u8; 32], KeyMode)>,
) -> Result<Vec<u8>> {
    ensure!(source.len() >= 100, "数据库头过短");
    let mut output = if source.starts_with(HEADER) {
        let size = match u16::from_be_bytes([source[16], source[17]]) {
            1 => 65536,
            other => usize::from(other),
        };
        ensure!(
            (512..=65536).contains(&size)
                && size.is_power_of_two()
                && source.len().is_multiple_of(size),
            "SQLite 页大小或文件长度无效"
        );
        let mut db = source.to_vec();
        wal::replay(&mut db, log, size, |_, image| Ok(image.to_vec()))?;
        db
    } else {
        ensure!(source.len().is_multiple_of(PAGE_SIZE), "加密数据库长度无效");
        let (key, mode) = material.context("缺少此数据库的密钥")?;
        let cipher = PageCipher::new(key, source[..16].try_into().unwrap(), mode);
        let mut db = Vec::with_capacity(source.len());
        for (index, image) in source.as_chunks::<PAGE_SIZE>().0.iter().enumerate() {
            cipher.append_database_page(&mut db, image, index + 1)?;
        }
        wal::replay(&mut db, log, PAGE_SIZE, |n, image| {
            cipher.decrypt_page_image(image, n)
        })?;
        db
    };
    ensure!(output.starts_with(HEADER), "快照的 SQLite 文件头无效");
    // 独立快照已包含 WAL 提交；令只读 SQLite 连接无需创建 -wal/-shm。
    output[18..20].copy_from_slice(&[1, 1]);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_only_the_empty_sqlite_lock_byte_page() -> Result<()> {
        let cipher = PageCipher::new(&[1; 32], &[2; 16], KeyMode::Raw);
        let mut image = [0; PAGE_SIZE];
        let mut output = Vec::new();

        assert!(cipher
            .append_database_page(&mut output, &image, LOCK_BYTE_PAGE - 1)
            .is_err());
        cipher.append_database_page(&mut output, &image, LOCK_BYTE_PAGE)?;
        assert_eq!(output, image);

        image[0] = 1;
        assert!(cipher
            .append_database_page(&mut output, &image, LOCK_BYTE_PAGE)
            .is_err());
        Ok(())
    }
}
