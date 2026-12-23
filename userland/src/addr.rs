//! The `A.B.C.D:PORT` a network program is typed (ADR-301, ADR-327).

/// `A.B.C.D:PORT`, each part decimal digits.
pub fn address(word: &[u8]) -> Option<([u8; 4], u16)> {
    let mut ip = [0u8; 4];
    let mut rest = word;
    for (i, slot) in ip.iter_mut().enumerate() {
        let stop = if i == 3 { b':' } else { b'.' };
        let at = rest.iter().position(|&b| b == stop)?;
        *slot = u8::try_from(number(&rest[..at])?).ok()?;
        rest = &rest[at + 1..];
    }
    Some((ip, u16::try_from(number(rest)?).ok()?))
}

fn number(digits: &[u8]) -> Option<u32> {
    if digits.is_empty() {
        return None;
    }
    digits.iter().try_fold(0u32, |n, &b| {
        let d = (b as char).to_digit(10)?;
        n.checked_mul(10)?.checked_add(d)
    })
}
