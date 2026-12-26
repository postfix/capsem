#[cfg(feature = "schema")]
mod schema;

mod corporate_plugins;

#[test]
fn mount_access_values_are_the_settings_choices() {
    let values = [
        (crate::MountAccess::Allowed, "allowed"),
        (crate::MountAccess::ReadOnly, "read_only"),
        (crate::MountAccess::Forbidden, "forbidden"),
    ];
    for (access, wire) in values {
        assert_eq!(serde_json::to_value(access).unwrap(), wire);
        assert_eq!(
            serde_json::from_value::<crate::MountAccess>(wire.into()).unwrap(),
            access
        );
    }
    assert!(serde_json::from_value::<crate::MountAccess>("readonly".into()).is_err());
    let definitions = crate::setting_definitions();
    let setting = definitions.iter().find(|d| d.id == "vm.mounts.access").unwrap();
    assert_eq!(setting.metadata.choices, values.map(|(_, wire)| wire));
}
