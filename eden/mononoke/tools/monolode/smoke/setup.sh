#!/bin/bash
# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License version 2.

# shellcheck shell=bash
#
# Staging for the Monolode Cram smoke tests: link the Buck-built
# binaries under the names Monolode expects, and resolve the filegroup
# layouts for certs and JustKnobs. The same staging serves fbcode and
# open-source builds.

if [[ -z "${MONOLODE:-}" ]]; then
  echo "Required MONOLODE is not set." >&2
  exit 1
fi

# So bash expands our aliases.
[ "$TESTSHELL" = "/bin/bash" ] && shopt -s expand_aliases

mkdir -p bins
ln -sf "$(realpath "$MONOLODE_TEST_MONONOKE")" bins/mononoke
ln -sf "$(realpath "$MONOLODE_TEST_SCS_SERVER")" bins/scs_server
ln -sf "$(realpath "$MONOLODE_TEST_GIT_SERVER")" bins/git_server
ln -sf "$(realpath "$MONOLODE_TEST_LFS_SERVER")" bins/lfs_server
if [[ -n "$MONOLODE_TEST_LAND_SERVICE" ]]; then
  ln -sf "$(realpath "$MONOLODE_TEST_LAND_SERVICE")" bins/land_service
fi
ln -sf "$(realpath "$MONOLODE_TEST_ADMIN")" bins/admin
ln -sf "$(realpath "$MONOLODE_TEST_TESTTOOL")" bins/testtool
ln -sf "$(realpath "$MONOLODE_TEST_SCSC")" bins/scsc
ln -sf "$(realpath "$MONOLODE_TEST_GITIMPORT")" bins/gitimport
ln -sf "$(realpath "$MONOLODE_TEST_GITEXPORT")" bins/gitexport

CERTS="$(realpath "$MONOLODE_TEST_CERTS")"
if [[ -f "$CERTS" ]]; then CERTS="$(dirname "$CERTS")"; fi
export CERTS
KNOBS="$(realpath "$MONOLODE_TEST_JUST_KNOBS")"
if [[ -d "$KNOBS" ]]; then KNOBS="$(find "$KNOBS" -name just_knobs.json -print -quit)"; fi
export KNOBS

export HGUSER="Monolode Smoke <monolode-smoke@example.com>"
# Match the integration-test glog level for one-shot tools (admin/testtool).
export GLOG_minloglevel=5
export MONOLODE_DIR="$PWD/deployment"

alias monolode='$MONOLODE'
