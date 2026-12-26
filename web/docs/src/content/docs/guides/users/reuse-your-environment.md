---
title: Configure and reuse your environment
description: How do I choose an image, retain my tools and files, work on a host folder, and duplicate a VM?
---

This guide explains how to choose a VM's image and resources, decide whether
to keep it, and reuse its tools and files. It covers temporary VMs, suspension,
independent copies of a prepared VM, and working on a folder of your computer. The examples assume
[Capsem is installed](/getting-started/installation/).

## Choose an image for your VM

When creating a VM, choose a different image if you want another
agent or a VM without an agent. Before creating it, see which images
are available to you:

```sh
capsem images
```

The official catalog includes:

| Image | Contains |
| --- | --- |
| `claude-code` | Claude Code |
| `codex-cli` | OpenAI Codex CLI |
| `agy` | Antigravity CLI |
| `dev` | A development toolchain without an AI agent |
| `claude-desktop` | Claude Desktop with a streamed graphical interface (arm64 only) |

In `claude-code`, `codex-cli` and `agy`, the agent runs commands without asking
first: the Capsem sandbox is the protection, and the agent can change or delete
anything in the shared workspace. Capsem's own network rules and approvals still
apply. To be asked again, change the agent's own settings inside the VM.

Once you have chosen an image, pass its name to `--image`. For example,
create a new VM with Codex, then open it:

```sh
capsem create -n coding --image codex-cli
capsem shell coding
```

If your team already has a container image with the tools you need, you can use
it instead. After your administrator authorizes the image and its registry,
create a VM with its full image reference:

```sh
capsem create -n custom --image ghcr.io/your-org/your-image:tag
```

Replace `ghcr.io/your-org/your-image:tag` with your team's authorized image.
For an image on Docker Hub, use `docker://`, for example `docker://alpine:3`.
Custom images are blocked by default, and your administrator may also limit
the images available in the catalog.

## Start from a saved environment

In Capsem 0.8.0, open **Saved environments** in the desktop's new-session
view. Search by name, description, or image, then choose **Use** beside the
environment you want. Enter a session name, choose resources, and select
**Create**.

The dialog shows the selected revision. Refreshing the library keeps the
selected revision. Choose **Change environment** and select the newer revision
if you want to use it.

## Save a new environment or revise one

In **Saved environments**, choose **New environment** or **Edit** beside an
existing environment. Set the image, startup script, and configuration you
want. Use the **Secret bindings** section for credential binding IDs.

Select **Review changes**, check the settings, enter a reason, and select
**Save environment**. Running sessions keep their existing revisions. If the
saved revision changes before you save, reload it before starting a new edit.

For a saved environment with manual image updates, choose **Check for image
update** in its settings. Compare the current and available digests, enter a
reason, then select **Approve image update**. This creates a new revision.
Existing sandboxes keep their selected revision across restarts. Choose
**Pinned** under **Image updates** to keep the current digest until you
explicitly edit the image.

For a versioned catalog image, select **Automatic** under **Image updates**.
Enter the exact OCI repository and the highest software version you authorize.
When you create a new sandbox from that environment, Capsem can save and use a
new revision with a newer version from that repository within the limit.
Existing sandboxes keep their revisions. For an existing CLI or SDK call that
selects a revision explicitly, pass `--follow-image-updates` or
`follow_image_updates` to use the saved policy.

Open **Plugins** to inspect the settings that Capsem will use when this
environment starts. The editor shows the effective modes for each supported
direction and locks entries owned by corporate policy. Expand a plugin to
inspect its options, protocol coverage, and any saved values overridden by
corporate policy. Editable options are included in the same review before
saving.

Open **Access rules** or **Detection rules** on a saved environment to see
the compiled rules under current corporate policy. Access rules appear in
enforcement order, with lower priorities first. Detection rules show the
severity they report. You can filter by rule name or source and stage a
custom rule's enabled state before reviewing and saving.

To edit a saved revision as text, open **TOML** in its editor. Keep the
revision identity fields as shown. When changing an image, repository, or
catalog selector, remove its old resolution fields so Capsem can resolve the
new selection. **Review changes** validates the text against the selected
revision before you save.

Add public HTTPS repositories to an environment with an OCI image that
includes Git. When you save the environment, Capsem resolves each ref to an
exact commit. On startup it checks out missing repositories below the workspace
before running the startup script or entrypoint. Capsem leaves an existing
checkout of the same repository intact, including local edits and untracked
files. A destination occupied by a different repository stops preparation.

Use the `[packages]` section to select built-in registry read rules. The
supported registry IDs are `debian`, `npm`, `pypi`, and `crates`.

```toml
[packages]
allows_package_manager = true
registries = ["npm", "pypi"]
```

Each selection adds a GET rule for the registry's reviewed hosts. Corporate
policy and explicit access rules still take precedence.

Open **Change history** to inspect older revisions. Complete revisions show
canonical TOML. When values have been purged, the view identifies the removed
variables and shows the remaining content when it is available.

Open **Browse skill catalog** or **Browse rule catalog** in the environment
editor. Search the catalog and choose **Inspect** to read a skill’s files or a
rule’s template and parameter defaults. Add the entry to the draft, then
review the change before saving. The service checks that the published content
still matches what you inspected. If the catalog moves, browse it again before
resubmitting. Entries already selected in the saved environment keep their
pinned versions.

The hypervisor overview reports each catalog's effective registry source, whether
it came from the release manifest or corporate configuration, and the last
verified digest and refresh time. An unverified source has yet to pass a
refresh. A stale catalog keeps its last verified digest alongside the current
refresh error. A source change clears the previous source's digest. Listing a
catalog explicitly checks the registry. Polling the overview reads the latest
cached observation.

Use the SDK's `rules.list` method to browse the configured rule catalog.
`rules.get` takes an entry's ID, version, and the listing's `catalog`, then
returns its access or detection template and typed parameter definitions.
Add a rule through an environment change request to put it into effect.

Use the SDK's `skills.list` method to search the configured OCI catalog before
selecting a skill. Pass the returned `next_cursor` as `after` to continue the
same search. To read an entry, pass its ID and version and the page's `catalog`
to `skills.get`. The response contains every UTF-8 file. If the catalog moves,
list it again before continuing the search or reading files.

Use the SDK's `environments.skills` method to list selected skill pins for the
exact saved revision. `environments.skill` returns the selected skill's complete
UTF-8 file dictionary. A moved catalog tag leaves the pinned files intact. When
current catalog discovery is unavailable, Capsem can serve a verified retained
copy and reports `discovery_fresh` as false. A recorded revocation blocks access
to the content.

For a running sandbox, `vm.skills` and `vm.skill` report the acknowledged boot
revision and its owner generation. Editing the shared environment leaves the
sandbox's pinned skills in place. Stopping and starting the sandbox keeps the
saved revision and creates a new owner generation, so a delegated grant to the
previous generation no longer applies. Skill reads return text for inspection.
A recorded revocation blocks new boots that select the skill. A running
sandbox reports the revoked selection by ID and withholds its files.

## Archive a saved environment

Open the environment with **Edit**, choose **Archive environment**, enter a
reason, and confirm. Capsem blocks new sandboxes from that environment,
including from older revisions. Existing sandboxes can still run and restart
using their pinned revisions. Choose **Inspect** on the archived environment
to read its history or canonical TOML.

## Temporary VMs

For a quick experiment you do not need to keep, omit `-n`:

```sh
capsem create --image claude-code
capsem list
```

After creation, `capsem list` shows your VMs and their IDs. Replace `<VM-ID>` with
the ID printed by `capsem create`, then open the VM:

```sh
capsem shell <VM-ID>
```

When finished, copy out anything you want to keep, close the TUI, and delete
the VM from your computer's terminal:

```sh
capsem delete <VM-ID>
```

Closing an unnamed VM's terminal leaves it running. Stopping or deleting it
removes its files.

For a quick check that should clean up after itself, `capsem run` creates a VM,
executes a command, and deletes the VM when that command finishes. This
example prints the Linux system information in a VM using the `dev` image:

```sh
capsem run --image dev sh -c 'uname -a'
```

## CPU and memory

Use fewer CPU cores and less memory to leave more of your computer available
for other work, or allocate more for demanding tasks. Choose these resources
when creating the VM:

```sh
capsem create -n custom-vm --cpu 2 --ram 8 --image claude-code
```

`--cpu 2` gives the VM two CPU cores; `--ram 8` gives it 8 GiB of memory.
Choose values your computer can spare and that your administrator permits.
Put these options before `--image`; a command after the image replaces that
image's startup command.

## Keep an existing temporary VM

If you started without a name and now want to keep the VM:

```sh
capsem persist <VM-ID> saved-work
```

Replace `<VM-ID>` with its ID from `capsem list`. The new name makes it
persistent; you can now stop `saved-work` and resume it later.

## Stop and return

Once a named VM contains your tools and files, stop it with **Stop** in Capsem or
**Alt + T** in the TUI. Its files are kept, but running programs end. To return:

```sh
capsem resume my-work
capsem shell my-work
```

Suspension preserves running programs while freeing host CPU and memory.
Stopping a named VM through the UI or SDK retains its files but ends its
running programs. `capsem stop` stops the whole service, not one VM.

## Duplicate a prepared VM

After preparing `my-work`, create an independent persistent copy:

```sh
capsem fork my-work experiment
capsem resume experiment
capsem shell experiment
```

Files and setup are copied; programs start afresh. Changes in `experiment`
do not change the original. To create from a saved environment while selecting
another image, use `capsem create --from my-work -n next-work --image codex-cli`.
The clone preserves the workspace and image volumes; the selected image supplies
its software.

## Work on a host folder

Instead of copying files with `capsem cp`, you can give a VM with an image the
folder itself. Both sides read and change the same files. Folder mounts work on
Linux only; on macOS the request is refused.

```sh
capsem create -n my-app --workdir /workspace/my-app \
  --mount ~/src/my-app:/workspace/my-app --image claude-code
capsem shell my-app
```

`--mount HOST:GUEST` shows the folder `HOST` of your computer at the path
`GUEST` in the VM's workload. `--workdir` is the directory where the workload
starts; it must exist there. Put both options before `--image`. A change on one
side appears on the other within about a second.

Add `:ro` to refuse every write from the VM:

```sh
capsem create -n review --mount ~/src/my-app:/workspace/my-app:ro --image claude-code
```

Repeat `--mount` for up to four folders. The host folder may have any name; quote
it if it has spaces, as in `"$HOME/my app:/workspace/my-app"`. Below
`/workspace` and `/home`, the path in the VM may use only ASCII letters, digits,
`.`, `_` and `-`.

`capsem info my-app` lists each folder, where it appears, and whether it is
read-only. The mounts and the start directory stay in effect after stop and
resume. They are set when the VM is created and cannot be changed afterward.
Deleting the VM leaves the folder and its contents in place.

`capsem fork` does not copy mounts. To give a copy its project folder, create it
from the original and name the folder:

```sh
capsem create --from my-app -n experiment \
  --mount ~/src/my-app-experiment:/workspace/my-app
```

`capsem cp` cannot write to or read from a mounted path; use the folder on your
computer.

Tools that you install globally stay in the VM. Dependencies that a tool installs
inside the project, such as `node_modules` or `.venv`, are written to your
folder. They are built for Linux and may not work on another platform, so use
separate checkouts if both sides must build.

### Before you allow writes

A writable mount lets programs in the VM act on your computer's files. Name only
a folder whose whole contents you are willing to hand over.

- The agent can change or delete everything in the folder, including `.git`, and
  read every secret stored there. Anyone who can run commands in the VM can read
  the folder, including an agent that uses Capsem's MCP server.
- Hooks and scripts that the agent changes run on your computer when you run
  them. A changed `.git/config` can make `git status` run a command, also when an
  editor or a shell prompt calls it. To avoid this, mount `:ro`, or mount a
  separate clone and do not run Git in it on your computer.
- Mount an agent's settings folder, such as `~/.claude`, with `:ro`: a hook added
  there runs on your computer in every project.
- Links that lead out of the folder do not work in the VM, but the agent can
  create them, and programs on your computer may follow them.
- A file with a hard link outside the folder changes there too.
- Share a writable folder only between VMs that trust each other.

### Folders Capsem refuses or limits

Capsem checks the folder itself, the folders it contains and the folders that
contain it. It mounts only folders that you own.

| Folder | What Capsem does |
| --- | --- |
| `/`, your home folder and its parents | Refused |
| Capsem's own folders: `~/.capsem`, its run and assets directories | Refused |
| Secrets and browser profiles: `~/.ssh`, `~/.gnupg`, `~/.aws`, `~/.azure`, `~/.kube`, `~/.docker`, `~/.config/gcloud`, `~/.config/gh`, `~/.password-store`, `~/.local/share/keyrings`, `~/Library/Keychains`, `~/.mozilla`, `~/.config/google-chrome`, `~/.config/chromium`, the Chrome and Firefox folders in `~/Library/Application Support` | Refused, also a folder inside one or around one, such as `~/.config` |
| Folders your computer runs from: `~/.config/autostart`, `~/.config/systemd`, `~/Library/LaunchAgents`, `~/.config/git`, `~/.config/fish`, `~/.local/bin` | Read-only only: add `:ro` |
| A folder that holds a Capsem settings, corporate or rule file, or a program that Capsem runs | Read-only only: add `:ro` |
| `~/.claude`, `~/.codex`, `~/.gemini` and folders inside them | Writable, with a warning |

The list is fixed and not complete. It does not find secrets inside a project,
and it does not recognize another view of a listed folder made with a bind mount
or `bindfs`.

Capsem also refuses a target in a system folder such as `/etc` or `/usr`, a
target that would hide the user's home or data stored by the image, and a target
that crosses a link. Two mounts of one VM cannot overlap if one is writable, and
two running VMs cannot mount a folder and one inside it if the outer mount is
writable. Two VMs may mount the same folder.

### While the VM uses the folder

- Do not rename or move the folder. The VM gets errors for its files and does not
  start again until the folder is back at its path.
- Open a database, such as SQLite, from one side only. File locks do not work
  between your computer and a VM, or between VMs.
- A linked Git worktree or a submodule does not work by itself; mount the main
  checkout.
- Files whose names are not UTF-8 cannot be opened in the VM.
- Programs that wait for file change events, such as hot reload, may miss a
  change made on the other side. Use their polling mode.
- Do not mount a network folder. If it becomes unavailable, Capsem may not start
  again until the folder is back or the computer is restarted.
- A file system mounted inside the folder is visible to the VM, and the
  free-space reserve does not cover it.
- Run one Capsem service per user. A second service with its own run directory
  does not see the first one's mounts.

### What the ledger records

The VM's [session ledger](/reference/telemetry/) records file changes in mounted
folders, including the edits you make on your computer. A change that is undone
between two scans does not appear, and a large folder lengthens the time between
scans. A `file` record with the action `overflow` marks a gap:

| `overflow` record | Meaning |
| --- | --- |
| Empty path, with a count | More changes than one scan records; the rest follow |
| A folder, no count | The folder could not be read |
| A mount's path, no count | The mounted folder did not answer in time |

### Forbid or limit mounts

An administrator sets `vm.mounts.access` in `corp.toml` to `allowed` (the
default), `read_only` or `forbidden`; see the
[configuration reference](/reference/configuration/#host-folder-mounts). A
stricter value applies at a VM's next start, not to a running VM.

Before you install an older Capsem version, stop VMs that have mounts and create
them again afterward. An older version starts them without the folder and without
an error.

## Check what you kept

Use `capsem list` and `capsem info NAME` to confirm identity and state.
Read back a file or run a tool after resuming or starting the clone.
Delete a VM only after copying out work you need.

See the [CLI reference](/reference/cli/) for exact creation/lifecycle options
and [Build your own image](/guides/enterprise/build-an-image/) for a repeatable
team environment.
