use super::fixture::ResourceEntry;
use super::{args, fixture::Fixture, json, run};
use anyhow::Result;
use serde_json::Value;
use std::{fs, process::Output};

/// 所有 clean 执行类调用统一注入假微信程序路径：本机可能正运行微信，
/// 进程守卫按 --wechat-bin 定位，假路径不存在对应进程即视为未运行。
fn run_clean(fx: &Fixture, strings: &[&str]) -> Result<Output> {
    let bin = fx.bin.to_string_lossy().to_string();
    let mut all = vec!["--wechat-bin", bin.as_str()];
    all.extend_from_slice(strings);
    run(&fx.root, &fx.user, &args(&all))
}

const OLD_DAYS: i64 = 30;

fn setup() -> Result<Fixture> {
    let fx = Fixture::new()?;
    fx.contact_db()?;
    let user_md5 = fx.md5hex(super::fixture::USER);
    // 老缩略图 ×2 + 老高清副本 + 老缓存 + 老临时
    let thumb1 = fx.file(&format!("msg/attach/{user_md5}/2024-01/Img/a_t.dat"), 10)?;
    let thumb2 = fx.file(&format!("msg/attach/{user_md5}/2024-02/Img/b_t.dat"), 20)?;
    let hd = fx.file(&format!("msg/attach/{user_md5}/2024-01/Img/a_h.dat"), 200)?;
    let cache = fx.file("cache/2025-12/c1", 64)?;
    let temp = fx.file("temp/t1", 32)?;
    for path in [&thumb1, &thumb2, &hd, &cache, &temp] {
        fx.age(path, OLD_DAYS)?;
    }
    // 新缩略图：24 小时内，默认保护
    fx.file(&format!("msg/attach/{user_md5}/2026-12/Img/new_t.dat"), 15)?;
    // 老原件（需窗口条件）与聊天文件（永不可清）
    let orig = fx.file(&format!("msg/attach/{user_md5}/2024-01/Img/a.dat"), 100)?;
    let pdf = fx.file("msg/file/2024-02/report.pdf", 400)?;
    fx.age(&orig, OLD_DAYS)?;
    fx.age(&pdf, OLD_DAYS)?;
    // 结构性内容：绝不进候选
    fx.file("db_storage/message/cache-like.db", 4096)?;
    Ok(fx)
}

fn batch_id(value: &Value) -> String {
    value["batch"].as_str().expect("batch id").to_string()
}

#[test]
fn plan_lists_suggested_and_respects_guards() -> Result<()> {
    let fx = setup()?;
    let output = run_clean(&fx, &["clean", "plan"])?;
    let value = json(output);
    assert_eq!(value["mode"], "plan");
    // 建议集：thumb(10+20) + img_hd(200) + cache(64) + temp(32) = 326；新缩略图被 24h 保护
    assert_eq!(value["total_files"], 5);
    assert_eq!(value["total_bytes"], 326);
    assert_eq!(value["reclaimable_bytes"], 326);
    let skipped: Vec<&str> = value["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["reason"].as_str().unwrap())
        .collect();
    assert!(skipped.contains(&"recent-24h"));
    // 结构性内容永不在候选
    let rels: Vec<String> = value["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["rel"].as_str().unwrap().to_string())
        .collect();
    assert!(!rels.iter().any(|rel| rel.contains("db_storage")));
    // 窗口类组必须给 --chat 或 --before
    let output = run_clean(&fx, &["clean", "plan", "--kind", "img-orig"])?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--chat 或 --before"));
    // 给了 --before 就可以
    let output = run_clean(
        &fx,
        &[
            "clean",
            "plan",
            "--kind",
            "img-orig",
            "--before",
            "2099-01-01",
        ],
    )?;
    let value = json(output);
    assert_eq!(value["total_files"], 1);
    // 聊天文件永不可清
    let output = run_clean(&fx, &["clean", "plan", "--kind", "file"])?;
    assert!(!output.status.success());
    Ok(())
}

#[test]
fn run_moves_to_quarantine_and_restore_roundtrip() -> Result<()> {
    let fx = setup()?;
    let user_md5 = fx.md5hex(super::fixture::USER);
    let thumb1_rel = format!("msg/attach/{user_md5}/2024-01/Img/a_t.dat");
    let thumb2_rel = format!("msg/attach/{user_md5}/2024-02/Img/b_t.dat");
    // dry-run 默认：文件不动
    let output = run_clean(&fx, &["clean", "run", "--kind", "thumb"])?;
    let value = json(output);
    assert_eq!(value["mode"], "dry-run");
    assert!(fx.account().join(&thumb1_rel).exists());
    // 无 --yes 的无交互执行被拒绝
    let output = run_clean(&fx, &["clean", "run", "--kind", "thumb", "--execute"])?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--yes"));
    // 执行
    let output = run_clean(
        &fx,
        &["clean", "run", "--kind", "thumb", "--execute", "--yes"],
    )?;
    let report = json(output);
    assert_eq!(report["status"], "done");
    assert_eq!(report["moved"], 2);
    assert_eq!(report["moved_bytes"], 30);
    assert!(!fx.account().join(&thumb1_rel).exists());
    assert!(!fx.account().join(&thumb2_rel).exists());
    // 2024-01/Img 还有 a.dat/a_h.dat，不应被剪枝；2024-02/Img 已空，应被剪枝
    assert!(fx
        .account()
        .join(format!("msg/attach/{user_md5}/2024-01/Img"))
        .is_dir());
    assert!(!fx
        .account()
        .join(format!("msg/attach/{user_md5}/2024-02/Img"))
        .exists());
    let batch = batch_id(&report);
    // verify：两个条目都在隔离区
    let output = run_clean(&fx, &["clean", "verify", "--batch", &batch])?;
    let value = json(output);
    assert_eq!(value["at_quarantine"], 2);
    assert_eq!(value["at_origin"], 0);
    assert_eq!(value["missing"].as_array().unwrap().len(), 0);
    // list 可见
    let output = run_clean(&fx, &["clean", "list"])?;
    let rows = json(output);
    assert_eq!(rows[0]["batch"], batch);
    assert_eq!(rows[0]["status"], "done");
    // 还原
    let output = run_clean(&fx, &["clean", "restore", "--batch", &batch])?;
    let value = json(output);
    assert_eq!(value["status"], "restored");
    assert_eq!(value["restored"], 2);
    assert!(fx.account().join(&thumb1_rel).exists());
    assert!(fx.account().join(&thumb2_rel).exists());
    // 还原后 verify：都在原位
    let output = run_clean(&fx, &["clean", "verify", "--batch", &batch])?;
    let value = json(output);
    assert_eq!(value["at_origin"], 2);
    assert_eq!(value["at_quarantine"], 0);
    Ok(())
}

#[test]
fn run_is_idempotent_and_gc_force_deletes() -> Result<()> {
    let fx = setup()?;
    let run_cache = || {
        run_clean(
            &fx,
            &["clean", "run", "--kind", "cache", "--execute", "--yes"],
        )
    };
    let first = json(run_cache()?);
    assert_eq!(first["moved"], 1);
    let batch = batch_id(&first);
    // 第二次执行同组：候选为空（已移走），批次不再创建
    let output = run_cache()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("候选为空"));
    // gc：未过期时仅列出
    let output = run_clean(&fx, &["clean", "gc", "--older-than", "30d"])?;
    let value = json(output);
    assert_eq!(value["force_required"], true);
    // 强制删除（older-than 0d 即全部过期）
    let output = run_clean(&fx, &["clean", "gc", "--older-than", "0d", "--force"])?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let value = json(output);
    assert_eq!(value["removed"].as_array().unwrap().len(), 1);
    assert!(stdout.contains(&batch));
    Ok(())
}

// 硬链接去重语义是本测试核心；Windows 暂无 nlink 信息（identity 降级），整体门控到 unix。
#[cfg(unix)]
#[test]
fn hardlinks_skipped_by_default_and_moved_on_include() -> Result<()> {
    let fx = setup()?;
    let first = fx.file("cache/hl1", 128)?;
    fx.age(&first, OLD_DAYS)?;
    fx.hardlink(&first, &fx.account().join("cache/hl2"))?;
    fx.age(&fx.account().join("cache/hl2"), OLD_DAYS)?;
    // 默认跳过硬链接
    let output = run_clean(&fx, &["clean", "plan", "--kind", "cache"])?;
    let value = json(output);
    assert_eq!(value["total_files"], 1); // 只有 c1
    assert_eq!(value["shared_skipped"], 2);
    // --include-shared 后移动两个链接
    let output = run_clean(
        &fx,
        &[
            "clean",
            "run",
            "--kind",
            "cache",
            "--include-shared",
            "--execute",
            "--yes",
        ],
    )?;
    let value = json(output);
    assert_eq!(value["moved"], 3);
    assert_eq!(value["moved_bytes"], 320);
    // 还原回来
    let batch = batch_id(&value);
    let output = run_clean(&fx, &["clean", "restore", "--batch", &batch])?;
    assert_eq!(json(output)["restored"], 3);
    Ok(())
}

#[test]
fn export_files_copies_but_never_deletes() -> Result<()> {
    let fx = setup()?;
    let out = fx.tmp.path().join("archive");
    let output = run_clean(
        &fx,
        &["clean", "export-files", "--out", out.to_str().unwrap()],
    )?;
    let value = json(output);
    assert_eq!(value["copied"], 1);
    assert!(fx.account().join("msg/file/2024-02/report.pdf").exists());
    let copied = out.join("未归因/2024-02/report.pdf");
    assert!(copied.exists());
    assert_eq!(fs::metadata(&copied)?.len(), 400);
    // 目标在微信数据目录内 → 拒绝
    let output = run_clean(
        &fx,
        &[
            "clean",
            "export-files",
            "--out",
            fx.root.join("inside").to_str().unwrap(),
        ],
    )?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("微信数据目录内"));
    Ok(())
}

#[test]
fn quarantine_must_be_same_volume_and_outside_root() -> Result<()> {
    let fx = setup()?;
    // 隔离区在微信目录内 → 拒绝
    let output = run_clean(
        &fx,
        &[
            "clean",
            "run",
            "--kind",
            "temp",
            "--execute",
            "--yes",
            "--quarantine-dir",
            fx.root.join("q").to_str().unwrap(),
        ],
    )?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("不能位于微信数据目录内"));
    // 指向另一卷的路径（tmp 之外的绝对路径在同卷也行；这里用一个不同挂载点的目录不易模拟，
    // 退而验证：合法同卷路径可用）
    let explicit = fx.tmp.path().join("quarantine-explicit");
    let output = run_clean(
        &fx,
        &[
            "clean",
            "run",
            "--kind",
            "temp",
            "--execute",
            "--yes",
            "--quarantine-dir",
            explicit.to_str().unwrap(),
        ],
    )?;
    let value = json(output);
    assert_eq!(value["status"], "done");
    assert!(explicit.join(super::fixture::ACCOUNT).exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlinks_never_enter_candidates() -> Result<()> {
    let fx = setup()?;
    let target = fx.file("outside-target", 8)?;
    let link = fx.account().join("cache/escape");
    fs::create_dir_all(link.parent().unwrap())?;
    std::os::unix::fs::symlink(&target, &link)?;
    let output = run_clean(&fx, &["clean", "plan", "--kind", "cache"])?;
    let value = json(output);
    let rels: Vec<String> = value["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["rel"].as_str().unwrap().to_string())
        .collect();
    assert!(!rels.iter().any(|rel| rel.contains("escape")));
    Ok(())
}

#[test]
fn verify_detects_missing_and_origin_states() -> Result<()> {
    let fx = setup()?;
    let output = run_clean(
        &fx,
        &["clean", "run", "--kind", "thumb", "--execute", "--yes"],
    )?;
    let batch = batch_id(&json(output));
    let quarantine = quarantine_root(&fx);
    let dir = quarantine.join(super::fixture::ACCOUNT).join(&batch);
    // 模拟"恢复了一半"：把一个文件手动放回原位（等价 restore 部分完成）
    let rel = format!(
        "msg/attach/{}/2024-01/Img/a_t.dat",
        fx.md5hex(super::fixture::USER)
    );
    let origin_parent = fx.account().join(&rel).parent().unwrap().to_path_buf();
    fs::create_dir_all(&origin_parent)?;
    fs::rename(dir.join(&rel), origin_parent.join("a_t.dat"))?;
    let output = run_clean(&fx, &["clean", "verify", "--batch", &batch])?;
    let value = json(output);
    assert_eq!(value["at_quarantine"], 1);
    assert_eq!(value["at_origin"], 1);
    // 再模拟丢失：直接删除隔离区另一文件
    let other = format!(
        "msg/attach/{}/2024-02/Img/b_t.dat",
        fx.md5hex(super::fixture::USER)
    );
    fs::remove_file(dir.join(&other))?;
    let output = run_clean(&fx, &["clean", "verify", "--batch", &batch])?;
    let value = json(output);
    assert_eq!(value["missing"].as_array().unwrap().len(), 1);
    Ok(())
}

fn quarantine_root(fx: &Fixture) -> std::path::PathBuf {
    // run() 把 HOME 指到 fx.user：macOS = Library/Application Support/wxkit/quarantine
    // Linux = XDG_DATA_HOME/wxkit/quarantine；Windows = LOCALAPPDATA/wxkit/quarantine
    #[cfg(target_os = "macos")]
    let base = fx.user.join("Library/Application Support/wxkit/quarantine");
    #[cfg(target_os = "linux")]
    let base = fx.user.join("data/wxkit/quarantine");
    #[cfg(windows)]
    let base = fx.user.join("local/wxkit/quarantine");
    base
}

#[test]
fn clean_uses_resource_attribution_and_blocks_shared() -> Result<()> {
    let fx = Fixture::new()?;
    fx.contact_db()?;
    let video_user = fx.md5hex("video-user");
    let video_shared = fx.md5hex("video-shared");
    let entries = vec![
        ResourceEntry {
            message_id: 1,
            chat: super::fixture::USER,
            md5: Some(video_user.clone()),
            dtype: 131_074,
            size: 700,
            create_time: 1_700_000_000,
            status: 1,
            file_name: None,
        },
        ResourceEntry {
            message_id: 2,
            chat: super::fixture::USER,
            md5: Some(video_shared.clone()),
            dtype: 131_074,
            size: 300,
            create_time: 1_700_000_200,
            status: 1,
            file_name: None,
        },
        ResourceEntry {
            message_id: 3,
            chat: super::fixture::GROUP,
            md5: Some(video_shared.clone()),
            dtype: 131_074,
            size: 300,
            create_time: 1_700_000_300,
            status: 1,
            file_name: None,
        },
    ];
    fx.resource_db(&entries)?;
    for md5 in [&video_user, &video_shared] {
        let path = fx.file(
            &format!("msg/video/2023-11/{md5}.mp4"),
            if md5 == &video_user { 700 } else { 300 },
        )?;
        fx.age(&path, 30)?;
    }
    // 无 --chat：共享内容随时间窗批量清理，不受保护
    let output = run_clean(
        &fx,
        &["clean", "plan", "--kind", "video", "--before", "2099-01-01"],
    )?;
    let value = json(output);
    assert_eq!(value["total_files"], 2);
    // --chat 张三：共享视频默认保护
    let output = run_clean(&fx, &["clean", "plan", "--kind", "video", "--chat", "张三"])?;
    let value = json(output);
    assert_eq!(value["total_files"], 1);
    let reasons: Vec<&str> = value["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["reason"].as_str().unwrap())
        .collect();
    assert!(reasons.contains(&"shared-content"));
    // --include-shared 解锁
    let output = run_clean(
        &fx,
        &[
            "clean",
            "plan",
            "--kind",
            "video",
            "--chat",
            "张三",
            "--include-shared",
        ],
    )?;
    let value = json(output);
    assert_eq!(value["total_files"], 2);
    // 执行：只清张三独享的视频
    let output = run_clean(
        &fx,
        &[
            "clean",
            "run",
            "--kind",
            "video",
            "--chat",
            "张三",
            "--execute",
            "--yes",
        ],
    )?;
    let value = json(output);
    assert_eq!(value["moved"], 1);
    assert_eq!(value["moved_bytes"], 700);
    assert!(!fx
        .account()
        .join(format!("msg/video/2023-11/{video_user}.mp4"))
        .exists());
    assert!(fx
        .account()
        .join(format!("msg/video/2023-11/{video_shared}.mp4"))
        .exists());
    Ok(())
}
