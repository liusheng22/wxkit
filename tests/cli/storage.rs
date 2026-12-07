use super::fixture::ResourceEntry;
use super::{args, fixture::Fixture, json, run};
use anyhow::Result;
use serde_json::Value;
use std::fs;

fn media_fixture() -> Result<Fixture> {
    let fx = Fixture::new()?;
    fx.contact_db()?;
    let user_md5 = fx.md5hex(super::fixture::USER);
    let group_md5 = fx.md5hex(super::fixture::GROUP);
    // 张三的图片四件套
    fx.file(&format!("msg/attach/{user_md5}/2024-01/Img/a.dat"), 100)?;
    fx.file(&format!("msg/attach/{user_md5}/2024-01/Img/a_h.dat"), 200)?;
    fx.file(&format!("msg/attach/{user_md5}/2024-01/Img/a_t.dat"), 10)?;
    fx.file(&format!("msg/attach/{user_md5}/2024-01/Img/a_t_M.dat"), 20)?;
    // 群 A 的转发内容（Rec）
    fx.file(
        &format!("msg/attach/{group_md5}/2023-05/Rec/abc/V/v.mp4"),
        500,
    )?;
    fx.file(
        &format!("msg/attach/{group_md5}/2023-05/Rec/abc/F/f.pdf"),
        300,
    )?;
    fx.file(&format!("msg/attach/{group_md5}/2023-05/Rec/abc/Img/i"), 50)?;
    // 无法归因的 attach 目录
    fx.file(
        "msg/attach/00000000000000000000000000000000/2024-02/Img/u.dat",
        999,
    )?;
    // 全局视频与聊天文件
    fx.file("msg/video/2024-01/v1.mp4", 700)?;
    fx.file("msg/video/2024-01/v1_thumb.jpg", 30)?;
    fx.file("msg/file/2024-02/report.pdf", 400)?;
    // 瞬态与业务
    fx.file("cache/2026-01/c", 64)?;
    fx.file("temp/t", 32)?;
    fx.file("business/sns/s", 16)?;
    fx.file("config/x", 8)?;
    fx.file("db_storage/message/message_fts.db", 512)?;
    Ok(fx)
}

#[test]
fn summary_reports_categories_kinds_and_dedupe() -> Result<()> {
    let fx = media_fixture()?;
    // 硬链接组：两份逻辑副本共享同一 inode
    let first = fx.file("cache/hl1", 128)?;
    fx.hardlink(&first, &fx.account().join("cache/hl2"))?;
    // 符号链接不进候选
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        fx.account().join("cache/hl1"),
        fx.account().join("cache/link"),
    )?;

    let output = run(&fx.root, &fx.user, &args(&["storage", "summary"]))?;
    let value = json(output);
    let totals = &value["totals"];
    #[cfg(unix)]
    assert_eq!(totals["symlinks"], 1); // Windows 无 symlink 测试桩，恒为 0
    let by_kind = &value["by_kind"];
    assert_eq!(by_kind["img_orig"]["logical"], 1099); // a.dat(100) + 无法归因的 u.dat(999)
    assert_eq!(by_kind["img_hd"]["logical"], 200);
    assert_eq!(by_kind["img_thumb"]["logical"], 10);
    assert_eq!(by_kind["thumb_m"]["logical"], 20);
    assert_eq!(by_kind["video_thumb"]["logical"], 30);
    assert_eq!(by_kind["rec_video"]["logical"], 500);
    assert_eq!(by_kind["rec_file"]["logical"], 300);
    assert_eq!(by_kind["video"]["logical"], 700);
    assert_eq!(by_kind["file"]["logical"], 400);
    // cache = c(64) + 两个硬链接(128*2)
    assert_eq!(by_kind["cache"]["logical"], 320);
    assert_eq!(by_kind["db_message"]["logical"], 512);
    let dedupe = &value["dedupe"];
    #[cfg(unix)]
    {
        assert_eq!(dedupe["groups"], 1);
        assert_eq!(dedupe["shared_files"], 1);
        assert_eq!(dedupe["shared_logical_bytes"], 128);
    }
    #[cfg(not(unix))]
    assert_eq!(dedupe["groups"], 0); // Windows 暂无硬链接去重统计
    assert_eq!(value["chat_media_bytes"]["video"], 730); // v1.mp4(700) + 未归因封面 v1_thumb(30)
    assert_eq!(value["chat_media_bytes"]["file"], 400);
    assert_eq!(value["unmatched_attach_dirs"], 1);
    // du 对账口径：allocated >= logical，且按块对齐
    assert!(
        totals["allocated_bytes"].as_u64().unwrap() >= totals["logical_bytes"].as_u64().unwrap()
    );
    assert_eq!(totals["allocated_bytes"].as_u64().unwrap() % 4096, 0);
    Ok(())
}

#[test]
fn chats_attributes_media_and_db_bytes_per_chat() -> Result<()> {
    let fx = media_fixture()?;
    fx.message_db(super::fixture::USER, 4)?;
    let output = run(
        &fx.root,
        &fx.user,
        &args(&["storage", "chats", "--top", "10"]),
    )?;
    let value = json(output);
    let rows = value["chats"].as_array().unwrap();
    let user_row = rows
        .iter()
        .find(|row| row["username"] == super::fixture::USER)
        .expect("张三应在列表中");
    assert_eq!(user_row["display_name"], super::fixture::USER_NAME);
    assert_eq!(user_row["is_group"], false);
    // 图片四件套 100+200+10+20 = 330
    assert_eq!(user_row["media_bytes"], 330);
    // 明文消息分片：该会话表的页字节 > 0
    assert!(user_row["db_bytes"].as_u64().unwrap() > 0);
    let group_row = rows
        .iter()
        .find(|row| row["username"] == super::fixture::GROUP)
        .expect("群A应在列表中");
    assert_eq!(group_row["is_group"], true);
    // Rec 三件 500+300+50 = 850
    assert_eq!(group_row["media_bytes"], 850);
    assert_eq!(value["total_chats"], 2);
    Ok(())
}

#[test]
fn chats_db_unavailable_without_message_key() -> Result<()> {
    let fx = Fixture::new()?;
    fx.contact_db()?;
    // 加密的消息分片（随机页头即"已加密"形态），无密钥 → unavailable
    let dir = fx.account().join("db_storage/message");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("message_0.db"), vec![7u8; 4096])?;
    let output = run(&fx.root, &fx.user, &args(&["storage", "chats"]))?;
    let value = json(output);
    assert_eq!(value["db_unavailable_shards"].as_array().unwrap().len(), 1);
    Ok(())
}

#[test]
fn files_filters_by_kind_chat_size_and_ext() -> Result<()> {
    let fx = media_fixture()?;
    // kind=thumb：img_thumb + thumb_m + video_thumb
    let output = run(
        &fx.root,
        &fx.user,
        &args(&["storage", "files", "--kind", "thumb", "--limit", "10"]),
    )?;
    let value = json(output);
    assert_eq!(value["total_files"], 3);
    let rels: Vec<&str> = value["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["rel"].as_str().unwrap())
        .collect();
    assert!(rels.iter().any(|r| r.ends_with("a_t.dat")));
    assert!(rels.iter().any(|r| r.ends_with("a_t_M.dat")));
    assert!(rels.iter().any(|r| r.ends_with("v1_thumb.jpg")));
    // 默认（全部可清理组）不含聊天文件与 rec_file
    let output = run(
        &fx.root,
        &fx.user,
        &args(&["storage", "files", "--limit", "100"]),
    )?;
    let value = json(output);
    let rels: Vec<String> = value["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["rel"].as_str().unwrap().to_string())
        .collect();
    assert!(!rels.iter().any(|r| r.contains("report.pdf")));
    assert!(!rels.iter().any(|r| r.ends_with("Rec/abc/F/f.pdf")));
    assert!(rels.iter().any(|r| r.ends_with("a.dat")));
    assert!(!rels.iter().any(|r| r.ends_with("message_fts.db")));
    // 会话过滤（备注"张三"解析为 wxid_a）
    let output = run(
        &fx.root,
        &fx.user,
        &args(&["storage", "files", "--chat", "张三", "--limit", "100"]),
    )?;
    let value = json(output);
    assert_eq!(value["total_files"], 4);
    for row in value["rows"].as_array().unwrap() {
        assert_eq!(row["chat_name"], super::fixture::USER_NAME);
    }
    // 大小过滤
    let output = run(
        &fx.root,
        &fx.user,
        &args(&["storage", "files", "--min-size", "350", "--limit", "100"]),
    )?;
    let value = json(output);
    let sizes: Vec<u64> = value["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["size"].as_u64().unwrap())
        .collect();
    assert!(sizes.iter().all(|size| *size >= 350));
    // 扩展名过滤（配合 kind）
    let output = run(
        &fx.root,
        &fx.user,
        &args(&[
            "storage", "files", "--kind", "video", "--ext", "mp4", "--limit", "100",
        ]),
    )?;
    let value = json(output);
    assert_eq!(value["total_files"], 1);
    assert_eq!(value["rows"][0]["kind"], "video");
    Ok(())
}

#[test]
fn plan_suggested_reclaimable_excludes_never_clean() -> Result<()> {
    let fx = media_fixture()?;
    let output = run(&fx.root, &fx.user, &args(&["storage", "plan"]))?;
    let value = json(output);
    let suggested = &value["suggested"];
    // thumb(10+20+30) + img_hd(200) + cache(64) + temp(32)
    assert_eq!(suggested["logical_bytes"], 356);
    assert_eq!(suggested["files"], 6);
    let window = &value["window_required"];
    // img_orig(100+999，含未归因) + rec_img(50) + rec_video(500) + video(700) + migrate(0) + business(16)
    assert_eq!(window["logical_bytes"], 2365);
    let never = &value["never_clean"];
    // file(400) + rec_file(300) + rec_other(0) + attach_other(0)
    assert_eq!(never["bytes"], 700);
    assert!(never["db_storage_bytes"].as_u64().unwrap() > 0);
    assert_eq!(never["misc_bytes"], 8);
    Ok(())
}

#[test]
fn resource_db_attributes_video_file_and_flags_shared() -> Result<()> {
    let fx = Fixture::new()?;
    fx.contact_db()?;
    let video_user = fx.md5hex("video-user");
    let video_group = fx.md5hex("video-group");
    let video_shared = fx.md5hex("video-shared");
    let file_user = "发票归档.pdf";
    let entries = vec![
        // 视频归 张三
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
        // 视频归 群A
        ResourceEntry {
            message_id: 2,
            chat: super::fixture::GROUP,
            md5: Some(video_group.clone()),
            dtype: 131_074,
            size: 500,
            create_time: 1_700_000_100,
            status: 1,
            file_name: None,
        },
        // 共享视频：两个会话都有这条消息引用同一 md5
        ResourceEntry {
            message_id: 3,
            chat: super::fixture::USER,
            md5: Some(video_shared.clone()),
            dtype: 131_074,
            size: 300,
            create_time: 1_700_000_200,
            status: 1,
            file_name: None,
        },
        ResourceEntry {
            message_id: 4,
            chat: super::fixture::GROUP,
            md5: Some(video_shared.clone()),
            dtype: 131_074,
            size: 300,
            create_time: 1_700_000_300,
            status: 1,
            file_name: None,
        },
        // 聊天文件按文件名归 张三
        ResourceEntry {
            message_id: 5,
            chat: super::fixture::USER,
            md5: None,
            dtype: 334_2339,
            size: 400,
            create_time: 1_700_000_400,
            status: 1,
            file_name: Some(file_user.to_string()),
        },
    ];
    fx.resource_db(&entries)?;
    // 磁盘文件与资源一一对应
    fx.file(&format!("msg/video/2023-11/{video_user}.mp4"), 700)?;
    fx.file(&format!("msg/video/2023-11/{video_group}.mp4"), 500)?;
    fx.file(&format!("msg/video/2023-11/{video_shared}.mp4"), 300)?;
    fx.file(&format!("msg/file/2023-11/{file_user}"), 400)?;
    // 把资源文件时间回拨到 30 天前，绕开 24h 保护窗
    fx.age(
        &fx.account()
            .join(format!("msg/video/2023-11/{video_user}.mp4")),
        30,
    )?;
    fx.age(
        &fx.account()
            .join(format!("msg/video/2023-11/{video_group}.mp4")),
        30,
    )?;
    fx.age(
        &fx.account()
            .join(format!("msg/video/2023-11/{video_shared}.mp4")),
        30,
    )?;
    fx.age(
        &fx.account().join(format!("msg/file/2023-11/{file_user}")),
        30,
    )?;

    // summary：归因率
    let output = run(&fx.root, &fx.user, &args(&["storage", "summary"]))?;
    let value = json(output);
    assert_eq!(value["attribution"]["video"]["attributed_bytes"], 1500);
    assert_eq!(value["attribution"]["video"]["unattributed_bytes"], 0);
    assert_eq!(value["attribution"]["file"]["attributed_bytes"], 400);
    assert_eq!(value["attribution"]["shared_content_files"], 1);
    // chats：共享内容记给排序在前的会话（"100@chatroom" < "wxid_a"）
    let output = run(
        &fx.root,
        &fx.user,
        &args(&["storage", "chats", "--top", "10"]),
    )?;
    let value = json(output);
    let rows = value["chats"].as_array().unwrap();
    let group_row = rows
        .iter()
        .find(|r| r["username"] == super::fixture::GROUP)
        .unwrap();
    assert_eq!(group_row["media_bytes"], 500 + 300); // 自己的视频 + 共享视频（记给每个属主）
    let user_row = rows
        .iter()
        .find(|r| r["username"] == super::fixture::USER)
        .unwrap();
    assert_eq!(user_row["media_bytes"], 700 + 400 + 300);
    // files --chat 张三：视频与聊天文件都可按会话过滤
    let output = run(
        &fx.root,
        &fx.user,
        &args(&["storage", "files", "--chat", "张三", "--limit", "100"]),
    )?;
    let value = json(output);
    // 独享视频 + 共享视频（张三是属主之一，标记 content_shared）
    assert_eq!(value["total_files"], 2);
    let rows = value["rows"].as_array().unwrap();
    assert!(rows
        .iter()
        .any(|r| r["rel"].as_str().unwrap().contains(&video_user) && r["content_shared"] == false));
    assert!(
        rows.iter()
            .any(|r| r["rel"].as_str().unwrap().contains(&video_shared)
                && r["content_shared"] == true)
    );
    Ok(())
}

#[test]
fn media_only_mode_works_without_contact_read() -> Result<()> {
    let fx = media_fixture()?;
    let output = run(
        &fx.root,
        &fx.user,
        &args(&["storage", "summary", "--media-only"]),
    )?;
    let value: Value = json(output);
    assert_eq!(value["book_loaded"], false);
    assert_eq!(value["by_kind"]["img_thumb"]["logical"], 10);
    // 未读通讯录：无法归因到会话
    assert_eq!(value["chats_count"], 0);
    // chats 在 media-only 下给出对应提示
    let output = run(
        &fx.root,
        &fx.user,
        &args(&["storage", "chats", "--media-only"]),
    )?;
    let value = json(output);
    assert!(value["note"].as_str().unwrap().contains("media-only"));
    Ok(())
}
