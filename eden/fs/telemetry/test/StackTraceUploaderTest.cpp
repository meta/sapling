/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/telemetry/StackTraceUploader.h"

#include <algorithm>
#include <chrono>

#include <gtest/gtest.h>

#include "eden/fs/telemetry/test/CapturingXplatLogger.h"

namespace facebook::eden {

TEST(StackTraceUploaderTest, generateKeyAndUrlFormat) {
  auto key = StackTraceUploader::generateKey();
  // Key format: "flat/" + 32 hex characters
  EXPECT_EQ(key.substr(0, 5), "flat/");
  auto rest = key.substr(5);
  EXPECT_EQ(rest.size(), 32);
  EXPECT_TRUE(std::all_of(rest.begin(), rest.end(), ::isxdigit))
      << "Expected hex string, got: " << rest;

  // URL should embed the bucket name and the generated key
  auto url = StackTraceUploader::keyToUrl(key);
  EXPECT_EQ(url, "manifold://edenfs-errors-stacktraces/" + key);
}

TEST(StackTraceUploaderTest, generateKeyIsUnique) {
  auto key1 = StackTraceUploader::generateKey();
  auto key2 = StackTraceUploader::generateKey();
  EXPECT_NE(key1, key2);
}

TEST(
    StackTraceUploaderTest,
    scribeUploadPreservesPayloadAndReturnsMatchingUrl) {
  CapturingXplatLogger logger;
  const std::string payload =
      std::string{"Stack trace:\nframe α\n雪 ☃\n"} + '\0' + "\xf4\x8f\xbf\xbf";
  const auto before = std::chrono::duration_cast<std::chrono::seconds>(
                          std::chrono::system_clock::now().time_since_epoch())
                          .count();

  const auto url = StackTraceUploader::uploadViaScribe(payload, logger);

  const auto after = std::chrono::duration_cast<std::chrono::seconds>(
                         std::chrono::system_clock::now().time_since_epoch())
                         .count();
  ASSERT_EQ(logger.events().size(), 1);
  const auto& logged = logger.events().front();
  EXPECT_EQ(logged.category, "scm_diagnostic_blobs");
  const auto& strings = logged.event.getStringMap();
  const auto& key = strings.at("key");
  EXPECT_EQ(url, "manifold://edenfs-errors-stacktraces/" + key);
  EXPECT_EQ(key.substr(0, 5), "flat/");
  EXPECT_EQ(key.size(), 37);
  const DynamicEvent::StringMap expected{
      {"bucket", "edenfs-errors-stacktraces"},
      {"key", key},
      {"payload", payload}};
  EXPECT_EQ(strings, expected);
  EXPECT_EQ(logged.event.getIntMap().size(), 1);
  EXPECT_GE(logged.event.getIntMap().at("created_at"), before);
  EXPECT_LE(logged.event.getIntMap().at("created_at"), after);
}

TEST(StackTraceUploaderTest, scribeUploadEnforcesUtf8ByteLimit) {
  CapturingXplatLogger logger;
  std::string payload(StackTraceUploader::kMaxPayloadBytes - 2, 'x');
  payload += "é";
  const auto url = StackTraceUploader::uploadViaScribe(payload, logger);
  ASSERT_EQ(logger.events().size(), 1);
  EXPECT_EQ(
      logger.events().front().event.getStringMap().at("payload"), payload);
  EXPECT_EQ(
      url,
      StackTraceUploader::keyToUrl(
          logger.events().front().event.getStringMap().at("key")));

  payload += '\n';
  EXPECT_EQ(
      StackTraceUploader::uploadViaScribe(payload, logger),
      "Upload skipped: stack trace exceeds 20 MiB");
  EXPECT_EQ(logger.events().size(), 1);
}

TEST(StackTraceUploaderTest, rejectsInvalidUtf8InsteadOfChangingPayload) {
  for (const auto* payload :
       {"frame\n\xff", "\xed\xa0\x80", "\xf4\x90\x80\x80"}) {
    CapturingXplatLogger logger;
    EXPECT_EQ(
        StackTraceUploader::uploadViaScribe(payload, logger),
        "Upload skipped: stack trace is not UTF-8");
    EXPECT_TRUE(logger.events().empty());
  }
}

} // namespace facebook::eden
