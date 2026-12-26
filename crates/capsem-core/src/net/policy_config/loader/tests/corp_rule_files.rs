//! `[corp_rule_files]` is where administrators are told to put their rule
//! files. A file named there must be enforced with corporate authority, and one
//! that cannot be read must never read as "no rules".

use super::mount_policy::Environment;
use super::*;
use crate::net::policy_config::{ActivePolicyFile, CompiledSecurityRule, SecurityRuleAction};

fn write(path: &Path, content: &str) {
    std::fs::write(path, content).unwrap();
}

fn block(id: &str) -> String {
    format!("[corp.rules.{id}]\nname = '{id}'\naction = 'block'\nmatch = 'has(http.host)'\n")
}

fn detection(title: &str) -> String {
    format!(
        "title: {title}\nlevel: informational\nlogsource:\n  product: capsem\n  service: security_event\n\
         detection:\n  selection:\n    http.host: example.com\n  condition: selection\n\
         capsem:\n  action: block\n"
    )
}

/// The rules a VM would enforce under `corp_paths`, with no user settings.
fn enforced(corp_paths: &[PathBuf]) -> Result<Vec<CompiledSecurityRule>, String> {
    let (user, corp) = policy_files_from_paths(None, corp_paths)?;
    let active = ActivePolicyFile::from_settings_and_corp(&user, &corp)?;
    Ok(active.compile_security_rule_set()?.rules().to_vec())
}

fn rule<'a>(rules: &'a [CompiledSecurityRule], id: &str) -> &'a CompiledSecurityRule {
    rules
        .iter()
        .find(|rule| rule.rule_id == id)
        .unwrap_or_else(|| panic!("{id} is not enforced"))
}

#[test]
fn corporate_rule_files_are_enforced_with_corporate_authority() {
    let root = tempfile::tempdir().unwrap();
    let corp = root.path().join("corp.toml");
    write(&root.path().join("enforcement.toml"), &block("block_all"));
    write(&root.path().join("detection.yaml"), &detection("corp_sigma"));
    write(
        &corp,
        "[corp_rule_files]\nenforcement = 'enforcement.toml'\nsigma = 'detection.yaml'\n",
    );

    let rules = enforced(&[corp]).unwrap();
    for id in ["corp.rules.block_all", "profiles.rules.corp_sigma"] {
        let rule = rule(&rules, id);
        assert_eq!(rule.action, SecurityRuleAction::Block, "{id}");
        assert!(rule.corp_locked, "{id}");
        assert!(rule.priority <= -10, "{id}: {}", rule.priority);
    }
}

#[test]
fn a_missing_or_invalid_corporate_rule_file_refuses_the_policy() {
    let root = tempfile::tempdir().unwrap();
    let corp = root.path().join("corp.toml");
    for (key, name) in [("enforcement", "enforcement.toml"), ("sigma", "detection.yaml")] {
        write(&corp, &format!("[corp_rule_files]\n{key} = '{name}'\n"));
        let missing = enforced(std::slice::from_ref(&corp)).unwrap_err();
        assert!(
            missing.contains("failed to read") && missing.contains(name),
            "{missing}"
        );
        write(&root.path().join(name), "not = [ valid");
        let invalid = enforced(std::slice::from_ref(&corp)).unwrap_err();
        assert!(
            invalid.contains("failed to parse") && invalid.contains(name),
            "{invalid}"
        );
    }
}

/// A file that already named one pack under both keys, the only way it was
/// enforced, must still load.
#[test]
fn both_keys_add_their_rules_and_one_file_named_twice_loads_once() {
    let root = tempfile::tempdir().unwrap();
    let corp = root.path().join("corp.toml");
    write(&root.path().join("shared.toml"), &block("shared"));
    write(&root.path().join("corp-only.toml"), &block("corp_only"));
    write(
        &corp,
        "[rule_files]\nenforcement = 'shared.toml'\n[corp_rule_files]\nenforcement = 'corp-only.toml'\n",
    );
    let rules = enforced(std::slice::from_ref(&corp)).unwrap();
    rule(&rules, "corp.rules.shared");
    rule(&rules, "corp.rules.corp_only");

    write(
        &corp,
        "[rule_files]\nenforcement = 'shared.toml'\n[corp_rule_files]\nenforcement = 'shared.toml'\n",
    );
    rule(&enforced(&[corp]).unwrap(), "corp.rules.shared");
}

/// A host mount may not hold a file that defines Capsem's rules.
#[test]
fn corporate_rule_files_are_listed_as_policy_files() {
    let root = tempfile::tempdir().unwrap();
    let corp = root.path().join("corp.toml");
    write(
        &corp,
        "[corp_rule_files]\nenforcement = 'rules.toml'\nsigma = 'sigma.yml'\n",
    );

    let listed = policy_file_paths_from(None, std::slice::from_ref(&corp)).unwrap();

    assert_eq!(
        listed,
        [corp, root.path().join("rules.toml"), root.path().join("sigma.yml")]
    );
}

/// Settings locks, image policy and reporting are read through the display
/// view. A rule file that does not load must not take them away with it.
#[test]
fn a_broken_rule_file_keeps_the_rest_of_the_corporate_file_in_the_display_view() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    std::fs::create_dir(&home).unwrap();
    let corp = root.path().join("corp.toml");
    write(
        &corp,
        "[images]\nsources = ['registry.corp.example/*']\n\
         [corp_rule_files]\nenforcement = 'missing.toml'\nopen_telemetry = 'https://otel.corp.example'\n",
    );
    let environment = Environment::new(&home, &corp);

    let displayed = load_corp_files();
    let enforced = load_corp_policy_files();
    drop(environment);

    assert_eq!(displayed.images.unwrap().sources, ["registry.corp.example/*"]);
    assert_eq!(
        displayed.corp_rule_files.open_telemetry.as_deref(),
        Some("https://otel.corp.example")
    );
    assert!(enforced.unwrap_err().contains("missing.toml"));
}

#[test]
fn the_shipped_corporate_example_enforces_its_rule_files() {
    let corp = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/corp/corp.toml");

    let rules = enforced(&[corp]).unwrap();

    rule(&rules, "corp.rules.block_evil_example");
    rule(&rules, "profiles.rules.corp_example_destination_seen");
}

/// Loading these files grants corporate authority, which settings.toml has not.
#[test]
fn a_user_settings_file_cannot_name_corporate_rule_files() {
    let root = tempfile::tempdir().unwrap();
    let user = root.path().join("settings.toml");
    write(&root.path().join("rules.toml"), &block("block_all"));
    write(&user, "[corp_rule_files]\nenforcement = 'rules.toml'\n");

    let error = load_local_settings_file(&user).unwrap_err();

    assert!(error.contains("settings.toml cannot define corp"), "{error}");
}
