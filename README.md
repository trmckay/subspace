# Subspace

Subspace is a library and CLI tool for managing a tree of Git worktrees.

## Install

### CLI

Install with cargo

```sh
cargo install --locked --path bin
```

### Pi tools

Build the Pi tools and their TypeScript binding:

```sh
npm ci
npm run build
```

Load the package in Pi:

```sh
pi install /absolute/path/to/subspace
```

Pi exposes a separate `subspace_*` tool for each operation.
For example, `subspace_inspect_workspace` runs `subspace inspect workspace`.
Pass the operation's parameters directly. There is no `action` parameter.

## Rebase with autosquash

Pass `--autosquash` to fold `fixup!` and `squash!` commits into their targets during a rebase.
It is off by default.
Unlike a plain rebase, it replays local commits even if the base has not moved.
Use `--preview` to inspect the replay before applying it.

```sh
subspace rebase --autosquash --preview
subspace rebase --autosquash
```

In Pi, `subspace_rebase_preview` and `subspace_rebase` accept `autoSquash: true`.
`subspace_rebase_continue` and `subspace_rebase_abort` do not accept this option.

## Forward Git arguments

`diff` and `log` compare workspace ranges, while `commits` shows the child-side commits from its stored fork point.
These three commands forward extra arguments to Git after `--`.

```sh
subspace diff --from main --to topic -- --stat
subspace log --from main --to topic -- --format=%s
subspace commits -- --format=%s
subspace commits --diff -- --name-only
```

In Pi, only `subspace_diff`, `subspace_log`, and `subspace_commits` accept a `gitArgs` string array.
For example, pass `{ "from": "main", "to": "topic", "gitArgs": ["--format=%s"] }` to `subspace_log`.
