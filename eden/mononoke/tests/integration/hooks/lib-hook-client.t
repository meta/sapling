# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

Shared client setup for hook tests, included after lib-hook-repo.t once the
test has registered its hooks (the server reads them when it starts): start
the SLAPI server and clone the repo as repo2, following main and
pushing over SLAPI.

  $ monolode start slapi
  slapi server is up at * (pid *) (glob)
  $ sl clone -q mono:repo repo2
  $ cd repo2
