use super::{args, json, run};
#[path = "articles.rs"]
mod articles;
#[path = "message_workflow.rs"]
mod message_workflow;
#[path = "tier1.rs"]
mod tier1;
use aes::Aes256;
use anyhow::Result;
use cbc::cipher::{block_padding::NoPadding, BlockEncryptMut, KeyIvInit};
use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac_array;
use rusqlite::{ffi, params, Connection};
use serde_json::Value;
use sha2::Sha512;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Output,
};

const ACCOUNT: &str = "wxid_self_0cbe";
const ROOM: &str = "demo@chatroom";
const KEY: [u8; 32] = [0xa6; 32];

struct Fixture {
    tmp: tempfile::TempDir,
    root: PathBuf,
    user: PathBuf,
    originals: BTreeMap<PathBuf, Vec<u8>>,
    keys: String,
}

impl Fixture {
    fn new() -> Result<Self> {
        let tmp = tempfile::tempdir()?;
        Ok(Self {
            root: tmp.path().join("xwechat_files"),
            user: tmp.path().join("home"),
            tmp,
            originals: BTreeMap::new(),
            keys: String::new(),
        })
    }

    fn db(
        &mut self,
        rel: &str,
        with_key: bool,
        build: impl FnOnce(&Connection) -> Result<()>,
    ) -> Result<()> {
        let plain = self.tmp.path().join("fixture.sqlite");
        let db = Connection::open(&plain)?;
        let mut reserve = 80i32;
        // 新建空库在首页分配前设置 SQLCipher 4 的每页保留区。
        let rc = unsafe {
            ffi::sqlite3_file_control(
                db.handle(),
                c"main".as_ptr(),
                ffi::SQLITE_FCNTL_RESERVE_BYTES,
                (&mut reserve as *mut i32).cast(),
            )
        };
        assert_eq!(rc, ffi::SQLITE_OK);
        db.execute_batch("PRAGMA page_size=4096;")?;
        build(&db)?;
        drop(db);
        let mut bytes = fs::read(&plain)?;
        fs::remove_file(plain)?;
        assert_eq!(bytes[20], 80);
        let salt_byte = self.originals.len() as u8 + 1;
        let mac_key = pbkdf2_hmac_array::<Sha512, 32>(&KEY, &[salt_byte ^ 0x3a; 16], 2);
        for (i, page) in bytes.as_chunks_mut::<4096>().0.iter_mut().enumerate() {
            let start = if i == 0 {
                page[..16].fill(salt_byte);
                16
            } else {
                0
            };
            let iv = [i as u8; 16];
            let data = &mut page[start..4016];
            cbc::Encryptor::<Aes256>::new(&KEY.into(), &iv.into())
                .encrypt_padded_mut::<NoPadding>(data, data.len())
                .unwrap();
            page[4016..4032].copy_from_slice(&iv);
            let mut mac = Hmac::<Sha512>::new_from_slice(&mac_key)?;
            mac.update(&page[start..4032]);
            mac.update(&(i as u32 + 1).to_le_bytes());
            page[4032..].copy_from_slice(&mac.finalize().into_bytes());
        }
        let path = self.root.join(ACCOUNT).join("db_storage").join(rel);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, &bytes)?;
        self.originals.insert(path, bytes);
        if with_key {
            self.keys
                .push_str(&format!("{rel}\traw\t{}\n", hex::encode(KEY)));
        }
        Ok(())
    }

    fn import(&self) -> Result<()> {
        let path = self.tmp.path().join("keys.tsv");
        fs::write(&path, &self.keys)?;
        for line in self.keys.lines() {
            self.json(&[
                "keys",
                "sync",
                "--db",
                line.split('\t').next().unwrap(),
                "--from",
                path.to_str().unwrap(),
            ])?;
        }
        Ok(())
    }
    fn run(&self, cmd: &[&str]) -> Result<Output> {
        let mut options = args(&["--wxid", ACCOUNT]);
        options.extend(args(cmd));
        let result = run(&self.root, &self.user, &options)?;
        for bytes in [&result.stdout, &result.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains(&hex::encode(KEY)));
        }
        Ok(result)
    }
    fn json(&self, cmd: &[&str]) -> Result<Value> {
        Ok(json(self.run(cmd)?))
    }
    fn assert_readonly(&self) -> Result<()> {
        for (file, bytes) in &self.originals {
            assert!(fs::read(file)? == *bytes);
        }
        Ok(())
    }
}

fn zstd(text: &str) -> Vec<u8> {
    use ruzstd::encoding::{compress_to_vec, CompressionLevel};
    compress_to_vec(text.as_bytes(), CompressionLevel::Fastest)
}

fn contacts(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TABLE contact(id,username,local_type,alias,encrypt_username,flag,delete_flag,verify_flag,remark,
        remark_quan_pin,remark_pin_yin_initial,nick_name,pin_yin_initial,quan_pin,big_head_url,small_head_url,
        head_img_md5,chat_room_notify,is_in_chat_room,description,extra_buffer,chat_room_type);
        CREATE TABLE stranger AS SELECT * FROM contact;
        INSERT INTO contact(username,local_type,remark,nick_name,alias,remark_quan_pin) VALUES
        ('wxid_friend',1,'朋友','小李','Alice','XiaoLi'),('demo@chatroom',1,'测试群',NULL,NULL,NULL),
        ('filehelper',1,NULL,NULL,NULL,NULL),('gh_demo',1,NULL,'公众号',NULL,NULL);
        INSERT INTO stranger(username,nick_name,alias) VALUES ('wxid_friend','重复',NULL),('stranger_id',NULL,'陌生人');
        CREATE TABLE chat_room(id, username, owner, ext_buffer);
        INSERT INTO chat_room VALUES(77,'demo@chatroom',NULL,NULL);
        CREATE TABLE name2id(username);
        INSERT INTO name2id(rowid,username) VALUES(19,'wxid_friend'),(80,'wxid_self');
        CREATE TABLE chatroom_member(room_id,member_id);
        INSERT INTO chatroom_member VALUES (77,80),(77,19),(77,19),(78,19);")?;
    Ok(())
}

#[test]
fn contacts_and_sessions_from_encrypted_snapshots() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    f.db("session/session.db",true,|db| {
        db.execute_batch("CREATE TABLE SessionTable(username,type,unread_count,is_hidden,summary,draft,status,last_timestamp,
            sort_timestamp,last_msg_locald_id,last_msg_type,last_msg_sub_type,last_msg_sender,last_sender_display_name,last_msg_ext_type);
            CREATE TABLE SessionNoContactInfoTable(username,session_title);
            INSERT INTO SessionNoContactInfoTable VALUES('external','临时标题'),('wxid_friend','次选标题');
            INSERT INTO SessionTable(username,is_hidden,last_timestamp,sort_timestamp) VALUES('external',0,90,91),('gh_demo',1,95,99);
            WITH RECURSIVE nums(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM nums WHERE i<204)
            INSERT INTO SessionTable(username,is_hidden,last_timestamp,sort_timestamp) SELECT 'wxid_'||i,1,i,0 FROM nums;")?;
        db.execute("INSERT INTO SessionTable(username,is_hidden,last_timestamp,sort_timestamp,unread_count,summary) VALUES('wxid_friend',0,93,91,3,?)",[zstd("压缩摘要")])?;
        Ok(())
    })?;
    f.import()?;
    let contacts = f.json(&["contacts", "list"])?;
    assert_eq!(contacts.as_array().unwrap().len(), 5);
    assert_eq!(
        f.json(&["contacts", "list", "--kind", "group"])?[0]["member_count"],
        2
    );
    for q in ["alice", "XIAOL", "朋友", "小李"] {
        assert_eq!(
            f.json(&["contacts", "search", q])?[0]["display_name"],
            "朋友"
        );
    }
    assert_eq!(
        f.json(&["contacts", "search", "stranger", "--limit", "1"])?[0]["display_name"],
        "陌生人"
    );
    let members = f.json(&["contacts", "members", "--chat", "测试群"])?;
    assert_eq!(members[0]["display_name"], "朋友");
    assert_eq!(members[1]["display_name"], "wxid_self");
    let sessions = f.json(&["sessions", "list"])?;
    assert_eq!(sessions.as_array().unwrap().len(), 2);
    assert_eq!(sessions[0]["display_name"], "朋友");
    assert_eq!(sessions[0]["summary"], "压缩摘要");
    assert_eq!(sessions[0]["unread_count"], 3);
    assert_eq!(sessions[1]["display_name"], "临时标题");
    assert_eq!(
        f.json(&["sessions", "list", "--include-hidden", "--limit", "1"])?[0]["is_hidden"],
        true
    );
    let page = f.json(&[
        "sessions",
        "list",
        "--include-hidden",
        "--offset",
        "3",
        "--limit",
        "205",
    ])?;
    assert_eq!(page.as_array().unwrap().len(), 200);
    assert_eq!(page[0]["last_timestamp"], 204);
    assert_eq!(page[199]["last_timestamp"], 5);
    f.assert_readonly()
}

fn messages(db: &Connection, shard: u8) -> Result<()> {
    let room = format!("Msg_{:x}", md5::compute(ROOM));
    let peer = format!("Msg_{:x}", md5::compute("wxid_friend"));
    db.execute_batch(&format!("CREATE TABLE Name2Id(user_name,is_session);
        INSERT INTO Name2Id(rowid,user_name,is_session) VALUES(7,'wxid_friend',1),(21,'wxid_self',0),(29,'demo@chatroom',1);
        CREATE TABLE {room}(local_id,server_id,local_type,sort_seq,real_sender_id,create_time,status,upload_status,
        download_status,server_seq,origin_source,source,message_content,compress_content,packed_info_data,WCDB_CT_message_content,WCDB_CT_source);
        CREATE TABLE {peer} AS SELECT * FROM {room};"))?;
    let insert = format!(
        "INSERT INTO {room}(local_id,server_id,local_type,sort_seq,real_sender_id,create_time,
        message_content,compress_content,WCDB_CT_message_content) VALUES(?,?,?,?,?,?,?,?,?)"
    );
    db.execute(
        &insert,
        params![
            1,
            101,
            1,
            4,
            21,
            100,
            zstd("wxid_self:\nNeedle 一"),
            None::<String>,
            4
        ],
    )?;
    db.execute(
        &insert,
        params![2, 0, 1, 7, 999, 102, "", zstd("wxid_friend:\nNeedle 二"), 0],
    )?;
    if shard == 2 {
        let xml = "<msg><appmsg><title>Needle 链接</title><des>描述</des><url>https://example.invalid/?a=1&amp;b=2</url></appmsg></msg>";
        db.execute(
            &insert,
            params![
                3,
                103,
                (5_i64 << 32) | 49,
                8,
                7,
                103,
                xml,
                None::<String>,
                0
            ],
        )?;
        db.execute(&format!("INSERT INTO {peer}(local_id,server_id,local_type,sort_seq,real_sender_id,create_time,message_content)
            VALUES(2,0,1,7,7,102,'Needle 私聊')"),[])?;
    } else {
        let xml = "<msg><appmsg><title><![CDATA[回复]]></title><refermsg><displayname>小李</displayname><content>引用原文</content></refermsg></appmsg></msg>";
        db.execute(
            &insert,
            params![
                4,
                104,
                (57_i64 << 32) | 49,
                9,
                21,
                104,
                xml,
                None::<String>,
                0
            ],
        )?;
        // 相同 server_id 的本地编号可因分片而异。
        db.execute(
            &format!("UPDATE {room} SET local_id=8 WHERE server_id=101"),
            [],
        )?;
    }
    Ok(())
}

#[test]
fn merged_messages_search_paging_and_exports() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    for (shard, with_key) in [(2, true), (10, true), (11, false)] {
        f.db(&format!("message/message_{shard}.db"), with_key, |db| {
            messages(db, shard)
        })?;
    }
    f.import()?;
    let list = f.run(&["messages", "list", "--chat", "测试群"])?;
    assert!(String::from_utf8_lossy(&list.stderr).contains("message_11.db"));
    let result = json(list);
    assert_eq!(
        result["skipped_shards"],
        serde_json::json!(["message/message_11.db"])
    );
    let rows = result["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["content"], "Needle 一");
    assert_eq!(rows[0]["is_self"], true);
    assert_eq!(rows[0]["local_id"], 8);
    assert_eq!(rows[1]["sender_username"], "wxid_friend");
    assert_eq!(rows[1]["content"], "Needle 二");
    assert_eq!(rows[2]["msg_type"], "link");
    assert_eq!(rows[2]["sub_type"], 5);
    assert!(rows[2]["content"]
        .as_str()
        .unwrap()
        .contains("描述\nhttps://example.invalid/?a=1&b=2"));
    assert_eq!(rows[3]["msg_type"], "quote");
    assert!(rows[3]["content"]
        .as_str()
        .unwrap()
        .contains("小李：引用原文"));
    assert!(rows.iter().all(|r| r.get("raw").is_none()));
    let latest = f.json(&[
        "messages", "list", "--chat", ROOM, "--limit", "2", "--offset", "1",
    ])?;
    assert_eq!(latest["messages"][0]["create_time"], 102);
    assert_eq!(latest["messages"][1]["create_time"], 103);
    let reversed = f.json(&[
        "messages",
        "list",
        "--chat",
        ROOM,
        "--raw",
        "--desc",
        "--since",
        "1970-01-01 00:01:42",
        "--until",
        "1970-01-01T00:01:43Z",
    ])?;
    assert_eq!(reversed["messages"][0]["create_time"], 103);
    assert_eq!(reversed["messages"][1]["raw"], "wxid_friend:\nNeedle 二");
    let search = f.json(&["messages", "search", "nEeDlE", "--until", "1970-01-01"])?;
    let hits = search["messages"].as_array().unwrap();
    assert_eq!(hits.len(), 4);
    assert!(hits
        .iter()
        .any(|r| r["chat_username"] == "wxid_friend" && r["chat_name"] == "朋友"));
    assert_eq!(
        f.json(&["messages", "search", "NEEDLE", "--chat", "Alice"])?["messages"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    for format in ["md", "jsonl"] {
        let out = f.tmp.path().join(format!("exports/chat.{format}"));
        let cmd = |path: &Path| {
            f.run(&[
                "messages",
                "export",
                "--chat",
                "测试群",
                "--format",
                format,
                "--limit",
                "2",
                "--since",
                "101",
                "--raw",
                "--out",
                path.to_str().unwrap(),
            ])
        };
        assert_eq!(json(cmd(&out)?)[0]["count"], 2);
        let data = fs::read_to_string(out)?;
        if format == "md" {
            assert!(
                data.starts_with("# 测试群")
                    && data.contains("小李：引用原文")
                    && data.contains("<refermsg>")
            );
        } else {
            let exported: Vec<Value> = data
                .lines()
                .map(serde_json::from_str)
                .collect::<serde_json::Result<_>>()?;
            assert_eq!(exported.len(), 2);
            assert_eq!(exported[0]["create_time"], 103);
            assert_eq!(exported[1]["msg_type"], "quote");
        }
        let forbidden = f.root.join("nested/out");
        assert!(!cmd(&forbidden)?.status.success());
        assert!(!forbidden.parent().unwrap().exists());
    }
    f.assert_readonly()
}

#[test]
fn all_message_shards_unavailable_is_an_error() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("message/message_0.db", false, |db| messages(db, 0))?;
    let result = f.run(&["messages", "list", "--chat", ROOM])?;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("没有可读的消息分片"));
    Ok(())
}

#[test]
fn message_limits_select_latest_unique_rows() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("message/message_0.db", true, |db| {
        messages(db,2)?;
        let table = format!("Msg_{:x}",md5::compute(ROOM));
        db.execute_batch(&format!("WITH RECURSIVE nums(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM nums WHERE i<501)
           INSERT INTO {table}(local_id,server_id,local_type,sort_seq,real_sender_id,create_time,message_content)
           SELECT i+500,i+500,1,i,7,i+500,'分页' FROM nums;"))?;
        Ok(())
    })?;
    f.import()?;
    let page = f.json(&["messages", "list", "--chat", ROOM])?;
    assert_eq!(page["messages"].as_array().unwrap().len(), 50);
    assert_eq!(page["messages"][0]["create_time"], 952);
    let page = f.json(&["messages", "search", "分页", "--limit", "999"])?;
    assert_eq!(page["messages"].as_array().unwrap().len(), 500);
    assert_eq!(page["messages"][499]["create_time"], 502);
    f.assert_readonly()
}

#[test]
fn url_file_export_without_a_local_account() -> Result<()> {
    let f = Fixture::new()?;
    let urls = f.tmp.path().join("urls.txt");
    fs::write(&urls, "http://127.0.0.1:0/image.png\n")?;
    let out = f.tmp.path().join("images");
    fs::create_dir(&out)?;
    fs::write(out.join("000001.png"), b"existing")?;
    let run_export = |dir: &Path, skip: bool| {
        let mut options = vec![
            "emoji",
            "export",
            "--urls-file",
            urls.to_str().unwrap(),
            "--out-dir",
            dir.to_str().unwrap(),
            "--flat",
            "--http-timeout",
            "1",
        ];
        if skip {
            options.push("--skip-existing");
        }
        f.run(&options)
    };
    assert_eq!(json(run_export(&out, true)?)[0]["skipped"], 1);
    assert!(!run_export(&f.root.join("images"), true)?.status.success());
    assert!(!f.root.exists());
    // 端口 0 无法提供 HTTP 服务，验证失败结果及已有文件的原子保留。
    let failed = run_export(&out, false)?;
    assert!(!failed.status.success());
    let summary: Value = serde_json::from_slice(&failed.stdout)?;
    assert_eq!(summary[0]["failed"], 1);
    assert_eq!(fs::read(out.join("000001.png"))?, b"existing");
    assert_eq!(fs::read_dir(&out)?.count(), 1);
    Ok(())
}

#[test]
#[ignore = "宿主验证：需要允许监听回环 TCP 端口"]
fn emoji_http_download_via_cli() -> Result<()> {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
        time::Duration,
    };
    let mut f = Fixture::new()?;
    f.db("emoticon/emoticon.db", true, |db| {
        db.execute_batch("CREATE TABLE kNonStoreEmoticonTable(md5,thumb_url,tp_url,cdn_url,extern_url,encrypt_url);")?;
        Ok(())
    })?;
    let server = TcpListener::bind(("127.0.0.1", 0))?;
    let addr = server.local_addr()?;
    let urls = f.tmp.path().join("http-urls.txt");
    fs::write(&urls, format!("http://{addr}/one\nhttp://{addr}/two\n"))?;
    let http = thread::spawn(move || -> std::io::Result<()> {
        for _ in 0..2 {
            let (mut stream, _) = server.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut reader = BufReader::new(&stream);
            let mut request = String::new();
            reader.read_line(&mut request)?;
            for line in reader.lines() {
                if line?.is_empty() {
                    break;
                }
            }
            let bytes = if request.starts_with("GET /one ") {
                b"GIF89a".as_slice()
            } else {
                b"RIFF1234WEBP"
            };
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",bytes.len())?;
            stream.write_all(bytes)?;
        }
        Ok(())
    });
    let out = f.tmp.path().join("downloads");
    let rows = f.json(&[
        "emoji",
        "export",
        "--urls-file",
        urls.to_str().unwrap(),
        "--out-dir",
        out.to_str().unwrap(),
        "--group-size",
        "1",
        "--concurrency",
        "2",
        "--http-timeout",
        "5",
    ])?;
    assert_eq!(rows[0]["downloaded"], 2);
    assert_eq!(fs::read(out.join("1_1_组/000001.gif"))?, b"GIF89a");
    assert_eq!(fs::read(out.join("2_2_组/000002.webp"))?, b"RIFF1234WEBP");
    http.join().unwrap()?;
    f.assert_readonly()
}

#[test]
fn emoji_url_order_fallback_and_download_options() -> Result<()> {
    for preferred in ["fav", "custom", "nonstore"] {
        let mut f = Fixture::new()?;
        f.db("emoticon/emoticon.db",true,|db| {
            db.execute_batch("CREATE TABLE kNonStoreEmoticonTable(md5,thumb_url,tp_url,cdn_url,extern_url,encrypt_url);
                INSERT INTO kNonStoreEmoticonTable(md5,cdn_url,tp_url,extern_url) VALUES
                ('a','https://mmbiz.qpic.cn/mmemoticon/a','https://vweixinf.tc.qq.com/stodownload?m=a',
                    'src=\"http://wxapp.tc.qq.com/stodownload?m=a&filekey=a\"'),
                ('b','http://example.invalid/b.png',NULL,NULL);
                CREATE TABLE kCustomEmoticonOrderTable(md5);
                INSERT INTO kCustomEmoticonOrderTable VALUES ('b');")?;
            match preferred {
                "fav" => db.execute_batch("CREATE TABLE kFavEmoticonOrderTable(md5);
                    INSERT INTO kFavEmoticonOrderTable VALUES('b'),('a'),('b');")?,
                "custom" => db.execute_batch("CREATE TABLE kFavEmoticonOrderTable(md5);
                    INSERT INTO kFavEmoticonOrderTable VALUES('missing');")?,
                _ => db.execute_batch("DROP TABLE kCustomEmoticonOrderTable;")?,
            }
            Ok(())
        })?;
        f.import()?;
        let output = f.tmp.path().join("urls.txt");
        let rows = f.json(&[
            "emoji",
            "urls",
            "--print",
            "--out",
            output.to_str().unwrap(),
        ])?;
        let a = "https://wxapp.tc.qq.com/stodownload?m=a&filekey=a";
        let b = "https://example.invalid/b.png";
        let expected = match preferred {
            "fav" => vec![b, a],
            "custom" => vec![b],
            _ => vec![a, b],
        };
        assert_eq!(
            fs::read_to_string(&output)?,
            format!("{}\n", expected.join("\n"))
        );
        assert_eq!(
            rows.as_array()
                .unwrap()
                .iter()
                .map(|r| r["url"].as_str().unwrap())
                .collect::<Vec<_>>(),
            expected
        );
        let forbidden = f.root.join("new/dir");
        assert!(!f
            .run(&["emoji", "urls", "--out", forbidden.to_str().unwrap()])?
            .status
            .success());
        assert!(!f
            .run(&["emoji", "export", "--out-dir", forbidden.to_str().unwrap()])?
            .status
            .success());
        assert!(!forbidden.parent().unwrap().exists());
        let dir = f.tmp.path().join("images");
        let group = dir.join("1_50_组");
        fs::create_dir_all(&group)?;
        for i in 1..=expected.len() {
            fs::write(group.join(format!("{i:06}.png")), b"existing")?;
            fs::write(dir.join(format!("{i:06}.gif")), b"existing")?;
        }
        let rows = f.json(&[
            "emoji",
            "export",
            "--out-dir",
            dir.to_str().unwrap(),
            "--skip-existing",
        ])?;
        assert_eq!(rows[0]["skipped"], expected.len());
        let rows = f.json(&[
            "emoji",
            "export",
            "--urls-file",
            output.to_str().unwrap(),
            "--out-dir",
            dir.to_str().unwrap(),
            "--flat",
            "--concurrency",
            "2",
            "--http-timeout",
            "1",
            "--skip-existing",
        ])?;
        assert_eq!(rows[0]["skipped"], expected.len());
        assert_eq!(rows[0]["downloaded"], 0);
        #[cfg(unix)]
        {
            let linked = f.tmp.path().join("linked");
            fs::create_dir(&linked)?;
            std::os::unix::fs::symlink(&f.root, linked.join("1_50_组"))?;
            assert!(!f
                .run(&[
                    "emoji",
                    "export",
                    "--out-dir",
                    linked.to_str().unwrap(),
                    "--skip-existing"
                ])?
                .status
                .success());
        }
        f.assert_readonly()?;
    }
    Ok(())
}
