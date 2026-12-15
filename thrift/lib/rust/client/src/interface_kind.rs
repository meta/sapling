/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InterfaceKind {
    #[default]
    User,
    Debugging,
    Monitoring,
    Profiling,
}

impl InterfaceKind {
    pub(crate) fn to_wire(self) -> rpc_metadata::InterfaceKind {
        match self {
            InterfaceKind::User => rpc_metadata::InterfaceKind::USER,
            InterfaceKind::Debugging => rpc_metadata::InterfaceKind::DEBUGGING,
            InterfaceKind::Monitoring => rpc_metadata::InterfaceKind::MONITORING,
            InterfaceKind::Profiling => rpc_metadata::InterfaceKind::PROFILING,
        }
    }
}
