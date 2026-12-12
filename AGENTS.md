# NT Bridge

## Verify changes

Use the stable Rust toolchain. Run `cargo fmt --check`,
`cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked`.
Tests use simulated modules and loopback sockets. Hardware probes in `examples/`
can write to the module or SD card. Use them only on an authorized scratch setup.

## Publish a release

Use the public [No-Such-Device/nt-bridge repository](https://github.com/No-Such-Device/nt-bridge).
Run these steps from the repo root in Bash. Replace `vX.Y.Z` with the new version.

1. Set the package version in `Cargo.toml` to `X.Y.Z` without the v. Run
   `cargo check` to refresh the root entry in `Cargo.lock`. Review the diff.
   Update the README for user-visible changes and write `docs/releases/vX.Y.Z.md`
   for the release page. Without that file the workflow generates notes.
2. Run the checks above. For pipeline changes also run `actionlint` and
   `shellcheck scripts/release.sh`. Commit the intended files and push `main`.
3. Test the builds with `gh workflow run release.yml --ref main`.
   Find that run with `gh run list --workflow release.yml --event workflow_dispatch`
   and watch it with `gh run watch RUN_ID --exit-status`. A manual run uploads
   test archives and skips publishing. Confirm all three builds pass on the
   intended commit.
4. Run `scripts/release.sh vX.Y.Z`. It checks the tag format, tracked changes,
   published main commit, tag availability and CLI version, runs tests, then
   pushes an annotated tag. **Pushing the tag starts publication.**
5. Watch the tag run with `gh run list --workflow release.yml --event push`
   and `gh run watch RUN_ID --exit-status`. Each runner tests, builds and checks
   the executable version. The publish job waits for Windows x64, Linux x86-64
   and universal macOS archives and attaches them with `SHA256SUMS`.
6. Check `gh release view vX.Y.Z`. Download into a fresh directory and check
   the published files. On macOS use `shasum -a 256 -c SHA256SUMS` in place
   of `sha256sum -c SHA256SUMS`.

   ```bash
   out=$(mktemp -d)
   gh release download vX.Y.Z --dir "$out"
   (cd "$out" && sha256sum -c SHA256SUMS)
   ```

   Inspect all three archives for the executable, README and LICENSE. Run the
   local platform's extracted executable with `version`. Confirm the public
   release URL and report it with the final `git status --short --branch`.

If a job fails, inspect `gh run view RUN_ID --log-failed`. Retry a transient
failure with `gh run rerun RUN_ID --failed`. If the source needs a fix after
tagging, commit it and release a new patch version. Keep published tags intact.
