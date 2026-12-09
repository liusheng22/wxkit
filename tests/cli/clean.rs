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
    // 保留缺少原件和最近修改的缩略图。
    assert_eq!(value["total_files"], 4);
    assert_eq!(value["total_bytes"], 306);
    assert_eq!(value["reclaimable_bytes"], 306);
    assert!(value.get("items").is_none());
    assert!(value.get("skipped").is_none());
    assert_eq!(
        value["summary"]["skipped_by_reason"]["no-local-original"]["bytes"],
        20
    );
    let value = json(run_clean(&fx, &["clean", "plan", "--details"])?);
    let skipped: Vec<&str> = value["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["reason"].as_str().unwrap())
        .collect();
    assert!(skipped.contains(&"recent-24h"));
    assert!(skipped.contains(&"no-local-original"));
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
    // 同一批也选中原件和高清副本时，不能用它们来放行缩略图。
    let value = json(run_clean(
        &fx,
        &[
            "clean",
            "plan",
            "--kind",
            "thumb,img-orig,img-hd",
            "--before",
            "2099-01-01",
        ],
    )?);
    assert_eq!(value["total_files"], 2);
    assert_eq!(
        value["summary"]["skipped_by_reason"]["replacement-also-selected"]["files"],
        1
    );
    assert_eq!(
        value["summary"]["chats"][0]["thumbnails_by_status"]["replacement-also-selected"]["bytes"],
        10
    );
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
        &[
            "clean",
            "run",
            "--kind",
            "thumb",
            "--allow-unverified-thumbs",
            "--execute",
            "--yes",
        ],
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
fn export_files_preview_reports_weak_attribution_without_copying_it() -> Result<()> {
    use super::fixture::{ACCOUNT, GROUP, USER, USER_NAME};

    let fx = Fixture::new()?;
    fx.contact_db()?;
    let entry = |message_id, chat, name: &str| ResourceEntry {
        message_id,
        chat,
        md5: None,
        dtype: 4,
        size: 10,
        create_time: 0,
        status: 1,
        file_name: Some(name.to_owned()),
    };
    fx.resource_db(&[
        entry(1, USER, "candidate.pdf"),
        entry(2, USER, "shared.pdf"),
        entry(3, GROUP, "shared.pdf"),
        entry(4, GROUP, "other.pdf"),
    ])?;
    let rec_file = format!(
        "msg/attach/{}/2024-02/Rec/forward/F/verified.pdf",
        fx.md5hex(USER)
    );
    let verified = fx.file(&rec_file, 12)?;
    let names = ["candidate.pdf", "shared.pdf", "other.pdf", "unknown.pdf"];
    for name in names {
        fx.file(&format!("msg/file/2024-02/{name}"), 10)?;
    }
    let data_dir = if cfg!(target_os = "macos") {
        fx.user.join("Library/Application Support/wxkit")
    } else if cfg!(windows) {
        fx.user.join("local/wxkit")
    } else {
        fx.user.join("data/wxkit")
    };
    let key_store = data_dir.join("accounts").join(ACCOUNT).join("keys.json");
    fs::create_dir_all(key_store.parent().unwrap())?;
    fs::write(
        &key_store,
        serde_json::to_vec(&serde_json::json!({
            "version": 1, "wxid": ACCOUNT, "updated_at": 1, "keys": {},
        }))?,
    )?;
    let guarded = [
        fx.account().join("db_storage/contact/contact.db"),
        fx.account().join("db_storage/message/message_resource.db"),
        fx.file("Backup/fixture", 8)?,
        fx.file("config/fixture", 9)?,
        key_store,
    ]
    .map(|path| fs::read(&path).map(|bytes| (path, bytes)));
    let out = fx.tmp.path().join("archive");
    let out_str = out.to_str().unwrap();
    let preview = json(run_clean(
        &fx,
        &[
            "clean",
            "export-files",
            "--chat",
            USER,
            "--out",
            out_str,
            "--preview",
        ],
    )?);
    assert_eq!(preview["preview"], true);
    assert_eq!(preview["planned"], 1);
    assert_eq!(preview["copied"], 0);
    assert_eq!(preview["resource_index_available"], true);
    for key in [
        "verified_path",
        "filename_index_candidate",
        "ambiguous",
        "unknown",
        "other_chat",
    ] {
        assert_eq!(preview["attribution"][key], 1, "{key}");
    }
    let entries = preview["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["source"], rec_file);
    assert_eq!(entries[0]["status"], "planned");
    assert_eq!(entries[1]["status"], "review_required");
    assert_eq!(entries[2]["status"], "review_required");
    assert!(!out.exists());

    let first_destination = out.join(USER_NAME).join("2024-02").join("verified.pdf");
    fs::create_dir_all(first_destination.parent().unwrap())?;
    fs::write(&first_destination, b"untouched")?;
    let exported = json(run_clean(
        &fx,
        &["clean", "export-files", "--chat", USER, "--out", out_str],
    )?);
    assert_eq!(exported["copied"], 1);
    assert_eq!(exported["copied_bytes"], 12);
    assert_eq!(fs::read(&first_destination)?, b"untouched");
    assert_eq!(
        fs::read(first_destination.with_file_name("verified (1).pdf"))?,
        fs::read(&verified)?
    );
    assert!(!out.join("未归因").exists());

    let all = json(run_clean(
        &fx,
        &["clean", "export-files", "--out", out_str],
    )?);
    assert_eq!(all["copied"], 5);
    for name in names {
        assert!(out.join("未归因").join("2024-02").join(name).is_file());
        assert!(fx.account().join("msg/file/2024-02").join(name).is_file());
    }
    for original in guarded {
        let (path, bytes) = original?;
        assert_eq!(fs::read(path)?, bytes);
    }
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
    let output = run_clean(&fx, &["clean", "plan", "--kind", "cache", "--details"])?;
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
        &[
            "clean",
            "run",
            "--kind",
            "thumb",
            "--allow-unverified-thumbs",
            "--execute",
            "--yes",
        ],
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
fn exact_gc_previews_and_only_removes_the_requested_batch() -> Result<()> {
    let fx = setup()?;
    let create = |kind| run_clean(&fx, &["clean", "run", "--kind", kind, "--execute", "--yes"]);
    let first = json(create("cache")?);
    let second = json(create("temp")?);
    assert_eq!(first["isolated_bytes"], 64);
    assert_eq!(first["released_bytes"], 0);
    let first = batch_id(&first);
    let second = batch_id(&second);
    let account_quarantine = quarantine_root(&fx).join(super::fixture::ACCOUNT);
    let preview = json(run_clean(&fx, &["clean", "gc", "--batch", &first])?);
    assert_eq!(preview["candidates"], serde_json::json!([first]));
    assert_eq!(preview["batches"][0]["isolated_bytes"], 64);
    assert!(account_quarantine.join(&first).is_dir());
    let invalid = run_clean(
        &fx,
        &[
            "clean", "gc", "--batch", &first, "--batch", "f0f0", "--force",
        ],
    )?;
    assert!(!invalid.status.success());
    assert!(account_quarantine.join(&first).is_dir());
    let done = json(run_clean(
        &fx,
        &["clean", "gc", "--batch", &first, "--force"],
    )?);
    assert_eq!(done["removed"], serde_json::json!([first]));
    assert_eq!(done["failed"], serde_json::json!([]));
    assert!(done["volume_available_before_bytes"].is_number());
    assert!(done["volume_available_after_bytes"].is_number());
    assert!(done["released_bytes"].is_number());
    assert!(!account_quarantine.join(&first).exists());
    assert!(account_quarantine.join(&second).join("temp/t1").is_file());
    Ok(())
}

#[test]
fn resume_legacy_batch_only_moves_manifest_pending_files() -> Result<()> {
    let fx = setup()?;
    let output = run_clean(
        &fx,
        &["clean", "run", "--kind", "cache,temp", "--execute", "--yes"],
    )?;
    let id = batch_id(&json(output));
    let dir = quarantine_root(&fx).join(super::fixture::ACCOUNT).join(&id);
    // 模拟在第二次移动前中止，同时验证早期版本写入的清单仍可续跑。
    let origin = fx.account().join("temp/t1");
    fs::create_dir_all(origin.parent().unwrap())?;
    fs::rename(dir.join("temp/t1"), &origin)?;
    let manifest = dir.join("manifest.jsonl");
    let mut legacy = Vec::new();
    for line in fs::read_to_string(&manifest)?.lines() {
        let mut line: Value = serde_json::from_str(line)?;
        if line["type"] == "meta" {
            line["v"] = 1.into();
        } else {
            line.as_object_mut().unwrap().remove("identity");
            line.as_object_mut().unwrap().remove("replacement_rel");
        }
        serde_json::to_writer(&mut legacy, &line)?;
        legacy.push(b'\n');
    }
    fs::write(manifest, legacy)?;
    let metadata = dir.join("batch.json");
    let mut state: Value = serde_json::from_slice(&fs::read(&metadata)?)?;
    state["v"] = 1.into();
    state["status"] = "running".into();
    fs::write(metadata, serde_json::to_vec(&state)?)?;
    let extra = fx.file("cache/not-in-manifest", 19)?;
    fx.age(&extra, OLD_DAYS)?;
    let report = json(run_clean(
        &fx,
        &["clean", "resume", "--batch", &id, "--yes"],
    )?);
    assert_eq!(report["resumed"], true);
    assert_eq!(report["status"], "done");
    assert_eq!(report["moved"], 2);
    assert_eq!(report["isolated_bytes"], 96);
    assert_eq!(report["released_bytes"], 0);
    assert_eq!(report["skipped"], serde_json::json!([]));
    assert!(extra.is_file());
    assert!(!origin.exists());
    assert!(dir.join("temp/t1").is_file());
    let verify = json(run_clean(&fx, &["clean", "verify", "--batch", &id])?);
    assert_eq!(verify["at_quarantine"], 2);
    assert_eq!(verify["missing"], serde_json::json!([]));
    Ok(())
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
    // 即使按时间筛选，默认仍保留共享视频。
    let output = run_clean(
        &fx,
        &["clean", "plan", "--kind", "video", "--before", "2099-01-01"],
    )?;
    let value = json(output);
    assert_eq!(value["total_files"], 1);
    // --chat 张三：共享视频默认保护
    let output = run_clean(
        &fx,
        &[
            "clean",
            "plan",
            "--kind",
            "video",
            "--chat",
            "张三",
            "--details",
        ],
    )?;
    let value = json(output);
    assert_eq!(value["total_files"], 1);
    let reasons: Vec<&str> = value["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["reason"].as_str().unwrap())
        .collect();
    assert!(reasons.contains(&"shared-content"));
    // 主动包含共享文件时，也须覆盖全部归属会话。
    let output = run_clean(
        &fx,
        &[
            "clean",
            "plan",
            "--kind",
            "video",
            "--chat",
            "张三",
            "--chat",
            super::fixture::GROUP,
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
