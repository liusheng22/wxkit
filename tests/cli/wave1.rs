use super::{contacts, messages, Fixture, ACCOUNT, ROOM};
use anyhow::Result;
use serde_json::{json, Value};
use std::{fs, process::Command};

#[test]
fn media_file_directory_and_fences() -> Result<()> {
    let f = Fixture::new()?;
    let input = f.tmp.path().join("images");
    fs::create_dir_all(input.join("nested"))?;
    fs::create_dir_all(&f.root)?;
    let file = input.join("nested/a.DAT");
    let plain = b"\xff\xd8\xffdemo\xff\xd9";
    let data = plain.iter().map(|b| b ^ 0x37).collect::<Vec<u8>>();
    fs::write(&file, &data)?;
    fs::write(input.join("b.dat"), b"GIF89atest;")?;
    fs::write(input.join("skip.txt"), b"no")?;
    let out = f.tmp.path().join("decoded");
    let run = |src: &std::path::Path, dst: &std::path::Path, overwrite: bool| {
        let mut args = vec![
            "media",
            "decrypt",
            "--in",
            src.to_str().unwrap(),
            "--out",
            dst.to_str().unwrap(),
        ];
        if overwrite {
            args.push("--overwrite");
        }
        f.run(&args)
    };
    fs::write(input.join("short"), [1, 2])?;
    let rows = super::json(run(&input, &out, false)?);
    assert_eq!(rows[0]["read_errors"], 1);
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(fs::read(out.join("nested/a.jpg"))?, plain);
    assert_eq!(fs::read(out.join("b.gif"))?, b"GIF89atest;");
    let target = out.join("single");
    let row = super::json(run(&file, &target, false)?);
    assert!(row[0].get("xor_key").is_none());
    fs::write(&target, b"keep")?;
    assert!(!run(&file, &target, false)?.status.success());
    assert_eq!(fs::read(&target)?, b"keep");
    assert!(run(&file, &target, true)?.status.success());
    assert_eq!(fs::read(&target)?, plain);
    assert!(!run(&file, &file, true)?.status.success());
    assert!(!run(&input, &input.join("out"), true)?.status.success());
    assert!(!run(&file, &f.root.join("write"), true)?.status.success());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&f.root, out.join("alias"))?;
        assert!(!run(&file, &out.join("alias/write"), true)?.status.success());
    }
    assert!(!f.root.join("write").exists());
    let big = input.join("big.dat");
    fs::File::create(&big)?.set_len(256 * 1024 * 1024 + 1)?;
    let err = run(&big, &target, true)?;
    assert!(String::from_utf8_lossy(&err.stderr).contains("256 MiB"));
    fs::remove_file(big)?;
    // 在大小写不敏感的卷上用已有的同目标符号链接模拟输出冲突。
    let sibling = file.with_extension("dat");
    if !sibling.exists() {
        fs::write(&sibling, &data)?;
    } else {
        #[cfg(unix)]
        {
            fs::write(input.join("second.dat"), &data)?;
            std::os::unix::fs::symlink(out.join("nested/a.jpg"), out.join("second.jpg"))?;
        }
    }
    if sibling.canonicalize()? != file.canonicalize()? || cfg!(unix) {
        fs::write(out.join("nested/a.jpg"), b"keep")?;
        let err = run(&input, &out, true)?;
        assert!(String::from_utf8_lossy(&err.stderr).contains("冲突"));
        assert_eq!(fs::read(out.join("nested/a.jpg"))?, b"keep");
    }
    assert_eq!(fs::read(file)?, data);
    Ok(())
}

#[test]
fn offline_derive_and_extensionless_batch() -> Result<()> {
    use aes::{
        cipher::{BlockEncrypt, KeyInit},
        Aes128,
    };
    let f = Fixture::new()?;
    let account = f.root.join("wxid_demo_ab12");
    fs::create_dir_all(account.join("db_storage"))?;
    let dir = account.join("cache/2026-01/Sns/Img");
    fs::create_dir_all(dir.join("ab"))?;
    let kv = f.tmp.path().join("app_data/net/kvcomm");
    fs::create_dir_all(&kv)?;
    let code = 401u64;
    let hash = format!("{:x}", md5::compute(format!("{code}wxid_demo")));
    let mut head = *b"\xff\xd8\xffsynthetic1234";
    let tail = [b"\xff\xd9".as_slice(), &[7; 24]].concat();
    let plain = [head.as_slice(), &tail].concat();
    Aes128::new_from_slice(&hash.as_bytes()[..16])
        .unwrap()
        .encrypt_block((&mut head).into());
    let mut input = b"\x07\x08V2\x08\x07\x10\0\0\0\x1a\0\0\0\0".to_vec();
    input.extend(head);
    input.extend(tail.iter().map(|b| b ^ code as u8));
    let src = dir.join("ab/photo");
    fs::write(&src, &input)?;
    fs::write(dir.join("skip"), b"ordinary file")?;
    let out = f.tmp.path().join("out");
    let run = |args: &[&str]| {
        super::wave2::standalone(&f)
            .arg("--json")
            .args(args)
            .output()
    };
    let derive = ["media", "key", "derive"];
    let batch = [
        "media",
        "decrypt",
        "--in",
        dir.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--overwrite",
    ];
    fs::write(kv.join("key_402_empty.statistic"), [])?;
    assert!(!run(&derive)?.status.success());
    fs::write(kv.join(format!("key_{code}_empty.statistic")), [])?;
    assert_eq!(super::json(run(&batch)?).as_array().unwrap().len(), 1);
    assert_eq!(fs::read(out.join("ab/photo.jpg"))?, plain);
    assert_eq!(super::json(run(&derive)?)["sample_verified"], true);
    fs::rename(&kv, kv.with_file_name("disabled"))?;
    assert!(run(&batch)?.status.success());
    assert_eq!(fs::read(src)?, input);
    Ok(())
}

#[test]
fn v2_from_environment_without_an_account() -> Result<()> {
    use aes::{
        cipher::{BlockEncrypt, KeyInit},
        Aes128,
    };
    let f = Fixture::new()?;
    let src = f.tmp.path().join("img.dat");
    let dst = f.tmp.path().join("img");
    let key = "abcdefghijklmnop";
    let mut block = *b"RIFF\x0a\0\0\0WEBPdemo";
    let plain = block;
    Aes128::new_from_slice(key.as_bytes())
        .unwrap()
        .encrypt_block((&mut block).into());
    let mut bytes = b"\x07\x08V2\x08\x07\x10\0\0\0\x02\0\0\0\0".to_vec();
    bytes.extend(block);
    bytes.extend([0x10, 0x11]);
    fs::write(&src, bytes)?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_wxkit"));
    command
        .env("HOME", &f.user)
        .env("USERPROFILE", &f.user)
        .env_remove("WXKIT_IMAGE_AES_KEY")
        .args(["media", "decrypt", "--in"])
        .arg(src)
        .arg("--out")
        .arg(&dst)
        .args(["--xor-key", "10", "--json"]);
    let missing = command.output()?;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("WXKIT_IMAGE_AES_KEY"));
    assert!(!dst.exists());
    let result = command.env("WXKIT_IMAGE_AES_KEY", key).output()?;
    assert!(!String::from_utf8_lossy(&result.stdout).contains(key));
    assert_eq!(super::json(result)[0]["format"], "v2");
    assert_eq!(fs::read(dst)?, [plain.as_slice(), &[0, 1]].concat());
    Ok(())
}

#[test]
fn account_image_key_lifecycle() -> Result<()> {
    let f = Fixture::new()?;
    fs::create_dir_all(f.root.join(ACCOUNT).join("db_storage"))?;
    let src = f.tmp.path().join("v2.dat");
    let out = f.tmp.path().join("result");
    fs::write(&src, v2())?;
    let run = |args: &[&str], key: Option<&str>| -> Result<std::process::Output> {
        let mut cmd = super::wave2::cli(&f);
        if let Some(k) = key {
            cmd.env("WXKIT_IMAGE_AES_KEY", k);
        }
        let r = cmd.arg("--json").args(args).output()?;
        for bytes in [&r.stdout, &r.stderr] {
            for secret in [
                "abcdefghijklmnop",
                "invalidinvalid12",
                &hex::encode(b"abcdefghijklmnop"),
            ] {
                assert!(!String::from_utf8_lossy(bytes).contains(secret));
            }
        }
        Ok(r)
    };
    let status = ["media", "key", "status"];
    let set = ["media", "key", "set", "--sample", src.to_str().unwrap()];
    let decrypt = [
        "media",
        "decrypt",
        "--in",
        src.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
        "--overwrite",
    ];
    assert_eq!(super::json(run(&status, None)?)["saved"], false);
    assert_eq!(
        super::json(run(&set, Some("abcdefghijklmnop"))?)["sample_verified"],
        true
    );
    assert!(super::json(run(&status, None)?)["updated_at"].is_number());
    let base = if cfg!(target_os = "macos") {
        "Library/Application Support"
    } else if cfg!(windows) {
        "local"
    } else {
        "data"
    };
    let record = f
        .user
        .join(base)
        .join("wxkit/accounts")
        .join(ACCOUNT)
        .join("image_key.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&record)?.permissions().mode() & 0o777, 0o600);
    }
    let bytes = fs::read(&record)?;
    assert!(!run(&set, Some("invalidinvalid12"))?.status.success());
    assert_eq!(fs::read(&record)?, bytes);
    let automatic = || super::wave2::standalone(&f).args(decrypt).output();
    assert!(automatic()?.status.success());
    fs::create_dir_all(f.root.join("wxid_second/db_storage"))?;
    assert!(!automatic()?.status.success());
    assert_eq!(super::json(run(&decrypt, None)?)[0]["format"], "v2");
    assert_eq!(fs::read(&out)?, b"GIF89a123456789\x01\0;");
    assert!(!run(&decrypt, Some("invalidinvalid12"))?.status.success());
    let mut explicit = decrypt.to_vec();
    explicit.extend(["--aes-key", "abcdefghijklmnop"]);
    assert!(run(&explicit, Some("invalidinvalid12"))?.status.success());
    fs::write(&record, b"bad")?;
    assert_eq!(
        super::json(run(&status, None)?)["record_integrity_ok"],
        false
    );
    assert_eq!(
        super::json(run(&["media", "key", "clear"], None)?)["saved"],
        false
    );
    assert!(!record.exists());
    assert!(!run(&decrypt, None)?.status.success());
    Ok(())
}

fn v2() -> Vec<u8> {
    use aes::{
        cipher::{BlockEncrypt, KeyInit},
        Aes128,
    };
    let mut block = *b"GIF89a123456789\x01";
    Aes128::new(b"abcdefghijklmnop".into()).encrypt_block((&mut block).into());
    let mut data = b"\x07\x08V2\x08\x07\x10\0\0\0\x02\0\0\0\0".to_vec();
    data.extend(block);
    data.extend([0x55, 0x55 ^ b';']);
    data
}

#[test]
fn attachment_decryption_is_opt_in() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    f.db("message/message_2.db",true,|db|{
        messages(db,2)?;
        db.execute_batch(&format!("INSERT INTO Msg_{:x}(local_id,server_id,local_type,sort_seq,real_sender_id,create_time,message_content) VALUES(9,999,3,100,7,120,'image')",md5::compute(ROOM)))?;
        Ok(())
    })?;
    let hash = "0123456789abcdef0123456789abcdef";
    f.db("message/message_resource.db",true,|db|{
        db.execute_batch("CREATE TABLE ChatName2Id(user_name);
            INSERT INTO ChatName2Id VALUES ('demo@chatroom');
            CREATE TABLE MessageResourceInfo(message_id,chat_id,message_local_id,message_svr_id,message_create_time,packed_info);
            CREATE TABLE MessageResourceDetail(message_id,size,packed_info);")?;
        let packed=[&[0x12,0x22,0x0a,0x20],hash.as_bytes()].concat();
        db.execute("INSERT INTO MessageResourceInfo VALUES(10,1,9,999,120,?)",[packed])?;
        Ok(())
    })?;
    let rel = format!("msg/attach/{:x}/2026-11/Img/{hash}.dat", md5::compute(ROOM));
    let src = f.root.join(ACCOUNT).join(&rel);
    fs::create_dir_all(src.parent().unwrap())?;
    let data = b"GIF89ademo;".iter().map(|b| b ^ 0x77).collect::<Vec<u8>>();
    fs::write(&src, &data)?;
    f.import()?;
    let mut args = vec![
        "messages",
        "attachments",
        "--chat",
        "测试群",
        "--server-id",
        "999",
    ];
    args.push("--decrypt");
    assert!(!f.run(&args)?.status.success());
    args.pop();
    let out = f.tmp.path().join("copied");
    args.extend(["--file", &rel, "--out", out.to_str().unwrap()]);
    assert!(f.json(&args)?["export"].get("decrypted_format").is_none());
    assert_eq!(fs::read(&out)?, data);
    let decrypted = f.tmp.path().join("decrypted");
    args.pop();
    args.extend([decrypted.to_str().unwrap(), "--decrypt"]);
    let receipt = f.json(&args)?;
    assert_eq!(receipt["export"]["decrypted_format"], "xor");
    assert_eq!(receipt["export"]["image_type"], "gif");
    assert!(receipt["export"].get("xor_key").is_none());
    assert_eq!(fs::read(&decrypted)?, b"GIF89ademo;");
    assert!(!f.run(&args)?.status.success());
    assert_eq!(fs::read(&src)?, data);
    fs::write(&src, v2())?;
    f.json(&[
        "media",
        "key",
        "set",
        "--sample",
        src.to_str().unwrap(),
        "--aes-key",
        "abcdefghijklmnop",
    ])?;
    let saved = f.tmp.path().join("saved");
    let n = args.len();
    args[n - 2] = saved.to_str().unwrap();
    assert_eq!(f.json(&args)?["export"]["decrypted_format"], "v2");
    let html = f.tmp.path().join("chat.html");
    let result = f.json(&[
        "messages",
        "export",
        "--chat",
        ROOM,
        "--format",
        "html",
        "--with-media",
        "--out",
        html.to_str().unwrap(),
    ])?;
    assert_eq!(result["media_exported"], 1);
    assert_eq!(fs::read(&src)?, v2());
    // 模拟图片密钥轮换。旧密钥仍在记录中，两个入口均须验证当前文件。
    let code = 341u64;
    let kv = f.tmp.path().join("app_data/ilink/kvcomm");
    fs::create_dir_all(&kv)?;
    fs::write(kv.join(format!("key_{code}_test.statistic")), [])?;
    let hash = format!("{:x}", md5::compute(format!("{code}{ACCOUNT}")));
    let mut block = *b"GIF89a123456789\x01";
    use aes::cipher::{BlockEncrypt, KeyInit};
    aes::Aes128::new_from_slice(&hash.as_bytes()[..16])
        .unwrap()
        .encrypt_block((&mut block).into());
    let mut updated = v2();
    updated[15..31].copy_from_slice(&block);
    fs::write(&src, &updated)?;
    let next = f.tmp.path().join("rotated");
    args[n - 2] = next.to_str().unwrap();
    assert_eq!(f.json(&args)?["export"]["decrypted_format"], "v2");
    assert_eq!(fs::read(next)?, b"GIF89a123456789\x01\0;");
    let report = f.json(&[
        "messages",
        "export",
        "--chat",
        ROOM,
        "--format",
        "html",
        "--with-media",
        "--out",
        html.to_str().unwrap(),
    ])?;
    assert_eq!(report["media_exported"], 1);
    assert_eq!(fs::read(&src)?, updated);
    f.assert_readonly()
}

#[test]
fn wxgf_cli_transcode_and_html_degrades_to_thumb() -> Result<()> {
    use aes::{
        cipher::{BlockEncrypt, KeyInit},
        Aes128,
    };
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    f.db("message/message_2.db", true, |db| {
        messages(db, 2)?;
        db.execute_batch(&format!(
            "INSERT INTO Msg_{:x}(local_id,server_id,local_type,sort_seq,real_sender_id,create_time,message_content) VALUES(9,999,3,100,7,120,'image')",
            md5::compute(ROOM)
        ))?;
        Ok(())
    })?;
    let hash = "fedcba9876543210fedcba9876543210";
    f.db("message/message_resource.db", true, |db| {
        db.execute_batch(
            "CREATE TABLE ChatName2Id(user_name);
             INSERT INTO ChatName2Id VALUES ('demo@chatroom');
             CREATE TABLE MessageResourceInfo(message_id,chat_id,message_local_id,message_svr_id,message_create_time,packed_info);
             CREATE TABLE MessageResourceDetail(message_id,size,packed_info);",
        )?;
        let packed = [&[0x12, 0x22, 0x0a, 0x20], hash.as_bytes()].concat();
        db.execute(
            "INSERT INTO MessageResourceInfo VALUES(10,1,9,999,120,?)",
            [packed],
        )?;
        Ok(())
    })?;
    let rel_orig = format!("msg/attach/{:x}/2026-11/Img/{hash}.dat", md5::compute(ROOM));
    let rel_thumb = format!(
        "msg/attach/{:x}/2026-11/Img/{hash}_t.dat",
        md5::compute(ROOM)
    );
    let src_orig = f.root.join(ACCOUNT).join(&rel_orig);
    let src_thumb = f.root.join(ACCOUNT).join(&rel_thumb);
    fs::create_dir_all(src_orig.parent().unwrap())?;

    let key = b"abcdefghijklmnop";
    let body = b"\x40\x01\x0c\x01\xff\xff\x01\x60";
    let mut nalu = b"\x00\x00\x00\x01".to_vec();
    nalu.extend_from_slice(body);
    let mut wxgf = b"wxgf\x0f".to_vec();
    wxgf.resize(15, 0);
    wxgf.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
    wxgf.extend_from_slice(&nalu);

    let encrypt_v2 = |plain: &[u8]| -> Vec<u8> {
        let mut block: [u8; 16] = plain[..16].try_into().unwrap();
        Aes128::new(key.into()).encrypt_block((&mut block).into());
        let mut out = b"\x07\x08V2\x08\x07\x10\0\0\0\x02\0\0\0\0".to_vec();
        out.extend_from_slice(&block);
        out.extend_from_slice(&plain[16..plain.len() - 2]);
        out.extend(plain[plain.len() - 2..].iter().map(|b| b ^ 0x55));
        out
    };
    let enc_wxgf = encrypt_v2(&wxgf);
    let thumb_jpg = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9";
    let enc_thumb = encrypt_v2(thumb_jpg);
    fs::write(&src_orig, &enc_wxgf)?;
    fs::write(&src_thumb, &enc_thumb)?;
    f.import()?;
    f.json(&[
        "media",
        "key",
        "set",
        "--sample",
        src_orig.to_str().unwrap(),
        "--aes-key",
        "abcdefghijklmnop",
        "--xor-key",
        "55",
    ])?;

    // 1. media decrypt --wxgf raw 输出原始 WXGF
    let raw_out = f.tmp.path().join("raw.wxgf");
    let raw_rows = f.json(&[
        "media",
        "decrypt",
        "--in",
        src_orig.to_str().unwrap(),
        "--out",
        raw_out.to_str().unwrap(),
        "--wxgf",
        "raw",
    ])?;
    assert_eq!(raw_rows[0]["format"], "v2");
    assert_eq!(raw_rows[0]["image_type"], "wxgf");
    assert_eq!(fs::read(&raw_out)?, wxgf);

    // 2. messages attachments --decrypt --wxgf auto --decoder-cmd 转码为 JPG
    let mock_dir = f.tmp.path().join("mock");
    fs::create_dir_all(&mock_dir)?;
    let fixture = mock_dir.join("out.jpg");
    fs::write(&fixture, thumb_jpg)?;
    #[cfg(windows)]
    let decoder_cmd = {
        let script = mock_dir.join("mock.ps1");
        fs::write(
            &script,
            format!(
                "Copy-Item -LiteralPath '{}' -Destination $args[1] -Force",
                fixture.display().to_string().replace('\'', "''"),
            ),
        )?;
        format!(
            r#"powershell -NoProfile -ExecutionPolicy Bypass -File "{}" "{{input}}" "{{output}}""#,
            script.display()
        )
    };
    #[cfg(not(windows))]
    let decoder_cmd = {
        let script = mock_dir.join("mock.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\ncp '{}' \"$2\"\n",
                fixture.display().to_string().replace('\'', "'\\''"),
            ),
        )?;
        format!(r#"sh "{}" "{{input}}" "{{output}}""#, script.display())
    };
    let jpg_out = f.tmp.path().join("transcoded.jpg");
    let att = f.json(&[
        "messages",
        "attachments",
        "--chat",
        "测试群",
        "--server-id",
        "999",
        "--file",
        &rel_orig,
        "--out",
        jpg_out.to_str().unwrap(),
        "--decrypt",
        "--wxgf",
        "auto",
        "--decoder-cmd",
        &decoder_cmd,
    ])?;
    assert_eq!(att["export"]["decrypted_format"], "v2");
    assert_eq!(att["export"]["image_type"], "jpg");
    assert_eq!(fs::read(&jpg_out)?, thumb_jpg);

    // 3. 无 ffmpeg 时 HTML --with-media 不输出 .wxgf，而是优雅降级到 JPEG 缩略图。
    let empty_bin = f.tmp.path().join("empty_bin");
    fs::create_dir_all(&empty_bin)?;
    let html = f.tmp.path().join("wxgf_chat.html");
    let out = super::wave2::cli(&f)
        .env("PATH", &empty_bin)
        .args([
            "messages",
            "export",
            "--chat",
            ROOM,
            "--format",
            "html",
            "--with-media",
            "--out",
            html.to_str().unwrap(),
            "--json",
        ])
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: Value = super::json(out);
    assert_eq!(report["media_exported"], 1);
    assert_eq!(report["degraded_to_thumb"], true);
    assert_eq!(report["degraded_media_count"], 1);
    let html_text = fs::read_to_string(&html)?;
    assert!(!html_text.contains(".wxgf"));
    assert!(html_text.contains(".jpg"));
    let assets = f.tmp.path().join("wxgf_chat_assets");
    for entry in fs::read_dir(&assets)? {
        let name = entry?.file_name().to_string_lossy().to_lowercase();
        assert!(!name.ends_with(".wxgf"), "unexpected wxgf asset: {name}");
    }
    f.assert_readonly()
}

fn timeline(db: &rusqlite::Connection) -> Result<()> {
    db.execute_batch("CREATE TABLE SnsTimeLine(tid INTEGER,user_name TEXT,content TEXT,pack_info_buf TEXT);
        INSERT INTO SnsTimeLine VALUES(4,'guest','<TimelineObject><createTime>50000</createTime><contentDesc>旧动态</contentDesc></TimelineObject>',X'80');")?;
    db.execute("INSERT INTO SnsTimeLine VALUES(-2,'wxid_friend',?,CAST(X'FFFE' AS TEXT))",[r#"<SnsDataItem><TimelineObject>
        <id>18446744073709551614</id><username>wxid_friend</username><createTime>60000</createTime>
        <contentDesc><![CDATA[测试 & Hello]]></contentDesc><ContentObject><type>3</type>
        <title>新闻</title><contentUrl>https://example.invalid/?a=1&amp;b=2</contentUrl>
        <mediaList><media><id>1</id><type>2</type><title>图一</title><description>说明</description>
        <url key="private">image</url><thumb>small</thumb><size width="30" height="40" totalSize="50"/></media>
        <media><id>2</id><url>second</url></media></mediaList></ContentObject>
        <location city="测试市" latitude="1.25" longitude="2" poiName="公园"/>
        <appInfo><appName>示例</appName></appInfo></TimelineObject></SnsDataItem>"#])?;
    Ok(())
}

#[test]
fn sns_encrypted_scope_search_notifications_and_exports() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("contact/contact.db", true, contacts)?;
    f.db("sns/sns.db",true,|db|{
        timeline(db)?;
        db.execute_batch("CREATE TABLE SnsMessage_tmp3(local_id,create_time,type,feed_id,from_username,from_nickname,to_username,to_nickname,content,del_status,is_relative_me);
          INSERT INTO SnsMessage_tmp3 VALUES
          (1,50001,1,-2,'a','甲','b','乙','',0,1),
          (2,60001,2,-2,'b','乙','a','甲','不错',0,1),
          (3,60002,2,42,'b','乙','a','甲','无关联',1,0);")?;
        Ok(())
    })?;
    let keys = f.tmp.path().join("keys.tsv");
    fs::write(&keys, &f.keys)?;
    assert_eq!(
        f.json(&[
            "keys",
            "sync",
            "--scope",
            "sns",
            "--from",
            keys.to_str().unwrap()
        ])?[0]["captured"],
        2
    );
    let status = f.json(&["keys", "status", "--scope", "sns"])?;
    assert_eq!(status[1]["status"], "valid");
    assert_eq!(f.json(&["accounts"])?[0]["categories"]["sns"], 1);
    let rows = f.json(&[
        "sns",
        "list",
        "--with-comments",
        "--user",
        "朋友",
        "--since",
        "1970-01-02",
        "--tz",
        "+08:00",
    ])?;
    let feed = &rows["items"][0];
    assert_eq!(feed["display_name"], "朋友");
    assert_eq!(feed["feed_id"], "18446744073709551614");
    assert_eq!(feed["text"], "测试 & Hello");
    assert_eq!(feed["link_url"], "https://example.invalid/?a=1&b=2");
    assert_eq!(feed["content_style"], 3);
    assert_eq!(feed["location"]["poi_name"], "公园");
    assert_eq!(feed["location"]["latitude"], 1.25);
    assert_eq!(feed["app_name"], "示例");
    assert_eq!(feed["media"][0]["media_size"]["width"], 30.0);
    assert_eq!(feed["media"][1]["url"], "second");
    assert_eq!(feed["pack_info_bytes"], 2);
    assert!(feed.get("raw").is_none());
    assert_eq!(feed["comments"].as_array().unwrap().len(), 2);
    assert_eq!(feed["comments"][0]["kind"], "comment");
    assert_eq!(feed["comments"][1]["kind"], "like");
    assert_eq!(feed["comments"][1]["feed_id_u64"], feed["feed_id"]);
    assert_eq!(
        f.json(&["sns", "list", "--offset", "1"])?["items"].clone()[0]["display_name"],
        "guest"
    );
    assert_eq!(
        f.json(&["sns", "list", "--since", "1970-01-02", "--tz", "UTC"])?["items"].clone(),
        json!([])
    );
    for word in ["hello", "新闻", "说明"] {
        assert!(f.json(&["sns", "search", word, "--raw"])?["items"].clone()[0]["raw"].is_string());
    }
    let comments = f.json(&["sns", "notifications", "--kind", "comment"])?["items"].clone();
    assert_eq!(comments[0]["feed_id"], 42);
    assert_eq!(comments[1]["feed_id"], -2);
    assert_eq!(comments[1]["content"], "不错");
    assert_eq!(
        f.json(&[
            "sns",
            "notifications",
            "--until",
            "1970-01-01",
            "--tz",
            "+08:00"
        ])?["items"][0]["kind"],
        "like"
    );
    for ext in ["md", "jsonl"] {
        let out = f.tmp.path().join(ext);
        f.json(&[
            "sns",
            "export",
            "--limit",
            "1",
            "--format",
            ext,
            "--out",
            out.to_str().unwrap(),
        ])?;
        let text = fs::read_to_string(out)?;
        assert!(text.contains("测试 & Hello"));
        assert!(!text.contains("旧动态"));
        if ext == "jsonl" {
            assert_eq!(
                serde_json::from_str::<Value>(&text)?["feed_id"],
                feed["feed_id"]
            );
        }
    }
    let inside = f.root.join("bad.md");
    assert!(!f
        .run(&[
            "sns",
            "export",
            "--format",
            "md",
            "--out",
            inside.to_str().unwrap()
        ])?
        .status
        .success());
    assert!(!inside.exists());
    f.assert_readonly()
}

#[test]
fn sns_variants_credentials_diagnostics_and_fence() -> Result<()> {
    let mut f = Fixture::new()?;
    let synthetic = u64::from(std::process::id()).rotate_left(29);
    let xml = format!(
        r#"<TimelineObject><createTime>99</createTime><contentDesc>甲&#0;&#xB;&#x1F;乙</contentDesc>
        <ContentObject><nested><card><mediaType>2</mediaType><coverUrl>cover</coverUrl><thumbUrl>small</thumbUrl></card></nested>
        <mediaList><media><url url_type="3" key="0" md5="digest" enc_idx="0" token="synthetic-token-marker">https://example.invalid/0?token=synthetic-token-marker</url>
        <thumb token="synthetic-token-marker" key="{synthetic}">thumb</thumb><enc key="{synthetic}"/><videoDuration>1.25</videoDuration></media>
        <media><lowBandUrl>low</lowBandUrl></media><media><LivePhoto><url>live</url></LivePhoto></media></mediaList></ContentObject></TimelineObject>"#
    );
    f.db("sns/sns.db", true, |db| {
        db.execute_batch("CREATE TABLE SnsTimeLine(tid,user_name,content,pack_info_buf);")?;
        db.execute_batch("CREATE TABLE SnsMessage_legacy(dummy); INSERT INTO SnsTimeLine VALUES(6,'demo','<broken>',NULL);")?;
        db.execute("INSERT INTO SnsTimeLine VALUES(7,'demo',?,NULL)", [&xml])?;
        Ok(())
    })?;
    f.import()?;
    let list = f.run(&["sns", "list", "--with-comments"])?;
    assert!(String::from_utf8_lossy(&list.stderr).contains("SnsMessage*"));
    assert!(String::from_utf8_lossy(&list.stderr).contains("SnsMessage_legacy"));
    let rows = super::json(list)["items"].clone();
    assert!(!rows.to_string().contains("synthetic-token-marker"));
    assert!(!rows.to_string().contains(&synthetic.to_string()));
    assert_eq!(rows[0]["text"], "甲乙");
    let media = &rows[0]["media"];
    assert_eq!(media[0]["type"], 2);
    assert_eq!(media[0]["url"], "cover");
    assert_eq!(media[0]["thumb"], "small");
    assert_eq!(media[1]["md5"], "digest");
    assert_eq!(media[1]["url_type"], "3");
    assert_eq!(media[1]["enc_idx"], "[REDACTED]");
    assert_eq!(media[1]["has_enc_key"], true);
    assert_eq!(media[1]["video_duration"], 1.25);
    assert_eq!(media[2]["url"], "low");
    assert_eq!(media[3]["url"], "live");
    let raw = f.json(&["sns", "list", "--raw"])?["items"].clone()[0]["raw"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(raw.contains("[REDACTED]"));
    assert!(!raw.contains("synthetic-token-marker"));
    assert!(!raw.contains(&synthetic.to_string()));
    for cmd in [
        vec!["sns", "search", "missing"],
        vec!["sns", "list", "--offset", "2"],
    ] {
        let empty = f.run(&cmd)?;
        let stderr = String::from_utf8_lossy(&empty.stderr);
        for term in [
            "sns/sns.db",
            "缓存总动态数 2",
            "XML 解析失败 1 条",
            "1970-01-01T00:01:39Z",
            "只缓存本机浏览过",
        ] {
            assert!(stderr.contains(term));
        }
        assert_eq!(super::json(empty)["items"], json!([]));
    }
    let target = f.root.join("denied");
    assert!(!f
        .run(&[
            "sns",
            "media",
            "--feed-id",
            "7",
            "--out",
            target.to_str().unwrap()
        ])?
        .status
        .success());
    assert!(!target.exists());
    let out = f.tmp.path().join("outside");
    let receipts = f.json(&[
        "sns",
        "media",
        "--feed-id",
        "7",
        "--out",
        out.to_str().unwrap(),
    ])?;
    assert!(receipts
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["skipped_external"] == true && r["error"].is_null() && r["path"].is_null()));
    assert!(!receipts.to_string().contains("synthetic-token-marker"));
    assert!(!out.exists());
    let file = f.tmp.path().join("denied.html");
    let report = f.json(&[
        "sns",
        "export",
        "--format",
        "html",
        "--media",
        "--out",
        file.to_str().unwrap(),
    ])?;
    assert_eq!(report["media_failed"], 0);
    assert_eq!(report["media_skipped_external"], 4);
    assert_eq!(report["xml_errors"], 1);
    assert_eq!(
        report["skipped_notification_tables"][0],
        "SnsMessage_legacy"
    );
    assert_eq!(report["media_saved"], 0);
    assert!(!fs::read_to_string(file)?.contains("synthetic-token-marker"));
    f.assert_readonly()
}

#[test]
fn sns_placeholder_and_zero_limit() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("sns/sns.db",true,|db|{
        timeline(db)?;
        for (id,attrs) in [
            (1,r#"poiName="" city="" latitude="0.0" longitude="0.0""#),
            (2,r#"city="赤道" latitude="0" longitude="180""#),
            (3,r#"poiName="公园" latitude="NaN" longitude="181""#),
            (4,r#"latitude="-91" longitude="inf""#),
        ]{
            db.execute("INSERT INTO SnsTimeLine VALUES(?1,'coords',?2,NULL)",rusqlite::params![id,format!("<TimelineObject><createTime>{id}</createTime><location {attrs}/></TimelineObject>")])?;
        }
        Ok(())
    })?;
    for cmd in [
        vec!["sns", "list"],
        vec!["sns", "search", "foo"],
        vec!["sns", "notifications"],
    ] {
        let mut args = cmd;
        args.extend(["--limit", "0"]);
        assert_eq!(f.json(&args)?["items"], json!([]));
    }
    f.import()?;
    let rows = f.json(&["sns", "list", "--user", "coords"])?["items"].clone();
    assert_eq!(rows.as_array().unwrap().len(), 4);
    assert!(rows[0]["location"].is_null());
    assert!(rows[1]["location"]["latitude"].is_null());
    assert!(rows[1]["location"]["longitude"].is_null());
    assert_eq!(rows[2]["location"]["latitude"], 0.0);
    assert!(rows[3]["location"].is_null());
    f.assert_readonly()
}

#[test]
fn sns_without_contacts_or_notifications() -> Result<()> {
    let mut f = Fixture::new()?;
    f.db("sns/sns.db", true, timeline)?;
    f.import()?;
    let feed = f.json(&["sns", "list", "--limit", "1", "--with-comments"])?["items"].clone();
    assert_eq!(feed[0]["display_name"], "wxid_friend");
    assert_eq!(feed[0]["comments"], json!([]));
    assert_eq!(
        f.json(&["sns", "notifications"])?["items"].clone(),
        json!([])
    );
    f.assert_readonly()
}

#[test]
fn sns_mcp_calls_read_the_selected_snapshot() -> Result<()> {
    use std::{io::Write, process::Stdio};
    let mut f = Fixture::new()?;
    f.db("sns/sns.db", true, timeline)?;
    f.import()?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_wxkit"))
        .env("HOME", &f.user)
        .env("USERPROFILE", &f.user)
        .env("XDG_DATA_HOME", f.user.join("data"))
        .env("XDG_CACHE_HOME", f.user.join("cache"))
        .env("LOCALAPPDATA", f.user.join("local"))
        .env("WXKIT_MCP_WARMUP", "0")
        .arg("--wechat-data-dir")
        .arg(&f.root)
        .args(["--wxid", ACCOUNT, "--no-interactive", "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, "{}", json!({"id":1,"method":"tools/list"}))?;
    for (id, name, arguments) in [
        (2, "sns_list", json!({"user":"guest","with_comments":true})),
        (3, "sns_search", json!({"keyword":"Hello","limit":1})),
        (4, "sns_notifications", json!({"kind":"like"})),
        (5, "sns_notifications", json!({"kind":"invalid"})),
        (6, "sns_search", json!({"keyword":"-foo"})),
    ] {
        writeln!(
            stdin,
            "{}",
            json!({"id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})
        )?;
    }
    writeln!(stdin, "{}", json!({"id":7,"method":"bad"}))?;
    writeln!(stdin, "{{")?;
    drop(stdin);
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    let mut replies = String::from_utf8(output.stdout)?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<Vec<Value>>>()?;
    replies.sort_by_key(|reply| reply["id"].as_u64().unwrap_or(u64::MAX));
    assert_eq!(replies[0]["result"]["tools"].as_array().unwrap().len(), 39);
    let rows = |i: usize| {
        serde_json::from_str::<Value>(replies[i]["result"]["content"][0]["text"].as_str().unwrap())
    };
    assert_eq!(rows(1)?["items"][0]["comments"], json!([]));
    assert_eq!(rows(2)?["items"][0]["text"], "测试 & Hello");
    assert_eq!(rows(3)?["items"], json!([]));
    assert_eq!(rows(5)?["items"], json!([]));
    for (i, code) in [(4, -32602), (6, -32601), (7, -32700)] {
        assert_eq!(replies[i]["error"]["code"], code);
        assert!(replies[i].get("result").is_none());
    }
    assert!(replies[4]["error"]["message"]
        .as_str()
        .unwrap()
        .contains("kind"));
    f.assert_readonly()
}
