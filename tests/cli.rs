use anyhow::Result;
#[path = "cli/clean.rs"]
mod clean;
#[path = "cli/fixture.rs"]
pub mod fixture;
#[path = "cli/phase2.rs"]
mod phase2;
#[path = "cli/plans.rs"]
mod plans;
#[path = "cli/storage.rs"]
mod storage;
use rusqlite::Connection;
use serde_json::Value;
use std::{
    ffi::OsStr,
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(root: &Path, user: &Path, args: &[&OsStr]) -> Result<Output> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_wxkit"));
    command
        .env("HOME", user)
        .env("USERPROFILE", user)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env("no_proxy", "127.0.0.1,localhost")
        .env("XDG_DATA_HOME", user.join("data"))
        .env("XDG_CACHE_HOME", user.join("cache"))
        .env("LOCALAPPDATA", user.join("local"));
    Ok(command
        .arg("--wechat-data-dir")
        .arg(root)
        .args(["--no-interactive", "--json"])
        .args(args)
        .output()?)
}

fn args<'a>(strings: &'a [&'a str]) -> Vec<&'a OsStr> {
    strings.iter().map(OsStr::new).collect()
}

fn json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn inventory_schema_and_export_via_cli() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let user = tmp.path().join("home");
    let root = tmp.path().join("xwechat_files");
    let dir = root.join("demo/db_storage/contact");
    fs::create_dir_all(&dir)?;
    let source = dir.join("contact.db");
    let conn = Connection::open(&source)?;
    conn.execute_batch(
        "CREATE TABLE \"a'b\"(id INTEGER PRIMARY KEY, label TEXT NOT NULL DEFAULT 'x');
        INSERT INTO \"a'b\" VALUES(1,'private-row-marker');",
    )?;
    drop(conn);
    let original = fs::read(&source)?;
    let rows = json(run(&root, &user, &args(&["accounts"]))?);
    assert_eq!(rows[0]["categories"]["contact"], 1);
    let rows = json(run(
        &root,
        &user,
        &args(&["db", "list", "--scope", "chat"]),
    )?);
    assert_eq!(rows[0]["status"], "plaintext");
    let rows = json(run(
        &root,
        &user,
        &args(&["db", "schema", "--db", "contact/contact.db"]),
    )?);
    assert_eq!(rows[0]["table"], "a'b");
    assert_eq!(rows[0]["columns"][1]["notnull"], 1);
    assert!(!rows.to_string().contains("private-row-marker"));
    let export = |path: &Path| -> Result<Output> {
        let mut options = args(&["db", "decrypt", "--db", "contact/contact.db", "--out"]);
        options.push(path.as_os_str());
        run(&root, &user, &options)
    };
    for forbidden in [
        source.clone(),
        root.join("missing/file.db"),
        user.join("../xwechat_files/output.db"),
    ] {
        let result = export(&forbidden)?;
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("微信数据目录内"));
    }
    assert!(!root.join("missing").exists());
    #[cfg(unix)]
    {
        let link = tmp.path().join("alias");
        std::os::unix::fs::symlink(&root, &link)?;
        assert!(!export(&link.join("nested/out.db"))?.status.success());
        assert!(!root.join("nested").exists());
    }
    let out = tmp.path().join("out/backup.db");
    json(export(&out)?);
    let db = Connection::open_with_flags(out, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    assert_eq!(
        db.query_row("SELECT label FROM \"a'b\"", [], |r| r.get::<_, String>(0))?,
        "private-row-marker"
    );
    assert_eq!(fs::read(&source)?, original);
    assert_eq!(fs::read_dir(dir)?.count(), 1);
    Ok(())
}

#[test]
fn sync_saves_only_verified_entries_even_on_partial_failure() -> Result<()> {
    use hmac::{Hmac, Mac};
    use pbkdf2::pbkdf2_hmac_array;
    use sha2::Sha512;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("xwechat_files");
    let dir = root.join("demo/db_storage");
    let user = tmp.path().join("home");
    fs::create_dir_all(&dir)?;
    let key = [5; 32];
    let key_text = hex::encode(key);
    let mut page = vec![7; 4096];
    let mac_key = pbkdf2_hmac_array::<Sha512, 32>(&key, &[7 ^ 0x3a; 16], 2);
    let mut mac = Hmac::<Sha512>::new_from_slice(&mac_key)?;
    mac.update(&page[16..4032]);
    mac.update(&1_u32.to_le_bytes());
    page[4032..].copy_from_slice(&mac.finalize().into_bytes());
    for name in ["a.db", "b.db"] {
        fs::write(dir.join(name), &page)?;
    }
    let input = tmp.path().join("input.tsv");
    fs::write(
        &input,
        format!("a.db\traw\t{key_text}\nb.db\t{key_text}\tunusable\n"),
    )?;
    let import = || {
        let mut options = args(&["keys", "sync", "--from"]);
        options.push(input.as_os_str());
        run(&root, &user, &options)
    };
    let result = import()?;
    assert!(!result.status.success());
    for bytes in [result.stderr, result.stdout] {
        assert!(!String::from_utf8(bytes)?.contains(&key_text));
    }
    let rows = json(run(&root, &user, &args(&["keys", "status"]))?);
    assert_eq!(rows[0]["status"], "valid");
    assert_eq!(rows[1]["status"], "missing");
    fs::write(&input, format!("b.db\traw\t{key_text}\n"))?;
    assert_eq!(json(import()?)[0]["pending"], 0);
    let rows = json(run(&root, &user, &args(&["db", "list"]))?);
    assert!(rows
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["status"] == "valid"));
    assert!(!rows.to_string().contains(&key_text));
    Ok(())
}
