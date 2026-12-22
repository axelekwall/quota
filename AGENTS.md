# quota

- The repository is meant to become public. Keep tokens, account ids, e-mail addresses, host
  names and home paths out of code, fixtures and commit messages.
- `tests/fixtures/` holds real CLI output reduced to the fields the parsers read. Remove
  account and credit ids from anything added there.
- Release: set `version` in `Cargo.toml` on the default branch, then push the tag `v<version>`.
  CI builds the binaries and creates the GitHub release.
- CI has no macOS runner: it builds that binary on Linux, and neither tests nor runs it.
