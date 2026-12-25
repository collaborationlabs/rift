> **Warning: Experimental repository**
>
> This repository is experimental and is not ready for use. We are exploring a variety of ideas here, and behavior, interfaces, and implementation details may change without notice.

rift: better alternative to git worktrees

- copy on write (saves space)
- instant (< 0.1s on 10gb folder)
- fast cli
- use as FFI lib with bun or node

mac and linux with btrfs or native reflinks for now
more support soon

## Install

```bash
npm install -g @collaborationlabs/rift
# or
bun add -g @collaborationlabs/rift
```

Release archives are available from [GitHub Releases](https://github.com/anomalyco/rift/releases/latest).

## Platforms

| Platform          | Backend                             | Behavior                                                           |
| ----------------- | ----------------------------------- | ------------------------------------------------------------------ |
| Linux x64         | Writable btrfs snapshots            | `rift init` converts an ordinary directory into a btrfs subvolume. |
| Linux x64         | Native per-file reflinks            | `rift init` verifies reflink support and registers the directory.  |
| macOS arm64 / x64 | APFS `clonefile`                    | `rift init` registers the source directory.                        |
| Windows x64       | None                                | The package is published; workspace creation is not implemented.   |

## CLI

### Initialize

```bash
cd ~/code/app
rift init
```

`rift init` selects an existing Rift root above the current directory, or the nearest Git root when no Rift root exists. Use `--here` to initialize exactly the selected directory.

On Linux, first initialization of an ordinary btrfs directory performs a reflink import into a new btrfs subvolume and swaps it into the same path. On other Linux filesystems, initialization verifies native reflink support and registers the directory in place. This includes XFS and other filesystems when their `FICLONE` support succeeds. If the selected root is registered already, no conversion occurs. If its `.rift` marker is missing, `rift init` restores it and completes any required setup.

A Git repository in the middle of an operation (a merge, rebase, cherry-pick, revert or bisect, or a lock another Git process holds) is registered like any other: registering copies nothing. Only an initialization that converts the directory (the btrfs import above) refuses it until the operation is over, as `rift create` does for a copy that carries `.git`.

### Create

```bash
rift create
rift create --name parser-fix
rift create --into /fast/rifts
rift create --copy-all
rift create --no-default-excludes --exclude fixtures
rift create --no-hooks
```

`rift create` searches upward for `.rift`, copies that managed workspace, records the immediate parent, and prints the new workspace path to stdout.

By default, creation omits heavyweight regenerable dependency and build artifacts such as `node_modules`, `target`, virtualenvs, framework caches, `dist`, `build`, and `coverage`. Manifests and lockfiles are preserved. Use `--copy-all` to keep the previous exact-copy behavior.

Tune the excluded set per invocation with `--exclude <PATTERN>` and `--include <PATTERN>`. Both flags repeat and take gitignore patterns: a bare name like `fixtures` matches at any depth, a slash as in `build/cache` anchors to the workspace root, and `**` matches across segments. `--exclude` adds a pattern on top of the defaults (see `--no-default-excludes` below to drop them); `--include` is a gitignore negation that keeps a path a default (or an earlier `--exclude`) would otherwise drop. Later patterns win, so `--include` overrides `--exclude` for the same path. For example, `rift create --exclude fixtures --include dist` omits `fixtures/` everywhere but keeps `dist/`. As in gitignore, a path *inside* an excluded directory cannot be re-included on its own (`--include dist/bundle.js` does nothing while `dist/` is excluded) — re-include the directory instead. Nothing inside the copied `.git` is ever filtered, so a branch or pack named like an excluded artifact is safe. An unparseable pattern is an error, and neither flag may be combined with `--copy-all`.

`--no-default-excludes` turns the built-in excluded set off, so only your own `--exclude`, `--include`, `--no-git` and `--no-nested-git` apply. For example, `rift create --no-default-excludes --exclude fixtures` copies everything, including `node_modules`, except `fixtures/`. When nothing is left that can drop an entry (no non-blank `--exclude`, no `--no-git` and no `--no-nested-git`), rift takes the same exact-copy path as `--copy-all`: a whole-tree snapshot on btrfs or clone on APFS, with the same behavior (for example a btrfs snapshot does not descend into nested subvolumes). Like the other filter flags, it cannot be combined with `--copy-all`.

`--no-git` drops the workspace's own top-level `.git` from the copy, so the new workspace is a plain directory with no Git history or branch. Nested `.git` entries (submodules, vendored repositories) are ordinary content and are kept, unless `--no-nested-git` is also given. Because nothing under `.git` is copied, `--no-git` also skips the refusal that otherwise applies while a Git operation is in progress (a merge, rebase, cherry-pick, revert, or bisect, or a held `index.lock`/`HEAD.lock`), so a lock briefly taken by another Git process cannot fail the copy. It is also how you copy a **linked Git worktree** — a checkout made with `git worktree add`, whose `.git` is a pointer file into another repository. Those sources are refused without `--no-git`, because a copied pointer would alias the original worktree's Git state. Note that a worktree has no `info/exclude` of its own, so to keep the `.rift` marker out of `git status` rift adds `/.rift` to the **main repository's** `.git/info/exclude`, which then applies to every worktree of that repository. `--no-git` cannot be combined with `--copy-all`.

`--no-nested-git` drops every `.git` below the workspace's root and everything under it: a vendored repository's `.git` directory and a submodule's `.git` pointer file alike, so each such repository's files are copied as plain files. The root's own `.git` is kept unless `--no-git` is also given, and so is a submodule's Git directory, which lives under the root's `.git/modules`. Git keeps state there that a copy should not carry: git's file-system monitor keeps a live socket in a repository's `.git`, and a lock file there is copied as it is mid-write. Like `--no-git` it is a rule, not a pattern, so no `--include` brings a nested `.git` back, and it cannot be combined with `--copy-all`.

`--into` normally has to point outside the workspace being copied, because a copy would otherwise contain every earlier rift. A destination inside the workspace is accepted when the filter leaves it out — an `--exclude` (or a default exclude) matches the destination directory or one above it, as in `rift create --into .ade/drafts --exclude /.ade/drafts` — since a filtered copy never descends into an excluded directory. The adjacent `.trash` storage lands under the same excluded directory. An exact copy (`--copy-all`, or a filter that drops nothing) applies no patterns and is always refused there.

On btrfs, exact copies use writable subvolume snapshots and filtered copies use a reflink import into a new subvolume. On other reflink-capable Linux filesystems, Rift reflink-clones the selected directory tree. On macOS, exact copies use APFS `clonefile`, and filtered copies clone each folder that holds nothing to leave out in one call, and the entries of the others one by one.

When the workspace is a Git repository, the new workspace has detached `HEAD` and retains index and working-tree state.

If the source contains `.rift.toml`, `rift create` runs configured precreate hooks before copying and postcreate hooks after the workspace is created, registered, and prepared. Use `--no-hooks` to skip them.

```toml
version = 1

[[hooks.precreate]]
run = "pnpm run check"

[[hooks.postcreate]]
run = "pnpm install --frozen-lockfile"

[[hooks.postcreate]]
run = "pnpm run codegen"
```

Precreate commands run in the source workspace; postcreate commands run in the new workspace. A precreate failure prevents creation. If a postcreate hook fails, the workspace remains registered and `rift create` exits with an error.

### List And Ancestors

```bash
rift list
rift ancestors
```

`list` prints direct active child workspaces. `ancestors` prints parent workspaces, nearest first.

### Remove And Garbage Collection

```bash
rift remove                         # trash the current created rift subtree
rift remove -f ~/code/app           # unregister a source root
rift remove --children ~/code/app   # trash descendants, preserve the selected workspace
rift remove --no-hooks ~/code/app/task
rift gc                             # physically delete trash and prune missing entries
```

Removing a created rift moves its active subtree into adjacent `.trash` storage. `rift gc` deletes that storage later.

Removing a source root requires `-f` in the CLI. The source directory remains on disk. Its `.rift` marker is removed. Existing registered descendants are moved into trash. Missing descendants are removed from the registry.

`preremove` hooks run in the selected workspace before removal. `postremove` hooks run after removal, from the moved trash directory when the selected workspace was trashed and from the selected workspace when it was preserved. Use `--no-hooks` to skip remove hooks.

```toml
[[hooks.preremove]]
run = "pnpm run cleanup"

[[hooks.postremove]]
run = "echo removed $RIFT_SOURCE"
```

### Shell Integration

```bash
eval "$(rift shell-init zsh)" # or bash
```

```nushell
rift shell-init nushell | save -f (($nu.user-autoload-dirs | first) | path join "rift.nu")
```

The shell wrapper changes directory after `init` conversion, `create`, or removal of the current created rift.

## Storage

Each managed workspace has a `.rift` marker containing its identifier. An SQLite registry stores paths, parent identifiers, and trash entries.

Default created-workspace storage is adjacent to the registered source root:

```text
~/code/app/                         source workspace
~/code/.rifts/app/parser-fix/       created workspace
~/code/.rifts/app/.trash/            removed workspace storage
```

## JavaScript API

The package selects a Bun or Node FFI binding through conditional exports.

```ts
import { create, list, remove, gc } from "@collaborationlabs/rift";

const workspace = create({ from: process.cwd(), name: "schema-work" });
console.log(list({ of: process.cwd() }));
remove({ at: workspace });
gc();
```

### Node.js

The Node binding requires the experimental FFI API in Node.js 26.1 or later:

```bash
node --experimental-ffi app.mjs
```

With Node's permission model, also pass `--allow-ffi`.

### Functions

```ts
init(options?: { at?: string; database?: string }): null
create(options?: { from?: string; name?: string; into?: string; copyAll?: boolean; hooks?: boolean; exclude?: string[]; include?: string[]; git?: boolean; nestedGit?: boolean; defaultExcludes?: boolean; report?: false; database?: string }): string
create(options: { from?: string; name?: string; into?: string; copyAll?: boolean; hooks?: boolean; exclude?: string[]; include?: string[]; git?: boolean; nestedGit?: boolean; defaultExcludes?: boolean; report: true; database?: string }): { path: string; ownersNotKept: number; attributesNotKept: number; specialFilesLeftOut: number; unreadableLeftOut: string[] }
create(options: { from?: string; name?: string; into?: string; copyAll?: boolean; hooks?: boolean; exclude?: string[]; include?: string[]; git?: boolean; nestedGit?: boolean; defaultExcludes?: boolean; report: boolean; database?: string }): string | { path: string; ownersNotKept: number; attributesNotKept: number; specialFilesLeftOut: number; unreadableLeftOut: string[] }
remove(options?: { at?: string; all?: false; hooks?: boolean; database?: string }): void
remove(options: { at?: string; all: true; hooks?: boolean; database?: string }): string[]
list(options?: { of?: string; database?: string }): string[]
ancestors(options?: { of?: string; database?: string }): string[]
gc(options?: { database?: string }): string[]
```

The JavaScript `init` function initializes exactly `at`; Git-root selection and `--here` are CLI behavior.

Operation failures throw `RiftError` with a `code` and, when relevant, `path`. A failed file operation on one entry has the code `io`, the entry as `path`, and a message that names what it was doing: `cloning /code/app/secret.key: Permission denied (os error 13)`.

### Owners and protected attributes

A created workspace keeps each entry's owner, group, mode, times and extended attributes. Two of these the system can refuse to the account making the copy: an owner or group other than that account's (a file another account owns, often one a `sudo` command left, or a group the account is not in), and an extended attribute the system keeps to itself (macOS's `com.apple.rootless`, Linux's `trusted.*`). Where it refuses one, the copy keeps the account as its owner (and the source's group, where the account is in it), or goes without the attribute, as `cp -p` does. `rift create` says how many entries this happened to, and `create` with `report: true` answers with the counts (`ownersNotKept`, `attributesNotKept`). A socket, a FIFO or a device file is left out of the copy: a copy of one is a name with nothing behind it (no process listens on a copied socket), and one in a project (git's file-system monitor keeps its socket in a repository's `.git`, including a repository nested in the workspace) would otherwise fail the whole copy. `rift create` says how many were left out, and `create` with `report: true` answers with the count (`specialFilesLeftOut`). An entry the system will not let the account read is left out too, whole: a file it may not open, a folder it may not list or enter (a mode such as `000` or `644` on a folder, an access list that denies reading, macOS's privacy protection), with everything in it. `rift create` says how many, and `create` with `report: true` answers with their paths relative to the workspace copied (`unreadableLeftOut`), so a caller can leave exactly those entries alone. Only a refusal (`EACCES`, `EPERM`) is taken this way, and never for an entry of the workspace's own `.git`: a copy missing part of git's data is a broken repository, so that still fails the copy. A whole-tree copy (`copyAll`) that the system refuses in one call is made by the same walk instead, so it leaves out and names the same entries. Any other failure still fails the copy. A copy of the whole tree in one call (`copyAll` on APFS, and on btrfs) is made by the system as it may, and counts nothing: on APFS it makes the account the owner of every entry it may not give its own, and keeps sockets and FIFOs as the inert entries `clonefile` makes of them.

`rift init`'s conversion of a btrfs directory replaces the directory with its copy, so it keeps every owner and attribute or fails, and it fails on a socket, a FIFO or a device file (`unsupported_entry`), git's file-system monitor socket included: stop the monitor (`git fsmonitor--daemon stop`) before converting.

## Development

```bash
cargo test --workspace --locked
./scripts/install.sh
```

`scripts/install.sh` installs an optimized CLI binary to `${CARGO_HOME:-$HOME/.cargo}/bin/rift`.

### Benchmark

Benchmark a single real `rift create` operation against a directory:

```bash
cargo bench --bench create -- /path/to/linux
```

The benchmark initializes the supplied directory before timing, times only creation of the new rift, and then removes the created workspace outside the measured interval. On first use, initialization of an ordinary Linux btrfs directory converts it into a subvolume before measurement. The benchmark uses the production filesystem strategy, so results measure APFS cloning on macOS, btrfs snapshots on btrfs, and per-file reflinks on reflink-capable Linux filesystems.

Establish a baseline by measuring multiple independent rift creations and writing an aggregate machine-readable result file. Keep results outside the source workspace so they do not alter future measurements:

```bash
cargo bench --bench create -- /path/to/linux --samples 10 --output /path/to/results/baseline.json
```

The JSON result includes each timing sample and the median, minimum, and maximum elapsed time. A future experiment loop can run the same command in candidate workspaces and compare their median results to this baseline.

Compare multiple candidate `rift` code workspaces that contain this benchmark target:

```bash
cargo bench --bench compare -- /path/to/linux \
  --candidate /path/to/rift-baseline \
  --candidate /path/to/rift-candidate-a \
  --candidate /path/to/rift-candidate-b \
  --samples 10 \
  --output /path/to/results/create-run-01
```

The comparison runner invokes each candidate's optimized `create` benchmark against the same workload, writes `candidate-01.json`, `candidate-02.json`, and so on, then writes `summary.json` with candidates ranked by median creation time. Include the unchanged workspace as one candidate when you need a baseline in the ranking.

## License

MIT
