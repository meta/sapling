/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/fskit/FSKitDispatcher.h"

#include "eden/fs/telemetry/EdenStats.h"

namespace facebook::eden {

FSKitDispatcher::FSKitDispatcher(EdenStatsPtr stats)
    : stats_{std::move(stats)} {}

FSKitDispatcher::~FSKitDispatcher() = default;

ImmediateFuture<std::optional<FSKitDispatcher::LookupRes>>
FSKitDispatcher::lookupIfExists(
    InodeNumber dir,
    PathComponent name,
    const ObjectFetchContextPtr& context) {
  return lookup(dir, std::move(name), context).thenValue([](LookupRes&& found) {
    return std::optional<LookupRes>{std::move(found)};
  });
}

} // namespace facebook::eden
