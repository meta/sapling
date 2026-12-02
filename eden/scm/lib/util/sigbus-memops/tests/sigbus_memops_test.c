/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#ifndef _GNU_SOURCE
#define _GNU_SOURCE
#endif

#include "sigbus_memops.h"

#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef _WIN32
bool sigbus_test_raise_in_page_error(void);
#endif
#ifndef _WIN32
#include <sys/mman.h>
#if defined(__APPLE__) && defined(__MACH__)
#include <sys/ucontext.h>
#else
#include <ucontext.h>
#endif
#include <unistd.h>
#endif

#define CHECK(expression)                                 \
  do {                                                    \
    if (!(expression)) {                                  \
      fprintf(stderr, "check failed: %s\n", #expression); \
      exit(1);                                            \
    }                                                     \
  } while (0)

#ifndef _WIN32
struct signal_state {
  volatile sig_atomic_t expect_unhandled;
  volatile sig_atomic_t saw_unhandled;
};

// The signal handler and test body can only communicate through global state.
static struct signal_state
    signal_state; // NOLINT(facebook-avoid-non-const-global-variables)

static void on_unhandled_sigbus(int signo, siginfo_t* info, void* context) {
  (void)info;
  (void)context;
  if (signal_state.expect_unhandled) {
    signal_state.saw_unhandled = 1;
    return;
  }

  _exit(128 + signo);
}

static int test_sig_ign(void) {
  struct sigaction ignored_action = {0};
  struct sigaction original_action;
  ignored_action.sa_handler = SIG_IGN;
  CHECK(sigemptyset(&ignored_action.sa_mask) == 0);
  CHECK(sigaction(SIGBUS, &ignored_action, &original_action) == 0);
  CHECK(sigbus_install_handler() == 0);

  CHECK(raise(SIGBUS) == 0);

  struct sigaction installed_action;
  CHECK(sigaction(SIGBUS, NULL, &installed_action) == 0);
  CHECK(installed_action.sa_handler == SIG_IGN);
  CHECK(sigaction(SIGBUS, &original_action, NULL) == 0);
  return 0;
}
#endif

int main(int argc, char** argv) {
#ifndef _WIN32
  if (argc == 2 && strcmp(argv[1], "--sig-ign") == 0) {
    return test_sig_ign();
  }
#else
  (void)argc;
  (void)argv;
#endif

  if (!sigbus_is_protected()) {
    return 0;
  }

  const char high[] = {(char)0x80, '\0'};
  const char low[] = {(char)0x7f, '\0'};
  int signedness_comparison;
  CHECK(sigbus_try_strcmp(high, low, &signedness_comparison));
  CHECK(signedness_comparison == 1);

#ifdef _WIN32
  uint8_t source[32];
  uint8_t destination[sizeof(source)] = {0};
  for (size_t i = 0; i < sizeof(source); ++i) {
    source[i] = (uint8_t)(0x80 + i);
  }

  CHECK(sigbus_try_memcpy(destination, source, sizeof(source)));
  CHECK(memcmp(destination, source, sizeof(source)) == 0);
  int comparison = 42;
  CHECK(sigbus_try_memcmp(source, destination, sizeof(source), &comparison));
  CHECK(comparison == 0);
  --destination[sizeof(destination) - 1];
  CHECK(sigbus_try_memcmp(source, destination, sizeof(source), &comparison));
  CHECK(comparison == 1);
  CHECK(sigbus_try_memcmp(destination, source, sizeof(source), &comparison));
  CHECK(comparison == -1);
  CHECK(sigbus_try_memcmp(NULL, NULL, 0, &comparison));
  CHECK(comparison == 0);
  CHECK(sigbus_try_strcmp("apple", "apple", &comparison));
  CHECK(comparison == 0);
  CHECK(sigbus_try_strcmp("apple", "apricot", &comparison));
  CHECK(comparison == -1);
  CHECK(sigbus_try_strcmp("apricot", "apple", &comparison));
  CHECK(comparison == 1);
  CHECK(sigbus_try_read(destination, sizeof(destination)));
  CHECK(sigbus_try_read(NULL, 0));
  uint64_t slot = 0;
  CHECK(sigbus_try_store_u64(&slot, 0x1122334455667788ull));
  CHECK(slot == 0x1122334455667788ull);
  CHECK(sigbus_test_raise_in_page_error());
  return 0;
#else

  long page_size_long = sysconf(_SC_PAGESIZE);
  CHECK(page_size_long > 0);
  size_t page_size = (size_t)page_size_long;

  char path[] = "/tmp/sigbus-memops.XXXXXX";
  int fd = mkstemp(path);
  CHECK(fd >= 0);
  CHECK(unlink(path) == 0);
  CHECK(ftruncate(fd, (off_t)page_size) == 0);

  uint8_t* mapping =
      mmap(NULL, 2 * page_size, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
  if (mapping == MAP_FAILED || mapping == NULL) {
    return 1;
  }

  struct sigaction action = {0};
  struct sigaction old_action;
  action.sa_sigaction = on_unhandled_sigbus;
  action.sa_flags = SA_SIGINFO;
  CHECK(sigemptyset(&action.sa_mask) == 0);
  CHECK(sigaction(SIGBUS, &action, &old_action) == 0);
  CHECK(sigbus_install_handler() == 0);

#ifdef BUS_MCEERR_AO
  siginfo_t asynchronous_mce = {.si_code = BUS_MCEERR_AO};
  ucontext_t synthetic_context = {0};
  CHECK(!sigbus_try_handle(SIGBUS, &asynchronous_mce, &synthetic_context));
#endif

#ifdef BUS_ADRERR
  siginfo_t address_error = {.si_code = BUS_ADRERR};
  ucontext_t address_error_context = {0};
#if defined(__APPLE__) && defined(__MACH__)
  _STRUCT_MCONTEXT address_error_machine_context = {0};
  address_error_context.uc_mcontext = &address_error_machine_context;
#endif
  sigbus_set_retry_budget(3);
  CHECK(!sigbus_try_handle(SIGSEGV, &address_error, &address_error_context));
#ifdef BUS_ADRALN
  address_error.si_code = BUS_ADRALN;
  CHECK(!sigbus_try_handle(SIGBUS, &address_error, &address_error_context));
  address_error.si_code = BUS_ADRERR;
#endif
  CHECK(sigbus_try_handle(SIGBUS, &address_error, &address_error_context));
  CHECK(sigbus_try_handle(SIGBUS, &address_error, &address_error_context));
  CHECK(sigbus_try_handle(SIGBUS, &address_error, &address_error_context));
  CHECK(!sigbus_try_handle(SIGBUS, &address_error, &address_error_context));
#endif

  signal_state.expect_unhandled = 1;
  CHECK(raise(SIGBUS) == 0);
  CHECK(signal_state.saw_unhandled == 1);
  signal_state.saw_unhandled = 0;
  CHECK(raise(SIGBUS) == 0);
  CHECK(signal_state.saw_unhandled == 1);
  signal_state.expect_unhandled = 0;

  uint8_t source[32];
  for (size_t i = 0; i < sizeof(source); ++i) {
    source[i] = (uint8_t)(0x80 + i);
  }

  CHECK(sigbus_try_memcpy(mapping, source, sizeof(source)));
  CHECK(memcmp(mapping, source, sizeof(source)) == 0);
  int comparison = 42;
  CHECK(sigbus_try_memcmp(mapping, source, sizeof(source), &comparison));
  CHECK(comparison == 0);
  --mapping[sizeof(source) - 1];
  CHECK(sigbus_try_memcmp(mapping, source, sizeof(source), &comparison));
  CHECK(comparison == -1);
  CHECK(sigbus_try_memcmp(source, mapping, sizeof(source), &comparison));
  CHECK(comparison == 1);
  CHECK(sigbus_try_memcmp(NULL, NULL, 0, &comparison));
  CHECK(comparison == 0);
  CHECK(sigbus_try_strcmp("apple", "apple", &comparison));
  CHECK(comparison == 0);
  CHECK(sigbus_try_strcmp("apple", "apricot", &comparison));
  CHECK(comparison == -1);
  CHECK(sigbus_try_strcmp("apricot", "apple", &comparison));
  CHECK(comparison == 1);
  ++mapping[sizeof(source) - 1];
  CHECK(sigbus_try_read(mapping, sizeof(source)));
  CHECK(sigbus_try_read(NULL, 0));

  uint8_t* crossing = mapping + page_size - 8;
  CHECK(!sigbus_try_memcpy(crossing, source, 16));
  CHECK(memcmp(crossing, source, 8) == 0);
  comparison = 42;
  CHECK(!sigbus_try_memcmp(crossing, source, 16, &comparison));
  CHECK(comparison == 42);

  uint8_t source_fault_destination = 0;
  CHECK(!sigbus_try_memcpy(&source_fault_destination, mapping + page_size, 1));
  CHECK(!sigbus_try_memcmp(mapping + page_size, source, 1, &comparison));
  CHECK(comparison == 42);
  CHECK(!sigbus_try_memcmp(source, mapping + page_size, 1, &comparison));
  CHECK(comparison == 42);
  memset(mapping, 'a', page_size);
  char* terminated = malloc(page_size + 1);
  CHECK(terminated != NULL);
  memset(terminated, 'a', page_size);
  terminated[page_size] = '\0';
  CHECK(!sigbus_try_strcmp((char*)mapping, terminated, &comparison));
  CHECK(comparison == 42);
  CHECK(!sigbus_try_strcmp(terminated, (char*)mapping, &comparison));
  CHECK(comparison == 42);
  free(terminated);
  CHECK(!sigbus_try_read(mapping + page_size, 1));
  CHECK(!sigbus_try_read(mapping + page_size - 8, 16));

  const uint64_t stored = 0x1122334455667788ull;
  CHECK(sigbus_try_store_u64(mapping + page_size - 8, stored));
  CHECK(memcmp(mapping + page_size - 8, &stored, sizeof(stored)) == 0);
  CHECK(!sigbus_try_store_u64(mapping + page_size, stored));

  CHECK(sigaction(SIGBUS, &old_action, NULL) == 0);
  CHECK(munmap(mapping, 2 * page_size) == 0);
  CHECK(close(fd) == 0);
  return 0;
#endif
}
