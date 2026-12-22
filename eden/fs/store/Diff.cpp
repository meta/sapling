/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/store/Diff.h"

#include <folly/CppAttributes.h>
#include <folly/Portability.h>
#include <folly/ScopeGuard.h>
#include <folly/coro/Collect.h>
#include <folly/coro/CurrentExecutor.h>
#include <folly/coro/Invoke.h>
#include <folly/coro/Task.h>
#include <folly/logging/xlog.h>
#include <algorithm>
#include <atomic>
#include <memory>
#include <vector>

#include "eden/common/utils/ImmediateFuture.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/model/Blob.h"
#include "eden/fs/model/Tree.h"
#include "eden/fs/model/TreeEntry.h"
#include "eden/fs/store/BackingStore.h"
#include "eden/fs/store/DiffContext.h"
#include "eden/fs/store/ObjectStore.h"
#include "eden/fs/store/ScmStatusDiffCallback.h"
#include "eden/fs/utils/RootPathMatcher.h"

using folly::Try;
using folly::Unit;
using std::make_unique;
using std::vector;

namespace facebook::eden {

/*
 * In practice, while the functions in this file are comparing two source
 * control Tree objects, they are used for comparing the current
 * (non-materialized) working directory state (as wdTree) to its corresponding
 * source control state (as scmTree).
 */
namespace {

struct TreeAndId {
  TreePtr tree;
  ObjectId id;

  static TreeAndId null() {
    return TreeAndId{nullptr, ObjectId{}};
  }
};

struct ChildTasks {
  explicit ChildTasks(const bool& rescheduleTreePairs)
      : rescheduleTreePairs{rescheduleTreePairs} {}

  void add(RelativePath&& path, folly::coro::movable_task<Unit>&& task) {
    paths.emplace_back(std::move(path));
    tasks.emplace_back(std::move(task));
  }

  vector<RelativePath> paths;
  vector<folly::coro::movable_task<Unit>> tasks;
  const bool& rescheduleTreePairs;
  size_t treePairs{0};
};

struct ChildFutures {
  void add(RelativePath&& path, ImmediateFuture<Unit>&& future) {
    paths.emplace_back(std::move(path));
    futures.emplace_back(std::move(future));
  }

  vector<RelativePath> paths;
  vector<ImmediateFuture<Unit>> futures;
};

/**
 * Process a TreeEntry that is present only on one side of the diff.
 * We don't know yet if this TreeEntry refers to a Tree or a Blob.
 *
 * If we could not compute a result immediately we will add an entry to
 * childFutures.
 */
void processRemovedSide(
    DiffContext* context,
    ChildFutures& childFutures,
    RelativePathPiece currentPath,
    const Tree::value_type& scmEntry) {
  if (scmEntry.second.isRestricted()) {
    XLOGF(
        DBG7,
        "skipping restricted entry in diff: {}",
        currentPath + scmEntry.first);
    return;
  }
  auto entryPath = currentPath + scmEntry.first;
  context->callback->removedPath(entryPath, scmEntry.second.getDtype());
  if (!scmEntry.second.isTree()) {
    return;
  }
  auto childFuture =
      diffRemovedTree(context, entryPath, scmEntry.second.getObjectId());
  childFutures.add(std::move(entryPath), std::move(childFuture));
}

/**
 * Process a TreeEntry that is present only on one side of the diff.
 * We don't know yet if this TreeEntry refers to a Tree or a Blob.
 *
 * If we could not compute a result immediately we will add an entry to
 * childFutures.
 */
void processAddedSide(
    DiffContext* context,
    ChildFutures& childFutures,
    RelativePathPiece currentPath,
    const Tree::value_type& wdEntry) {
  if (wdEntry.second.isRestricted()) {
    XLOGF(
        DBG7,
        "skipping restricted entry in diff: {}",
        currentPath + wdEntry.first);
    return;
  }
  auto entryPath = currentPath + wdEntry.first;
  context->callback->addedPath(entryPath, wdEntry.second.getDtype());

  if (wdEntry.second.isTree()) {
    auto childFuture =
        diffAddedTree(context, entryPath, wdEntry.second.getObjectId());
    childFutures.add(std::move(entryPath), std::move(childFuture));
  }
}

/**
 * Process TreeEntry objects that exist on both sides of the diff.
 */
void processBothPresent(
    DiffContext* context,
    ChildFutures& childFutures,
    RelativePathPiece currentPath,
    const Tree::value_type& scmEntry,
    const Tree::value_type& wdEntry) {
  // Skip the subtree if either side is restricted. Once one side is an ACL
  // placeholder, diffing it against the other side would invent bogus
  // adds/removes from missing contents.
  if (scmEntry.second.isRestricted() || wdEntry.second.isRestricted()) {
    XLOGF(
        DBG7,
        "skipping restricted entry in diff: {}",
        currentPath + scmEntry.first);
    return;
  }
  auto entryPath = currentPath + scmEntry.first;
  bool isTreeSCM = scmEntry.second.isTree();
  bool isTreeWD = wdEntry.second.isTree();
  if (isTreeSCM) {
    if (isTreeWD) {
      // tree-to-tree diff
      XDCHECK_EQ(scmEntry.second.getType(), wdEntry.second.getType());
      if (context->store->areObjectsKnownIdentical(
              scmEntry.second.getObjectId(), wdEntry.second.getObjectId())) {
        return;
      }
      context->callback->modifiedPath(entryPath, wdEntry.second.getDtype());
      auto childFuture = diffTrees(
          context,
          entryPath,
          scmEntry.second.getObjectId(),
          wdEntry.second.getObjectId());
      childFutures.add(std::move(entryPath), std::move(childFuture));
    } else {
      // tree-to-file
      // Add a ADDED entry for this path and a removal of the directory
      context->callback->addedPath(entryPath, wdEntry.second.getDtype());

      // Report everything in scmTree as REMOVED
      context->callback->removedPath(entryPath, scmEntry.second.getDtype());
      auto childFuture =
          diffRemovedTree(context, entryPath, scmEntry.second.getObjectId());
      childFutures.add(std::move(entryPath), std::move(childFuture));
    }
  } else {
    if (isTreeWD) {
      // file-to-tree
      // Add a REMOVED entry for this path
      context->callback->removedPath(entryPath, scmEntry.second.getDtype());

      // Report everything in wdEntry as ADDED
      context->callback->addedPath(entryPath, wdEntry.second.getDtype());
      auto childFuture =
          diffAddedTree(context, entryPath, wdEntry.second.getObjectId());
      childFutures.add(std::move(entryPath), std::move(childFuture));
    } else {
      // file-to-file diff
      // Even if blobs have different ids, they could have the same contents.
      // For example, if between the two revisions being compared, if a file was
      // changed and then later reverted. In that case, the contents would be
      // the same but the blobs would have different ids
      // If the types are different, then this entry is definitely modified
      //
      // On Windows: Filter executable type for comparison.
      if (!compareTreeEntryType(
              scmEntry.second.getType(), wdEntry.second.getType())) {
        context->callback->modifiedPath(entryPath, wdEntry.second.getDtype());
      } else {
        auto compareEntryContents =
            context->store
                ->areBlobsEqual(
                    scmEntry.second.getObjectId(),
                    wdEntry.second.getObjectId(),
                    context->getFetchContext())
                .thenValue([entryPath = entryPath.copy(),
                            context,
                            dtype = scmEntry.second.getDtype()](bool equal) {
                  if (!equal) {
                    context->callback->modifiedPath(entryPath, dtype);
                  }
                });
        childFutures.add(std::move(entryPath), std::move(compareEntryContents));
      }
    }
  }
}

[[nodiscard]] ImmediateFuture<Unit> waitOnResults(
    DiffContext* context,
    ChildFutures&& childFutures) {
  XDCHECK_EQ(childFutures.paths.size(), childFutures.futures.size());
  return collectAll(std::move(childFutures.futures))
      .thenValue([context, paths = std::move(childFutures.paths)](
                     vector<Try<Unit>>&& results) {
        XDCHECK_EQ(paths.size(), results.size());
        for (size_t idx = 0; idx < results.size(); ++idx) {
          const auto& result = results[idx];
          if (!result.hasException()) {
            continue;
          }
          XLOGF(ERR, "error computing SCM diff for {}", paths.at(idx));
          context->callback->diffError(paths.at(idx), result.exception());
        }
      });
}

/**
 * Diff two trees.
 *
 * The path argument specifies the path to these trees, and will be prefixed
 * to all differences recorded in the results.
 *
 * The differences will be recorded using a callback provided by the caller.
 */
[[nodiscard]] ImmediateFuture<Unit> computeTreeDiff(
    DiffContext* context,
    RelativePathPiece currentPath,
    TreePtr scmTree,
    TreePtr wdTree) {
  // A list of Futures to wait on for our children's results.
  ChildFutures childFutures;

  // Walk through the entries in both trees.
  // This relies on the fact that the entry list in each tree is always sorted.
  Tree::container emptyEntries{kPathMapDefaultCaseSensitive};
  auto scmIter = scmTree ? scmTree->cbegin() : emptyEntries.cbegin();
  auto scmEnd = scmTree ? scmTree->cend() : emptyEntries.cend();
  auto wdIter = wdTree ? wdTree->cbegin() : emptyEntries.cend();
  auto wdEnd = wdTree ? wdTree->cend() : emptyEntries.cend();
  while (true) {
    if (scmIter == scmEnd) {
      if (wdIter == wdEnd) {
        // All Done
        break;
      }
      // This entry is present in wdTree but not scmTree
      processAddedSide(context, childFutures, currentPath, *wdIter);
      ++wdIter;
    } else if (wdIter == wdEnd) {
      // This entry is present in scmTree but not wdTree
      processRemovedSide(context, childFutures, currentPath, *scmIter);
      ++scmIter;
    } else {
      auto compare = comparePathPiece(
          scmIter->first, wdIter->first, context->getCaseSensitive());
      if (compare == CompareResult::BEFORE) {
        processRemovedSide(context, childFutures, currentPath, *scmIter);
        ++scmIter;
      } else if (compare == CompareResult::AFTER) {
        processAddedSide(context, childFutures, currentPath, *wdIter);
        ++wdIter;
      } else {
        processBothPresent(
            context, childFutures, currentPath, *scmIter, *wdIter);
        ++scmIter;
        ++wdIter;
      }
    }
  }

  return waitOnResults(context, std::move(childFutures));
}

[[nodiscard]] ImmediateFuture<Unit> diffTrees(
    DiffContext* context,
    RelativePathPiece currentPath,
    TreePtr scmTree,
    TreePtr wdTree) {
  if (context->isCancelled()) {
    XLOGF(
        DBG7,
        "diff() on directory {} cancelled due to client request no longer being active",
        currentPath);
    return folly::unit;
  }

  return computeTreeDiff(
      context, currentPath, std::move(scmTree), std::move(wdTree));
}

[[nodiscard]] ImmediateFuture<Unit> diffTrees(
    DiffContext* context,
    RelativePathPiece currentPath,
    ImmediateFuture<TreeAndId> scmFuture,
    ImmediateFuture<TreeAndId> wdFuture) {
  auto treesFuture = collectAllSafe(std::move(scmFuture), std::move(wdFuture));

  // Optimization for the case when the trees are immediately ready. We can
  // avoid copying the input path in this case.
  auto copiedCurrentPath =
      !treesFuture.isReady() ? std::optional{currentPath.copy()} : std::nullopt;
  return std::move(treesFuture)
      .thenValue(
          [context,
           copiedCurrentPath = std::move(copiedCurrentPath),
           currentPath](std::tuple<TreeAndId, TreeAndId> tup)
              -> ImmediateFuture<folly::Unit> {
            auto [scmTree, wdTree] = std::move(tup);

            // Shortcut in the case where we're trying to diff the same tree.
            // This happens in the case in which the CLI (during eden doctor)
            // calls getScmStatusBetweenRevisions() with the same id in
            // order to check if a commit id is valid.
            if (scmTree.tree && wdTree.tree &&
                context->store->areObjectsKnownIdentical(
                    scmTree.id, wdTree.id)) {
              return folly::unit;
            }

            auto pathPiece = copiedCurrentPath.has_value()
                ? copiedCurrentPath->piece()
                : currentPath;
            return diffTrees(
                context,
                pathPiece,
                std::move(scmTree.tree),
                std::move(wdTree.tree));
          });
}

ImmediateFuture<TreeAndId> getTreeAndId(DiffContext* context, ObjectId id) {
  return context->store->getTree(id, context->getFetchContext())
      .thenValue([id](TreePtr tree) mutable {
        return TreeAndId{std::move(tree), std::move(id)};
      });
}

// ---------------------------------------------------------------------------
// Coroutine tree-diff state machine backing co_diffTrees /
// co_diffAddedTree / co_diffRemovedTree.
// ---------------------------------------------------------------------------

folly::coro::now_task<Unit> co_diffTreesInternal(
    DiffContext* context,
    RelativePathPiece currentPath,
    TreePtr scmTree,
    TreePtr wdTree,
    RootPathMatcher::State state);

constexpr size_t kMinTreePairsToReschedule = 2;
// V1 and V2 share the count, but each admits work against its own pool width.
std::atomic<size_t> scheduledSubtreeDiffs{0};

bool tryScheduleSubtreeDiff(size_t workerCount) {
  const auto maxScheduledSubtrees = std::min(workerCount, size_t{32});
  auto count = scheduledSubtreeDiffs.load(std::memory_order_relaxed);
  while (count < maxScheduledSubtrees) {
    if (scheduledSubtreeDiffs.compare_exchange_weak(
            count, count + 1, std::memory_order_relaxed)) {
      return true;
    }
  }
  return false;
}

folly::coro::movable_task<Unit> wrap_co_diffTreesByObjectId(
    DiffContext* context,
    RelativePath path,
    ObjectId scmId,
    ObjectId wdId,
    RootPathMatcher::State state,
    const bool& reschedule) {
  // Bound outstanding work across requests. If no permit is available, keep
  // walking inline; a parent never waits for a permit held by its descendants.
  const bool scheduled =
      reschedule && tryScheduleSubtreeDiff(context->revisionDiffWorkerCount);
  auto permit = folly::makeGuard([scheduled] {
    if (scheduled) {
      scheduledSubtreeDiffs.fetch_sub(1, std::memory_order_relaxed);
    }
  });
  if (scheduled) {
    co_await folly::coro::co_reschedule_on_current_executor;
  }
  if (context->isCancelled()) {
    co_return folly::unit;
  }
  co_return co_await co_diffTrees(context, path.piece(), scmId, wdId, state);
}

folly::coro::movable_task<Unit> wrap_co_diffAddedTree(
    DiffContext* context,
    RelativePath path,
    ObjectId wdId,
    RootPathMatcher::State state) {
  co_return co_await co_diffAddedTree(context, path.piece(), wdId, state);
}

folly::coro::movable_task<Unit> wrap_co_diffRemovedTree(
    DiffContext* context,
    RelativePath path,
    ObjectId scmId,
    RootPathMatcher::State state) {
  co_return co_await co_diffRemovedTree(context, path.piece(), scmId, state);
}

void processEntry(
    DiffContext* context,
    ChildTasks& childTasks,
    RelativePathPiece currentPath,
    RootPathMatcher::State state,
    const Tree::value_type* FOLLY_NULLABLE scmEntry,
    const Tree::value_type* FOLLY_NULLABLE wdEntry) {
  if (state.match == RootPathMatcher::Match::Skip || (!scmEntry && !wdEntry)) {
    return;
  }
  const auto& name = scmEntry ? scmEntry->first : wdEntry->first;
  const auto* scm = scmEntry ? &scmEntry->second : nullptr;
  const auto* wd = wdEntry ? &wdEntry->second : nullptr;
  // A restricted side must not look like a missing file or subtree.
  if ((scm && scm->isRestricted()) || (wd && wd->isRestricted())) {
    XLOGF(DBG7, "skipping restricted entry in diff: {}", currentPath + name);
    return;
  }
  const bool scmTree = scm && scm->isTree();
  const bool wdTree = wd && wd->isTree();
  if (scmTree && wdTree &&
      context->store->areObjectsKnownIdentical(
          scm->getObjectId(), wd->getObjectId())) {
    return;
  }
  // Keep backing-store comparisons inside the file task so failures are
  // attributed to the file, not the directory.
  if (scm && wd && !scmTree && !wdTree &&
      scm->getObjectId() == wd->getObjectId() &&
      compareTreeEntryType(scm->getType(), wd->getType())) {
    return;
  }
  auto path = currentPath + name;
  // Suffixes select files, not subtrees. A file can become a directory or
  // vice versa, so keep walking the tree side even when the file is filtered.
  const bool included = state.match == RootPathMatcher::Match::Included;
  const bool reportFile = included &&
      ((context->includedSuffixes.empty() &&
        context->excludedSuffixes.empty()) ||
       matchesPathSuffixes(
           path.view(), context->includedSuffixes, context->excludedSuffixes));
  if (scmTree && wdTree) {
    if (included) {
      context->callback->modifiedPath(path, wd->getDtype());
    }
    ++childTasks.treePairs;
    auto task = wrap_co_diffTreesByObjectId(
        context,
        path.copy(),
        scm->getObjectId(),
        wd->getObjectId(),
        state,
        childTasks.rescheduleTreePairs);
    childTasks.add(std::move(path), std::move(task));
  } else if (scmTree) {
    if (wd && reportFile) {
      context->callback->addedPath(path, wd->getDtype());
    }
    if (included) {
      context->callback->removedPath(path, scm->getDtype());
    }
    auto task = wrap_co_diffRemovedTree(
        context, path.copy(), scm->getObjectId(), state);
    childTasks.add(std::move(path), std::move(task));
  } else if (wdTree) {
    if (scm && reportFile) {
      context->callback->removedPath(path, scm->getDtype());
    }
    if (included) {
      context->callback->addedPath(path, wd->getDtype());
    }
    auto task =
        wrap_co_diffAddedTree(context, path.copy(), wd->getObjectId(), state);
    childTasks.add(std::move(path), std::move(task));
  } else if (reportFile) {
    if (!scm) {
      context->callback->addedPath(path, wd->getDtype());
    } else if (!wd) {
      context->callback->removedPath(path, scm->getDtype());
    } else if (!compareTreeEntryType(scm->getType(), wd->getType())) {
      context->callback->modifiedPath(path, wd->getDtype());
    } else {
      auto task = folly::coro::co_invoke(
          [context,
           p = path.copy(),
           scmId = scm->getObjectId(),
           wdId = wd->getObjectId(),
           dtype = scm->getDtype()]() -> folly::coro::movable_task<Unit> {
            if (!co_await context->store->co_areBlobsEqual(
                    scmId, wdId, context->getFetchContext())) {
              context->callback->modifiedPath(p, dtype);
            }
            co_return folly::unit;
          });
      childTasks.add(std::move(path), std::move(task));
    }
  }
}

folly::coro::now_task<Unit> co_waitOnResults(
    DiffContext* context,
    ChildTasks childTasks) {
  XDCHECK_EQ(childTasks.paths.size(), childTasks.tasks.size());
  auto results =
      co_await folly::coro::collectAllTryRange(std::move(childTasks.tasks));
  XDCHECK_EQ(childTasks.paths.size(), results.size());
  for (size_t idx = 0; idx < results.size(); ++idx) {
    if (!results[idx].hasException()) {
      continue;
    }
    XLOGF(ERR, "error computing SCM diff for {}", childTasks.paths.at(idx));
    context->callback->diffError(
        childTasks.paths.at(idx), results[idx].exception());
  }
  co_return folly::unit;
}

folly::coro::now_task<Unit> co_diffTreesInternal(
    DiffContext* context,
    RelativePathPiece currentPath,
    TreePtr scmTree,
    TreePtr wdTree,
    RootPathMatcher::State dirState) {
  if (context->isCancelled()) {
    XLOGF(
        DBG7,
        "diff() on directory {} cancelled due to client request no longer being active",
        currentPath);
    co_return folly::unit;
  }
  if (dirState.match == RootPathMatcher::Match::Skip) {
    co_return folly::unit;
  }
  // Child tasks borrow this decision until the join completes. We only know
  // the fanout after matching and pruning this directory's entries.
  bool rescheduleTreePairs = false;
  ChildTasks childTasks{rescheduleTreePairs};

  Tree::container emptyEntries{context->getCaseSensitive()};
  const auto& scm = scmTree ? scmTree->entries() : emptyEntries;
  const auto& wd = wdTree ? wdTree->entries() : emptyEntries;
  // For sparse literal selections, probe just the candidate names. A broad
  // selection is cheaper to merge in order than to look up one name at a time.
  constexpr size_t kEntriesPerProbe = 16;
  if (dirState.canEnumerateChildren(
          std::max(scm.size(), wd.size()) / kEntriesPerProbe,
          context->getCaseSensitive()) &&
      scm.getCaseSensitivity() == context->getCaseSensitive() &&
      wd.getCaseSensitivity() == context->getCaseSensitive()) {
    dirState.forEachChild(
        [&](PathComponentPiece name, RootPathMatcher::State child) {
          auto left = scm.find(name);
          auto right = wd.find(name);
          processEntry(
              context,
              childTasks,
              currentPath,
              child,
              left == scm.end() ? nullptr : &*left,
              right == wd.end() ? nullptr : &*right);
        });
  } else {
    auto left = scm.begin();
    auto right = wd.begin();
    const auto leftEnd = scm.end();
    const auto rightEnd = wd.end();
    while (left != leftEnd || right != rightEnd) {
      CompareResult order;
      if (left == leftEnd) {
        order = CompareResult::AFTER;
      } else if (right == rightEnd) {
        order = CompareResult::BEFORE;
      } else {
        order = comparePathPiece(
            left->first, right->first, context->getCaseSensitive());
      }
      const auto& name =
          order == CompareResult::AFTER ? right->first : left->first;
      const auto child = dirState.node
          ? RootPathMatcher::child(dirState, name.piece())
          : dirState;
      processEntry(
          context,
          childTasks,
          currentPath,
          child,
          order == CompareResult::AFTER ? nullptr : &*left,
          order == CompareResult::BEFORE ? nullptr : &*right);
      if (order != CompareResult::AFTER) {
        ++left;
      }
      if (order != CompareResult::BEFORE) {
        ++right;
      }
    }
  }

  if (!childTasks.tasks.empty()) {
    rescheduleTreePairs = childTasks.treePairs >= kMinTreePairsToReschedule;
    co_await co_waitOnResults(context, std::move(childTasks));
  }
  co_return folly::unit;
}

} // namespace

ImmediateFuture<Unit>
diffRoots(DiffContext* context, const RootId& root1, const RootId& root2) {
  auto future1 = context->store->getRootTree(root1, context->getFetchContext());
  auto future2 = context->store->getRootTree(root2, context->getFetchContext());
  return diffTrees(
      context,
      RelativePathPiece{},
      std::move(future1).thenValue([](ObjectStore::GetRootTreeResult tree) {
        return TreeAndId{tree.tree, tree.treeId};
      }),
      std::move(future2).thenValue([](ObjectStore::GetRootTreeResult tree) {
        return TreeAndId{tree.tree, tree.treeId};
      }));
}

ImmediateFuture<Unit> diffTrees(
    DiffContext* context,
    RelativePathPiece currentPath,
    ObjectId scmId,
    ObjectId wdId) {
  return diffTrees(
      context,
      currentPath,
      getTreeAndId(context, scmId),
      getTreeAndId(context, wdId));
}

ImmediateFuture<Unit> diffAddedTree(
    DiffContext* context,
    RelativePathPiece currentPath,
    ObjectId wdId) {
  return diffTrees(
      context, currentPath, TreeAndId::null(), getTreeAndId(context, wdId));
}

ImmediateFuture<Unit> diffRemovedTree(
    DiffContext* context,
    RelativePathPiece currentPath,
    ObjectId scmId) {
  return diffTrees(
      context, currentPath, getTreeAndId(context, scmId), TreeAndId::null());
}

folly::coro::now_task<Unit> co_diffRoots(
    DiffContext* context,
    const RootId& root1,
    const RootId& root2,
    RootPathMatcher::State state) {
  auto [scmRoot, wdRoot] = co_await folly::coro::collectAll(
      context->store->co_getRootTree(root1, context->getFetchContext()),
      context->store->co_getRootTree(root2, context->getFetchContext()));
  if (scmRoot.tree && wdRoot.tree &&
      context->store->areObjectsKnownIdentical(scmRoot.treeId, wdRoot.treeId)) {
    co_return folly::unit;
  }
  co_return co_await co_diffTreesInternal(
      context,
      RelativePathPiece{},
      std::move(scmRoot.tree),
      std::move(wdRoot.tree),
      state);
}

folly::coro::now_task<Unit> co_diffTrees(
    DiffContext* context,
    RelativePathPiece currentPath,
    ObjectId scmId,
    ObjectId wdId,
    RootPathMatcher::State state) {
  auto [scmTree, wdTree] = co_await folly::coro::collectAll(
      context->store->co_getTree(scmId, context->getFetchContext()),
      context->store->co_getTree(wdId, context->getFetchContext()));

  if (scmTree && wdTree &&
      context->store->areObjectsKnownIdentical(scmId, wdId)) {
    co_return folly::unit;
  }

  co_return co_await co_diffTreesInternal(
      context, currentPath, std::move(scmTree), std::move(wdTree), state);
}

folly::coro::now_task<Unit> co_diffAddedTree(
    DiffContext* context,
    RelativePathPiece currentPath,
    ObjectId wdId,
    RootPathMatcher::State state) {
  auto wdTree =
      co_await context->store->co_getTree(wdId, context->getFetchContext());
  co_return co_await co_diffTreesInternal(
      context, currentPath, nullptr, std::move(wdTree), state);
}

folly::coro::now_task<Unit> co_diffRemovedTree(
    DiffContext* context,
    RelativePathPiece currentPath,
    ObjectId scmId,
    RootPathMatcher::State state) {
  auto scmTree =
      co_await context->store->co_getTree(scmId, context->getFetchContext());
  co_return co_await co_diffTreesInternal(
      context, currentPath, std::move(scmTree), nullptr, state);
}

} // namespace facebook::eden
