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
    Match match{Match::Included};
    // Null when no further root rule can affect the current match.
    const Node* node{nullptr};

    bool canEnumerateChildren(size_t limit, CaseSensitivity caseSensitive)
        const {
      return match == Match::Ancestor && node &&
          node->children.getCaseSensitivity() == caseSensitive &&
          node->children.size() <= limit;
    }

    // Only an Ancestor's children enumerate all possible matches. An
    // Included state also covers names that are absent from the trie.
    template <typename Fn>
    void forEachChild(Fn&& fn) const {
      if (!node) {
        return;
      }
      for (const auto& [name, child] : node->children) {
        if (child->match != Match::Skip) {
          fn(name.piece(), child->state());
        }
      }
    }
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
  static State child(State parent, PathComponentPiece name);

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
