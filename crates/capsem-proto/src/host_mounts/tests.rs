use super::*;

const GENERATION: &str = "fc120782-2272-4b3d-a2e6-a26ee2f8ab61";

#[test]
fn the_error_of_one_start_is_read_back_with_its_index() {
    let line = identity_error(GENERATION, 3);
    assert_eq!(line, format!("mount identity changed generation={GENERATION} index=3"));
    let log = format!("starting\nError: {line}\n\nCaused by:\n    No such file or directory (os error 2)\n");
    assert_eq!(identity_error_index(&log, GENERATION), Some(3));
}

#[test]
fn another_start_and_a_malformed_line_are_not_this_start() {
    let old = identity_error("00000000-0000-4000-8000-000000000001", 0);
    let log = format!("Error: {old}\nstarting again\nthread 'main' panicked\n");
    assert_eq!(identity_error_index(&log, GENERATION), None);
    for index in ["", "x", "-1", "256"] {
        let line = format!("mount identity changed generation={GENERATION} index={index}");
        assert_eq!(identity_error_index(&line, GENERATION), None, "{index:?}");
    }
    assert_eq!(identity_error_index("", GENERATION), None);
}
