---
name: release
description: Cut a new xarness release — use the commit skill for pending changes, bump the version, tag vX.Y.Z and push; CI builds and publishes the binaries. Use when asked to release, publish or ship a version.
---

# Release

Argument (optional): `patch`, `minor`, `major` or an explicit `X.Y.Z`.

Use the available shell execution tool (`run` in xarness, `exec_command` in Codex). If none is available, report that the release cannot be executed.

Before creating, modifying or deleting task files, show the affected paths and proposed changes (preferably a diff), then wait for the user's explicit approval. Until approval, only read and analyze; do not edit files or run commands that can change task files. A request to commit or release does not by itself approve additional file edits. Approval covers only the presented changes; obtain fresh approval before expanding them. Reuse approval already given for the same changes.

A request only to prepare a release or edit this skill does not authorize publication.

1. Inspect the repository and release scope.

   Fetch `origin`, then inspect the branch, its relation to `origin/main`, the latest release tag, commits since that tag, staged and unstaged diffs, and untracked files. Read relevant untracked files too: they do not appear in `git diff`.

   Stop and report if not on `main`, there are unresolved conflicts, or `origin/main` contains commits missing from local `main`. Local commits ahead of `origin/main` can be included in the release; inspect them because pushing `main` publishes them too.

   Current working-tree changes are valid release input. Having no commits since the last tag is also valid when changes for the requested release are still uncommitted. If there are neither new commits nor relevant pending changes, report that there is nothing to release.

2. Commit pending release changes when needed.

   Load the `commit` skill from the available skill catalog, or read its profile installation at `~/.agents/skills/commit/SKILL.md` (expand `~` to the user's home). Pass the changes belonging to this release as its scope. It reviews the diff, includes relevant new files, runs appropriate checks, forms a descriptive change commit and preserves unrelated local work.

   Continue after the change commit succeeds. If the skill is missing, report the missing dependency; do not silently skip pending changes. Keep this commit separate from the version bump. Unrelated local changes do not prevent a release and must remain outside it.

3. Choose and prepare the version.

   Use the requested argument; otherwise `feat:` among the release commits means minor, else patch. Consider all commits since the last release tag, including the change commit just created. Verify the proposed version is newer than the latest release, does not downgrade the package version and its tag does not already exist. An explicitly requested version already prepared in `Cargo.toml` can be used as-is. Show the version and the commits being released.

   Show the proposed version changes in `Cargo.toml` and `Cargo.lock` and obtain explicit approval before applying them or running commands that update those files. Bump only the `[package]` `version` in `Cargo.toml`. Run:
   ```sh
   cargo fmt --all -- --check
   cargo clippy --all-targets -- -D warnings
   cargo test
   ```
   Respect the sandbox Cargo settings from `AGENTS.md`; OAuth tests need loopback sockets. If an equivalent check already passed for the same source, it need not be repeated, but run `cargo test` after the version bump so `Cargo.lock` receives the new package version.

   Use the `commit` skill again with scope restricted to the version changes in `Cargo.toml` and `Cargo.lock` and message `chore: release vX.Y.Z`. Stop on any failed check or commit; do not tag or push an incomplete release.

4. Tag and push.

   Verify the release commit, version and selected changes are committed. Unrelated local changes may remain outside the release. Create `vX.Y.Z` on the release commit, then push the branch and tag together:
   ```sh
   git tag vX.Y.Z
   git push --atomic origin main vX.Y.Z
   ```
   Never force-push, delete or move a release tag without explicit authorization. If a push fails, inspect the remote branch and tag before retrying; do not bump the version again automatically.

5. Verify publication.

   The tag triggers `.github/workflows/release.yml` (3 targets, about 5 minutes). Run the lookup and watch in a background job. Set `tag` to the pushed version in the example below. Look up the tag's commit so the watch still follows the right run if HEAD changes.

   ```sh
   tag=vX.Y.Z
   release_sha=$(git rev-parse --verify "$tag^{commit}") || exit
   attempts=0
   while [ "$attempts" -lt 60 ]; do
       run_id=$(gh run list --workflow release.yml --event push --commit "$release_sha" \
           --json databaseId,headBranch \
           --jq "first(.[] | select(.headBranch == \"$tag\") | .databaseId) // empty") || exit
       if [ -n "$run_id" ]; then
           printf 'Watching release run %s\n' "$run_id"
           gh run watch "$run_id" --exit-status
           exit $?
       fi
       attempts=$((attempts + 1))
       sleep 10
   done
   printf 'No release run found for %s (%s)\n' "$tag" "$release_sha" >&2
   exit 1
   ```

   On success, use `gh release view vX.Y.Z --json url,assets` and verify 6 assets. On failure inspect `gh run view <id> --log-failed` and report the failed step, distinguishing a successful push from a failed publication.

Report the version and release URL on success. If blocked or failed, state the completed steps and the concrete blocker.
