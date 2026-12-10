/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use types::Key;
use types::Node;
use types::RepoPathBuf;

use crate::ffi::ffi::Request;

impl Request<'_> {
    pub fn key(&self) -> Key {
        match Node::from_slice(self.node) {
            Ok(node) => Key::new(RepoPathBuf::new(), node),
            Err(_) => Key::default(),
        }
    }
}
