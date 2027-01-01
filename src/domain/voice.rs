use super::{message, state::State, Databases};
use crate::core::{
    accounts::Scope,
    paths::{outside_source, private_subdir},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    io::{Read, Seek},
    path::{Path, PathBuf},
    process::{Command as Process, Stdio},
    time::{Duration, Instant, UNIX_EPOCH},
};

#[derive(clap::Args)]
pub struct Filter {
    /// 语音所在的会话名称或微信 ID
    #[arg(long)]
    chat: String,
    /// 按服务器消息 ID 筛选，与 --local-id 互斥
    #[arg(long, conflicts_with = "local_id", allow_negative_numbers = true)]
    server_id: Option<i64>,
    /// 按本地消息 ID 筛选
    #[arg(long)]
    local_id: Option<i64>,
    /// 起始时间（含），支持日期、时间或 Unix 秒
    #[arg(long, allow_hyphen_values = true)]
    since: Option<String>,
    /// 截止时间（含），仅填日期时包含当天
    #[arg(long, allow_hyphen_values = true)]
    until: Option<String>,
    /// 无偏移日期或时间使用的固定时区偏移，默认本机当前偏移
    #[arg(long, allow_hyphen_values = true)]
    tz: Option<String>,
    /// 本地解码器，使用 {input} 和 {output} 占位符
    #[arg(long)]
    decoder_cmd: Option<String>,
}

#[derive(clap::Args)]
pub struct Asr {
    /// 本机语音识别后端
    #[arg(long,default_value="auto",value_parser=["auto","whisper-cli","sherpa-onnx","custom"])]
    backend: String,
    /// 本地语音识别模型路径
    #[arg(long)]
    model: Option<PathBuf>,
    /// 本地转写命令，可用 {input}、{output}、{model}、{language}
    #[arg(long)]
    asr_cmd: Option<String>,
    /// 转写语言代码
    #[arg(long, default_value = "zh")]
    language: String,
    /// 禁用转写缓存
    #[arg(long)]
    no_cache: bool,
    /// 保留解码后的 WAV 文件的目录
    #[arg(long)]
    keep_wav: Option<PathBuf>,
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// 查询本地语音条数和解码器状态
    Status,
    /// 导出原始语音（微信 SILK 保存为 .silk）或解码为 WAV
    Export {
        #[command(flatten)]
        filter: Filter,
        /// 最多导出的语音条数
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// 微信数据目录外的输出目录
        #[arg(long)]
        out: PathBuf,
        /// 导出 WAV，微信 SILK 需安装 silk_v3_decoder 或指定 --decoder-cmd
        #[arg(long)]
        decode_wav: bool,
        /// 允许覆盖同名语音文件
        #[arg(long)]
        overwrite: bool,
    },
    /// 使用本地解码器和语音识别后端转写语音
    Transcribe {
        #[command(flatten)]
        filter: Filter,
        /// 最多转写的语音条数
        #[arg(long, default_value_t = 20)]
        limit: usize,
        #[command(flatten)]
        asr: Asr,
    },
}

pub fn status(dbs: &Databases<'_>) -> Value {
    let (mut total, mut readable) = (0u64, 0usize);
    let mut skipped = Vec::new();
    for db in dbs
        .dbs
        .iter()
        .filter(|d| Scope::Media.includes(&d.rel_path) && d.rel_path.starts_with("message/media_"))
    {
        match dbs.read(&db.rel_path,|c|Ok(c.query_row("SELECT count(*) FROM VoiceInfo WHERE typeof(voice_data)='blob' AND length(voice_data)>0",[],|r|r.get::<_,u64>(0))?)){
            Ok(n)=>{total+=n;readable+=1},Err(_)=>skipped.push(&db.rel_path),
        }
    }
    json!({"total":total,"shards_read":readable,"skipped_shards":skipped,"decoders":{"silk_v3_decoder":installed("silk_v3_decoder"),"ffmpeg":installed("ffmpeg")}})
}

struct Voice {
    server: i64,
    local: i64,
    time: i64,
    bytes: Vec<u8>,
}

pub(super) fn format(bytes: &[u8]) -> &'static str {
    match bytes {
        [2, rest @ ..] if rest.starts_with(b"#!SILK_V3") => "silk_wechat",
        b if b.starts_with(b"#!SILK_V3") => "silk",
        b if b.starts_with(b"#!AMR") => "amr",
        b if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WAVE") => "wav",
        b if b.starts_with(b"ID3")
            || (b.first() == Some(&255) && b.get(1).is_some_and(|v| v & 224 == 224)) =>
        {
            "mp3"
        }
        b if b.starts_with(b"OggS") => "ogg",
        _ => "unknown",
    }
}

impl Filter {
    fn fetch(
        &self,
        dbs: &Databases<'_>,
        chat: &str,
        limit: usize,
    ) -> Result<(Vec<Voice>, Vec<String>)> {
        if limit == 0 {
            return Ok((vec![], vec![]));
        }
        let (since, until) = message::time_range_in_offset(
            self.since.as_deref(),
            self.until.as_deref(),
            self.tz.as_deref(),
        )?;
        let single = self.server_id.is_some() || self.local_id.is_some();
        let limit = if single { 2 } else { limit };
        let mut rows = vec![];
        let mut skipped = vec![];
        let mut readable = false;
        let mut missing_keys = 0;
        for db in dbs.dbs.iter().filter(|d| {
            Scope::Media.includes(&d.rel_path) && d.rel_path.starts_with("message/media_")
        }) {
            let start = rows.len();
            let result = dbs.read(&db.rel_path, |conn| {
                let sql = "SELECT coalesce(v.svr_id,0),v.local_id,v.create_time,v.voice_data
                    FROM VoiceInfo v JOIN Name2Id n ON n.rowid=v.chat_name_id
                    WHERE n.user_name=?1 AND (?2 IS NULL OR v.svr_id=?2)
                    AND (?3 IS NULL OR v.local_id=?3) AND v.create_time BETWEEN ?4 AND ?5
                    AND typeof(v.voice_data)='blob' AND length(v.voice_data)>0
                    ORDER BY v.create_time DESC,v.local_id DESC LIMIT ?6";
                let mut stmt = conn.prepare(sql)?;
                let mut cursor = stmt.query(rusqlite::params![
                    chat,
                    self.server_id,
                    self.local_id,
                    since.unwrap_or(i64::MIN),
                    until.unwrap_or(i64::MAX),
                    limit
                ])?;
                while let Some(r) = cursor.next()? {
                    rows.push(Voice {
                        server: r.get(0)?,
                        local: r.get(1)?,
                        time: r.get(2)?,
                        bytes: r.get(3)?,
                    });
                }
                Ok(())
            });
            if let Err(error) = result {
                if db.salt_hex.as_ref().is_some_and(|salt| {
                    dbs.store
                        .keys
                        .get(&db.rel_path)
                        .is_none_or(|k| &k.salt_hex != salt)
                }) {
                    missing_keys += 1;
                } else if error.is::<rusqlite::Error>() {
                    eprintln!("语音分片 SQL 或字段格式不兼容：{}", db.rel_path);
                } else {
                    eprintln!("语音分片读取或校验失败：{}", db.rel_path);
                }
                rows.truncate(start);
                skipped.push(db.rel_path.clone());
                continue;
            }
            readable = true;
            rows.sort_by_key(|v| std::cmp::Reverse((v.time, v.local, v.server)));
            // 查询已限定同一会话，零服务器 ID 不能用来判重。
            let mut seen = HashSet::new();
            rows.retain(|v| v.server == 0 || seen.insert(v.server));
            rows.truncate(limit);
        }
        ensure!(
            readable || !skipped.is_empty(),
            "未找到语音库 message/media_N.db"
        );
        if !readable {
            if missing_keys == skipped.len() {
                bail!("全部语音分片缺少匹配的数据库密钥：{}", skipped.join(", "));
            }
            bail!(
                "语音分片读取、校验或 SQL 格式错误 {} 个：{}",
                skipped.len() - missing_keys,
                skipped.join(", ")
            );
        }
        if single {
            ensure!(
                !rows.is_empty() || skipped.is_empty(),
                "未找到指定语音，已跳过不可读分片：{}",
                skipped.join(", ")
            );
            ensure!(!rows.is_empty(), "未找到指定语音");
            ensure!(rows.len() == 1, "匹配多条语音，请限定时间或服务器 ID");
        }
        Ok((rows, skipped))
    }
}

// 在替换占位符之前拆分参数，文件名中的空格和元字符始终属于同一个参数。
fn split(cmd: &str) -> Result<Vec<String>> {
    let mut args = vec![];
    let mut part = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"') {
            quote = Some(c);
            started = true;
        } else if quote.is_none() && c.is_whitespace() {
            if started {
                args.push(std::mem::take(&mut part));
                started = false;
            }
        } else {
            started = true;
            if c == '\\'
                && quote != Some('\'')
                && chars.peek().is_some_and(|v| {
                    (quote.is_none() && (v.is_whitespace() || *v == '\'')) || *v == '"'
                })
            {
                part.push(chars.next().unwrap());
            } else {
                part.push(c);
            }
        }
    }
    ensure!(quote.is_none(), "本地命令引号未闭合");
    if started {
        args.push(part);
    }
    ensure!(!args.is_empty() && !args[0].is_empty(), "本地命令为空");
    Ok(args)
}

fn custom(cmd: &str, input: &Path, output: &Path, asr: Option<&Asr>) -> Result<Process> {
    let args = split(cmd)?;
    let exe = Path::new(&args[0]);
    let mut process = Process::new(if exe.components().count() > 1 {
        exe.canonicalize().context("未找到本地命令")?
    } else {
        exe.to_owned()
    });
    let model = asr
        .and_then(|a| a.model.as_ref())
        .map(std::path::absolute)
        .transpose()?
        .unwrap_or_default();
    let values = [
        ("{input}", input.to_string_lossy()),
        ("{output}", output.to_string_lossy()),
        ("{model}", model.to_string_lossy()),
        ("{language}", asr.map_or("", |a| a.language.as_str()).into()),
    ];
    for arg in &args[1..] {
        let mut result = String::new();
        let mut rest = arg.as_str();
        while let Some((i, (placeholder, value))) = values
            .iter()
            .filter_map(|p| rest.find(p.0).map(|i| (i, p)))
            .min_by_key(|p| p.0)
        {
            result.push_str(&rest[..i]);
            result.push_str(value);
            rest = &rest[i + placeholder.len()..];
        }
        result.push_str(rest);
        process.arg(result);
    }
    if !cmd.contains("{input}") {
        process.arg(input);
    }
    if asr.is_none() && !cmd.contains("{output}") {
        process.arg(output);
    }
    Ok(process)
}

pub(super) fn run_decoder_cmd(
    cmd: &str,
    input: &Path,
    output: &Path,
    dir: &Path,
    label: &str,
) -> Result<()> {
    execute(&mut custom(cmd, input, output, None)?, dir, label)?;
    Ok(())
}

pub(super) fn installed(name: &str) -> bool {
    env::var_os("PATH").is_some_and(|p| {
        env::split_paths(&p).any(|d| {
            d.join(format!("{name}{}", env::consts::EXE_SUFFIX))
                .is_file()
        })
    })
}
const AUDIO_LIMIT: u64 = 64 * 1024 * 1024;
const TEXT_LIMIT: u64 = 4 * 1024 * 1024;

pub(super) fn bounded(file: fs::File, limit: u64, label: &str) -> Result<Vec<u8>> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= limit,
        "{label} 不是普通文件或超过 {limit} 字节"
    );
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= limit, "{label} 超过 {limit} 字节");
    Ok(data)
}

fn model_fingerprint(path: &Path, backend: &str) -> Result<String> {
    let path = path.canonicalize().context("未找到本地 ASR 模型")?;
    let mut files = vec![path.clone()];
    if backend == "sherpa-onnx-offline" {
        let model = if path.is_dir() {
            path.join("model.onnx")
        } else {
            path
        };
        files = vec![model.with_file_name("tokens.txt"), model];
    }
    let mut hash = Sha256::new();
    let mut visited = HashSet::new();
    while let Some(file) = files.pop() {
        let meta = file.metadata()?;
        hash.update(serde_json::to_vec(&(
            &file,
            meta.len(),
            meta.modified()?.duration_since(UNIX_EPOCH)?.as_nanos(),
        ))?);
        if meta.is_dir() && visited.insert(file.canonicalize()?) {
            let mut entries = fs::read_dir(file)?
                .map(|e| e.map(|e| e.path()))
                .collect::<std::io::Result<Vec<_>>>()?;
            entries.sort();
            files.extend(entries);
        }
    }
    Ok(hex::encode(hash.finalize()))
}

pub(super) fn execute(p: &mut Process, dir: &Path, label: &str) -> Result<Vec<u8>> {
    let timeout = env::var("WXKIT_VOICE_CMD_TIMEOUT_SECS")
        .ok()
        .map(|s| s.parse::<u64>())
        .transpose()
        .context("WXKIT_VOICE_CMD_TIMEOUT_SECS 应为非负整数")?
        .unwrap_or(120);
    // 用临时文件承接 stdout，避免管道写满或后代进程持有管道导致等待无法结束。
    let mut stdout = tempfile::tempfile_in(dir)?;
    let mut stderr = tempfile::tempfile_in(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        p.process_group(0);
    }
    let mut child = p
        .current_dir(dir)
        .envs([("TMPDIR", dir), ("TEMP", dir), ("TMP", dir)])
        .env_remove("WXKIT_IMAGE_AES_KEY")
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()
        .with_context(|| format!("无法启动{label}，请检查本机命令路径"))?;
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        let oversized = stdout.metadata().is_ok_and(|m| m.len() > TEXT_LIMIT);
        if oversized || start.elapsed() >= Duration::from_secs(timeout) {
            #[cfg(unix)]
            {
                unsafe extern "C" {
                    fn kill(pid: i32, sig: i32) -> i32;
                }
                // SAFETY: 子进程独占新进程组且尚未回收，负 PID 只指向该组。
                unsafe {
                    kill(-(child.id() as i32), 9);
                }
            }
            let _ = child.kill();
            child.wait()?;
            ensure!(!oversized, "{label} stdout 超过 4 MiB");
            bail!("{label}执行超时（{timeout} 秒），已终止");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if !status.success() {
        stderr.rewind()?;
        let mut buf = Vec::new();
        stderr.take(2048).read_to_end(&mut buf)?;
        let summary = String::from_utf8_lossy(&buf)
            .split_whitespace()
            .filter(|w| {
                !w.contains(['/', '\\', '='])
                    && !w.contains("wxid_")
                    && w.len() < 32
                    && !w.chars().any(char::is_control)
            })
            .take(24)
            .collect::<Vec<_>>()
            .join(" ");
        bail!("{label}失败（{status}），请检查格式和命令参数。stderr: {summary}")
    }
    stdout.rewind()?;
    bounded(stdout, TEXT_LIMIT, "stdout")
}

fn wav_header(pcm: &[u8]) -> Result<Vec<u8>> {
    let n = u32::try_from(pcm.len())?;
    ensure!(
        n > 0 && n % 2 == 0 && n <= u32::MAX - 36,
        "解码器返回的 PCM 长度无效"
    );
    let mut wav = b"RIFF".to_vec();
    wav.extend((36 + n).to_le_bytes());
    wav.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data");
    wav.extend(n.to_le_bytes());
    wav.extend(pcm);
    Ok(wav)
}

fn decode(input: &Path, dir: &Path, cmd: Option<&str>) -> Result<PathBuf> {
    if input.extension().is_some_and(|e| e == "wav") {
        return Ok(input.to_owned());
    }
    let wav = dir.join("audio.wav");
    if let Some(cmd) = cmd {
        execute(&mut custom(cmd, input, &wav, None)?, dir, "语音解码器")?;
    } else if input.extension().is_some_and(|e| e == "silk") {
        ensure!(installed("silk_v3_decoder"), "微信语音为 SILK v3，标准 ffmpeg 默认不支持。请安装 silk_v3_decoder，或通过 --decoder-cmd '程序 {{input}} {{output}}' 指定输出 WAV 的解码命令");
        let pcm = dir.join("audio.pcm");
        execute(
            Process::new("silk_v3_decoder")
                .arg(input)
                .arg(&pcm)
                .args(["-Fs_API", "16000"]),
            dir,
            "SILK 解码器",
        )?;
        fs::write(
            &wav,
            wav_header(&bounded(fs::File::open(pcm)?, AUDIO_LIMIT - 44, "PCM")?)?,
        )?;
    } else if installed("ffmpeg") {
        execute(
            Process::new("ffmpeg")
                .args(["-nostdin", "-v", "error", "-i"])
                .arg(input)
                .args(["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"])
                .arg(&wav),
            dir,
            "ffmpeg 解码器",
        )
        .context("请安装支持该格式的解码器或指定 --decoder-cmd")?;
    } else {
        bail!("未找到语音解码器，请安装 silk_v3_decoder 或 ffmpeg，或指定 --decoder-cmd '程序 {{input}} {{output}}'")
    }
    ensure!(
        format(&bounded(
            fs::File::open(&wav).context("解码器未生成 WAV")?,
            AUDIO_LIMIT,
            "WAV"
        )?) == "wav",
        "解码器输出不是 WAV"
    );
    Ok(wav)
}

impl Asr {
    fn backend(&self) -> Result<&str> {
        if self.asr_cmd.is_some() {
            return Ok("custom");
        }
        ensure!(self.backend != "custom", "自定义 ASR 需要 --asr-cmd");
        for (kind, name) in [
            ("whisper-cli", "whisper-cli"),
            ("whisper-cli", "whisper"),
            ("sherpa-onnx", "sherpa-onnx-offline"),
        ] {
            if (self.backend == "auto" || self.backend == kind) && installed(name) {
                return Ok(name);
            }
        }
        bail!("未找到本地 ASR，请安装 whisper-cli 或 sherpa-onnx-offline 并指定 --model，或使用 --asr-cmd")
    }

    fn recognize(&self, backend: &str, wav: &Path, dir: &Path) -> Result<String> {
        let out = dir.join("audio.txt");
        let mut p = if let Some(cmd) = &self.asr_cmd {
            custom(cmd, wav, &out, Some(self))?
        } else {
            let model = self
                .model
                .as_ref()
                .context("本地 ASR 需要 --model 模型路径")?
                .canonicalize()
                .context("未找到本地 ASR 模型")?;
            let mut p = Process::new(backend);
            match backend {
                "whisper" => {
                    p.arg(wav)
                        .arg("--model")
                        .arg(model)
                        .args([
                            "--language",
                            &self.language,
                            "--output_format",
                            "txt",
                            "--output_dir",
                        ])
                        .arg(dir);
                }
                "whisper-cli" => {
                    p.arg("-m")
                        .arg(model)
                        .args(["-l", &self.language, "-nt", "-otxt", "-of"])
                        .arg(dir.join("audio"))
                        .arg("-f")
                        .arg(wav);
                }
                _ => {
                    let file = if model.is_dir() {
                        model.join("model.onnx")
                    } else {
                        model
                    };
                    let tokens = file.with_file_name("tokens.txt");
                    p.arg(format!("--tokens={}", tokens.display()))
                        .arg(format!("--paraformer={}", file.display()))
                        .arg(wav);
                }
            }
            p
        };
        let stdout = execute(&mut p, dir, "本地 ASR")?;
        let text = if out.try_exists()? {
            String::from_utf8(bounded(fs::File::open(out)?, TEXT_LIMIT, "转写文本")?)?
        } else {
            String::from_utf8(stdout)?
        };
        let text = text.trim();
        ensure!(!text.is_empty(), "本地 ASR 未返回文字");
        Ok(text.to_owned())
    }
}

fn save(root: &Path, dir: &Path, name: &str, source: &Path, overwrite: bool) -> Result<PathBuf> {
    let dir = outside_source(root, dir)?;
    let path = dir.join(name);
    ensure!(outside_source(root, &path)? == path, "语音输出路径无效");
    fs::create_dir_all(&dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
    let file = fs::File::open(source)?;
    ensure!(
        std::io::copy(&mut file.take(AUDIO_LIMIT + 1), &mut tmp)? <= AUDIO_LIMIT,
        "语音超过 64 MiB"
    );
    if overwrite {
        tmp.persist(&path)?;
    } else {
        tmp.persist_noclobber(&path)
            .context("语音文件已存在或不可写，请检查目标或指定 --overwrite")?;
    }
    Ok(path)
}

impl Command {
    pub fn batch(&self) -> bool {
        let f = self.selection().0;
        f.server_id.is_none() && f.local_id.is_none()
    }
    fn selection(&self) -> (&Filter, usize) {
        match self {
            Self::Status => unreachable!(),
            Self::Export { filter, limit, .. } | Self::Transcribe { filter, limit, .. } => {
                (filter, *limit)
            }
        }
    }
    pub fn chat(&self) -> &str {
        &self.selection().0.chat
    }
    pub fn run(
        &self,
        dbs: &Databases<'_>,
        data: &Path,
        chat: &str,
    ) -> Result<(Vec<Value>, Vec<String>)> {
        let (filter, limit) = self.selection();
        match self {
            Self::Status => unreachable!(),
            Self::Export { out, .. } => {
                outside_source(dbs.root, out)?;
            }
            Self::Transcribe { asr, .. } => {
                if let Some(out) = &asr.keep_wav {
                    outside_source(dbs.root, out)?;
                }
            }
        }
        let (voices, skipped) = filter.fetch(dbs, chat, limit)?;
        if voices.is_empty() {
            return Ok((vec![], skipped));
        }
        let work = private_subdir(dbs.root, data, Path::new("voice-work"))?;
        let mut results = vec![];
        let model = match self {
            Self::Transcribe { asr, .. } if !asr.no_cache => asr
                .model
                .as_ref()
                .map(|p| model_fingerprint(p, asr.backend()?))
                .transpose()?,
            _ => None,
        };
        let (since, until) = message::time_range_in_offset(
            filter.since.as_deref(),
            filter.until.as_deref(),
            filter.tz.as_deref(),
        )?;
        let tz = message::timezone(filter.tz.as_deref())?;
        for v in voices {
            let kind = format(&v.bytes);
            let (ext, bytes) = match kind {
                "silk_wechat" => ("silk", &v.bytes[1..]),
                "unknown" => ("bin", &v.bytes[..]),
                _ => (kind, &v.bytes[..]),
            };
            let stem = format!("{}-{}-{}", v.time, v.local, v.server);
            let result = (|| -> Result<Value> {
                let temp = tempfile::tempdir_in(&work)?;
                let dir = temp.path();
                let input = dir.join(format!("audio.{ext}"));
                let mut row = json!({"tz":tz,"since":since,"until":until,"server_id":v.server,"local_id":v.local,"create_time":v.time,"chat_username":chat,"format":kind,"bytes":bytes.len()});
                let prepare = || -> Result<PathBuf> {
                    fs::write(&input, bytes)?;
                    decode(&input, dir, filter.decoder_cmd.as_deref())
                };
                match self {
                    Self::Status => unreachable!(),
                    Self::Export {
                        out,
                        decode_wav,
                        overwrite,
                        ..
                    } => {
                        let (source, ext) = if *decode_wav {
                            (prepare()?, "wav")
                        } else {
                            fs::write(&input, bytes)?;
                            (input, ext)
                        };
                        row["path"] = json!(save(
                            dbs.root,
                            out,
                            &format!("{stem}.{ext}"),
                            &source,
                            *overwrite
                        )?);
                    }
                    Self::Transcribe { asr, .. } => {
                        let backend = asr.backend()?;

                        let key = hex::encode(Sha256::digest(serde_json::to_vec(&(
                            hex::encode(Sha256::digest(&v.bytes)),
                            backend,
                            &asr.asr_cmd,
                            &filter.decoder_cmd,
                            &model,
                            &asr.language,
                        ))?));
                        let open =
                            || State::open(dbs.root, data, Path::new("voice-asr-cache"), dbs.wxid);
                        type Cache = BTreeMap<String, String>;
                        let cached = if asr.no_cache {
                            None
                        } else {
                            open()?.read::<Cache>()?.and_then(|mut c| c.remove(&key))
                        };
                        row["backend"] = json!(backend);
                        row["cached"] = json!(cached.is_some());
                        if cached.is_none() || asr.keep_wav.is_some() {
                            let wav = prepare()?;
                            if let Some(out) = &asr.keep_wav {
                                row["path"] =
                                    json!(save(dbs.root, out, &format!("{stem}.wav"), &wav, true)?);
                            }
                            if cached.is_none() {
                                let text = asr.recognize(backend, &wav, dir)?;
                                if !asr.no_cache {
                                    let state = open()?;
                                    let mut cache = state.read::<Cache>()?.unwrap_or_default();
                                    cache.insert(key, text.clone());
                                    state.save(&cache)?;
                                }
                                row["text"] = json!(text);
                            }
                        }
                        if let Some(text) = cached {
                            row["text"] = json!(text);
                        }
                    }
                }
                row["status"] = json!("succeeded");
                Ok(row)
            })();
            match result{
                Ok(row)=>results.push(row),
                Err(e) if self.batch()=>results.push(json!({"server_id":v.server,"local_id":v.local,"create_time":v.time,"format":kind,"status":if e.downcast_ref::<tempfile::PersistError>().is_some_and(|e|e.error.kind()==std::io::ErrorKind::AlreadyExists){"skipped"}else{"failed"},"error":e.to_string()})),
                Err(e)=>return Err(e)
            }
        }
        Ok((results, skipped))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_limits_and_model_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let model = dir.path().join("model.onnx");
        let tokens = dir.path().join("tokens.txt");
        fs::write(&tokens, b"token")?;
        fs::write(&model, b"model")?;
        let before = model_fingerprint(dir.path(), "custom")?;
        let sherpa = model_fingerprint(&model, "sherpa-onnx-offline")?;
        fs::write(&tokens, b"changed")?;
        assert_ne!(
            sherpa,
            model_fingerprint(dir.path(), "sherpa-onnx-offline")?
        );
        assert_ne!(before, model_fingerprint(dir.path(), "custom")?);
        for limit in [TEXT_LIMIT, AUDIO_LIMIT] {
            fs::File::create(&model)?.set_len(limit + 1)?;
            assert!(bounded(fs::File::open(&model)?, limit, "test").is_err());
        }
        Ok(())
    }

    #[test]
    fn containers() -> Result<()> {
        for (b, expected) in [
            (b"\x02#!SILK_V3".as_slice(), "silk_wechat"),
            (b"#!SILK_V3", "silk"),
            (b"#!AMR", "amr"),
            (b"ID3", "mp3"),
            (b"\xff\xfb", "mp3"),
            (b"OggS", "ogg"),
            (b"", "unknown"),
        ] {
            assert_eq!(format(b), expected);
        }
        let wav = wav_header(&[0; 8])?;
        assert_eq!(format(&wav), "wav");
        assert_eq!(wav.len(), 52);
        assert_eq!(&wav[24..28], &16000u32.to_le_bytes());
        Ok(())
    }
    #[test]
    fn argv_is_literal() -> Result<()> {
        assert_eq!(
            split(r#""path with space" 'a; echo' b\ c"#)?,
            ["path with space", "a; echo", "b c"]
        );
        assert_eq!(
            split(r#""C:\Program Files\voice.exe" "\\server\音频\a.wav" C:\work\b "say \"ok\"""#)?,
            [
                r"C:\Program Files\voice.exe",
                r"\\server\音频\a.wav",
                r"C:\work\b",
                r#"say "ok""#
            ]
        );
        assert!(split("cmd '").is_err());
        Ok(())
    }
}
