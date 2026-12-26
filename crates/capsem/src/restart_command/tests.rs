use super::*;

#[test]
fn a_restart_prints_what_the_stop_could_not_guarantee() {
    let stopped = StopResponse {
        success: true,
        persistent: true,
        warnings: vec!["files may be lost".into()],
    };
    let mut out = Vec::new();
    write_stop_warnings(&stopped, &mut out);
    assert_eq!(String::from_utf8(out).unwrap(), "Warning: files may be lost\n");
    let quiet = StopResponse {
        warnings: Vec::new(),
        ..stopped
    };
    let mut out = Vec::new();
    write_stop_warnings(&quiet, &mut out);
    assert!(out.is_empty());
}
