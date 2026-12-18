/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/service/HeartbeatManager.h"

#include <fcntl.h>
#include <chrono>
#include <filesystem>
#include <fstream>
#include <sstream>

#include <folly/Conv.h>
#include <folly/FileUtil.h>
#include <folly/Range.h>
#include <folly/logging/xlog.h>

#ifdef __APPLE__
#include <sys/sysctl.h>
#include <sys/time.h>
#include <unistd.h>
#endif

#include "eden/common/utils/FileUtils.h"
#include "eden/common/utils/SpawnedProcess.h"
#include "eden/common/utils/UserInfo.h"
#include "eden/fs/telemetry/EdenFsEventsLogger.h"
#include "eden/fs/telemetry/LogEvent.h"

using std::optional;
using std::string;
using std::unique_ptr;

namespace facebook::eden {

namespace {

constexpr const char* kDaemonExitSignalFileName = "daemon_exit_signal";

#ifdef __APPLE__
time_t getBootTimeSysctl() {
  struct timeval boottime;
  size_t size = sizeof(boottime);
  int mib[2] = {CTL_KERN, KERN_BOOTTIME};
  if (sysctl(mib, 2, &boottime, &size, nullptr, 0) < 0) {
    // It cannot find the last system boot time, just return -1
    return -1;
  }
  return boottime.tv_sec;
}
#elif defined(__linux__)
constexpr std::string_view kSystemdLingerDir = "/var/lib/systemd/linger";

std::optional<bool> currentUserHasSystemdLinger() {
  try {
    return hasSystemdLinger(
        canonicalPath(kSystemdLingerDir), UserInfo::lookup().getUsername());
  } catch (const std::exception& ex) {
    XLOGF(WARN, "Failed to check systemd linger: {}", ex.what());
    return std::nullopt;
  }
}

time_t getBootTimeProcStat() {
  std::ifstream procStat("/proc/stat");
  if (!procStat.is_open()) {
    return -1;
  }
  std::string line;
  while (std::getline(procStat, line)) {
    if (line.starts_with("btime ")) {
      try {
        return folly::to<time_t>(line.substr(6));
      } catch (const std::exception&) {
        return -1;
      }
    }
  }
  return -1;
}
#endif

} // namespace

#ifdef __linux__
std::optional<bool> hasSystemdLinger(
    AbsolutePathPiece lingerDir,
    std::string_view username) {
  if (username.empty()) {
    return std::nullopt;
  }
  auto lingerFile = (lingerDir + PathComponentPiece{username}).asString();
  std::error_code ec;
  auto exists = std::filesystem::exists(lingerFile, ec);
  if (ec) {
    // exists() returns false when the stat fails, not only when the file is
    // missing. Report unknown rather than no linger.
    XLOGF(
        WARN,
        "Failed to check systemd linger file {}: {}",
        lingerFile,
        ec.message());
    return std::nullopt;
  }
  return exists;
}
#endif

HeartbeatManager::HeartbeatManager(
    const EdenStateDir& edenDir,
    std::shared_ptr<EdenFsEventsLogger> edenFsEventsLogger)
    : edenDir_(edenDir),
      edenFsEventsLogger_(std::move(edenFsEventsLogger)),
      heartbeatFilePath_(
          edenDir_.getPath() + PathComponentPiece{getHeartbeatFileName()}),
      heartbeatFilePathString_(heartbeatFilePath_.c_str()),
      daemonExitSignalFilePath_(
          edenDir_.getPath() + PathComponentPiece{kDaemonExitSignalFileName}),
      daemonExitSignalFilePathString_(daemonExitSignalFilePath_.c_str()) {}

void HeartbeatManager::createOrUpdateHeartbeatFile() {
#ifndef _WIN32
  // Create the heartbeat file and write the current timestamp to it
  auto now = std::chrono::system_clock::now();
  auto now_c = std::chrono::system_clock::to_time_t(now);
  std::string now_str = std::to_string(now_c);
  auto result =
      writeFileAtomic(heartbeatFilePath_, folly::StringPiece(now_str));
  if (result.hasException()) {
    XLOGF(
        ERR,
        "Failed to create or update heartbeat flag file: {}",
        result.exception().what());
  }
#endif
}

void HeartbeatManager::removeHeartbeatFile() {
#ifndef _WIN32
  const int rc = unlink(heartbeatFilePathString_.c_str());
  if (rc != 0 && errno != ENOENT) {
    XLOGF(ERR, "Failed to remove eden heartbeat file: {}", errno);
  }
  removeDaemonExitSignalFile();
#endif
}

bool HeartbeatManager::checkForPreviousHeartbeat(
    bool takeover,
    const std::optional<std::string>& oldEdenHeartbeatFileNameStr,
    bool logMemoryPressure,
    folly::Executor* threadPool) {
#ifdef _WIN32
  (void)threadPool;
  return false;
#else
  bool silentExitDetected = false;
  folly::StringPiece heartbeatFileNamePrefix =
      edenDir_.getHeartbeatFileNamePrefix();
  std::string edenHeartbeatPathFileNameStr = getHeartbeatFileName();

  // Check if the previous eden has crashed
  for (const auto& entry :
       std::filesystem::directory_iterator(edenDir_.getPath().asString())) {
    if (entry.is_regular_file() &&
        entry.path().filename().string().starts_with(
            heartbeatFileNamePrefix.toString())) {
      if (oldEdenHeartbeatFileNameStr.has_value() && takeover &&
          entry.path().filename().string() ==
              oldEdenHeartbeatFileNameStr.value()) {
        // We have a heartbeat file from the previous eden. But it is
        // not a crash because eden is taking over the previous eden
        // during graceful restart. This heartbeat file will be
        // deleted when the previous eden cleanups.
        continue;
      } else if (
          entry.path().filename().string() == edenHeartbeatPathFileNameStr) {
        // We have a heartbeat file but it is from the current eden.
        // It could happen during graceful restart when takeover fail
        // and it fallback to the previous eden. We should not delete
        // the heartbeat file in this case.
        continue;
      } else {
        // Read the latest timestamp from the heartbeat file
        std::string latestDaemonHeartbeatStr;
        uint64_t latestDaemonHeartbeat = 0;
        uint8_t daemon_exit_signal = 0;
        if (folly::readFile(
                entry.path().string().c_str(), latestDaemonHeartbeatStr)) {
          if (auto parsedHeartbeat =
                  folly::tryTo<uint64_t>(latestDaemonHeartbeatStr)) {
            latestDaemonHeartbeat = parsedHeartbeat.value();
          } else {
            XLOGF(
                WARN,
                "Heartbeat file {} holds no timestamp: '{}'",
                entry.path().string(),
                latestDaemonHeartbeatStr);
          }
        }
        // read the exit signal from daemon_exit_signal file if it
        // exists
        daemon_exit_signal = readDaemonExitSignal();

        std::optional<bool> hasLinger = std::nullopt;
#ifdef __APPLE__
        time_t bootTime = getBootTimeSysctl();
#elif defined(__linux__)
        time_t bootTime = getBootTimeProcStat();
        // Checked now, at the next start: a SIGKILLed daemon runs no code at
        // its exit. See SilentDaemonExit::has_linger.
        hasLinger = currentUserHasSystemdLinger();
#else
        time_t bootTime = 0;
#endif
        // Remove the heartbeat file for clean up
        std::remove(entry.path().string().c_str());
        if (silentExitDetected) {
          // We have already detected a silent exit. No need to log
          // the event again. Only remove the heartbeat file and continue
          continue;
        }
        // Log the event to Scuba
        // Run the time-consuming operation in the background
        auto future = folly::makeSemiFuture().deferValue([self =
                                                              shared_from_this(),
                                                          latestDaemonHeartbeat,
                                                          daemon_exit_signal,
                                                          bootTime,
                                                          hasLinger,
                                                          logMemoryPressure](
                                                             auto&&) {
          std::optional<bool> maybeMemoryPressure = std::nullopt;
          std::string systemLogCheckErrorStr;
          if (logMemoryPressure) {
            auto isMemoryPressure =
                self->isMemoryPressureInSystemLog(latestDaemonHeartbeat);
            if (!isMemoryPressure.hasException()) {
              maybeMemoryPressure = isMemoryPressure.value();
            } else {
              systemLogCheckErrorStr =
                  isMemoryPressure.exception().what().toStdString();
              XLOGF(
                  WARN,
                  "Failed to check memory pressure in system log: {}",
                  systemLogCheckErrorStr);
            }
          }
          XLOGF(
              ERR,
              "ERROR: The previous edenFS daemon exited silently with signal {} and memory pressure was {}",
              daemon_exit_signal == 0 ? "Unknown"
                                      : std::to_string(daemon_exit_signal),
              maybeMemoryPressure.has_value()
                  ? (maybeMemoryPressure.value() ? "true" : "false")
                  : "unknown");
          std::optional<uint64_t> downtime = std::nullopt;
          if (latestDaemonHeartbeat > 0) {
            uint64_t now = static_cast<uint64_t>(std::time(nullptr));
            downtime = now - latestDaemonHeartbeat;
          }
          self->edenFsEventsLogger_->logEvent(
              SilentDaemonExit{
                  latestDaemonHeartbeat,
                  daemon_exit_signal,
                  static_cast<uint64_t>(bootTime),
                  maybeMemoryPressure,
                  systemLogCheckErrorStr,
                  downtime,
                  hasLinger});
        });
        folly::futures::detachOn(threadPool, std::move(future));
        // Remove any existing daemon exit signal file to clean up
        // signals for the new edenFS daemon
        removeDaemonExitSignalFile();
        silentExitDetected = true;
      }
    }
  }

  return silentExitDetected;
#endif
}

#ifndef _WIN32
void HeartbeatManager::createDaemonExitSignalFile(int signal) {
  // Create the daemon exit signal file and write the signal to it
  // createDaemonExitSignalFile() should be an async-signal-safe function.
  // It get called from signal handlers. Full rules:
  // https://man7.org/linux/man-pages/man7/signal-safety.7.html
  int fileno = open(
      daemonExitSignalFilePathString_.c_str(),
      O_WRONLY | O_CREAT | O_TRUNC,
      0644);
  if (fileno == -1) {
    return;
  }
  char buf[10];
  int str_len = intToStrSafe(signal, buf, sizeof(buf));
  write(fileno, buf, str_len);
  close(fileno);
}

void HeartbeatManager::removeDaemonExitSignalFile() {
  // Remove the daemon exit signal file if it exists
  const int rc = unlink(daemonExitSignalFilePathString_.c_str());
  if (rc != 0 && errno != ENOENT) {
    XLOGF(ERR, "Failed to remove daemon exit signal file: {}", errno);
  }
}
#endif

int HeartbeatManager::readDaemonExitSignal() {
#ifdef _WIN32
  return 0;
#else
  // Read the signal from the daemon exit signal file
  std::string signalStr;
  if (folly::readFile(daemonExitSignalFilePathString_.c_str(), signalStr)) {
    // Optionally trim whitespace/newlines
    folly::trimWhitespace(signalStr);
    try {
      return folly::to<uint8_t>(signalStr);
    } catch (const std::exception&) {
      return 0;
    }
  }
  // File does not exist or is empty, return 0
  return 0;
#endif
}

std::string HeartbeatManager::getHeartbeatFileName() const {
  const auto pidContents = folly::to<std::string>(getpid());
  return edenDir_.getHeartbeatFileNamePrefix().toString() + pidContents;
}

#ifndef _WIN32
// Helper function to convert UNIX timestamp to "YYYY-MM-DD HH:MM:SS"
std::string HeartbeatManager::timestampToDateTimeString(uint64_t timestamp) {
  std::time_t t = static_cast<std::time_t>(timestamp);
  std::tm tm_val;
  localtime_r(&t, &tm_val);
  return fmt::format(
      "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
      tm_val.tm_year + 1900,
      tm_val.tm_mon + 1,
      tm_val.tm_mday,
      tm_val.tm_hour,
      tm_val.tm_min,
      tm_val.tm_sec);
}
folly::Try<bool> HeartbeatManager::isMemoryPressureInSystemLog(
    uint64_t latestDaemonHeartbeat) {
  try {
    std::string startDateTime =
        timestampToDateTimeString(latestDaemonHeartbeat);

#ifdef __APPLE__
    std::time_t now = std::time(nullptr);
    std::string endDateTime =
        timestampToDateTimeString(static_cast<uint64_t>(now));
    // Construct "log show" command
    std::vector<std::string> cmd = {
        "/usr/bin/log",
        "show",
        "--info",
        "--debug",
        "--start",
        startDateTime,
        "--end",
        endDateTime,
        "--predicate",
        "eventMessage CONTAINS \"largest compressed process edenfs\""};
#else
    // Construct "dmesg" command
    std::vector<std::string> cmd = {"/usr/bin/dmesg", "--since", startDateTime};
#endif
    // Run the command using SpawnedProcess
    SpawnedProcess::Options opts;
    opts.pipeStdout();
    opts.pipeStderr();
    auto proc = SpawnedProcess(cmd, std::move(opts));
    std::string output = proc.communicate().first;
    proc.waitTimeout(std::chrono::seconds(10));

#ifdef __APPLE__
    bool found = output.find("killing largest compressed process edenfs") !=
        std::string::npos;
#else
    // Check each line for OOM kills of edenfs processes.
    // We check per-line to avoid false positives from unrelated processes.
    bool found = false;
    std::istringstream stream(output);
    std::string line;
    while (std::getline(stream, line)) {
      std::string lower = line;
      folly::toLowerAscii(lower);
      if ((lower.find("oom") != std::string::npos ||
           lower.find("out of memory") != std::string::npos) &&
          lower.find("killed process") != std::string::npos &&
          (lower.find("(edenfs)") != std::string::npos ||
           lower.find("(edenfs_privhelp)") != std::string::npos)) {
        found = true;
        break;
      }
    }
#endif
    return folly::Try<bool>(found);

  } catch (const std::exception& e) {
    return folly::Try<bool>(e);
  }
}

#endif

// Convert integer to string in a signal-safe way (simple itoa)
// return the length of the string
int HeartbeatManager::intToStrSafe(int val, char* buf, size_t buf_size) {
  if (buf_size == 0) {
    return 0;
  }
  size_t i = buf_size - 1;
  buf[i] = '\0';
  i--;
  unsigned int v;
  bool negative = false;
  if (val < 0) {
    negative = true;
    v = -val;
  } else {
    v = val;
  }
  if (v == 0) {
    buf[i--] = '0';
  } else {
    while (v > 0 && i > 0) {
      buf[i--] = '0' + (v % 10);
      v /= 10;
    }
  }
  if (negative && i > 0) {
    buf[i--] = '-';
  }
  // Shift string to start of buffer
  size_t start = i + 1;
  int j = 0;
  while (buf[start] != '\0') {
    buf[j++] = buf[start++];
  }
  buf[j] = '\0';
  return j;
}

} // namespace facebook::eden
