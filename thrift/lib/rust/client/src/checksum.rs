/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use fbthrift::ApplicationException;
use fbthrift::ApplicationExceptionErrorCode;
use rpc_metadata::Checksum as WireChecksum;
use rpc_metadata::ChecksumAlgorithm;

use crate::rpc_options::Checksum;

/// Mirrored from folly see `Crc32cDetail.cpp:246,286`
fn folly_crc32c(start: u32, data: &[u8]) -> u32 {
    !crc32c::crc32c_append(!start, data)
}

/// Mirrored from `ChecksumGenerator.cpp:65-77` which drops `int64_t` down to
/// `uint32_t` only if the payload is not empty.
fn crc32c_salted(data: &[u8], salt: i64) -> i64 {
    if data.is_empty() {
        return salt;
    }
    i64::from(folly_crc32c(salt as u32, data))
}

fn xxh3_64_salted(data: &[u8], salt: i64) -> i64 {
    xxhash_rust::xxh3::xxh3_64_with_seed(data, salt as u64) as i64
}

fn value(algorithm: ChecksumAlgorithm, data: &[u8], salt: i64) -> Option<i64> {
    match algorithm {
        ChecksumAlgorithm::CRC32 => Some(crc32c_salted(data, salt)),
        ChecksumAlgorithm::XXH3_64 => Some(xxh3_64_salted(data, salt)),
        _ => None,
    }
}

pub(crate) fn compute(requested: Checksum, data: &[u8]) -> Option<WireChecksum> {
    compute_with_salt(requested, data, crate::runtime::random_u64() as i64)
}

fn compute_with_salt(requested: Checksum, data: &[u8], salt: i64) -> Option<WireChecksum> {
    let algorithm = match requested {
        Checksum::Crc32 => ChecksumAlgorithm::CRC32,
        Checksum::Xxh3_64 => ChecksumAlgorithm::XXH3_64,
        Checksum::None | Checksum::ServerOnlyCrc32 => return None,
    };
    Some(WireChecksum {
        algorithm,
        checksum: value(algorithm, data, salt)?,
        salt,
        ..Default::default()
    })
}

/// `apache::thrift::checksum::crc32c` (`util/Checksum.cpp:24-36`)
pub(crate) fn scalar(data: &[u8]) -> i32 {
    folly_crc32c(u32::MAX, data) as i32
}

/// Mirrored from `ChecksumPayloadSerializerStrategy::validateChecksum` see
/// `ChecksumPayloadSerializerStrategy.h:231-252` and `ThriftRequest.h:188-191`
pub(crate) fn verify(checksum: &WireChecksum, data: &[u8]) -> Option<ApplicationException> {
    if checksum.algorithm == ChecksumAlgorithm::NONE {
        return None;
    }
    let Some(recomputed) = value(checksum.algorithm, data, checksum.salt) else {
        return Some(ApplicationException::new(
            ApplicationExceptionErrorCode::ChecksumMismatch,
            "Unsupported checksum algorithm".to_owned(),
        ));
    };
    (recomputed != checksum.checksum).then(|| {
        ApplicationException::new(
            ApplicationExceptionErrorCode::ChecksumMismatch,
            "Checksum mismatch".to_owned(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHECK_VECTOR: &[u8] = b"123456789";

    /// The CRC-32C check value every implementation publishes for
    /// `"123456789"`, and its complement, which is what folly returns because
    /// it omits the final complement.
    #[test]
    fn folly_crc32c_is_the_complement_of_the_published_check_value() {
        assert_eq!(crc32c::crc32c(CHECK_VECTOR), 0xe306_9283);
        assert_eq!(folly_crc32c(u32::MAX, CHECK_VECTOR), 0x1cf9_6d7c);
    }

    #[test]
    fn scalar_matches_the_unsalted_starting_value() {
        assert_eq!(scalar(CHECK_VECTOR), 0x1cf9_6d7c);
        assert_eq!(scalar(CHECK_VECTOR), !crc32c::crc32c(CHECK_VECTOR) as i32);
    }

    /// Chaining is what lets a contiguous slice stand in for the `IOBuf` chain
    /// C++ walks a segment at a time.
    #[test]
    fn crc32c_over_segments_equals_crc32c_over_the_whole() {
        let (head, tail) = CHECK_VECTOR.split_at(4);
        let chained = folly_crc32c(folly_crc32c(7, head), tail);
        assert_eq!(chained, folly_crc32c(7, CHECK_VECTOR));
    }

    #[test]
    fn only_the_low_half_of_the_salt_reaches_crc32c() {
        let low = crc32c_salted(CHECK_VECTOR, 0x0000_0000_dead_beef);
        let high = crc32c_salted(CHECK_VECTOR, 0x7fff_ffff_dead_beef);
        assert_eq!(low, high);
    }

    #[test]
    fn a_crc32c_is_never_negative_and_fits_in_32_bits() {
        for salt in [i64::MIN, -1, 0, 1, i64::MAX] {
            let checksum = crc32c_salted(CHECK_VECTOR, salt);
            assert!((0..=i64::from(u32::MAX)).contains(&checksum), "{salt}");
        }
    }

    #[test]
    fn an_empty_payload_checksums_to_the_whole_salt() {
        assert_eq!(crc32c_salted(b"", -1), -1);
        assert_eq!(crc32c_salted(b"", i64::MIN), i64::MIN);
    }

    /// XXH3 takes the salt as a seed, so it has no equivalent of the crc32c
    /// truncation and no empty-payload shortcut.
    #[test]
    fn xxh3_uses_every_bit_of_the_salt() {
        let low = xxh3_64_salted(CHECK_VECTOR, 0x0000_0000_dead_beef);
        let high = xxh3_64_salted(CHECK_VECTOR, 0x7fff_ffff_dead_beef);
        assert_ne!(low, high);
        assert_ne!(xxh3_64_salted(b"", 0), 0);
    }

    #[test]
    fn xxh3_matches_the_published_seeded_vector() {
        assert_eq!(
            xxhash_rust::xxh3::xxh3_64_with_seed(b"", 0),
            0x2d06_8005_38d3_94c2
        );
    }

    #[test]
    fn nothing_is_computed_for_the_algorithms_that_carry_no_struct() {
        for requested in [Checksum::None, Checksum::ServerOnlyCrc32] {
            assert_eq!(compute(requested, CHECK_VECTOR), None, "{requested:?}");
        }
    }

    #[test]
    fn a_computed_checksum_verifies_against_its_own_payload() {
        for requested in [Checksum::Crc32, Checksum::Xxh3_64] {
            let checksum = compute(requested, CHECK_VECTOR).expect("checksum");
            assert!(verify(&checksum, CHECK_VECTOR).is_none(), "{requested:?}");
            assert_eq!(
                verify(&checksum, b"12345678X").map(|e| e.type_),
                Some(ApplicationExceptionErrorCode::ChecksumMismatch),
                "{requested:?}"
            );
        }
    }

    #[test]
    fn two_requests_over_the_same_payload_draw_different_salts() {
        let first = compute(Checksum::Xxh3_64, CHECK_VECTOR).expect("checksum");
        let second = compute(Checksum::Xxh3_64, CHECK_VECTOR).expect("checksum");
        assert_ne!(first.salt, second.salt);
        assert_ne!(first.checksum, second.checksum);
    }

    #[test]
    fn a_zeroed_none_struct_verifies() {
        let echoed = WireChecksum {
            algorithm: ChecksumAlgorithm::NONE,
            checksum: 0,
            salt: 0,
            ..Default::default()
        };
        assert!(verify(&echoed, b"anything at all").is_none());
    }

    #[test]
    fn an_algorithm_this_client_cannot_compute_is_a_mismatch() {
        let unknown = WireChecksum {
            algorithm: ChecksumAlgorithm(9),
            ..Default::default()
        };
        let exception = verify(&unknown, b"payload").expect("exception");
        assert_eq!(exception.message, "Unsupported checksum algorithm");
    }
}
