use anyhow::{bail, Context, Result};
use clap::ValueEnum;
use std::{fs, path::Path, process::Command as Process};

const MAX_OUTPUT: u64 = 256 * 1024 * 1024;
const START_CODE_4: &[u8] = &[0x00, 0x00, 0x00, 0x01];
const START_CODE_3: &[u8] = &[0x00, 0x00, 0x01];
const ALPHAMERGE_FILTER: &str =
    "[0:v][1:v]alphamerge,split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Mode {
    #[default]
    Auto,
    Raw,
    Jpg,
    Png,
}

#[derive(Debug, Clone, Default)]
pub struct TranscodeOptions<'a> {
    pub mode: Mode,
    pub decoder_cmd: Option<&'a str>,
    pub prefer_png: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Partition {
    pub offset: usize,
    pub size: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Partitions {
    pub partitions: Vec<Partition>,
    pub max_index: usize,
    pub max_ratio: f64,
}

impl Partitions {
    pub fn is_animated(&self) -> bool {
        self.partitions.len() > 1 && self.max_ratio < 0.6
    }

    fn max(&self) -> Partition {
        self.partitions[self.max_index]
    }
}

pub fn parse_partitions(data: &[u8]) -> Result<Partitions> {
    if data.len() < 15 || !data.starts_with(b"wxgf") {
        bail!("WXGF 头部无效或截断");
    }
    let header_len = usize::from(data[4]);
    if !(5..data.len()).contains(&header_len) {
        bail!("WXGF 头部长度无效");
    }

    for pattern in [START_CODE_4, START_CODE_3] {
        let mut partitions = Vec::new();
        let mut max_index = 0;
        let mut max_ratio = 0.0;
        let mut cursor = header_len;

        while cursor < data.len() {
            let Some(rel) = data[cursor..]
                .windows(pattern.len())
                .position(|window| window == pattern)
            else {
                break;
            };
            let abs_idx = cursor + rel;
            let Some(len_bytes) = abs_idx
                .checked_sub(4)
                .and_then(|start| data.get(start..abs_idx))
            else {
                cursor = abs_idx + 1;
                continue;
            };
            let length = u32::from_be_bytes(len_bytes.try_into().unwrap()) as usize;
            let valid_nal = data
                .get(abs_idx + pattern.len())
                .is_some_and(|nal_head| nal_head & 0x80 == 0);
            let Some(end) = abs_idx.checked_add(length) else {
                cursor = abs_idx + 1;
                continue;
            };
            if length > pattern.len() && end <= data.len() && valid_nal {
                let ratio = length as f64 / data.len() as f64;
                if ratio > max_ratio {
                    max_ratio = ratio;
                    max_index = partitions.len();
                }
                partitions.push(Partition {
                    offset: abs_idx,
                    size: length,
                });
                cursor = end;
            } else {
                cursor = abs_idx + 1;
            }
        }

        if !partitions.is_empty() {
            return Ok(Partitions {
                partitions,
                max_index,
                max_ratio,
            });
        }
    }

    bail!("未找到有效的 WXGF HEVC 分片")
}

fn concat_partitions(data: &[u8], partitions: &[Partition], step: usize, start: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for p in partitions.iter().skip(start).step_by(step) {
        out.extend_from_slice(&data[p.offset..p.offset + p.size]);
    }
    out
}

fn read_validated(path: &Path, ext: &'static str) -> Result<(&'static str, Vec<u8>)> {
    let bytes = super::voice::bounded(
        fs::File::open(path).context("解码器未生成图片")?,
        MAX_OUTPUT,
        "WXGF 解码输出",
    )?;
    super::image_dat::validate(ext, &bytes)?;
    Ok((ext, bytes))
}

fn run_ffmpeg_single(input: &Path, output: &Path, out_ext: &str, dir: &Path) -> Result<()> {
    let mut cmd = Process::new("ffmpeg");
    cmd.args(["-nostdin", "-v", "error", "-y", "-f", "hevc", "-i"])
        .arg(input);
    match out_ext {
        "jpg" => {
            cmd.args(["-frames:v", "1", "-q:v", "2"]);
        }
        "png" => {
            cmd.args(["-frames:v", "1"]);
        }
        "gif" => {
            cmd.args(["-f", "gif"]);
        }
        _ => bail!("不支持的 WXGF 输出格式：{out_ext}"),
    }
    cmd.arg(output);
    super::voice::execute(&mut cmd, dir, "ffmpeg WXGF 解码器")?;
    Ok(())
}

pub fn transcode(
    data: &[u8],
    opts: &TranscodeOptions<'_>,
) -> Result<Option<(&'static str, Vec<u8>)>> {
    if opts.mode == Mode::Raw {
        return Ok(None);
    }
    let parts = parse_partitions(data)?;
    let animated = parts.is_animated();
    let out_ext = match opts.mode {
        Mode::Raw => unreachable!(),
        Mode::Jpg => "jpg",
        Mode::Png => "png",
        Mode::Auto if animated => "gif",
        Mode::Auto if opts.prefer_png => "png",
        Mode::Auto => "jpg",
    };

    if let Some(cmd) = opts.decoder_cmd {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("input.h265");
        let output = dir.path().join(format!("output.{out_ext}"));
        let stream = if animated {
            if parts.partitions.len() >= 2 && parts.partitions.len() % 2 == 0 {
                concat_partitions(data, &parts.partitions, 2, 1)
            } else {
                concat_partitions(data, &parts.partitions, 1, 0)
            }
        } else {
            let max = parts.max();
            data[max.offset..max.offset + max.size].to_vec()
        };
        fs::write(&input, stream)?;
        super::voice::run_decoder_cmd(cmd, &input, &output, dir.path(), "WXGF 图片解码器")?;
        return Ok(Some(read_validated(&output, out_ext)?));
    }

    if !super::voice::installed("ffmpeg") {
        if opts.mode == Mode::Auto {
            return Ok(None);
        }
        bail!("WXGF 图片转码需要安装 ffmpeg，或通过 --decoder-cmd '程序 {{input}} {{output}}' 指定解码命令");
    }

    let dir = tempfile::tempdir()?;
    let output = dir.path().join(format!("output.{out_ext}"));
    if out_ext == "gif" {
        let anime_path = dir.path().join("anime.h265");
        if parts.partitions.len() >= 2 && parts.partitions.len() % 2 == 0 {
            let mask_path = dir.path().join("mask.h265");
            fs::write(
                &anime_path,
                concat_partitions(data, &parts.partitions, 2, 1),
            )?;
            fs::write(&mask_path, concat_partitions(data, &parts.partitions, 2, 0))?;
            let mut cmd = Process::new("ffmpeg");
            cmd.args(["-nostdin", "-v", "error", "-y", "-f", "hevc", "-i"])
                .arg(&anime_path)
                .args(["-f", "hevc", "-i"])
                .arg(&mask_path)
                .args(["-filter_complex", ALPHAMERGE_FILTER, "-f", "gif"])
                .arg(&output);
            if super::voice::execute(&mut cmd, dir.path(), "ffmpeg WXGF 动图解码器").is_err() {
                run_ffmpeg_single(&anime_path, &output, "gif", dir.path())?;
            }
        } else {
            fs::write(
                &anime_path,
                concat_partitions(data, &parts.partitions, 1, 0),
            )?;
            run_ffmpeg_single(&anime_path, &output, "gif", dir.path())?;
        }
    } else {
        let frame_path = dir.path().join("frame.h265");
        let max = parts.max();
        fs::write(&frame_path, &data[max.offset..max.offset + max.size])?;
        run_ffmpeg_single(&frame_path, &output, out_ext, dir.path())?;
    }

    Ok(Some(read_validated(&output, out_ext)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_wxgf(header_len: u8, chunks: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut out = b"wxgf".to_vec();
        out.push(header_len);
        out.resize(usize::from(header_len), 0);
        if out.len() < 9 {
            out.resize(9, 0);
        }
        for (sc, body) in chunks {
            let mut nalu = sc.to_vec();
            nalu.extend_from_slice(body);
            out.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
            out.extend_from_slice(&nalu);
        }
        out
    }

    fn mock_decoder(dir: &Path, expected_input: &[u8], out_bytes: &[u8]) -> Result<String> {
        let expect_path = dir.join("expected.bin");
        let payload_path = dir.join("payload.bin");
        fs::write(&expect_path, expected_input)?;
        fs::write(&payload_path, out_bytes)?;
        #[cfg(windows)]
        {
            let script = dir.join("mock.ps1");
            fs::write(
                &script,
                format!(
                    "$in=$args[0]; $out=$args[1]; \
                     $a=[IO.File]::ReadAllBytes($in); \
                     $b=[IO.File]::ReadAllBytes('{}'); \
                     if ($a.Length -ne $b.Length) {{ exit 2 }}; \
                     for ($i=0; $i -lt $a.Length; $i++) {{ if ($a[$i] -ne $b[$i]) {{ exit 3 }} }}; \
                     Copy-Item -LiteralPath '{}' -Destination $out -Force",
                    expect_path.display().to_string().replace('\'', "''"),
                    payload_path.display().to_string().replace('\'', "''"),
                ),
            )?;
            Ok(format!(
                r#"powershell -NoProfile -ExecutionPolicy Bypass -File "{}" "{{input}}" "{{output}}""#,
                script.display()
            ))
        }
        #[cfg(not(windows))]
        {
            let script = dir.join("mock.sh");
            fs::write(
                &script,
                format!(
                    "#!/bin/sh\ncmp -s \"$1\" '{}' || exit 2\ncp '{}' \"$2\"\n",
                    expect_path.display().to_string().replace('\'', "'\\''"),
                    payload_path.display().to_string().replace('\'', "'\\''"),
                ),
            )?;
            Ok(format!(
                r#"sh "{}" "{{input}}" "{{output}}""#,
                script.display()
            ))
        }
    }

    #[test]
    fn parses_static_start_codes_and_animated_pairs() -> Result<()> {
        let nalu4 = b"\x40\x01\x0c\x01\xff\xff\x01\x60\x00\x00";
        let data4 = build_wxgf(15, &[(START_CODE_4, nalu4)]);
        let p4 = parse_partitions(&data4)?;
        assert_eq!(p4.partitions.len(), 1);
        assert!(!p4.is_animated());
        assert_eq!(
            &data4[p4.max().offset..p4.max().offset + p4.max().size],
            [START_CODE_4, nalu4].concat()
        );

        let data3 = build_wxgf(15, &[(START_CODE_3, nalu4)]);
        let p3 = parse_partitions(&data3)?;
        assert_eq!(p3.partitions.len(), 1);
        assert!(!p3.is_animated());
        assert_eq!(
            &data3[p3.max().offset..p3.max().offset + p3.max().size],
            [START_CODE_3, nalu4].concat()
        );

        let frame = b"\x40\x01\x01\x02\x03\x04\x05\x06";
        let anim = build_wxgf(
            15,
            &[
                (START_CODE_4, frame),
                (START_CODE_4, frame),
                (START_CODE_4, frame),
                (START_CODE_4, frame),
            ],
        );
        let pa = parse_partitions(&anim)?;
        assert_eq!(pa.partitions.len(), 4);
        assert!(pa.is_animated());
        Ok(())
    }

    #[test]
    fn rejects_invalid_wxgf_containers() {
        assert!(parse_partitions(b"notwxgf0123456789").is_err());
        assert!(parse_partitions(b"wxgf\x0f123").is_err());
        assert!(parse_partitions(&build_wxgf(4, &[(START_CODE_4, b"\x40\x01")])).is_err());

        let mut bad_hlen = build_wxgf(15, &[(START_CODE_4, b"\x40\x01\x02\x03")]);
        bad_hlen[4] = bad_hlen.len() as u8;
        assert!(parse_partitions(&bad_hlen).is_err());

        let mut bad_len = build_wxgf(15, &[(START_CODE_4, b"\x40\x01\x02\x03")]);
        bad_len[15..19].copy_from_slice(&999u32.to_be_bytes());
        assert!(parse_partitions(&bad_len).is_err());

        let bad_nal = build_wxgf(15, &[(START_CODE_4, b"\x80\x01\x02\x03")]);
        assert!(parse_partitions(&bad_nal).is_err());
    }

    #[test]
    fn transcode_supports_raw_and_custom_decoder_cmd() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let body = b"\x40\x01\x0c\x01\xff\xff\x01\x60";
        let wxgf = build_wxgf(15, &[(START_CODE_4, body)]);
        let expected_hevc = [START_CODE_4, body].concat();

        let jpg_fixture = b"\xff\xd8\xff\xe0\x00\x10JFIF\xff\xd9";
        let jpg_cmd = mock_decoder(dir.path(), &expected_hevc, jpg_fixture)?;
        assert!(transcode(
            &wxgf,
            &TranscodeOptions {
                mode: Mode::Raw,
                decoder_cmd: Some(&jpg_cmd),
                prefer_png: false,
            },
        )?
        .is_none());

        let (ext, bytes) = transcode(
            &wxgf,
            &TranscodeOptions {
                mode: Mode::Auto,
                decoder_cmd: Some(&jpg_cmd),
                prefer_png: false,
            },
        )?
        .context("expected transcoded jpg")?;
        assert_eq!(ext, "jpg");
        assert_eq!(bytes, jpg_fixture);

        let png_fixture = b"\x89PNG\r\n\x1a\n1234IEND\xaeB\x60\x82";
        let png_cmd = mock_decoder(dir.path(), &expected_hevc, png_fixture)?;
        let (ext, bytes) = transcode(
            &wxgf,
            &TranscodeOptions {
                mode: Mode::Auto,
                decoder_cmd: Some(&png_cmd),
                prefer_png: true,
            },
        )?
        .context("expected transcoded png")?;
        assert_eq!(ext, "png");
        assert_eq!(bytes, png_fixture);

        // 显式 jpg/png 在未安装 ffmpeg 且无 --decoder-cmd 时应报明确错误；auto 回退保留原样。
        if !super::super::voice::installed("ffmpeg") {
            assert!(transcode(&wxgf, &TranscodeOptions::default())?.is_none());
            let err = transcode(
                &wxgf,
                &TranscodeOptions {
                    mode: Mode::Jpg,
                    decoder_cmd: None,
                    prefer_png: false,
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("ffmpeg"));
        }
        Ok(())
    }
}
