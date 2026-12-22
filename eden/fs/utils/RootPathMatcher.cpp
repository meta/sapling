/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/utils/RootPathMatcher.h"

#include <algorithm>
#include <ranges>

namespace facebook::eden {

RootPathMatcher::RootPathMatcher(
    const std::vector<RelativePath>& includedRoots,
    const std::vector<RelativePath>& excludedRoots,
    CaseSensitivity caseSensitive)
    : caseSensitive_{caseSensitive} {
  nodes_.emplace_back(caseSensitive);
  if (includedRoots.empty()) {
    nodes_.front().match = Match::Included;
  }
  for (const auto& path : excludedRoots) {
    insert(path, Match::Skip);
  }
  for (const auto& path : includedRoots) {
    insert(path, Match::Included);
  }
  resolve();
}

void RootPathMatcher::insert(RelativePathPiece path, Match match) {
  auto* node = &nodes_.front();
  for (auto component : path.components()) {
    if (node->match == Match::Skip) {
      return;
    }
    auto& child = node->children[component];
    if (!child) {
      child = &nodes_.emplace_back(caseSensitive_);
    }
    node = child;
  }
  if (node->match != Match::Skip) {
    node->match = match;
  }
}

void RootPathMatcher::resolve() {
  // Parents precede their children, so inclusion propagates in one pass.
  for (const auto& node : nodes_) {
    if (node.match != Match::Included) {
      continue;
    }
    for (const auto& [_, child] : node.children) {
      if (child->match != Match::Skip) {
        child->match = Match::Included;
      }
    }
  }

  // Prune ancestors that lead only to exclusions, from the leaves up.
  for (auto& node : std::views::reverse(nodes_)) {
    if (node.match == Match::Ancestor &&
        std::ranges::all_of(node.children, [](const auto& child) {
          return child.second->match == Match::Skip;
        })) {
      node.match = Match::Skip;
    }
  }
}

RootPathMatcher::State RootPathMatcher::Node::state() const {
  return {match, match == Match::Skip || children.empty() ? nullptr : this};
}

bool RootPathMatcher::matchesPath(RelativePathPiece path) const {
  return lookup(path).match == Match::Included;
}

RootPathMatcher::State RootPathMatcher::lookup(RelativePathPiece path) const {
  auto state = nodes_.front().state();
  for (auto component : path.components()) {
    if (!state.node) {
      break;
    }
    state = child(state, component);
  }
  return state;
}

RootPathMatcher::State RootPathMatcher::child(
    State parent,
    PathComponentPiece name) const {
  if (!parent.node) {
    return parent;
  }
  const auto it = parent.node->children.find(name);
  if (it == parent.node->children.end()) {
    return {
        parent.match == Match::Included ? Match::Included : Match::Skip,
        nullptr};
  }
  return it->second->state();
}

bool matchesPathSuffixes(
    std::string_view path,
    const std::vector<std::string>& includedSuffixes,
    const std::vector<std::string>& excludedSuffixes) {
  const auto matches = [path](std::string_view suffix) {
    return path.ends_with(suffix);
  };
  return (includedSuffixes.empty() ||
          std::any_of(
              includedSuffixes.begin(), includedSuffixes.end(), matches)) &&
      std::none_of(excludedSuffixes.begin(), excludedSuffixes.end(), matches);
}

} // namespace facebook::eden
