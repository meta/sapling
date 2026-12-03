/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Notification Filter.
//!
//! Trait allowing the caller to determine if notification needs to be sent for the given payload.

use repo_update_logger::GitContentRefInfo;
use repo_update_logger::PlainBookmarkInfo;

use crate::BookmarkEventNotification;

/// Trait allowing the caller to determine if notification needs to be sent for the given payload.
pub trait NotificationFilter<T> {
    /// Check whether notification should be sent for the given payload.
    fn should_notify(&self, payload: &T) -> bool;
}

pub struct AllBookmarksFilter;

impl<T> NotificationFilter<T> for AllBookmarksFilter {
    fn should_notify(&self, _payload: &T) -> bool {
        true
    }
}

pub struct OnlyTagsFilter;

impl NotificationFilter<PlainBookmarkInfo> for OnlyTagsFilter {
    fn should_notify(&self, payload: &PlainBookmarkInfo) -> bool {
        is_tag(&payload.bookmark_name)
    }
}

/// The bookmark events one subscriber of the shared bookmark event reader receives.
#[derive(Clone, Copy, Debug)]
pub enum BookmarkEventFilter {
    /// Every bookmark move, for warm bookmark caches.
    AllBookmarks,
    /// Git tag moves, for cached bonsai tag mappings.
    OnlyTags,
}

impl NotificationFilter<BookmarkEventNotification> for BookmarkEventFilter {
    fn should_notify(&self, payload: &BookmarkEventNotification) -> bool {
        match self {
            Self::AllBookmarks => true,
            Self::OnlyTags => is_tag(&payload.bookmark_name),
        }
    }
}

fn is_tag(bookmark_name: &str) -> bool {
    bookmark_name.contains("tags/")
}

pub struct AllContentRefsFilter;

impl NotificationFilter<GitContentRefInfo> for AllContentRefsFilter {
    fn should_notify(&self, _payload: &GitContentRefInfo) -> bool {
        true
    }
}
