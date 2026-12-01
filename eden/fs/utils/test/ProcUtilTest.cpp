/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#ifndef _WIN32

#include "eden/fs/utils/ProcUtil.h"

#include <filesystem>
#include <fstream>

#include <folly/FileUtil.h>
#include <folly/Portability.h>
#include <folly/testing/TestUtil.h>
#include <gtest/gtest.h>
#include "eden/common/utils/PathFuncs.h"

using namespace facebook::eden;
using namespace facebook::eden::proc_util;

TEST(procUtil, trimTest) {
  std::string tst;
  EXPECT_EQ(proc_util::trim(tst), "");

  tst = "   spaceBefore";
  EXPECT_EQ(proc_util::trim(tst), "spaceBefore");

  tst = "spaceAfter   ";
  EXPECT_EQ(proc_util::trim(tst), "spaceAfter");

  tst = " spaceBeforeAfter ";
  EXPECT_EQ(proc_util::trim(tst), "spaceBeforeAfter");

  tst = " space between ";
  EXPECT_EQ(proc_util::trim(tst), "space between");

  tst = "noSpaces";
  EXPECT_EQ(proc_util::trim(tst), "noSpaces");

  tst = " \t\n\v\f\r";
  EXPECT_EQ(proc_util::trim(tst), "");

  tst = " \t\n\v\f\rtheGoods \t\n\v\f\r";
  EXPECT_EQ(proc_util::trim(tst), "theGoods");

  tst = "start \t\n\v\f\rend";
  EXPECT_EQ(proc_util::trim(tst), "start \t\n\v\f\rend");
}

TEST(procUtil, splitTest) {
  std::string line;

  line = "key : value";
  auto kvPair = proc_util::getKeyValuePair(line, ":");
  EXPECT_EQ(kvPair.first, "key");
  EXPECT_EQ(kvPair.second, "value");

  line = "    key :  value      ";
  kvPair = proc_util::getKeyValuePair(line, ":");
  EXPECT_EQ(kvPair.first, "key");
  EXPECT_EQ(kvPair.second, "value");

  line = "extra:colon:";
  kvPair = proc_util::getKeyValuePair(line, ":");
  EXPECT_EQ(kvPair.first, "");
  EXPECT_EQ(kvPair.second, "");

  line = "noColonHere";
  kvPair = proc_util::getKeyValuePair(line, ":");
  EXPECT_EQ(kvPair.first, "");
  EXPECT_EQ(kvPair.second, "");

  line = ":value";
  kvPair = proc_util::getKeyValuePair(line, ":");
  EXPECT_EQ(kvPair.first, "");
  EXPECT_EQ(kvPair.second, "value");

  line = ":";
  kvPair = proc_util::getKeyValuePair(line, ":");
  EXPECT_EQ(kvPair.first, "");
  EXPECT_EQ(kvPair.second, "");
}

static AbsolutePath dataPath(PathComponentPiece name) {
  if (auto test_data = std::getenv("TEST_DATA")) {
    return realpath(test_data) + name;
  }

  auto thisFile = realpath(__FILE__);
  return thisFile.dirname() + "test-data"_relpath + name;
}

TEST(procUtil, readMemoryStats) {
  auto stats = readMemoryStats();
  if (!stats) {
    EXPECT_FALSE(folly::kIsLinux);
    return;
  }

  EXPECT_GT(stats->vsize, 0);
  EXPECT_GT(stats->resident, 0);
  if (folly::kIsLinux) {
    EXPECT_GT(*stats->shared, 0);
    EXPECT_GT(*stats->text, 0);
    EXPECT_GT(*stats->data, 0);
  }
  EXPECT_GE(stats->vsize, stats->resident);
  if (folly::kIsLinux) {
    EXPECT_GE(stats->vsize, stats->text);
    EXPECT_GE(stats->vsize, stats->data);
  }
}

TEST(procUtil, parseMemoryStats) {
  size_t pageSize = 4096;
  auto stats = parseStatmFile("26995 164 145 11 0 80 0\n", pageSize);
  ASSERT_TRUE(stats.has_value());
  EXPECT_EQ(pageSize * 26995, stats->vsize);
  EXPECT_EQ(pageSize * 164, stats->resident);
  EXPECT_EQ(pageSize * 145, stats->shared);
  EXPECT_EQ(pageSize * 11, stats->text);
  EXPECT_EQ(pageSize * 80, stats->data);

  stats = parseStatmFile("6418297 547249 17716 22695 0 1657632 0\n", pageSize);
  EXPECT_EQ(pageSize * 6418297, stats->vsize);
  EXPECT_EQ(pageSize * 547249, stats->resident);
  EXPECT_EQ(pageSize * 17716, stats->shared);
  EXPECT_EQ(pageSize * 22695, stats->text);
  EXPECT_EQ(pageSize * 1657632, stats->data);
}

TEST(procUtil, procStatusSomeInvalidInput) {
  EXPECT_FALSE(parseStatmFile("26995 164 145 11 0\n", 4096));
  EXPECT_FALSE(parseStatmFile("abc 547249 17716 22695 0 1657632 0\n", 4096));
  EXPECT_FALSE(
      parseStatmFile("6418297 547249 foobar 22695 0 1657632 0\n", 4096));
  EXPECT_FALSE(parseStatmFile("6418297 547249 17716", 4096));
  EXPECT_FALSE(
      parseStatmFile("6418297 -547249 17716 22695 0 1657632 0\n", 4096));
  EXPECT_FALSE(parseStatmFile("6418297 0x14 17716 22695 0 1657632 0\n", 4096));

  EXPECT_TRUE(parseStatmFile("6418297 547249 17716 22695 0 1657632 0\n", 4096));
}

TEST(procUtil, readMemoryStatsNoThrow) {
  auto stats = readStatmFile(canonicalPath("/DOES_NOT_EXIST"));
  EXPECT_FALSE(stats.has_value());
}

TEST(procUtil, procSmapsPrivateBytes) {
  auto procPath = dataPath("ProcSmapsSimple.txt"_pc);
  std::ifstream input(procPath.c_str());
  auto smapsListOfMaps = proc_util::parseProcSmaps(input);
  auto privateBytes = proc_util::calculatePrivateBytes(smapsListOfMaps).value();
  EXPECT_EQ(privateBytes, 20 * 1024);
}

TEST(procUtil, procSmapsSomeInvalidInput) {
  auto procPath = dataPath("ProcSmapsError.txt"_pc);
  auto smapsListOfMaps = proc_util::loadProcSmaps(procPath.c_str());
  auto privateBytes = proc_util::calculatePrivateBytes(smapsListOfMaps).value();
  EXPECT_EQ(privateBytes, 4096);
}

TEST(procUtil, procSmapsUnknownFormat) {
  auto procPath = dataPath("ProcSmapsUnknownFormat.txt"_pc);
  auto smapsListOfMaps = proc_util::loadProcSmaps(procPath.c_str());
  auto privateBytes = proc_util::calculatePrivateBytes(smapsListOfMaps);
  EXPECT_EQ(privateBytes, std::nullopt);
}

TEST(procUtil, noProcSmapsNoThrow) {
  std::string procPath("/DOES_NOT_EXIST");
  auto smapsListOfMaps = proc_util::loadProcSmaps(procPath);
  auto privateBytes = proc_util::calculatePrivateBytes(smapsListOfMaps).value();
  EXPECT_EQ(privateBytes, 0);
}

#ifdef __APPLE__
TEST(procUtil, calculatePrivateBytesUnavailableOnMacOS) {
  EXPECT_EQ(calculatePrivateBytes(), std::nullopt);
}
#endif

TEST(procUtil, parseProcIoFile) {
  auto stats = proc_util::parseProcIoFile(
      "rchar: 100\nwchar: 200\nsyscr: 3\nsyscw: 4\n"
      "read_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n");
  ASSERT_TRUE(stats.has_value());
  EXPECT_EQ(stats->readBytes, 4096);
  EXPECT_EQ(stats->writeBytes, 8192);

  EXPECT_EQ(proc_util::parseProcIoFile("rchar: 100\n"), std::nullopt);
}

namespace {
bool anyDevice(folly::StringPiece) {
  return true;
}
} // namespace

TEST(procUtil, parseCgroupIoStatsSumsDevices) {
  auto stats = proc_util::parseCgroupIoStats(
      "7:2 rbytes=200 wbytes=20 rios=5 wios=2 dbytes=0 dios=0\n"
      "7:1 rbytes=100 wbytes=10 rios=3 wios=1 dbytes=0 dios=0\n",
      "some avg10=0.00 avg60=0.00 avg300=0.00 total=142267\n"
      "full avg10=0.00 avg60=0.00 avg300=0.00 total=140000\n",
      anyDevice);
  EXPECT_EQ(stats.readRequests, 8);
  EXPECT_EQ(stats.writeRequests, 3);
  EXPECT_EQ(stats.readBytes, 300);
  EXPECT_EQ(stats.writeBytes, 30);
  EXPECT_EQ(stats.stallSomeUs, 142267);
  EXPECT_EQ(stats.stallFullUs, 140000);
  EXPECT_EQ(stats.devices, (std::vector<std::string>{"7:1", "7:2"}));
}

TEST(procUtil, parseCgroupIoStatsSkipsExcludedDevices) {
  // A device-mapper target over 7:2 reports the same requests again.
  auto stats = proc_util::parseCgroupIoStats(
      "7:2 rbytes=200 wbytes=20 rios=5 wios=2 dbytes=0 dios=0\n"
      "252:1 rbytes=200 wbytes=20 rios=5 wios=2 dbytes=0 dios=0\n",
      "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
      [](folly::StringPiece device) { return device == "7:2"; });
  EXPECT_EQ(stats.readRequests, 5);
  EXPECT_EQ(stats.readBytes, 200);
  EXPECT_EQ(stats.devices, std::vector<std::string>{"7:2"});
}

TEST(procUtil, parseCgroupIoStatsWithoutDevicesOrPressure) {
  // A cgroup that has done no I/O has an empty io.stat.
  auto stats = proc_util::parseCgroupIoStats(
      "", "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\n", anyDevice);
  EXPECT_EQ(stats.readRequests, 0);
  EXPECT_EQ(stats.stallSomeUs, 0);

  stats = proc_util::parseCgroupIoStats(
      "7:1 rbytes=100 wbytes=20 rios=3 wios=2\n", "", anyDevice);
  EXPECT_EQ(stats.readRequests, 3);
  EXPECT_EQ(stats.writeRequests, 2);
  EXPECT_EQ(stats.readBytes, 100);
  EXPECT_EQ(stats.writeBytes, 20);
  EXPECT_EQ(stats.stallSomeUs, std::nullopt);
  EXPECT_EQ(stats.stallFullUs, std::nullopt);
}

TEST(procUtil, parseCgroupIoStatsMissingPressureTotal) {
  auto stats = proc_util::parseCgroupIoStats(
      "0:0 rbytes=100 rios=3\n",
      "some avg10=0.00 total=invalid\nfull total=7\n",
      anyDevice);
  EXPECT_EQ(stats.readRequests, 3);
  EXPECT_EQ(stats.readBytes, 100);
  EXPECT_EQ(stats.stallSomeUs, std::nullopt);
  EXPECT_EQ(stats.stallFullUs, 7);
}

TEST(procUtil, readCgroupIoStatsWithoutPressureFile) {
  folly::test::TemporaryDirectory tmpDir;
  auto dir = canonicalPath(tmpDir.path().string());
  EXPECT_EQ(proc_util::readCgroupIoStats(dir), std::nullopt);

  // A cgroup that has done no I/O has an empty io.stat.
  ASSERT_TRUE(
      folly::writeFile(folly::StringPiece{}, (dir + "io.stat"_pc).c_str()));
  auto stats = proc_util::readCgroupIoStats(dir);
  ASSERT_TRUE(stats.has_value());
  EXPECT_EQ(stats->readRequests, 0);
  EXPECT_EQ(stats->stallSomeUs, std::nullopt);
  EXPECT_EQ(stats->stallFullUs, std::nullopt);

  ASSERT_TRUE(
      folly::writeFile(
          folly::StringPiece{"some total=42\nfull total=7\n"},
          (dir + "io.pressure"_pc).c_str()));
  stats = proc_util::readCgroupIoStats(dir);
  ASSERT_TRUE(stats.has_value());
  EXPECT_EQ(stats->stallSomeUs, 42);
  EXPECT_EQ(stats->stallFullUs, 7);
}

TEST(procUtil, readCgroupIoStatsFailsWhenADeviceCannotBeClassified) {
  folly::test::TemporaryDirectory tmpDir;
  auto dir = canonicalPath(tmpDir.path().string());
  // No block device has major number 0, so sysfs has no entry for this one.
  ASSERT_TRUE(
      folly::writeFile(
          folly::StringPiece{"0:0 rbytes=100 wbytes=20 rios=3 wios=2\n"},
          (dir + "io.stat"_pc).c_str()));
  ASSERT_TRUE(
      folly::writeFile(
          folly::StringPiece{"some total=42\nfull total=7\n"},
          (dir + "io.pressure"_pc).c_str()));
  EXPECT_EQ(proc_util::readCgroupIoStats(dir), std::nullopt);
}

TEST(procUtil, parseProcSelfCgroup) {
  EXPECT_EQ(
      proc_util::parseProcSelfCgroup(
          "0::/user.slice/user-1.slice/session-2.scope\n"),
      canonicalPath("/sys/fs/cgroup/user.slice/user-1.slice/session-2.scope"));
  EXPECT_EQ(
      proc_util::parseProcSelfCgroup("0::/\n"),
      canonicalPath("/sys/fs/cgroup"));
  // Only cgroup v1 hierarchies.
  EXPECT_EQ(
      proc_util::parseProcSelfCgroup("12:memory:/user.slice\n"), std::nullopt);
  // A cgroup outside the process's cgroup namespace.
  EXPECT_EQ(
      proc_util::parseProcSelfCgroup("0::/../edenfs.slice/edenfs@x.service\n"),
      std::nullopt);
}

TEST(procUtil, isEdenfsUnitCgroup) {
  EXPECT_TRUE(
      proc_util::isEdenfsUnitCgroup(canonicalPath(
          "/sys/fs/cgroup/user.slice/user-1.slice/user@1.service/"
          "edenfs.slice/edenfs@home-u-local-.eden.service")));
  EXPECT_FALSE(
      proc_util::isEdenfsUnitCgroup(canonicalPath(
          "/sys/fs/cgroup/user.slice/user-1.slice/user@1.service/"
          "edenfs.slice")));
  EXPECT_FALSE(proc_util::isEdenfsUnitCgroup(canonicalPath("/sys/fs/cgroup")));
}

#ifdef __linux__
TEST(procUtil, readBlockIoStatsOnLinux) {
  const auto cgroupDir = proc_util::readOwnCgroupDir();
  auto stats = proc_util::readBlockIoStats(cgroupDir);
  ASSERT_TRUE(stats.process.has_value());
  // A test process is never in an edenfs unit.
  EXPECT_EQ(proc_util::findOwnEdenfsUnitCgroup(), std::nullopt);
  // Its own cgroup has an io.stat only when the io controller is enabled for
  // it. The accounting is then readable, given that sysfs lists the block
  // devices the cgroup has used.
  if (cgroupDir &&
      std::filesystem::exists((*cgroupDir + "io.stat"_pc).c_str())) {
    EXPECT_TRUE(stats.cgroup.has_value());
  }
}
#endif

#endif
