/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

namespace InteractiveSmartlogVSExtension.Helpers
{
    internal static class SlCommandArguments
    {
        internal static string Cat(string revision, string filename)
        {
            return $"cat -r {revision} -- \"relpath:{filename}\"";
        }

        internal static string Revert(string filename)
        {
            return $"revert -- \"relpath:{filename}\"";
        }
    }
}
