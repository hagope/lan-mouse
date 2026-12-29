//! Variable-length clipboard datagrams, kept separate from fixed-size input
//! events so pointer motion never allocates. All integers are big endian.

/// The next discriminator after Hello. Only a listener initiates this extension.
pub const TAG: u8 = 12;
pub const MAX_TEXT: usize = 64 * 1024;
const CHUNK: usize = 1024;
pub const MAX_DATAGRAM: usize = 12 + CHUNK;

/// One transfer in each direction per visit. The listener assigns the visit ID.
#[derive(PartialEq, Eq)]
pub enum Packet<'a> {
    Ready(u32),
    Ack(u32),
    Data {
        visit: u32,
        total: usize,
        index: usize,
        bytes: &'a [u8],
    },
}

fn valid_chunk(total: usize, index: usize, len: usize) -> bool {
    total <= MAX_TEXT
        && index < total.div_ceil(CHUNK).max(1)
        && len == (total - index * CHUNK).min(CHUNK)
}

impl<'a> Packet<'a> {
    pub fn decode(buf: &'a [u8]) -> Option<Self> {
        let [TAG, kind, a, b, c, d, rest @ ..] = buf else {
            return None;
        };
        let visit = u32::from_be_bytes([*a, *b, *c, *d]);
        match (kind, rest) {
            (0, []) => Some(Self::Ready(visit)),
            (1, []) => Some(Self::Ack(visit)),
            (2, [a, b, c, d, e, f, bytes @ ..]) => {
                let total = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
                let index = u16::from_be_bytes([*e, *f]) as usize;
                if !valid_chunk(total, index, bytes.len()) {
                    return None;
                }
                Some(Self::Data {
                    visit,
                    total,
                    index,
                    bytes,
                })
            }
            _ => None,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let (kind, visit) = match self {
            Self::Ready(v) => (0, v),
            Self::Ack(v) => (1, v),
            Self::Data { visit, .. } => (2, visit),
        };
        let mut buf = vec![TAG, kind];
        buf.extend(visit.to_be_bytes());
        if let Self::Data {
            total,
            index,
            bytes,
            ..
        } = self
        {
            buf.extend((*total as u32).to_be_bytes());
            buf.extend((*index as u16).to_be_bytes());
            buf.extend_from_slice(bytes);
        }
        buf
    }
}

/// Empty text signals participation without replacing the peer's selection.
pub fn chunks(visit: u32, text: &str) -> impl Iterator<Item = Packet<'_>> {
    let total = text.len();
    let count = if total > MAX_TEXT {
        0
    } else {
        total.div_ceil(CHUNK).max(1)
    };
    (0..count).map(move |index| {
        let start = index * CHUNK;
        Packet::Data {
            visit,
            total,
            index,
            bytes: &text.as_bytes()[start..(start + CHUNK).min(total)],
        }
    })
}

/// Assemble a single visit's text out of order. Never publish partial text.
#[derive(Default)]
pub struct Assembly {
    buffer: Vec<u8>,
    received: u64,
}

impl Assembly {
    pub fn push(&mut self, packet: Packet<'_>) -> Option<String> {
        let Packet::Data {
            total,
            index,
            bytes,
            ..
        } = packet
        else {
            return None;
        };
        if !valid_chunk(total, index, bytes.len()) {
            return None;
        }
        if self.received == 0 {
            self.buffer.resize(total, 0);
        }
        if self.buffer.len() != total || self.received & (1 << index) != 0 {
            return None;
        }
        let start = index * CHUNK;
        self.buffer[start..start + bytes.len()].copy_from_slice(bytes);
        self.received |= 1 << index;
        if self.received.count_ones() as usize == total.div_ceil(CHUNK).max(1) {
            return String::from_utf8(std::mem::take(&mut self.buffer)).ok();
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format() {
        for (packet, bytes) in [
            (Packet::Ready(1), vec![12, 0, 0, 0, 0, 1]),
            (Packet::Ack(2), vec![12, 1, 0, 0, 0, 2]),
            (
                Packet::Data {
                    visit: 3,
                    total: 2,
                    index: 0,
                    bytes: b"hi",
                },
                vec![12, 2, 0, 0, 0, 3, 0, 0, 0, 2, 0, 0, 104, 105],
            ),
        ] {
            assert_eq!(packet.encode(), bytes);
            assert!(Packet::decode(&bytes) == Some(packet));
        }
    }

    #[test]
    fn reordered_duplicates_and_utf8_split_across_chunks() {
        for text in [
            String::new(),
            "a".repeat(1023) + "🖱\n",
            "x".repeat(MAX_TEXT),
        ] {
            let mut assembly = Assembly::default();
            let packets: Vec<_> = chunks(1, &text).map(|p| p.encode()).collect();
            for bytes in packets.iter().skip(1).rev() {
                for _ in 0..2 {
                    assert!(assembly.push(Packet::decode(bytes).unwrap()).is_none());
                }
            }
            assert_eq!(
                assembly.push(Packet::decode(&packets[0]).unwrap()),
                Some(text)
            );
        }
    }

    #[test]
    fn rejects_truncation_invalid_offsets_oversize_and_invalid_utf8() {
        assert!(chunks(1, &"a".repeat(MAX_TEXT + 1)).next().is_none());
        let mut bytes = chunks(1, "a").next().unwrap().encode();
        assert!(Packet::decode(&bytes[..12]).is_none());
        bytes[11] = 1;
        assert!(Packet::decode(&bytes).is_none());
        bytes[11] = 0;
        bytes[12] = 0xff;
        assert!(
            Assembly::default()
                .push(Packet::decode(&bytes).unwrap())
                .is_none()
        );
        bytes[7] = 1;
        assert!(Packet::decode(&bytes).is_none());
    }
}
