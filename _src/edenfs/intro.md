---
sidebar_position: 1
---

# Introduction

EdenFS is a virtual filesystem for Sapling working copies. It fetches file contents from the server on demand, which helps improve the performance of `clone` and `goto`.

:::caution

EdenFS checkouts of Git repos are experimental. EdenFS isn't part of the public releases, so you need to [build it from source](/docs/edenfs/building.md).

:::

## Check out a Git repo

Clone a repo without a working copy, then create an EdenFS checkout of it:

```
cd ~
sl clone --git -U --config git.shallow=true https://github.com/meta/sapling sapling-backing
edenfsctl clone --rev main sapling-backing sapling-eden
```

Keep `sapling-backing`, since the checkout in `sapling-eden` reads commits and files from it. GitHub supports partial clone, so `sl clone` downloads only commits and trees.

## Things to know

- To clone over SSH, use a URL like `ssh://git@github.com/meta/sapling.git`. `sl clone --git` doesn't currently support the `git@github.com:meta/sapling.git` form.
- To enable partial clone on your own Git server, set `uploadpack.allowFilter` to `true`. If the server doesn't support filtering, Git warns and downloads the file contents during the clone. The EdenFS checkout still works.
- EdenFS fetches a file when something asks for its size, as `ls -l` does, not only when it's read.
- EdenFS runs `git fetch` with a fixed `PATH` that looks in `/usr/local/bin`, `/bin` and `/usr/bin`, and without most of your environment. If `git` is somewhere else, or fetches need a proxy, set them in `~/.edenrc`, then restart EdenFS:
  ```
  [daemon]
  environment = ["PATH=/opt/git/bin:/usr/local/bin:/bin:/usr/bin", "HTTPS_PROXY=http://proxy.example.com:8080"]
  ```
- Submodules aren't supported in EdenFS checkouts.
- After a reboot, run `edenfsctl start` to bring your checkouts back.
- `edenfsctl` runs `/usr/local/libexec/eden/edenfs_privhelper` to mount checkouts. If EdenFS is installed under another prefix, set `EDENFS_PRIVHELPER_PATH` to the installed helper before starting EdenFS. Unless the helper is setuid root, `edenfsctl` runs EdenFS with `sudo`.
