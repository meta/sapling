# Local Development Testing with Mononoke

This guide covers running a local Mononoke instance for testing server-side
features. It uses **Monolode**, which creates and manages a complete local
deployment (Mononoke server, SCS and git server) in one directory, with production-format config.

## Prerequisites

- A devserver (OnDemand may not work)
- Buck2 for building binaries

## Quick Start

### 1. Create a local deployment

Pick a directory for your local Mononoke deployment. This guide uses
`~/local/mymononoke`:

```bash
buck2 run @fbcode//mode/opt fbcode//eden/mononoke/tools/monolode:monolode -- \
  init ~/local/mymononoke --buck
```

`init` builds the server binaries with Buck, records their paths in
`~/local/mymononoke/binaries.txt`, and writes the config: a Deployment
and per-repo RepoSpecs under `~/local/mymononoke/config`, plus
certificates, JustKnobs, ACLs and data directories. Other binary sources are available:
`--save` (copy stripped binaries into the local deployment, stable across rebuilds),
`--prod` (fetch the production fbpkg packages and mount them with
squashfuse; there are no LFS or land service packages, so a `--prod`
deployment has neither), `--bin-dir DIR` and `--binaries-file FILE`. Run
`monolode binaries refresh` to rebuild or refetch later; it works from
outside the checkout too.

`init` also puts `monolode` itself in the deployment's `bin/`. The rest
of this guide runs it as plain `monolode`, so put it on your `PATH`:

```bash
export PATH=~/local/mymononoke/bin:$PATH
```

### 2. Create a repo and start the servers

```bash
export MONOLODE_DIR=~/local/mymononoke
monolode create-repo mymononoke --hg
monolode start
monolode status
```

`create-repo --hg` creates a Mercurial-personality repo (`--git` for a Git
repo). `start` starts the Mononoke server, SCS and the git server, and
blocks until each one is actually answering; ports are chosen freely the
first time and reused on later restarts, so client config stays valid.
`monolode start lfs` and `monolode start land_service` start the others.
A repo created while the servers run is picked up live: `create-repo`
waits until they serve it. Use `monolode logs slapi -f` to follow a
server's log, and `monolode stop` to stop every running service when you
are done.

### 3. Clone and create test commits

```bash
monolode clone mymononoke ~/local/hg
cd ~/local/hg

echo "base" > base.txt
sl add base.txt
sl commit -m "Base commit"
sl push --to main --create
```

A new repo has no `main` yet, so the first push needs `--create`; later
pushes are plain `sl push --to main`.

`monolode clone` generates the Sapling config for the repo
(`monolode saplingrc mymononoke` prints where it is) and clones with it.
For a Git repo, `monolode clone <repo> <dir>` uses `git clone` with the
local deployment's certificates, and the clone keeps them for later
fetches and pushes. Clones name the repo `monolode:<repo>`, which the
generated configs map to the server's current port, so a clone keeps
working if a restart has to move a server to a new port. Git branches are bookmarks with a `heads/`
prefix (`heads/main`), and `create-repo --git` points `HEAD` at
`heads/main`, so a plain clone checks it out. To make some commits without
a client, `monolode testtool drawdag -R mymononoke --derive-all` accepts
the usual drawdag input on stdin (`# bookmark: B heads/main` for a Git
repo).

Commit cloud works too: `sl cloud join` connects a clone to your
workspace, and `sl cloud sync` shares its draft commits with other clones
of the same repo.

For SCS, `monolode scsc log --repo mymononoke -B main` runs scsc with
the deployment's bound SCS address and certificate environment set for
you. Client wiring is also printable: `monolode env` prints exports for
the server ports and the `scsc` certificate variables. Evaluate them in
a subshell, as in `( eval "$(monolode env)"; scsc --host "[::1]:$SCS_PORT" ... )`:
production Sapling reads the same `THRIFT_TLS_*` variables, so its calls
fail in a shell that has them pointing at the test certificates.

### 4. Creating merge commits

Client-side merges are disabled by default. Enable them with
`--config ui.allowmerge=True`:

```bash
# Create branch A
echo "a" > branch_a.txt
sl add branch_a.txt
sl commit -m "Branch A"

# Create branch B from main
sl goto remote/main
echo "b" > branch_b.txt
sl add branch_b.txt
sl commit -m "Branch B"

# Merge
sl merge -r <branch-a-hash> --config ui.allowmerge=True
sl commit -m "Merge A and B"
sl push --to main

# The server lands the merge and its parents under new hashes
sl goto remote/main
```

Merge pushes go over SLAPI, which needs a Sapling build from 5 November
2026 or later. The pushed merge lands under new hashes, so go to
`remote/main` before committing again; a commit on top of the old local
copy fails to push.

### 5. Admin CLI

The admin CLI and testtool run against the local deployment with its config flags
added automatically:

```bash
# Derive data for the main bookmark
monolode admin derived-data -R mymononoke derive -B main -T <type>

# Check if derived data exists
monolode admin derived-data -R mymononoke exists -B main -T <type>

# List manifest contents
monolode admin derived-data -R mymononoke list-manifest -B main \
  --manifest-type <manifest-type> -r
```

The `-i <hash>` flag accepts full 40-character hg hashes as an alternative
to `-B <bookmark>`. `list-manifest` takes manifest names (`unodes`,
`hg-manifests`, ...; `list-manifest --help` lists them), not the
derived data names `-T` takes, and lists only a manifest that is already
derived unless you pass `--derive`.

To fill a Git repo from an existing git repository on disk, run
`monolode gitimport -R mygitrepo --generate-bookmarks /path/to/git/repo full-repo`;
running git servers serve the imported branches at once. `monolode
gitexport -R mymononoke -B main -p some/dir -o /tmp/exported.bundle` writes
the history of some paths as a git bundle (`git clone` it).

### 6. Editing repo config

The Deployment is at `$MONOLODE_DIR/config/deployments/<name>.json`
and each repo's `RepoSpec` is at
`$MONOLODE_DIR/config/repos/local/<repo>.json`. These are the
production config formats, and running servers pick RepoSpec changes
up live through the repos-manager reconcile loop; JustKnobs edits reach running servers within
about a second. `monolode config set --wait` returns once the running
servers have applied a RepoSpec change.

### 7. Starting fresh

```bash
monolode destroy --yes
# Then re-run init and create-repo as above.
```

`destroy` stops every service, unmounts the package images a `--prod`
deployment mounted (a plain `rm -rf` fails on them), and deletes the
deployment.

## Watching the servers

There is no foreground server process to keep in a tmux pane; servers run
detached and write logs under `$MONOLODE_DIR/logs/`. To watch one, follow
its log in a pane:

```bash
tmux new-window -a -n "mononoke-log" -c "$HOME/local/mymononoke"
monolode logs slapi -f
```

## Troubleshooting

### Stale config after editing a RepoSpec

RepoSpec edits are picked up live; if a change does not seem to apply,
check the service log for a config-parse error (an invalid edit is
kept on disk but rejected by the server) and confirm the edit went to
the repo's RepoSpec under `config/repos/local/`. JustKnobs changes
need `monolode restart`.

### Permission errors with `scsc`

Use `monolode scsc` (it sets the certificate environment and `--host`
for you), or evaluate `monolode env` in a subshell, as above, so the
`THRIFT_TLS_*` variables point at the local deployment's certificates,
and pass `--host "[::1]:$SCS_PORT"` yourself.

### Stale data after code changes

The local deployment's blobstore and databases live under `$MONOLODE_DIR/data/`.
Rebuild the binaries (`monolode binaries refresh` in buck mode), restart,
or start fresh as above if you need a clean deployment.
