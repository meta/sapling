# Monolode — local Mononoke deployments

Monolode runs a complete Mononoke deployment from one directory on a
dev machine, using the production config format: a Deployment with
named presets plus one RepoSpec per repo under a local `--config`
root. It replaces the old `mononoke-bootstrap` scripts, which
generated TOML config and used fixed ports.

A local deployment holds, under one directory: `monolode.json`
(deployment name, binary mode, last-bound ports), `binaries.txt`
(`name=path` per binary — the shape the integration tests already
use), `config/`, `configerator/`, `certs/`, `data/`, `run/` (pid and
bound-address files), `logs/`, and `bin/` for saved binaries.
`monolode.json` is only a pointer file: the Deployment and RepoSpecs
are the source of truth for repos.

## Quick start

```sh
# From an fbsource checkout (Meta builds):
monolode init ~/local/my-deployment --buck
cd ~/local/my-deployment
export PATH=$PWD/bin:$PATH            # init put monolode in bin/
monolode create-repo repo --hg        # Mercurial-personality repo
monolode create-repo gitrepo --git    # Git-personality repo
monolode start                        # core services; waits until each answers
monolode clone repo ~/local/my-clone
monolode status
monolode stop                         # every running service
monolode destroy --yes                # stop, unmount and delete the deployment
```

`start` with no arguments starts the core services; named services
start on request. `stop` with no arguments stops every running service, and `restart`
restarts them (with none running, it starts the core services). `start` blocks until each service passes a real
readiness probe (Mononoke `/health_check`, LFS `/health_check`, TCP
for the rest) and fails with the service log tail otherwise — pass
`--no-wait` to skip that. The first start binds port 0; the bound port
is recorded in `monolode.json` and reused on restart (with a fresh-port
fallback), so client configs do not go stale.

Arguments after `--` go to one service's server as extra flags, and
`restart` passes them again until a plain `start` of that service:
`monolode start git -- --upstream-lfs-server URL`.

## Services

| Service | Started by default | Binary | Notes |
|---|---|---|---|
| `slapi` | yes | `mononoke` | The SLAPI (EdenAPI/Mononoke) server |
| `scs` | yes | `scs_server` | Source Control Service (Thrift) |
| `git` | yes | `git_server` | Serves git repos (`heads/*` bookmarks) |
| `lfs` | on request | `lfs_server` | Git LFS, plain HTTP |
| `land_service` | on request | `land_service` | Land service (fbcode builds only) |

Each service logs to `logs/<service>.log` and writes its scuba samples,
one JSON object per line, to `logs/<service>_scuba.json`. Services and
one-shot tools write scribe logs to files in `scribe/`, one per
category. Nothing goes to the production scuba datasets or scribe
categories.

## Where the binaries come from

One of these at `init` time, recorded in `binaries.txt`:

- `--buck` — build with `buck2` (Meta builds; see below) and record
  the output paths. `monolode binaries refresh` rebuilds and
  regenerates `binaries.txt`, from the checkout the current directory
  is in, else the one `init` recorded in `monolode.json`.
- `--save` — build with Buck, then copy stripped binaries into
  `bin/` (`objcopy --strip-debug`); stable until the next
  `binaries refresh`. `monolode binaries save` does the same copy for
  the current binaries without rebuilding. Both save Monolode itself
  too (every other mode leaves a `bin/monolode` symlink).
- `--prod` — fetch the production `fbpkg` packages and mount them
  with squashfuse under `fbpkg/<name>/mnt`; the one-shot tools
  (admin, testtool, scsc, gitimport, gitexport) are still Buck-built,
  and there are no LFS or land service packages, so a `--prod`
  deployment has neither. `binaries refresh`
  fetches every package, and unmounts every image it replaces,
  before swapping any, so a failure leaves the old binaries running.
- `--bin-dir DIR` — use binaries already in a directory. `lfs_server`,
  `land_service`, `gitimport` and `gitexport` may be absent (the land
  service does not exist in open-source builds).
- `--binaries-file FILE` — read `name=path` lines from a file. As
  with `--bin-dir`, the optional binaries may be absent.

Buck builds default to `@fbcode//mode/opt`. `--oss` selects
`@fbcode//mode/dev-rust-oss`, `--dev` selects `@fbcode//mode/dev`,
and `--mode MODE` passes any other Buck mode through (applied at
`init --buck/--save/--prod` and `binaries refresh`).

### Inputs from the environment

Each `init` input that has no flag falls back to the environment, so a
test runner can stage everything once: `MONOLODE_CERTS_DIR`,
`MONOLODE_JUST_KNOBS`, and, when no binary mode flag is given,
`MONOLODE_BIN_DIR` or `MONOLODE_BINARIES_FILE`. Explicit flags always
win.

Inside a test (`TESTTMP` set), the Mononoke integration runner's own
variables are read too: `TEST_CERTS`, `JUST_KNOBS_DEFAULTS` (a file
or a directory holding `just_knobs.json`), and the binaries it stages
one per variable (`MONONOKE_SERVER`, `SCS_SERVER`, `SCS_CLIENT`, ...).
A test group stages only the binaries its BUCK target depends on, so
the deployment holds just those; starting a service whose binary was
not staged fails with a message naming the variable to add.

## Repos, config, knobs

```sh
monolode create-repo repo --hg          # or --git; --id N to pick the numeric id
monolode config get [-R REPO] [--raw] [KEY...]   # dotted paths; all when none given
monolode config set [-R REPO] KEY=VALUE...       # JSON values, or bare words
monolode config edit [-R REPO]                   # $EDITOR, revalidated on save
monolode knobs list|get|set ...
```

`create-repo --git` also records Mononoke as the repo's git source of
truth (the git server refuses pushes otherwise) and points `HEAD` at
`heads/main`, so a plain `git clone` checks it out. When servers are
running, `create-repo` waits until they serve the new repo.

Keys are dotted paths, as `config get` prints them:
`repo_config.lfs.threshold`, `repo_config.bookmarks[0]`. A key that is
more than letters, digits, `_` and `-` goes in brackets as a quoted
JSON string, as in
`repo_config.source_control_service.service_write_restrictions["clusterops.fbservices"]`.
`acls get|set` take the same paths.

Without `-R` these address the Deployment. `config get -R REPO` shows
the repo's effective config: its RepoSpec layered over the preset it
names, as the servers resolve it. Values print as dotted
`path = value` lines with enum values and enum map keys named (`get`
and `set` accept the names too); on a terminal the repo's own values
are bold and preset values dimmed. `--raw` shows the
RepoSpec as written, and `--json` prints JSON. Keys that do not exist
in the config schema are rejected, including fields inside object
values passed to `set` and in `edit` saves. `set` writes only the
fields it is given, so the rest stay inherited, except where the schema
does not let a RepoSpec leave a field unset: setting
`repo_config.filestore.chunk_size` also copies the repo's current
`concurrency` into the RepoSpec, which would otherwise override the
preset's with its default. This goes once those fields become optional.

Edits are validated (parsed as the generated thrift types and through
the metaconfig parser) before anything is written. Running servers
pick up RepoSpec edits live through the repos-manager reconcile loop,
and knob edits in `configerator/just_knobs.json` within about a second
(knobs a server reads only at startup still need a restart); Deployment
edits take effect on the next start. `config set --wait` and
`knobs set --wait` return once every running service has applied the
change.

Each service serves a debug socket at `run/<service>.sock`: one request
line, one JSON reply line. `monolode debug reload [NAME...]` asks every
running service to re-read and apply its `config`, `acls`, `knobs`,
`bookmarks` and `redaction` (or the named ones) and waits until nothing
is outstanding; tests that edit `acls.json` or other files directly use
it instead of sleeping or restarting. Services started from binaries
that predate `--debug-socket`, such as older production packages, have
no socket, so `--wait` and `debug reload` fail while one runs.

`monolode acls get [PATH...]` prints the deployment's ACL file
(`acls.json`, read by every service and tool) or values from it, and
`monolode acls set PATH=VALUE...` edits it, checking that the ACL
provider can still read it; with `--wait` it returns once running
services have reloaded it. For example, `monolode acls set --wait
"groups.NAME=$(monolode acls get repos.default.actions.read)"` makes a
group of the test client identities.

`create-repo --git` records Mononoke as the repo's git source of truth,
which the git server needs to take pushes. `monolode source-of-truth
REPO` prints it; `monolode source-of-truth REPO metagit` (or `mononoke`,
`locked`, `reserved`) records another, and `--clear` removes the record.

## Clients and one-shot tools

```sh
monolode saplingrc REPO      # writes client/<repo>.saplingrc, prints its path
monolode clone REPO DIR [-- ARGS]   # Sapling for --hg repos, git clone for --git repos
monolode clone --as client1 REPO DIR   # git: present another test certificate
monolode scsc log --repo REPO -B main   # scsc with SCS address + cert env set
eval "$(monolode env)"       # SLAPI/SCS/GIT/LFS/LAND_SERVICE ports + scsc env
monolode admin ...           # mononoke_admin with the local deployment's config flags
monolode testtool drawdag -R repo --derive-all
monolode gitimport -R REPO GIT_REPO_PATH full-repo   # import a local git repo
monolode gitexport -R REPO -B main -p PATH -o OUT    # export paths as a git bundle
monolode git-bundle-generator --filter-repos REPO --oneshot ...   # git bundles (Meta builds)
monolode logs [-f] SERVICE
monolode port SERVICE        # the port SERVICE is bound to
monolode debug scs bookmark-wait -R REPO -B BOOKMARK [--expect COMMIT]
monolode debug reload [NAME...]   # wait for running services to apply changes
```

Arguments after `--` go to the client or tool untouched: `monolode clone
REPO DIR -- --mirror` passes `--mirror` to `git clone`, and `monolode
scsc -- --json lookup ...` gives `--json` to scsc rather than Monolode.
Without `--`, a tool's arguments still reach it once its first argument
is not one of Monolode's own options.

The generated Sapling config keeps clients off the legacy wire
protocol, with the settings production clients get as it is retired,
and a `monolode clone` includes the file, so regenerating it reaches
existing clones. Clones name the repo `monolode:<repo>` (git:
`monolode:<repo>.git`), and the generated configs map that to the
server's current port, so clones keep working when a restart has to
pick a new port. A git clone includes `client/gitconfig`, which holds
the certificates too; a clone made `--as NAME` presents `certs/NAME.crt`
instead of `client0` and includes `client/gitconfig-NAME`, regenerated
with the rest at each start. A git clone also includes
`client/<repo>.gitconfig`, which points `lfs.url` at the repo on the
LFS server while that runs. `monolode env` sets the `THRIFT_TLS_*` variables production
Sapling also reads, so evaluate it in a subshell rather than your
working shell.

`client/saplingrc` holds the same Sapling settings without a repo's path
or name. A config that includes it (`%include`) can clone any repo of the
deployment with `sl clone monolode:<repo>`, or `sl clone mono:<repo>` as
Mononoke's integration tests do, and as it is rewritten at each start,
those clones follow a port change too.

Commit cloud works between clones of a repo (`sl cloud join`, then
`sl cloud sync`): the generated Sapling config accepts the local server,
`acls.json` lets the test client identities use every workspace
(`init --no-commit-cloud-allow-list` leaves that out), and the repo
config sends no commit cloud notifications to production. Integration
tests use the local server's commit cloud only when they opt in with
`commitcloud.servicetype=edenapi`; the test runner's default config
keeps commit cloud inside `$TESTTMP`, and automatic backup is off.

`admin` and `testtool` run at `--log-level WARN` unless the arguments
pass `--log-level` or `--debug`; `gitimport` and `gitexport` keep INFO,
where they report what they imported. `gitimport` also gets
`--git-command-path` (`git.real` where the host has it, else `git`) and
the test client certificate for LFS servers, unless the arguments set
them. The git bundle generator is Meta-only; local deployments serve
their repos to it, so it finds them with `--load-all-repos-in-tier`. The
repo is always named in the arguments (`-R REPO`). `debug scs bookmark-wait` polls SCS until the
bookmark exists (at `COMMIT`, if given) and prints where it points.

`--hg` names the Mononoke commit-identity scheme (RawCommitIdentity
HG), the same HG as the production config; there is deliberately no
`--sapling` flag. Generated Sapling client configs are named
`<repo>.saplingrc`.

## Tests

```sh
buck2 test fbcode//eden/mononoke/tools/monolode:monolode     # unit tests
buck2 test fbcode//eden/mononoke/tools/monolode:smoke_test   # Cram smoke test
```

The smoke test (`smoke/test-smoke.t`) creates a local deployment, derives all
data for one repo of each personality, and pushes/clones through the
real clients. It is the drift detector for the derived-data preset in
`src/config.rs`: if a type stops deriving, `drawdag --derive-all`
fails. Use `@fbcode//mode/dev-nosan` for the server binaries on a
devserver (the dev/ASAN `git_server` build crashes at startup there)
and `@fbcode//mode/dev-rust-oss` to check the open-source build
(same services, OSS certificates and caching).

### Monolode in integration tests

A Mononoke integration test can drive a local deployment instead of
sourcing `library.sh`. Mark it `#debugruntest-compatible`; the test
runner then provides `monolode` (with `MONOLODE_DIR` set to
`$TESTTMP/deployment` and the staged binaries, certificates and
JustKnobs passed through) and `scsc`, `testtool`, `admin`, `gitimport`,
`gitexport` and `testtool_drawdag` commands that run through Monolode. External tools
need `#require` (for example `#require git`), and HTTP requests use
the runner's `sslcurlas`. The test group's BUCK `deps` decide which
binaries are staged, and so which services its tests can start;
starting one that was not staged fails naming the variable to add. A
test starts with:

```
  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --hg
  created repo repo (id 1)
  $ monolode start scs
  scs server is up at * (pid *) (glob)
```

Setup shared by several tests goes in a `lib-*.t` file included with
`#include "lib-name.t"`; see `tests/integration/scs/lib-scs-setup.t`.

Design notes: https://artifacts.internalmeta.com/a/1742450446811999
Task: T294800426
