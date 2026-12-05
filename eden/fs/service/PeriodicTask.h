/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <chrono>
#include <string>
#include <string_view>

#include <folly/io/async/HHWheelTimer.h>

namespace folly {
class EventBase;
}

namespace {
constexpr auto kSlowTaskLimit = std::chrono::milliseconds(50);
}

namespace facebook::eden {

/**
 * A helper class for implementing periodic tasks that should be run by
 * EdenServer.
 *
 * Tasks will run on the main EventBase thread.  As a result tasks should
 * complete relatively quickly.  If a task needs to perform an expensive
 * operation it should schedule it in a separate executor.
 */
class PeriodicTask : private folly::HHWheelTimer::Callback {
 public:
  // This should match the duration used by folly::HHWheelTimer.
  // Unfortunately HHWheelTimer does not expose this as a class member.
  using Duration = std::chrono::milliseconds;

  enum class InitialDelay { Fixed, SplayAfterInterval, SplayWithinInterval };

  PeriodicTask(folly::EventBase* evb, std::string name);

  const std::string& getName() const {
    return name_;
  }

  /**
   * Get the interval on which this task is scheduled.
   *
   * This function should only be called from the EdenServer's main event base
   * thread.
   */
  Duration getInterval() const {
    return interval_;
  }

  /**
   * Update the interval at which the PeriodicTask runs.
   *
   * If interval is 0 or negative the task will be stopped, otherwise the task
   * will be scheduled to run at the specified interval.
   *
   * The task is considered to be slow if they exceed the runDurationThreshold.
   * Task slowness is tracked purely for reporting purposes.
   *
   * When starting a stopped task, the default adds up to one interval of
   * jitter after the first interval. SplayWithinInterval instead places the
   * first tick inside the first interval. Neither policy changes later ticks.
   */
  void updateInterval(
      Duration interval,
      std::chrono::milliseconds runDurationThreshold = kSlowTaskLimit,
      InitialDelay first = InitialDelay::SplayAfterInterval);

  Duration getTimeRemaining() const {
    return folly::HHWheelTimer::Callback::getTimeRemaining();
  }

 protected:
  /**
   * Subclasses should implement runTask()
   */
  virtual void runTask() = 0;

 private:
  /**
   * Implementation of the HHWheelTimer::Callback interface.
   */
  void timeoutExpired() noexcept override final;

  /**
   * The timer is being torn down (EventBase destruction): never run the task
   * from teardown, and do not re-arm on the dying timer. The default
   * implementation runs timeoutExpired(), which would execute runTask() and
   * then reschedule() onto the timer being destroyed, leaving wheel_
   * pointing at freed memory for a later destruction to touch. Direct
   * cancelTimeout() never invokes this, so no live-timer path changes.
   */
  void callbackCanceled() noexcept override final {}

  void reschedule();

  folly::EventBase* const evb_;
  std::string const name_;

  /*
   * PeriodicTask objects are only ever used from the EdenServer's main
   * EventBase thread.  Therefore we do not need synchronization for accessing
   * the mutable member variables.
   */

  /**
   * How frequently this PeriodicTask should be scheduled.
   */
  Duration interval_;

  /**
   * The number of times this task has run slowly.
   * This is tracked purely for reporting purposes.
   */
  size_t slowCount_{0};

  /**
   * Threshold of task run duration to mark it as slow.
   */
  std::chrono::milliseconds runDurationThreshold_{kSlowTaskLimit};

  /**
   * running_ is set to true while runTask() is running.
   */
  bool running_{false};
};

} // namespace facebook::eden
