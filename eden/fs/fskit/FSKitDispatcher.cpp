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

} // namespace facebook::eden
