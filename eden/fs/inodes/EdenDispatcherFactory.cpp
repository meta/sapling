/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/inodes/EdenDispatcherFactory.h"

#ifndef _WIN32
#include "eden/fs/inodes/FuseDispatcherImpl.h"
#else
#include "eden/fs/inodes/PrjfsDispatcherImpl.h"
#endif

#include "eden/fs/inodes/NfsDispatcherImpl.h"

#ifdef EDEN_HAVE_FSKIT
#include "eden/fs/inodes/FSKitDispatcherImpl.h"
#endif

namespace facebook::eden {

#ifndef _WIN32
std::unique_ptr<FuseDispatcher> EdenDispatcherFactory::makeFuseDispatcher(
    EdenMount* mount) {
  return std::make_unique<FuseDispatcherImpl>(mount);
}

#else
std::unique_ptr<PrjfsDispatcher> EdenDispatcherFactory::makePrjfsDispatcher(
    EdenMount* mount) {
  return std::make_unique<PrjfsDispatcherImpl>(mount);
}
#endif

std::unique_ptr<NfsDispatcher> EdenDispatcherFactory::makeNfsDispatcher(
    EdenMount* mount) {
  return std::make_unique<NfsDispatcherImpl>(mount);
}

#ifdef EDEN_HAVE_FSKIT
std::unique_ptr<FSKitDispatcher> EdenDispatcherFactory::makeFSKitDispatcher(
    EdenMount* mount) {
  return std::make_unique<FSKitDispatcherImpl>(mount);
}
#endif

} // namespace facebook::eden
