/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <folly/coro/Collect.h>
#include <folly/coro/Invoke.h>
#include <folly/coro/Task.h>
#include <folly/coro/safe/NowTask.h>
#include <folly/futures/Future.h>
#include <memory>
#include <utility>

#include "eden/common/utils/CaseSensitivity.h"
#include "eden/common/utils/DirType.h"
#include "eden/common/utils/EnumValue.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/model/Tree.h"
#include "eden/fs/store/ObjectStore.h"
#include "eden/fs/utils/GlobMatcher.h"

#include "eden/fs/telemetry/TaskTrace.h"
#include "eden/fs/utils/GlobResult.h"

namespace facebook::eden {

/**
 * Represents the compiled state of a tree-walking glob operation.
 *
 * We split the glob into path components and build a tree of name
 * matching operations.
 *
 * For non-recursive globs this allows an efficient walk and compare
 * as we work through the tree.  Path components that have no glob
 * special characters can be looked up directly from the directory
 * contents as an id lookup, rather than by repeatedly matching the
 * pattern against each entry.
 */
class GlobNodeImpl {
 public:
  // Two-parameter constructor is intended to create the root of a set of
  // globs that will be parsed into the overall glob tree.
  explicit GlobNodeImpl(
      bool includeDotfiles,
      CaseSensitivity caseSensitive,
      int32_t recursiveAsyncDepth = 3,
      GlobMatchOptions matchOptions = {})
      : caseSensitive_(caseSensitive),
        includeDotfiles_(includeDotfiles),
        recursiveAsyncDepth_(recursiveAsyncDepth),
        matchOptions_{
            std::make_shared<const GlobMatchOptions>(std::move(matchOptions))} {
  }

  virtual ~GlobNodeImpl() = default;

  using PrefetchList = folly::Synchronized<std::vector<ObjectId>>;

  GlobNodeImpl(
      folly::StringPiece pattern,
      bool includeDotfiles,
      bool hasSpecials,
      CaseSensitivity caseSensitive,
      uint32_t recursiveAsyncDepth,
      std::shared_ptr<const GlobMatchOptions> matchOptions);

  // Compile and add a new glob pattern to the tree.
  // Compilation splits the pattern into nodes, with one node for each
  // directory separator separated path component.
  virtual void parse(folly::StringPiece pattern) final;

  /**
   * Print a human-readable description of this GlobNodeImpl to stderr.
   *
   * For debugging purposes only.
   */
  void debugDump() const;

  using TreeRootPtr = std::shared_ptr<const Tree>;

 protected:
  /** TreeRoot wraps a Tree for globbing.
   * The entries do not need to be locked, but to satisfy the interface
   * we return the entries when lockContents() is called.
   */
  struct TreeRoot {
    std::shared_ptr<const Tree> tree;

    explicit TreeRoot(std::shared_ptr<const Tree> entries)
        : tree(std::move(entries)) {}

    /** We don't need to lock the contents, so we just return a reference
     * to the entries */
    const Tree& lockContents() {
      return *tree;
    }

    /** Return an object that can be used in a generic for()
     * constructor to iterate over the contents.  You must supply
     * the object you obtained via lockContents().
     * The returned iterator yields ENTRY elements that can be
     * used with the entryXXX methods below. */
    const Tree& iterate(const Tree& entries) {
      return entries;
    }

    /** We can never load a TreeInodePtr from a raw Tree, so this always
     * fails.  We never call this method because entryShouldLoadChildTree()
     * always returns false. */
    folly::coro::now_task<TreeRootPtr> co_getOrLoadChildTree(
        PathComponentPiece,
        const ObjectFetchContextPtr&) {
      throw std::runtime_error("impossible to get here");
    }

    /** entryShouldLoadChildTree() is always false for a raw Tree, so the
     * deferred-recursion list this fault guards is always empty here. */
    folly::coro::now_task<folly::Unit> co_checkDeferredRecurseFault() {
      co_return folly::unit;
    }

    bool entryShouldLoadChildTree(const TreeEntry*) {
      return false;
    }

    typename Tree::container::const_pointer FOLLY_NULLABLE
    lookupEntry(const Tree& entries, PathComponentPiece name) {
      auto it = entries.find(name);
      if (it != entries.cend()) {
        return &*it;
      }
      return nullptr;
    }

    bool entryIsTree(const TreeEntry* entry) {
      return entry->isTree();
    }

    bool entryIsRestricted(const TreeEntry* entry) {
      return entry->isRestricted();
    }

    // We always need to prefetch file children of a raw Tree
    bool entryShouldPrefetch(const TreeEntry* entry) {
      return !entryIsTree(entry);
    }
  };

  // A null directory disables path construction when results are suppressed.
  static GlobPathBuilder::Dir makeChildResultDir(
      const GlobPathBuilder::Dir& resultDir,
      PathComponentPiece child) {
    return resultDir ? GlobPath::childDir(resultDir, child)
                     : GlobPathBuilder::Dir{};
  }

  // Evaluates any recursive glob entries associated with this node.
  // This is a recursive function which evaluates the current GlobNodeImpl
  // against the recursive set of children. By contrast, evaluate() walks down
  // through the GlobNodeImpls AND the inode children. The difference is
  // because a pattern like "**/foo" must be recursively matched against all
  // the children of the inode.
  template <typename ROOT, typename ROOTPtr>
  folly::coro::now_task<folly::Unit> evaluateRecursiveComponentImpl(
      const ObjectStore* store,
      const ObjectFetchContextPtr& context,
      RelativePathPiece rootPath,
      RelativePathPiece startOfRecursive,
      const GlobPathBuilder::Dir& resultDir,
      ROOT&& root,
      PrefetchList* fileBlobsToPrefetch,
      ResultList* globResult,
      const RootId& originRootId,
      size_t currentDepth = 0) const {
    TaskTraceBlock block{"GlobNodeImpl::evaluateRecursiveComponentImpl"};
    // Checked once per directory, so a cancelled glob stops before it loads
    // the next tree instead of walking the rest of the repository.
    context->throwIfCanceled();
    const GlobPathBuilder pathBuilder;
    std::vector<RelativePath> subDirNames;
    std::vector<folly::coro::movable_task<void>> tasks;
    std::vector<ObjectId> localFileBlobsToPrefetch;
    std::vector<GlobResult> localGlobResults;
    {
      const auto& contents = root.lockContents();
      for (auto& entry : root.iterate(contents)) {
        auto candidateName = startOfRecursive + entry.first;

        for (auto& node : recursiveChildren_) {
          if (node->alwaysMatch_ ||
              node->matcher_.match(
                  candidateName.view(), *node->matchOptions_)) {
            if (globResult) {
              localGlobResults.emplace_back(
                  pathBuilder.makePath(resultDir, entry.first),
                  entry.second.getDtype(),
                  originRootId);
            }
            if (fileBlobsToPrefetch &&
                root.entryShouldPrefetch(&entry.second)) {
              if constexpr (requires { entry.second.getSize(); }) {
                if (auto size = entry.second.getSize()) {
                  context->addPrefetchedBlobSize(*size);
                }
              }
              localFileBlobsToPrefetch.emplace_back(
                  store->stripObjectId(entry.second.getObjectId()));
            }
            // No sense running multiple matches for this same file.
            break;
          }
        }

        // Remember to recurse through child dirs after we've released
        // the lock on the contents.
        // Skip restricted directories entirely - don't recurse into them
        // and don't include their contents in results.
        if (root.entryIsTree(&entry.second) &&
            !root.entryIsRestricted(&entry.second)) {
          if (root.entryShouldLoadChildTree(&entry.second)) {
            subDirNames.emplace_back(std::move(candidateName));
          } else {
            bool shouldReschedule = currentDepth < recursiveAsyncDepth_;
            tasks.emplace_back(
                folly::coro::co_invoke(
                    [store,
                     objectId = entry.second.getObjectId(),
                     context = context.copy(),
                     candidateName = std::move(candidateName),
                     resultDir = resultDir,
                     rootPath = rootPath.copy(),
                     this,
                     fileBlobsToPrefetch,
                     globResult,
                     &originRootId,
                     currentDepth,
                     shouldReschedule]() mutable
                        -> folly::coro::movable_task<void> {
                      if (shouldReschedule) {
                        co_await folly::coro::co_reschedule_on_current_executor;
                      }
                      auto tree = co_await store->co_getTree(objectId, context);
                      auto childResultDir = makeChildResultDir(
                          resultDir, candidateName.basename());
                      co_await evaluateRecursiveComponentImpl<
                          TreeRoot,
                          TreeRootPtr>(
                          store,
                          context,
                          rootPath,
                          candidateName,
                          std::move(childResultDir),
                          TreeRoot(std::move(tree)),
                          fileBlobsToPrefetch,
                          globResult,
                          originRootId,
                          currentDepth + 1);
                    }));
          }
        }
      }
    }

    if (globResult && !localGlobResults.empty()) {
      auto locked = globResult->wlock();
      locked->insert(
          locked->end(),
          std::make_move_iterator(localGlobResults.begin()),
          std::make_move_iterator(localGlobResults.end()));
    }

    if (fileBlobsToPrefetch && !localFileBlobsToPrefetch.empty()) {
      auto locked = fileBlobsToPrefetch->wlock();
      locked->insert(
          locked->end(),
          std::make_move_iterator(localFileBlobsToPrefetch.begin()),
          std::make_move_iterator(localFileBlobsToPrefetch.end()));
    }

    // Recursively load child inodes and evaluate matches
    for (auto& candidateName : subDirNames) {
      tasks.emplace_back(
          folly::coro::co_invoke(
              [candidateName = std::move(candidateName),
               resultDir = resultDir,
               rootPath = rootPath.copy(),
               store,
               context = context.copy(),
               this,
               fileBlobsToPrefetch,
               globResult,
               &originRootId,
               currentDepth,
               &root]() mutable -> folly::coro::movable_task<void> {
                auto dir = co_await root.co_getOrLoadChildTree(
                    candidateName.basename(), context);
                auto childResultDir =
                    makeChildResultDir(resultDir, candidateName.basename());
                co_await evaluateRecursiveComponentImpl<ROOT, ROOTPtr>(
                    store,
                    context,
                    rootPath,
                    candidateName,
                    std::move(childResultDir),
                    ROOT(std::move(dir)),
                    fileBlobsToPrefetch,
                    globResult,
                    originRootId,
                    currentDepth + 1);
              }));
    }

    if (tasks.size() == 1) {
      co_await std::move(tasks[0]);
    } else if (!tasks.empty()) {
      // Note: we use collectAllTryRange() rather than collectAllRange()
      // here because collectAllRange() sends cooperative cancellation
      // to sibling tasks on first failure, which could cause incomplete
      // writes to globResult/fileBlobsToPrefetch. collectAllTryRange()
      // lets all tasks run to completion before propagating errors.
      auto tries = co_await folly::coro::collectAllTryRange(std::move(tasks));
      for (auto& t : tries) {
        t.throwUnlessValue();
      }
    }
    co_return folly::unit;
  }

  template <typename ROOT, typename ROOTPtr>
  folly::coro::now_task<folly::Unit> evaluateImpl(
      const ObjectStore* store,
      const ObjectFetchContextPtr& context,
      RelativePathPiece rootPath,
      GlobPathBuilder::Dir resultDir,
      ROOT&& root,
      PrefetchList* fileBlobsToPrefetch,
      ResultList* globResult,
      const RootId& originRootId) const {
    TaskTraceBlock block{"GlobNodeImpl::evaluateImpl"};
    context->throwIfCanceled();
    const GlobPathBuilder pathBuilder;
    std::vector<std::pair<PathComponent, GlobNodeImpl*>> recurse;
    std::vector<folly::coro::movable_task<void>> tasks;
    std::vector<ObjectId> localFileBlobsToPrefetch;
    std::vector<GlobResult> localGlobResults;

    if (!recursiveChildren_.empty()) {
      tasks.emplace_back(
          folly::coro::co_invoke(
              [store,
               context = context.copy(),
               rootPath = rootPath.copy(),
               resultDir,
               root2 = ROOT(root),
               this,
               fileBlobsToPrefetch,
               globResult,
               &originRootId]() mutable -> folly::coro::movable_task<void> {
                co_await evaluateRecursiveComponentImpl<ROOT, ROOTPtr>(
                    store,
                    context,
                    rootPath,
                    RelativePathPiece{""},
                    std::move(resultDir),
                    std::move(root2),
                    fileBlobsToPrefetch,
                    globResult,
                    originRootId,
                    0);
              }));
    }

    auto recurseIfNecessary = [&](PathComponentPiece name,
                                  GlobNodeImpl* node,
                                  const auto& entry) {
      TaskTraceBlock block2{"GlobNodeImpl::evaluateImpl::recurseIfNecessary"};
      if ((!node->children_.empty() || !node->recursiveChildren_.empty()) &&
          root.entryIsTree(entry) && !root.entryIsRestricted(entry)) {
        if (root.entryShouldLoadChildTree(entry)) {
          recurse.emplace_back(name, node);
        } else {
          tasks.emplace_back(
              folly::coro::co_invoke(
                  [candidateName = rootPath + name,
                   resultDir,
                   store,
                   context = context.copy(),
                   innerNode = node,
                   fileBlobsToPrefetch,
                   globResult,
                   &originRootId,
                   objectId = entry->getObjectId()]() mutable
                      -> folly::coro::movable_task<void> {
                    auto dir = co_await store->co_getTree(objectId, context);
                    auto childResultDir =
                        makeChildResultDir(resultDir, candidateName.basename());
                    co_await innerNode->evaluateImpl<TreeRoot, TreeRootPtr>(
                        store,
                        context,
                        candidateName,
                        std::move(childResultDir),
                        TreeRoot(std::move(dir)),
                        fileBlobsToPrefetch,
                        globResult,
                        originRootId);
                  }));
        }
      }
    };

    {
      const auto& contents = root.lockContents();
      for (auto& node : children_) {
        if (!node->hasSpecials_) {
          // We can try a lookup for the exact name
          PathComponentPiece name{node->pattern_};
          auto entry = root.lookupEntry(contents, name);
          if (entry) {
            // Matched!

            // Update the name to reflect the entry's actual case
            name = entry->first;

            if (node->isLeaf_) {
              if (globResult) {
                localGlobResults.emplace_back(
                    pathBuilder.makePath(resultDir, name),
                    entry->second.getDtype(),
                    originRootId);
              }

              if (fileBlobsToPrefetch &&
                  root.entryShouldPrefetch(&entry->second)) {
                if constexpr (requires { entry->second.getSize(); }) {
                  if (auto size = entry->second.getSize()) {
                    context->addPrefetchedBlobSize(*size);
                  }
                }
                localFileBlobsToPrefetch.emplace_back(
                    store->stripObjectId(entry->second.getObjectId()));
              }
            }

            // Not the leaf of a pattern; if this is a dir, we need to recurse
            recurseIfNecessary(name, node.get(), &entry->second);
          }
        } else {
          // We need to match it out of the entries in this inode
          for (auto& entry : root.iterate(contents)) {
            PathComponentPiece name = entry.first;
            if (node->alwaysMatch_ ||
                node->matcher_.match(name.view(), *node->matchOptions_)) {
              if (node->isLeaf_) {
                if (globResult) {
                  localGlobResults.emplace_back(
                      pathBuilder.makePath(resultDir, name),
                      entry.second.getDtype(),
                      originRootId);
                }
                if (fileBlobsToPrefetch &&
                    root.entryShouldPrefetch(&entry.second)) {
                  if constexpr (requires { entry.second.getSize(); }) {
                    if (auto size = entry.second.getSize()) {
                      context->addPrefetchedBlobSize(*size);
                    }
                  }
                  localFileBlobsToPrefetch.emplace_back(
                      store->stripObjectId(entry.second.getObjectId()));
                }
              }
              // Not the leaf of a pattern; if this is a dir, we need to
              // recurse
              recurseIfNecessary(name, node.get(), &entry.second);
            }
          }
        }
      }
    }

    if (globResult && !localGlobResults.empty()) {
      auto locked = globResult->wlock();
      locked->insert(
          locked->end(),
          std::make_move_iterator(localGlobResults.begin()),
          std::make_move_iterator(localGlobResults.end()));
    }

    if (fileBlobsToPrefetch && !localFileBlobsToPrefetch.empty()) {
      auto locked = fileBlobsToPrefetch->wlock();
      locked->insert(
          locked->end(),
          std::make_move_iterator(localFileBlobsToPrefetch.begin()),
          std::make_move_iterator(localFileBlobsToPrefetch.end()));
    }

    // Recursively load child inodes and evaluate matches.
    //
    // `recurse` was filled while the contents lock was held and is consumed
    // here, after it was released. Tests use this fault to mutate the
    // directory in that window, which relocates its entry map's key storage.
    co_await root.co_checkDeferredRecurseFault();

    for (auto& item : recurse) {
      tasks.emplace_back(
          folly::coro::co_invoke(
              [store,
               context = context.copy(),
               candidateName = rootPath + item.first,
               resultDir,
               node = item.second,
               fileBlobsToPrefetch,
               globResult,
               &originRootId,
               &root]() mutable -> folly::coro::movable_task<void> {
                auto dir = co_await root.co_getOrLoadChildTree(
                    candidateName.basename(), context);
                auto childResultDir =
                    makeChildResultDir(resultDir, candidateName.basename());
                co_await node->evaluateImpl<ROOT, ROOTPtr>(
                    store,
                    context,
                    candidateName,
                    std::move(childResultDir),
                    ROOT(std::move(dir)),
                    fileBlobsToPrefetch,
                    globResult,
                    originRootId);
              }));
    }

    if (tasks.size() == 1) {
      co_await std::move(tasks[0]);
    } else if (!tasks.empty()) {
      // Note: we use collectAllTryRange() rather than collectAllRange()
      // here because collectAllRange() sends cooperative cancellation
      // to sibling tasks on first failure, which could cause incomplete
      // writes to globResult/fileBlobsToPrefetch. collectAllTryRange()
      // lets all tasks run to completion before propagating errors.
      auto tries = co_await folly::coro::collectAllTryRange(std::move(tasks));
      for (auto& t : tries) {
        t.throwUnlessValue();
      }
    }
    co_return folly::unit;
  }

 private:
  // Returns the next glob node token.
  // This is the text from the start of pattern up to the first
  // slash, or the end of the string is there was no slash.
  // pattern is advanced to the start of the next token.
  // hasSpecials is set to true if the returned token contains
  // any special glob characters, false otherwise.
  static folly::StringPiece tokenize(
      folly::StringPiece& pattern,
      bool* hasSpecials);
  // Look up the child corresponding to a token.
  // Returns nullptr if it does not exist.
  // This is a simple brute force walk of the vector; the cardinality
  // of the glob nodes are typically very low so this is fine.
  GlobNodeImpl* lookupToken(
      std::vector<std::unique_ptr<GlobNodeImpl>>* container,
      folly::StringPiece token);

  void debugDump(int currentDepth) const;

  // The pattern fragment for this node
  std::string pattern_;
  // The compiled pattern
  GlobMatcher matcher_;
  // List of non-** child rules
  std::vector<std::unique_ptr<GlobNodeImpl>> children_;
  // List of ** child rules
  std::vector<std::unique_ptr<GlobNodeImpl>> recursiveChildren_;

  // The case sensitivity of this glob node.
  CaseSensitivity caseSensitive_;

  // For a child GlobNodeImpl that is added to this GlobNodeImpl (presumably via
  // parse()), the GlobMatcher pattern associated with the child node should use
  // this value for its includeDotfiles parameter.
  bool includeDotfiles_;
  // If true, generate results for matches.  Only applies
  // to non-recursive glob patterns.
  bool isLeaf_{false};
  // If false we can try a name lookup of pattern rather
  // than walking the children and applying the matcher
  bool hasSpecials_{false};
  // true when both of the following hold:
  // - this node is "**" or "*"
  // - it was created with includeDotfiles=true.
  bool alwaysMatch_{false};
  // The number of recursive glob levels that should always use async execution
  // through the folly executor.
  uint32_t recursiveAsyncDepth_{3};

  std::shared_ptr<const GlobMatchOptions> matchOptions_;
};

} // namespace facebook::eden
