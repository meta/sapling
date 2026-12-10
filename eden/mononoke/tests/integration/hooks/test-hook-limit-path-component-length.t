# Copyright (c) Meta Platforms, Inc. and affiliates.
#
# This software may be used and distributed according to the terms of the
# GNU General Public License found in the LICENSE file in the root
# directory of this source tree.

#require jq
#debugruntest-compatible

#include "lib-hook-repo.t"

  $ cat > limit_path_length.json <<EOF
  > {
  >   "length_limit": 490
  > }
  > EOF
  $ monolode config set -R repo \
  >   'repo_config.hook_definitions={"limit_path_length": {"options_json": '"$(jq tojson limit_path_length.json)"'}}' \
  >   'repo_config.bookmark_rules={"main": {"includes": [{"name": "main"}], "hooks": {"limit_path_length": true}}}'
  set repo_config.hook_definitions in the RepoSpec for repo
  set repo_config.bookmark_rules in the RepoSpec for repo

#include "lib-hook-client.t"

  $ sl up tip
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved

A path component over 255 characters is rejected, even within the path length limit; a shorter one is accepted (S200449).
  $ DIR="flib/intern/__generated__/GraphQLMeerkatStep/flib/intern/entschema/generated/entity/profile_plus/EntPlatformToolViewerContextCallsiteMigrationRuleAction.php"
  $ NOT_TOO_LARGE_FILE="GQLG_Intern__PlatformToolViewerContextCallsiteMigrationRuleChangeRuleApiMappingResponsePayload__EntPlatformToolViewerContextCallsiteMigrationRuleAction__genPerformGraphQLPlatformToolViewerContextCallsiteMigrationRuleChangeRuleApiMappingMutationType.php"
  $ TOO_LARGE_FILE="GQLG_Intern__PlatformToolViewerContextCallsiteMigrationRuleChangeRuleDescriptionResponsePayload__EntPlatformToolViewerContextCallsiteMigrationRuleAction__genPerformGraphQLPlatformToolViewerContextCallsiteMigrationRuleChangeRuleDescriptionMutationType.php"

  $ sl up -q main
  $ mkdir -p "$DIR"
  $ touch "$DIR/$TOO_LARGE_FILE"
  $ sl ci -Aqm too_large
  $ sl push -r . --to main
  pushing rev a527eef669bc to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 1 file for upload
  edenapi: uploaded 1 file
  edenapi: queue 12 trees for upload
  edenapi: uploaded 12 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, a527eef669bc] (1 commit) to remote bookmark main
  abort: Server error: hooks failed:
    limit_path_length for 5d4a6fd6337a66abc4f6801c3c5b279cf01e784048f22a3cf2db6d0438793828: Path component length for "GQLG:Intern::PlatformToolViewerContextCallsiteMigrationRuleChangeRuleDescriptionResponsePayload::EntPlatformToolViewerContextCallsiteMigrationRuleAction::genPerformGraphQLPlatformToolViewerContextCallsiteMigrationRuleChangeRuleDescriptionMutationType.php.i" (256) exceeds length limit (>= 255)
  [255]

  $ sl up -q main
  $ mkdir -p "$DIR"
  $ touch "$DIR/$NOT_TOO_LARGE_FILE"
  $ sl ci -Aqm not_too_large
  $ sl push -r . --to main
  pushing rev 330a172698db to destination https://localhost:$LOCAL_PORT/edenapi/ bookmark main
  edenapi: queue 1 commit for upload
  edenapi: queue 0 files for upload
  edenapi: queue 12 trees for upload
  edenapi: uploaded 12 trees
  edenapi: uploaded 1 changeset
  pushrebasing stack (0a489c6e2d2c, 330a172698db] (1 commit) to remote bookmark main
  0 files updated, 0 files merged, 0 files removed, 0 files unresolved
  updated remote bookmark main to 330a172698db
