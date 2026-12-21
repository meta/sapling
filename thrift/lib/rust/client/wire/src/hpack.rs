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

use std::collections::VecDeque;
use std::sync::OnceLock;

use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum Error {
    #[error("the header block ends inside a field")]
    Truncated,
    #[error("an HPACK integer past what this platform holds")]
    Overflow,
    #[error("header table index {0} holds no field")]
    Index(usize),
    #[error("a Huffman string that does not decode")]
    Huffman,
}

pub struct Decoder {
    table: VecDeque<(String, String)>,
    size: usize,
    max: usize,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder {
            table: VecDeque::new(),
            size: 0,
            max: 4096,
        }
    }
}

impl Decoder {
    /// # Errors
    ///
    /// [`Error`] at the first field that does not decode.
    pub fn decode(&mut self, block: &[u8]) -> Result<Vec<(String, String)>, Error> {
        let mut fields = Vec::new();
        let mut pos = 0;
        while let Some(&first) = block.get(pos) {
            if first & 0x80 != 0 {
                let index = integer(block, &mut pos, 7)?;
                fields.push(self.get(index)?);
            } else if first & 0x40 != 0 {
                let field = self.literal(block, &mut pos, 6)?;
                self.insert(field.clone());
                fields.push(field);
            } else if first & 0x20 != 0 {
                self.max = integer(block, &mut pos, 5)?;
                self.evict();
            } else {
                fields.push(self.literal(block, &mut pos, 4)?);
            }
        }
        Ok(fields)
    }

    fn literal(
        &self,
        block: &[u8],
        pos: &mut usize,
        prefix: u8,
    ) -> Result<(String, String), Error> {
        let name = match integer(block, pos, prefix)? {
            0 => string(block, pos)?,
            index => self.get(index)?.0,
        };
        Ok((name, string(block, pos)?))
    }

    fn get(&self, index: usize) -> Result<(String, String), Error> {
        match index {
            0 => Err(Error::Index(0)),
            1..=61 => {
                let (name, value) = STATIC[index - 1];
                Ok((name.to_owned(), value.to_owned()))
            }
            _ => self
                .table
                .get(index - 62)
                .cloned()
                .ok_or(Error::Index(index)),
        }
    }

    fn insert(&mut self, field: (String, String)) {
        self.size += field.0.len() + field.1.len() + 32;
        self.table.push_front(field);
        self.evict();
    }

    fn evict(&mut self) {
        while self.size > self.max {
            match self.table.pop_back() {
                Some((name, value)) => self.size -= name.len() + value.len() + 32,
                None => break,
            }
        }
    }
}

fn integer(block: &[u8], pos: &mut usize, prefix: u8) -> Result<usize, Error> {
    let mask = (1u8 << prefix) - 1;
    let first = *block.get(*pos).ok_or(Error::Truncated)? & mask;
    *pos += 1;
    if first < mask {
        return Ok(usize::from(first));
    }
    let mut value = u64::from(first);
    for shift in (0..=28).step_by(7) {
        let byte = *block.get(*pos).ok_or(Error::Truncated)?;
        *pos += 1;
        value += u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return usize::try_from(value).map_err(|_| Error::Overflow);
        }
    }
    Err(Error::Overflow)
}

fn string(block: &[u8], pos: &mut usize) -> Result<String, Error> {
    let huffman = *block.get(*pos).ok_or(Error::Truncated)? & 0x80 != 0;
    let len = integer(block, pos, 7)?;
    let raw = pos
        .checked_add(len)
        .and_then(|end| block.get(*pos..end))
        .ok_or(Error::Truncated)?;
    *pos += len;
    let bytes = if huffman {
        decode_huffman(raw)?
    } else {
        raw.to_vec()
    };
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

const CODE_LENGTHS: [u8; 257] = [
    13, 23, 28, 28, 28, 28, 28, 28, 28, 24, 30, 28, 28, 30, 28, 28, 28, 28, 28, 28, 28, 28, 30, 28,
    28, 28, 28, 28, 28, 28, 28, 28, 6, 10, 10, 12, 13, 6, 8, 11, 10, 10, 8, 11, 8, 6, 6, 6, 5, 5,
    5, 6, 6, 6, 6, 6, 6, 6, 7, 8, 15, 6, 12, 10, 13, 6, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7,
    7, 7, 7, 7, 7, 7, 7, 7, 8, 7, 8, 13, 19, 13, 14, 6, 15, 5, 6, 5, 6, 5, 6, 6, 6, 5, 7, 7, 6, 6,
    6, 5, 6, 7, 6, 5, 5, 6, 7, 7, 7, 7, 7, 15, 11, 14, 13, 28, 20, 22, 20, 20, 22, 22, 22, 23, 22,
    23, 23, 23, 23, 23, 24, 23, 24, 24, 22, 23, 24, 23, 23, 23, 23, 21, 22, 23, 22, 23, 23, 24, 22,
    21, 20, 22, 22, 23, 23, 21, 23, 22, 22, 24, 21, 22, 23, 23, 21, 21, 22, 21, 23, 22, 23, 23, 20,
    22, 22, 22, 23, 22, 22, 23, 26, 26, 20, 19, 22, 23, 22, 25, 26, 26, 26, 27, 27, 26, 24, 25, 19,
    21, 26, 27, 27, 26, 27, 24, 21, 21, 26, 26, 28, 27, 27, 27, 20, 24, 20, 21, 22, 21, 21, 23, 22,
    22, 25, 25, 24, 24, 26, 23, 26, 27, 26, 26, 27, 27, 27, 27, 27, 28, 27, 27, 27, 27, 27, 26, 30,
];

struct Canonical {
    first: [u32; 31],
    count: [u32; 31],
    index: [usize; 31],
    symbols: Vec<u16>,
}

fn canonical() -> &'static Canonical {
    static CANONICAL: OnceLock<Canonical> = OnceLock::new();
    CANONICAL.get_or_init(|| {
        let mut symbols: Vec<u16> = (0..257).collect();
        symbols.sort_by_key(|&symbol| (CODE_LENGTHS[usize::from(symbol)], symbol));
        let mut count = [0u32; 31];
        for &len in &CODE_LENGTHS {
            count[usize::from(len)] += 1;
        }
        let (mut first, mut index) = ([0u32; 31], [0usize; 31]);
        let (mut code, mut next) = (0u32, 0usize);
        for len in 1..31 {
            code = (code + count[len - 1]) << 1;
            first[len] = code;
            index[len] = next;
            next += count[len] as usize;
        }
        Canonical {
            first,
            count,
            index,
            symbols,
        }
    })
}

fn decode_huffman(encoded: &[u8]) -> Result<Vec<u8>, Error> {
    let canonical = canonical();
    let mut decoded = Vec::with_capacity(encoded.len() * 8 / 5);
    let (mut code, mut len) = (0u32, 0usize);
    for &byte in encoded {
        for bit in (0..8).rev() {
            code = code << 1 | u32::from(byte >> bit & 1);
            len += 1;
            if len > 30 {
                return Err(Error::Huffman);
            }
            if code >= canonical.first[len] && code - canonical.first[len] < canonical.count[len] {
                let symbol = canonical.symbols
                    [canonical.index[len] + (code - canonical.first[len]) as usize];
                if symbol == 256 {
                    return Err(Error::Huffman);
                }
                decoded.push(symbol as u8);
                (code, len) = (0, 0);
            }
        }
    }
    if len > 7 || code != (1 << len) - 1 {
        return Err(Error::Huffman);
    }
    Ok(decoded)
}

const STATIC: [(&str, &str); 61] = [
    (":authority", ""),
    (":method", "GET"),
    (":method", "POST"),
    (":path", "/"),
    (":path", "/index.html"),
    (":scheme", "http"),
    (":scheme", "https"),
    (":status", "200"),
    (":status", "204"),
    (":status", "206"),
    (":status", "304"),
    (":status", "400"),
    (":status", "404"),
    (":status", "500"),
    ("accept-charset", ""),
    ("accept-encoding", "gzip, deflate"),
    ("accept-language", ""),
    ("accept-ranges", ""),
    ("accept", ""),
    ("access-control-allow-origin", ""),
    ("age", ""),
    ("allow", ""),
    ("authorization", ""),
    ("cache-control", ""),
    ("content-disposition", ""),
    ("content-encoding", ""),
    ("content-language", ""),
    ("content-length", ""),
    ("content-location", ""),
    ("content-range", ""),
    ("content-type", ""),
    ("cookie", ""),
    ("date", ""),
    ("etag", ""),
    ("expect", ""),
    ("expires", ""),
    ("from", ""),
    ("host", ""),
    ("if-match", ""),
    ("if-modified-since", ""),
    ("if-none-match", ""),
    ("if-range", ""),
    ("if-unmodified-since", ""),
    ("last-modified", ""),
    ("link", ""),
    ("location", ""),
    ("max-forwards", ""),
    ("proxy-authenticate", ""),
    ("proxy-authorization", ""),
    ("range", ""),
    ("referer", ""),
    ("refresh", ""),
    ("retry-after", ""),
    ("server", ""),
    ("set-cookie", ""),
    ("strict-transport-security", ""),
    ("transfer-encoding", ""),
    ("user-agent", ""),
    ("vary", ""),
    ("via", ""),
    ("www-authenticate", ""),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex digits"))
            .collect()
    }

    fn fields<'a>(
        decoded: impl IntoIterator<Item = &'a (String, String)>,
    ) -> Vec<(&'a str, &'a str)> {
        decoded
            .into_iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect()
    }

    #[test]
    fn rfc7541_c4() {
        let mut decoder = Decoder::default();
        let first = decoder
            .decode(&unhex("828684418cf1e3c2e5f23a6ba0ab90f4ff"))
            .expect("C.4.1");
        assert_eq!(
            fields(&first),
            [
                (":method", "GET"),
                (":scheme", "http"),
                (":path", "/"),
                (":authority", "www.example.com")
            ]
        );
        let second = decoder
            .decode(&unhex("828684be5886a8eb10649cbf"))
            .expect("C.4.2");
        assert_eq!(second[3], (":authority".into(), "www.example.com".into()));
        assert_eq!(second[4], ("cache-control".into(), "no-cache".into()));
        let third = decoder
            .decode(&unhex("828785bf408825a849e95ba97d7f8925a849e95bb8e8b4bf"))
            .expect("C.4.3");
        assert_eq!(third[2], (":path".into(), "/index.html".into()));
        assert_eq!(third[4], ("custom-key".into(), "custom-value".into()));
    }

    #[test]
    fn rfc7541_c3_requests_without_huffman_fill_the_dynamic_table() {
        let mut decoder = Decoder::default();
        let request = [
            (":method", "GET"),
            (":scheme", "http"),
            (":path", "/"),
            (":authority", "www.example.com"),
        ];
        let first = decoder
            .decode(&unhex("828684410f7777772e6578616d706c652e636f6d"))
            .expect("C.3.1");
        assert_eq!(fields(&first), request);
        assert_eq!(
            (fields(&decoder.table), decoder.size),
            (vec![(":authority", "www.example.com")], 57)
        );

        let second = decoder
            .decode(&unhex("828684be58086e6f2d6361636865"))
            .expect("C.3.2");
        assert_eq!(
            fields(&second),
            [request.as_slice(), &[("cache-control", "no-cache")]].concat()
        );
        assert_eq!(decoder.size, 110);

        let third = decoder
            .decode(&unhex(
                "828785bf400a637573746f6d2d6b65790c637573746f6d2d76616c7565",
            ))
            .expect("C.3.3");
        assert_eq!(
            fields(&third),
            [
                (":method", "GET"),
                (":scheme", "https"),
                (":path", "/index.html"),
                (":authority", "www.example.com"),
                ("custom-key", "custom-value"),
            ]
        );
        assert_eq!(
            (fields(&decoder.table), decoder.size),
            (
                vec![
                    ("custom-key", "custom-value"),
                    ("cache-control", "no-cache"),
                    (":authority", "www.example.com"),
                ],
                164
            )
        );
    }

    #[test]
    fn rfc7541_c5_and_c6_responses_evict_the_oldest_fields_from_a_256_byte_table() {
        let plain = [
            "4803333032580770726976617465611d4d6f6e2c203231204f63742032303133\
             2032303a31333a323120474d546e1768747470733a2f2f7777772e6578616d70\
             6c652e636f6d",
            "4803333037c1c0bf",
            "88c1611d4d6f6e2c203231204f637420323031332032303a31333a323220474d\
             54c05a04677a69707738666f6f3d4153444a4b48514b425a584f5157454f5049\
             5541585157454f49553b206d61782d6167653d333630303b2076657273696f6e\
             3d31",
        ];
        let huffman = [
            "488264025885aec3771a4b6196d07abe941054d444a8200595040b8166e082a6\
             2d1bff6e919d29ad171863c78f0b97c8e9ae82ae43d3",
            "4883640effc1c0bf",
            "88c16196d07abe941054d444a8200595040b8166e084a62d1bffc05a839bd9ab\
             77ad94e7821dd7f2e6c7b335dfdfcd5b3960d5af27087f3672c1ab270fb5291f\
             9587316065c003ed4ee5b1063d5007",
        ];
        let resize_to_256 = [0x3f, 0xe1, 0x01];
        let cache_control = ("cache-control", "private");
        let date = ("date", "Mon, 21 Oct 2013 20:13:21 GMT");
        let later = ("date", "Mon, 21 Oct 2013 20:13:22 GMT");
        let location = ("location", "https://www.example.com");
        let gzip = ("content-encoding", "gzip");
        let cookie = (
            "set-cookie",
            "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1",
        );
        for blocks in [plain, huffman] {
            let mut decoder = Decoder::default();
            let first = decoder
                .decode(&[resize_to_256.as_slice(), &unhex(blocks[0])].concat())
                .expect("C.5.1");
            assert_eq!(
                fields(&first),
                [(":status", "302"), cache_control, date, location]
            );
            assert_eq!((decoder.table.len(), decoder.size), (4, 222));

            let second = decoder.decode(&unhex(blocks[1])).expect("C.5.2");
            assert_eq!(
                fields(&second),
                [(":status", "307"), cache_control, date, location]
            );
            assert_eq!(
                (fields(&decoder.table), decoder.size),
                (vec![(":status", "307"), location, date, cache_control], 222)
            );

            let third = decoder.decode(&unhex(blocks[2])).expect("C.5.3");
            assert_eq!(
                fields(&third),
                [
                    (":status", "200"),
                    cache_control,
                    later,
                    location,
                    gzip,
                    cookie
                ]
            );
            assert_eq!(
                (fields(&decoder.table), decoder.size),
                (vec![cookie, gzip, later], 215)
            );
        }
    }

    #[test]
    fn a_block_that_does_not_decode_says_why() {
        for (block, error) in [
            (&[0x80][..], Error::Index(0)),
            (&[0xbe][..], Error::Index(62)),
            (&[0x41][..], Error::Truncated),
            (&[0x40, 0x05, b'a'][..], Error::Truncated),
            (
                &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01][..],
                Error::Overflow,
            ),
            (&[0x00, 0x81, 0x00][..], Error::Huffman),
        ] {
            assert_eq!(Decoder::default().decode(block), Err(error), "{block:02x?}");
        }
    }
}
