/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/inodes/DeferredDiffEntry.h"

#include <folly/Unit.h>
#include <folly/coro/Collect.h>
#include <folly/coro/Invoke.h>
#include <folly/coro/Task.h>
#include <folly/futures/Future.h>
#include <folly/logging/xlog.h>
#include "eden/common/utils/Bug.h"
#include "eden/fs/inodes/EdenMount.h"
#include "eden/fs/inodes/FileInode.h"
#include "eden/fs/inodes/TreeInode.h"
#include "eden/fs/store/BackingStore.h"
#include "eden/fs/store/Diff.h"
#include "eden/fs/store/DiffCallback.h"
#include "eden/fs/store/DiffContext.h"
#include "eden/fs/store/ObjectStore.h"

using folly::Future;
using folly::makeFuture;
using folly::Unit;
using std::make_unique;
using std::shared_ptr;
using std::unique_ptr;

namespace facebook::eden {

namespace {

class UntrackedDiffEntry : public DeferredDiffEntry {
 public:
  UntrackedDiffEntry(
      DiffContext* context,
      RelativePath path,
      ImmediateFuture<InodePtr>&& inodeFuture,
      const GitIgnoreStack* ignore,
      bool isIgnored)
      : DeferredDiffEntry{context, std::move(path)},
        ignore_{ignore},
        isIgnored_{isIgnored},
        inodeFuture_{std::move(inodeFuture)} {}

  ImmediateFuture<folly::Unit> run() override {
    return std::move(inodeFuture_)
        .thenValue([this](InodePtr inode) -> ImmediateFuture<folly::Unit> {
          inode->markGcRef();
          auto treeInode = inode.asTreePtrOrNull();
          if (!treeInode.get()) {
            return EDEN_BUG_FUTURE(Unit)
                << "UntrackedDiffEntry should only used with tree inodes";
          }

          // Recursively diff the untracked directory.
          return treeInode->diff(
              context_,
              getPath(),
              std::vector<shared_ptr<const Tree>>{},
              ignore_,
              isIgnored_);
        });
  }

  folly::coro::now_task<folly::Unit> co_run() override {
    auto inode = co_await std::move(inodeFuture_).semi();
    inode->markGcRef();
    auto treeInode = inode.asTreePtrOrNull();
    if (!treeInode.get()) {
      throw EDEN_BUG_EXCEPTION()
          << "UntrackedDiffEntry should only used with tree inodes";
    }
    co_await treeInode->co_diff(
        context_,
        getPath(),
        std::vector<shared_ptr<const Tree>>{},
        ignore_,
        isIgnored_);
    co_return folly::unit;
  }

 private:
  const GitIgnoreStack* ignore_{nullptr};
  bool isIgnored_{false};
  ImmediateFuture<InodePtr> inodeFuture_;
};

class ModifiedDiffEntry : public DeferredDiffEntry {
 public:
  ModifiedDiffEntry(
      DiffContext* context,
      RelativePath path,
      std::vector<TreeEntry> scmEntries,
      ImmediateFuture<InodePtr>&& inodeFuture,
      const GitIgnoreStack* ignore,
      bool isIgnored)
      : DeferredDiffEntry{context, std::move(path)},
        ignore_{ignore},
        isIgnored_{isIgnored},
        scmEntries_{std::move(scmEntries)},
        inodeFuture_{std::move(inodeFuture)} {
    XCHECK_GT(scmEntries_.size(), 0ull) << "scmEntries must have values";
  }

  ImmediateFuture<folly::Unit> run() override {
    // TODO: Load the inode in parallel with loading the source control data
    // below.
    return std::move(inodeFuture_).thenValue([this](InodePtr inode) {
      inode->markGcRef();
      if (scmEntries_[0].isTree()) {
        return runForScmTree(inode);
      } else {
        return runForScmBlob(inode);
      }
    });
  }

  folly::coro::now_task<folly::Unit> co_run() override {
    auto inode = co_await std::move(inodeFuture_).semi();
    inode->markGcRef();
    if (scmEntries_[0].isTree()) {
      co_await co_runForScmTree(inode);
    } else {
      co_await co_runForScmBlob(inode);
    }
    co_return folly::unit;
  }

 private:
  ImmediateFuture<folly::Unit> runForScmTree(const InodePtr& inode) {
    XCHECK_GT(scmEntries_.size(), 0ull) << "scmEntries must have values";
    auto treeInode = inode.asTreePtrOrNull();
    if (!treeInode) {
      auto scmId = reportTreeBecameFile(inode);
      return diffRemovedTree(context_, getPath(), scmId);
    }

    if (treeInode->isRestricted()) {
      return folly::unit;
    }

    {
      auto contents = treeInode->lockContentsRead();
      if (!contents->isMaterialized()) {
        auto maybeContentsId = checkNonMaterializedMatch(*contents);
        if (!maybeContentsId) {
          return folly::unit;
        }
        auto contentsId = *maybeContentsId;
        contents.unlock();
        return diffTrees(
            context_, getPath(), scmEntries_[0].getObjectId(), contentsId);
      }
    }

    // Possibly modified directory.  Load the Tree in question.
    std::vector<ImmediateFuture<shared_ptr<const Tree>>> fetches{};
    fetches.reserve(scmEntries_.size());
    for (auto& scmEntry : scmEntries_) {
      fetches.push_back(context_->store->getTree(
          scmEntry.getObjectId(), context_->getFetchContext()));
    }
    return collectAllSafe(std::move(fetches))
        .thenValue([this, treeInode = std::move(treeInode)](
                       std::vector<shared_ptr<const Tree>> trees) {
          return treeInode->diff(
              context_, getPath(), std::move(trees), ignore_, isIgnored_);
        });
  }

  ImmediateFuture<folly::Unit> runForScmBlob(const InodePtr& inode) {
    XCHECK_GT(scmEntries_.size(), 0ull) << "scmEntries must have values";
    auto fileInode = inode.asFilePtrOrNull();
    if (!fileInode) {
      auto treeInode = inode.asTreePtr();
      if (!reportFileBecameTree(inode)) {
        return folly::unit;
      }
      return treeInode->diff(
          context_,
          getPath(),
          std::vector<shared_ptr<const Tree>>{},
          ignore_,
          isIgnored_);
    }

    auto isSameAsFut = fileInode->isSameAs(
        scmEntries_[0].getObjectId(),
        scmEntries_[0].getType(),
        context_->getFetchContext());
    return std::move(isSameAsFut)
        .thenValue([this, fileInode = std::move(fileInode)](bool isSame) {
          reportIfFileModified(fileInode, isSame);
        });
  }

  folly::coro::now_task<folly::Unit> co_runForScmTree(const InodePtr& inode) {
    XCHECK_GT(scmEntries_.size(), 0ull) << "scmEntries must have values";
    auto treeInode = inode.asTreePtrOrNull();
    if (!treeInode) {
      auto scmId = reportTreeBecameFile(inode);
      co_await co_diffRemovedTree(context_, getPath(), scmId);
      co_return folly::unit;
    }

    if (treeInode->isRestricted()) {
      co_return folly::unit;
    }

    {
      auto contents = treeInode->lockContentsRead();
      if (!contents->isMaterialized()) {
        auto maybeContentsId = checkNonMaterializedMatch(*contents);
        if (!maybeContentsId) {
          co_return folly::unit;
        }
        auto contentsId = *maybeContentsId;
        contents.unlock();
        co_await co_diffTrees(
            context_, getPath(), scmEntries_[0].getObjectId(), contentsId);
        co_return folly::unit;
      }
    }

    // Possibly modified directory. Load the trees in parallel via co_getTree.
    std::vector<folly::coro::movable_task<shared_ptr<const Tree>>> fetches;
    fetches.reserve(scmEntries_.size());
    for (auto& scmEntry : scmEntries_) {
      fetches.push_back(
          folly::coro::co_invoke(
              [store = context_->store,
               id = scmEntry.getObjectId(),
               ctx = context_->getFetchContext().copy()]()
                  -> folly::coro::movable_task<shared_ptr<const Tree>> {
                co_return co_await store->co_getTree(id, ctx);
              }));
    }
    auto trees = co_await folly::coro::collectAllRange(std::move(fetches));
    co_await treeInode->co_diff(
        context_, getPath(), std::move(trees), ignore_, isIgnored_);
    co_return folly::unit;
  }

  folly::coro::now_task<folly::Unit> co_runForScmBlob(const InodePtr& inode) {
    XCHECK_GT(scmEntries_.size(), 0ull) << "scmEntries must have values";
    auto fileInode = inode.asFilePtrOrNull();
    if (!fileInode) {
      auto treeInode = inode.asTreePtr();
      if (!reportFileBecameTree(inode)) {
        co_return folly::unit;
      }
      co_await treeInode->co_diff(
          context_,
          getPath(),
          std::vector<shared_ptr<const Tree>>{},
          ignore_,
          isIgnored_);
      co_return folly::unit;
    }

    bool isSame = co_await fileInode->co_isSameAs(
        scmEntries_[0].getObjectId(),
        scmEntries_[0].getType(),
        context_->getFetchContext());
    reportIfFileModified(fileInode, isSame);
    co_return folly::unit;
  }

  // Sync callbacks for the "scm tree, working-copy file/symlink" case.
  // Returns the scmEntry's object id for the caller to feed into the
  // async diffRemovedTree() tail.
  ObjectId reportTreeBecameFile(const InodePtr& inode) {
    // This is a Tree in the source control state, but a file or symlink
    // in the current filesystem state.
    // Report this file as untracked, and everything in the source control
    // tree as removed.
    if (isIgnored_) {
      if (context_->listIgnored) {
        XLOGF(DBG6, "directory --> ignored file: {}", getPath());
        context_->callback->ignoredPath(getPath(), inode->getType());
      }
    } else {
      XLOGF(DBG6, "directory --> untracked file: {}", getPath());
      context_->callback->addedPath(getPath(), inode->getType());
    }
    // Since this is a file or symlink in the current filesystem state, but a
    // Tree in the source control state, we have to record the files from the
    // Tree as removed. We can delegate this work to the source control tree
    // differ.
    context_->callback->removedPath(getPath(), scmEntries_[0].getDtype());
    return scmEntries_[0].getObjectId();
  }

  // Under the caller's contents lock, check if any scmEntry is known-
  // identical to the non-materialized tree's id. Returns std::nullopt
  // when a match is found (caller should return early, no diff needed),
  // or the non-materialized tree's contentsId for the caller to feed
  // into the async diffTrees() tail.
  std::optional<ObjectId> checkNonMaterializedMatch(
      const TreeInodeState& state) {
    for (auto& scmEntry : scmEntries_) {
      if (context_->store->areObjectsKnownIdentical(
              state.treeId.value(), scmEntry.getObjectId())) {
        // It did not change since it was loaded,
        // and it matches the scmEntry we're diffing against.
        return std::nullopt;
      }
    }
    // If it didn't exactly match any of the trees, then just diff with the
    // first scmEntry.
    context_->callback->modifiedPath(getPath(), scmEntries_[0].getDtype());
    return state.treeId.value();
  }

  // Sync callbacks for the "scm blob, working-copy tree" case. Returns
  // true if the caller should still perform the async treeInode->diff()
  // tail (false when ignored && !listIgnored).
  bool reportFileBecameTree(const InodePtr& inode) {
    // This is a file in the source control state, but a directory
    // in the current filesystem state.
    // Report this file as removed, and everything in the source control
    // tree as untracked/ignored.
    auto path = getPath();
    XLOGF(DBG5, "removed file: {}", path);
    context_->callback->removedPath(path, scmEntries_[0].getDtype());
    context_->callback->addedPath(path, inode->getType());
    return !(isIgnored_ && !context_->listIgnored);
  }

  // Sync post-isSameAs callback: emit modifiedPath if the file content
  // differs from the scm entry.
  void reportIfFileModified(const FileInodePtr& fileInode, bool isSame) {
    if (!isSame) {
      XLOGF(DBG5, "modified file: {}", getPath());
      context_->callback->modifiedPath(getPath(), fileInode->getType());
    }
  }

  const GitIgnoreStack* ignore_{nullptr};
  bool isIgnored_{false};
  std::vector<TreeEntry> scmEntries_;
  ImmediateFuture<InodePtr> inodeFuture_;
  shared_ptr<const Tree> scmTree_;
};

class ModifiedBlobDiffEntry : public DeferredDiffEntry {
 public:
  ModifiedBlobDiffEntry(
      DiffContext* context,
      RelativePath path,
      const TreeEntry& scmEntry,
      ObjectId currentBlobId,
      dtype_t currentDType)
      : DeferredDiffEntry{context, std::move(path)},
        scmEntry_{scmEntry},
        currentBlobId_{std::move(currentBlobId)},
        currentDType_{currentDType} {}

  ImmediateFuture<folly::Unit> run() override {
    return context_->store
        ->areBlobsEqual(
            scmEntry_.getObjectId(),
            currentBlobId_,
            context_->getFetchContext())
        .thenValue([this](bool equal) {
          if (!equal) {
            XLOGF(DBG5, "modified file: {}", getPath());
            context_->callback->modifiedPath(getPath(), currentDType_);
          }
        });
  }

  folly::coro::now_task<folly::Unit> co_run() override {
    bool equal = co_await context_->store->co_areBlobsEqual(
        scmEntry_.getObjectId(), currentBlobId_, context_->getFetchContext());
    if (!equal) {
      XLOGF(DBG5, "modified file: {}", getPath());
      context_->callback->modifiedPath(getPath(), currentDType_);
    }
    co_return folly::unit;
  }

 private:
  TreeEntry scmEntry_;
  ObjectId currentBlobId_;
  dtype_t currentDType_;
};

class ModifiedScmDiffEntry : public DeferredDiffEntry {
 public:
  ModifiedScmDiffEntry(
      DiffContext* context,
      RelativePath path,
      ObjectId scmId,
      ObjectId wdId)
      : DeferredDiffEntry{context, std::move(path)},
        scmId_{scmId},
        wdId_{wdId} {}

  ImmediateFuture<folly::Unit> run() override {
    return diffTrees(context_, getPath(), scmId_, wdId_);
  }

  folly::coro::now_task<folly::Unit> co_run() override {
    co_await co_diffTrees(context_, getPath(), scmId_, wdId_);
    co_return folly::unit;
  }

 private:
  ObjectId scmId_;
  ObjectId wdId_;
};

class AddedScmDiffEntry : public DeferredDiffEntry {
 public:
  AddedScmDiffEntry(DiffContext* context, RelativePath path, ObjectId wdId)
      : DeferredDiffEntry{context, std::move(path)}, wdId_{wdId} {}

  ImmediateFuture<folly::Unit> run() override {
    return diffAddedTree(context_, getPath(), wdId_);
  }

  folly::coro::now_task<folly::Unit> co_run() override {
    co_await co_diffAddedTree(context_, getPath(), wdId_);
    co_return folly::unit;
  }

 private:
  ObjectId wdId_;
};

class RemovedScmDiffEntry : public DeferredDiffEntry {
 public:
  RemovedScmDiffEntry(DiffContext* context, RelativePath path, ObjectId scmId)
      : DeferredDiffEntry{context, std::move(path)}, scmId_{scmId} {}

  ImmediateFuture<folly::Unit> run() override {
    return diffRemovedTree(context_, getPath(), scmId_);
  }

  folly::coro::now_task<folly::Unit> co_run() override {
    co_await co_diffRemovedTree(context_, getPath(), scmId_);
    co_return folly::unit;
  }

 private:
  ObjectId scmId_;
};

} // unnamed namespace

unique_ptr<DeferredDiffEntry> DeferredDiffEntry::createUntrackedEntry(
    DiffContext* context,
    RelativePath path,
    ImmediateFuture<InodePtr>&& inode,
    const GitIgnoreStack* ignore,
    bool isIgnored) {
  return make_unique<UntrackedDiffEntry>(
      context, std::move(path), std::move(inode), ignore, isIgnored);
}

unique_ptr<DeferredDiffEntry> DeferredDiffEntry::createModifiedEntry(
    DiffContext* context,
    RelativePath path,
    std::vector<TreeEntry> scmEntries,
    ImmediateFuture<InodePtr>&& inode,
    const GitIgnoreStack* ignore,
    bool isIgnored) {
  XCHECK_GT(scmEntries.size(), 0ull);
  return make_unique<ModifiedDiffEntry>(
      context,
      std::move(path),
      std::move(scmEntries),
      std::move(inode),
      ignore,
      isIgnored);
}

unique_ptr<DeferredDiffEntry> DeferredDiffEntry::createModifiedEntry(
    DiffContext* context,
    RelativePath path,
    const TreeEntry& scmEntry,
    ObjectId currentBlobId,
    dtype_t currentDType) {
  return make_unique<ModifiedBlobDiffEntry>(
      context,
      std::move(path),
      scmEntry,
      std::move(currentBlobId),
      currentDType);
}

unique_ptr<DeferredDiffEntry> DeferredDiffEntry::createModifiedScmEntry(
    DiffContext* context,
    RelativePath path,
    ObjectId scmId,
    ObjectId wdId) {
  return make_unique<ModifiedScmDiffEntry>(
      context, std::move(path), scmId, wdId);
}

unique_ptr<DeferredDiffEntry> DeferredDiffEntry::createAddedScmEntry(
    DiffContext* context,
    RelativePath path,
    ObjectId wdId) {
  return make_unique<AddedScmDiffEntry>(context, std::move(path), wdId);
}

unique_ptr<DeferredDiffEntry> DeferredDiffEntry::createRemovedScmEntry(
    DiffContext* context,
    RelativePath path,
    ObjectId scmId) {
  return make_unique<RemovedScmDiffEntry>(context, std::move(path), scmId);
}

} // namespace facebook::eden
