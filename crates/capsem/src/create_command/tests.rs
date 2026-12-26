use super::*;
use crate::container_image::Workload;
use crate::{Cli, Commands, SessionCommands};
use clap::Parser;

#[test]
fn create_image_takes_everything_after_the_image_as_its_command() {
    let cli = Cli::parse_from([
        "capsem",
        "create",
        "-n",
        "cache",
        "-p",
        "0:6379",
        "--image",
        "docker://redis:7-alpine",
        "redis-server",
        "--save",
        "",
        "-p",
        "7",
    ]);
    match cli.command.unwrap() {
        Commands::Session(SessionCommands::Create(CreateArgs { name, from, image, .. })) => {
            assert_eq!(name.as_deref(), Some("cache"));
            assert_eq!(from, None, "--image is an OCI image, not a clone source");
            assert_eq!(image.publish.len(), 1, "options go before the image");
            let workload = Workload::of(&image, &[]).unwrap().unwrap();
            assert_eq!(workload.reference, "docker://redis:7-alpine");
            assert_eq!(workload.args, ["redis-server", "--save", "", "-p", "7"]);
        }
        _ => panic!("expected Create with --image"),
    }
}

#[test]
fn image_only_flags_do_not_mix_with_plain_create() {
    for argv in [
        vec!["capsem", "create", "redis-server"],
        vec!["capsem", "create", "--image"],
    ] {
        assert!(Cli::try_parse_from(&argv).is_err(), "accepted {argv:?}");
    }
    for argv in [
        ["capsem", "create", "-p", "0:80"],
        ["capsem", "create", "--registry-user", "me"],
    ] {
        let Commands::Session(SessionCommands::Create(args)) = Cli::parse_from(argv).command.unwrap() else {
            panic!("expected Create")
        };
        assert!(Workload::of(&args.image, &args.env).is_err(), "accepted {argv:?}");
    }
}

#[test]
fn following_automatic_image_updates_requires_a_saved_environment_and_no_clone_source() {
    let revision = "00000000-0000-4000-8000-000000000001@00000000-0000-4000-8000-000000000002";
    let valid = ["capsem", "create", "--follow-image-updates", "--environment", revision];
    let Commands::Session(SessionCommands::Create(args)) = Cli::parse_from(valid).command.unwrap() else {
        panic!("expected Create")
    };
    assert!(args.follow_image_updates && args.environment.is_some());
    assert!(Cli::try_parse_from(["capsem", "create", "--follow-image-updates"]).is_err());
    assert!(Cli::try_parse_from(valid.into_iter().chain(["--from", "source"])).is_err());
}

mod against_the_service {
    use super::super::*;
    use crate::client::tests::fake_service::FakeService;
    use crate::container_image::{ImageArgs, Workload};
    use crate::{Cli, Commands, SessionCommands};
    use clap::Parser;
    use serde_json::json;

    fn created(id: &str) -> serde_json::Value {
        json!({"id": id, "name": id, "status": "Running", "available_actions": []})
    }

    fn args(argv: &[&str]) -> CreateArgs {
        let argv = ["capsem", "create"].iter().chain(argv).copied();
        match Cli::parse_from(argv).command.unwrap() {
            Commands::Session(SessionCommands::Create(args)) => args,
            _ => panic!("expected Create"),
        }
    }

    #[tokio::test]
    async fn create_asks_for_what_was_given_and_leaves_the_rest_to_the_service() {
        let service = FakeService::start();
        let selection = json!({"id":"vm-1","generation":null,"running":false,"environment":null});
        service
            .route(
                "GET",
                "/vms/keep/readiness",
                200,
                json!({"selection":selection,"startup_timeout_seconds":0}),
            )
            .route("POST", "/vms/create", 200, created("vm-1"));

        create(
            &service.client,
            &args(&["-e", "A=1", "-l", "suite=eval", "--network", "team"]),
        )
        .await
        .unwrap();
        create(&service.client, &args(&["-n", "keep", "--ram", "2", "--cpu", "3"]))
            .await
            .unwrap();
        create(&service.client, &args(&["--from", "keep"])).await.unwrap();

        let bodies: Vec<_> = service
            .find("POST", "/vms/create")
            .iter()
            .map(|request| request.json())
            .collect();
        assert_eq!(
            bodies[0],
            json!({"name": null, "persistent": false, "env": {"A": "1"}, "labels": {"suite": "eval"}, "networks": ["team"]})
        );
        assert_eq!(
            bodies[1],
            json!({"name": "keep", "ram_mb": 2048, "cpus": 3, "persistent": true})
        );
        assert_eq!(bodies[2]["persistent"], true, "a clone keeps its source's state");
        assert_eq!(bodies[2]["expected_source"], selection);
    }

    #[tokio::test]
    async fn an_image_that_cannot_start_does_not_leave_its_vm_behind() {
        let service = FakeService::start();
        service
            .route(
                "GET",
                "/vms/vm-9/container",
                200,
                json!({"state": "failed", "image": "docker://redis:7", "error": "pull docker://redis:7: no route"}),
            )
            .once("DELETE", "/vms/vm-9/delete", 200, json!({"success": true}))
            .route("DELETE", "/vms/vm-9/delete", 500, json!({"error": "delete stuck"}));
        let image = ImageArgs {
            image: vec!["docker://redis:7".into()],
            ..ImageArgs::default()
        };
        let workload = Workload::of(&image, &[]).unwrap().unwrap();
        let vm: ProvisionResponse = serde_json::from_value(created("vm-9")).unwrap();

        let error = start_image(&service.client, &vm, &workload).await.unwrap_err();
        assert!(format!("{error:#}").contains("no route"), "{error:#}");
        assert_eq!(service.find("DELETE", "/vms/vm-9/delete").len(), 1);

        let error = start_image(&service.client, &vm, &workload).await.unwrap_err();
        let reported = format!("{error:#}");
        assert!(
            reported.contains("no route") && reported.contains("delete stuck"),
            "{reported}"
        );
    }

    #[tokio::test]
    async fn create_image_sends_the_container_and_publishes_once_launched() {
        let service = FakeService::start();
        service
            .route("POST", "/vms/create", 200, created("vm-3"))
            .once(
                "GET",
                "/vms/vm-3/container",
                200,
                json!({"state": "pulling", "image": "docker://redis:7"}),
            )
            .route(
                "GET",
                "/vms/vm-3/container",
                200,
                json!({"state": "starting", "image": "docker://redis:7", "digest": "sha256:ab"}),
            )
            .route(
                "POST",
                "/vms/vm-3/exposures",
                200,
                json!({"id": "4100", "host_port": 4100, "guest_port": 6379, "target": "container", "access": "loopback_tcp"}),
            );
        create(
            &service.client,
            &args(&[
                "-e",
                "A=1",
                "-p",
                "0:6379",
                "--image",
                "docker://redis:7",
                "redis-server",
            ]),
        )
        .await
        .unwrap();

        let body = service.find("POST", "/vms/create")[0].json();
        assert_eq!(
            body["container"],
            json!({"image": "docker://redis:7", "args": ["redis-server"], "env": {"A": "1"}, "attach": false})
        );
        assert!(
            body.get("env").is_none(),
            "with an image the environment is the container's"
        );
        assert_eq!(service.find("GET", "/vms/vm-3/container").len(), 2);
        assert_eq!(
            service.find("POST", "/vms/vm-3/exposures")[0].json(),
            json!({"guest_port": 6379, "host_port": 0, "target": "container", "access": "loopback_tcp"})
        );
        assert!(service.find("DELETE", "/vms/vm-3/delete").is_empty());
    }

    #[tokio::test]
    async fn the_overview_command_sends_its_mount_and_start_directory() {
        let service = FakeService::start();
        service.route("POST", "/vms/create", 200, created("vm-1")).route(
            "GET",
            "/vms/vm-1/container",
            200,
            json!({"state": "running", "image": "claude-code"}),
        );
        let command = args(&[
            "-n",
            "my-app",
            "--workdir",
            "/workspace/my-app",
            "--mount",
            "~/src/my-app:/workspace/my-app",
            "--image",
            "claude-code",
        ]);
        create(&service.client, &command).await.unwrap();
        let body = service.find("POST", "/vms/create")[0].json();
        let home = std::env::var("HOME").unwrap();
        assert_eq!(
            body["mounts"],
            json!([{"source": format!("{home}/src/my-app"), "target": "/workspace/my-app", "read_only": false}])
        );
        assert_eq!(body["container"]["workdir"], "/workspace/my-app");
    }

    #[tokio::test]
    async fn a_mount_needs_a_workload_and_a_start_directory_needs_an_image() {
        const SELECTED: &str = "00000000-0000-4000-8000-000000000001@00000000-0000-4000-8000-000000000002";
        let service = FakeService::start();
        for (argv, expected) in [
            (vec!["--mount", "/src:/workspace/app"], "--mount needs --image"),
            (vec!["--workdir", "/workspace/app"], "--workdir needs --image"),
            (
                vec!["--from", "base", "--workdir", "/workspace/app"],
                "--workdir needs --image",
            ),
        ] {
            let error = create(&service.client, &args(&argv)).await.unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{argv:?}: {error:#}");
        }
        assert!(service.calls().is_empty(), "{:?}", service.calls());
        let refused = Cli::try_parse_from(["capsem", "create", "--environment", SELECTED, "--workdir", "/w"]);
        assert!(refused.is_err(), "a saved environment cannot take a start directory");
    }

    #[tokio::test]
    async fn a_saved_environment_and_a_clone_source_take_mounts_without_an_image() {
        const SELECTED: &str = "00000000-0000-4000-8000-000000000001@00000000-0000-4000-8000-000000000002";
        let service = FakeService::start();
        let selection = json!({"id":"vm-1","generation":null,"running":false,"environment":null});
        service
            .route(
                "GET",
                "/vms/base/readiness",
                200,
                json!({"selection":selection,"startup_timeout_seconds":0}),
            )
            .route(
                "GET",
                "/environments/00000000-0000-4000-8000-000000000001/revisions/00000000-0000-4000-8000-000000000002/readiness",
                200,
                json!({"environment": {"environment_id": "00000000-0000-4000-8000-000000000001",
                    "revision_id": "00000000-0000-4000-8000-000000000002"}, "startup_timeout_seconds": 0}),
            )
            .route("POST", "/vms/create", 200, created("vm-2"));
        for source in [["--environment", SELECTED], ["--from", "base"]] {
            let mut argv = source.to_vec();
            argv.extend(["--mount", "/src/a:/workspace/a", "--mount", "/src/b:/opt/b:ro"]);
            create(&service.client, &args(&argv)).await.unwrap();
        }
        for request in service.find("POST", "/vms/create") {
            assert_eq!(
                request.json()["mounts"],
                json!([
                    {"source": "/src/a", "target": "/workspace/a", "read_only": false},
                    {"source": "/src/b", "target": "/opt/b", "read_only": true}
                ])
            );
        }
        assert_eq!(service.find("POST", "/vms/create").len(), 2);
    }

    #[test]
    fn the_help_text_says_where_the_mount_options_go() {
        let help = Cli::try_parse_from(["capsem", "create", "--help"])
            .err()
            .unwrap()
            .to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        for expected in [
            "--mount <HOST:GUEST[:ro]>",
            "--workdir <PATH>",
            "--mount and --workdir go before --image",
        ] {
            assert!(help.contains(expected), "{expected}: {help}");
        }
    }

    #[tokio::test]
    async fn create_and_fork_reject_malformed_labels_and_dispatch_fork_labels() {
        let service = FakeService::start();
        let mut sandbox = capsem_api::SandboxInfo::new("vm-1".into(), 1, capsem_api::VmLifecycleState::Running, true);
        sandbox.name = Some("vm-1".into());
        let selection = json!({"id":"vm-1","generation":null,"running":false,"environment":null});
        service
            .route("GET", "/vms/list", 200, json!({"sandboxes": [sandbox]}))
            .route(
                "GET",
                "/vms/vm-1/readiness",
                200,
                json!({"selection":selection,"startup_timeout_seconds":0}),
            )
            .route(
                "POST",
                "/vms/vm-1/fork",
                200,
                json!({"id": "vm-2", "name": "img-1", "size_bytes": 1048576}),
            );

        let err = create(&service.client, &args(&["-l", "malformed"])).await.unwrap_err();
        assert!(format!("{err:#}").contains("KEY=VALUE"), "{err:#}");
        assert!(service.find("POST", "/vms/create").is_empty());

        let err = fork(&service.client, "vm-1", "img-1", None, &["malformed".into()])
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("KEY=VALUE"), "{err:#}");
        assert!(service.find("POST", "/vms/vm-1/fork").is_empty());

        fork(
            &service.client,
            "vm-1",
            "img-1",
            Some("eval snapshot"),
            &["suite=eval".into(), "tier=fast".into()],
        )
        .await
        .unwrap();
        assert_eq!(
            service.find("POST", "/vms/vm-1/fork")[0].json(),
            json!({
                "name": "img-1",
                "description": "eval snapshot",
                "labels": {"suite": "eval", "tier": "fast"},
                "expected": selection
            })
        );
    }
}

#[test]
fn a_clone_source_takes_a_new_image() {
    let cli = Cli::parse_from([
        "capsem",
        "create",
        "--from",
        "base",
        "-l",
        "k=v",
        "--label",
        "suite=eval",
        "--image",
        "docker://redis",
    ]);
    let Commands::Session(SessionCommands::Create(args)) = cli.command.unwrap() else {
        panic!("expected Create")
    };
    assert_eq!(args.from.as_deref(), Some("base"));
    assert_eq!(args.label, ["k=v", "suite=eval"]);
    assert_eq!(args.image.image, ["docker://redis"]);
}
