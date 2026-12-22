/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <deque>
#include <string>
#include <string_view>
#include <vector>

#include "eden/common/utils/CaseSensitivity.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/common/utils/PathMap.h"

namespace facebook::eden {

/**
 * Selects literal roots and their descendants, minus excluded subtrees.
 * An empty include list selects the whole tree. Exclusions always win.
 */
class RootPathMatcher {
 private:
  struct Node;

 public:
  enum class Match {
    Skip,
    Ancestor, // Traverse if this is a directory, but do not report the path.
    Included,
  };

  struct State {
    Match match;
    // Null when no further root rule can affect the current match.
    const Node* node;
  };

  RootPathMatcher(
      const std::vector<RelativePath>& includedRoots,
      const std::vector<RelativePath>& excludedRoots,
      CaseSensitivity caseSensitive);

  RootPathMatcher(const RootPathMatcher&) = delete;
  RootPathMatcher& operator=(const RootPathMatcher&) = delete;
  RootPathMatcher(RootPathMatcher&&) = default;
  RootPathMatcher& operator=(RootPathMatcher&&) = default;
  ~RootPathMatcher() = default;

  bool matchesPath(RelativePathPiece path) const;
  State lookup(RelativePathPiece path) const;
  State child(State parent, PathComponentPiece name) const;

 private:
  struct Node {
    explicit Node(CaseSensitivity caseSensitive) : children{caseSensitive} {}

    // Ancestor is also the unset state until resolve() runs.
    Match match{Match::Ancestor};
    PathMap<Node*> children;

    State state() const;
  };

  void insert(RelativePathPiece path, Match match);
  void resolve();

  CaseSensitivity caseSensitive_;
  // Own nodes in insertion order, not through child links. Appending to a
  // deque preserves node addresses and teardown never recurses.
  std::deque<Node> nodes_;
};

bool matchesPathSuffixes(
    std::string_view path,
    const std::vector<std::string>& includedSuffixes,
    const std::vector<std::string>& excludedSuffixes);

} // namespace facebook::eden
