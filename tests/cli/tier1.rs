use super::{contacts, messages, zstd, Fixture, ROOM};
use anyhow::Result;
use rusqlite::params;
use serde_json::{json, Value};
use std::fs;

#[test]
fn labels_and_announcements() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, |db| {
        contacts(db)?;
        db.execute_batch("CREATE TABLE contact_label(label_id_ INTEGER PRIMARY KEY,label_name_ TEXT,sort_order_ INTEGER);
            INSERT INTO contact_label VALUES(1,'Team',2),(5,'家人',1),(12,'未使用',3);
            UPDATE contact SET extra_buffer=x'0801f20105312c352c31' WHERE username='wxid_friend';
            UPDATE contact SET extra_buffer=x'f2010131' WHERE username='demo@chatroom';
            UPDATE contact SET extra_buffer=x'f201fa' WHERE username='gh_demo';
            CREATE TABLE chat_room_info_detail(room_id_,username_,announcement_,announcement_editor_,announcement_publish_time_,chat_room_status_,xml_announcement_,ext_buffer_);
            INSERT INTO chat_room_info_detail VALUES(1,'demo@chatroom','周五开会','wxid_friend',20,0,NULL,NULL),
            (2,'old@chatroom','旧公告','wxid_old',10,0,NULL,NULL),(3,'empty@chatroom','','',30,0,NULL,NULL);")?;
        Ok(())
    })?;
    f.import()?;
    let labels = f.json(&["contacts", "labels"])?;
    assert_eq!(
        labels,
        json!([
            {"label_id":5,"name":"家人","sort_order":1,"contact_count":1},
            {"label_id":1,"name":"Team","sort_order":2,"contact_count":2},
            {"label_id":12,"name":"未使用","sort_order":3,"contact_count":0}
        ])
    );
    for label in ["1", "tEaM"] {
        let list = f.json(&["contacts", "list", "--kind", "person", "--label", label])?;
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["labels"], json!(["Team", "家人"]));
    }
    assert_eq!(f.json(&["contacts", "list", "--label", "Tea"])?, json!([]));
    let latest = f.json(&["contacts", "announcement", "--limit", "1"])?;
    let single = f.json(&["contacts", "announcement", "--chat", "测试群"])?;
    assert_eq!(
        single,
        json!({"username":ROOM,"display_name":"测试群","editor_username":"wxid_friend","editor_name":"朋友","publish_time":20,"announcement":"周五开会"})
    );
    assert_eq!(latest, json!([single]));
    assert_eq!(
        f.json(&["contacts", "announcement"])?
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        f.json(&["contacts", "announcement", "--chat", "empty@chatroom"])?["announcement"],
        ""
    );
    f.assert_readonly()
}

fn chat_fixture() -> Result<Fixture> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    f.db("session/session.db",true,|db|{
        db.execute_batch("CREATE TABLE SessionTable(username,unread_count,is_hidden,summary,last_timestamp,sort_timestamp);
            INSERT INTO SessionTable VALUES('demo@chatroom',3,0,'群摘要',104,99),
            ('wxid_friend',1,0,'私聊',102,105),('gh_demo',9,1,'折叠',110,110),('old',0,0,'旧消息',98,120);")?;
        Ok(())
    })?;
    for (shard, key) in [(2, true), (10, true), (11, false)] {
        f.db(&format!("message/message_{shard}.db"), key, |db| {
            messages(db, shard)
        })?;
    }
    f.db("message/message_fts.db", false, |db| messages(db, 2))?;
    f.import()?;
    Ok(f)
}

#[test]
fn unread_separates_notification_states_before_limit() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, |db| {
        contacts(db)?;
        db.execute_batch(
            "UPDATE contact SET chat_room_notify=0 WHERE username='demo@chatroom';
             UPDATE contact SET flag=3 WHERE username='wxid_friend';",
        )?;
        Ok(())
    })?;
    f.db("session/session.db", true, |db| {
        db.execute_batch(
            "CREATE TABLE SessionTable(username,unread_count,is_hidden,summary,last_timestamp,sort_timestamp);
             INSERT INTO SessionTable VALUES
                 ('demo@chatroom',100,0,'',104,104),
                 ('wxid_friend',2,0,'',102,102),
                 ('missing@chatroom',3,0,'',101,101),
                 ('@placeholder_foldgroup',90,0,'',100,100),
                 ('brandsessionholder',4,0,'',99,99);",
        )?;
        Ok(())
    })?;
    f.import()?;
    let base = ["unread", "--messages-per-chat", "0", "--limit", "1"];
    let query = |layout, scope| -> Result<Value> {
        let mut args = base.to_vec();
        args.extend(["--notification-layout", layout, "--scope", scope]);
        f.json(&args)
    };
    let mac = query("macos", "unmuted")?;
    assert_eq!(mac["total_unread_messages"], 2);
    assert_eq!(mac["chats"][0]["username"], "wxid_friend");
    assert_eq!(mac["unread_by_notification"]["muted"]["messages"], 100);
    assert_eq!(mac["unread_by_notification"]["aggregate"]["messages"], 94);
    assert_eq!(mac["unread_by_notification"]["unknown"]["messages"], 3);
    assert_eq!(mac["skipped_shards"], json!([]));
    assert_eq!(mac["chats"][0]["messages_basis"], "not_requested");
    assert_eq!(query("windows", "unknown")?["total_unread_messages"], 103);
    assert_eq!(
        query("windows-one-muted", "unmuted")?["total_unread_messages"],
        102
    );
    assert_eq!(
        query("windows-zero-muted", "muted")?["total_unread_messages"],
        100
    );
    assert_eq!(query("unknown", "unknown")?["total_unread_messages"], 105);
    f.assert_readonly()
}

#[test]
fn unread_and_incremental_messages() -> Result<()> {
    let f = chat_fixture()?;
    let unread = f.json(&["unread", "--limit", "1"])?;
    assert_eq!(unread["total_unread_chats"], 2);
    assert_eq!(unread["total_unread_messages"], 4);
    assert_eq!(unread["skipped_shards"], json!(["message/message_11.db"]));
    assert_eq!(unread["chats"].as_array().unwrap().len(), 1);
    let peer = &unread["chats"][0];
    assert_eq!(peer["display_name"], "朋友");
    assert_eq!(peer["messages"].as_array().unwrap().len(), 1);
    assert!(peer["messages"][0].get("raw").is_none());
    let hidden = f.json(&[
        "unread",
        "--messages-per-chat",
        "1",
        "--include-hidden",
        "--raw",
    ])?;
    assert_eq!(hidden["total_unread_messages"], 13);
    assert_eq!(hidden["chats"][0]["username"], "gh_demo");
    let group = &hidden["chats"][2];
    assert_eq!(group["summary"], "群摘要");
    assert_eq!(group["messages"].as_array().unwrap().len(), 1);
    assert_eq!(group["messages"][0]["create_time"], 104);
    assert!(group["messages"][0]["raw"]
        .as_str()
        .unwrap()
        .contains("refermsg"));
    let new = f.json(&[
        "new-messages",
        "--since",
        "1970-01-01T00:01:42Z",
        "--hours",
        "0",
    ])?;
    assert_eq!(new["since"], 102);
    assert_eq!(new["total_chats"], 2);
    assert_eq!(new["total_messages"], 4);
    assert_eq!(new["chats"][0]["username"], ROOM);
    assert_eq!(new["chats"][0]["message_count"], 3);
    let rows = new["chats"][0]["messages"].as_array().unwrap();
    assert_eq!(
        rows.iter().map(|m| &m["create_time"]).collect::<Vec<_>>(),
        vec![102, 103, 104]
    );
    assert_eq!(new["skipped_shards"], unread["skipped_shards"]);
    let limited = f.json(&[
        "new-messages",
        "--since",
        "102",
        "--include-hidden",
        "--limit-chats",
        "2",
        "--messages-per-chat",
        "1",
        "--raw",
    ])?;
    assert_eq!(limited["total_chats"], 2);
    assert_eq!(limited["total_messages"], 1);
    assert_eq!(limited["chats"][1]["messages"][0]["server_id"], 104);
    assert!(limited["chats"][1]["messages"][0]["raw"].is_string());
    let start = time::OffsetDateTime::now_utc().unix_timestamp() - 86_400;
    let default = f.json(&["new-messages"])?;
    assert!(
        (start..=time::OffsetDateTime::now_utc().unix_timestamp() - 86_400)
            .contains(&default["since"].as_i64().unwrap())
    );
    assert_eq!(default["total_chats"], 0);
    f.assert_readonly()
}

#[test]
fn global_and_group_statistics() -> Result<()> {
    let f = chat_fixture()?;
    let all = f.json(&["stats", "--top", "1"])?;
    assert_eq!(all["total_messages"], 6);
    assert_eq!(all["sent_messages"], 2);
    assert_eq!(all["received_messages"], 4);
    assert_eq!(all["active_chats"], 2);
    assert_eq!(
        all["top_chats"],
        json!([{"username":ROOM,"display_name":"测试群","is_group":true,"count":5,"sent_count":2,"received_count":3}])
    );
    assert_eq!(all["by_type"], json!({"text":4,"link":1,"quote":1}));
    let mut hours = [0; 24];
    hours[0] = 6;
    assert_eq!(all["by_hour"], json!(hours));
    assert_eq!(all["skipped_shards"], json!(["message/message_11.db"]));
    let room = f.json(&[
        "stats",
        "--chat",
        "测试群",
        "--since",
        "102",
        "--until",
        "104",
    ])?;
    assert_eq!(room["chat_username"], ROOM);
    assert_eq!(room["chat_name"], "测试群");
    assert_eq!(room["is_group"], true);
    assert_eq!(room["total_messages"], 4);
    assert_eq!(room["sent_messages"], 1);
    assert_eq!(
        room["top_senders"],
        json!([
            {"sender_username":"wxid_friend","sender_name":"朋友","is_self":false,"count":3},
            {"sender_username":"wxid_self","sender_name":"wxid_self","is_self":true,"count":1}
        ])
    );
    let empty = f.json(&["stats", "--since", "105"])?;
    assert_eq!(empty["active_chats"], 0);
    assert_eq!(empty["top_chats"], json!([]));
    f.assert_readonly()
}

#[test]
fn feed_limits_apply_after_session_filtering() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("session/session.db",true,|db| {
        db.execute_batch("CREATE TABLE SessionTable(username,unread_count,is_hidden,summary,last_timestamp,sort_timestamp);
            INSERT INTO SessionTable VALUES('demo@chatroom',150,0,'',500,500);
            WITH RECURSIVE ids(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i<110)
            INSERT INTO SessionTable SELECT 'wxid_'||i,1,0,'',i,i FROM ids;")?;
        Ok(())
    })?;
    f.db("message/message_2.db",true,|db|{
        messages(db,2)?;
        let table = format!("Msg_{:x}",md5::compute(ROOM));
        db.execute_batch(&format!("WITH RECURSIVE ids(i) AS (VALUES(200) UNION ALL SELECT i+1 FROM ids WHERE i<349)
            INSERT INTO {table}(local_id,server_id,sort_seq,create_time,local_type,message_content) SELECT i,i,i,i,1,'文本' FROM ids"))?;
        Ok(())
    })?;
    f.import()?;
    let unread = f.json(&["unread", "--limit", "999", "--messages-per-chat", "999"])?;
    assert_eq!(unread["total_unread_chats"], 111);
    assert_eq!(unread["chats"].as_array().unwrap().len(), 100);
    assert_eq!(unread["chats"][0]["messages"].as_array().unwrap().len(), 20);
    assert_eq!(unread["chats"][0]["messages"][0]["create_time"], 330);
    let new = f.json(&[
        "new-messages",
        "--since",
        "0",
        "--limit-chats",
        "999",
        "--messages-per-chat",
        "999",
    ])?;
    assert_eq!(new["total_chats"], 100);
    assert_eq!(new["chats"][0]["message_count"], 100);
    assert_eq!(new["chats"][0]["messages"][0]["create_time"], 250);
    f.assert_readonly()
}

#[test]
fn favorites_compatible_schemas_and_protected_exports() -> Result<()> {
    for (legacy, has_tags) in [(false, true), (true, true), (true, false)] {
        let mut f = Fixture::new()?;
        f.db("contact/contact.db", true, contacts)?;
        let xml = "<favitem><pagetitle><![CDATA[季度 <报告>]]></pagetitle><desc>Needle &amp; 内容</desc><url>https://mp.weixin.qq.com/s/example</url><sourcename>周刊</sourcename><fromnickname>投稿人</fromnickname></favitem>";
        f.db("favorite/favorite.db",true,|db| {
            let cols = if legacy {"localId,type,createTime,xmlBuf,fromUsr,realChatName"} else {"local_id,type,update_time,content,fromusr,realchatname"};
            let tags = match (has_tags,legacy) { (false,_) => "", (true,true) => ",tagNames", (true,false) => ",tag_names" };
            db.execute_batch(&format!("CREATE TABLE fav_db_item({cols}{tags});
                INSERT INTO fav_db_item({cols}) VALUES(1,1,101,'旧文本','wxid_friend',NULL),(3,8,103,'<datatitle>附件</datatitle>',NULL,NULL);"))?;
            db.execute(&format!("INSERT INTO fav_db_item({cols}) VALUES(2,5,102,?,'unknown','demo@chatroom')"),params![zstd(xml)])?;
            if has_tags {
                db.execute_batch(&format!("UPDATE fav_db_item SET {}='重要,稍后' WHERE type=5",tags.trim_start_matches(',')))?;
            }
            Ok(())
        })?;
        let missing = f.run(&["favorites", "list"])?;
        assert!(!missing.status.success());
        let error = String::from_utf8(missing.stderr)?;
        assert!(error.contains("wxkit keys sync --scope favorite") && error.contains("收藏”页面"));
        f.import()?;
        assert_eq!(f.json(&["accounts"])?[0]["categories"]["favorite"], 1);
        let dbs = f.json(&["db", "list", "--scope", "favorite"])?;
        assert_eq!(dbs.as_array().unwrap().len(), 1);
        assert_eq!(dbs[0]["rel_path"], "favorite/favorite.db");
        assert_eq!(dbs[0]["status"], "valid");
        let page = f.json(&["favorites", "list", "--limit", "1", "--offset", "1"])?;
        let article = &page[0];
        assert_eq!(article["fav_type"], "article");
        assert_eq!(article["title"], "季度 <报告>");
        assert_eq!(article["summary"], "Needle & 内容");
        assert_eq!(article["from_name"], "投稿人");
        assert_eq!(article["source_name"], "周刊");
        assert_eq!(article["chat_name"], "测试群");
        assert_eq!(
            article["tags"],
            if has_tags {
                json!(["重要", "稍后"])
            } else {
                json!([])
            }
        );
        assert!(article.get("raw_xml").is_none());
        assert_eq!(
            page,
            f.json(&[
                "favorites",
                "list",
                "--kind",
                "article",
                "--since",
                "102",
                "--until",
                "102"
            ])?
        );
        assert_eq!(
            f.json(&["favorites", "search", "nEeDle", "--raw"])?[0]["raw_xml"],
            xml
        );
        assert_eq!(f.json(&["favorites", "search", "missing"])?, json!([]));
        assert_eq!(
            f.json(&["favorites", "list", "--kind", "file"])?[0]["title"],
            "附件"
        );
        assert_eq!(
            f.json(&["favorites", "list", "--kind", "text"])?[0]["from_name"],
            "朋友"
        );
        for format in ["jsonl", "md"] {
            let out = f.tmp.path().join(format!("export/items.{format}"));
            let run = |path: &std::path::Path| {
                f.run(&[
                    "favorites",
                    "export",
                    "--format",
                    format,
                    "--out",
                    path.to_str().unwrap(),
                    "--since",
                    "101",
                    "--until",
                    "102",
                    "--kind",
                    "article",
                    "--limit",
                    "1",
                    "--raw",
                ])
            };
            assert_eq!(super::json(run(&out)?)[0]["count"], 1);
            let contents = fs::read_to_string(out)?;
            if format == "md" {
                assert!(contents.contains("## 季度 <报告>") && contents.contains(xml));
            } else {
                assert_eq!(contents.lines().count(), 1);
                let value: Value = serde_json::from_str(&contents)?;
                assert_eq!(value["raw_xml"], xml);
                assert_eq!(value["local_id"], 2);
            }
            let forbidden = f.root.join("new/nested/out");
            assert!(!run(&forbidden)?.status.success());
            assert!(!f.root.join("new").exists());
        }
        f.assert_readonly()?;
    }
    Ok(())
}
