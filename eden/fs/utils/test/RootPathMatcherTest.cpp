/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/utils/RootPathMatcher.h"

#include <gtest/gtest.h>

using namespace facebook::eden;

TEST(RootPathMatcherTest, literalRootsAndExclusions) {
  RootPathMatcher matcher{
      {RelativePath{"a/keep"}, RelativePath{"a/drop/reinclude"}},
      {RelativePath{"a/drop"}},
      CaseSensitivity::Sensitive};
  EXPECT_FALSE(matcher.matchesPath(RelativePathPiece{"a"}));
  EXPECT_EQ(
      matcher.lookup(RelativePathPiece{"a"}).match,
      RootPathMatcher::Match::Ancestor);
  EXPECT_EQ(
      matcher
          .child(
              matcher.lookup(RelativePathPiece{"a"}),
              PathComponentPiece{"keep"})
          .match,
      RootPathMatcher::Match::Included);
  EXPECT_TRUE(matcher.matchesPath(RelativePathPiece{"a/keep"}));
  EXPECT_TRUE(matcher.matchesPath(RelativePathPiece{"a/keep/file"}));
  EXPECT_FALSE(matcher.matchesPath(RelativePathPiece{"a/keeper"}));
  EXPECT_EQ(
      matcher.lookup(RelativePathPiece{"a/drop"}).match,
      RootPathMatcher::Match::Skip);
  EXPECT_FALSE(matcher.matchesPath(RelativePathPiece{"a/drop/reinclude/file"}));
}

TEST(RootPathMatcherTest, deepRootDoesNotOverflowStack) {
  std::string path{"a"};
  for (size_t i = 1; i < 100'000; ++i) {
    path += "/a";
  }
  const RelativePath root{path};
  const RootPathMatcher matcher{{root}, {}, CaseSensitivity::Sensitive};
  EXPECT_EQ(
      matcher.lookup(RelativePathPiece{"a"}).match,
      RootPathMatcher::Match::Ancestor);
  EXPECT_TRUE(matcher.matchesPath(root));
}

TEST(RootPathMatcherTest, shadowedIncludePrunesAncestor) {
  RootPathMatcher matcher{
      {RelativePath{"a/drop/reinclude"}, RelativePath{"a/drop"}},
      {RelativePath{"a/drop"}},
      CaseSensitivity::Sensitive};
  auto root = matcher.lookup(RelativePathPiece{});
  EXPECT_EQ(root.match, RootPathMatcher::Match::Skip);
  EXPECT_EQ(root.node, nullptr);
  EXPECT_EQ(
      matcher.lookup(RelativePathPiece{"a"}).match,
      RootPathMatcher::Match::Skip);
  EXPECT_FALSE(matcher.matchesPath(RelativePathPiece{"a/drop"}));
  EXPECT_FALSE(matcher.matchesPath(RelativePathPiece{"a/drop/reinclude/file"}));
}

TEST(RootPathMatcherTest, emptyIncludesAndCheckoutCasePolicy) {
  for (auto policy :
       {CaseSensitivity::Sensitive, CaseSensitivity::Insensitive}) {
    RootPathMatcher matcher{{}, {RelativePath{"Src/Gen"}}, policy};
    EXPECT_TRUE(matcher.matchesPath(RelativePathPiece{}));
    EXPECT_TRUE(matcher.matchesPath(RelativePathPiece{"other"}));
    EXPECT_FALSE(matcher.matchesPath(RelativePathPiece{"Src/Gen/file"}));
    EXPECT_EQ(
        matcher.matchesPath(RelativePathPiece{"src/gen/file"}),
        policy == CaseSensitivity::Sensitive);
  }
  RootPathMatcher excludeAll{{}, {RelativePath{}}, CaseSensitivity::Sensitive};
  EXPECT_FALSE(excludeAll.matchesPath(RelativePathPiece{"other"}));
}

TEST(RootPathMatcherTest, suffixExclusionsAreCaseSensitive) {
  EXPECT_TRUE(matchesPathSuffixes("a.TXT", {}, {".txt"}));
  EXPECT_FALSE(matchesPathSuffixes("a.txt", {".txt"}, {".txt"}));
  EXPECT_FALSE(matchesPathSuffixes("a.png", {".txt"}, {}));
}
