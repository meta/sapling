/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once
#include <folly/Function.h>
#include <folly/Range.h>
#include <optional>
#include <stack>
#include <string>
#include <unordered_map>
#include <vector>
#include "eden/common/utils/PathFuncs.h"
#include "eden/common/utils/ProcessInfo.h"
#include "eden/common/utils/ProcessInfoCache.h"

namespace facebook::eden {

constexpr folly::StringPiece kVmRSSKey{"VmRSS"};
constexpr folly::StringPiece kKBytes{"kB"};
constexpr folly::StringPiece kLinuxProcStatusPath{"/proc/self/status"};
constexpr folly::StringPiece kLinuxProcSmapsPath{"/proc/self/smaps"};

namespace proc_util {

struct MemoryStats {
  /// Total VM Size, in bytes
  size_t vsize = 0;
  /// Resident set size, in bytes
  size_t resident = 0;
  /// Resident shared bytes (file mappings + shared memory)
  /// Only available on Linux
  std::optional<size_t> shared;
  /// text (code) bytes
  /// Only available on Linux
  std::optional<size_t> text;
  /// data + stack bytes
  /// Only available on Linux
  std::optional<size_t> data;
  /// Compressed memory in bytes
  /// Only available on macOS
  std::optional<size_t> compressed;
  /// Total memory footprint in bytes
  /// Only available on macOS
  std::optional<size_t> footprint;
};

/**
 * Read the memory stats for the current process.
 *
 * Returns std::nullopt if an error occurs reading or parsing the data.
 */
std::optional<MemoryStats> readMemoryStats();

/**
 * Calculate the private bytes used by the eden process. The calculation
 * is done by loading, parsing and summing values in /proc/self/smaps file.
 * @return memory usage in bytes on Linux, or std::nullopt on unsupported
 * platforms.
 */
std::optional<size_t> calculatePrivateBytes();

#ifndef _WIN32
/**
 * Read a /proc/<pid>/statm file and return the results as a MemoryStats object.
 *
 * Returns std::nullopt if an error occurs reading or parsing the data.
 */
std::optional<MemoryStats> readStatmFile(AbsolutePathPiece filename);

/**
 * Parse the contents of a /proc/<pid>/statm file.
 */
std::optional<MemoryStats> parseStatmFile(
    folly::StringPiece data,
    size_t pageSize);

/**
 * Trim leading and trailing delimiter characters from passed string.
 * @return the modified string.
 */
std::string& trim(std::string& str, const std::string& delim = " \t\n\v\f\r");

/**
 * Extract the key value pair form the passed line.  The delimiter
 * separates the key and value. Whitespace is trimmed from the result strings.
 * @return key/value pair or two empty strings if number of segments != 2.
 */
std::pair<std::string, std::string> getKeyValuePair(
    const std::string& line,
    const std::string& delim);

/**
 * Parse the passed stream (typically /proc/self/smaps).
 * Callers should handle io exceptions (catch std::ios_base::failure).
 * @return a list of maps for each entry.
 */
std::vector<std::unordered_map<std::string, std::string>> parseProcSmaps(
    std::istream& input);

/**
 * Load the contents of the linux proc/smaps from kLinuxProcSmapsPath.
 * It handles file operations and exceptions.  It makes use of
 * parseProcSmaps for parsing file contents.
 * @return a vector of maps with file contents or empty vector on error.
 */
std::vector<std::unordered_map<std::string, std::string>> loadProcSmaps();

/**
 * Load the contents of the linux proc/smaps file from procSmapsPath.
 * It handles file operations and exceptions.  It makes use of
 * parseProcSmaps for parsing file contents.
 * It is provided to test loadProcSmaps.
 * @return a vector of maps with file contents or empty vector on error.
 */
std::vector<std::unordered_map<std::string, std::string>> loadProcSmaps(
    folly::StringPiece procSmapsPath);

/**
 * Calculate the private byte count based on passed vector of maps.
 * Intended for use by calculatePrivateBytes().
 * @see parseProcSmaps to create the map.
 */
std::optional<size_t> calculatePrivateBytes(
    std::vector<std::unordered_map<std::string, std::string>> smapsListOfMaps);

#endif

/**
 * Block device I/O the kernel performed on behalf of this process, from
 * /proc/self/io. Reads count bytes fetched from the storage layer, including
 * page faults on mapped files and the readahead they trigger; reads served by
 * the page cache do not count. Writes count when pages are dirtied, not when
 * they are written back.
 */
struct ProcessIoStats {
  uint64_t readBytes = 0;
  uint64_t writeBytes = 0;
};

/**
 * Block device I/O and I/O stall time of a cgroup v2, from its io.stat and
 * io.pressure files. Requests and bytes are summed over the devices that have
 * no slaves in sysfs: a request through a stacked device (device mapper, LVM)
 * is accounted at every layer, so counting only the bottom one counts it once.
 */
struct CgroupIoStats {
  uint64_t readRequests = 0;
  uint64_t writeRequests = 0;
  uint64_t readBytes = 0;
  uint64_t writeBytes = 0;
  /// Total time at least one task in the cgroup was stalled on I/O, in
  /// microseconds, or std::nullopt when pressure accounting is unavailable.
  std::optional<uint64_t> stallSomeUs;
  /// Total time every non-idle task in the cgroup was stalled on I/O, in
  /// microseconds, or std::nullopt when pressure accounting is unavailable.
  std::optional<uint64_t> stallFullUs;
  /// The devices the requests and bytes are summed over, as io.stat names
  /// them ("major:minor"), sorted. io.stat lists a device from the cgroup's
  /// first I/O on it until the device goes away.
  std::vector<std::string> devices;
};

/**
 * Block I/O accounting attributable to this process: its own /proc/self/io
 * counters, and those of `cgroupDir` when given (see
 * findOwnEdenfsUnitCgroup()). Both members are std::nullopt on platforms
 * without these interfaces.
 */
struct BlockIoStats {
  std::optional<ProcessIoStats> process;
  std::optional<CgroupIoStats> cgroup;
};
BlockIoStats readBlockIoStats(const std::optional<AbsolutePath>& cgroupDir);

std::optional<ProcessIoStats> readProcessIoStats();
std::optional<ProcessIoStats> parseProcIoFile(folly::StringPiece data);

/**
 * std::nullopt when the cgroup's io.stat cannot be read, or when sysfs does
 * not say whether a device it lists is stacked on another. The stall times
 * are left unset when its io.pressure cannot be read.
 */
std::optional<CgroupIoStats> readCgroupIoStats(AbsolutePathPiece cgroupDir);
/**
 * `includeDevice` is given each io.stat line's "major:minor" and decides
 * whether that device's counters are summed.
 */
CgroupIoStats parseCgroupIoStats(
    folly::StringPiece ioStat,
    folly::StringPiece ioPressure,
    folly::FunctionRef<bool(folly::StringPiece)> includeDevice);

/**
 * The cgroup v2 directory this process belongs to, under /sys/fs/cgroup.
 * std::nullopt when the process is not in a cgroup v2 hierarchy.
 */
std::optional<AbsolutePath> readOwnCgroupDir();
/**
 * `contents` is a /proc/<pid>/cgroup file. std::nullopt as well when the
 * cgroup is outside the process's cgroup namespace, since it then has no
 * directory under /sys/fs/cgroup.
 */
std::optional<AbsolutePath> parseProcSelfCgroup(folly::StringPiece contents);

/**
 * This process's cgroup v2 directory when it is an `edenfs@<state dir>.service`
 * unit, the cgroup the EdenFS CLI starts a daemon in under systemd. That
 * cgroup holds the daemon, its privhelper and their children and nothing
 * else, so its accounting is attributable to the daemon. std::nullopt in any
 * other cgroup, and on platforms without cgroups.
 */
std::optional<AbsolutePath> findOwnEdenfsUnitCgroup();
bool isEdenfsUnitCgroup(AbsolutePathPiece cgroupDir);

/**
 * Stores a list of process IDs.
 */
using ProcessList = std::vector<pid_t>;

/**
 * Looks up the list of process IDs that have at least one open file in the
 * specified path.
 */
ProcessList readProcessIdsForPath(const AbsolutePath& path);

} // namespace proc_util
} // namespace facebook::eden
