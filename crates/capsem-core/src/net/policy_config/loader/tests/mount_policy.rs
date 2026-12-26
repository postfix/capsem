//! `vm.mounts.access` and the files that define Capsem's rules. No failure may
//! read as "allowed".

use super::*;
use std::os::unix::fs::PermissionsExt;

const RULE: &str = "[profiles.rules.example]\nname = 'example'\naction = 'block'\nmatch = 'has(http.host)'\n";

fn access(value: &str) -> String {
    format!("[settings]\n\"vm.mounts.access\" = {{ value = {value}, modified = \"2026-01-01T00:00:00Z\" }}\n")
}

fn write(path: &Path, content: &str) {
    std::fs::write(path, content).unwrap();
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn refused_by_permissions() -> bool {
    capsem_foundation::unix::process::current_uid() != 0
}

/// The public readers look at the process environment, so these run one at a
/// time with it redirected and restored.
pub(super) struct Environment {
    previous_corp: Option<std::ffi::OsString>,
    _paths: capsem_foundation::paths::CapsemPathsGuard,
    _lock: tokio::sync::MutexGuard<'static, ()>,
}

impl Environment {
    pub(super) fn new(home: &Path, corp: &Path) -> Self {
        let lock = crate::credential_broker::TEST_ENV_LOCK.blocking_lock();
        let previous_corp = std::env::var_os("CAPSEM_CORP_CONFIG");
        let paths = capsem_foundation::paths::CapsemPathsGuard::redirect(home);
        std::env::set_var("CAPSEM_CORP_CONFIG", corp);
        Self {
            previous_corp,
            _paths: paths,
            _lock: lock,
        }
    }

    /// The standard corporate paths: nothing names one.
    pub(super) fn unnamed(home: &Path) -> Self {
        let environment = Self::new(home, Path::new("unused"));
        std::env::remove_var("CAPSEM_CORP_CONFIG");
        environment
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        match self.previous_corp.take() {
            Some(value) => std::env::set_var("CAPSEM_CORP_CONFIG", value),
            None => std::env::remove_var("CAPSEM_CORP_CONFIG"),
        }
    }
}

#[test]
fn mount_access_takes_the_default_the_users_value_and_the_corporate_override() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("settings.toml");
    let corp = root.path().join("corp.toml");
    write(&corp, "");
    assert_eq!(mount_access_from_paths(None, &[]), Ok(MountAccess::Allowed));
    for (value, expected) in [
        ("\"allowed\"", MountAccess::Allowed),
        ("\"read_only\"", MountAccess::ReadOnly),
        ("\"forbidden\"", MountAccess::Forbidden),
    ] {
        write(&user, &access(value));
        let paths = std::slice::from_ref(&corp);
        assert_eq!(mount_access_from_paths(Some(&user), paths), Ok(expected), "{value}");
    }
    write(&user, &access("\"allowed\""));
    write(&corp, &access("\"read_only\""));
    let second = root.path().join("second.toml");
    write(&second, &access("\"forbidden\""));
    // The first corporate file that sets a key wins, as for every setting.
    assert_eq!(
        mount_access_from_paths(Some(&user), &[corp, second]),
        Ok(MountAccess::ReadOnly)
    );
}

#[test]
fn an_unknown_mount_access_value_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("policy.toml");
    for value in ["\"readonly\"", "\"Forbidden\"", "\"\"", "false", "[\"forbidden\"]"] {
        write(&file, &access(value));
        let error = mount_access_from_paths(Some(&file), &[]).unwrap_err();
        assert!(error.contains("vm.mounts.access"), "user {value}: {error}");
        let error = mount_access_from_paths(None, std::slice::from_ref(&file)).unwrap_err();
        assert!(error.contains("vm.mounts.access"), "corp {value}: {error}");
    }
}

#[test]
fn an_unreadable_or_broken_policy_file_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("policy.toml");
    write(&file, "broken = [");
    assert!(mount_access_from_paths(Some(&file), &[]).is_err());
    assert!(mount_access_from_paths(None, std::slice::from_ref(&file)).is_err());
    write(&file, &access("\"allowed\""));
    set_mode(&file, 0o000);
    let user = mount_access_from_paths(Some(&file), &[]);
    let corp = mount_access_from_paths(None, std::slice::from_ref(&file));
    set_mode(&file, 0o600);
    if refused_by_permissions() {
        assert!(user.is_err(), "{user:?}");
        assert!(corp.is_err(), "{corp:?}");
    }
}

#[test]
fn a_broken_rule_beside_forbidden_does_not_allow_mounts() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("policy.toml");
    write(
        &file,
        &format!(
            "{}\n[profiles.rules.broken]\nname = 'broken'\n",
            access("\"forbidden\"")
        ),
    );
    assert!(mount_access_from_paths(Some(&file), &[]).is_err());
    assert!(mount_access_from_paths(None, std::slice::from_ref(&file)).is_err());
}

#[test]
fn a_file_that_cannot_be_seen_is_not_taken_as_absent() {
    let root = tempfile::tempdir().unwrap();
    let absent = root.path().join("absent.toml");
    let dangling = root.path().join("dangling.toml");
    std::os::unix::fs::symlink(root.path().join("gone"), &dangling).unwrap();
    let closed = root.path().join("closed");
    std::fs::create_dir(&closed).unwrap();
    let hidden = closed.join("corp.toml");
    write(&hidden, &access("\"forbidden\""));
    let present = root.path().join("present.toml");
    write(&present, "");

    assert_eq!(
        present_files(&[absent.clone(), present.clone()], false),
        Ok(vec![present])
    );
    assert!(present_files(std::slice::from_ref(&absent), true).is_err());
    assert!(present_files(std::slice::from_ref(&dangling), false).is_err());
    set_mode(&closed, 0o000);
    let entered = present_files(std::slice::from_ref(&hidden), false);
    set_mode(&closed, 0o700);
    if refused_by_permissions() {
        assert!(entered.is_err(), "{entered:?}");
    }
}

#[test]
fn a_named_corporate_file_that_is_missing_or_hidden_refuses_the_request() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let closed = root.path().join("closed");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&closed).unwrap();
    let corp = closed.join("corp.toml");
    write(&corp, &access("\"read_only\""));

    let environment = Environment::new(&home, &corp);
    assert_eq!(load_mount_access(), Ok(MountAccess::ReadOnly));
    set_mode(&closed, 0o000);
    let hidden = (load_mount_access(), policy_file_paths());
    set_mode(&closed, 0o700);
    if refused_by_permissions() {
        assert!(hidden.0.is_err() && hidden.1.is_err(), "{hidden:?}");
    }
    std::fs::remove_file(&corp).unwrap();
    let error = load_mount_access().unwrap_err();
    assert!(error.contains("corp.toml"), "{error}");
    assert!(policy_file_paths().is_err());
    drop(environment);
}

#[test]
fn policy_files_are_listed_with_each_files_own_rule_files() {
    let root = tempfile::tempdir().unwrap();
    let mut documents = Vec::new();
    for name in ["user", "system", "local"] {
        let folder = root.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join(format!("{name}.toml"));
        write(&file, "[rule_files]\nenforcement = 'rules.toml'\nsigma = 'sigma.yml'\n");
        documents.push((folder, file));
    }
    // Named rule files are listed without being read: the list does not come
    // from the merged policy, which keeps only the first reference.
    let corp = [documents[1].1.clone(), documents[2].1.clone()];
    let listed = policy_file_paths_from(Some(&documents[0].1), &corp).unwrap();
    let expected: Vec<_> = documents
        .iter()
        .flat_map(|(folder, file)| [file.clone(), folder.join("rules.toml"), folder.join("sigma.yml")])
        .collect();
    assert_eq!(listed, expected);
    write(&documents[2].1, "broken = [");
    assert!(policy_file_paths_from(None, &corp).is_err());
}

#[test]
fn corporate_files_with_their_own_relative_rule_files_keep_their_restriction() {
    let root = tempfile::tempdir().unwrap();
    let mut corp = Vec::new();
    for (name, value) in [("system", None), ("local", Some("\"forbidden\""))] {
        let folder = root.path().join(name);
        std::fs::create_dir(&folder).unwrap();
        write(&folder.join("rules.toml"), &RULE.replace("example", name));
        let file = folder.join("corp.toml");
        let setting = value.map(access).unwrap_or_default();
        write(&file, &format!("[rule_files]\nenforcement = 'rules.toml'\n{setting}"));
        corp.push(file);
    }
    assert_eq!(mount_access_from_paths(None, &corp), Ok(MountAccess::Forbidden));
}
