# Subspace

Subspace is a library and CLI tool for managing a tree of Git worktrees.

## Install

### CLI

Install with cargo

```sh
cargo install --locked --path bin
```

### Pi tool

Build the Pi tool and its TypeScript binding:

```sh
npm ci
npm run build
```

Load the package in Pi:

```sh
pi install /absolute/path/to/subspace
```

## Rebase with autosquash

Pass `--autosquash` to fold `fixup!` and `squash!` commits into their targets during a rebase.
It is off by default.
Unlike a plain rebase, it replays local commits even if the base has not moved.
Use `--preview` to inspect the replay before applying it.

```sh
subspace rebase --autosquash --preview
subspace rebase --autosquash
```

The Pi tool accepts `autoSquash: true` on `rebasePreview` and `rebase`.
Recovery actions (`rebaseContinue` and `rebaseAbort`) do not take this option.

## Forward Git arguments

`diff` and `log` compare workspace ranges, while `commits` shows the child-side commits from its stored fork point.
These three commands forward extra arguments to Git after `--`.

```sh
subspace diff --from main --to topic -- --stat
subspace log --from main --to topic -- --format=%s
subspace commits -- --format=%s
subspace commits --diff -- --name-only
```

The Pi tool accepts a `gitArgs` string array on `diff`, `log`, and `commits`.
For example, `{ "action": "log", "from": "main", "to": "topic", "gitArgs": ["--format=%s"] }` forwards `--format=%s` after `--`.
It does not accept `gitArgs` on rebase, merge, or other actions.
