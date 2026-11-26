# `gix` conversion log

Codex links `gix` 0.89.0 and uses the host Git executable for managed
worktrees. A prototype with `gix` 0.91.0 explored native worktree mutations.
These findings record what worked and what a future conversion needs.
[`codex-worktree` implementation](../codex-rs/worktree/src/lib.rs)

## Conversion coverage

| Operation | Current host Git path | `gix` 0.91.0 prototype |
| --- | --- | --- |
| Register a detached worktree | `worktree add --detach --no-checkout` and forced removal on rollback | `prepare_add_worktree`, `persist` and `rollback` for file-backed refs. [Reftable](#reftable-worktree-mutations) used Git. |
| Populate the checkout | `git config --file` pins `core.worktree` in the private config. A guarded `reset --hard --no-recurse-submodules` populates the checkout. | Registration supplied the private Git directory for file-backed refs. The prototype retained Git for [checkout](#checkout-filters). |
| Remove a managed worktree | `worktree remove` after checking for ignored files | `prepare_remove_worktree` and `Target::remove(Force::Never)` for file-backed refs. Reftable used Git. Both paths [checked for all untracked files](#ignored-files-during-removal). |
| Resolve the checkout base and repository paths | `rev-parse` resolves the commit, checkout root, and private and common Git directories. | Conversion pending |
| List worktrees and choose the default base | `worktree list --porcelain -z` supplies inventory and `for-each-ref` supplies cached default-branch candidates. | Conversion pending |
| Locate Desktop thread ownership metadata | `rev-parse --git-path codex-thread.json` locates the per-worktree record. | Conversion pending |

## Worktree follow-up

### Reftable worktree mutations

**Open.** On macOS with Git 2.54.0, `gix` 0.91.0 opened a repository with
one commit created after `git init --ref-format=reftable` and prepared a
linked worktree. Git then failed to populate it with
`update_ref failed for ref 'HEAD': reftable: transaction prepare: I/O error`.
The prototype checked `extensions.refStorage` and used Git for mutation in
that format.

The native path needs to initialize and read the linked worktree's `HEAD` and
reflog through reftable, then use that state for checkout and clean removal.
The prototype's `creates_and_removes_worktrees_in_reftable_repositories`
regression exercised the Git fallback.

### Checkout filters

**Open.** Codex needs to disable external clean, smudge and process filters
while honoring other checkout settings, including attributes and line-ending
conversion. `gix` 0.91.0 exposes the low-level filter pipeline and a general
configuration-section filter. Its high-level linked-worktree checkout needs a
filter-specific policy that applies after loading the destination's config.

The prototype kept the guarded Git checkout, which disables filter drivers
discovered in the destination, including drivers loaded via `includeIf`. A
native checkout must preserve that behavior, keep the source checkout
untouched, and roll back if the selected base lacks a safe working directory.
[Checkout implementation](../codex-rs/worktree/src/lib.rs) · [Worktree integration tests](../codex-rs/worktree/tests/worktree.rs)

### Ignored files during removal

**Open.** `Force::Never` rejects locked or dirty worktrees and initialized
submodules, and permits deleting ignored files. Codex's current Git preflight
checks ignored files with `git ls-files --others --ignored --exclude-standard -z`.
The prototype suppressed configured external helpers during the native status
check.

With `gitoxide.parsePrecious=true`, `gix` 0.91.0 classifies `$/.env` as a
precious ignore rule for `.env` at the worktree root. `gix clean` can discard
ordinary ignored output and keep precious files. Git 2.54.0 reads the `$` as
literal. `Target::remove(Force::Never)` omits both kinds of ignored paths from
its status check. In a worktree with that rule and config, Git's preflight
reported no ignored files and native removal deleted the checkout, including
`.env`. The prototype switched the preflight to `git ls-files --others -z`,
which sees all untracked paths including ignored ones. Its
`removing_managed_worktree_preserves_precious_files` regression verified that
removal was refused and `.env` survived. [Gitoxide precious files discussion](https://github.com/GitoxideLabs/gitoxide/discussions/1308)

A native removal option for the current Codex policy should refuse all
untracked paths, including both ignored kinds. A future opt-in cleanup could
allow disposable ignored output while refusing to remove a checkout that
contains precious files. That would require a distinct policy because existing
ordinary ignore rules can cover valuable local data. A native preflight can
build on `gix`'s ignored-entry directory walk with deletion semantics and
should preserve coverage for `info/exclude`, untracked files, staged changes
and locks. [Worktree integration tests](../codex-rs/worktree/tests/worktree.rs) · [Configured-helper regression](../codex-rs/worktree/src/git_tests.rs)

### Initial HEAD reflog identity

**Prototype workaround.** `gix` requires a committer to write the initial `HEAD`
reflog entry. Without one, worktree registration fails with
`reflog messages need a committer which isn't set`. Git can infer an identity.
The prototype supplied `Codex <noreply@openai.com>` through the in-memory
`gitoxide.committer.*Fallback` settings, which filled missing fields and
retained configured identity fields.

### Discovery, inventory and metadata

**Conversion pending.** Evaluate `gix` discovery, revision parsing, worktree
proxies, reference iteration and configuration editing against the current Git
calls. Preserve annotated-tag peeling, native paths that are non-UTF-8 on Unix,
symbolic default-branch selection, registration backlink validation and the
Desktop-compatible ownership record. Record any compatibility differences
observed during each conversion here. [Worktree manager](../codex-rs/worktree/src/lib.rs) · [Git helpers](../codex-rs/worktree/src/git.rs) · [Thread ownership](../codex-rs/worktree/src/metadata.rs)

## Validation

On macOS arm64 on 2026-11-26, the `gix` 0.91.0 prototype passed 461 Cargo tests across
`codex-worktree`, `codex-git-utils` and `codex-protocol`, both Bazel worktree
test targets, the Bazel module lockfile check, and SHA-256 and reftable
create/remove smoke tests. After the precious-file preflight change, 91
worktree and Git utility tests passed.
