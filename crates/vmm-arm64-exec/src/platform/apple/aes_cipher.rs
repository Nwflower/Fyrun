//! FIPS 197 block transform for the virtual device. Table lookups are not
//! constant-time. This module must not be used to protect host secrets.
use std::sync::LazyLock;

fn double(x: u8) -> u8 {
    (x << 1) ^ (0x1b & 0u8.wrapping_sub(x >> 7))
}
fn product(mut x: u8, mut y: u8) -> u8 {
    let mut acc = 0;
    while y != 0 {
        if y & 1 != 0 {
            acc ^= x
        }
        x = double(x);
        y >>= 1;
    }
    acc
}
static BOXES: LazyLock<[[u8; 256]; 2]> = LazyLock::new(|| {
    let mut boxes = [[0; 256]; 2];
    for x in 0..=255u8 {
        // x^254 in the AES field gives the inverse with 0 mapped to 0.
        let mut power = x;
        let mut y = 1;
        for _ in 0..7 {
            power = product(power, power);
            y = product(y, power);
        }
        let s = (1..=4).fold(y ^ 0x63, |v, i| v ^ y.rotate_left(i));
        boxes[0][x as usize] = s;
        boxes[1][s as usize] = x;
    }
    boxes
});

fn expand(key: &[u8]) -> Vec<u8> {
    let bytes = 16 * (7 + key.len() / 4);
    let mut schedule = Vec::with_capacity(bytes);
    schedule.extend_from_slice(key);
    let mut rc = 1;
    for pos in (key.len()..bytes).step_by(4) {
        let mut word = [0; 4];
        word.copy_from_slice(&schedule[pos - 4..pos]);
        let offset = pos % key.len();
        if offset == 0 || (key.len() == 32 && offset == 16) {
            word = word.map(|b| BOXES[0][b as usize]);
            if offset == 0 {
                word.rotate_left(1);
                word[0] ^= rc;
                rc = double(rc);
            }
        }
        for b in word {
            schedule.push(b ^ schedule[schedule.len() - key.len()]);
        }
    }
    schedule
}
fn xor(block: &mut [u8], key: &[u8]) {
    for (x, y) in block.iter_mut().zip(key) {
        *x ^= *y;
    }
}
fn mix(state: &mut [u8; 16], inverse: bool) {
    for col in state.as_chunks_mut::<4>().0 {
        if inverse {
            let a = double(double(col[0] ^ col[2]));
            let b = double(double(col[1] ^ col[3]));
            xor(col, &[a, b, a, b]);
        }
        let sum = col[0] ^ col[1] ^ col[2] ^ col[3];
        let first = col[0];
        for i in 0..4 {
            let next = if i == 3 { first } else { col[i + 1] };
            col[i] ^= sum ^ double(col[i] ^ next);
        }
    }
}
fn transform(state: &mut [u8; 16], schedule: &[u8], encrypt: bool) {
    let last = schedule.len() / 16 - 1;
    let key = |round: usize| &schedule[16 * round..16 * round + 16];
    xor(state, key(if encrypt { 0 } else { last }));
    for round in 1..=last {
        let input = *state;
        for (i, b) in state.iter_mut().enumerate() {
            let src = (i + (i % 4) * if encrypt { 4 } else { 12 }) % 16;
            *b = BOXES[usize::from(!encrypt)][input[src] as usize];
        }
        if encrypt && round != last {
            mix(state, false)
        }
        xor(state, key(if encrypt { round } else { last - round }));
        if !encrypt && round != last {
            mix(state, true)
        }
    }
}

pub(in crate::platform) fn crypt(
    data: &mut [u8],
    key: &[u8],
    encrypt: bool,
    cbc: bool,
    iv: &mut [u8; 16],
) {
    let schedule = expand(key);
    for block in data.as_chunks_mut::<16>().0 {
        let input = *block;
        if cbc && encrypt {
            xor(block, iv);
        }
        transform(block, &schedule, encrypt);
        if cbc {
            if !encrypt {
                xor(block, iv);
            }
            *iv = if encrypt { *block } else { input };
        }
    }
}
