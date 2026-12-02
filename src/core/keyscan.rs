#![allow(dead_code)]

use super::{
    accounts::Db,
    sqlcipher::{read_page, verify_page_key, KeyMode, PAGE_SIZE},
};
use anyhow::Result;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyCandidate {
    pub key: [u8; 32],
    pub salt: Option<[u8; 16]>,
}

fn decode_hex_array<const N: usize>(value: &[u8]) -> Option<[u8; N]> {
    if value.len() != N * 2 || !value.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut out = [0u8; N];
    hex::decode_to_slice(value, &mut out).ok()?;
    Some(out)
}

/// 从内存块中提取 `x'<hex>'` / `X'<hex>'` 形式的候选密钥（支持 64..=192 hex，含可选 32-hex salt）。
pub fn extract_key_candidates(data: &[u8]) -> Vec<KeyCandidate> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut cursor = 0usize;

    while cursor + 3 <= data.len() {
        let Some(relative_start) = data[cursor..]
            .windows(2)
            .position(|pair| pair == b"x'" || pair == b"X'")
        else {
            break;
        };
        let value_start = cursor + relative_start + 2;
        let search_end = (value_start + 193).min(data.len());
        let Some(relative_end) = data[value_start..search_end]
            .iter()
            .position(|byte| *byte == b'\'')
        else {
            cursor = value_start;
            continue;
        };
        let value_end = value_start + relative_end;
        let value = &data[value_start..value_end];
        cursor = value_end + 1;

        if !(64..=192).contains(&value.len())
            || !value.len().is_multiple_of(2)
            || !value.iter().all(u8::is_ascii_hexdigit)
        {
            continue;
        }

        let mut starts = vec![0usize];
        if value.len() > 96 {
            let mut s = 32usize;
            while s + 64 <= value.len() {
                starts.push(s);
                s += 32;
            }
            let tail = value.len() - 64;
            if !starts.contains(&tail) {
                starts.push(tail);
            }
        }

        for start in starts {
            let Some(key) = decode_hex_array::<32>(&value[start..start + 64]) else {
                continue;
            };
            let salt = if start + 96 <= value.len() {
                decode_hex_array::<16>(&value[start + 64..start + 96])
            } else if value.len() >= 96 && start == 0 {
                decode_hex_array::<16>(&value[value.len() - 32..])
            } else {
                None
            };
            let candidate = KeyCandidate { key, salt };
            if seen.insert(candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

/// 解码微信 4.1+ WCDB Config.Cipher 的 XOR 混淆 blob 并提取候选密钥。
pub fn extract_config_cipher_candidates(blob: &[u8], xor_mask: &[u8; 32]) -> Vec<KeyCandidate> {
    let decoded: Vec<u8> = blob
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ xor_mask[i % xor_mask.len()])
        .collect();
    extract_key_candidates(&decoded)
}

struct DbPageTarget {
    salt: [u8; 16],
    page: [u8; PAGE_SIZE],
}

/// 多库候选密钥匹配器：优先按首页 16 字节 salt O(1) 定位验证，命中即移除。
pub struct MultiTargetMatcher {
    remaining: BTreeMap<String, DbPageTarget>,
    by_salt: HashMap<[u8; 16], Vec<String>>,
}

impl MultiTargetMatcher {
    pub fn from_dbs(dbs: &[&Db]) -> Result<Self> {
        let mut remaining = BTreeMap::new();
        let mut by_salt: HashMap<[u8; 16], Vec<String>> = HashMap::new();
        for db in dbs {
            if db.is_plaintext {
                continue;
            }
            let page = read_page(&db.abs_path)?;
            let salt: [u8; 16] = page[..16].try_into().expect("page header is 16 bytes");
            by_salt.entry(salt).or_default().push(db.rel_path.clone());
            remaining.insert(db.rel_path.clone(), DbPageTarget { salt, page });
        }
        Ok(Self { remaining, by_salt })
    }

    pub fn is_empty(&self) -> bool {
        self.remaining.is_empty()
    }

    pub fn remaining_len(&self) -> usize {
        self.remaining.len()
    }

    pub fn try_candidate(&mut self, candidate: KeyCandidate) -> Vec<(String, [u8; 32], KeyMode)> {
        let candidate_paths: Vec<String> = match candidate.salt {
            Some(salt) => self.by_salt.get(&salt).cloned().unwrap_or_default(),
            None => self.remaining.keys().cloned().collect(),
        };

        let mut matched = Vec::new();
        for rel_path in candidate_paths {
            let verified = self
                .remaining
                .get(&rel_path)
                .and_then(|target| verify_page_key(&target.page, &candidate.key, KeyMode::Raw));
            if let Some(mode) = verified {
                if let Some(removed) = self.remaining.remove(&rel_path) {
                    if let Some(bucket) = self.by_salt.get_mut(&removed.salt) {
                        bucket.retain(|p| p != &rel_path);
                        if bucket.is_empty() {
                            self.by_salt.remove(&removed.salt);
                        }
                    }
                }
                matched.push((rel_path, candidate.key, mode));
            }
        }
        matched
    }
}
