use super::{
    args,
    fixture::{Fixture, GROUP, GROUP_NAME, USER, USER_NAME},
    json, run,
};
use anyhow::Result;
use std::{fs, process::Output};

fn wxkit(fixture: &Fixture, command: &[&str]) -> Result<Output> {
    let bin = fixture.bin.to_string_lossy();
    let mut options = vec!["--wechat-bin", &bin];
    options.extend_from_slice(command);
    run(&fixture.root, &fixture.user, &args(&options))
}

#[test]
fn apply_only_moves_reviewed_files_whose_replacements_still_exist() -> Result<()> {
    let fx = Fixture::new()?;
    fx.contact_db()?;
    let personal = format!("msg/attach/{}/2024-01/Img", fx.md5hex(USER));
    let group = format!("msg/attach/{}/2024-01/Img", fx.md5hex(GROUP));
    let old = |path: &str| -> Result<_> {
        let path = fx.file(path, 40)?;
        fx.age(&path, 30)?;
        Ok(path)
    };
    let personal_thumb = old(&format!("{personal}/protected_t.dat"))?;
    old(&format!("{personal}/protected.dat"))?;
    let reviewed = old(&format!("{group}/picked_t.dat"))?;
    old(&format!("{group}/picked.dat"))?;
    let drifted = old(&format!("{group}/lost-original_t.dat"))?;
    let original = old(&format!("{group}/lost-original.dat"))?;
    let only_copy = old(&format!("{group}/only-copy_t_M.dat"))?;
    let untouched_hd = old(&format!("{group}/full_h.dat"))?;
    let group_rule = format!("{GROUP_NAME}=thumb");
    let personal_rule = format!("{USER_NAME}=thumb,img-hd");
    let command = [
        "clean",
        "plan",
        "--chat-kind",
        &group_rule,
        "--chat-kind",
        &personal_rule,
        "--protect",
        USER_NAME,
        "--save",
        "picked",
    ];
    let plan = json(wxkit(&fx, &command)?);
    assert_eq!(plan["total_files"], 2);
    assert_eq!(plan["summary"]["chats"][0]["username"], GROUP);
    assert!(plan.get("items").is_none());
    assert!(
        !wxkit(&fx, &command)?.status.success(),
        "saved plans are immutable"
    );
    fs::remove_file(original)?;
    let unreviewed = old(&format!("{group}/new_t.dat"))?;
    old(&format!("{group}/new.dat"))?;

    let preview = json(wxkit(
        &fx,
        &["clean", "apply", "--plan", "picked", "--details"],
    )?);
    assert_eq!(preview["total_files"], 1);
    assert_eq!(preview["items"][0]["kind"], "img_thumb");
    assert!(reviewed.exists());
    let report = json(wxkit(
        &fx,
        &["clean", "apply", "--plan", "picked", "--execute", "--yes"],
    )?);
    assert_eq!(report["moved"], 1);
    assert_eq!(report["isolated_bytes"], 40);
    assert_eq!(report["released_bytes"], 0);
    assert!(!reviewed.exists());
    for retained in [personal_thumb, drifted, only_copy, unreviewed, untouched_hd] {
        assert!(retained.is_file(), "unexpectedly removed {retained:?}");
    }
    Ok(())
}

#[test]
fn storage_diff_uses_saved_totals_for_the_same_account() -> Result<()> {
    let fx = Fixture::new()?;
    fx.contact_db()?;
    let prefix = format!("msg/attach/{}/2024-01/Img", fx.md5hex(GROUP));
    fx.file(&format!("{prefix}/first.dat"), 10)?;
    let first = json(wxkit(&fx, &["storage", "snapshot"])?);
    fx.file(&format!("{prefix}/second.dat"), 25)?;
    let second = json(wxkit(&fx, &["storage", "snapshot"])?);
    assert_ne!(first["id"], second["id"]);
    fx.file(&format!("{prefix}/later.dat"), 500)?;
    let diff = json(wxkit(&fx, &["storage", "diff"])?);
    assert_eq!(diff["from"]["id"], first["id"]);
    assert_eq!(diff["to"]["id"], second["id"]);
    assert_eq!(diff["chats"][0]["username"], GROUP);
    Ok(())
}
