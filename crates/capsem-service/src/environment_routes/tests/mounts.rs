//! A revision that would clash with a VM's mounted folders is not applied.

use crate::tests::{insert_fake_instance_with_session_dir, make_test_state};
use capsem_logger::events::environment::request::EnvironmentRequestTarget;
use capsem_logger::events::EnvironmentRevisionParent;

#[tokio::test]
async fn applying_a_revision_whose_repository_meets_a_mount_is_refused() {
    let state = make_test_state();
    let session = state.run_dir.join("sessions/box");
    insert_fake_instance_with_session_dir(&state, "box", 1, session);
    let base = EnvironmentRevisionParent {
        environment_id: "00000000-0000-4000-8000-000000000001".into(),
        revision_id: "00000000-0000-4000-8000-000000000002".into(),
    };
    let generation = {
        let mut instances = state.instances.lock().unwrap();
        let instance = instances.get_mut("box").unwrap();
        let mut binding = crate::environment_launch::EnvironmentBinding::starting(base.clone(), "digest".into());
        binding.acknowledged = true;
        instance.environment = Some(binding);
        instance.mounts = vec![capsem_api::HostMount {
            source: "/home/me/project".into(),
            target: "/workspace/src".into(),
            read_only: false,
        }];
        let generation = instance.generation.to_string();
        drop(instances);
        generation
    };
    let mut specification: capsem_config::environment::EnvironmentSpecification =
        toml::from_str("name='tools'").unwrap();
    specification.repositories = vec![capsem_config::environment::EnvironmentRepository {
        url: "https://example.com/tool.git".into(),
        reference: "main".into(),
        resolved_commit: "0".repeat(40),
        destination: "src/tool".into(),
    }];
    let review = capsem_service::environment_revisions::ReviewedEnvironmentChange {
        base,
        target: EnvironmentRequestTarget {
            session_id: "box".into(),
            generation,
        },
        specification: Box::new(specification),
    };
    let error = crate::environment_routes::application::validate(&state, review)
        .await
        .err()
        .expect("refused");
    let text = error.to_string();
    assert!(text.contains("/workspace/src") && text.contains("src/tool"), "{text}");
    assert_eq!(
        crate::environment_routes::mutation_error(error).status,
        axum::http::StatusCode::CONFLICT
    );
}
