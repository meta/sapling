/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

using InteractiveSmartlogVSExtension.Helpers;
using Microsoft.VisualStudio.TestTools.UnitTesting;

namespace InteractiveSmartlogVSExtension.Tests.Helpers
{
    [TestClass]
    public class SlCommandArgumentsTests
    {
        [DataTestMethod]
        [DataRow("ordinary.txt")]
        [DataRow("--config=ui.test=value")]
        [DataRow("--cwd=other")]
        [DataRow("-Rother")]
        [DataRow("--")]
        [DataRow("with spaces.txt")]
        [DataRow("é雪.txt")]
        [DataRow("path:target.txt")]
        [DataRow("glob:*.txt")]
        [DataRow("re:.*")]
        [DataRow("listfile:-")]
        [DataRow("listfile0:-")]
        [DataRow("set:modified()")]
        [DataRow("relpath:target.txt")]
        public void RevertTreatsFilenameAsOperand(string filename)
        {
            Assert.AreEqual($"revert -- \"relpath:{filename}\"", SlCommandArguments.Revert(filename));
        }

        [DataTestMethod]
        [DataRow("ordinary.txt")]
        [DataRow("--config=ui.test=value")]
        [DataRow("--cwd=other")]
        [DataRow("-Rother")]
        [DataRow("--")]
        [DataRow("with spaces.txt")]
        [DataRow("é雪.txt")]
        [DataRow("path:target.txt")]
        [DataRow("glob:*.txt")]
        [DataRow("re:.*")]
        [DataRow("listfile:-")]
        [DataRow("listfile0:-")]
        [DataRow("set:modified()")]
        [DataRow("relpath:target.txt")]
        public void CatTreatsFilenameAsOperand(string filename)
        {
            foreach (var revision in new[] { ".", ".^", "bottom^" })
            {
                Assert.AreEqual($"cat -r {revision} -- \"relpath:{filename}\"", SlCommandArguments.Cat(revision, filename));
            }
        }
    }
}
