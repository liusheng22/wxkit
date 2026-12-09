use super::{contacts, messages, Fixture, ACCOUNT, ROOM};
use anyhow::Result;
use rusqlite::params;
use serde_json::json;
use std::fs;

#[test]
fn message_search_filters_pages_and_opens_exact_context() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    for (shard, key) in [(2, true), (10, true), (11, false)] {
        f.db(&format!("message/message_{shard}.db"), key, |db| {
            messages(db, shard)
        })?;
    }
    f.import()?;
    let args = [
        "messages",
        "search",
        "Needle",
        "--chat",
        "测试群",
        "--chat",
        "朋友",
        "--type",
        "text",
        "--limit",
        "1",
    ];
    let mut next = f.json(&args)?;
    assert_eq!(next["skipped_shards"], json!(["message/message_11.db"]));
    let mut rows = Vec::new();
    for _ in 0..8 {
        let messages = next["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["msg_type"], "text");
        rows.push(messages[0].clone());
        let Some(cursor) = next["next_cursor"].as_str() else {
            break;
        };
        let mut next_args = args.to_vec();
        next_args.extend(["--cursor", cursor]);
        next = f.json(&next_args)?;
    }
    assert!(rows
        .iter()
        .any(|row| row["chat_username"] == "demo@chatroom"));
    assert!(rows.iter().any(|row| row["chat_username"] == "wxid_friend"));
    assert_eq!(rows.iter().filter(|row| row["server_id"] == 101).count(), 1);
    assert!(next["next_cursor"].is_null());
    for (index, row) in rows.iter().enumerate() {
        assert!(!rows[..index].contains(row));
    }

    let without_keyword = f.json(&[
        "messages",
        "search",
        "--chat",
        "测试群",
        "--chat",
        "朋友",
        "--type",
        "link",
    ])?;
    assert_eq!(without_keyword["messages"].as_array().unwrap().len(), 1);
    assert_eq!(without_keyword["messages"][0]["server_id"], 103);
    assert!(!f.run(&["messages", "search"])?.status.success());

    let list = f.json(&[
        "messages",
        "list",
        "--chat",
        "测试群",
        "--type",
        "link",
        "--limit",
        "1",
    ])?;
    assert_eq!(list["messages"][0]["server_id"], 103);
    let context = f.json(&[
        "messages",
        "context",
        "--chat",
        "测试群",
        "--server-id",
        "103",
        "--before",
        "1",
        "--after",
        "1",
    ])?;
    assert_eq!(context["anchor"]["server_id"], 103);
    assert_eq!(context["before"][0]["create_time"], 102);
    assert_eq!(context["after"][0]["server_id"], 104);
    assert_eq!(context["skipped_shards"], json!(["message/message_11.db"]));
    assert!(!f
        .run(&[
            "messages",
            "context",
            "--chat",
            "测试群",
            "--server-id",
            "103",
            "--local-id",
            "3",
        ])?
        .status
        .success());

    let attachment = f.json(&[
        "messages",
        "attachments",
        "--chat",
        "测试群",
        "--server-id",
        "103",
    ])?;
    assert_eq!(attachment["message"]["server_id"], 103);
    assert_eq!(attachment["attachment"]["status"], "unsupported");
    f.assert_readonly()
}

#[test]
fn contact_detail_and_plain_text_export() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    f.db("message/message_2.db", true, |db| messages(db, 2))?;
    f.import()?;
    let contact = f.json(&["contacts", "detail", "Alice"])?;
    assert_eq!(contact["username"], "wxid_friend");
    assert_eq!(contact["nick_name"], "小李");
    let out = f.tmp.path().join("聊天.txt");
    f.json(&[
        "messages",
        "export",
        "--chat",
        "测试群",
        "--format",
        "txt",
        "--out",
        out.to_str().unwrap(),
    ])?;
    let contents = fs::read_to_string(&out)?;
    assert!(contents.contains("Needle 一"));
    assert!(contents.contains("Needle 链接"));
    assert!(!contents.contains("## "));
    f.assert_readonly()
}

#[test]
fn article_import_enforces_the_requested_html_budget() -> Result<()> {
    let f = Fixture::new()?;
    let html = f.tmp.path().join("large.html");
    fs::write(
        &html,
        format!(
            "<!--{}--><h1 id='activity-name'>大文章</h1><div id='js_content'>正文示例</div>",
            " ".repeat(1024 * 1024)
        ),
    )?;
    let args = [
        "articles",
        "import-html",
        "--file",
        html.to_str().unwrap(),
        "--url",
        "https://mp.weixin.qq.com/s/large_fixture",
        "--max-html-mib",
    ];
    let mut small = args.to_vec();
    small.push("1");
    assert!(!f.run(&small)?.status.success());
    let mut enough = args.to_vec();
    enough.push("2");
    assert_eq!(f.json(&enough)?["title"], "大文章");
    let mut oversize = args.to_vec();
    oversize.push("33");
    assert!(!f.run(&oversize)?.status.success());
    Ok(())
}

#[test]
fn finds_a_senders_commitment_on_the_local_day_and_opens_context() -> Result<()> {
    use time::macros::datetime;

    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    f.db("message/message_2.db", true, |db| {
        messages(db, 2)?;
        let table = format!("Msg_{:x}", md5::compute(ROOM));
        let insert = format!(
            "INSERT INTO {table} (local_id,server_id,local_type,sort_seq,real_sender_id,create_time,message_content)
             VALUES (?1,?1,1,?1,?2,?3,?4)"
        );
        for (id, sender, when, body) in [
            (991, 7, datetime!(2026-12-08 1:00 +08:00), "我会发第一版"),
            (992, 7, datetime!(2026-12-08 9:00 +08:00), "我会补附件"),
            (993, 21, datetime!(2026-12-08 13:00 +08:00), "我会核对报价"),
            (994, 7, datetime!(2026-12-09 1:00 +08:00), "我会整理纪要"),
        ] {
            db.execute(&insert, params![id, sender, when.unix_timestamp(), body])?;
        }
        Ok(())
    })?;
    f.import()?;
    let args = [
        "messages",
        "search",
        "我会",
        "--chat",
        "测试群",
        "--sender",
        "Alice",
        "--since",
        "2026-12-08",
        "--until",
        "2026-12-08",
        "--tz",
        "+08:00",
        "--limit",
        "1",
    ];
    let first = f.json(&args)?;
    assert_eq!(first["messages"][0]["server_id"], 992);
    let mut second = args.to_vec();
    second.extend(["--cursor", first["next_cursor"].as_str().unwrap()]);
    let next = f.json(&second)?;
    assert_eq!(next["messages"][0]["server_id"], 991);
    assert!(next["next_cursor"].is_null());

    let own = f.json(&[
        "messages",
        "search",
        "--chat",
        "测试群",
        "--sender",
        "@me",
        "--since",
        "2026-12-08",
        "--until",
        "2026-12-08",
        "--timezone",
        "+08:00",
    ])?;
    assert_eq!(own["messages"].as_array().unwrap().len(), 1);
    assert_eq!(own["messages"][0]["server_id"], 993);

    let context = f.json(&[
        "messages",
        "context",
        "--chat",
        next["messages"][0]["chat_username"].as_str().unwrap(),
        "--server-id",
        "991",
        "--after",
        "1",
    ])?;
    assert_eq!(context["anchor"]["content"], "我会发第一版");
    assert_eq!(context["after"][0]["server_id"], 992);
    f.assert_readonly()
}

#[test]
fn locates_a_message_file_and_copies_only_the_explicit_candidate() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    f.db("message/message_2.db", true, |db| {
        messages(db, 2)?;
        let table = format!("Msg_{:x}", md5::compute(ROOM));
        db.execute(
            &format!("INSERT INTO {table}(local_id,server_id,local_type,sort_seq,real_sender_id,create_time,message_content)
                VALUES(9,999,?1,100,7,120,'<appmsg><title>预算.pdf</title></appmsg>')"),
            [(6_i64 << 32) | 49],
        )?;
        Ok(())
    })?;
    let name = "预算.pdf";
    f.db("message/message_resource.db", true, |db| {
        db.execute_batch(
            "CREATE TABLE ChatName2Id(user_name);
             INSERT INTO ChatName2Id VALUES ('demo@chatroom');
             CREATE TABLE MessageResourceInfo(message_id, chat_id, message_local_id,
                   message_svr_id, message_create_time, packed_info);
             INSERT INTO MessageResourceInfo VALUES(10,1,9,999,120,NULL);
             CREATE TABLE MessageResourceDetail(message_id, size, packed_info);",
        )?;
        let mut packed = vec![0x0a, name.len() as u8 + 2, 0x0a, name.len() as u8];
        packed.extend_from_slice(name.as_bytes());
        db.execute(
            "INSERT INTO MessageResourceDetail VALUES (10,4,?1)",
            [packed],
        )?;
        Ok(())
    })?;
    let source = f.root.join(ACCOUNT).join("msg/file/2026-12").join(name);
    fs::create_dir_all(source.parent().unwrap())?;
    fs::write(&source, b"demo")?;
    f.import()?;
    assert_eq!(
        f.json(&["messages", "search", "--chat", "测试群", "--type", "file",])?["messages"][0]
            ["server_id"],
        999
    );
    let target = [
        "messages",
        "attachments",
        "--chat",
        "测试群",
        "--server-id",
        "999",
    ];
    let report = f.json(&target)?;
    assert_eq!(report["attachment"]["status"], "candidate");
    assert!(report.get("export").is_none());
    let selected = report["attachment"]["files"][0]["relative_path"]
        .as_str()
        .unwrap();
    let output = f.tmp.path().join("交付").join(name);
    let mut export = target.to_vec();
    export.extend(["--file", selected, "--out", output.to_str().unwrap()]);
    let copied = f.json(&export)?;
    assert_eq!(copied["export"]["status"], "candidate");
    assert_eq!(copied["export"]["bytes"], 4);
    assert_eq!(fs::read(&output)?, b"demo");
    fs::write(&output, b"existing")?;
    assert!(!f.run(&export)?.status.success());
    assert_eq!(fs::read(output)?, b"existing");
    assert_eq!(fs::read(source)?, b"demo");
    f.assert_readonly()
}
