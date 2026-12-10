/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/utils/EdenError.h"

#include <gtest/gtest.h>

// @lint-ignore-every SPELL

using namespace facebook::eden;

TEST(EdenError, recognizeNetworkError) {
  sapling::SaplingBackingStoreError ex1{
      "Network Error: some error message",
      sapling::BackingStoreErrorKind::Network,
      28};
  auto err = newEdenError(ex1);
  EXPECT_TRUE(err.errorCode().has_value());
  EXPECT_EQ(28, err.errorCode().value());
  EXPECT_EQ(EdenErrorType::NETWORK_ERROR, err.errorType().value());
  EXPECT_NE(
      std::string::npos,
      err.message()->find("Network Error: some error message"));

  sapling::SaplingBackingStoreError ex2{
      "Network Error: some other error message",
      sapling::BackingStoreErrorKind::Network,
      std::nullopt};
  err = newEdenError(ex2);
  EXPECT_FALSE(err.errorCode().has_value());
  EXPECT_EQ(EdenErrorType::NETWORK_ERROR, err.errorType().value());
  EXPECT_NE(
      std::string::npos,
      err.message()->find("Network Error: some other error message"));
}

TEST(EdenError, credentialsErrorIsANetworkError) {
  sapling::SaplingBackingStoreError rejected{
      "certificate expired", sapling::BackingStoreErrorKind::Credentials, 56};
  auto err = newEdenError(rejected);
  EXPECT_EQ(EdenErrorType::NETWORK_ERROR, err.errorType().value());
  EXPECT_EQ(56, err.errorCode().value());

  sapling::SaplingBackingStoreError missing{
      "certificate not found",
      sapling::BackingStoreErrorKind::Credentials,
      std::nullopt};
  err = newEdenError(missing);
  EXPECT_EQ(EdenErrorType::NETWORK_ERROR, err.errorType().value());
  EXPECT_FALSE(err.errorCode().has_value());
}

TEST(EdenError, networkAndCredentialsErrorsAreRetryable) {
  auto backingStoreError = [](sapling::BackingStoreErrorKind kind) {
    return folly::make_exception_wrapper<sapling::SaplingBackingStoreError>(
        "fetch failed", kind, std::nullopt);
  };
  EXPECT_TRUE(isRetryableBackingStoreError(
      backingStoreError(sapling::BackingStoreErrorKind::Credentials)));
  EXPECT_TRUE(isRetryableBackingStoreError(
      backingStoreError(sapling::BackingStoreErrorKind::Network)));
  EXPECT_FALSE(isRetryableBackingStoreError(
      backingStoreError(sapling::BackingStoreErrorKind::Generic)));
  EXPECT_FALSE(isRetryableBackingStoreError(
      backingStoreError(sapling::BackingStoreErrorKind::IO)));
  EXPECT_FALSE(isRetryableBackingStoreError(
      folly::make_exception_wrapper<std::runtime_error>("not found")));
}

TEST(EdenError, fallbackFromSaplingBackingStoreError) {
  // SaplingBackingStoreError does not contain a network error
  sapling::SaplingBackingStoreError ex1{
      "Error: some generic error message",
      sapling::BackingStoreErrorKind::Generic,
      std::nullopt};
  auto err = newEdenError(ex1);
  EXPECT_FALSE(err.errorCode().has_value());
  EXPECT_EQ(EdenErrorType::GENERIC_ERROR, err.errorType().value());
  EXPECT_NE(
      std::string::npos,
      err.message()->find("Error: some generic error message"));
}

TEST(EdenError, saplingBackingStoreErrorInExceptionWrapper) {
  // Test SaplingBackingStoreError with network error wrapped in
  // exception_wrapper
  sapling::SaplingBackingStoreError ex1{
      "Network Error: some error message",
      sapling::BackingStoreErrorKind::Network,
      28};
  folly::exception_wrapper ew1 =
      folly::make_exception_wrapper<sapling::SaplingBackingStoreError>(ex1);
  auto err = newEdenError(ew1);

  EXPECT_TRUE(err.errorCode().has_value());
  EXPECT_EQ(28, err.errorCode().value());
  EXPECT_EQ(EdenErrorType::NETWORK_ERROR, err.errorType().value());
  EXPECT_NE(
      std::string::npos,
      err.message()->find("Network Error: some error message"));

  // Test SaplingBackingStoreError without network error wrapped in
  // exception_wrapper
  sapling::SaplingBackingStoreError ex2{
      "Error: some generic error message",
      sapling::BackingStoreErrorKind::Generic,
      std::nullopt};
  folly::exception_wrapper ew2 =
      folly::make_exception_wrapper<sapling::SaplingBackingStoreError>(ex2);
  err = newEdenError(ew2);

  EXPECT_FALSE(err.errorCode().has_value());
  EXPECT_EQ(EdenErrorType::GENERIC_ERROR, err.errorType().value());
  EXPECT_NE(
      std::string::npos,
      err.message()->find("Error: some generic error message"));
}
