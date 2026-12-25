# Task: mount a host folder in a VM

Add an option that mounts a folder from the host, live, in a new VM, on Linux
(KVM) and macOS (Apple Virtualization):

```sh
capsem create -n my-app --image claude-code --workdir /workspace/my-app \
  --mount ~/src/my-app:/workspace/my-app
```

Code locations refer to commit `62a2a0ebf`. Find them by symbol if lines moved.
This file is the task text; delete it before merging to `main`.

## Why

A coding agent needs the project's files. Today they can only be copied with
`capsem cp`. A bind mount or link into the VM's workspace is not an answer:

- `capsem delete` removes the session directory with `std::fs::remove_dir_all`
  (`crates/capsem-service/src/main.rs:502`), so a project mounted inside it is
  deleted with the VM.
- capsem refuses a link in place of the workspace, correctly, because a guest
  could plant one (`crates/capsem-core/src/session/workspace.rs`).
- [mydots](https://github.com/postfix/mydots/tree/master/capsem) works around
  this on Linux with two `bindfs`/bind mounts and mount namespaces. macOS has no
  equivalent, and the workaround depends on capsem's internal layout.

## Outcome

- The folder is its own VirtioFS share, outside the session directory. Deleting,
  purging, forking or uninstalling never touches it.
- The VM sees and changes the real files; the host sees each change, and the
  other way round.
- Without `--mount`, behaviour, wire format and stored records do not change.

## Before coding

1. Read `AGENTS.md` whole, then load the skills it names for this work:
   `/dev-sprint`, `/dev-rust-patterns`, `/dev-testing`, `/dev-testing-hypervisor`,
   `/ironbank`, `/site-architecture`, `/site-infra`.
2. Track the work in Sprinty, one subsprint per phase below. If the Sprinty tools
   are missing, report that and ask the owner how to track it; do not add
   planning files to the repository.
3. Work in a separate worktree. Write each test first and record its failing run.
4. Commit with your own Git identity. The author line in `AGENTS.md` names the
   upstream maintainer, not this fork.

Done when the sprint exists, or the owner has named an alternative.

## Decisions

Settled for this task. If the code makes one impossible, stop and report the
evidence with a recommendation instead of choosing another behaviour.

| # | Decision | Reason |
| --- | --- | --- |
| D1 | One extra VirtioFS share per mount, next to `capsem` and `capsem-image`. Tags `capsem-mount-0` to `capsem-mount-3`; at most 4 mounts. | Shares are fixed at boot. KVM gives share *i* MMIO slot 4 + *i* (`hypervisor/kvm/mod.rs`), so 4 mounts use slots 6 to 9. |
| D2 | CLI: repeatable `--mount HOST:GUEST[:ro]` on `create` and on `run` with an image. Remove one trailing `:ro`, then split at the last `:`. `GUEST` is required and must not contain `:`. | One way to parse each input, also when the host path contains `:` or spaces. |
| D3 | API: `mounts: [{source, target, read_only}]` on `ProvisionRequest`; `source` is absolute. The CLI resolves a relative path or `~` itself. Paths that are not UTF-8 or contain a control character are refused, never altered. | The service must not guess the client's current directory. |
| D4 | A mount needs an image workload, inline or from a saved environment. Without one, return an error that says so. | Same rule as `--publish`; the image launcher makes the mount. |
| D5 | `target` passes the launcher's `safe_mount_point` rules and does not equal or contain `/workspace`, its stage (`/workspace/capsem`), or another mount's target. Nothing may be mounted inside the stage. A target below `/workspace` is allowed. | Protects the launcher and avoids mounts that hide each other. |
| D6 | The service resolves `source` once, requires a directory owned by the user, and stores the canonical path. It refuses `/`, the home folder and its parents, and any folder that is, contains, or is inside `CAPSEM_HOME`. | These hold keys and capsem's own state. |
| D7 | On every start, the stored path must still resolve to itself and be a directory; otherwise the start fails and names the path. Never start without the mount. | Another VM sharing a parent folder can swap the folder for a link. An agent must not work silently in an empty folder. |
| D8 | Mounts are kept for stop, resume and restart. Fork and `--from` do not copy them. | Access to a host folder is granted per VM. |
| D9 | Only the operator can request a mount. A delegated agent (`capsem access grant`) is refused. A saved environment cannot contain one. | An agent must not grant itself host files. |
| D10 | A corporate setting can forbid mounts, or allow only read-only ones. Default: allowed. | Administrators need to be able to close this path. |
| D11 | File changes in a mount are recorded in the session ledger like workspace changes. `.env` files in a mount are **not** read into the credential broker. | Keeps the audit trail. These are the user's own files, not something the guest created. |
| D12 | A VM with a mount refuses suspend. | Warm restore invalidates VirtioFS handles ([google/capsem#378](https://github.com/google/capsem/issues/378)). |
| D13 | Add `--workdir PATH` and `ContainerSpec.workdir`: the absolute directory where the workload starts. | The image starts in `/workspace`; an agent must start in the project. |

Not in this task: changing mounts on an existing VM, the desktop and TUI create
forms, and faster metadata operations
([google/capsem#427](https://github.com/google/capsem/issues/427)).

## Phase 1: request, validation and storage

| Location | Change |
| --- | --- |
| `crates/capsem-api/src/lifecycle.rs`, `ProvisionRequest` | Add `mounts` (default empty, omitted when empty) and its type. Validate shape, count and targets. |
| `crates/capsem-api/src/containers.rs`, `ContainerSpec` | Add `workdir` (default absent, omitted when absent). |
| `crates/capsem-service/src/vm_files/provision.rs`; `ProvisionOptions` in `crates/capsem-service/src/main.rs` | Resolve and check sources (D6), and pass the result on, including through the retry loop. |
| `crates/capsem-service/src/registry.rs`, `PersistentVmEntry` | Store mounts with a serde default. An entry written before this change must load. |
| `crates/capsem-service/src/agent_access/launch.rs`, `create_environment` | Its exhaustive destructuring stops compiling. Add `mounts` to the refused fields. |
| `crates/capsem-service/src/vm_files/fork.rs` | Store no mounts in the new entry (D8). |
| `crates/capsem-config/src/types.rs`, `VmSettings`, and its merge in `capsem-core/src/net/policy_config/` | Add the setting for D10, including the corporate lock. |
| `SandboxInfo` in `crates/capsem-api/src/lifecycle.rs`, `capsem info` | Show source, target and mode of each mount. |

Done when tests cover every accept and refuse case of D2 to D10, an old registry
file loads, and a request without mounts serializes as before.

## Phase 2: share the folder

| Location | Change |
| --- | --- |
| `crates/capsem-service/src/vm_lifecycle/provision.rs` and `resume_process.rs` | Pass the validated mounts to `capsem-process` on first start and on every resume. |
| `crates/capsem-process/src/main.rs`, `virtiofs_shares` | Append one `VirtioFsShare` per mount, with `read_only`, the disk reserve and the metadata authority. Check D7 here too. |
| `crates/capsem-process/src/owner_sandbox.rs`, `confine_owner` for Linux **and** macOS | Grant exactly each mounted folder, `ReadWrite` or `ReadOnly`. |
| `crates/capsem-proto/src/upstream_grant.rs`, `SetGuestMode` and `SetGuestTimes` | Identify the share. Today `relative_path` always means the session's `guest/` folder. |
| `crates/capsem-service/src/upstream_broker.rs` and `upstream_broker/guest_metadata.rs` | Map the share to a folder from the **service's own record**. Never accept a host path from the VM process. Refuse unknown and read-only shares. |

The broker is easy to miss. The confined VM process may not change file modes
itself, and on KVM both creating a file and `mkdir` set a mode through the
service (`do_mkdir` calls `set_guest_mode`). Without the broker change, reading
and editing work, but creating a file or folder fails with `EIO`.

All access to the folder goes through `capsem_foundation::unix` and
`ContainedDir`, as `AGENTS.md` requires. `tests/citadel/test_unix_boundary.py`
must pass without a new exception.

Done when, on KVM, a guest can create, edit, `chmod`, rename and delete files
and folders in the share, and every write to a read-only share is refused.

## Phase 3: mount it in the container

| Location | Change |
| --- | --- |
| `crates/capsem-core/src/container/stage.rs`, `stage_plan` | Write mount tags, targets and modes, and the workdir, to `options.json`. |
| `crates/capsem-service/src/container_setup/launch.rs` and `crates/capsem-core/src/container/workspace_owner/relaunch.rs` | Both call `stage_plan`. Both must pass mounts and workdir, or they vanish on restart. |
| `guest/artifacts/container/launch.py` | Mount each tag in the launcher's private namespace, as `IMAGE_SHARE_TAG` is. Apply the workload's id map as `idmap_workspace` does, which today handles only the workspace. Add the bind after the workspace, with `nosuid,nodev`. Set the start directory. |

`options.json` sits in a guest-writable share, so its mounts are layout, not
permission: the device decides what the guest can reach and whether it can
write. A failed mount stops the workload with an error naming the target.

Done when `pwd` in the workload prints the workdir, files there belong to the
workload's user, and both remain true after a stop and resume.

## Phase 4: file monitor

`FsMonitor::start` (`crates/capsem-core/src/fs_monitor.rs`) takes one workspace
folder. Let it watch the mounts too and record paths as the guest sees them.
Keep the credential step for the workspace only (D11). Scanning all folders
together must stay within the existing duty cycle (`POLL_SCAN_DUTY_CYCLE`).

Done when a guest write in a mount appears once in the ledger with its guest
path, and a `.env` file changed there creates no credential.

## Phase 5: command line, SDKs and documentation

- Add `--mount` and `--workdir` to `crates/capsem/src/create_command.rs` and
  `container_run.rs`.
- Update the OpenAPI document and the Rust, Python and TypeScript SDKs in `sdk/`.
- Update `web/docs/src/content/docs/`: `reference/cli.md`, the user guide
  `reuse-your-environment.md`, and `architecture/host-isolation.md`, which has to
  describe the new path from guest to host.
- The documentation says plainly: the agent can change or delete everything in
  the folder, including `.git`; it can read secrets there; hooks and scripts it
  changes run on the host when the user runs them; links leading out of the
  folder do not work.
- Add a `CHANGELOG.md` entry.

Done when the help text, API document, SDKs and docs name the same options and
the contract tests pass.

## Acceptance tests

Run these on real VMs, on KVM **and** on physical Apple hardware. Use throwaway
folders only.

| # | Test | Expected |
| --- | --- | --- |
| A1 | Create, edit, `chmod`, rename and delete files in the guest; edit one on the host | Both sides see every change |
| A2 | `git status`, `add` and `commit` in the guest | Works; the host sees the commit |
| A3 | Delete the VM; also `purge --all`, fork followed by deleting the fork, and a create that fails halfway | A checksum of the folder is unchanged each time |
| A4 | A link in the folder to a file outside it; `..` in a path; guest root mounting the tag itself | Nothing outside the folder can be read or written |
| A5 | `:ro`, including after guest root remounts it read-write | Every write is refused |
| A6 | Stop, replace the folder with a link to another folder, resume | Start is refused and names the path |
| A7 | Stop, move the folder away, resume; move it back, resume | Refused, then works |
| A8 | Folder names with a trailing space, a comma, a colon, and non-ASCII letters; a second folder with the same name minus the space | Exactly the named folder is mounted |
| A9 | `/`, the home folder, its parent, `CAPSEM_HOME` and a folder inside it | Each is refused with a reason |
| A10 | A delegated agent requests a mount; the corporate setting forbids mounts | Both are refused |
| A11 | Two VMs mount the same folder | Both work; deleting one does not affect the other |
| A12 | macOS: a folder in `~/Documents` | Works, or fails with a message that explains the macOS permission |
| A13 | A VM without a mount, before and after the change | Same behaviour; start time within the measured noise |

Put the VM tests in `tests/ironbank/`, and run the checks `AGENTS.md` requires
for each phase and before a merge. Report every test that was not run and why.
If no Mac is available, macOS support is **unverified** and the task is not
finished.

## Open points to check early

- **macOS file modes:** the Seatbelt policy denies mode changes to the VM process
  (`worker_sandbox/seatbelt.rs`), while Apple's framework serves the share.
  Confirm on a Mac that `chmod` and creating files work in a mount.
- **macOS id mapping:** `workspace_owner` is set only on Linux
  (`stage.rs`). Confirm file ownership inside the container on macOS.
- **Swapped folders:** D7 leaves a short gap between the check and the open.
  Close it with directory descriptors on KVM. Apple's API takes a path; record
  the remaining risk in `host-isolation.md`.

## After release

In `mydots`, use `--mount` and `--workdir` when the installed capsem has them, on
Linux and macOS, and remove `capsem-process-mount`, `mount.conf` and the
`bindfs` requirement.
