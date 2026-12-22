// QR Model 2, version 4-L (one 80-byte data block plus 20 parity bytes).
// The fixed size accommodates a controller URL with an IPv4 or IPv6 literal.
const N: usize = 33;
const DATA: usize = 80;
const PARITY: usize = 20;

pub(super) fn encode(payload: &[u8]) -> Option<[[bool; N]; N]> {
    if !(1..=78).contains(&payload.len()) {
        return None;
    }
    let mut buffer = [0u8; DATA + PARITY];
    let mut count = 0;
    {
        let mut append = |value: u8, bits: usize| {
            for i in (0..bits).rev() {
                buffer[count / 8] |= ((value >> i) & 1) << (7 - count % 8);
                count += 1;
            }
        };
        append(4, 4); // Byte mode
        append(payload.len() as u8, 8);
        for &byte in payload {
            append(byte, 8);
        }
        append(0, 4); // Terminator; now byte-aligned.
    }
    for (i, byte) in buffer[count / 8..DATA].iter_mut().enumerate() {
        *byte = if i % 2 == 0 { 0xec } else { 0x11 };
    }
    let mut generator = [0u8; PARITY + 1];
    generator[0] = 1;
    let mut root = 1;
    for i in 1..=PARITY {
        for j in (1..=i).rev() {
            generator[j] ^= mul(generator[j - 1], root);
        }
        root = mul(root, 2);
    }
    let mut remainder = buffer;
    for i in 0..DATA {
        let factor = remainder[i];
        for j in 1..=PARITY {
            remainder[i + j] ^= mul(generator[j], factor);
        }
    }
    buffer[DATA..].copy_from_slice(&remainder[DATA..]);

    let mut cells = [[false; N]; N];
    let mut reserved = [[false; N]; N];
    {
        let mut set = |x: usize, y: usize, black| {
            cells[y][x] = black;
            reserved[y][x] = true;
        };
        for (x, y) in [(3i32, 3i32), (N as i32 - 4, 3), (3, N as i32 - 4)] {
            for dy in -4i32..=4 {
                for dx in -4i32..=4 {
                    let (px, py) = (x + dx, y + dy);
                    if (0..N as i32).contains(&px) && (0..N as i32).contains(&py) {
                        let radius = dx.abs().max(dy.abs());
                        set(px as usize, py as usize, radius != 2 && radius != 4);
                    }
                }
            }
        }
        for p in 8..N - 8 {
            set(p, 6, p % 2 == 0);
            set(6, p, p % 2 == 0);
        }
        for dy in -2i32..=2 {
            for dx in -2i32..=2 {
                set(
                    (26 + dx) as usize,
                    (26 + dy) as usize,
                    dx.abs().max(dy.abs()) != 1,
                );
            }
        }
        // BCH format field for error correction L and mask 0, including the format XOR mask.
        let bit = |i| (0x77c4u16 >> i) & 1u16 != 0;
        for i in 0..6 {
            set(8, i, bit(i));
        }
        set(8, 7, bit(6));
        set(8, 8, bit(7));
        set(7, 8, bit(8));
        for i in 9..15 {
            set(14 - i, 8, bit(i));
        }
        for i in 0..8 {
            set(N - 1 - i, 8, bit(i));
        }
        for i in 8..15 {
            set(8, N - 15 + i, bit(i));
        }
        set(8, N - 8, true);
    }
    let mut right = N - 1;
    let mut index = 0;
    while right > 0 {
        if right == 6 {
            right = 5;
        }
        for i in 0..N {
            let y = if (right + 1) & 2 == 0 { N - 1 - i } else { i };
            for x in [right, right - 1] {
                if reserved[y][x] {
                    continue;
                }
                let bit =
                    index < buffer.len() * 8 && (buffer[index / 8] >> (7 - index % 8)) & 1 == 1;
                cells[y][x] = bit ^ ((x + y) % 2 == 0);
                index += 1;
            }
        }
        if right == 1 {
            break;
        }
        right -= 2;
    }
    Some(cells)
}

fn mul(mut x: u8, mut y: u8) -> u8 {
    let mut result = 0;
    while y != 0 {
        if y & 1 != 0 {
            result ^= x;
        }
        x = (x << 1) ^ if x & 0x80 != 0 { 0x1d } else { 0 };
        y >>= 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_payload_limit_includes_the_mode_and_length_fields() {
        assert!(encode(&[b'a'; 78]).is_some());
        assert!(encode(&[b'a'; 79]).is_none());
        assert!(encode(&[]).is_none());
    }
}
