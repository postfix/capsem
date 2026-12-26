//! The source rules, always against a temporary home.

use crate::host_mounts::sources::{open_source, Rules};
use axum::http::StatusCode;
use capsem_service::errors::AppError;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};

const SECRET: [&str; 16] = [
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".config/gcloud",
    ".config/gh",
    ".password-store",
    ".local/share/keyrings",
    "Library/Keychains",
    ".mozilla",
    ".config/google-chrome",
    ".config/chromium",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Firefox",
];
const READ_ONLY: [&str; 6] = [
    ".config/autostart",
    ".config/systemd",
    "Library/LaunchAgents",
    ".config/git",
    ".config/fish",
    ".local/bin",
];

struct Fixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    rules: Rules,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let home = root.join("home");
        std::fs::create_dir(&home).unwrap();
        let rules = Rules {
            homes: vec![home],
            capsem: ["state/capsem", "state/run", "state/assets", "state/uds"]
                .map(|name| root.join(name))
                .into(),
            rule_files: Vec::new(),
            programs: Vec::new(),
        };
        Self {
            _directory: directory,
            root,
            rules,
        }
    }

    fn directory(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    fn mount(&self, path: &Path, writable: bool) -> Result<Option<String>, AppError> {
        let (source, folder, _) = open_source(path.to_str().unwrap(), writable, false)?;
        self.rules.check(&source, &folder)
    }

    fn refused(&self, path: &Path, writable: bool, part: &str) {
        let error = self
            .mount(path, writable)
            .expect_err(&format!("{} must be refused", path.display()));
        assert_eq!(error.status, StatusCode::BAD_REQUEST, "{}", error.body.error);
        assert!(
            error.body.error.contains(part),
            "{} does not say {part:?}",
            error.body.error
        );
    }

    fn accepted(&self, path: &Path, writable: bool) {
        match self.mount(path, writable) {
            Ok(None) => {}
            other => panic!(
                "{} must be accepted: {:?}",
                path.display(),
                other.map_err(|error| error.body.error)
            ),
        }
    }
}

#[test]
fn a_project_folder_is_accepted_and_its_path_is_resolved_once() {
    let fixture = Fixture::new();
    let project = fixture.directory("home/work/project");
    fixture.accepted(&project, true);
    let link = fixture.root.join("home/link");
    symlink(&project, &link).unwrap();
    let (source, ..) = open_source(link.to_str().unwrap(), true, false).unwrap();
    assert_eq!(source, project.to_str().unwrap());

    open_source(project.to_str().unwrap(), true, true).unwrap();
    for stored in [link, fixture.root.join("home/gone")] {
        let error = open_source(stored.to_str().unwrap(), true, true).unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert!(
            error.body.error.contains(stored.to_str().unwrap()),
            "{}",
            error.body.error
        );
    }
}

#[test]
fn a_source_that_is_not_an_own_folder_with_a_plain_path_is_refused() {
    let fixture = Fixture::new();
    let file = fixture.root.join("home/file");
    std::fs::write(&file, "").unwrap();
    fixture.refused(&fixture.root.join("home/gone"), false, "cannot open");
    fixture.refused(&file, false, "cannot open");
    fixture.refused(Path::new("/usr"), false, "not owned by you");
    for name in [b"with\nnewline".as_slice(), b"not-utf8-\xff"] {
        let path = fixture.root.join("home").join(std::ffi::OsStr::from_bytes(name));
        std::fs::create_dir(&path).unwrap();
        let link = fixture.root.join("home/to-odd-name");
        let _ = std::fs::remove_file(&link);
        symlink(&path, &link).unwrap();
        fixture.refused(&link, false, "not UTF-8 or has a control character");
    }
}

#[test]
fn the_root_the_home_folder_and_its_parents_are_refused() {
    let mut fixture = Fixture::new();
    let project = fixture.directory("home/project");
    fixture.refused(Path::new("/"), false, "");
    for path in [fixture.root.join("home"), fixture.root.clone()] {
        fixture.refused(&path, false, "home folder");
    }
    let second = fixture.directory("password-home");
    fixture.rules.homes.push(second.clone());
    fixture.refused(&second, false, "home folder");
    fixture.rules.homes.clear();
    fixture.refused(&project, false, "cannot be found");
}

#[test]
fn capsems_own_folders_are_refused_even_read_only() {
    let fixture = Fixture::new();
    for name in ["state/capsem", "state/run", "state/assets", "state/uds"] {
        let owned = fixture.directory(name);
        let inside = fixture.directory(&format!("{name}/inside"));
        for path in [&owned, &inside] {
            fixture.refused(path, false, "Capsem's own folder");
        }
    }
    fixture.refused(&fixture.root.join("state"), false, "Capsem's own folder");
}

#[test]
fn every_secret_folder_is_refused_with_what_holds_it_and_what_is_inside() {
    for name in SECRET {
        let fixture = Fixture::new();
        let secret = fixture.directory(&format!("home/{name}"));
        let inside = fixture.directory(&format!("home/{name}/inside"));
        fixture.refused(&secret, false, "secret folder");
        fixture.refused(&inside, false, "secret folder");
        let parent = secret.parent().unwrap();
        if parent != fixture.root.join("home") {
            fixture.refused(parent, false, "secret folder");
        }
    }
}

#[test]
fn a_secret_folder_that_is_a_link_protects_both_the_link_and_its_target() {
    let fixture = Fixture::new();
    let vault = fixture.directory("vault/keys");
    fixture.directory("home/Library");
    symlink(&vault, fixture.root.join("home/Library/Keychains")).unwrap();
    fixture.refused(&vault, false, "Keychains");
    fixture.refused(&fixture.root.join("vault"), false, "Keychains");
    fixture.refused(&fixture.root.join("home/Library"), false, "Keychains");
}

#[test]
fn a_missing_secret_folder_keeps_its_nearest_existing_parent_from_being_mounted() {
    let fixture = Fixture::new();
    let other = fixture.directory("home/.config/other");
    fixture.refused(&fixture.root.join("home/.config"), false, "secret folder");
    fixture.accepted(&other, true);
}

#[test]
fn folders_the_host_runs_from_are_refused_only_when_writable() {
    for name in READ_ONLY {
        let fixture = Fixture::new();
        for secret in SECRET {
            fixture.directory(&format!("home/{secret}"));
        }
        let listed = fixture.directory(&format!("home/{name}"));
        let inside = fixture.directory(&format!("home/{name}/inside"));
        for path in [&listed, &inside] {
            fixture.refused(path, true, "use :ro");
            fixture.refused(path, true, name);
            fixture.accepted(path, false);
        }
    }
}

#[test]
fn an_agents_settings_folder_is_writable_with_a_warning() {
    for name in [".claude", ".codex", ".gemini"] {
        let fixture = Fixture::new();
        let listed = fixture.directory(&format!("home/{name}"));
        let inside = fixture.directory(&format!("home/{name}/skills"));
        for path in [&listed, &inside] {
            let warning = fixture.mount(path, true).map_err(|error| error.body.error).unwrap();
            assert_eq!(
                warning.as_deref(),
                Some(
                    format!(
                        "{} is mounted writable. Programs in the VM can add code there that runs on this computer \
                         without a further step. Use :ro unless you need to write to it.",
                        path.display()
                    )
                    .as_str()
                )
            );
            fixture.accepted(path, false);
        }
    }
}

#[test]
fn a_writable_mount_may_not_hold_capsems_rules_or_programs() {
    let mut fixture = Fixture::new();
    let project = fixture.directory("home/project");
    let config = fixture.directory("home/project/config");
    let elsewhere = fixture.directory("home/elsewhere/rules");
    std::fs::write(elsewhere.join("sigma.yml"), "").unwrap();
    let link_folder = fixture.directory("home/links");
    symlink(elsewhere.join("sigma.yml"), link_folder.join("sigma.yml")).unwrap();
    fixture.rules.rule_files = vec![config.join("missing/corp.toml"), link_folder.join("sigma.yml")];
    for path in [&project, &config, &elsewhere, &link_folder] {
        fixture.refused(path, true, "Capsem's rules");
        fixture.accepted(path, false);
    }

    let target = fixture.directory("home/checkout/target");
    std::fs::write(target.join("capsem-process"), "").unwrap();
    fixture.rules.rule_files.clear();
    fixture.rules.programs = vec![target.join("capsem-process")];
    for path in [&fixture.root.join("home/checkout"), &target] {
        fixture.refused(path, true, "use :ro or an installed Capsem");
        fixture.accepted(path, false);
    }
}

#[test]
fn a_protected_path_that_cannot_be_checked_refuses_the_mount() {
    let mut fixture = Fixture::new();
    let project = fixture.directory("home/project");
    let looping = fixture.root.join("home/.aws");
    symlink(&looping, &looping).unwrap();
    fixture.refused(&project, false, "cannot check");
    std::fs::remove_file(&looping).unwrap();

    let locked = fixture.directory("locked");
    fixture.rules.capsem.push(locked.join("run"));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let outcome = fixture.mount(&project, false);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(outcome.unwrap_err().body.error.contains("cannot check"));
}
