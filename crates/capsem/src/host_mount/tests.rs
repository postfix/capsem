use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use super::*;

fn mount(value: &str) -> HostMount {
    parse(value, Some(Path::new("/home/op"))).unwrap_or_else(|error| panic!("{value:?}: {error}"))
}

fn refused(value: &str) -> String {
    match parse(value, Some(Path::new("/home/op"))) {
        Ok(mount) => panic!("{value:?} was accepted as {mount:?}"),
        Err(error) => error,
    }
}

#[test]
fn a_mount_is_split_at_its_last_colon_after_one_trailing_ro() {
    for (value, source, target, read_only) in [
        ("/src/app:/workspace/app", "/src/app", "/workspace/app", false),
        ("/src/app:/workspace/app:ro", "/src/app", "/workspace/app", true),
        ("/src/a:b:c:/workspace/app", "/src/a:b:c", "/workspace/app", false),
        ("/src/ro:/opt/ro", "/src/ro", "/opt/ro", false),
        ("/src/app:ro:/workspace/app:ro", "/src/app:ro", "/workspace/app", true),
        (
            "/src/my app, v2:/workspace/app",
            "/src/my app, v2",
            "/workspace/app",
            false,
        ),
        // Spaces are part of the folder's name and are never trimmed.
        ("/src/app :/workspace/app", "/src/app ", "/workspace/app", false),
        ("/src/données:/workspace/app", "/src/données", "/workspace/app", false),
    ] {
        let parsed = mount(value);
        assert_eq!(
            (parsed.source.as_str(), parsed.target.as_str(), parsed.read_only),
            (source, target, read_only),
            "{value:?}"
        );
    }
}

#[test]
fn the_host_side_resolves_the_home_folder_and_relative_paths() {
    let cwd = std::env::current_dir().unwrap();
    let cwd = cwd.to_str().unwrap();
    for (value, source) in [
        ("~:/workspace/app", "/home/op".to_owned()),
        ("~/src/my-app:/workspace/app", "/home/op/src/my-app".to_owned()),
        ("src/app:/workspace/app", format!("{cwd}/src/app")),
        ("./app:/workspace/app", format!("{cwd}/app")),
        (".:/workspace/app", cwd.to_owned()),
        // The service resolves the path, links included, so `..` is left to it.
        ("../app:/workspace/app", format!("{cwd}/../app")),
        ("/a/../b:/workspace/app", "/a/../b".to_owned()),
        // Only `~` and `~/` are the operator's home; a shell expands `~user`.
        ("~other:/workspace/app", format!("{cwd}/~other")),
    ] {
        assert_eq!(mount(value).source, source, "{value:?}");
    }
}

#[test]
fn a_mount_needs_both_sides_and_an_absolute_target() {
    for value in ["", "/src", "/src:ro", "/src:", ":/workspace/app", "~/src"] {
        assert!(refused(value).contains("HOST:GUEST"), "{value:?}");
    }
    for value in ["/src:workspace/app", "/src:/workspace/app:rw"] {
        assert!(refused(value).contains("absolute"), "{value:?}");
    }
}

#[test]
fn a_path_that_is_not_utf8_is_refused_and_never_altered() {
    let odd = PathBuf::from(OsString::from_vec(b"/home/\xff".to_vec()));
    let error = parse("~/app:/workspace/app", Some(&odd)).unwrap_err();
    assert!(error.contains("UTF-8"), "{error}");
    assert!(parse("~/app:/workspace/app", None).unwrap_err().contains("HOME"));
    assert_eq!(parse("/a:/workspace/app", None).unwrap().source, "/a");

    let argument = OsString::from_vec(b"/src/\xff:/workspace/app".to_vec());
    let argv = ["capsem", "create", "--mount"].map(OsString::from);
    let parsed = <crate::Cli as clap::Parser>::try_parse_from(argv.into_iter().chain([argument]));
    let error = parsed.err().expect("a source that is not UTF-8 was accepted");
    assert_eq!(error.kind(), clap::error::ErrorKind::InvalidUtf8, "{error}");
}
