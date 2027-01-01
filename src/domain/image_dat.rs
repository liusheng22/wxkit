use super::state::State;
use crate::core::paths::now;
use crate::core::paths::outside_source;
use aes::{
    cipher::{BlockDecrypt, KeyInit},
    Aes128,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::OnceLock,
};

const V1: &[u8] = b"\x07\x08V1\x08\x07";
const V2: &[u8] = b"\x07\x08V2\x08\x07";
const MAGIC: &[(&str, &[u8])] = &[
    ("jpg", b"\xff\xd8\xff"),
    ("png", b"\x89PNG\r\n\x1a\n"),
    ("gif", b"GIF87a"),
    ("gif", b"GIF89a"),
    ("webp", b"RIFF"),
    ("wxgf", b"wxgf"),
    ("bmp", b"BM"),
    ("tif", b"II*\0"),
    ("tif", b"MM\0*"),
];
const HEIC_BRANDS: &[&[u8; 4]] = &[b"heic", b"heix", b"hevc", b"hevx", b"mif1", b"msf1"];
const AVIF_BRANDS: &[&[u8; 4]] = &[b"avif", b"avis"];

type Candidate = ([u8; 16], Option<u8>);

struct Fallback {
    root: PathBuf,
    account: String,
    keys: OnceLock<Vec<Candidate>>,
}

#[derive(Default)]
pub struct Keys {
    aes: Option<[u8; 16]>,
    xor: Option<u8>,
    candidates: Vec<Candidate>,
    fallback: Option<Fallback>,
}

impl Keys {
    pub fn parse(aes: Option<&str>, xor: Option<&str>) -> Result<Self> {
        let env_key = std::env::var("WXKIT_IMAGE_AES_KEY").ok();
        let aes = aes
            .or(env_key.as_deref())
            .map(|key| {
                let mut bytes = [0; 16];
                if key.len() == 16 && key.is_ascii() {
                    bytes.copy_from_slice(key.as_bytes());
                } else {
                    hex::decode_to_slice(key, &mut bytes).map_err(|_| {
                        anyhow::anyhow!("图片 AES 密钥应为 32 位十六进制或 16 字节 ASCII")
                    })?;
                }
                Ok::<_, anyhow::Error>(bytes)
            })
            .transpose()?;
        let xor = xor
            .map(|s| {
                let hex = s
                    .strip_prefix("0x")
                    .or_else(|| s.strip_prefix("0X"))
                    .unwrap_or(s);
                ensure!(
                    hex.len() == 2 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
                    "请用两位十六进制指定 --xor-key"
                );
                Ok::<_, anyhow::Error>(u8::from_str_radix(hex, 16)?)
            })
            .transpose()?;
        Ok(Self {
            aes,
            xor,
            ..Self::default()
        })
    }
}

#[derive(Serialize, Deserialize)]
struct SavedKey {
    aes: [u8; 16],
    xor: Option<u8>,
    sample_sha256: String,
    updated_at: u64,
    checksum: String,
}

impl SavedKey {
    fn digest(&self) -> String {
        let mut hash = Sha256::new();
        hash.update(self.aes);
        hash.update(self.xor.as_slice());
        hash.update(self.sample_sha256.as_bytes());
        hash.update(self.updated_at.to_le_bytes());
        hex::encode(hash.finalize())
    }
}

#[derive(Serialize)]
pub struct KeyStatus {
    pub saved: bool,
    pub record_integrity_ok: bool,
    pub sample_verified: Option<bool>,
    pub updated_at: Option<u64>,
}

fn key_state(root: &Path, data: &Path, wxid: &str) -> Result<State> {
    crate::platform::media_output(root, data)?;
    ensure!(
        Path::new(wxid).file_name() == Some(wxid.as_ref()),
        "账号名无效"
    );
    State::open(root, data, &Path::new("accounts").join(wxid), "image_key")
}

pub(super) fn kvcomm_codes(root: &Path) -> impl Iterator<Item = u64> {
    let mut codes = Vec::new();
    for dir in crate::platform::kvcomm_dirs(root) {
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            continue;
        }
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Some((code, _)) = name.to_str().and_then(|s| {
                s.strip_prefix("key_")?
                    .strip_suffix(".statistic")?
                    .split_once('_')
            }) else {
                continue;
            };
            if !code.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let (Ok(code), Ok(meta)) = (code.parse::<u64>(), entry.metadata()) {
                if meta.is_file() {
                    codes.push((meta.modified().unwrap_or(std::time::UNIX_EPOCH), code));
                }
            }
        }
    }
    codes.sort_unstable_by(|a, b| b.cmp(a));
    let mut seen = std::collections::HashSet::new();
    codes
        .into_iter()
        .map(|(_, code)| code)
        .filter(move |&code| seen.insert(code))
}

pub(super) fn clean_id(id: &str) -> &str {
    id.rsplit_once('_')
        .filter(|(base, s)| {
            !base.is_empty() && s.len() >= 4 && s.bytes().all(|c| c.is_ascii_hexdigit())
        })
        .map_or(id, |(base, _)| base)
}

fn candidates(root: &Path, id: &str) -> Vec<Candidate> {
    let clean = clean_id(id);
    let mut keys = Vec::new();
    for code in kvcomm_codes(root) {
        for name in std::iter::once(clean).chain((clean != id).then_some(id)) {
            let hash = format!("{:x}", md5::compute(format!("{code}{name}")));
            let mut aes = [0; 16];
            aes.copy_from_slice(&hash.as_bytes()[..16]);
            keys.push((aes, Some(code as u8)));
        }
    }
    keys
}

fn signature(path: &Path) -> std::io::Result<[u8; 6]> {
    let mut buf = [0; 6];
    fs::File::open(path)?.read_exact(&mut buf)?;
    Ok(buf)
}

fn find_sample(account: &Path) -> Option<PathBuf> {
    let mut pending = fs::read_dir(account.join("cache"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path().join("Sns/Img"))
        .collect::<Vec<_>>();
    pending.push(account.join("msg/attach"));
    while let Some(path) = pending.pop() {
        let Ok(meta) = path.symlink_metadata() else {
            continue;
        };
        if meta.is_dir() {
            pending.extend(
                fs::read_dir(path)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path()),
            );
        } else if meta.is_file() && signature(&path).as_ref().is_ok_and(|s| s == V2) {
            return Some(path);
        }
    }
    None
}

pub fn derive_key(
    root: &Path,
    data: &Path,
    wxid: &str,
    sample: Option<&Path>,
) -> Result<KeyStatus> {
    let path = sample
        .map(Path::to_owned)
        .or_else(|| find_sample(&root.join(wxid)))
        .context("找不到 V2 图片，请指定 --sample")?;
    let keys = Keys {
        candidates: candidates(root, wxid),
        ..Keys::default()
    };
    ensure!(!keys.candidates.is_empty(), "未找到可用的 kvcomm 记录");
    set_key(root, data, wxid, &path, keys)
}

pub fn set_key(
    root: &Path,
    data: &Path,
    wxid: &str,
    sample: &Path,
    keys: Keys,
) -> Result<KeyStatus> {
    let bytes = read_image(&fs::File::open(sample)?)?;
    ensure!(bytes.starts_with(V2), "校验样本必须是 V2 图片");
    let sample_sha256 = hex::encode(Sha256::digest(&bytes));
    let (aes, xor) = if let Some(aes) = keys.aes {
        decode(bytes, &keys)?;
        (aes, keys.xor)
    } else {
        let (_, aes, xor) = keys.try_candidates(&bytes)?;
        (aes, xor)
    };
    let mut saved = SavedKey {
        aes,
        xor,
        sample_sha256,
        updated_at: now(),
        checksum: String::new(),
    };
    saved.checksum = saved.digest();
    key_state(root, data, wxid)?.save(&saved)?;
    Ok(KeyStatus {
        saved: true,
        record_integrity_ok: true,
        sample_verified: Some(true),
        updated_at: Some(saved.updated_at),
    })
}

pub fn key_status(
    root: &Path,
    data: &Path,
    wxid: &str,
    clear: bool,
    sample: Option<&Path>,
) -> Result<KeyStatus> {
    let state = key_state(root, data, wxid)?;
    if clear {
        state.clear()?;
    }
    let result = state.read::<SavedKey>();
    let saved = !matches!(result, Ok(None));
    let record = result.ok().flatten();
    let record_integrity_ok = record.as_ref().is_some_and(|k| k.checksum == k.digest());
    let sample_verified = if let Some(path) = sample {
        ensure!(
            path.canonicalize()?
                .starts_with(root.join(wxid).canonicalize()?),
            "样本必须属于当前账号"
        );
        let bytes = read_image(&fs::File::open(path)?)?;
        ensure!(bytes.starts_with(V2), "校验样本必须是 V2 图片");
        Some(
            record_integrity_ok
                && record.as_ref().is_some_and(|k| {
                    decode(
                        bytes,
                        &Keys {
                            aes: Some(k.aes),
                            xor: k.xor,
                            ..Default::default()
                        },
                    )
                    .is_ok()
                }),
        )
    } else {
        None
    };
    Ok(KeyStatus {
        saved,
        record_integrity_ok,
        sample_verified,
        updated_at: record.map(|k| k.updated_at),
    })
}

impl Keys {
    pub fn resolve(
        root: &Path,
        data: &Path,
        wxid: Option<&str>,
        aes: Option<&str>,
        xor: Option<&str>,
    ) -> Result<Self> {
        let mut keys = Self::parse(aes, xor)?;
        if let (None, Some(id)) = (keys.aes, wxid) {
            ensure!(Path::new(id).file_name() == Some(id.as_ref()), "账号名无效");
            if data
                .join("accounts")
                .join(id)
                .join("image_key.json")
                .try_exists()?
            {
                if let Ok(Some(k)) = key_state(root, data, id)?.read::<SavedKey>() {
                    if k.checksum == k.digest() {
                        keys.candidates.push((k.aes, k.xor));
                    }
                }
            }
            keys.fallback = Some(Fallback {
                root: root.to_owned(),
                account: id.to_owned(),
                keys: OnceLock::new(),
            });
        }
        Ok(keys)
    }

    fn try_candidates(&self, bytes: &[u8]) -> Result<(Image, [u8; 16], Option<u8>)> {
        let mut failure = anyhow::Error::new(MissingKey(
            "未找到通过验证的 V2 密钥，请检查 kvcomm、--aes-key 或 WXKIT_IMAGE_AES_KEY",
        ));
        // 缓存通过当前文件校验时不访问候选目录。批量处理仅在首次回退时读取。
        let fallback = self.fallback.iter().flat_map(|source| {
            source
                .keys
                .get_or_init(|| candidates(&source.root, &source.account))
        });
        for &(aes, xor) in self.candidates.iter().chain(fallback) {
            ensure!(bytes.len() >= 31, "V2 图片头部或 AES 段截断");
            // 首块只用于快速排除，必须再对当前文件执行完整解密和结构校验。
            let mut head: [u8; 16] = bytes[15..31].try_into()?;
            Aes128::new((&aes).into()).decrypt_block((&mut head).into());
            let size = u32::from_le_bytes(bytes[6..10].try_into()?) as usize;
            if size >= 12 && identify(&head, 0).is_none() {
                continue;
            }
            let key = Self {
                aes: Some(aes),
                xor: self.xor.or(xor),
                ..Self::default()
            };
            match decode(bytes.to_vec(), &key) {
                Ok(image) => return Ok((image, aes, key.xor)),
                Err(err) => failure = err,
            }
        }
        Err(failure)
    }
}

pub fn read_image(file: &fs::File) -> Result<Vec<u8>> {
    const MAX: u64 = 256 * 1024 * 1024;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX,
        "图片必须是 256 MiB 以内的普通文件"
    );
    let mut bytes = Vec::with_capacity(meta.len() as usize + 1);
    file.take(MAX + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX, "图片超过 256 MiB");
    Ok(bytes)
}

pub(super) fn validate(kind: &str, bytes: &[u8]) -> Result<()> {
    let valid = match kind {
        "jpg" => {
            bytes.len() >= 8
                && bytes.starts_with(b"\xff\xd8\xff")
                && bytes[3..].windows(2).any(|s| s == b"\xff\xd9")
        }
        "png" => bytes.len() >= 16 && bytes.ends_with(b"IEND\xaeB\x60\x82"),
        "gif" => bytes.len() >= 8 && bytes.ends_with(b";"),
        "webp" => {
            bytes.len() >= 16
                && bytes.starts_with(b"RIFF")
                && &bytes[8..12] == b"WEBP"
                && u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize == bytes.len() - 8
        }
        "bmp" => valid_bmp(bytes),
        "tif" => bytes.len() >= 8,
        "wxgf" => super::wxgf::parse_partitions(bytes).is_ok(),
        "heic" | "avif" => valid_isobmff(kind, bytes),
        _ => true,
    };
    ensure!(valid, "图片结构不完整，请检查文件或 XOR 密钥");
    Ok(())
}

fn valid_isobmff(kind: &str, bytes: &[u8]) -> bool {
    if bytes.len() < 16 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let box_size = u32::from_be_bytes(bytes[0..4].try_into().unwrap()) as usize;
    if !(16..=bytes.len()).contains(&box_size) {
        return false;
    }
    let brands = if kind == "avif" {
        AVIF_BRANDS
    } else {
        HEIC_BRANDS
    };
    brands.iter().any(|brand| &bytes[8..12] == *brand)
}

fn valid_bmp(bytes: &[u8]) -> bool {
    if bytes.len() < 54 {
        return false;
    }
    let word = |i| u16::from_le_bytes([bytes[i], bytes[i + 1]]);
    let dword = |i| u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
    let dib = dword(14);
    let (width, height, planes) = if dib == 12 {
        (word(18) as i32, word(20) as i32, 22)
    } else {
        (dword(18) as i32, dword(22) as i32, 26)
    };
    dword(6) == 0
        && (54..bytes.len()).contains(&(dword(10) as usize))
        && (54..=bytes.len() + 64).contains(&(dword(2) as usize))
        && matches!(dib, 12 | 40 | 52 | 56 | 108 | 124)
        && word(planes) == 1
        && matches!(word(planes + 2), 1 | 4 | 8 | 16 | 24 | 32)
        && width > 0
        && height != 0
}

pub struct Image {
    pub format: &'static str,
    pub image_type: &'static str,
    pub bytes: Vec<u8>,
}

fn identify(bytes: &[u8], key: u8) -> Option<&'static str> {
    let matches = |offset: usize, magic: &[u8]| {
        bytes
            .get(offset..offset + magic.len())
            .is_some_and(|head| head.iter().zip(magic).all(|(a, b)| a ^ key == *b))
    };
    MAGIC
        .iter()
        .find_map(|&(ext, magic)| {
            (matches(0, magic) && (ext != "webp" || matches(8, b"WEBP"))).then_some(ext)
        })
        .or_else(|| {
            if !matches(4, b"ftyp") {
                return None;
            }
            if key == 0 {
                let box_size = u32::from_be_bytes(bytes.get(0..4)?.try_into().ok()?) as usize;
                if box_size < 16 {
                    return None;
                }
            }
            if HEIC_BRANDS.iter().any(|brand| matches(8, *brand)) {
                Some("heic")
            } else if AVIF_BRANDS.iter().any(|brand| matches(8, *brand)) {
                Some("avif")
            } else {
                None
            }
        })
}

fn tail_key(image_type: &str, bytes: &[u8], size: usize) -> Option<u8> {
    if image_type == "jpg" && size >= 2 {
        let tail = &bytes[bytes.len() - size..];
        for extra in [0, 24, 16, 32] {
            if tail.len() >= extra + 2 {
                let i = tail.len() - extra - 2;
                if tail[i] ^ 0xff == tail[i + 1] ^ 0xd9 {
                    return Some(tail[i] ^ 0xff);
                }
            }
        }
        return None;
    }
    let suffix: &[u8] = match image_type {
        "jpg" => b"\xff\xd9",
        "png" => b"IEND\xaeB\x60\x82",
        "gif" if size >= 2 => b"\0\x3b",
        _ => return None,
    };
    let n = size.min(suffix.len());
    let key = bytes.last()? ^ suffix.last()?;
    bytes[bytes.len() - n..]
        .iter()
        .zip(&suffix[suffix.len() - n..])
        .all(|(a, b)| a ^ key == *b)
        .then_some(key)
}

#[derive(Debug)]
pub(super) struct MissingKey(&'static str);
impl std::error::Error for MissingKey {}
impl std::fmt::Display for MissingKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

pub fn decode(mut bytes: Vec<u8>, keys: &Keys) -> Result<Image> {
    if bytes.starts_with(V2) && keys.aes.is_none() {
        return keys.try_candidates(&bytes).map(|v| v.0);
    }
    if !bytes.starts_with(V1) && !bytes.starts_with(V2) {
        if let Some(image_type) = identify(&bytes, 0) {
            validate(image_type, &bytes)?;
            return Ok(Image {
                format: "plaintext",
                image_type,
                bytes,
            });
        }
        let (image_type, decoded) = MAGIC
            .iter()
            .find_map(|(_, magic)| {
                let key = keys.xor.unwrap_or(*bytes.first()? ^ magic[0]);
                let ext = identify(&bytes, key)?;
                let mut decoded = bytes.clone();
                decoded.iter_mut().for_each(|b| *b ^= key);
                validate(ext, &decoded).ok()?;
                Some((ext, decoded))
            })
            .context("无法识别图片文件头，请检查文件完整性或 XOR 密钥")?;
        return Ok(Image {
            format: "xor",
            image_type,
            bytes: decoded,
        });
    }
    ensure!(bytes.len() >= 15, "图片头部截断");
    let aes_size = u32::from_le_bytes(bytes[6..10].try_into()?) as usize;
    let xor_size = u32::from_le_bytes(bytes[10..14].try_into()?) as usize;
    let (format, key) = if bytes.starts_with(V1) {
        ("v1", b"cfcd208495d565ef")
    } else {
        (
            "v2",
            keys.aes.as_ref().context(MissingKey(
                "V2 图片需要 --aes-key 或环境变量 WXKIT_IMAGE_AES_KEY",
            ))?,
        )
    };
    let cipher = Aes128::new(key.into());
    let end = bytes
        .len()
        .checked_sub(xor_size)
        .context("图片 XOR 段截断")?;
    let aligned = aes_size
        .checked_next_multiple_of(16)
        .context("图片 AES 长度无效")?;
    ensure!(
        aes_size > 0 && aligned <= end.saturating_sub(15),
        "图片 AES 段截断或长度无效"
    );
    let mut raw = 15 + aligned;
    for block in bytes[15..raw].as_chunks_mut::<16>().0 {
        cipher.decrypt_block(block.into());
    }
    // 明文恰好对齐时，部分文件额外写入一整块 PKCS#7，另一些直接接明文。
    if aligned == aes_size && end - raw >= 16 && {
        let mut next: [u8; 16] = bytes[raw..raw + 16].try_into()?;
        cipher.decrypt_block((&mut next).into());
        next == [16; 16]
    } {
        raw += 16;
    } else if aligned != aes_size {
        let pad = (aligned - aes_size) as u8;
        ensure!(
            bytes[15 + aes_size..raw].iter().all(|&b| b == pad),
            "图片 AES 填充无效，请检查密钥或文件完整性"
        );
    }
    bytes.copy_within(15..15 + aes_size, 0);
    bytes.copy_within(raw.., aes_size);
    bytes.truncate(aes_size + bytes.len() - raw);
    let image_type =
        identify(&bytes, 0).context("解密后图片魔数无效，请检查图片 AES 密钥或文件完整性")?;
    if xor_size > 0 {
        let key = keys
            .xor
            .or_else(|| tail_key(image_type, &bytes, xor_size))
            .context(MissingKey("无法从图片尾部推导 XOR 密钥，请指定 --xor-key"))?;
        let start = bytes.len() - xor_size;
        bytes[start..].iter_mut().for_each(|b| *b ^= key);
    }
    validate(image_type, &bytes)?;
    Ok(Image {
        format,
        image_type,
        bytes,
    })
}

pub fn decode_with_options(
    bytes: Vec<u8>,
    keys: &Keys,
    wxgf_opts: &super::wxgf::TranscodeOptions<'_>,
) -> Result<Image> {
    let mut image = decode(bytes, keys)?;
    if image.image_type == "wxgf" {
        if let Some((image_type, transcoded)) = super::wxgf::transcode(&image.bytes, wxgf_opts)? {
            image.image_type = image_type;
            image.bytes = transcoded;
        }
    }
    Ok(image)
}

#[derive(Serialize)]
pub struct Export {
    input: PathBuf,
    path: PathBuf,
    format: &'static str,
    image_type: &'static str,
    bytes: usize,
    pub read_errors: usize,
}

pub fn export(
    root: &Path,
    input: &Path,
    out: &Path,
    keys: &Keys,
    overwrite: bool,
    wxgf_opts: &super::wxgf::TranscodeOptions<'_>,
) -> Result<Vec<Export>> {
    let input = input.canonicalize()?;
    let directory = input.is_dir();
    let out = crate::platform::media_output(root, out)?;
    let check = |path: &Path| -> Result<PathBuf> {
        let path = crate::platform::media_output(root, path)?;
        outside_source(&input, &path)?;
        if let Some(source) = input.ancestors().find(|p| {
            p.file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("xwechat_files"))
        }) {
            outside_source(source, &path)?;
        }
        Ok(path)
    };
    check(&out)?;
    let mut pending = vec![input.clone()];
    let mut results = Vec::new();
    let mut staged = Vec::new();
    let mut targets = std::collections::HashSet::new();
    let mut read_errors = 0;
    while let Some(file) = pending.pop() {
        let meta = match file.symlink_metadata() {
            Ok(meta) => meta,
            Err(_) if directory => {
                read_errors += 1;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if meta.is_dir() {
            let Ok(entries) = fs::read_dir(&file) else {
                read_errors += 1;
                continue;
            };
            for entry in entries {
                match entry {
                    Ok(e) => pending.push(e.path()),
                    Err(_) => read_errors += 1,
                }
            }
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        if directory {
            match file.extension() {
                Some(ext) if !ext.eq_ignore_ascii_case("dat") => continue,
                None => match signature(&file) {
                    Ok(header) if header == V1 || header == V2 => {}
                    Ok(_) => continue,
                    Err(_) => {
                        read_errors += 1;
                        continue;
                    }
                },
                _ => {}
            }
        }
        let bytes = match fs::File::open(&file)
            .map_err(anyhow::Error::from)
            .and_then(|f| read_image(&f))
        {
            Ok(bytes) => bytes,
            Err(e) if directory && e.is::<std::io::Error>() => {
                read_errors += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        let mut item_opts = wxgf_opts.clone();
        if !directory
            && item_opts.mode == super::wxgf::Mode::Auto
            && out
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("png"))
        {
            item_opts.prefer_png = true;
        }
        let image = decode_with_options(bytes, keys, &item_opts)
            .with_context(|| format!("解密失败：{}", file.display()))?;
        let path = if directory {
            let target = out
                .join(file.strip_prefix(&input)?)
                .with_extension(image.image_type);
            let resolved = check(&target)?;
            ensure!(resolved.starts_with(&out), "导出路径越出目标目录");
            resolved
        } else {
            out.clone()
        };
        let mut target = path.clone();
        if cfg!(any(windows, target_os = "macos")) {
            target = PathBuf::from(path.to_string_lossy().to_lowercase());
        }
        ensure!(
            targets.insert(target),
            "批次输出路径冲突：{}",
            path.display()
        );
        ensure!(
            overwrite || !path.try_exists()?,
            "目标已存在，请使用 --overwrite 或更换路径：{}",
            path.display()
        );
        let parent = path.parent().context("导出路径缺少父目录")?;
        fs::create_dir_all(parent)?;
        ensure!(check(&path)? == path, "导出目录已变化");
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(&image.bytes)?;
        staged.push(tmp.into_temp_path());
        results.push(Export {
            input: file,
            path,
            format: image.format,
            image_type: image.image_type,
            bytes: image.bytes.len(),
            read_errors: 0,
        });
    }
    if read_errors > 0 {
        eprintln!("批量解密读取失败 {read_errors} 项");
        for result in &mut results {
            result.read_errors = read_errors;
        }
    }
    ensure!(
        !results.is_empty(),
        "未找到可解密的图片文件，read_errors={read_errors}"
    );
    for (tmp, row) in staged.into_iter().zip(&results) {
        let path = &row.path;
        ensure!(check(path)? == *path, "导出目录已变化");
        if overwrite {
            tmp.persist(path)?;
        } else {
            tmp.persist_noclobber(path)?;
        }
    }
    results.sort_by(|a, b| a.input.cmp(&b.input));
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncrypt;

    #[test]
    fn plaintext_and_xor_require_magic() -> Result<()> {
        for &(ext, head) in MAGIC {
            let mut plain = head.to_vec();
            if ext == "webp" {
                plain.extend_from_slice(b"\x14\0\0\0WEBP");
            }
            plain.extend_from_slice(b"0123456789abcdef");
            match ext {
                "bmp" => {
                    plain = vec![0; 58];
                    plain[..2].copy_from_slice(b"BM");
                    for (index, value) in [
                        (2, 58),
                        (10, 54),
                        (14, 40),
                        (18, 1),
                        (22, 1),
                        (26, 1),
                        (28, 24),
                    ] {
                        plain[index] = value;
                    }
                }
                "jpg" => plain.extend_from_slice(b"\xff\xd9"),
                "png" => plain.extend_from_slice(b"IEND\xaeB\x60\x82"),
                "gif" => plain.push(b';'),
                "wxgf" => {
                    plain = synthetic_wxgf(15, b"\x00\x00\x00\x01", b"\x40\x01\x0c\x01\xff\xff");
                }
                _ => {}
            }
            for key in [0, 0x91] {
                let result = decode(plain.iter().map(|b| b ^ key).collect(), &Keys::default())
                    .with_context(|| format!("ext={ext} key={key:#x}"))?;
                assert_eq!(result.format, if key == 0 { "plaintext" } else { "xor" });
                assert_eq!(result.image_type, ext);
                assert_eq!(result.bytes, plain);
            }
        }
        for bad in [
            b"RIFF1234WAV ".as_slice(),
            b"\xff\xd8",
            b"GIF88a",
            b"garbage",
            b"",
        ] {
            assert!(decode(bad.to_vec(), &Keys::default()).is_err());
        }
        Ok(())
    }

    fn encrypted(
        sig: &[u8],
        key: &[u8; 16],
        plain: &[u8],
        size: usize,
        tail: usize,
        pad: bool,
    ) -> Vec<u8> {
        let mut out = sig.to_vec();
        out.extend((size as u32).to_le_bytes());
        out.extend((tail as u32).to_le_bytes());
        out.push(0);
        out.extend(&plain[..size]);
        if pad {
            let n = 16 - size % 16;
            out.extend(std::iter::repeat_n(n as u8, n));
        }
        let aes = Aes128::new(key.into());
        for block in out[15..].as_chunks_mut::<16>().0 {
            aes.encrypt_block(block.into());
        }
        out.extend(&plain[size..plain.len() - tail]);
        out.extend(plain[plain.len() - tail..].iter().map(|x| x ^ 0x5a));
        out
    }

    #[test]
    fn jpeg_trailers_and_bmp_collisions() -> Result<()> {
        let plain = [
            b"\xff\xd8\xffsynthetic-payload\xff\xd9".as_slice(),
            &[42; 24],
        ]
        .concat();
        let v1 = encrypted(V1, b"cfcd208495d565ef", &plain, 16, 26, true);
        for bytes in [plain.clone(), v1] {
            assert_eq!(decode(bytes, &Keys::default())?.bytes, plain);
        }
        for mask in [0, 0x67] {
            let mut collision = vec![0x97; 256];
            collision[..2].copy_from_slice(b"BM");
            assert!(decode(
                collision.into_iter().map(|b| b ^ mask).collect(),
                &Keys::default()
            )
            .is_err());
        }
        Ok(())
    }

    #[test]
    fn v1_alignment_and_tail() -> Result<()> {
        let plain = b"\xff\xd8\xff1234567890abcRAW-middle-unencrypted\xff\xd9";
        for (size, pad) in [(13, true), (16, true), (16, false), (32, true)] {
            let input = encrypted(V1, b"cfcd208495d565ef", plain, size, 2, pad);
            let decoded = decode(input, &Keys::default())?;
            assert_eq!(decoded.format, "v1");
            assert_eq!(decoded.bytes, plain);
        }
        let mut bad = encrypted(V1, b"cfcd208495d565ef", plain, 13, 2, true);
        for n in [6, 14, 15, 30, 32] {
            assert!(decode(bad[..n].to_vec(), &Keys::default()).is_err());
        }
        bad[10..14].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode(bad, &Keys::default()).is_err());
        Ok(())
    }

    #[test]
    fn aligned_v2_and_short_gif_tail() -> Result<()> {
        let key = b"0123456789abcdef";
        let keys = Keys::parse(Some("0123456789abcdef"), None)?;
        let plain = b"GIF89a123456789\x01more\0;";
        for pad in [false, true] {
            let data = encrypted(V2, key, plain, 16, 2, pad);
            assert_eq!(decode(data, &keys)?.bytes, plain);
        }
        let data = encrypted(V2, key, plain, 16, 1, false);
        assert!(decode(data.clone(), &keys).is_err());
        assert_eq!(
            decode(data, &Keys::parse(Some("0123456789abcdef"), Some("5a"))?)?.bytes,
            plain
        );
        for bad in [
            b"\xff\xd8\xffshort".as_slice(),
            b"GIF89atest",
            b"\x89PNG\r\n\x1a\n",
        ] {
            assert!(decode(bad.to_vec(), &keys).is_err());
        }
        Ok(())
    }

    #[test]
    fn cached_image_skips_directory_scan_and_failed_validation_falls_back() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("xwechat_files");
        fs::create_dir_all(root.join("demo"))?;
        let data = tmp.path().join("data");
        let plain = b"GIF89a1234567890\x00;";
        let saved = b"0123456789abcdef";
        let input = encrypted(V2, saved, plain, 16, 2, false);
        let sample = root.join("demo/sample.dat");
        fs::write(&sample, &input)?;
        set_key(
            &root,
            &data,
            "demo",
            &sample,
            Keys::parse(Some("0123456789abcdef"), Some("5a"))?,
        )?;
        let keys = Keys::resolve(&root, &data, Some("demo"), None, None)?;
        let fallback = &keys.fallback.as_ref().unwrap().keys;
        assert_eq!(decode(input, &keys)?.bytes, plain);
        assert_eq!(decode(plain.to_vec(), &keys)?.bytes, plain);
        assert!(fallback.get().is_none());

        let dir = tmp.path().join("app_data/net/kvcomm");
        fs::create_dir_all(&dir)?;
        let entry = dir.join("key_90_demo.statistic");
        fs::write(&entry, [])?;
        let other = candidates(&root, "demo")[0].0;
        let alternate = encrypted(V2, &other, plain, 16, 2, false);
        assert_eq!(decode(alternate.clone(), &keys)?.bytes, plain);
        assert!(fallback.get().is_some());
        fs::remove_file(entry)?;
        assert_eq!(decode(alternate, &keys)?.bytes, plain);
        Ok(())
    }

    #[test]
    fn v2_key_validation_and_png() -> Result<()> {
        let key = b"0123456789abcdef";
        let plain = b"\x89PNG\r\n\x1a\n1234567890IEND\xaeB\x60\x82";
        let input = encrypted(V2, key, plain, 9, 8, true);
        assert!(decode(input.clone(), &Keys::default()).is_err());
        assert!(decode(input.clone(), &Keys::parse(Some("aaaaaaaaaaaaaaaa"), None)?).is_err());
        assert!(Keys::parse(Some("short"), None).is_err());
        assert!(Keys::parse(Some("0123456789abcdef"), Some("100")).is_err());
        for value in ["0123456789abcdef", &hex::encode(key)] {
            let keys = Keys::parse(Some(value), None)?;
            let result = decode(input.clone(), &keys)?;
            assert_eq!(result.format, "v2");
            assert_eq!(result.bytes, plain);
            let mut corrupt = input.clone();
            *corrupt.last_mut().unwrap() ^= 1;
            assert!(decode(corrupt, &keys).is_err());
            let webp = b"RIFF\x0c\0\0\0WEBPtestDATA";
            let data = encrypted(V2, key, webp, 16, 4, true);
            assert!(decode(data.clone(), &keys).is_err());
            assert_eq!(
                decode(data, &Keys::parse(Some(value), Some("0x5A"))?)?.bytes,
                webp
            );
        }
        Ok(())
    }

    fn synthetic_wxgf(header_len: u8, start_code: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"wxgf");
        out.push(header_len);
        out.resize(usize::from(header_len), 0);
        // 至少留出 4 字节大端长度头（当 header_len 较小时额外垫零）
        if out.len() < 9 {
            out.resize(9, 0);
        }
        let mut nalu = start_code.to_vec();
        nalu.extend_from_slice(body);
        out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
        out.extend_from_slice(&nalu);
        out
    }

    #[test]
    fn v2_wxgf_heic_and_avif_decode() -> Result<()> {
        let key = b"0123456789abcdef";
        let keys = Keys::parse(Some("0123456789abcdef"), Some("5a"))?;

        let wxgf = synthetic_wxgf(15, b"\x00\x00\x00\x01", b"\x40\x01\x0c\x01\xff\xff\x01\x60");
        let enc_wxgf = encrypted(V2, key, &wxgf, 16, 4, true);
        let decoded = decode(enc_wxgf.clone(), &keys)?;
        assert_eq!(decoded.format, "v2");
        assert_eq!(decoded.image_type, "wxgf");
        assert_eq!(decoded.bytes, wxgf);

        // 错误密钥、缺少 XOR 密钥、无 XOR 段、分片损坏均应符合预期。
        assert!(decode(
            enc_wxgf.clone(),
            &Keys::parse(Some("aaaaaaaaaaaaaaaa"), Some("5a"))?
        )
        .is_err());
        let no_xor_err = decode(
            enc_wxgf.clone(),
            &Keys::parse(Some("0123456789abcdef"), None)?,
        )
        .err()
        .expect("expected MissingKey");
        assert!(no_xor_err.is::<MissingKey>());
        let enc_no_tail = encrypted(V2, key, &wxgf, 16, 0, true);
        assert_eq!(
            decode(enc_no_tail, &Keys::parse(Some("0123456789abcdef"), None)?)?.bytes,
            wxgf
        );
        let mut bad_part = wxgf.clone();
        bad_part[15..19].copy_from_slice(&999u32.to_be_bytes());
        let enc_bad_part = encrypted(V2, key, &bad_part, 16, 0, true);
        assert!(decode(enc_bad_part, &keys).is_err());

        // key_status --sample 也能验证 V2 WXGF 样本。
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("xwechat_files");
        fs::create_dir_all(root.join("demo"))?;
        let data = tmp.path().join("data");
        let sample = root.join("demo/sample_wxgf.dat");
        fs::write(&sample, &enc_wxgf)?;
        let saved = set_key(
            &root,
            &data,
            "demo",
            &sample,
            Keys::parse(Some("0123456789abcdef"), Some("5a"))?,
        )?;
        assert_eq!(saved.sample_verified, Some(true));
        let checked = key_status(&root, &data, "demo", false, Some(&sample))?;
        assert_eq!(checked.sample_verified, Some(true));

        for (brand, expected) in [(b"heic", "heic"), (b"avif", "avif")] {
            let mut plain = Vec::new();
            plain.extend_from_slice(&24u32.to_be_bytes());
            plain.extend_from_slice(b"ftyp");
            plain.extend_from_slice(brand);
            plain.extend_from_slice(&0u32.to_be_bytes());
            plain.extend_from_slice(brand);
            plain.extend_from_slice(b"mif1");
            assert_eq!(
                decode(plain.clone(), &Keys::default())?.image_type,
                expected
            );
            let enc = encrypted(V2, key, &plain, 16, 4, true);
            let decoded = decode(enc, &keys)?;
            assert_eq!(decoded.format, "v2");
            assert_eq!(decoded.image_type, expected);
            assert_eq!(decoded.bytes, plain);
            // 截断或非法 box size 必须拒绝。
            let mut truncated = plain.clone();
            truncated.truncate(12);
            assert!(decode(truncated, &Keys::default()).is_err());
            let mut bad_box = plain;
            bad_box[..4].copy_from_slice(&999u32.to_be_bytes());
            assert!(decode(bad_box, &Keys::default()).is_err());
        }
        Ok(())
    }
}
