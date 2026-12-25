#[path = "export_commit.rs"]
mod commit;
use super::{changes, query, ContactBook, Databases, Message, Query};
use crate::{
    core::paths::now,
    domain::{image_dat, message_attachment as attachment, state::State, write_export},
    platform::media_output,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

#[derive(clap::Args)]
pub struct Options {
    /// 导出本地图片、视频和语音，JSONL 含逐条媒体状态和相对路径
    #[arg(long)]
    pub with_media: bool,
    /// 解密本地 V2 图片的密钥，也可用 WXKIT_IMAGE_AES_KEY
    #[arg(long, requires = "with_media", allow_hyphen_values = true)]
    aes_key: Option<String>,
    /// 图片 XOR 密钥（两位十六进制）
    #[arg(long, requires = "with_media")]
    xor_key: Option<String>,
    /// 目标文件已存在时拒绝写入
    #[arg(long)]
    no_overwrite: bool,
    /// 按检查点增量导出，仅支持 md、jsonl 和 txt
    #[arg(long)]
    pub incremental: bool,
    /// 增量检查点名称，默认按会话、格式和输出路径生成
    #[arg(long, requires = "incremental")]
    state: Option<String>,
    /// 将增量结果追加到目标文件，需配合 --incremental
    #[arg(long)]
    append: bool,
    /// 每批保存进度，中断后用原命令续传
    #[arg(long, requires = "append", conflicts_with_all = ["no_overwrite", "reset_checkpoint"])]
    resume: bool,
    /// 向标准错误输出批次进度
    #[arg(long)]
    progress: bool,
    /// 重新查找增量 JSONL 内未成功导出的本地媒体
    #[arg(long, requires_all = ["append","with_media"], conflicts_with_all = ["no_overwrite","reset_checkpoint"])]
    retry_media: bool,
    /// 忽略旧检查点并重建增量导出文件
    #[arg(long, requires = "incremental")]
    reset_checkpoint: bool,
}

impl Options {
    pub(crate) fn validate(&self, format: &str) -> Result<()> {
        ensure!(
            !self.retry_media || format == "jsonl",
            "--retry-media 仅支持增量 JSONL"
        );
        ensure!(
            format != "html" || !(self.incremental || self.append),
            "HTML 为完整单文件文档，不支持局部增量覆盖，请改用全量 HTML 导出或用 jsonl/md/txt 做增量导出"
        );
        ensure!(
            !self.append || self.incremental,
            "--append 需要 --incremental"
        );
        ensure!(
            !self.with_media || matches!(format, "html" | "md" | "jsonl"),
            "--with-media 仅支持 html、md 或 jsonl"
        );
        Ok(())
    }
}

fn fingerprint(path: &Path) -> Result<(u64, String)> {
    let mut file = fs::File::open(path)?;
    ensure!(file.metadata()?.is_file(), "导出目标必须为普通文件");
    let mut hash = Sha256::new();
    let size = io::copy(&mut file, &mut hash)?;
    Ok((size, hex::encode(hash.finalize())))
}

// 在缓冲区写入临时文件时计算回执摘要，避免为大文件再做一次全量读取。
struct ExportWriter<'a> {
    file: &'a mut fs::File,
    hash: Sha256,
}

impl Write for ExportWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = self.file.write(bytes)?;
        self.hash.update(&bytes[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    source_root: PathBuf,
    chat_username: String,
    format: String,
    out_path: PathBuf,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    since: Option<i64>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    until: Option<i64>,
    file_size: u64,
    file_sha256: String,
    // 旧版检查点未保存这两个选项，首次成功续写时补齐。
    raw: Option<bool>,
    with_media: Option<bool>,
    offset_seconds: Option<i32>,
    delivered: Option<Delivered>,
    exported_total: usize,
    // 旧检查点未记录正文解码异常，不能根据本次新增消息推断历史总数。
    decode_error_total: Option<usize>,
    updated_at: u64,
}

// 单会话内按服务器 ID 去重，零 ID 只在同一分片内按 local_id 去重。
#[derive(Default, Serialize, Deserialize)]
pub(in crate::domain) struct Delivered {
    servers: BTreeSet<i64>,
    locals: BTreeMap<String, BTreeSet<i64>>,
}

impl Delivered {
    pub(super) fn contains(&self, shard: &str, local: i64, server: i64) -> bool {
        if server == 0 {
            self.locals
                .get(shard)
                .is_some_and(|ids| ids.contains(&local))
        } else {
            self.servers.contains(&server)
        }
    }

    fn add(&mut self, shard: &str, local: i64, server: i64) {
        if server == 0 {
            self.locals
                .entry(shard.to_owned())
                .or_default()
                .insert(local);
        } else {
            self.servers.insert(server);
        }
    }

    fn from_jsonl(path: &Path, expected: usize) -> Result<Self> {
        #[derive(Deserialize)]
        struct Id {
            source_shard: String,
            local_id: i64,
            server_id: i64,
        }
        let mut result = Self::default();
        let mut count = 0;
        for line in BufReader::new(fs::File::open(path)?).lines() {
            let id: Id = serde_json::from_str(&line?)?;
            result.add(&id.source_shard, id.local_id, id.server_id);
            count += 1;
        }
        ensure!(count == expected, "旧检查点条数与文件不一致");
        Ok(result)
    }
}

#[test]
fn legacy_jsonl_tracks_server_ids_and_shard_local_ids() -> Result<()> {
    let mut file = tempfile::NamedTempFile::new()?;
    writeln!(
        file,
        "{}",
        json!({"source_shard":"a","local_id":10,"server_id":9007199254740993_i64})
    )?;
    writeln!(
        file,
        "{}",
        json!({"source_shard":"a","local_id":30,"server_id":0})
    )?;
    let seen = Delivered::from_jsonl(file.path(), 2)?;
    assert!(seen.contains("b", 33, 9007199254740993));
    assert!(seen.contains("a", 30, 0));
    assert!(!seen.contains("b", 30, 0));
    assert!(!seen.contains("a", 20, 0));
    assert!(Delivered::from_jsonl(file.path(), 3).is_err());
    Ok(())
}

#[test]
fn checkpoints_require_explicit_time_bounds() {
    let mut value = json!({
        "source_root":"demo","chat_username":"demo","format":"jsonl","out_path":"archive",
        "file_size":0,"file_sha256":"","position":super::Progress::default(),
        "exported_total":0,"updated_at":0
    });
    assert!(serde_json::from_value::<Checkpoint>(value.clone()).is_err());
    value["since"] = Value::Null;
    value["until"] = Value::Null;
    assert!(serde_json::from_value::<Checkpoint>(value).is_ok());
}

pub struct Job<'a> {
    pub offset: time::UtcOffset,
    pub data: &'a Path,
    pub chat: &'a str,
    pub out: &'a Path,
    pub format: &'a str,
    pub options: &'a Options,
}

impl Job<'_> {
    pub fn run(&self, dbs: &Databases<'_>, book: &ContactBook, q: &Query<'_>) -> Result<Value> {
        let Self {
            offset,
            data,
            chat,
            out,
            format,
            options: o,
        } = *self;
        let path = media_output(dbs.root, out)?;
        let username = q.chat.context("导出需要指定会话")?;
        let source_root = dbs.root.canonicalize()?;
        let task = hex::encode(Sha256::digest(serde_json::to_vec(&(
            &source_root,
            dbs.wxid,
            username,
            format,
            &o.state,
            q.since,
            q.until,
            offset.whole_seconds(),
            q.raw,
            o.with_media,
            o.incremental,
            o.append,
        ))?));
        let output = commit::Output::open(
            dbs.root,
            data,
            &path,
            task,
            o.no_overwrite,
            o.reset_checkpoint,
        )?;
        let mut total = 0;
        let mut previous_errors = Some(0);
        let mut append = false;
        let mut first_export = true;
        let mut file_size = 0;
        let mut file_sha256 = String::new();
        let mut create_only = o.no_overwrite;
        let mut delivered = Delivered::default();
        let state = if o.incremental {
            let key = o.state.clone().unwrap_or_else(|| {
                format!(
                    "{:x}",
                    Sha256::digest(format!("{username}\0{format}\0{}", path.display()))
                )
            });
            let state = State::open(
                dbs.root,
                data,
                &Path::new("export-checkpoints").join(dbs.wxid),
                &key,
            )?;
            // 同一把检查点锁下，核对上次在输出替换与检查点提交之间中断的批次。
            let pending = State::open(
                dbs.root,
                data,
                &Path::new("export-pending").join(dbs.wxid),
                &key,
            )?;
            if !o.reset_checkpoint {
                ensure!(
                    o.append || !path.try_exists()?,
                    "增量目标已存在，请使用 --append、新输出路径或 --reset-checkpoint"
                );
                if let Some(next) = pending.read::<Checkpoint>()? {
                    ensure!(
                        next.out_path == path
                            && next.source_root == source_root
                            && next.chat_username == username
                            && next.format == format,
                        "未完成批次与本次导出不匹配"
                    );
                    if path.try_exists()?
                        && fingerprint(&path)? == (next.file_size, next.file_sha256.clone())
                    {
                        pending.publish_to(&state)?;
                    } else {
                        pending.clear()?;
                    }
                }
                if let Some(c) = state
                    .read::<Checkpoint>()
                    .context("检查点已过期或损坏，请用 --reset-checkpoint 重建")?
                {
                    ensure!(
                        c.source_root == source_root
                            && c.chat_username == username
                            && c.format == format
                            && c.out_path == path,
                        "检查点的数据源、会话、格式或输出路径不一致，请用 --reset-checkpoint 重建"
                    );
                    ensure!(
                        (c.since, c.until) == (q.since, q.until),
                        "检查点的 since 或 until 不一致，请用 --reset-checkpoint 重建"
                    );
                    ensure!(
                        c.raw.is_none_or(|raw| raw == q.raw)
                            && c.with_media.is_none_or(|media| media == o.with_media),
                        "检查点的 --raw 或 --with-media 不一致，请保持原参数、换新路径或用 --reset-checkpoint 重建"
                    );
                    (file_size, file_sha256) = fingerprint(&path)
                        .context("目标文件缺失或不可读，请用 --reset-checkpoint 重建")?;
                    ensure!(
                        c.offset_seconds.is_none_or(|s| s == offset.whole_seconds()),
                        "检查点的 --tz 不一致，请使用原时区或更换输出路径"
                    );
                    ensure!(
                        file_size == c.file_size && file_sha256 == c.file_sha256,
                        "目标文件已被修改，请用 --reset-checkpoint 重建"
                    );
                    append = o.append && c.file_size > 0;
                    first_export = false;
                    total = c.exported_total;
                    ensure!(
                        c.decode_error_total.is_none_or(|n| n <= total),
                        "检查点的正文异常数超过导出条数，请用 --reset-checkpoint 重建"
                    );
                    if total > 0 {
                        previous_errors = c.decode_error_total;
                    }
                    delivered = match c.delivered {
                        Some(ids) => {
                            ensure!(
                                ids.servers.len() + ids.locals.values().map(BTreeSet::len).sum::<usize>() == total,
                                "检查点的消息标识数量与导出条数不一致，请用 --reset-checkpoint 重建"
                            );
                            ids
                        }
                        None if format == "jsonl" => Delivered::from_jsonl(&path, total).context(
                            "无法从旧 JSONL 恢复消息标识，请换新路径或用 --reset-checkpoint 重建",
                        )?,
                        None => anyhow::bail!(
                            "旧检查点缺少消息标识，请换新路径或用 --reset-checkpoint 重建"
                        ),
                    };
                } else if path.try_exists()? {
                    ensure!(
                        path.metadata()?.len()==0,
                        "无检查点且目标文件非空，请换新路径、移除旧文件或用 --reset-checkpoint 重建"
                    );
                } else {
                    create_only = true;
                }
            }
            Some((state, pending))
        } else {
            None
        };
        // 在去重后多取一条。普通导出保留最新消息，增量导出保留最早的未交付消息。
        // 批内游标仅本次调用有效，下次仍从头核对历史补录。
        let batch_size = if o.incremental { 8192 } else { usize::MAX };
        let mut positions = BTreeMap::new();
        let mut probe = Query {
            limit: q.limit.min(batch_size).saturating_add(1),
            ..q.clone()
        };
        let (mut rows, skipped) = if o.incremental {
            // 迁移补入的旧编号可能低于上次最大值，必须先按完整身份过滤，再应用条数限制。
            let batch = changes(
                dbs,
                book,
                &probe,
                &[username.to_owned()],
                &positions,
                Some(&delivered),
            )?;
            (batch.rows, super::Coverage::default())
        } else {
            let result = query(dbs, book, &probe)?;
            (result.messages, result.coverage)
        };
        let mut truncated = rows.len() > q.limit.min(batch_size);
        if truncated {
            if o.incremental || q.desc {
                rows.pop();
            } else {
                rows.remove(0);
            }
        }
        let partial = !skipped.is_empty();
        ensure!(
            !partial || !path.try_exists()?,
            "部分消息分片不可用，拒绝用不完整导出覆盖已有文件"
        );
        let mut degraded = vec![];
        let mut media = 0usize;
        let (mut missing_file, mut missing_key, mut db_unavailable, mut decode_errors) =
            (0usize, 0usize, 0usize, 0usize);
        let retry = o.retry_media && append;
        let keys = if o.with_media && (!rows.is_empty() || retry) {
            Some(image_dat::Keys::resolve(
                dbs.root,
                data,
                Some(dbs.wxid),
                o.aes_key.as_deref(),
                o.xor_key.as_deref(),
            )?)
        } else {
            None
        };
        let mut prepare_media = |rows: &[Message]| -> Result<Vec<Option<Media>>> {
            let mut images: Vec<Option<Media>> = (0..rows.len()).map(|_| None).collect();
            let Some(keys) = &keys else {
                return Ok(images);
            };
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .context("导出文件名无效")?;
            let dir = format!("{stem}_assets");
            let assets = media_output(dbs.root, &path.with_file_name(&dir))?;
            let prefix = if format == "jsonl" {
                dir
            } else {
                url::form_urlencoded::byte_serialize(dir.as_bytes())
                    .collect::<String>()
                    .replace('+', "%20")
            };
            for (m, src) in rows
                .iter()
                .zip(&mut images)
                .filter(|(m, _)| matches!(m.msg_type, "image" | "video" | "voice"))
            {
                let target = attachment::Target {
                    chat_username: &m.chat_username,
                    local_id: m.local_id,
                    server_id: m.server_id,
                    create_time: m.create_time,
                    msg_type: m.msg_type,
                };
                let result = src.insert(export_media(dbs, target, keys, &assets)?);
                match result {
                    Media::Exported(name, thumb) => {
                        media += 1;
                        if *thumb {
                            degraded.push(json!({"local_id":m.local_id,"server_id":m.server_id,"degraded_to_thumb":true}));
                        }
                        *name = format!("{prefix}/{name}");
                    }
                    Media::MissingFile => missing_file += 1,
                    Media::MissingKey => missing_key += 1,
                    Media::Unavailable => db_unavailable += 1,
                    Media::DecodeError => decode_errors += 1,
                }
            }
            Ok(images)
        };
        // 首次空结果也创建文件，保证回执中的路径可直接交给校验器。
        let updated = o.incremental && (first_export || !rows.is_empty() || retry);
        let mut exported = rows.len();
        let mut body_errors = 0usize;
        let mut retried = 0;
        let mut recovered = 0;
        if !o.incremental || updated {
            let mut first_batch = true;
            let mut hash = Sha256::new();
            let mut previous = None;
            loop {
                let start = if first_batch { 0 } else { file_size };
                let mut tmp = output.begin()?;
                {
                    let mut writer = ExportWriter {
                        file: tmp.as_file_mut(),
                        hash,
                    };
                    let mut w = BufWriter::new(&mut writer);
                    if format == "html" {
                        body_errors = rows.iter().filter(|m| m.decode_error).count();
                        let images = prepare_media(&rows)?;
                        let available = images
                            .iter()
                            .flatten()
                            .filter(|m| matches!(m, Media::Exported(..)))
                            .count();
                        html(
                            &mut w,
                            chat,
                            &rows,
                            &images,
                            available,
                            images.iter().flatten().count() - available,
                            offset,
                        )?;
                    } else {
                        if append && first_batch {
                            ensure!(path.is_file(), "追加目标必须为普通文件");
                            let mut old = fs::File::open(&path)?;
                            if retry && first_batch {
                                (retried, recovered) = retry_missing(
                                    dbs,
                                    username,
                                    &path,
                                    keys.as_ref().context("未初始化媒体查找")?,
                                    &old,
                                    &mut w,
                                )?;
                            } else {
                                io::copy(&mut old, &mut w)?;
                                old.seek(SeekFrom::End(-1))?;
                                let mut end = [0];
                                old.read_exact(&mut end)?;
                                if end[0] != b'\n' {
                                    writeln!(w)?;
                                }
                            }
                        }
                        if format == "md" && !append {
                            writeln!(w, "# {chat}\n")?;
                        }
                        loop {
                            for (m, src) in rows.iter().zip(prepare_media(&rows)?) {
                                body_errors += usize::from(m.decode_error);
                                let when = OffsetDateTime::from_unix_timestamp(m.create_time)
                                    .ok()
                                    .and_then(|t| t.checked_to_offset(offset))
                                    .and_then(|t| t.format(&Rfc3339).ok())
                                    .unwrap_or_else(|| m.create_time.to_string());
                                if format == "jsonl" {
                                    let mut row = serde_json::to_value(m)?;
                                    row["timestamp"] = json!(when);
                                    if let Some(media) = src {
                                        row["media"] = media.details(m.msg_type);
                                    }
                                    serde_json::to_writer(&mut w, &row)?;
                                    writeln!(w)?;
                                } else {
                                    let sender = m.sender_name.as_deref().unwrap_or("未知发送者");
                                    if format == "txt" {
                                        writeln!(w, "[{when}] {sender}\n{}\n", m.content)?;
                                    } else {
                                        writeln!(w, "## {when} · {sender}\n\n{}\n", m.content)?;
                                    }
                                    if let (Some(Media::Exported(src, _)), "md") = (src, format) {
                                        let label = match m.msg_type {
                                            "video" => "[视频]",
                                            "voice" => "[语音]",
                                            _ => "![图片]",
                                        };
                                        writeln!(w, "{label}({src})\n")?;
                                    }
                                    if let Some(raw) = &m.raw {
                                        writeln!(w, "原文\n")?;
                                        for line in raw.lines() {
                                            writeln!(w, "    {line}")?;
                                        }
                                        writeln!(w)?;
                                    }
                                }
                            }
                            if !o.incremental {
                                break;
                            }
                            for m in &rows {
                                delivered.add(&m.source_shard, m.local_id, m.server_id);
                                if truncated && exported < q.limit {
                                    positions
                                        .entry(m.chat_username.clone())
                                        .or_default()
                                        .advance(m);
                                }
                            }
                            if o.progress && !o.resume {
                                eprintln!("已写入临时文件 {exported} 条");
                            }
                            if o.resume || !truncated || exported == q.limit {
                                break;
                            }
                            let take = (q.limit - exported).min(batch_size);
                            probe.limit = take + 1;
                            rows = changes(
                                dbs,
                                book,
                                &probe,
                                &[username.to_owned()],
                                &positions,
                                Some(&delivered),
                            )?
                            .rows;
                            truncated = rows.len() > take;
                            rows.truncate(take);
                            exported += rows.len();
                        }
                    }
                    w.flush()?;
                    drop(w);
                    writer.file.sync_all()?;
                    if let Some(stamp) = &previous {
                        ensure!(
                            *stamp == commit::stamp(&path)?,
                            "目标文件已被修改，已停止续传"
                        );
                    } else if !first_export {
                        ensure!(
                            fingerprint(&path)? == (file_size, file_sha256.clone()),
                            "目标文件已被修改，已停止续传"
                        );
                    }
                    file_size = start + writer.file.metadata()?.len();
                    hash = writer.hash;
                    file_sha256 = hex::encode(hash.clone().finalize());
                    if let Some((_, pending)) = &state {
                        let mut next = Checkpoint {
                            source_root: source_root.clone(),
                            chat_username: username.to_owned(),
                            format: format.to_owned(),
                            out_path: path.clone(),
                            since: q.since,
                            until: q.until,
                            file_size,
                            file_sha256: file_sha256.clone(),
                            raw: Some(q.raw),
                            with_media: Some(o.with_media),
                            offset_seconds: Some(offset.whole_seconds()),
                            delivered: Some(std::mem::take(&mut delivered)),
                            exported_total: total + exported,
                            decode_error_total: previous_errors.map(|n| n + body_errors),
                            updated_at: now(),
                        };
                        pending.save(&next)?;
                        delivered = next.delivered.take().unwrap();
                    }
                }
                if first_batch {
                    output.replace(tmp, create_only || partial)?;
                } else {
                    output.append(tmp, start, file_size, &file_sha256)?;
                }
                if o.resume {
                    previous = Some(commit::stamp(&path)?);
                    if !truncated || exported == q.limit {
                        ensure!(
                            fingerprint(&path)? == (file_size, file_sha256.clone()),
                            "续传输出完整性校验失败，未推进检查点"
                        );
                    }
                }
                if let Some((state, pending)) = &state {
                    pending.publish_to(state)?;
                }
                if o.progress || o.resume {
                    eprintln!("已保存 {} 条消息", total + exported);
                }
                if !o.resume || !truncated || exported == q.limit {
                    break;
                }
                append = true;
                first_batch = false;
                let take = (q.limit - exported).min(batch_size);
                probe.limit = take + 1;
                rows = changes(
                    dbs,
                    book,
                    &probe,
                    &[username.to_owned()],
                    &positions,
                    Some(&delivered),
                )?
                .rows;
                truncated = rows.len() > take;
                rows.truncate(take);
                exported += rows.len();
            }
        }
        let missing = missing_file + missing_key + db_unavailable + decode_errors;
        Ok(
            json!({"out":out,"file_sha256":file_sha256,"count":exported,"exported":exported,
                "truncated":truncated,"messages_complete":!truncated && !partial,
                "decode_error_count":body_errors,"decode_error_total":previous_errors.map(|n| n + body_errors),
                "incremental":o.incremental,"incremental_mode":o.incremental.then_some("append_only"),
                "degraded_media_count":degraded.len(),"degraded_media":degraded,"degraded_to_thumb":!degraded.is_empty(),
                "checkpoint_updated":updated,"exported_total":total+exported,"media_exported":media,
                "media_retried":retried,"media_recovered":recovered,"media_still_missing":retried-recovered,
                "media_missing":missing,"media_missing_file":missing_file,"media_missing_key":missing_key,
                "media_db_unavailable":db_unavailable,"media_decode_errors":decode_errors,"skipped_shards":skipped.skipped_shards,"shard_errors":skipped.shard_errors}),
        )
    }
}

enum Media {
    Exported(String, bool),
    MissingFile,
    MissingKey,
    Unavailable,
    DecodeError,
}

impl Media {
    fn details(&self, kind: &str) -> Value {
        let status = match self {
            Self::Exported(name, thumb) => {
                return json!({
                    "type":kind, "status":"available", "relative_path":name,
                    "is_thumbnail":thumb
                })
            }
            Self::MissingFile => "missing_file",
            Self::MissingKey => "missing_key",
            Self::Unavailable => "db_unavailable",
            Self::DecodeError => "decode_error",
        };
        json!({"type":kind,"status":status})
    }
}

fn retry_missing(
    dbs: &Databases<'_>,
    username: &str,
    path: &Path,
    keys: &image_dat::Keys,
    old: &fs::File,
    mut w: impl Write,
) -> Result<(usize, usize)> {
    let (mut retried, mut recovered) = (0, 0);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .context("导出文件名无效")?;
    let dir = format!("{stem}_assets");
    let assets = media_output(dbs.root, &path.with_file_name(&dir))?;
    for line in BufReader::new(old).lines() {
        let line = line?;
        let mut row: Value = serde_json::from_str(&line)?;
        if matches!(
            row["media"]["status"].as_str(),
            Some("missing_file" | "missing_key" | "db_unavailable" | "decode_error")
        ) {
            let kind = row["msg_type"].as_str().context("缺少媒体类型")?;
            ensure!(
                row["chat_username"] == username && matches!(kind, "voice" | "image" | "video"),
                "媒体记录与会话不一致"
            );
            let target = attachment::Target {
                chat_username: username,
                local_id: row["local_id"].as_i64().context("缺少 local_id")?,
                server_id: row["server_id"].as_i64().context("缺少 server_id")?,
                create_time: row["create_time"].as_i64().context("缺少 create_time")?,
                msg_type: kind,
            };
            let mut result = export_media(dbs, target, keys, &assets)?;
            retried += 1;
            if let Media::Exported(name, _) = &mut result {
                recovered += 1;
                *name = format!("{dir}/{name}");
            }
            row["media"] = result.details(kind);
            serde_json::to_writer(&mut w, &row)?;
            writeln!(w)?;
        } else {
            writeln!(w, "{line}")?;
        }
    }
    Ok((retried, recovered))
}

fn export_media(
    dbs: &Databases<'_>,
    target: attachment::Target<'_>,
    keys: &image_dat::Keys,
    assets: &Path,
) -> Result<Media> {
    export_media_with_options(
        dbs,
        target,
        keys,
        assets,
        &crate::domain::wxgf::TranscodeOptions::default(),
    )
}

fn export_media_with_options(
    dbs: &Databases<'_>,
    target: attachment::Target<'_>,
    keys: &image_dat::Keys,
    assets: &Path,
    wxgf_opts: &crate::domain::wxgf::TranscodeOptions<'_>,
) -> Result<Media> {
    let account = dbs.root.join(dbs.wxid);
    let report = attachment::locate(dbs, &account, attachment::Target { ..target })?;
    if let Some(payload) = &report.database_payload {
        let bytes = attachment::voice_bytes(dbs, &target, payload)?;
        let (ext, data) = match crate::domain::voice::format(&bytes) {
            "silk_wechat" => ("silk", &bytes[1..]),
            "unknown" => ("bin", &bytes[..]),
            ext => (ext, &bytes[..]),
        };
        fs::create_dir_all(assets)?;
        let name = format!("{:x}.{ext}", Sha256::digest(data));
        let path = assets.join(&name);
        ensure!(media_output(dbs.root, &path)? == path, "语音路径无效");
        write_export(dbs.root, &path, |w| Ok(w.write_all(data)?))?;
        return Ok(Media::Exported(name, false));
    }
    if report.status == attachment::Status::Unavailable {
        return Ok(Media::Unavailable);
    }
    let mut failure = Media::MissingFile;
    for item in &report.files {
        if target.msg_type == "video" {
            if item.role != "original" {
                continue;
            }
            fs::create_dir_all(assets)?;
            let temp = tempfile::tempdir_in(assets)?;
            let copy = attachment::export_file(
                dbs.root,
                &account,
                &report,
                &item.relative_path,
                &temp.path().join("video"),
                None,
            )?;
            let (_, digest) = fingerprint(&copy.path)?;
            let name = format!("{digest}.mp4");
            let path = assets.join(&name);
            ensure!(media_output(dbs.root, &path)? == path, "视频路径无效");
            if !path.exists() || fingerprint(&path)?.1 != digest {
                fs::rename(copy.path, path)?;
            }
            return Ok(Media::Exported(name, false));
        }
        fs::create_dir_all(assets)?;
        let temp = tempfile::tempdir_in(assets)?;
        let copy = match attachment::export_file_with_options(
            dbs.root,
            &account,
            &report,
            &item.relative_path,
            &temp.path().join("image"),
            Some(keys),
            wxgf_opts,
        ) {
            Ok(copy) => copy,
            Err(e) => {
                if e.is::<image_dat::MissingKey>() {
                    failure = Media::MissingKey;
                } else if let Some(io) = e.downcast_ref::<io::Error>() {
                    if io.kind() != io::ErrorKind::NotFound {
                        return Err(e);
                    }
                } else if !matches!(failure, Media::MissingKey) {
                    failure = Media::DecodeError;
                }
                continue;
            }
        };
        let ext = copy.decrypted.context("图片格式未知")?.image_type;
        if ext == "wxgf" {
            // 未转码的 WXGF 不能直接作为 HTML/Markdown 图片，继续尝试高清或缩略图回退。
            if !matches!(failure, Media::MissingKey) {
                failure = Media::DecodeError;
            }
            continue;
        }
        let bytes = image_dat::read_image(&fs::File::open(copy.path)?)?;
        let name = format!("{:x}.{ext}", Sha256::digest(&bytes));
        let target = assets.join(&name);
        ensure!(
            media_output(dbs.root, &target)? == target,
            "图片目标路径无效"
        );
        write_export(dbs.root, &target, |f| Ok(f.write_all(&bytes)?))?;
        return Ok(Media::Exported(name, item.role.ends_with("thumbnail")));
    }
    Ok(failure)
}

pub(crate) fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn html(
    w: &mut impl Write,
    chat: &str,
    rows: &[Message],
    images: &[Option<Media>],
    media: usize,
    missing: usize,
    offset: time::UtcOffset,
) -> Result<()> {
    let senders: BTreeMap<_, _> = rows
        .iter()
        .map(|m| {
            (
                m.sender_username.as_deref().unwrap_or(""),
                m.sender_name.as_deref().unwrap_or("未知发送者"),
            )
        })
        .collect();
    let title = escape(chat);
    write!(
        w,
        r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{title}</title>"#
    )?;
    w.write_all(include_str!("chat_style.html").as_bytes())?;
    write!(
        w,
        r#"<header><h1>{title}</h1><p>{} 条消息 · {} 位发送者 · 媒体 {media} 项 · 缺失 {missing} 项 · {offset}</p>
    <nav><input id="search" type="search" aria-label="搜索消息" placeholder="搜索消息"><select aria-label="发送者" id="sender"><option>全部发送者</option>"#,
        rows.len(),
        senders.len()
    )?;
    for (id, name) in &senders {
        write!(
            w,
            r#"<option value="{}">{}</option>"#,
            escape(id),
            escape(name)
        )?;
    }
    write!(w, "</select></nav></header><main>")?;
    let mut last = None;
    for (m, src) in rows.iter().zip(images) {
        let (day, clock) = OffsetDateTime::from_unix_timestamp(m.create_time)
            .ok()
            .and_then(|t| t.checked_to_offset(offset))
            .map(|t| {
                (
                    t.date().to_string(),
                    format!("{:02}:{:02}:{:02}", t.hour(), t.minute(), t.second()),
                )
            })
            .unwrap_or_else(|| ("未知日期".to_owned(), m.create_time.to_string()));
        if last.as_ref() != Some(&day) {
            if last.is_some() {
                write!(w, "</section>")?;
            }
            write!(w, "<section><h2>{day}</h2>")?;
            last = Some(day);
        }
        let id = m.sender_username.as_deref().unwrap_or("");
        let name = senders[id];
        let side = m.sender_role;
        let label = if m.is_revoke() { "撤回" } else { m.label };
        write!(
            w,
            r#"<article class="{side}" data-sender="{}"><b>{}</b><div><small>{} · {clock} · {label}</small><div class="bubble">{}"#,
            escape(id),
            escape(&name.chars().next().unwrap_or('?').to_string()),
            escape(name),
            escape(&m.content)
        )?;
        if let Some(Media::Exported(src, _)) = src {
            let src = escape(src);
            match m.msg_type {
                "video" => write!(
                    w,
                    r#"<video controls preload="none" src="{src}"></video><a href="{src}">视频</a>"#
                )?,
                "voice" => {
                    if !src.ends_with(".silk") && !src.ends_with(".bin") {
                        write!(w, r#"<audio controls preload="none" src="{src}"></audio>"#)?;
                    }
                    write!(w, r#"<a href="{src}">语音文件</a>"#)?;
                }
                _ => write!(w, r#"<img src="{src}" alt="图片" loading="lazy">"#)?,
            }
        }
        if let Some(raw) = &m.raw {
            write!(
                w,
                "<details><summary>原文</summary>{}</details>",
                escape(raw)
            )?;
        }
        write!(w, "</div></div></article>")?;
    }
    if last.is_some() {
        write!(w, "</section>")?;
    }
    write!(w, "</main></body></html>")?;
    Ok(())
}

#[test]
fn escapes_text_and_attributes() {
    assert_eq!(escape("<'\"&>"), "&lt;&#39;&quot;&amp;&gt;");
}
