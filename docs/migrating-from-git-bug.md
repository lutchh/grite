# Migrating from git-bug

[git-bug](https://github.com/git-bug/git-bug) is a distributed, offline-first
issue tracker that stores its issues inside a git repository. `grite import
git-bug` is a one-way importer that reads git-bug's JSON output and replays it
as grite issues, comments, labels and state. It needs no Go code and no access
to git-bug's internal storage.

Initialize grite in the repository before importing:

```bash
grite init
```

## Importing from files

Produce one `<id>.json` file per bug from the git-bug repository:

```bash
mkdir -p git-bug-export && git bug bug --format json | jq -r '.[].id' | while read -r id; do git bug bug show "$id" --format json > "git-bug-export/$id.json"; done
```

Then import the directory:

```bash
grite import git-bug --input git-bug-export
```

`--input` accepts either a directory of `<id>.json` files (one per
`git bug bug show <id> --format json` call) or a single JSON file containing an
array of `BugSnapshot` objects. The export step above needs `jq`; the import
itself does not need `jq` or git-bug.

## Importing directly from a repository (`--from-repo`)

If git-bug is installed and `git-bug` is on `PATH`, grite can list and read the
bugs itself:

```bash
grite import git-bug --from-repo
```

This runs `git bug bug --format json` and
`git bug bug show <id> --format json` in the current repository. If `git bug`
is not available, the command fails with a clear message; use `--input`
instead.

## What is imported

For each git-bug bug:

- the **title** becomes the issue title;
- the **first comment** (`message`) becomes the issue body, because in git-bug
  the first comment is the bug's description;
- the **remaining comments** are added as issue comments, each prefixed with
  `**<author name>** (imported from git-bug):` (the author name falls back to
  the git-bug login when no name is set);
- the bug's **labels** are attached together with an idempotency label
  `git-bug:<id>`;
- if `status` is `closed`, the issue is closed after its comments are added.

## What is not imported

- **Authors** are not preserved as identities. Original authors become text in
  comment bodies, and every imported event is attributed to the grite actor
  running the import.
- **Timestamps** are not preserved. Issue and comment times become the import
  time.
- **Edit history** is dropped: only the current snapshot from `git bug bug show`
  is imported.
- **Reactions** and other git-bug metadata (actors, participants, bridge
  metadata) are dropped.

The import is one-way: changes made in grite are not written back to git-bug.

## Idempotency, dry runs and JSON output

Before creating an issue, grite looks for an existing issue (open or closed)
with the label `git-bug:<id>`. If one exists, the bug is skipped, so running the
import again does not create duplicates.

Preview what would happen without writing anything:

```bash
grite import git-bug --input git-bug-export --dry-run
```

Use `--json` for machine-readable counts:

```json
{ "created": 2, "skipped": 1, "errors": 0 }
```

With `--dry-run --json`, nothing is written and the payload includes the
planned count: `{ "created": 0, "skipped": 1, "errors": 0, "dry_run": true, "would_create": 2 }`.
If one bug fails to import, the remaining bugs are still processed, the
failure is reported as a warning and `errors` is incremented.

## Notes

- `grite import` runs locally in the CLI process, not through `grite-daemon`.
  If a daemon is running and owns the local store, stop it first with
  `grite daemon stop`.
- After importing, run `grite sync --push` to publish the new events to a
  remote.
