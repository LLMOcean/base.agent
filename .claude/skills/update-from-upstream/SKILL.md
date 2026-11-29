---
name: update-from-upstream
description: Update a base-agent fork with the latest upstream framework release — merge upstream/main, resolve conflicts in fork-owned files only, apply CHANGELOG migration notes, verify. Use when asked to update, upgrade or sync the fork.
---

# Update a fork from upstream

```bash
git remote -v | grep upstream || git remote add upstream <base-agent repository URL>
git fetch upstream --tags
git switch -c update-upstream
git merge upstream/main          # never rebase: keep upstream history intact
```

- Conflicts in upstream files (`crates/**`, `examples/**`, `deploy/**`, `scripts/**`,
  `.github/**`, `docs/**`, `.agents/**`, `.claude/**`): take upstream's version
  (`git checkout --theirs <file>`). Fork changes there are not supported.
- Conflicts in fork files (`agent/**`, `config/agent.yaml`, `agent/README.md`): keep the fork's
  intent and apply the upstream change.
- Read `CHANGELOG.md` for every version between the old and new tag; apply each
  "Migration" note to `agent/**` and `config/agent.yaml`.
- Verify:
  ```bash
  cargo run -q -p agent -- schema        # refresh config/agent.schema.json
  cargo run -q -p agent -- check --json
  cargo clippy -p agent --all-targets -- -D warnings && cargo test -p agent
  ```
- Commit the merge with the upstream version in the message.
