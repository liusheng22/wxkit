use super::{contacts, zstd, Fixture, ACCOUNT, KEY};
use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{fs, path::Path};

#[test]
fn official_push_queries_and_exports_local_articles() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    let official = "gh_demo";
    let table = format!("Msg_{:x}", md5::compute(official));
    let push = r#"<msg><appmsg><mmreader><category>
        <item><title>科技周报</title><url>https://mp.weixin.qq.com/s/weekly</url>
            <digest>本周项目进展</digest><pub_time>1700000000</pub_time></item>
        <item><title>团队活动</title><url>https://mp.weixin.qq.com/s/events</url>
            <digest>线下活动摘要</digest></item>
    </category></mmreader></appmsg></msg>"#;
    f.db("message/biz_message_0.db", true, |db| {
        db.execute_batch(&format!(
            "CREATE TABLE Name2Id(user_name);
             INSERT INTO Name2Id VALUES ('{official}');
             CREATE TABLE {table}(create_time INTEGER, message_content BLOB, WCDB_CT_message_content INTEGER);"
        ))?;
        for timestamp in [1700000100i64, 1700000200i64] {
            db.execute(
                &format!("INSERT INTO {table} VALUES (?1, ?2, 4)"),
                params![timestamp, zstd(push)],
            )?;
        }
        Ok(())
    })?;
    f.db("message/biz_message_1.db", false, |db| {
        db.execute_batch("CREATE TABLE Name2Id(user_name);")?;
        Ok(())
    })?;
    f.db("message/biz_message_2.db", true, |db| {
        db.execute_batch(&format!(
            "CREATE TABLE {table}(create_time INTEGER, message_content TEXT);"
        ))?;
        db.execute(
            &format!("INSERT INTO {table} VALUES (?1, ?2)"),
            params![
                1700000000i64,
                push.replace("/s/weekly", "/s/weekly?scene=1")
            ],
        )?;
        Ok(())
    })?;
    f.import()?;

    let result = f.json(&["articles", "list", "--account", "公众号"])?;
    assert_eq!(result["count"], 2);
    assert_eq!(result["shards_read"], 2);
    assert_eq!(
        result["skipped_shards"],
        json!(["message/biz_message_1.db"])
    );
    assert_eq!(result["coverage"]["shards_total"], 3);
    let rows = result["articles"].as_array().unwrap();
    assert!(rows.iter().all(|r| r["received_at"] == 1700000200i64));
    let weekly = rows.iter().find(|r| r["title"] == "科技周报").unwrap();
    assert_eq!(weekly["published_at"], 1700000000i64);
    assert_eq!(weekly["account"], "公众号");
    assert!(rows.iter().find(|r| r["title"] == "团队活动").unwrap()["published_at"].is_null());
    assert_eq!(
        f.json(&[
            "articles",
            "list",
            "--keyword",
            "线下",
            "--since",
            "1700000200"
        ])?["count"],
        1
    );
    assert_eq!(
        f.json(&["articles", "list", "--offset", "1", "--limit", "1"])?["articles"][0],
        rows[1]
    );

    let coverage = f.json(&["articles", "status"])?;
    assert_eq!(coverage["shards_total"], 3);
    assert_eq!(coverage["shards_read"], 2);
    assert_eq!(coverage["oldest_received_at"], 1700000000i64);
    assert_eq!(coverage["newest_received_at"], 1700000200i64);
    let shards = coverage["shards"].as_array().unwrap();
    let unreadable = shards
        .iter()
        .find(|shard| shard["path"] == "message/biz_message_1.db")
        .unwrap();
    assert_eq!(unreadable["status"], "missing-key");
    assert!(unreadable["reason"].as_str().is_some());
    let read = shards
        .iter()
        .find(|shard| shard["path"] == "message/biz_message_0.db")
        .unwrap();
    assert_eq!(read["status"], "readable");
    assert_eq!(read["rows_scanned"], 2);
    assert_eq!(read["articles_parsed"], 4);
    assert_eq!(read["stopped_early"], false);

    let accounts = f.json(&["articles", "accounts", "--account", "公众号"])?;
    assert_eq!(accounts["total_accounts"], 1);
    assert_eq!(accounts["accounts_with_pushes"], 1);
    assert_eq!(accounts["accounts"][0]["account_username"], "gh_demo");
    assert_eq!(accounts["accounts"][0]["article_count"], 2);
    assert_eq!(accounts["accounts"][0]["oldest_received_at"], 1700000000i64);
    assert_eq!(accounts["accounts"][0]["newest_received_at"], 1700000200i64);
    assert_eq!(accounts["coverage"]["shards_read"], 2);
    let page = f.json(&["articles", "accounts", "--offset", "1", "--limit", "1"])?;
    assert_eq!(page["accounts"], json!([]));
    assert_eq!(page["accounts_with_pushes"], 1);
    let after_last_push = f.json(&["articles", "accounts", "--since", "1700000201"])?;
    assert_eq!(after_last_push["total_accounts"], 1);
    assert_eq!(after_last_push["accounts_with_pushes"], 0);

    let out = f.tmp.path().join("articles.jsonl");
    let export = f.json(&[
        "articles",
        "export",
        "--format",
        "jsonl",
        "--keyword",
        "进展",
        "--out",
        out.to_str().unwrap(),
    ])?;
    assert_eq!(export["count"], 1);
    let record: Value = serde_json::from_str(fs::read_to_string(&out)?.trim())?;
    assert_eq!(record["url"], "https://mp.weixin.qq.com/s/weekly");
    let protected = f.root.join(ACCOUNT).join("report.jsonl");
    assert!(!f
        .run(&[
            "articles",
            "export",
            "--format",
            "jsonl",
            "--out",
            protected.to_str().unwrap()
        ])?
        .status
        .success());
    assert!(!protected.exists());
    f.assert_readonly()
}

#[test]
fn new_pushes_page_and_retry_unreadable_shards_without_losing_equal_times() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    let table = format!("Msg_{:x}", md5::compute("gh_demo"));
    let create = |db: &Connection| {
        db.execute_batch(&format!(
            "CREATE TABLE {table}(create_time INTEGER, message_content TEXT)"
        ))
    };
    let push = |db: &Connection, title: &str, time: i64| {
        let xml = format!(
            "<msg><appmsg><mmreader><category><item><title>{title}</title>\
             <url>https://mp.weixin.qq.com/s/{title}</url></item></category></mmreader></appmsg></msg>"
        );
        db.execute(
            &format!("INSERT INTO {table} VALUES (?1, ?2)"),
            params![time, xml],
        )
    };
    let unlocked = f
        .root
        .join(ACCOUNT)
        .join("db_storage/message/biz_message_0.db");
    fs::create_dir_all(unlocked.parent().unwrap())?;
    {
        let db = Connection::open(&unlocked)?;
        create(&db)?;
        push(&db, "alpha", 200)?;
        push(&db, "beta", 200)?;
    }
    let locked = "message/biz_message_1.db";
    f.db(locked, false, |db| {
        create(db)?;
        push(db, "alpha", 200)?;
        push(db, "older", 100)?;
        Ok(())
    })?;
    f.import()?;

    let peek = f.json(&["articles", "new", "--limit", "1", "--peek"])?;
    assert_eq!(peek["peek"], true);
    assert_eq!(peek["has_more"], true);
    assert_eq!(peek["coverage"]["skipped_shards"], json!([locked]));
    assert_eq!(
        f.json(&["articles", "new", "--limit", "1", "--peek"])?["articles"],
        peek["articles"]
    );
    let first = f.json(&["articles", "new", "--limit", "1"])?;
    assert_eq!(first["articles"], peek["articles"]);
    let second = f.json(&["articles", "new", "--limit", "1"])?;
    assert_eq!(second["articles"].as_array().unwrap().len(), 1);
    assert_eq!(second["has_more"], false);
    assert_ne!(second["articles"], first["articles"]);

    {
        let db = Connection::open(&unlocked)?;
        push(&db, "gamma", 200)?;
    }
    f.originals.insert(unlocked.clone(), fs::read(unlocked)?);
    let same_time = f.json(&["articles", "new"])?;
    assert_eq!(same_time["articles"].as_array().unwrap().len(), 1);
    assert_eq!(same_time["articles"][0]["title"], "gamma");

    let article_keys = f.tmp.path().join("article-keys.tsv");
    fs::write(
        &article_keys,
        format!("{locked}\traw\t{}\n", hex::encode(KEY)),
    )?;
    let sync = f.json(&[
        "keys",
        "sync",
        "--scope",
        "articles",
        "--from",
        article_keys.to_str().unwrap(),
    ])?;
    assert_eq!(sync[0]["selected"], 3);
    assert_eq!(sync[0]["captured"], 1);
    assert_eq!(sync[0]["pending"], 0);
    let retried = f.json(&["articles", "new"])?;
    assert_eq!(retried["coverage"]["shards_read"], 2);
    assert_eq!(retried["coverage"]["skipped_shards"], json!([]));
    assert_eq!(retried["articles"].as_array().unwrap().len(), 1);
    assert_eq!(retried["articles"][0]["title"], "older");
    assert_eq!(f.json(&["articles", "new"])?["articles"], json!([]));
    f.assert_readonly()
}

#[test]
fn article_scope_reuses_an_existing_valid_key_for_multiple_shards() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    let table = format!("Msg_{:x}", md5::compute("gh_demo"));
    for (shard, title) in ["first", "second"].into_iter().enumerate() {
        f.db(&format!("message/biz_message_{shard}.db"), false, |db| {
            db.execute_batch(&format!(
                "CREATE TABLE {table}(create_time INTEGER, message_content TEXT)"
            ))?;
            let payload = format!(
                "<msg><appmsg><mmreader><category><item><title>{title}</title>\
                 <url>https://mp.weixin.qq.com/s/{title}</url></item></category></mmreader></appmsg></msg>"
            );
            db.execute(&format!("INSERT INTO {table} VALUES (200, ?1)"), [payload])?;
            Ok(())
        })?;
    }
    let nonexistent_client = f.tmp.path().join("missing-client");
    let reuse = [
        "--wechat-bin",
        nonexistent_client.to_str().unwrap(),
        "keys",
        "sync",
        "--scope",
        "articles",
        "--reuse-local",
    ];

    let empty = f.run(&reuse)?;
    assert!(!empty.status.success());
    let no_matches: Value = serde_json::from_slice(&empty.stdout)?;
    assert_eq!(no_matches[0]["selected"], 3);
    assert_eq!(no_matches[0]["captured"], 0);
    assert_eq!(no_matches[0]["pending"], 3);
    assert!(no_matches[0]["log_file"].is_null());
    assert_eq!(f.json(&["articles", "status"])?["shards_read"], 0);

    f.import()?;
    let sync = f.json(&reuse)?;
    assert_eq!(sync[0]["selected"], 3);
    assert_eq!(sync[0]["captured"], 2);
    assert_eq!(sync[0]["pending"], 0);
    assert!(sync[0]["log_file"].is_null());
    let articles = f.json(&["articles", "list", "--account", "公众号"])?;
    assert_eq!(articles["shards_read"], 2);
    assert_eq!(articles["skipped_shards"], json!([]));
    let mut titles: Vec<_> = articles["articles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|article| article["title"].as_str().unwrap())
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, ["first", "second"]);
    f.assert_readonly()
}

#[test]
fn saved_article_import_preserves_local_images_and_searchable_text() -> Result<()> {
    let f = Fixture::new()?;
    let html = f.tmp.path().join("Saved Article.html");
    let resources = f.tmp.path().join("Saved Article_files");
    fs::create_dir(&resources)?;
    let image = hex::decode(concat!(
        "89504e470d0a1a0a0000000d4948445200000001000000010804000000b51c0c02",
        "0000000b4944415478da6364f80f00010501012718e3660000000049454e44ae426082"
    ))?;
    fs::write(resources.join("figure.png"), &image)?;
    fs::write(f.tmp.path().join("outside.png"), &image)?;
    fs::write(
        &html,
        r#"<!doctype html><h1 id="activity-name">浏览器保存的文章</h1>
        <div id="js_content"><p>只能在正文中匹配的短语</p>
        <img src="./Saved%20Article_files/figure.png" alt="随网页保存">
        <img data-src="https://mmbiz.qpic.cn/remote_fixture" alt="仅远程图片">
        <img src="./Saved%20Article_files/%2e%2e%2foutside.png" alt="目录外图片">
        </div>"#,
    )?;

    let source = "https://mp.weixin.qq.com/s/saved_article";
    let result = f.json(&[
        "articles",
        "import-html",
        "--file",
        html.to_str().unwrap(),
        "--url",
        source,
    ])?;
    assert_eq!(result["title"], "浏览器保存的文章");
    assert_eq!(result["source_url"], source);
    assert_eq!(result["coverage"]["downloaded_images"], 1);
    assert_eq!(
        result["coverage"]["missing_images"],
        json!(["https://mmbiz.qpic.cn/remote_fixture"])
    );
    let archive = Path::new(result["path"].as_str().unwrap());
    let images = fs::read_dir(archive.join("images"))?.collect::<std::io::Result<Vec<_>>>()?;
    assert_eq!(images.len(), 1);
    assert_eq!(fs::read(images[0].path())?, image);
    let name = images[0].file_name();
    let local_reference = format!("src=\"images/{}\"", name.to_str().unwrap());
    for file in ["article.html", "article.md"] {
        let body = fs::read_to_string(archive.join(file))?;
        assert!(body.contains("只能在正文中匹配的短语"));
        assert!(body.contains(&local_reference));
        assert!(body.contains("［图片未归档］仅远程图片"));
        assert!(!body.contains("src=\"https:"));
    }
    let matches = f.json(&["articles", "search", "只能在正文中匹配的短语"])?;
    assert_eq!(matches["count"], 1);
    assert_eq!(matches["articles"][0]["id"], result["id"]);
    Ok(())
}
