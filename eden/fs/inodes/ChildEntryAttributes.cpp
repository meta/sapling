/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/inodes/ChildEntryAttributes.h"

#include <folly/coro/CurrentExecutor.h>

#include "eden/fs/inodes/InodePtr.h"
#include "eden/fs/store/ObjectStore.h"

namespace facebook::eden {

folly::coro::movable_task<EntryAttributes> coFetchEntryAttributesFromVI(
    VirtualInode v,
    std::optional<bool> ancestorUnderAcl,
    EntryAttributeFlags reqAttrs,
    RelativePath sub,
    std::shared_ptr<ObjectStore> store,
    timespec checkoutTime,
    ObjectFetchContextPtr ctx) {
  // ACL state must be set before the sync fast path, which reads
  // isUnderAcl() to populate the ACL attributes.
  v.inheritAclFromAncestor(ancestorUnderAcl);
  // Sync fast path: resolve from cached state without any coroutine
  // suspension when possible (HALO-friendly — no Task allocation on
  // hit). On miss, fall back to the async path which logs at entry.
  if (auto sync = v.tryGetEntryAttributesSync(
          reqAttrs, sub, store, checkoutTime, ctx)) {
    co_return std::move(*sync);
  }
  co_await folly::coro::co_reschedule_on_current_executor;
  co_return co_await v.co_getEntryAttributes(
      reqAttrs, sub, store, checkoutTime, ctx);
}

folly::coro::movable_task<EntryAttributes> coFetchTreeEntryAttributes(
    ObjectId oid,
    mode_t mode,
    std::optional<bool> hasACL,
    std::optional<bool> ancestorUnderAcl,
    EntryAttributeFlags reqAttrs,
    RelativePath sub,
    std::shared_ptr<ObjectStore> store,
    timespec checkoutTime,
    ObjectFetchContextPtr ctx) {
  co_await folly::coro::co_reschedule_on_current_executor;
  auto t = co_await store->co_getTree(oid, ctx);
  VirtualInode v{std::move(t), mode};
  v.setHasACL(hasACL);
  v.inheritAclFromAncestor(ancestorUnderAcl);
  if (auto sync = v.tryGetEntryAttributesSync(
          reqAttrs, sub, store, checkoutTime, ctx)) {
    co_return std::move(*sync);
  }
  co_return co_await v.co_getEntryAttributes(
      reqAttrs, sub, store, checkoutTime, ctx);
}

folly::coro::movable_task<EntryAttributes> coFetchLoadedInodeEntryAttributes(
    folly::SemiFuture<InodePtr> loadFut,
    std::optional<bool> ancestorUnderAcl,
    EntryAttributeFlags reqAttrs,
    RelativePath sub,
    std::shared_ptr<ObjectStore> store,
    timespec checkoutTime,
    ObjectFetchContextPtr ctx) {
  auto inode = co_await std::move(loadFut);
  VirtualInode v{std::move(inode)};
  v.inheritAclFromAncestor(ancestorUnderAcl);
  if (auto sync = v.tryGetEntryAttributesSync(
          reqAttrs, sub, store, checkoutTime, ctx)) {
    co_return std::move(*sync);
  }
  co_return co_await v.co_getEntryAttributes(
      reqAttrs, sub, store, checkoutTime, ctx);
}

} // namespace facebook::eden
