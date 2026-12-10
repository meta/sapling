# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#debugruntest-compatible
#require git

  $ monolode init deployment
  created local deployment $TESTTMP/deployment (deployment deployment, binaries: env)
  $ monolode create-repo repo --git
  created repo repo (id 1)

# Setup git repository
  $ GIT_REPO_ORIGIN="$TESTTMP/origin/repo-git"
  $ git init -q "$GIT_REPO_ORIGIN"
  $ cd "$GIT_REPO_ORIGIN"
  $ echo "this is root level README file. this is root level README file. this is root level README file" > README.md
  $ echo "assume that this is root level bootstrap script. assume that this is root level bootstrap script. assume that this is root level bootstrap script" > bootstrap.sh
  $ echo "this is the license file, everyone can use this code. this is the license file, everyone can use this code. this is the license file, everyone can use this code" > LICENSE.md
  $ git add .
  $ git commit -qam "Added root level information"
  $ git tag -a -m "new tag" first_tag

  $ mkdir -p client/android
  $ mkdir -p client/ios
  $ echo "this is the client directory that contains android and ios code. this is the client directory that contains android and ios code" > client/README.md
  $ echo "android source code file for main. android source code file for main. android source code file for main. android source code file for main" > client/android/main.java
  $ echo "ios source code file for main. ios source code file for main. ios source code file for main. ios source code file for main." > client/ios/main.swift
  $ git add .
  $ git commit -qam "Added client side files"
  $ git tag -a -m "client code tag" client_tag

  $ mkdir -p service/common
  $ mkdir -p service/routing
  $ mkdir -p service/handlers
  $ echo "this is backend routing code. this is backend routing code. this is backend routing code." > service/routing/route.rs
  $ echo "this is controller handler code. this is controller handler code. this is controller handler code." > service/handlers/main.rs
  $ echo "this is common library used across the service crates. this is common library used across the service crates. this is common library used across the service crates." > service/common/lib.rs
  $ git add .
  $ git commit -qam "Added server side files"
  $ git tag -a -m "server code tag" server_tag

  $ mkdir -p web/browser
  $ mkdir -p web/stylesheets
  $ echo "this is the web directory that contains JavaScript code. this is the web directory that contains JavaScript code. this is the web directory that contains JavaScript code" > web/README.md
  $ echo "this is the website code in JS. this is the website code in JS. this is the website code in JS" > web/browser/script.js
  $ echo "this is the style sheets stuff. this is the style sheets stuff. this is the style sheets stuff" > web/stylesheets/design.css
  $ git add .
  $ git commit -qam "Added website related files"
  $ git tag -a -m "website code tag" website_tag

# Import it into Mononoke
  $ cd "$TESTTMP"
  $ gitimport -R repo --log-level WARN "$GIT_REPO_ORIGIN" --generate-bookmarks full-repo
  $ monolode start git
  git server is up at * (pid *) (glob)

# As a reference, a sparse checkout of a blobless clone of the original repo.
# Git fetches the blobs it checks out on demand. `git ls-files -t` marks
# materialized files H and skipped ones S.
  $ git clone -q --filter=blob:none --no-checkout file://"$GIT_REPO_ORIGIN" local
  $ cd local
  $ git sparse-checkout init --cone
  $ git checkout -q main
  $ git ls-files -t
  H LICENSE.md
  H README.md
  H bootstrap.sh
  S client/README.md
  S client/android/main.java
  S client/ios/main.swift
  S service/common/lib.rs
  S service/handlers/main.rs
  S service/routing/route.rs
  S web/README.md
  S web/browser/script.js
  S web/stylesheets/design.css
  $ git sparse-checkout set client/android
  $ git ls-files -t
  H LICENSE.md
  H README.md
  H bootstrap.sh
  H client/README.md
  H client/android/main.java
  S client/ios/main.swift
  S service/common/lib.rs
  S service/handlers/main.rs
  S service/routing/route.rs
  S web/README.md
  S web/browser/script.js
  S web/stylesheets/design.css

# The same from Mononoke
  $ cd "$TESTTMP"
  $ monolode clone repo repo -- --filter=blob:none --no-checkout 2>/dev/null
  $ cd repo
  $ git sparse-checkout init --cone
  $ git checkout -q main 2>/dev/null
  $ git ls-files -t
  H LICENSE.md
  H README.md
  H bootstrap.sh
  S client/README.md
  S client/android/main.java
  S client/ios/main.swift
  S service/common/lib.rs
  S service/handlers/main.rs
  S service/routing/route.rs
  S web/README.md
  S web/browser/script.js
  S web/stylesheets/design.css
  $ git sparse-checkout set client/android 2>/dev/null
  $ git ls-files -t
  H LICENSE.md
  H README.md
  H bootstrap.sh
  H client/README.md
  H client/android/main.java
  S client/ios/main.swift
  S service/common/lib.rs
  S service/handlers/main.rs
  S service/routing/route.rs
  S web/README.md
  S web/browser/script.js
  S web/stylesheets/design.css
