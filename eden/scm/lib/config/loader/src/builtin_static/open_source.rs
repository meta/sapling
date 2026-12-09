/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use staticconfig::StaticConfig;
use staticconfig::static_config;

/// Config loaded only in OSS build.
pub static CONFIG: StaticConfig = static_config!("builtin:open_source" => r###"
[annotate]
default-flags=user short-date

[edenfs]
command=edenfsctl
legacy_command=edenfsctl
backing-repos-dir=~/.eden-backing-repos
match-backing-repo-dot-dir=true

[fsmonitor]
# TODO: T130638905 Update this
sockpath=/opt/facebook/watchman/var/run/watchman/%i-state/sock

[isl]
chromelike-user-data-dir = Sapling/Webview

[remotenames]
# TODO what's the right oss value for this?
autopullhoistpattern=
disallowedbookmarks=master
 remote/master
 main
 remote/main

[tweakdefaults]
singlecolonmsg=':' is deprecated; use '::' instead.

[ui]
style=sl_default
allowmerge=True
disallowedbrancheshint=use bookmarks instead
version-age-threshold-days=0

[committemplate]
defaultadvice=
emptymsg={if(title, title, defaulttitle)}\n
 Summary: {summary}\n
 Test Plan: {testplan}\n
commit-message-fields=Summary,"Test Plan"
summary-field=Summary

[smartlog]
names=master main

[amend]
autorestackmsg=automatically restacking children!

[init]
prefer-git=True

[color]
use-rust=false
"###);
