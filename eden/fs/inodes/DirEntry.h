/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once
#include <cstdint>
#include <iterator>
#include <optional>
#include <utility>

#include "eden/common/utils/CaseSensitivity.h"
#include "eden/common/utils/DirType.h"
#include "eden/common/utils/PathMap.h"
#include "eden/fs/config/RestrictedContentMode.h"
#include "eden/fs/inodes/InodeNumber.h"
#include "eden/fs/inodes/InodePtr.h"
#include "eden/fs/model/ObjectId.h"
#include "eden/fs/model/TreeEntry.h"
#include "eden/fs/utils/StaticAssert.h"

namespace facebook::eden {

/**
 * Represents a directory entry.
 *
 * A directory entry has two independent state conditions:
 *
 * - An InodeBase object for the entry may or may not exist. If it does
 *   exist, it is the authoritative source of data for the entry. If not, the
 *   type of the entry can be retrieved, but to read or update its contents or
 *   inode metadata, the InodeBase must be loaded.
 *
 * - The child may or may not be materialized in the overlay.
 *   If the child contents are identical to an existing source control Tree
 *   or Blob then it does not need to be materialized, and the Entry may only
 *   contain the id identifying the Tree/Blob. If the entry is materialized,
 *   no id is set and the entry's materialized contents are available in the
 *   Overlay under the entry's inode number.
 */
class DirEntry {
 public:
  /**
   * Create an id for a non-materialized entry.
   */
  DirEntry(
      mode_t m,
      InodeNumber number,
      ObjectId id,
      bool isRestricted = false,
      std::optional<bool> hasACL = std::nullopt)
      : DirEntry{
            m,
            number,
            std::move(id),
            makeAclRootState(isRestricted, hasACL)} {}

  DirEntry(mode_t m, InodeNumber number, ObjectId id, AclRootState state)
      : initialMode_{m},
        hasId_{true},
        hasInodePointer_{false},
        aclRootState_{static_cast<uint32_t>(state)},
        id_{std::move(id)},
        inodeNumber_{number} {
    XCHECK_EQ(m, m & kInitialModeMask);
    XDCHECK(number.hasValue());
  }

  /**
   * Create an id for a materialized entry.
   */
  DirEntry(
      mode_t m,
      InodeNumber number,
      bool isRestricted = false,
      std::optional<bool> hasACL = std::nullopt)
      : DirEntry{m, number, makeAclRootState(isRestricted, hasACL)} {}

  DirEntry(mode_t m, InodeNumber number, AclRootState state)
      : initialMode_{m},
        hasId_{false},
        hasInodePointer_{false},
        aclRootState_{static_cast<uint32_t>(state)},
        inodeNumber_{number} {
    XCHECK_EQ(m, m & kInitialModeMask);
    XDCHECK(number.hasValue());
  }

  DirEntry(DirEntry&& e) = default;
  DirEntry& operator=(DirEntry&& e) = default;
  DirEntry(const DirEntry& e) = delete;
  DirEntry& operator=(const DirEntry& e) = delete;

  /**
   * Whether `m` fits in the bits DirEntry keeps for the initial mode. Modes
   * read from disk must be checked with this before constructing a DirEntry.
   * Takes the on-disk width rather than mode_t, which is narrower on macOS
   * and would drop the offending bits in the conversion.
   */
  static constexpr bool isValidInitialMode(uint32_t m) {
    return (m & ~kInitialModeMask) == 0;
  }

  bool isMaterialized() const {
    // TODO: In the future we should probably only allow callers to invoke
    // this method when inode is not set.  If inode is set it should be the
    // authoritative source of data.
    return !hasId_;
  }

  /**
   * Returns the ID of this non-materialized entry. Must only be called if
   * not isMaterialized().
   *
   * The returned reference is only valid while the TreeInode's contents lock is
   * held.
   */
  const ObjectId& getObjectId() const {
    // TODO: In the future we should probably only allow callers to invoke
    // this method when inode is not set.  If inode is set it should be the
    // authoritative source of data.
    XDCHECK(hasId_);
    return id_;
  }

  /**
   * Returns a pointer to this entry's object ID (if not materialized) or
   * nullptr (if materialized).
   *
   * CAREFUL: the returned pointer may only be accessed while the TreeInode's
   * contents lock is held.
   */
  const ObjectId* getObjectIdPtr() const {
    if (hasId_) {
      return &id_;
    } else {
      return nullptr;
    }
  }

  std::optional<ObjectId> getOptionalObjectId() const {
    if (hasId_) {
      return id_;
    } else {
      return std::nullopt;
    }
  }

  InodeNumber getInodeNumber() const;

  void setMaterialized() {
    hasId_ = false;
  }

  void setDematerialized(ObjectId id) {
    XDCHECK(hasInodePointer_);
    hasId_ = true;
    id_ = id;
  }

  /**
   * Returns the mode specified when this inode was created (whether from source
   * control or via mkdir/mknod/creat).
   *
   * Note: when the mode_t for an inode changes, this value does not update.
   */
  mode_t getInitialMode() const {
    return static_cast<mode_t>(initialMode_);
  }

  /**
   * Get the file type, as a dtype_t value as used by readdir()
   *
   * It is okay for callers to call getDtype() even if the inode is
   * loaded.  The file type for an existing entry never changes.
   */
  dtype_t getDtype() const {
    return mode_to_dtype(getInitialMode());
  }

  /**
   * Check if the entry is a directory or not.
   *
   * It is okay for callers to call isDirectory() even if the inode is
   * loaded.  The file type for an existing entry never changes.
   */
  bool isDirectory() const {
    return dtype_t::Dir == getDtype();
  }

  InodeBase* getInode() const {
    return hasInodePointer_ ? inode_ : nullptr;
  }

  InodePtr getInodePtr() const {
    // It's safe to call newPtrLocked because calling getInode() implies the
    // TreeInode's contents_ lock is held.
    return hasInodePointer_ ? InodePtr::newPtrLocked(inode_) : InodePtr{};
  }

  /**
   * Same as getInodePtr().asFilePtrOrNull() except it avoids constructing
   * a FileInodePtr if the entry does not point to a FileInode.
   */
  FileInodePtr asFilePtrOrNull() const;

  /**
   * Same as getInodePtr().asTreePtrOrNull() except it avoids constructing
   * a TreeInodePtr if the entry does not point to a FileInode.
   */
  TreeInodePtr asTreePtrOrNull() const;

  /**
   * Similar to asTreePtrOrNull() except it returns TreeInode* to avoid
   * dereferring TreeInodePtr that could potentially deadlock.
   */
  TreeInode* FOLLY_NULLABLE asTreeOrNull() const;

  /**
   * Associates a loaded inode pointer with this entry. Does not take ownership.
   */
  void setInode(InodeBase* inode);

  /**
   * Clears and returns this entry's inode pointer. Must only be called if
   * assignInode() has.
   *
   * This method is only called when the inode is being unloaded and its pointer
   * is no longer valid.
   */
  [[nodiscard]] InodeBase* clearInode();

  bool isRestricted() const {
    return aclRootState() == AclRootState::RestrictedAclRoot;
  }

  std::optional<bool> hasACL() const {
    return hasACLFromAclRootState(aclRootState());
  }

  AclRootState aclRootState() const {
    return static_cast<AclRootState>(aclRootState_);
  }

  /**
   * Cache a restriction discovered after the parent TreeEntry was built.
   * Used when parent metadata is stale or missing.
   */
  void setRestricted(bool isRestricted) {
    setAclRootState(makeAclRootState(isRestricted, hasACL()));
  }

  void setHasACL(std::optional<bool> hasACL) {
    setAclRootState(makeAclRootState(isRestricted(), hasACL));
  }

  void setAclRootState(AclRootState state) {
    aclRootState_ = static_cast<uint32_t>(state);
  }

 private:
  static constexpr uint32_t kInitialModeMask = 0x07ffffff;

  /**
   * The initial entry type for this entry. Five bits are borrowed from the top
   * so the entire struct fits in four words.
   *
   * TODO: This field is not updated when an inode's mode bits are changed.
   * For now, it's used primarily to migrate data without loss from the old
   * Overlay Dir storage. After the InodeMetadataTable is in use for a while,
   * this should be replaced with dtype_t and the bitfields can go away.
   */
  uint32_t initialMode_ : 27;

  /**
   * Whether the id_ field matches the contents from source control. If
   * hasId_ is false, the entry is materialized.
   */
  uint32_t hasId_ : 1;

  /**
   * If true, the inode_ field is valid. If false, inodeNumber_ is valid.
   * Synonymous with the inode being "loaded".
   */
  uint32_t hasInodePointer_ : 1;

  /**
   * ACL root state for this entry.
   */
  uint32_t aclRootState_ : 2;

  /**
   * If the entry is not materialized, this contains the id
   * identifying the source control Tree (if this is a directory) or Blob
   * (if this is a file) that contains the entry contents.
   *
   * If the entry is materialized, hasId_ is false.
   *
   * TODO: If inode is set, this field generally should not be used, and the
   * child InodeBase should be consulted instead.
   */
  ObjectId id_;

  union {
    /**
     * The inode number, if one is allocated for this entry, or 0 if one is
     * not allocated.
     *
     * An inode number is required for materialized entries, so this is always
     * non-zero if id_ is not set.  (It may also be non-zero even when id_
     * is set.)
     */
    InodeNumber inodeNumber_{0};

    /**
     * A pointer to the child inode, if it is loaded, or null if it is not
     * loaded.
     *
     * Note that we store this as a raw pointer.  Children inodes hold a
     * reference to their parent TreeInode, not the other way around.
     * Children inodes can be destroyed only in one of two ways:
     * - Being unlinked, then having their last reference go away.
     *   In this case they will be removed from our entries list when they are
     *   unlinked.
     * - Being unloaded (after their reference count is already 0).  In this
     *   case the parent TreeInodes responsible for triggering unloading of
     *   its children, so it resets this pointer to null when it unloads the
     *   child.
     */
    InodeBase* inode_;
  };
};

static_assert(CheckSize<DirEntry, 32>(), "DirEntry is four words");

/**
 * Represents a directory in the overlay.
 */
struct DirContents : PathMap<DirEntry> {
  explicit DirContents(CaseSensitivity caseSensitive)
      : PathMap(caseSensitive) {}

  DirContents(
      folly::fbvector<std::pair<PathComponent, DirEntry>>&& entries,
      CaseSensitivity caseSensitive)
      : PathMap(std::move(entries), caseSensitive) {}
};

/**
 * Forward walk over the entries of a DirContents or Tree that skips
 * restricted ACL roots when asked to. A hand-written walk rather than
 * std::views::filter: libstdc++'s filter iterator increments through an
 * out-of-line find_if that copies the 48-byte PathMap iterator through
 * memory on every step, which costs several times the walk itself.
 */
template <typename Iter>
class VisibleEntriesIterator {
 public:
  VisibleEntriesIterator(Iter it, Iter end, bool omitRestricted)
      : it_{std::move(it)},
        end_{std::move(end)},
        omitRestricted_{omitRestricted} {
    skipHidden();
  }

  decltype(auto) operator*() const {
    return *it_;
  }

  VisibleEntriesIterator& operator++() {
    ++it_;
    skipHidden();
    return *this;
  }

  bool operator==(std::default_sentinel_t) const {
    return it_ == end_;
  }

 private:
  void skipHidden() {
    while (omitRestricted_ && it_ != end_ && (*it_).second.isRestricted()) {
      ++it_;
    }
  }

  Iter it_;
  Iter end_;
  bool omitRestricted_;
};

template <typename Dir>
class VisibleEntries {
 public:
  VisibleEntries(Dir& dir, bool omitRestricted)
      : dir_{&dir}, omitRestricted_{omitRestricted} {}

  auto begin() const {
    return VisibleEntriesIterator{dir_->begin(), dir_->end(), omitRestricted_};
  }
  std::default_sentinel_t end() const {
    return {};
  }

 private:
  Dir* dir_;
  bool omitRestricted_;
};

/**
 * Entries of `dir` (a DirContents or Tree) as users see them: restricted ACL
 * roots drop out in omitted mode. Explicit lookup by name is unaffected.
 */
template <typename Dir>
auto visibleEntries(Dir& dir, RestrictedContentMode mode) {
  return VisibleEntries<Dir>{dir, mode == RestrictedContentMode::Omitted};
}

/**
 * Entries of a loaded directory. Direct iteration does not compile: walk it
 * through all() (checkout, diff, GC, prefetch, persistence) or visible(mode)
 * (readdir, getChildren). Lookups and mutation stay unfiltered so explicit
 * lookup of a hidden entry still resolves.
 */
class DirEntries : public DirContents {
 public:
  explicit DirEntries(DirContents&& map) : DirContents(std::move(map)) {}
  DirEntries& operator=(DirContents&& map) {
    DirContents::operator=(std::move(map));
    return *this;
  }

  DirContents& all() {
    return *this;
  }
  const DirContents& all() const {
    return *this;
  }
  auto visible(RestrictedContentMode mode) {
    return visibleEntries(all(), mode);
  }
  auto visible(RestrictedContentMode mode) const {
    return visibleEntries(all(), mode);
  }

 private:
  // Direct iteration is a compile error: pick all() or visible(mode).
  using DirContents::begin;
  using DirContents::cbegin;
};

} // namespace facebook::eden
