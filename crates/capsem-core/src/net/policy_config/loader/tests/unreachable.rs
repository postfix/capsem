//! A policy file that cannot be reached is not one that does not exist. Read
//! as absent, everything it restricts would be allowed.

use super::mount_policy::Environment;
use super::*;
use crate::net::policy_config::SettingsPolicyEdit;
use std::os::unix::fs::{symlink, PermissionsExt};

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn assert_refused<T: std::fmt::Debug>(result: Result<T, String>, path: &Path) {
    let error = result.expect_err("an unreachable file must refuse the load");
    assert!(error.contains(&path.display().to_string()), "{error}");
}

#[test]
fn a_corporate_file_that_is_a_link_to_nothing_refuses_the_load() {
    let home = tempfile::tempdir().unwrap();
    let corp = home.path().join("corp.toml");
    symlink(home.path().join("gone"), &corp).unwrap();

    let environment = Environment::unnamed(home.path());
    let unnamed = load_corp_policy_files();
    let managed = load_managed_session_policy();
    drop(environment);
    let environment = Environment::new(home.path(), &corp);
    let named = load_corp_policy_files();
    drop(environment);

    assert_refused(unnamed, &corp);
    assert_refused(managed, &corp);
    assert_refused(named, &corp);
}

#[test]
fn a_corporate_file_in_a_folder_that_cannot_be_searched_refuses_the_load() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let corp = home.join("corp.toml");
    std::fs::write(&corp, "").unwrap();

    let environment = Environment::unnamed(&home);
    set_mode(&home, 0o000);
    let loaded = load_corp_policy_files();
    set_mode(&home, 0o700);
    drop(environment);

    if capsem_foundation::unix::process::current_uid() != 0 {
        assert_refused(loaded, &corp);
    }
}

/// An edit would otherwise replace the link with a file of its own.
#[test]
fn a_settings_file_that_is_a_link_to_nothing_refuses_the_load_and_the_edit() {
    let home = tempfile::tempdir().unwrap();
    let settings = home.path().join("settings.toml");
    symlink(home.path().join("gone"), &settings).unwrap();

    let environment = Environment::unnamed(home.path());
    let loaded = load_policy_files();
    let edit = SettingsPolicyEdit::open(&settings).map(|_| ());
    drop(environment);

    assert_refused(loaded, &settings);
    assert_refused(edit, &settings);
}

#[test]
fn a_folder_that_is_a_link_to_nothing_refuses_the_load() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    symlink(root.path().join("gone"), &home).unwrap();

    let environment = Environment::unnamed(&home);
    let loaded = load_corp_policy_files();
    drop(environment);

    assert_refused(loaded, &home.join("corp.toml"));
}

#[test]
fn files_that_do_not_exist_stay_absent() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("never-made");

    let environment = Environment::unnamed(&home);
    let unnamed = load_policy_files();
    drop(environment);
    let environment = Environment::new(&home, &home.join("named.toml"));
    let named = load_policy_files();
    drop(environment);

    assert_eq!(unnamed, Ok((SettingsFile::default(), SettingsFile::default())));
    assert_eq!(named, Ok((SettingsFile::default(), SettingsFile::default())));
}
