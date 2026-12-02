/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#include "sigbus_memops.h"
#include "sigbus_memops_config.h"

#include <stdint.h> // @manual

#if SIGBUS_MEMOPS_HAS_PROTECTION && !SIGBUS_MEMOPS_WINDOWS_SEH

// The inline assembly defines process-wide fault and recovery symbols, so the
// compiler must not make additional copies of these functions. Clang's
// optnone and GCC's noipa/noclone disable interprocedural cloning. Recovery
// leaves the asm normally so any compiler-generated epilogue is honored.
#if defined(__clang__)
#define SIGBUS_MEMOPS_NOINLINE __attribute__((noinline, optnone))
#elif __GNUC__ >= 9
#define SIGBUS_MEMOPS_NOINLINE __attribute__((noipa))
#else
#define SIGBUS_MEMOPS_NOINLINE __attribute__((noinline, noclone))
#endif

#if SIGBUS_MEMOPS_ARCH_X86_64

SIGBUS_MEMOPS_NOINLINE bool
sigbus_try_memcpy(void* dst, const void* src, size_t len) {
  int result;
  void* dst_cursor = dst;
  const void* src_cursor = src;
  size_t count = len;

  __asm__ volatile(
      ".globl sigbus_try_memcpy_fault_pc\n"
      ".hidden sigbus_try_memcpy_fault_pc\n"
      "sigbus_try_memcpy_fault_pc:\n"
      "rep movsb\n"
      "movl $1, %k[result]\n"
      "jmp 1f\n"
      ".globl sigbus_try_memcpy_recover_pc\n"
      ".hidden sigbus_try_memcpy_recover_pc\n"
      "sigbus_try_memcpy_recover_pc:\n"
      "xorl %k[result], %k[result]\n"
      "1:\n"
      : [result] "=&a"(result),
        [dst] "+D"(dst_cursor),
        [src] "+S"(src_cursor),
        [count] "+c"(count)
      :
      : "cc", "memory");
  return result;
}

SIGBUS_MEMOPS_NOINLINE bool sigbus_try_store_u64(void* dst, uint64_t value) {
  int result;

  __asm__ volatile(
      ".globl sigbus_try_store_u64_fault_pc\n"
      ".hidden sigbus_try_store_u64_fault_pc\n"
      "sigbus_try_store_u64_fault_pc:\n"
      "movq %[value], (%[dst])\n"
      "movl $1, %k[result]\n"
      "jmp 1f\n"
      ".globl sigbus_try_store_u64_recover_pc\n"
      ".hidden sigbus_try_store_u64_recover_pc\n"
      "sigbus_try_store_u64_recover_pc:\n"
      "xorl %k[result], %k[result]\n"
      "1:\n"
      : [result] "=&r"(result)
      : [dst] "r"(dst), [value] "r"(value)
      : "cc", "memory");
  return result;
}

SIGBUS_MEMOPS_NOINLINE bool sigbus_try_memcmp(
    const void* lhs,
    const void* rhs,
    size_t len,
    int* result_out) {
  int success;
  int comparison;
  const void* lhs_cursor = lhs;
  const void* rhs_cursor = rhs;
  size_t count = len;

  __asm__ volatile(
      "xorl %k[comparison], %k[comparison]\n"
      "testq %[count], %[count]\n"
      "je 1f\n"
      ".globl sigbus_try_memcmp_fault_pc\n"
      ".hidden sigbus_try_memcmp_fault_pc\n"
      "sigbus_try_memcmp_fault_pc:\n"
      "repe cmpsb\n"
      "je 1f\n"
      "movl $-1, %k[comparison]\n"
      "jb 1f\n"
      "movl $1, %k[comparison]\n"
      "1:\n"
      "movl $1, %k[success]\n"
      "jmp 2f\n"
      ".globl sigbus_try_memcmp_recover_pc\n"
      ".hidden sigbus_try_memcmp_recover_pc\n"
      "sigbus_try_memcmp_recover_pc:\n"
      "xorl %k[success], %k[success]\n"
      "2:\n"
      : [success] "=&a"(success),
        [comparison] "=&d"(comparison),
        [lhs] "+S"(lhs_cursor),
        [rhs] "+D"(rhs_cursor),
        [count] "+c"(count)
      :
      : "cc", "memory");
  if (success) {
    *result_out = comparison;
  }
  return success;
}

SIGBUS_MEMOPS_NOINLINE bool
sigbus_try_strcmp(const char* lhs, const char* rhs, int* result_out) {
  int success;
  int comparison;
  const void* lhs_cursor = lhs;
  const void* rhs_cursor = rhs;

  __asm__ volatile(
      "1:\n"
      ".globl sigbus_try_strcmp_fault_pc\n"
      ".hidden sigbus_try_strcmp_fault_pc\n"
      "sigbus_try_strcmp_fault_pc:\n"
      "lodsb\n"
      ".globl sigbus_try_strcmp_rhs_fault_pc\n"
      ".hidden sigbus_try_strcmp_rhs_fault_pc\n"
      "sigbus_try_strcmp_rhs_fault_pc:\n"
      "scasb\n"
      "jne 2f\n"
      "testb %%al, %%al\n"
      "jne 1b\n"
      "xorl %k[comparison], %k[comparison]\n"
      "jmp 3f\n"
      "2:\n"
      "movl $-1, %k[comparison]\n"
      "jb 3f\n"
      "movl $1, %k[comparison]\n"
      "3:\n"
      "movl $1, %k[success]\n"
      "jmp 4f\n"
      ".globl sigbus_try_strcmp_recover_pc\n"
      ".hidden sigbus_try_strcmp_recover_pc\n"
      "sigbus_try_strcmp_recover_pc:\n"
      "xorl %k[success], %k[success]\n"
      "4:\n"
      : [success] "=&c"(success),
        [comparison] "=&d"(comparison),
        [lhs] "+S"(lhs_cursor),
        [rhs] "+D"(rhs_cursor)
      :
      : "rax", "cc", "memory");
  if (success) {
    *result_out = comparison;
  }
  return success;
}

SIGBUS_MEMOPS_NOINLINE bool sigbus_try_read(const void* src, size_t len) {
  int result;
  const void* src_cursor = src;
  size_t count = len;

  __asm__ volatile(
      ".globl sigbus_try_read_fault_pc\n"
      ".hidden sigbus_try_read_fault_pc\n"
      "sigbus_try_read_fault_pc:\n"
      "rep lodsb\n"
      "movl $1, %k[result]\n"
      "jmp 1f\n"
      ".globl sigbus_try_read_recover_pc\n"
      ".hidden sigbus_try_read_recover_pc\n"
      "sigbus_try_read_recover_pc:\n"
      "xorl %k[result], %k[result]\n"
      "1:\n"
      : [result] "=&a"(result), [src] "+S"(src_cursor), [count] "+c"(count)
      :
      : "cc", "memory");
  return result;
}

#elif SIGBUS_MEMOPS_ARCH_AARCH64

#if SIGBUS_MEMOPS_DARWIN_AARCH64
#define SIGBUS_MEMOPS_ASM_SYMBOL(name) "_" #name
#define SIGBUS_MEMOPS_ASM_VISIBILITY(name) \
  ".private_extern _" #name                \
  "\n"                                     \
  ".no_dead_strip _" #name "\n"
#else
#define SIGBUS_MEMOPS_ASM_SYMBOL(name) #name
#define SIGBUS_MEMOPS_ASM_VISIBILITY(name) ".hidden " #name "\n"
#endif

#define SIGBUS_MEMOPS_ASM_LABEL(name)                                         \
  ".globl " SIGBUS_MEMOPS_ASM_SYMBOL(name) "\n" SIGBUS_MEMOPS_ASM_VISIBILITY( \
      name) SIGBUS_MEMOPS_ASM_SYMBOL(name) ":\n"

SIGBUS_MEMOPS_NOINLINE bool
sigbus_try_memcpy(void* dst, const void* src, size_t len) {
  uintptr_t dst_and_result = (uintptr_t)dst;
  uintptr_t src_cursor = (uintptr_t)src;
  size_t count = len;

  __asm__ volatile(
      "cbz %[count], 2f\n"
      "1:\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_memcpy_fault_pc)
      "ldrb w3, [%[src]], 1\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_memcpy_store_fault_pc)
      "strb w3, [%[dst]], 1\n"
      "subs %[count], %[count], 1\n"
      "b.ne 1b\n"
      "2:\n"
      "mov %w[dst], 1\n"
      "b 3f\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_memcpy_recover_pc)
      "mov %w[dst], wzr\n"
      "3:\n"
      : [dst] "+&r"(dst_and_result),
        [src] "+&r"(src_cursor),
        [count] "+&r"(count)
      :
      : "x3", "cc", "memory");
  return (bool)dst_and_result;
}

SIGBUS_MEMOPS_NOINLINE bool sigbus_try_store_u64(void* dst, uint64_t value) {
  uintptr_t result;

  __asm__ volatile(
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_store_u64_fault_pc)
      "str %[value], [%[dst]]\n"
      "mov %w[result], 1\n"
      "b 1f\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_store_u64_recover_pc)
      "mov %w[result], wzr\n"
      "1:\n"
      : [result] "=&r"(result)
      : [dst] "r"(dst), [value] "r"(value)
      : "memory");
  return (bool)result;
}

SIGBUS_MEMOPS_NOINLINE bool sigbus_try_memcmp(
    const void* lhs,
    const void* rhs,
    size_t len,
    int* result_out) {
  int success;
  int comparison;
  uintptr_t lhs_cursor = (uintptr_t)lhs;
  uintptr_t rhs_cursor = (uintptr_t)rhs;
  size_t count = len;

  __asm__ volatile(
      "mov %w[comparison], wzr\n"
      "cbz %[count], 3f\n"
      "1:\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_memcmp_fault_pc)
      "ldrb w3, [%[lhs]], 1\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_memcmp_rhs_fault_pc)
      "ldrb w4, [%[rhs]], 1\n"
      "cmp w3, w4\n"
      "b.ne 2f\n"
      "subs %[count], %[count], 1\n"
      "b.ne 1b\n"
      "b 3f\n"
      "2:\n"
      "cset w5, hi\n"
      "cset w6, lo\n"
      "sub %w[comparison], w5, w6\n"
      "3:\n"
      "mov %w[success], 1\n"
      "b 4f\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_memcmp_recover_pc)
      "mov %w[success], wzr\n"
      "4:\n"
      : [success] "=&r"(success),
        [comparison] "=&r"(comparison),
        [lhs] "+&r"(lhs_cursor),
        [rhs] "+&r"(rhs_cursor),
        [count] "+&r"(count)
      :
      : "x3", "x4", "x5", "x6", "cc", "memory");
  if (success) {
    *result_out = comparison;
  }
  return success;
}

SIGBUS_MEMOPS_NOINLINE bool
sigbus_try_strcmp(const char* lhs, const char* rhs, int* result_out) {
  int success;
  int comparison;
  uintptr_t lhs_cursor = (uintptr_t)lhs;
  uintptr_t rhs_cursor = (uintptr_t)rhs;

  __asm__ volatile(
      "1:\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_strcmp_fault_pc)
      "ldrb w3, [%[lhs]], 1\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_strcmp_rhs_fault_pc)
      "ldrb w4, [%[rhs]], 1\n"
      "cmp w3, w4\n"
      "b.ne 2f\n"
      "cbnz w3, 1b\n"
      "mov %w[comparison], wzr\n"
      "b 3f\n"
      "2:\n"
      "cset w5, hi\n"
      "cset w6, lo\n"
      "sub %w[comparison], w5, w6\n"
      "3:\n"
      "mov %w[success], 1\n"
      "b 4f\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_strcmp_recover_pc)
      "mov %w[success], wzr\n"
      "4:\n"
      : [success] "=&r"(success),
        [comparison] "=&r"(comparison),
        [lhs] "+&r"(lhs_cursor),
        [rhs] "+&r"(rhs_cursor)
      :
      : "x3", "x4", "x5", "x6", "cc", "memory");
  if (success) {
    *result_out = comparison;
  }
  return success;
}

SIGBUS_MEMOPS_NOINLINE bool sigbus_try_read(const void* src, size_t len) {
  uintptr_t src_and_result = (uintptr_t)src;
  size_t count = len;

  __asm__ volatile(
      "cbz %[count], 2f\n"
      "1:\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_read_fault_pc)
      "ldrb wzr, [%[src]], 1\n"
      "subs %[count], %[count], 1\n"
      "b.ne 1b\n"
      "2:\n"
      "mov %w[src], 1\n"
      "b 3f\n"
      SIGBUS_MEMOPS_ASM_LABEL(sigbus_try_read_recover_pc)
      "mov %w[src], wzr\n"
      "3:\n"
      : [src] "+&r"(src_and_result), [count] "+&r"(count)
      :
      : "cc", "memory");
  return (bool)src_and_result;
}

#endif
#endif
