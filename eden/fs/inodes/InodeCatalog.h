/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <map>
#include <optional>
#include <stdexcept>
#include <string>

#include <folly/Function.h>

#include "eden/common/utils/Bug.h"
#include "eden/common/utils/ImmediateFuture.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/inodes/InodeNumber.h"
#include "eden/fs/inodes/overlay/OverlayCheckerUtil.h"
#include "eden/fs/inodes/overlay/gen-cpp2/overlay_types.h"
#include "eden/fs/model/Tree.h"

#ifdef __APPLE__
#include <sys/mount.h>
#include <sys/param.h>
#elif !defined(_WIN32)
#include <sys/vfs.h>
#endif

namespace folly {
class File;
class IOBuf;
} // namespace folly

namespace facebook::eden {

class ReloadableConfig;
class EdenConfig;

class NonEmptyError : public std::exception {
 public:
  explicit NonEmptyError(std::string&& str)
      : message_(
            fmt::format("Invalid operation on non-empty entity: {}", str)) {}

  const char* what() const noexcept override {
    return message_.c_str();
  }

 private:
  std::string message_;
};

/**
 * The type of a WAL (write-ahead log) entry — the per-child mutation a
 * WAL-capable catalog appends instead of rewriting the full directory.
 */
enum class WalOpType : uint8_t {
  ADD = 1,
  REMOVE = 2,
  MATERIALIZE = 3,
};

// Version1 WAL files have no header; later versions start with an OVWL
// header that names their version.
enum class WalFormat : uint8_t { Version1, Version2 };

/**
 * Thrown by `appendWalEntry` when the entry has a field the existing WAL
 * file's format cannot encode (a v1 WAL cannot hold an object ID longer than
 * 255 bytes). No record has been written, though a WAL that did not exist
 * yet may have been created empty. The caller should persist the directory
 * with a full `saveOverlayDir` instead, which retires the WAL either way.
 */
class WalEntryTooLargeError : public std::runtime_error {
 public:
  using std::runtime_error::runtime_error;
};

/**
 * A collapsed WAL delta for a single child name. Represents the net
 * effect of all WAL entries for that name.
 */
struct WalDelta {
  WalOpType type{};
  overlay::OverlayEntry entry; // only meaningful for ADD
};

struct WalDeltaNameCompare {
  explicit WalDeltaNameCompare(
      CaseSensitivity caseSensitive = CaseSensitivity::Sensitive)
      : caseSensitive_{caseSensitive} {}

  bool operator()(const std::string& left, const std::string& right) const {
    return isPathPieceLess(
        PathComponentPiece{left}, PathComponentPiece{right}, caseSensitive_);
  }

 private:
  CaseSensitivity caseSensitive_;
};

/**
 * Result of a WAL load: the collapsed delta plus the count of raw WAL
 * entries that were successfully decoded (before collapse). The raw
 * count is preserved so callers driving the
 * `OverlayStats::walEntriesReplayed` counter can report entries-as-
 * written, not unique names net-affected.
 */
struct LoadWalResult {
  explicit LoadWalResult(
      CaseSensitivity caseSensitive = CaseSensitivity::Sensitive)
      : delta{WalDeltaNameCompare{caseSensitive}} {}

  std::map<std::string, WalDelta, WalDeltaNameCompare> delta;
  size_t rawEntriesParsed = 0;
  // Count of entries that hit a structural-bounds break or an unknown
  // opcode skip. Surfaced so callers can bump a single
  // `OverlayStats::wal_parse_failure` counter and triage torn / forward-
  // incompatible WAL files without per-category counters.
  size_t parseErrors = 0;
};

/**
 * Interface for tracking inode relationships.
 */
class InodeCatalog {
 public:
  InodeCatalog() = default;

  virtual ~InodeCatalog() = default;

  InodeCatalog(const InodeCatalog&) = delete;
  InodeCatalog& operator=(const InodeCatalog&) = delete;
  InodeCatalog(InodeCatalog&&) = delete;
  InodeCatalog&& operator=(InodeCatalog&&) = delete;

  // Older overlay implementation only care about data storage but has little
  // understanding of the content it stores. A set of methods are added to allow
  // overlay implementation to optimize based on the semantic changes over the
  // data it stores.
  //
  // This method is used to indicate if the implementation supports these type
  // of operations (`*Child` methods).
  virtual bool supportsSemanticOperations() const = 0;

  /**
   * Whether this catalog can use the directory write-ahead log (WAL) to
   * defer full `saveOverlayDir` writes. The WAL is a file-system based
   * mechanism specific to the legacy `Fs*` catalogs; the in-memory catalog
   * has nothing to persist and does not use it.
   *
   * Pure virtual so adding a new `InodeCatalog` subclass forces an explicit
   * decision instead of silently inheriting WAL behavior.
   */
  virtual bool supportsWal() const = 0;

  /**
   * Initialize the overlay, run necessary operations to bootstrap the overlay.
   * The `close` method should be used to clean up any acquired resource for the
   * overlay and persist `nextInodeNumber` if needed.
   *
   * If `bypassLockFile` is set, in the case of an already opened overlay,
   * errors will be reported but fixes will not be attempted. This is used by
   * the `eden_fsck` executable.
   *
   * Returns the next inode number to start at when allocating new inodes.  For
   * certain overlay implementations, the inode number may not be available
   * if EdenFS was not shutdown cleanly. In that case, `std::nullopt` will be
   * returned.
   */
  virtual std::optional<InodeNumber> initOverlay(
      bool createIfNonExisting,
      bool bypassLockFile = false) = 0;

  /**
   * Gracefully, shutdown the overlay, persisting the overlay's
   * nextInodeNumber.
   */
  virtual void close(std::optional<InodeNumber> nextInodeNumber) = 0;

  /**
   * If Overlay initialized - i.e., is cleanup (close) necessary.
   */
  virtual bool initialized() const = 0;

  /**
   * Load the directory content associated with the given `InodeNumber`.
   *
   * Implementations must support concurrent calls to this method and
   * loadOverlayEntries(). These calls only read directory records; callers
   * must separately synchronize concurrent mutations.
   */
  virtual std::optional<overlay::OverlayDir> loadOverlayDir(
      InodeNumber inodeNumber) = 0;

  /**
   * Remove the directory associated with the given `InodeNumber` and return
   * its content.
   */
  virtual std::optional<overlay::OverlayDir> loadAndRemoveOverlayDir(
      InodeNumber inodeNumber) = 0;

  /**
   * Save a directory content to overlay with the given `InodeNumber`.
   * When crashSafe is true, uses temp-file + rename for atomicity.
   * When false, writes directly to the final path for better performance
   * (suitable when the data is recoverable from the backing store).
   */
  virtual void saveOverlayDir(
      InodeNumber inodeNumber,
      overlay::OverlayDir&& odir,
      bool crashSafe = true) = 0;

  using OverlayEntryVisitor = folly::FunctionRef<
      void(const std::string& name, const overlay::OverlayEntry& entry)>;
  using OverlayEntrySource =
      folly::FunctionRef<void(OverlayEntryVisitor visitor)>;

  /**
   * Save a directory to overlay by iterating over entries provided by the
   * source callback. The count parameter gives the number of entries that
   * will be emitted. This avoids constructing an intermediate OverlayDir.
   *
   * Default implementation builds an OverlayDir from the entries and
   * delegates to saveOverlayDir().
   */
  virtual void saveOverlayEntries(
      InodeNumber inodeNumber,
      size_t count,
      OverlayEntrySource source,
      bool crashSafe = true);

  /**
   * Load a directory from overlay. The catalog calls the loader with the
   * entry count and an iterate function. The loader can pre-allocate storage
   * based on count, then call iterate with a visitor to receive each entry.
   * Returns false if no overlay exists for this inode.
   *
   * Default implementation calls loadOverlayDir() and iterates the result.
   * Implementations must support concurrent calls to this method and
   * loadOverlayDir(). These calls only read directory records; callers must
   * separately synchronize concurrent mutations.
   */
  using OverlayEntryIterator =
      folly::FunctionRef<void(OverlayEntryVisitor visitor)>;
  using OverlayEntryLoader =
      folly::FunctionRef<void(size_t count, OverlayEntryIterator iterate)>;

  virtual bool loadOverlayEntries(
      InodeNumber inodeNumber,
      OverlayEntryLoader loader);

  /**
   * Load inode metadata and stream directory entries when the inode is a
   * directory. Catalogs may override this to perform both operations from one
   * underlying read. Parsing and loader exceptions propagate, and the loader
   * may have observed a partial directory before an exception. Callers must
   * not commit streamed results until this method returns successfully.
   */
  virtual std::optional<fsck::InodeInfo> loadInodeInfoAndEntries(
      InodeNumber inodeNumber,
      OverlayEntryLoader loader);

  /**
   * Remove the overlay directory record associated with the passed InodeNumber.
   */
  virtual void removeOverlayDir(InodeNumber inodeNumber) = 0;

  /**
   * Return if the overlay has a directory record of given InodeNumber.
   */
  virtual bool hasOverlayDir(InodeNumber inodeNumber) = 0;

  /**
   * Loads an inode for use during fsck via the OverlayChecker.
   */
  virtual std::optional<fsck::InodeInfo> loadInodeInfo(InodeNumber number) = 0;

  virtual void addChild(
      InodeNumber /* parent */,
      PathComponentPiece /* name */,
      overlay::OverlayEntry /* entry */) {
    EDEN_BUG() << "UNIMPLEMENTED";
  }

  virtual bool removeChild(
      InodeNumber /* parent */,
      PathComponentPiece /* childName */) {
    EDEN_BUG() << "UNIMPLEMENTED";
  }

  virtual bool hasChild(
      InodeNumber /* parent */,
      PathComponentPiece /* childName */) {
    EDEN_BUG() << "UNIMPLEMENTED";
  }

  virtual void renameChild(
      InodeNumber /* src */,
      InodeNumber /* dst */,
      PathComponentPiece /* srcName */,
      PathComponentPiece /* destName */) {
    EDEN_BUG() << "UNIMPLEMENTED";
  }

  virtual InodeNumber nextInodeNumber() {
    EDEN_BUG() << "UNIMPLEMENTED";
  }

  using LookupCallbackValue =
      std::variant<std::shared_ptr<const Tree>, TreeEntry>;
  using LookupCallback = folly::Function<ImmediateFuture<LookupCallbackValue>(
      const std::shared_ptr<const Tree>&,
      RelativePathPiece) const>;

  /**
   * Scan filesystem changes when EdenFS is not running. This is only required
   * on Windows as ProjectedFS allows user to make changes under certain
   * directory when EdenFS is not running.
   */
  virtual InodeNumber scanLocalChanges(
      [[maybe_unused]] std::shared_ptr<ReloadableConfig> config,
      [[maybe_unused]] AbsolutePathPiece mountPath,
      [[maybe_unused]] LookupCallback& callback) {
    EDEN_BUG() << "UNIMPLEMENTED";
  }

  // WAL operations. Only implemented by catalogs that return
  // `supportsWal() == true`; the default bodies abort.

  /**
   * Append a single WAL entry for `parent`. For `ADD`, `entry` must be
   * non-null and contains the child's overlay data. For `REMOVE` and
   * `MATERIALIZE`, `entry` must be nullptr. The caller is responsible
   * for serializing calls for a given parent (the Overlay holds the
   * parent `TreeInode`'s contents lock).
   *
   * Returns the new on-disk WAL file size (in bytes) after the append.
   */
  virtual uint64_t appendWalEntry(
      InodeNumber /* parent */,
      WalOpType /* op */,
      PathComponentPiece /* childName */,
      const overlay::OverlayEntry* /* entry */) {
    EDEN_BUG() << "UNIMPLEMENTED";
  }

  /** Returns true iff a WAL file exists for `parent`. */
  virtual bool hasWal(InodeNumber /* parent */) {
    EDEN_BUG() << "UNIMPLEMENTED";
  }

  /** Remove the WAL file for `parent`. Missing files are not an error. */
  virtual void removeWal(InodeNumber /* parent */) {
    EDEN_BUG() << "UNIMPLEMENTED";
  }

  /**
   * Pre-process the WAL file for `parent` into a collapsed net delta.
   * Returns an empty `LoadWalResult` if no WAL file exists.
   */
  virtual LoadWalResult loadWalDelta(
      InodeNumber /* parent */,
      CaseSensitivity /* caseSensitive */ = CaseSensitivity::Sensitive) {
    EDEN_BUG() << "UNIMPLEMENTED";
  }

  /**
   * Replay WAL entries into `dir`. Returns the full LoadWalResult
   * (rawEntriesParsed + parseErrors) so cold-path callers can bump the
   * same OverlayStats counters that the hot loadWalDelta path bumps.
   */
  virtual LoadWalResult replayWal(
      InodeNumber /* parent */,
      overlay::OverlayDir& /* dir */,
      CaseSensitivity /* caseSensitive */ = CaseSensitivity::Sensitive) {
    EDEN_BUG() << "UNIMPLEMENTED";
  }
};
} // namespace facebook::eden
