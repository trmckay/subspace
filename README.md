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
