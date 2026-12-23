use super::*;
use crate::auth::tests::base_env;

fn fixture(token: &str) -> StoredTokens {
    StoredTokens {
        access_token: token.into(),
        refresh_token: format!("refresh-{token}"),
        id_token: String::new(),
        account_id: Some("fixture".into()),
        email: Some("fixture@example.org".into()),
        plan: Some("plus".into()),
        expires_at: 0,
    }
}

#[tokio::test]
async fn named_accounts_never_fall_back_and_cli_selection_is_temporary() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("freefall/auth.json");
    let codex = dir.path().join("auth.json");
    fs::write(&codex, r#"{"tokens":{"access_token":"codex"}}"#)?;
    save_stored_tokens(&path, &fixture("original"))?;
    let work = Accounts::default().edit_at(&path, AccountEdit::Add("Work".into()))?;
    let slot = TokenSlot {
        path: &path,
        profile: work.current.as_ref(),
    };
    let mut env = ResolveEnv {
        freefall_auth_path: Some(path.clone()),
        profile: work.current.clone(),
        access_token: Some("environment".into()),
        codex_home: Some(dir.path().to_owned()),
        ..base_env()
    };
    assert!(resolve_with(&env).await.is_err());
    assert!(inspect_status_with(&env).await.is_signed_out());
    slot.save_login(&fixture("work-secret"), false)?;
    let personal = work.edit_at(&path, AccountEdit::Add("Personal".into()))?;
    assert_eq!(Accounts::load_at(Some(&path), None, false)?, personal);
    let picked = Accounts::load_at(Some(&path), Some("work"), false)?;
    assert_eq!(picked.current, work.current);
    assert!(!format!("{picked:?}").contains("work-secret"));
    assert!(Accounts::load_at(Some(&path), Some("unknown"), false).is_err());
    assert_eq!(resolve_with(&env).await?.access_token(), "work-secret");
    let status = inspect_status_with(&env).await;
    assert_eq!(status.summary().unwrap().plan.as_deref(), Some("plus"));
    assert!(slot.sign_out()?);
    assert!(resolve_with(&env).await.is_err());
    assert!(inspect_status_with(&env).await.is_signed_out());
    env.access_token = None;
    assert!(resolve_with(&env).await.is_err());
    env.profile = Accounts::load_at(Some(&path), Some("default"), false)?.current;
    assert_eq!(resolve_with(&env).await?.access_token(), "original");
    assert_eq!(Accounts::load_at(Some(&path), None, false)?, personal);
    assert_eq!(
        fs::read_to_string(codex)?,
        r#"{"tokens":{"access_token":"codex"}}"#
    );
    Ok(())
}

#[test]
fn edits_preserve_other_tokens_and_detect_stale_or_failed_changes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("freefall/auth.json");
    save_stored_tokens(&path, &fixture("original"))?;
    let before = fs::read(&path)?;
    let first = Accounts::default().edit_at(&path, AccountEdit::Add("Work".into()))?;
    let old = TokenSlot {
        path: &path,
        profile: first.current.as_ref(),
    };
    let initial = fixture("one");
    old.save_login(&initial, false)?;
    let two = first.edit_at(&path, AccountEdit::Add("Second".into()))?;
    old.save_refresh(&initial, &fixture("changed"))?;
    assert_eq!(old.load()?.unwrap().access_token, "changed");
    assert_eq!(Accounts::load_at(Some(&path), None, false)?, two);
    assert!(old.save_refresh(&initial, &fixture("late")).is_err());
    assert!(first.edit_at(&path, AccountEdit::RemoveCurrent).is_err());

    let lock = fs::OpenOptions::new()
        .write(true)
        .open(path.with_file_name(".auth.lock"))?;
    let guard = acquire_lock(lock)?;
    assert!(two.edit_at(&path, AccountEdit::RemoveCurrent).is_err());
    drop(guard);
    assert_eq!(Accounts::load_at(Some(&path), None, false)?, two);
    let single = two.edit_at(&path, AccountEdit::RemoveCurrent)?;
    let selected = single.edit_at(&path, AccountEdit::Select(first.current.clone()))?;
    old.sign_out()?;
    assert!(
        old.save_refresh(&fixture("changed"), &fixture("late"))
            .is_err()
    );
    assert!(old.load()?.is_none());
    let empty = selected.edit_at(&path, AccountEdit::RemoveCurrent)?;
    assert_eq!(before, fs::read(&path)?);
    let new = empty.edit_at(&path, AccountEdit::Add("Work".into()))?;
    assert_ne!(first.current, new.current);
    assert!(old.save_login(&initial, false).is_err());
    assert!(old.load().is_err());
    Ok(())
}

#[test]
fn reject_ambiguous_names_and_invalid_store_without_replacing_data() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("auth.json");
    let accounts = Accounts::default().edit_at(&path, AccountEdit::Add("Work".into()))?;
    let before = fs::read(&path)?;
    for bad in ["", "  ", "Default", "wOrK", "../escape", "-option", "a\nb"] {
        assert!(
            accounts
                .edit_at(&path, AccountEdit::Add(bad.into()))
                .is_err()
        );
    }
    assert_eq!(fs::read(&path)?, before);
    let malformed = r#"{"selected":"missing","profiles":[],"default":null}"#;
    fs::write(&path, malformed)?;
    assert!(Accounts::load_at(Some(&path), None, false).is_err());
    assert!(accounts.edit_at(&path, AccountEdit::RemoveCurrent).is_err());
    assert_eq!(fs::read_to_string(path)?, malformed);
    Ok(())
}

#[test]
fn brief_lock_contention_retries_and_succeeds() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("freefall/auth.json");
    let first = Accounts::default().edit_at(&path, AccountEdit::Add("Work".into()))?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(path.with_file_name(".auth.lock"))?;
    let guard = acquire_lock(lock)?;
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(35));
        drop(guard);
    });
    let second = first.edit_at(&path, AccountEdit::Add("Personal".into()))?;
    releaser.join().unwrap();
    assert_eq!(second.profiles.len(), 2);
    assert_eq!(Accounts::load_at(Some(&path), None, false)?, second);
    Ok(())
}

#[cfg(unix)]
#[test]
fn reject_shared_or_linked_auth_files() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("freefall/auth.json");
    let accounts = Accounts::default().edit_at(&path, AccountEdit::Add("Test".into()))?;
    let link = dir.path().join("reference");
    symlink(&path, &link)?;
    assert!(Store::read(&link).is_err());
    fs::remove_file(&link)?;
    fs::hard_link(&path, &link)?;
    assert!(Store::read(&path).is_err());
    fs::remove_file(&link)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    assert!(Store::read(&path).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;

    // Lock file must also reject symlinks and shared permissions.
    let lock_path = path.with_file_name(".auth.lock");
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o644))?;
    assert!(
        accounts
            .edit_at(&path, AccountEdit::Add("Other".into()))
            .is_err()
    );
    fs::remove_file(&lock_path)?;
    symlink(&path, &lock_path)?;
    assert!(
        accounts
            .edit_at(&path, AccountEdit::Add("Other".into()))
            .is_err()
    );
    Ok(())
}
