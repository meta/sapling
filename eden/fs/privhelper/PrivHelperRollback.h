/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

namespace facebook::eden {

constexpr const char* kDisablePrivHelperHardeningPath{
    "/etc/eden/disable_privhelper_hardening"};

/**
 * Check the root-controlled rollback marker and Linux syscall availability.
 * Automatic fallback requires a missing faccessat2 syscall. Detected seccomp or
 * no_new_privs, and unavailable process-state checks, suppress that fallback.
 * The marker restores legacy mount operations, cleanup, and request validation.
 * On Linux, it also controls whether a root launch drops its real IDs to the
 * served owner. Non-root callers always use their real UID and GID as owner
 * IDs. FUSE/NFS mount creation retains nodev and nosuid. The marker
 * intentionally disables other security checks; failed mount operations never
 * enable rollback. Stop EdenFS and wait for its helper to exit before changing
 * the marker, then start EdenFS again. Changing the marker does not update
 * existing mounts or helper credentials.
 */
bool disablePrivHelperHardening();

} // namespace facebook::eden
